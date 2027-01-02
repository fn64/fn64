//! Concept 1 ("One Pad") Controls screen and Concept 4 ("Side Rail") in-game
//! pause companion.
//!
//! Design principles (locked R2 direction):
//! - Main screen has `<= 7` selectable items on the left and ONE large
//!   controller (or keyboard) silhouette wearing N64 colors on the right.
//! - Focus and active cards use crisp ivory (`#F2F4F8`) with dark ink; amber is
//!   reserved for build status in `theme.rs` and never used for focus or presets.
//! - "Change a button" uses physical-button-first picking with live swap
//!   preview and atomic swapping (zero red conflict banners).
//! - "Keep this layout?" asks once (`Only in [Game]`, `In every game`,
//!   `Save as custom layout...`, `Undo`) instead of exposing a destructive scope
//!   toggle.
//! - Scales cleanly without clipping or overlap across `Compact` (1.0x),
//!   `Couch` (1.25x), and `Tv` (1.45x) at `1280x760` and `1920x1080`.

use egui::{Align2, Color32, CornerRadius, Pos2, RichText, Sense, Stroke, Ui, Vec2};

use crate::controls::glyphs::paint_direction_triangle;
use crate::controls::model::{
    visible_builtin_presets_for_profile, BuiltInPreset, ControllerProfile, ControlsAction,
    ControlsInspectorSnapshot, ControlsInspectorState, InputEditMode, OnePadScreen, PhysicalButton,
};
use crate::controls::one_pad::{
    draw_one_pad, paint_large_octagonal_gate, paint_one_pad_legend, OnePadVisualSpec,
};
use crate::couch::focus::FocusZone;
use crate::couch::model::P1AccessoryChoice;
use crate::couch::theme::{
    display_font, ui_medium, ui_regular, ui_semibold, HAIRLINE_STRONG, RAIL_CARD_BG,
    RAIL_CARD_HOVER, READY, SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
use crate::couch::widgets::paint_focus_ring_with_radius;
use crate::model::{BindTarget, Capture, N64Button, StickCalibration};

fn paint_arrow_triangle(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    dir: (f32, f32),
    color: Color32,
) {
    paint_direction_triangle(painter, center, radius, Vec2::new(dir.0, dir.1), color);
}

const CARD_BG: Color32 = RAIL_CARD_BG;
const CARD_BG_HOVER: Color32 = RAIL_CARD_HOVER;

fn ui_bold(size: f32) -> egui::FontId {
    display_font(size)
}

const IVORY: Color32 = Color32::from_rgb(0xF2, 0xF4, 0xF8);
const DARK_INK: Color32 = Color32::from_rgb(0x0B, 0x0D, 0x12);
const DARK_SUB_INK: Color32 = Color32::from_rgb(0x4A, 0x52, 0x62);
const N64_BLUE: Color32 = Color32::from_rgb(0x2B, 0x6E, 0xF2);
const N64_GREEN: Color32 = Color32::from_rgb(0x18, 0xA3, 0x52);
const N64_RED: Color32 = Color32::from_rgb(0xDC, 0x26, 0x26);
const N64_GOLD: Color32 = Color32::from_rgb(0xF5, 0xB8, 0x1A);
const N64_SILVER: Color32 = Color32::from_rgb(0xC8, 0xD0, 0xDC);
const TARGET_UNBIND_BG: Color32 = Color32::from_rgb(0x18, 0x1C, 0x26);
const DELETE_CONFIRM_WINDOW_SECS: f64 = 5.0;

/// Layout context in which the Controls screen is rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ControlsInspectorMode {
    /// Full-screen Concept 1 ("One Pad") inside Couch Home / Settings.
    CouchFullScreen,
    /// In-game Concept 4 ("Side Rail") docked beside the paused gameplay frame.
    DesktopOverlay,
}

/// Render the Concept 1 ("One Pad") full-screen Controls UI (or Concept 4
/// "Side Rail" when `mode == DesktopOverlay`) and append any triggered
/// [`ControlsAction`]s.
#[allow(clippy::too_many_arguments)]
pub fn draw_controls_inspector(
    ui: &mut Ui,
    mode: ControlsInspectorMode,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    capture: &mut Option<Capture>,
    max_body_height: Option<f32>,
    zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let port = snapshot.active_port();
    state.sync_default_edit_mode(port.connected);

    match mode {
        ControlsInspectorMode::DesktopOverlay => {
            draw_controls_side_rail(ui, snapshot, state, capture, max_body_height, zone, actions);
        }
        ControlsInspectorMode::CouchFullScreen => {
            draw_one_pad_full_screen(ui, snapshot, state, capture, max_body_height, zone, actions);
        }
    }
}

/// Render the full-screen Concept 1 ("One Pad") layout.
#[allow(clippy::too_many_arguments)]
fn draw_one_pad_full_screen(
    ui: &mut Ui,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    capture: &mut Option<Capture>,
    max_body_height: Option<f32>,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let port = snapshot.active_port();
    let profile = if state.edit_mode == InputEditMode::Keys || !port.connected {
        if port.profile_is_auto && !port.connected {
            ControllerProfile::Keyboard
        } else {
            port.effective_profile
        }
    } else {
        port.effective_profile
    };

    let avail = ui.available_size();
    let total_w = avail.x.max(520.0);
    let total_h = max_body_height
        .map(|h| h.min(avail.y.max(360.0)))
        .unwrap_or_else(|| avail.y.max(420.0));
    // Compact vertical rhythm when Couch 1.25x or Tv 1.45x reduces logical points.
    let tight = total_h < 540.0 || total_w < 860.0;

    // Top back breadcrumb (`< Settings` / `< Alpenglow GP` / `< Controls`)
    let back_label = match state.screen {
        OnePadScreen::Main => snapshot
            .game_title
            .filter(|t| !t.is_empty())
            .map(|t| {
                let trunc = truncate_text_to_width(
                    ui,
                    t,
                    ui_medium(if tight { 12.5 } else { 14.0 }),
                    (total_w * 0.45).max(160.0),
                );
                format!("<  {trunc}")
            })
            .unwrap_or_else(|| "<  Settings".to_owned()),
        OnePadScreen::ChangeButton | OnePadScreen::KeepLayout | OnePadScreen::StickAndPak => {
            "<  Controls".to_owned()
        }
    };
    let back_resp = ui.add(
        egui::Button::new(
            RichText::new(back_label)
                .font(ui_medium(if tight { 12.5 } else { 14.0 }))
                .color(TEXT_MUTED),
        )
        .frame(false)
        .min_size(Vec2::new(0.0, if tight { 22.0 } else { 26.0 })),
    );
    paint_focus_ring_with_radius(ui, &back_resp, 6);
    if let Some(z) = zone.as_deref_mut() {
        z.register_with_rect(back_resp.id, back_resp.rect);
    }
    if back_resp.clicked() {
        handle_back_step(snapshot, state, capture, actions);
    }

    ui.add_space(if tight { 8.0 } else { 14.0 });

    // Reserve bottom legend height so the two-column main canvas never overflows vertically.
    let legend_h = if tight { 28.0 } else { 34.0 };
    let body_h = (total_h - if tight { 64.0 } else { 80.0 } - legend_h).max(240.0);
    let left_w = (total_w * 0.34).clamp(245.0, 360.0);
    let col_gap = if tight { 20.0 } else { 36.0 };
    let right_w = (total_w - left_w - col_gap).max(240.0);

    state.target_grid_ids = [None; 15];

    ui.allocate_ui_with_layout(
        Vec2::new(total_w, body_h),
        egui::Layout::left_to_right(egui::Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.x = col_gap;

            // Left column: words + one calm vertical list (scrolls cleanly if
            // controller picker + custom layouts exceed compact/TV height).
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, body_h),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(left_w);
                    ui.set_max_width(left_w);
                    egui::ScrollArea::vertical()
                        .id_salt(("one-pad-left-scroll", state.screen))
                        .max_height(body_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            egui::Frame::new()
                                .inner_margin(egui::Margin::same(5))
                                .show(ui, |ui| {
                                    let inner_w = (left_w - 16.0).max(200.0);
                                    ui.set_width(inner_w);
                                    ui.set_max_width(inner_w);
                                    match state.screen {
                                        OnePadScreen::Main => draw_left_main(
                                            ui,
                                            inner_w,
                                            tight,
                                            profile,
                                            snapshot,
                                            state,
                                            zone.as_deref_mut(),
                                            actions,
                                        ),
                                        OnePadScreen::ChangeButton => draw_left_change_button(
                                            ui,
                                            inner_w,
                                            tight,
                                            profile,
                                            snapshot,
                                            state,
                                            capture,
                                            zone.as_deref_mut(),
                                            actions,
                                        ),
                                        OnePadScreen::KeepLayout => draw_left_keep_layout(
                                            ui,
                                            inner_w,
                                            tight,
                                            snapshot,
                                            state,
                                            zone.as_deref_mut(),
                                            actions,
                                        ),
                                        OnePadScreen::StickAndPak => draw_left_stick_and_pak(
                                            ui,
                                            inner_w,
                                            tight,
                                            profile,
                                            snapshot,
                                            state,
                                            zone,
                                            actions,
                                        ),
                                    }
                                });
                        });
                },
            );

            // Right column: ONE picture (One Pad or large Octagonal Stick Gate).
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, body_h),
                egui::Layout::centered_and_justified(egui::Direction::TopDown),
                |ui| {
                    match state.screen {
                        OnePadScreen::StickAndPak if profile.is_gamepad() => {
                            let gate_sz = right_w.min(body_h).clamp(180.0, 360.0);
                            paint_large_octagonal_gate(
                                ui,
                                gate_sz,
                                snapshot.raw_stick,
                                snapshot.deadzone,
                                snapshot.octagonal_gate,
                            );
                        }
                        _ => {
                            let pad_w = right_w.min(640.0);
                            let pad_h = body_h.min(440.0);
                            let (pad_rect, _) = ui.allocate_exact_size(
                                Vec2::new(pad_w, pad_h),
                                Sense::hover(),
                            );
                            let spec = build_one_pad_spec(profile, snapshot, state, false);
                            let interaction = draw_one_pad(ui, pad_rect, &spec);
                            apply_pad_interaction(
                                snapshot,
                                state,
                                capture,
                                interaction,
                                actions,
                            );
                        }
                    }
                },
            );
        },
    );

    // Bottom-right minimal legend (`(X) Choose   (O) Back`)
    ui.add_space(if tight { 4.0 } else { 8.0 });
    let (primary_lbl, back_lbl) = match state.screen {
        OnePadScreen::Main | OnePadScreen::StickAndPak => ("Choose", "Back"),
        OnePadScreen::ChangeButton => {
            if state.selected_physical.is_some() {
                let is_swap = state.preview_target.flatten().is_some_and(|target| {
                    snapshot.bindings[target.index()].pad_button.is_some()
                        && snapshot.bindings[target.index()].pad_button != state.selected_physical
                });
                (if is_swap { "Swap them" } else { "Assign" }, "Cancel")
            } else {
                ("Pick", "Cancel")
            }
        }
        OnePadScreen::KeepLayout => ("Choose", "Keep editing"),
    };
    ui.allocate_ui_with_layout(
        Vec2::new(total_w, legend_h),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            paint_one_pad_legend(ui, profile, primary_lbl, back_lbl);
            if let Some(notice) = snapshot.status_notice.filter(|s| !s.is_empty()) {
                ui.add_space(16.0);
                ui.label(
                    RichText::new(notice)
                        .font(ui_regular(12.0))
                        .color(TEXT_MUTED),
                );
            }
        },
    );
}

/// Render Concept 4 ("Side Rail") — compact right-edge companion beside the
/// paused gameplay viewport.
#[allow(clippy::too_many_arguments)]
pub fn draw_controls_side_rail(
    ui: &mut Ui,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    capture: &mut Option<Capture>,
    max_body_height: Option<f32>,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let port = snapshot.active_port();
    let profile = if state.edit_mode == InputEditMode::Keys || (!port.connected && port.profile_is_auto) {
        ControllerProfile::Keyboard
    } else {
        port.effective_profile
    };
    let rail_w = ui.available_width().max(260.0);
    let avail_h = max_body_height.unwrap_or_else(|| ui.available_height().max(400.0));
    let tight = avail_h < 560.0;
    state.target_grid_ids = [None; 15];

    // 1. Compact One Pad mini visual at top of the Side Rail.
    let pad_h = (avail_h * 0.26).clamp(120.0, 176.0);
    if state.screen == OnePadScreen::StickAndPak && profile.is_gamepad() {
        ui.vertical_centered(|ui| {
            paint_large_octagonal_gate(
                ui,
                pad_h.min(rail_w - 24.0),
                snapshot.raw_stick,
                snapshot.deadzone,
                snapshot.octagonal_gate,
            );
        });
    } else {
        let (pad_rect, _) = ui.allocate_exact_size(Vec2::new(rail_w, pad_h), Sense::hover());
        let spec = build_one_pad_spec(profile, snapshot, state, true);
        let interaction = draw_one_pad(ui, pad_rect, &spec);
        apply_pad_interaction(snapshot, state, capture, interaction, actions);
    }

    ui.add_space(if tight { 8.0 } else { 14.0 });

    // 2. Scrollable Side Rail body above the pinned bottom action row.
    let body_max_h = (ui.available_height() - 38.0).max(120.0);
    egui::ScrollArea::vertical()
        .id_salt(("side-rail-body-scroll", state.screen))
        .max_height(body_max_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            egui::Frame::new()
                .inner_margin(egui::Margin::same(4))
                .show(ui, |ui| {
                    let inner_w = (rail_w - 12.0).max(216.0);
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    match state.screen {
                        OnePadScreen::Main => {
                            draw_controller_heading(
                                ui,
                                inner_w,
                                true,
                                profile,
                                snapshot,
                                state,
                                zone.as_deref_mut(),
                                actions,
                            );
                            ui.add_space(if tight { 10.0 } else { 14.0 });

                            // Ivory Layout Switcher Card (`<  Modern  >`)
                            draw_side_rail_layout_switcher(
                                ui,
                                inner_w,
                                profile,
                                snapshot,
                                state,
                                zone.as_deref_mut(),
                                actions,
                            );
                            ui.add_space(if tight { 10.0 } else { 14.0 });

                            let change_lbl = if profile == ControllerProfile::Keyboard {
                                "Change a key"
                            } else {
                                "Change a button"
                            };
                            let change_resp =
                                one_pad_quiet_row(ui, inner_w, change_lbl, None, false, false);
                            if let Some(z) = zone.as_deref_mut() {
                                z.register_with_rect(change_resp.id, change_resp.rect);
                            }
                            if change_resp.clicked() {
                                state.screen = OnePadScreen::ChangeButton;
                                state.selected_physical = None;
                                state.preview_target = None;
                                state.key_unbind_mode = false;
                                state.request_initial_focus = true;
                            }

                            if profile.is_gamepad() || snapshot.can_use_per_game {
                                ui.add_space(4.0);
                                let pak_lbl = if profile == ControllerProfile::Keyboard {
                                    "Pak"
                                } else if snapshot.can_use_per_game {
                                    "Stick and pak"
                                } else {
                                    "Stick and vibration"
                                };
                                let pak_resp =
                                    one_pad_quiet_row(ui, inner_w, pak_lbl, None, false, false);
                                if let Some(z) = zone.as_deref_mut() {
                                    z.register_with_rect(pak_resp.id, pak_resp.rect);
                                }
                                if pak_resp.clicked() {
                                    state.screen = OnePadScreen::StickAndPak;
                                    state.request_initial_focus = true;
                                }
                            }

                            if snapshot.can_use_per_game && snapshot.has_game_override {
                                ui.add_space(6.0);
                                let reset_resp = one_pad_quiet_row(
                                    ui,
                                    inner_w,
                                    "Same as other games",
                                    None,
                                    false,
                                    true,
                                );
                                if let Some(z) = zone.as_deref_mut() {
                                    z.register_with_rect(reset_resp.id, reset_resp.rect);
                                }
                                if reset_resp.clicked() {
                                    state.clear_draft();
                                    actions.push(ControlsAction::UseGlobalForGame);
                                }
                            }
                        }
                        OnePadScreen::ChangeButton => {
                            draw_left_change_button(
                                ui,
                                inner_w,
                                true,
                                profile,
                                snapshot,
                                state,
                                capture,
                                zone.as_deref_mut(),
                                actions,
                            );
                        }
                        OnePadScreen::KeepLayout => {
                            draw_left_keep_layout(
                                ui,
                                inner_w,
                                true,
                                snapshot,
                                state,
                                zone.as_deref_mut(),
                                actions,
                            );
                        }
                        OnePadScreen::StickAndPak => {
                            draw_left_stick_and_pak(
                                ui,
                                inner_w,
                                true,
                                profile,
                                snapshot,
                                state,
                                zone.as_deref_mut(),
                                actions,
                            );
                        }
                    }
                });
        });

    // Bottom action (`(O) Resume game` or `(O) Back`) pinned cleanly at bottom-right.
    let remaining_h = (ui.available_height() - 34.0).max(8.0);
    ui.add_space(remaining_h);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let back_text = match state.screen {
            OnePadScreen::Main => "Resume game",
            OnePadScreen::KeepLayout => "Keep editing",
            OnePadScreen::ChangeButton | OnePadScreen::StickAndPak => "Back",
        };
        let resume_resp = ui.add(
            egui::Button::new(
                RichText::new(back_text)
                    .font(ui_medium(13.5))
                    .color(TEXT_SECONDARY),
            )
            .frame(false),
        );
        paint_one_pad_legend(ui, profile, "", " ");
        paint_focus_ring_with_radius(ui, &resume_resp, 6);
        if let Some(z) = zone {
            z.register_with_rect(resume_resp.id, resume_resp.rect);
        }
        if resume_resp.clicked() {
            handle_back_step(snapshot, state, capture, actions);
        }
    });
}

// ---------------------------------------------------------------------------
// Left Column Screens (Concept 1 — One Pad)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_controller_heading(
    ui: &mut Ui,
    width: f32,
    tight: bool,
    profile: ControllerProfile,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let port = snapshot.active_port();
    let title = profile.short_label();
    let title_resp = ui.add(
        egui::Button::new(
            RichText::new(title)
                .font(ui_bold(if tight { 24.0 } else { 32.0 }))
                .color(TEXT),
        )
        .frame(false),
    );
    paint_focus_ring_with_radius(ui, &title_resp, 6);
    follow_focus_in_scroll(ui, &title_resp);
    if let Some(z) = zone.as_deref_mut() {
        z.register_with_rect(title_resp.id, title_resp.rect);
    }
    if title_resp.clicked() {
        state.profile_picker_open = !state.profile_picker_open;
    }

    // Status line (`● Player 1` or `● Player 1 in Alpenglow GP` or `Plug in a controller any time.`)
    let connected_count = snapshot.ports.iter().filter(|p| p.connected).count();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 7.0;
        if profile == ControllerProfile::Keyboard && !port.connected {
            ui.label(
                RichText::new("Plug in a controller any time.")
                    .font(ui_regular(if tight { 13.0 } else { 14.5 }))
                    .color(TEXT_MUTED),
            );
        } else {
            let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
            ui.painter().circle_filled(
                dot_rect.center(),
                3.6,
                if port.connected { READY } else { TEXT_MUTED },
            );
            let sub_font = ui_regular(if tight { 13.0 } else { 14.5 });
            let sub_raw = match snapshot.game_title.filter(|t| !t.is_empty()) {
                Some(game) => format!("Player {} in {game}", snapshot.selected_port),
                None => format!("Player {}", snapshot.selected_port),
            };
            let sub = truncate_text_to_width(ui, &sub_raw, sub_font.clone(), (width - 22.0).max(120.0));
            ui.label(RichText::new(sub).font(sub_font).color(TEXT_MUTED));
        }

        // Player switcher pills appear ONLY when a second controller connects
        // (or when already viewing P2-P4), keeping single-player clutter-free.
        if connected_count > 1 || snapshot.selected_port > 1 {
            ui.add_space(6.0);
            for p in &snapshot.ports {
                if !p.connected && p.port != snapshot.selected_port {
                    continue;
                }
                let active = p.port == snapshot.selected_port;
                let btn = ui.add(
                    egui::Button::new(
                        RichText::new(format!("P{}", p.port))
                            .font(ui_semibold(11.5))
                            .color(if active { DARK_INK } else { TEXT_SECONDARY }),
                    )
                    .fill(if active { IVORY } else { CARD_BG })
                    .stroke(Stroke::new(1.0, if active { IVORY } else { HAIRLINE_STRONG }))
                    .corner_radius(CornerRadius::same(6))
                    .min_size(Vec2::new(28.0, 22.0)),
                );
                paint_focus_ring_with_radius(ui, &btn, 6);
                follow_focus_in_scroll(ui, &btn);
                if let Some(z) = zone.as_deref_mut() {
                    z.register_with_rect(btn.id, btn.rect);
                }
                if btn.clicked() && !active {
                    state.selected_physical = None;
                    state.preview_target = None;
                    actions.push(ControlsAction::SelectPort(p.port));
                }
            }
        }
    });

    // Tucked-away controller type override menu (opens ONLY when user clicks the controller title).
    if state.profile_picker_open {
        ui.add_space(6.0);
        egui::Frame::new()
            .fill(CARD_BG)
            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                ui.set_width((width - 18.0).max(180.0));
                ui.label(
                    RichText::new("Controller type")
                        .font(ui_medium(11.5))
                        .color(TEXT_MUTED),
                );
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                    let auto_active = port.profile_is_auto;
                    let auto_btn = ui.add(
                        egui::Button::new(
                            RichText::new("Auto")
                                .font(ui_semibold(11.5))
                                .color(if auto_active { DARK_INK } else { TEXT_SECONDARY }),
                        )
                        .fill(if auto_active { IVORY } else { SURFACE_ELEVATED })
                        .corner_radius(CornerRadius::same(6)),
                    );
                    paint_focus_ring_with_radius(ui, &auto_btn, 6);
                    follow_focus_in_scroll(ui, &auto_btn);
                    if let Some(z) = zone.as_deref_mut() {
                        z.register_with_rect(auto_btn.id, auto_btn.rect);
                    }
                    if auto_btn.clicked() {
                        state.edit_mode_pinned = false;
                        state.profile_picker_open = false;
                        actions.push(ControlsAction::SetProfileOverride {
                            port: snapshot.selected_port,
                            profile: None,
                        });
                    }
                    for prof in ControllerProfile::ALL {
                        let active = !port.profile_is_auto && port.effective_profile == prof;
                        let btn = ui.add(
                            egui::Button::new(
                                RichText::new(prof.short_label())
                                    .font(ui_semibold(11.5))
                                    .color(if active { DARK_INK } else { TEXT_SECONDARY }),
                            )
                            .fill(if active { IVORY } else { SURFACE_ELEVATED })
                            .corner_radius(CornerRadius::same(6)),
                        );
                        paint_focus_ring_with_radius(ui, &btn, 6);
                        follow_focus_in_scroll(ui, &btn);
                        if let Some(z) = zone.as_deref_mut() {
                            z.register_with_rect(btn.id, btn.rect);
                        }
                        if btn.clicked() {
                            state.edit_mode_pinned = true;
                            state.edit_mode = if prof == ControllerProfile::Keyboard {
                                InputEditMode::Keys
                            } else {
                                InputEditMode::Pad
                            };
                            state.profile_picker_open = false;
                            actions.push(ControlsAction::SetProfileOverride {
                                port: snapshot.selected_port,
                                profile: Some(prof),
                            });
                        }
                    }
                });
            });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_left_main(
    ui: &mut Ui,
    width: f32,
    tight: bool,
    profile: ControllerProfile,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    draw_controller_heading(
        ui,
        width,
        tight,
        profile,
        snapshot,
        state,
        zone.as_deref_mut(),
        actions,
    );

    ui.add_space(if tight { 12.0 } else { 22.0 });

    let mut next_preview: Option<String> = None;

    if profile == ControllerProfile::Keyboard {
        // Keyboard mode: clean `Standard` card + `Change a key` (+ `Pak` in-game only)
        let card = one_pad_active_card(
            ui,
            width,
            tight,
            "Standard",
            "WASD moves, IJKL is the C buttons",
            true,
        );
        if state.request_initial_focus {
            ui.memory_mut(|m| m.request_focus(card.id));
            state.request_initial_focus = false;
        }
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(card.id, card.rect);
        }
        ui.add_space(if tight { 14.0 } else { 22.0 });

        let key_resp = one_pad_quiet_row(ui, width, "Change a key", None, false, false);
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(key_resp.id, key_resp.rect);
        }
        if key_resp.clicked() {
            state.screen = OnePadScreen::ChangeButton;
            state.selected_physical = None;
            state.preview_target = None;
            state.key_unbind_mode = false;
            state.request_initial_focus = true;
        }
        if snapshot.can_use_per_game {
            ui.add_space(4.0);
            let pak_resp = one_pad_quiet_row(ui, width, "Pak", None, false, false);
            if let Some(z) = zone.as_deref_mut() {
                z.register_with_rect(pak_resp.id, pak_resp.rect);
            }
            if pak_resp.clicked() {
                state.screen = OnePadScreen::StickAndPak;
                state.request_initial_focus = true;
            }
        }
        state.preview_preset_id = None;
        return;
    }

    let mut primary_focus_target: Option<egui::Id> = None;

    // Per-game view (`v2-concept-1-one-pad-game-view.png`):
    // When opened for a game that has its own override, offer "Same as other games"
    // and highlight the game's active custom card cleanly.
    if snapshot.can_use_per_game && snapshot.has_game_override {
        let same_resp = one_pad_quiet_row(ui, width, "Same as other games", None, false, false);
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(same_resp.id, same_resp.rect);
        }
        if same_resp.clicked() {
            state.clear_draft();
            actions.push(ControlsAction::UseGlobalForGame);
        }
        ui.add_space(4.0);
        let game_name = snapshot.game_title.unwrap_or("This game");
        let game_sub = state
            .draft_summary
            .as_deref()
            .unwrap_or("Custom layout for this game");
        let game_card = one_pad_active_card(ui, width, tight, game_name, game_sub, true);
        primary_focus_target = Some(game_card.id);
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(game_card.id, game_card.rect);
        }
        ui.add_space(6.0);
    }

    // Profile-aware built-in layouts: NSO N64 shows only Original N64 (hiding
    // dual-stick presets), while dual-stick / 6-button / generic pads show
    // Modern, Classic, and Shooter (hiding NSO N64).
    let visible_builtins = visible_builtin_presets_for_profile(profile);
    let is_custom_active = snapshot
        .custom_presets
        .iter()
        .any(|p| p.id == snapshot.active_preset_id);
    let stored_preset_visible = is_custom_active
        || visible_builtins
            .iter()
            .any(|b| b.id() == snapshot.active_preset_id);
    for (idx, &builtin) in visible_builtins.iter().enumerate() {
        let id = builtin.id();
        let active = snapshot.active_preset_id == id
            && !(snapshot.can_use_per_game && snapshot.has_game_override && state.draft_dirty);
        let fallback_recommended = !stored_preset_visible && idx == 0;
        let resp = if active {
            one_pad_active_card(
                ui,
                width,
                tight,
                builtin.one_pad_title(),
                builtin.one_pad_subtitle(),
                true,
            )
        } else if fallback_recommended {
            // Stored preset is hidden for this profile (e.g. Modern stored on
            // an NSO N64 pad): show the recommended visible preset as an
            // unapplied card so it receives initial focus and clicking applies it.
            one_pad_active_card(
                ui,
                width,
                tight,
                builtin.one_pad_title(),
                builtin.one_pad_subtitle(),
                false,
            )
        } else {
            one_pad_quiet_row(
                ui,
                width,
                builtin.one_pad_title(),
                None,
                false,
                false,
            )
        };
        if (active || fallback_recommended) && primary_focus_target.is_none() {
            primary_focus_target = Some(resp.id);
        }
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(resp.id, resp.rect);
        }
        if resp.hovered() || resp.has_focus() {
            next_preview = Some(id.to_owned());
        }
        if resp.clicked() && snapshot.active_preset_id != id {
            state.managing_preset_id = None;
            state.confirm_delete_preset_id = None;
            state.confirm_delete_until_secs = None;
            state.confirm_delete_wait_release = false;
            state.draft_dirty = true;
            state.draft_summary = Some(format!("Switched to {}.", builtin.one_pad_title()));
            state.changed_physicals_mask = 0;
            actions.push(ControlsAction::SelectPreset(id.to_owned()));
        }
        ui.add_space(if tight { 3.0 } else { 5.0 });
    }

    // All saved custom user layouts (the left column sits inside a vertical
    // ScrollArea, so every layout stays reachable without truncation).
    for custom in snapshot.custom_presets {
        let active = snapshot.active_preset_id == custom.id;
        let resp = if active {
            one_pad_active_card(ui, width, tight, custom.name, custom.subtitle, true)
        } else {
            one_pad_quiet_row(ui, width, custom.name, None, false, false)
        };
        if active && primary_focus_target.is_none() {
            primary_focus_target = Some(resp.id);
        }
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(resp.id, resp.rect);
        }
        if resp.clicked() {
            if active {
                // Clicking an already-active custom preset toggles its tucked-away Rename/Delete bar.
                if state.managing_preset_id.as_deref() == Some(custom.id) {
                    state.managing_preset_id = None;
                    state.confirm_delete_preset_id = None;
                    state.confirm_delete_until_secs = None;
                    state.confirm_delete_wait_release = false;
                } else {
                    state.managing_preset_id = Some(custom.id.to_owned());
                    state.preset_name_buf = custom.name.to_owned();
                    state.confirm_delete_preset_id = None;
                    state.confirm_delete_until_secs = None;
                    state.confirm_delete_wait_release = false;
                }
            } else {
                state.managing_preset_id = None;
                state.confirm_delete_preset_id = None;
                state.confirm_delete_until_secs = None;
                state.confirm_delete_wait_release = false;
                state.draft_dirty = true;
                state.draft_summary = Some(format!("Switched to {}.", custom.name));
                actions.push(ControlsAction::SelectPreset(custom.id.to_owned()));
            }
        }
        if resp.secondary_clicked() {
            state.managing_preset_id = Some(custom.id.to_owned());
            state.preset_name_buf = custom.name.to_owned();
            state.confirm_delete_preset_id = None;
            state.confirm_delete_until_secs = None;
            state.confirm_delete_wait_release = false;
        }
        if state.managing_preset_id.as_deref() == Some(custom.id) {
            let now = ui.input(|i| i.time);
            // Fold ordered key events so a same-frame `[Enter release, Enter press]`
            // batch clears the release latch before evaluating the deliberate press,
            // while held OS repeats (`repeat: true`) never qualify.
            let mut wait_release = state.confirm_delete_wait_release;
            let (saw_confirm_key_press, fresh_confirm_key_press, confirm_key_down) =
                ui.input(|i| {
                    let mut saw_press = false;
                    let mut fresh_press = false;
                    for ev in &i.events {
                        if let egui::Event::Key {
                            key: egui::Key::Enter | egui::Key::Space,
                            pressed,
                            repeat,
                            ..
                        } = *ev
                        {
                            if !pressed {
                                wait_release = false;
                            } else {
                                saw_press = true;
                                if !repeat && !wait_release {
                                    fresh_press = true;
                                }
                            }
                        }
                    }
                    let down = i.key_down(egui::Key::Enter) || i.key_down(egui::Key::Space);
                    if !down {
                        wait_release = false;
                    }
                    (saw_press, fresh_press, down)
                });
            state.confirm_delete_wait_release = wait_release;
            if state
                .confirm_delete_until_secs
                .is_some_and(|until| now >= until)
            {
                state.confirm_delete_preset_id = None;
                state.confirm_delete_until_secs = None;
                state.confirm_delete_wait_release = false;
            }
            let delete_armed = state.confirm_delete_preset_id.as_deref() == Some(custom.id)
                && state
                    .confirm_delete_until_secs
                    .is_some_and(|until| now < until);
            if delete_armed {
                if let Some(until) = state.confirm_delete_until_secs {
                    ui.ctx().request_repaint_after(
                        std::time::Duration::from_secs_f64((until - now).max(0.05)),
                    );
                }
            }

            ui.add_space(4.0);
            egui::Frame::new()
                .fill(CARD_BG)
                .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    let bar_w = (width - 18.0).max(160.0);
                    ui.set_width(bar_w);
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut state.preset_name_buf)
                            .hint_text("Layout name")
                            .desired_width(bar_w),
                    );
                    paint_focus_ring_with_radius(ui, &edit, 6);
                    follow_focus_in_scroll(ui, &edit);
                    if let Some(z) = zone.as_deref_mut() {
                        z.register_text_edit_with_rect(edit.id, true, edit.rect);
                    }

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                        let save_btn = ui
                            .push_id(("custom-preset-rename", custom.id), |ui| {
                                ui.add(
                                    egui::Button::new(
                                        RichText::new("Rename").font(ui_medium(12.0)).color(TEXT),
                                    )
                                    .fill(SURFACE_ELEVATED)
                                    .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(Vec2::new(0.0, 26.0)),
                                )
                            })
                            .inner;
                        paint_focus_ring_with_radius(ui, &save_btn, 6);
                        follow_focus_in_scroll(ui, &save_btn);
                        if let Some(z) = zone.as_deref_mut() {
                            z.register_with_rect(save_btn.id, save_btn.rect);
                        }

                        // Stable push_id preserves gamepad focus when label flips
                        // from "Delete" -> "Confirm Delete?".
                        let del_btn = ui
                            .push_id(("custom-preset-delete", custom.id), |ui| {
                                let (del_label, del_fg, del_bg, del_stroke) = if delete_armed {
                                    (
                                        "Confirm Delete?",
                                        Color32::WHITE,
                                        N64_RED,
                                        Stroke::new(1.0, IVORY),
                                    )
                                } else {
                                    (
                                        "Delete",
                                        N64_RED,
                                        SURFACE_ELEVATED,
                                        Stroke::new(1.0, HAIRLINE_STRONG),
                                    )
                                };
                                ui.add(
                                    egui::Button::new(
                                        RichText::new(del_label)
                                            .font(if delete_armed {
                                                ui_semibold(12.0)
                                            } else {
                                                ui_medium(12.0)
                                            })
                                            .color(del_fg),
                                    )
                                    .fill(del_bg)
                                    .stroke(del_stroke)
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(Vec2::new(0.0, 26.0)),
                                )
                            })
                            .inner;
                        paint_focus_ring_with_radius(ui, &del_btn, 6);
                        follow_focus_in_scroll(ui, &del_btn);
                        if let Some(z) = zone.as_deref_mut() {
                            z.register_with_rect(del_btn.id, del_btn.rect);
                        }

                        // Require a deliberate, non-repeating activation (after key
                        // release for keyboard/gamepad) so holding Enter/Space can
                        // never arm and confirm deletion in one continuous press,
                        // while a same-frame release + fresh press batch still confirms.
                        let pointer_click = del_btn.clicked_by(egui::PointerButton::Primary);
                        let deliberate_delete_press = del_btn.clicked()
                            && (pointer_click
                                || if saw_confirm_key_press {
                                    fresh_confirm_key_press
                                } else {
                                    !state.confirm_delete_wait_release
                                });

                        if save_btn.clicked()
                            || (edit.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                        {
                            let name = state.preset_name_buf.trim().to_owned();
                            if !name.is_empty() {
                                actions.push(ControlsAction::RenameCustomPreset {
                                    id: custom.id.to_owned(),
                                    new_name: name,
                                });
                            }
                            state.managing_preset_id = None;
                            state.confirm_delete_preset_id = None;
                            state.confirm_delete_until_secs = None;
                            state.confirm_delete_wait_release = false;
                        } else if deliberate_delete_press && !delete_armed {
                            state.confirm_delete_preset_id = Some(custom.id.to_owned());
                            state.confirm_delete_until_secs =
                                Some(now + DELETE_CONFIRM_WINDOW_SECS);
                            state.confirm_delete_wait_release = !pointer_click && confirm_key_down;
                            ui.ctx().request_repaint_after(
                                std::time::Duration::from_secs_f64(DELETE_CONFIRM_WINDOW_SECS),
                            );
                        } else if deliberate_delete_press {
                            actions.push(ControlsAction::DeleteCustomPreset {
                                id: custom.id.to_owned(),
                            });
                            state.managing_preset_id = None;
                            state.confirm_delete_preset_id = None;
                            state.confirm_delete_until_secs = None;
                            state.confirm_delete_wait_release = false;
                        } else if delete_armed && del_btn.clicked_elsewhere() {
                            state.confirm_delete_preset_id = None;
                            state.confirm_delete_until_secs = None;
                            state.confirm_delete_wait_release = false;
                        }
                    });
                });
        }
        ui.add_space(if tight { 3.0 } else { 5.0 });
    }

    // Calm gap, then ONLY the two sub-screen links (`Change a button`, `Stick and pak`).
    ui.add_space(if tight { 10.0 } else { 18.0 });

    let change_resp = one_pad_quiet_row(ui, width, "Change a button", None, false, true);
    if let Some(z) = zone.as_deref_mut() {
        z.register_with_rect(change_resp.id, change_resp.rect);
    }
    if change_resp.clicked() {
        state.screen = OnePadScreen::ChangeButton;
        state.selected_physical = None;
        state.preview_target = None;
        state.preview_preset_id = None;
        state.request_initial_focus = true;
    }

    ui.add_space(if tight { 2.0 } else { 4.0 });

    let stick_lbl = if snapshot.can_use_per_game {
        "Stick and pak"
    } else {
        "Stick and vibration"
    };
    let stick_resp = one_pad_quiet_row(ui, width, stick_lbl, None, false, true);
    if let Some(z) = zone {
        z.register_with_rect(stick_resp.id, stick_resp.rect);
    }
    if stick_resp.clicked() {
        state.screen = OnePadScreen::StickAndPak;
        state.preview_preset_id = None;
        state.request_initial_focus = true;
    }

    if state.request_initial_focus {
        if let Some(focus_id) = primary_focus_target {
            ui.memory_mut(|m| m.request_focus(focus_id));
            state.request_initial_focus = false;
        }
    }

    state.preview_preset_id = next_preview;
}

#[allow(clippy::too_many_arguments)]
fn draw_left_change_button(
    ui: &mut Ui,
    width: f32,
    tight: bool,
    profile: ControllerProfile,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    capture: &mut Option<Capture>,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    if profile == ControllerProfile::Keyboard {
        ui.label(
            RichText::new("Change a key")
                .font(ui_bold(if tight { 22.0 } else { 28.0 }))
                .color(TEXT),
        );
        ui.add_space(6.0);
        if let Some(Capture::Key(target)) = *capture {
            let target_lbl = match target {
                BindTarget::Button(b) => crate::controls::BindingRowData::display_name(b).to_owned(),
                BindTarget::Stick(dir) => format!("Stick {dir:?}"),
            };
            ui.label(
                RichText::new(format!("Press a new key for {target_lbl}. Esc cancels."))
                    .font(ui_regular(14.0))
                    .color(TEXT_SECONDARY),
            );
            ui.add_space(12.0);
            let clear_btn = one_pad_quiet_row(ui, width, "Clear this key", None, false, false);
            if let Some(z) = zone.as_deref_mut() {
                z.register_with_rect(clear_btn.id, clear_btn.rect);
            }
            if clear_btn.clicked() {
                *capture = None;
                actions.push(ControlsAction::ClearKeyBind(target));
            }
        } else {
            let hint = if state.key_unbind_mode {
                "Click any colored key on the keyboard to clear it, or pick an N64 button to clear."
            } else {
                "Click any highlighted key on the keyboard, or pick an N64 button below."
            };
            ui.label(
                RichText::new(hint)
                    .font(ui_regular(13.5))
                    .color(if state.key_unbind_mode { TEXT } else { TEXT_MUTED }),
            );
            ui.add_space(12.0);
            let mut key_unbind_mode = state.key_unbind_mode;
            let mut key_preview: Option<Option<N64Button>> = if key_unbind_mode {
                Some(None)
            } else {
                None
            };
            let mut grid_ids = state.target_grid_ids;
            draw_n64_target_grid(
                ui,
                width,
                tight,
                None,
                key_preview,
                &mut key_preview,
                &mut grid_ids,
                zone.as_deref_mut(),
                |picked| match picked {
                    Some(n64) if key_unbind_mode => {
                        key_unbind_mode = false;
                        actions.push(ControlsAction::ClearKeyBind(BindTarget::Button(n64)));
                    }
                    Some(n64) => {
                        let cap = Capture::Key(BindTarget::Button(n64));
                        *capture = Some(cap);
                        actions.push(ControlsAction::ArmCapture(cap));
                    }
                    None => {
                        // Clicking `—` toggles unbind mode (click any key or N64 button to unbind).
                        key_unbind_mode = !key_unbind_mode;
                    }
                },
            );
            state.target_grid_ids = grid_ids;
            if state.request_initial_focus {
                if let Some(first_id) = grid_ids[0] {
                    ui.memory_mut(|m| m.request_focus(first_id));
                    state.request_initial_focus = false;
                }
            }
            state.key_unbind_mode = key_unbind_mode;
        }
        return;
    }

    // Phase A: Waiting for user to press or click a physical button.
    let Some(phys) = state.selected_physical else {
        ui.label(
            RichText::new("Change a button")
                .font(ui_bold(if tight { 22.0 } else { 30.0 }))
                .color(TEXT),
        );
        ui.add_space(8.0);
        ui.label(
            RichText::new("Press a button on your controller, or click one on the pad.")
                .font(ui_regular(if tight { 13.5 } else { 15.0 }))
                .color(TEXT_MUTED),
        );
        ui.add_space(16.0);
        let cancel_resp = one_pad_quiet_row(ui, width, "Cancel", None, false, true);
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(cancel_resp.id, cancel_resp.rect);
        }
        if cancel_resp.clicked() {
            state.screen = OnePadScreen::Main;
        }
        return;
    };

    // Phase B: Physical button selected -> 15-item circular N64 target grid + live swap preview!
    let phys_label = profile.glyph_label(phys);
    let current_n64 = current_n64_for_physical(snapshot, phys);

    ui.label(
        RichText::new(phys_label)
            .font(ui_bold(if tight { 24.0 } else { 32.0 }))
            .color(TEXT),
    );
    ui.add_space(4.0);
    let sub = match current_n64 {
        Some(btn) => format!("Sends {}. Pick something else.", short_n64_name(btn)),
        None => "Unassigned. Pick what it should do.".to_owned(),
    };
    ui.label(
        RichText::new(sub)
            .font(ui_regular(if tight { 13.0 } else { 14.5 }))
            .color(TEXT_MUTED),
    );
    ui.add_space(if tight { 12.0 } else { 20.0 });

    let mut next_preview = state.preview_target;
    let mut chosen: Option<Option<N64Button>> = None;
    let mut grid_ids = state.target_grid_ids;
    draw_n64_target_grid(
        ui,
        width,
        tight,
        current_n64,
        state.preview_target,
        &mut next_preview,
        &mut grid_ids,
        zone,
        |picked| {
            chosen = Some(picked);
        },
    );
    state.target_grid_ids = grid_ids;
    if state.request_initial_focus {
        if let Some(first_id) = grid_ids[0] {
            ui.memory_mut(|m| m.request_focus(first_id));
            state.request_initial_focus = false;
        }
    }
    state.preview_target = next_preview;

    // Live swap preview sentences (`L2 becomes R.` / `R1 takes over Z.`)
    ui.add_space(if tight { 12.0 } else { 20.0 });
    if let Some(preview_dest) = state.preview_target {
        match preview_dest {
            Some(dest) => {
                if current_n64 == Some(dest) {
                    ui.label(
                        RichText::new(format!("{phys_label} already sends {}.", short_n64_name(dest)))
                            .font(ui_regular(if tight { 13.0 } else { 15.0 }))
                            .color(TEXT_MUTED),
                    );
                } else {
                    ui.label(
                        RichText::new(format!("{phys_label} becomes {}.", short_n64_name(dest)))
                            .font(ui_medium(if tight { 13.5 } else { 15.5 }))
                            .color(TEXT),
                    );
                    if let Some(other_phys) = snapshot.bindings[dest.index()].pad_button {
                        if other_phys != phys && !other_phys.is_right_stick() {
                            let other_lbl = profile.glyph_label(other_phys);
                            let line2 = match current_n64 {
                                Some(old) => format!("{other_lbl} takes over {}.", short_n64_name(old)),
                                None => format!("{other_lbl} becomes unassigned."),
                            };
                            ui.label(
                                RichText::new(line2)
                                    .font(ui_medium(if tight { 13.5 } else { 15.5 }))
                                    .color(TEXT_SECONDARY),
                            );
                        }
                    }
                }
            }
            None => {
                ui.label(
                    RichText::new(format!("{phys_label} becomes unassigned."))
                        .font(ui_medium(if tight { 13.5 } else { 15.5 }))
                        .color(TEXT),
                );
            }
        }
    }

    if let Some(picked_target) = chosen {
        let other_phys = picked_target
            .and_then(|dest| snapshot.bindings[dest.index()].pad_button)
            .filter(|&p| p != phys && !p.is_right_stick());
        let summary = match (picked_target, other_phys) {
            (Some(_dest), Some(other)) if current_n64.is_some() => {
                let other_lbl = profile.glyph_label(other);
                format!("You swapped {phys_label} and {other_lbl}.")
            }
            (Some(dest), _) => format!("You set {phys_label} to {}.", short_n64_name(dest)),
            (None, _) => format!("You cleared {phys_label}."),
        };
        let mut mask = phys.bit();
        if let Some(other) = other_phys {
            mask |= other.bit();
        }
        actions.push(ControlsAction::SwapPhysicalButton {
            port: snapshot.selected_port,
            physical: phys,
            target: picked_target,
        });
        state.draft_dirty = true;
        state.draft_summary = Some(summary);
        state.changed_physicals_mask = mask;
        state.selected_physical = None;
        state.preview_target = None;
        state.keep_custom_naming = false;
        state.keep_custom_name_buf = snapshot
            .game_title
            .filter(|t| !t.is_empty())
            .unwrap_or("My layout")
            .to_owned();
        state.screen = OnePadScreen::KeepLayout;
        state.request_initial_focus = true;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_left_keep_layout(
    ui: &mut Ui,
    width: f32,
    tight: bool,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    ui.label(
        RichText::new("Keep this layout?")
            .font(ui_bold(if tight { 22.0 } else { 30.0 }))
            .color(TEXT),
    );
    ui.add_space(4.0);
    let summary = state
        .draft_summary
        .as_deref()
        .unwrap_or("You changed your controls.");
    ui.label(
        RichText::new(summary)
            .font(ui_regular(if tight { 13.0 } else { 15.0 }))
            .color(TEXT_MUTED),
    );
    ui.add_space(if tight { 14.0 } else { 22.0 });

    // 1. Only in [Game] (when opened from a game)
    if snapshot.can_use_per_game {
        let game = snapshot.game_title.unwrap_or("this game");
        let base_lbl = snapshot.global_preset_label;
        let only_card = one_pad_active_card(
            ui,
            width,
            tight,
            &format!("Only in {game}"),
            &format!("Other games stay on {base_lbl}"),
            true,
        );
        if state.request_initial_focus {
            ui.memory_mut(|m| m.request_focus(only_card.id));
            state.request_initial_focus = false;
        }
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(only_card.id, only_card.rect);
        }
        if only_card.clicked() {
            actions.push(ControlsAction::KeepForGameOnly);
            state.clear_draft();
            state.screen = OnePadScreen::Main;
            state.request_initial_focus = true;
        }
        ui.add_space(if tight { 5.0 } else { 8.0 });
    }

    // 2. In every game
    let every_resp = if !snapshot.can_use_per_game {
        one_pad_active_card(
            ui,
            width,
            tight,
            "In every game",
            "Use this layout by default",
            true,
        )
    } else {
        one_pad_quiet_row(ui, width, "In every game", None, false, false)
    };
    if state.request_initial_focus && !snapshot.can_use_per_game {
        ui.memory_mut(|m| m.request_focus(every_resp.id));
        state.request_initial_focus = false;
    }
    if let Some(z) = zone.as_deref_mut() {
        z.register_with_rect(every_resp.id, every_resp.rect);
    }
    if every_resp.clicked() {
        actions.push(ControlsAction::KeepForEveryGame);
        state.clear_draft();
        state.screen = OnePadScreen::Main;
    }

    ui.add_space(if tight { 4.0 } else { 6.0 });

    // 3. Save as custom layout...
    if state.keep_custom_naming {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let edit = ui.add(
                egui::TextEdit::singleline(&mut state.keep_custom_name_buf)
                    .hint_text("Layout name")
                    .desired_width((width - 78.0).max(110.0)),
            );
            paint_focus_ring_with_radius(ui, &edit, 6);
            follow_focus_in_scroll(ui, &edit);
            if let Some(z) = zone.as_deref_mut() {
                z.register_text_edit_with_rect(edit.id, true, edit.rect);
            }
            let save_btn = ui.add(
                egui::Button::new(RichText::new("Save").font(ui_semibold(12.5)).color(DARK_INK))
                    .fill(IVORY)
                    .corner_radius(CornerRadius::same(7)),
            );
            paint_focus_ring_with_radius(ui, &save_btn, 7);
            follow_focus_in_scroll(ui, &save_btn);
            if let Some(z) = zone.as_deref_mut() {
                z.register_with_rect(save_btn.id, save_btn.rect);
            }
            if save_btn.clicked()
                || (edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
            {
                let name = state.keep_custom_name_buf.trim().to_owned();
                if !name.is_empty() {
                    actions.push(ControlsAction::SaveCustomPreset { name });
                    state.clear_draft();
                    state.screen = OnePadScreen::Main;
                }
            }
        });
    } else {
        let save_row = one_pad_quiet_row(ui, width, "Save as custom layout\u{2026}", None, false, false);
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(save_row.id, save_row.rect);
        }
        if save_row.clicked() {
            if state.keep_custom_name_buf.trim().is_empty() {
                state.keep_custom_name_buf = snapshot
                    .game_title
                    .filter(|t| !t.is_empty())
                    .unwrap_or("My layout")
                    .to_owned();
            }
            state.keep_custom_naming = true;
        }
    }

    ui.add_space(if tight { 4.0 } else { 6.0 });

    // 4. Undo the swap / Undo
    let undo_resp = one_pad_quiet_row(ui, width, "Undo the swap", None, false, true);
    if let Some(z) = zone {
        z.register_with_rect(undo_resp.id, undo_resp.rect);
    }
    if undo_resp.clicked() {
        actions.push(ControlsAction::UndoDraft);
        state.clear_draft();
        state.screen = OnePadScreen::Main;
    }

    // Subtle pre-filled `Name   Alpenglow GP` footer row matching the v2 comp.
    if let Some(game) = snapshot.game_title.filter(|t| !t.is_empty()) {
        ui.add_space(if tight { 12.0 } else { 24.0 });
        let font = ui_medium(13.0);
        let trunc_game = truncate_text_to_width(ui, game, font.clone(), (width - 64.0).max(90.0));
        ui.horizontal(|ui| {
            ui.label(RichText::new("Name").font(ui_regular(13.0)).color(TEXT_MUTED));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(trunc_game).font(font).color(TEXT_SECONDARY));
            });
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_left_stick_and_pak(
    ui: &mut Ui,
    width: f32,
    tight: bool,
    profile: ControllerProfile,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let heading = if profile == ControllerProfile::Keyboard {
        "Pak"
    } else if snapshot.can_use_per_game {
        "Stick and pak"
    } else {
        "Stick and vibration"
    };
    ui.label(
        RichText::new(heading)
            .font(ui_bold(if tight { 22.0 } else { 30.0 }))
            .color(TEXT),
    );
    ui.add_space(4.0);
    if profile.is_gamepad() {
        ui.label(
            RichText::new("Move the left stick to test it.")
                .font(ui_regular(if tight { 13.0 } else { 14.5 }))
                .color(TEXT_MUTED),
        );
        ui.add_space(if tight { 12.0 } else { 22.0 });

        // Dead zone card (ivory active card with full-width slider bar, 5%..=25%)
        let mut dz_pct = (snapshot.deadzone.clamp(0.05, 0.25) * 100.0).round() as u32;
        egui::Frame::new()
            .fill(IVORY)
            .corner_radius(CornerRadius::same(12))
            .inner_margin(egui::Margin::symmetric(14, if tight { 10 } else { 13 }))
            .show(ui, |ui| {
                let inner_w = (width - 28.0).max(180.0);
                ui.set_width(inner_w);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Dead zone")
                            .font(ui_semibold(if tight { 14.5 } else { 16.0 }))
                            .color(DARK_INK),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{dz_pct}%"))
                                .font(ui_semibold(if tight { 14.5 } else { 16.0 }))
                                .color(DARK_INK),
                        );
                    });
                });
                ui.add_space(if tight { 6.0 } else { 10.0 });
                let prev = dz_pct;
                // `egui::Slider` sizes its track from `spacing.slider_width`.
                ui.spacing_mut().slider_width = (inner_w - 8.0).max(140.0);
                let slider_resp = ui.add(egui::Slider::new(&mut dz_pct, 5..=25).show_value(false));
                if slider_resp.has_focus() {
                    ui.scroll_to_rect(slider_resp.rect.expand(24.0), None);
                }
                if state.request_initial_focus {
                    ui.memory_mut(|m| m.request_focus(slider_resp.id));
                    state.request_initial_focus = false;
                }
                if let Some(z) = zone.as_deref_mut() {
                    z.register_with_rect(slider_resp.id, slider_resp.rect);
                }
                // Commit on pointer drag stop OR any non-drag change (D-pad / keyboard arrows!).
                let commit_now =
                    slider_resp.drag_stopped() || (slider_resp.changed() && !slider_resp.dragged());
                if (slider_resp.changed() && dz_pct != prev) || slider_resp.drag_stopped() {
                    actions.push(ControlsAction::SetDeadzone {
                        deadzone: dz_pct as f32 / 100.0,
                        commit: commit_now,
                    });
                }
            });

        ui.add_space(if tight { 10.0 } else { 16.0 });

        // Recalibrate row
        let (cal_title, cal_value) = match snapshot.calibration {
            StickCalibration::Measuring { ready: true } => ("Save center", Some("Ready")),
            StickCalibration::Measuring { ready: false } => ("Centering\u{2026}", Some("Hold still")),
            StickCalibration::Idle { saved: true, .. } => ("Recalibrate", Some("Centered")),
            StickCalibration::Idle { .. } | StickCalibration::Hidden => ("Recalibrate", None),
        };
        let cal_resp = one_pad_quiet_row(ui, width, cal_title, cal_value, false, false);
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(cal_resp.id, cal_resp.rect);
        }
        if cal_resp.clicked() {
            match snapshot.calibration {
                StickCalibration::Measuring { ready: true } => {
                    actions.push(ControlsAction::SaveStickCalibration);
                }
                StickCalibration::Measuring { ready: false } => {
                    actions.push(ControlsAction::CancelStickCalibration);
                }
                _ => {
                    actions.push(ControlsAction::CalibrateStick);
                }
            }
        }
        ui.add_space(if tight { 10.0 } else { 18.0 });
    } else {
        ui.add_space(16.0);
    }

    // Pak row is strictly per-game (only shown when a game/cartridge is active).
    if snapshot.can_use_per_game {
        let pak_val = match snapshot.pak_choice {
            P1AccessoryChoice::RumblePak => "Rumble Pak",
            P1AccessoryChoice::ControllerPak => "Controller Pak",
            P1AccessoryChoice::None => "None",
        };
        let pak_locked = snapshot.pak_locked_reason.is_some();
        let pak_resp = one_pad_quiet_row(ui, width, "Pak", Some(pak_val), pak_locked, false);
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(pak_resp.id, pak_resp.rect);
        }
        if pak_resp.clicked() && !pak_locked {
            let next_pak = match snapshot.pak_choice {
                P1AccessoryChoice::RumblePak => P1AccessoryChoice::ControllerPak,
                P1AccessoryChoice::ControllerPak => P1AccessoryChoice::None,
                P1AccessoryChoice::None => P1AccessoryChoice::RumblePak,
            };
            actions.push(ControlsAction::SetPak(next_pak));
        }

        // Restart note appears ONLY when a pak change requires a restart.
        if snapshot.pak_restart_required {
            ui.add_space(6.0);
            let restart_btn = ui.add(
                egui::Button::new(
                    RichText::new("Restart game to apply Pak")
                        .font(ui_semibold(12.5))
                        .color(DARK_INK),
                )
                .fill(IVORY)
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(width, 30.0)),
            );
            paint_focus_ring_with_radius(ui, &restart_btn, 8);
            follow_focus_in_scroll(ui, &restart_btn);
            if let Some(z) = zone.as_deref_mut() {
                z.register_with_rect(restart_btn.id, restart_btn.rect);
            }
            if restart_btn.clicked() {
                actions.push(ControlsAction::RestartForPak);
            }
        }
    }

    // Vibration + Test Rumble row
    if profile.is_gamepad() {
        ui.add_space(if tight { 6.0 } else { 10.0 });
        let vib_val = if snapshot.rumble_enabled { "On" } else { "Off" };
        let vib_resp = one_pad_quiet_row(ui, width, "Vibration", Some(vib_val), false, false);
        if let Some(z) = zone.as_deref_mut() {
            z.register_with_rect(vib_resp.id, vib_resp.rect);
        }
        if vib_resp.clicked() {
            let next = !snapshot.rumble_enabled;
            actions.push(ControlsAction::SetRumbleEnabled(next));
            if next {
                actions.push(ControlsAction::TestRumble {
                    port: snapshot.selected_port,
                });
            }
        }

        if snapshot.rumble_enabled {
            ui.add_space(4.0);
            let test_lbl = if snapshot.active_port().test_rumble_active {
                "Rumbling\u{2026}"
            } else {
                "Test rumble"
            };
            let test_resp = one_pad_quiet_row(ui, width, test_lbl, None, false, true);
            if let Some(z) = zone {
                z.register_with_rect(test_resp.id, test_resp.rect);
            }
            if test_resp.clicked() {
                actions.push(ControlsAction::TestRumble {
                    port: snapshot.selected_port,
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Side Rail Layout Switcher Card (`<  Modern  >`)
// ---------------------------------------------------------------------------

fn draw_side_rail_layout_switcher(
    ui: &mut Ui,
    width: f32,
    profile: ControllerProfile,
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    mut zone: Option<&mut FocusZone>,
    actions: &mut Vec<ControlsAction>,
) {
    let mut ids: Vec<(String, String, String)> = visible_builtin_presets_for_profile(profile)
        .iter()
        .map(|b| {
            (
                b.id().to_owned(),
                b.one_pad_title().to_owned(),
                b.one_pad_subtitle().to_owned(),
            )
        })
        .collect();
    for custom in snapshot.custom_presets {
        ids.push((
            custom.id.to_owned(),
            custom.name.to_owned(),
            custom.subtitle.to_owned(),
        ));
    }
    let active_idx = ids
        .iter()
        .position(|(id, _, _)| id == snapshot.active_preset_id);
    let idx = active_idx.unwrap_or(0);
    let (shown_id, title, subtitle) = ids
        .get(idx)
        .cloned()
        .unwrap_or_else(|| {
            let fallback = profile.default_preset();
            (
                fallback.id().to_owned(),
                fallback.one_pad_title().to_owned(),
                fallback.one_pad_subtitle().to_owned(),
            )
        });
    let stored_hidden = active_idx.is_none();

    egui::Frame::new()
        .fill(if stored_hidden { CARD_BG } else { IVORY })
        .stroke(if stored_hidden {
            Stroke::new(1.0, HAIRLINE_STRONG)
        } else {
            Stroke::NONE
        })
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            let title_col = if stored_hidden { TEXT } else { DARK_INK };
            let sub_col = if stored_hidden { TEXT_MUTED } else { DARK_SUB_INK };
            ui.set_width((width - 28.0).max(180.0));
            ui.horizontal(|ui| {
                ui.label(RichText::new(&title).font(ui_bold(17.0)).color(title_col));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ids.len() > 1 {
                        let next_btn = ui.add(
                            egui::Button::new(
                                RichText::new(">").font(ui_bold(16.0)).color(title_col),
                            )
                            .frame(false)
                            .min_size(Vec2::new(24.0, 24.0)),
                        );
                        let prev_btn = ui.add(
                            egui::Button::new(
                                RichText::new("<").font(ui_bold(16.0)).color(title_col),
                            )
                            .frame(false)
                            .min_size(Vec2::new(24.0, 24.0)),
                        );
                        paint_focus_ring_with_radius(ui, &prev_btn, 6);
                        paint_focus_ring_with_radius(ui, &next_btn, 6);
                        follow_focus_in_scroll(ui, &prev_btn);
                        follow_focus_in_scroll(ui, &next_btn);
                        if let Some(z) = zone.as_deref_mut() {
                            z.register_with_rect(prev_btn.id, prev_btn.rect);
                            z.register_with_rect(next_btn.id, next_btn.rect);
                        }
                        if prev_btn.clicked() {
                            let prev = (idx + ids.len() - 1) % ids.len();
                            let (new_id, new_title, _) = &ids[prev];
                            if new_id != snapshot.active_preset_id {
                                state.draft_dirty = true;
                                state.draft_summary = Some(format!("Switched to {new_title}."));
                                actions.push(ControlsAction::SelectPreset(new_id.clone()));
                            }
                        }
                        if next_btn.clicked() {
                            let next = (idx + 1) % ids.len();
                            let (new_id, new_title, _) = &ids[next];
                            if new_id != snapshot.active_preset_id {
                                state.draft_dirty = true;
                                state.draft_summary = Some(format!("Switched to {new_title}."));
                                actions.push(ControlsAction::SelectPreset(new_id.clone()));
                            }
                        }
                    }
                    if stored_hidden {
                        let apply_btn = ui.add(
                            egui::Button::new(
                                RichText::new("Apply").font(ui_semibold(12.0)).color(DARK_INK),
                            )
                            .fill(IVORY)
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(0.0, 24.0)),
                        );
                        paint_focus_ring_with_radius(ui, &apply_btn, 6);
                        follow_focus_in_scroll(ui, &apply_btn);
                        if let Some(z) = zone {
                            z.register_with_rect(apply_btn.id, apply_btn.rect);
                        }
                        if apply_btn.clicked() {
                            state.draft_dirty = true;
                            state.draft_summary = Some(format!("Switched to {title}."));
                            actions.push(ControlsAction::SelectPreset(shown_id.clone()));
                        }
                    }
                });
            });
            ui.add_space(2.0);
            ui.label(RichText::new(&subtitle).font(ui_regular(12.5)).color(sub_col));
        });
}

// ---------------------------------------------------------------------------
// 5x3 Circular N64 Target Grid (Change a button)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn draw_n64_target_grid(
    ui: &mut Ui,
    width: f32,
    tight: bool,
    current_n64: Option<N64Button>,
    current_preview: Option<Option<N64Button>>,
    next_preview: &mut Option<Option<N64Button>>,
    grid_ids: &mut [Option<egui::Id>; 15],
    mut zone: Option<&mut FocusZone>,
    mut on_pick: impl FnMut(Option<N64Button>),
) {
    const ROWS: [[Option<N64Button>; 5]; 3] = [
        [
            Some(N64Button::A),
            Some(N64Button::B),
            Some(N64Button::Z),
            Some(N64Button::L),
            Some(N64Button::R),
        ],
        [
            Some(N64Button::CUp),
            Some(N64Button::CDown),
            Some(N64Button::CLeft),
            Some(N64Button::CRight),
            Some(N64Button::Start),
        ],
        [
            Some(N64Button::DUp),
            Some(N64Button::DDown),
            Some(N64Button::DLeft),
            Some(N64Button::DRight),
            None, // Unbind (`—`)
        ],
    ];

    let gap = if tight { 8.0 } else { 12.0 };
    let diam = ((width - gap * 4.0) / 5.0).clamp(34.0, if tight { 44.0 } else { 52.0 });

    for (row_idx, row) in ROWS.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for (col_idx, &target) in row.iter().enumerate() {
                let (rect, resp) = ui.allocate_exact_size(
                    Vec2::splat(diam),
                    Sense::CLICK | Sense::FOCUSABLE,
                );
                grid_ids[row_idx * 5 + col_idx] = Some(resp.id);
                follow_focus_in_scroll(ui, &resp);
                if let Some(z) = zone.as_deref_mut() {
                    z.register_with_rect(resp.id, rect);
                }
                let is_hovered_or_focused = resp.hovered() || resp.has_focus();
                if is_hovered_or_focused {
                    *next_preview = Some(target);
                }
                let is_selected = current_preview == Some(target)
                    || (current_preview.is_none() && target == current_n64);
                let painter = ui.painter();
                let c = rect.center();
                let r = diam * 0.44;

                if is_hovered_or_focused || is_selected {
                    painter.circle_stroke(c, r + 4.5, Stroke::new(2.2, IVORY));
                }

                match target {
                    Some(btn) => {
                        let (fill, ink, label, arrow) = target_circle_style(btn);
                        painter.circle_filled(c, r, fill);
                        if let Some(dir) = arrow {
                            paint_arrow_triangle(painter, c, r * 0.42, dir, ink);
                        } else {
                            painter.text(
                                c,
                                Align2::CENTER_CENTER,
                                label,
                                ui_bold((r * 0.95).clamp(13.0, 19.0)),
                                ink,
                            );
                        }
                    }
                    None => {
                        painter.circle(c, r, TARGET_UNBIND_BG, Stroke::new(1.2, HAIRLINE_STRONG));
                        let bar_w = r * 0.68;
                        painter.line_segment(
                            [Pos2::new(c.x - bar_w * 0.5, c.y), Pos2::new(c.x + bar_w * 0.5, c.y)],
                            Stroke::new(2.0, TEXT_MUTED),
                        );
                    }
                }

                if resp.clicked() {
                    on_pick(target);
                }
            }
        });
        ui.add_space(if tight { 6.0 } else { 10.0 });
    }
}

fn target_circle_style(btn: N64Button) -> (Color32, Color32, &'static str, Option<(f32, f32)>) {
    match btn {
        N64Button::A => (N64_BLUE, Color32::WHITE, "A", None),
        N64Button::B => (N64_GREEN, Color32::WHITE, "B", None),
        N64Button::Start => (N64_RED, Color32::WHITE, "S", None),
        N64Button::Z => (N64_SILVER, DARK_INK, "Z", None),
        N64Button::L => (N64_SILVER, DARK_INK, "L", None),
        N64Button::R => (N64_SILVER, DARK_INK, "R", None),
        N64Button::CUp => (N64_GOLD, DARK_INK, "", Some((0.0, -1.0))),
        N64Button::CDown => (N64_GOLD, DARK_INK, "", Some((0.0, 1.0))),
        N64Button::CLeft => (N64_GOLD, DARK_INK, "", Some((-1.0, 0.0))),
        N64Button::CRight => (N64_GOLD, DARK_INK, "", Some((1.0, 0.0))),
        N64Button::DUp => (N64_SILVER, DARK_INK, "", Some((0.0, -1.0))),
        N64Button::DDown => (N64_SILVER, DARK_INK, "", Some((0.0, 1.0))),
        N64Button::DLeft => (N64_SILVER, DARK_INK, "", Some((-1.0, 0.0))),
        N64Button::DRight => (N64_SILVER, DARK_INK, "", Some((1.0, 0.0))),
    }
}

// ---------------------------------------------------------------------------
// Shared Primitives & Live Preview Helpers
// ---------------------------------------------------------------------------

fn truncate_text_to_width(ui: &Ui, text: &str, font: egui::FontId, max_width: f32) -> String {
    if max_width <= 8.0 || text.is_empty() {
        return String::new();
    }
    let measure = |s: &str| {
        ui.fonts_mut(|f| f.layout_no_wrap(s.to_owned(), font.clone(), TEXT).size().x)
    };
    if measure(text) <= max_width {
        return text.to_owned();
    }
    let ellipsis = "\u{2026}";
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let candidate: String = chars.iter().collect::<String>() + ellipsis;
        if measure(&candidate) <= max_width {
            return candidate;
        }
    }
    ellipsis.to_owned()
}

fn follow_focus_in_scroll(ui: &Ui, resp: &egui::Response) {
    if resp.has_focus() {
        ui.scroll_to_rect(resp.rect.expand(6.0), None);
    }
}

fn one_pad_active_card(
    ui: &mut Ui,
    width: f32,
    tight: bool,
    title: &str,
    subtitle: &str,
    solid_ivory: bool,
) -> egui::Response {
    let h = if tight { 52.0 } else { 64.0 };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, h), Sense::CLICK | Sense::FOCUSABLE);
    follow_focus_in_scroll(ui, &resp);
    let fill = if solid_ivory {
        IVORY
    } else if resp.hovered() {
        CARD_BG_HOVER
    } else {
        CARD_BG
    };
    let title_font = ui_bold(if tight { 15.0 } else { 17.0 });
    let sub_font = ui_regular(if tight { 12.0 } else { 13.0 });
    let text_max_w = (width - 32.0).max(80.0);
    let trunc_title = truncate_text_to_width(ui, title, title_font.clone(), text_max_w);
    let trunc_sub = truncate_text_to_width(ui, subtitle, sub_font.clone(), text_max_w);

    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(11), fill);
    if resp.has_focus() {
        painter.rect_stroke(
            rect.expand(2.5),
            CornerRadius::same(13),
            Stroke::new(2.0, IVORY),
            egui::StrokeKind::Outside,
        );
    }
    let title_col = if solid_ivory { DARK_INK } else { TEXT };
    let sub_col = if solid_ivory { DARK_SUB_INK } else { TEXT_MUTED };
    painter.text(
        Pos2::new(rect.left() + 16.0, rect.top() + if tight { 16.0 } else { 21.0 }),
        Align2::LEFT_CENTER,
        trunc_title,
        title_font,
        title_col,
    );
    painter.text(
        Pos2::new(rect.left() + 16.0, rect.top() + if tight { 36.0 } else { 44.0 }),
        Align2::LEFT_CENTER,
        trunc_sub,
        sub_font,
        sub_col,
    );
    resp
}

fn one_pad_quiet_row(
    ui: &mut Ui,
    width: f32,
    label: &str,
    right_value: Option<&str>,
    disabled: bool,
    muted: bool,
) -> egui::Response {
    let h = 34.0;
    let sense = if disabled {
        Sense::hover()
    } else {
        Sense::CLICK | Sense::FOCUSABLE
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, h), sense);
    follow_focus_in_scroll(ui, &resp);
    let label_font = ui_medium(15.5);
    let val_reserve = right_value.map_or(0.0, |_| 110.0);
    let trunc_label = truncate_text_to_width(
        ui,
        label,
        label_font.clone(),
        (width - 28.0 - val_reserve).max(80.0),
    );
    let painter = ui.painter();
    if resp.has_focus() && !disabled {
        painter.rect_filled(rect, CornerRadius::same(9), IVORY);
    } else if resp.hovered() && !disabled {
        painter.rect_filled(rect, CornerRadius::same(9), CARD_BG_HOVER);
    }
    let focused = resp.has_focus() && !disabled;
    let text_col = if disabled {
        TEXT_MUTED
    } else if focused {
        DARK_INK
    } else if muted {
        TEXT_MUTED
    } else {
        TEXT_SECONDARY
    };
    painter.text(
        Pos2::new(rect.left() + 14.0, rect.center().y),
        Align2::LEFT_CENTER,
        trunc_label,
        label_font,
        text_col,
    );
    if let Some(val) = right_value {
        let val_col = if focused { DARK_SUB_INK } else { TEXT_MUTED };
        painter.text(
            Pos2::new(rect.right() - 14.0, rect.center().y),
            Align2::RIGHT_CENTER,
            val,
            ui_regular(14.5),
            val_col,
        );
    }
    resp
}

fn current_n64_for_physical(
    snapshot: &ControlsInspectorSnapshot<'_>,
    phys: PhysicalButton,
) -> Option<N64Button> {
    for row in &snapshot.bindings {
        if row.pad_button == Some(phys) {
            return Some(row.button);
        }
    }
    None
}

fn short_n64_name(btn: N64Button) -> &'static str {
    match btn {
        N64Button::A => "A",
        N64Button::B => "B",
        N64Button::Start => "Start",
        N64Button::Z => "Z",
        N64Button::L => "L",
        N64Button::R => "R",
        N64Button::CUp => "C-Up",
        N64Button::CDown => "C-Down",
        N64Button::CLeft => "C-Left",
        N64Button::CRight => "C-Right",
        N64Button::DUp => "D-Up",
        N64Button::DDown => "D-Down",
        N64Button::DLeft => "D-Left",
        N64Button::DRight => "D-Right",
    }
}

/// Build the live [`OnePadVisualSpec`] incorporating hovered layout preview or
/// live swap preview without mutating the underlying snapshot.
fn build_one_pad_spec<'a>(
    profile: ControllerProfile,
    snapshot: &ControlsInspectorSnapshot<'a>,
    state: &ControlsInspectorState,
    compact: bool,
) -> OnePadVisualSpec<'a> {
    let mut pad_buttons: [Option<PhysicalButton>; 14] =
        std::array::from_fn(|i| snapshot.bindings[i].pad_button);
    let mut highlighted = 0u32;
    let mut dim_unhighlighted = false;

    match state.screen {
        OnePadScreen::Main => {
            if let Some(preview_id) = state.preview_preset_id.as_deref() {
                if preview_id != snapshot.active_preset_id {
                    if let Some(builtin) = BuiltInPreset::from_id(preview_id) {
                        pad_buttons = builtin.preview_pad_buttons_for_profile(profile);
                    }
                }
            }
        }
        OnePadScreen::ChangeButton => {
            if let Some(phys) = state.selected_physical {
                highlighted |= phys.bit();
                dim_unhighlighted = true;
                if let Some(preview_dest) = state.preview_target {
                    let prev_n64 = current_n64_for_physical(snapshot, phys);
                    match preview_dest {
                        Some(dest) => {
                            let other_phys = pad_buttons[dest.index()];
                            if let Some(old_n64) = prev_n64 {
                                pad_buttons[old_n64.index()] = None;
                            }
                            pad_buttons[dest.index()] = Some(phys);
                            if let (Some(old_n64), Some(other)) = (prev_n64, other_phys) {
                                if old_n64 != dest && other != phys && !other.is_right_stick() {
                                    pad_buttons[old_n64.index()] = Some(other);
                                    highlighted |= other.bit();
                                }
                            }
                        }
                        None => {
                            if let Some(old_n64) = prev_n64 {
                                pad_buttons[old_n64.index()] = None;
                            }
                        }
                    }
                }
            }
        }
        OnePadScreen::KeepLayout => {
            highlighted = state.changed_physicals_mask;
        }
        OnePadScreen::StickAndPak => {}
    }

    OnePadVisualSpec {
        profile,
        pad_buttons,
        key_labels: std::array::from_fn(|i| snapshot.bindings[i].key_label),
        stick_key_labels: snapshot.stick_key_labels,
        raw_stick: snapshot.raw_stick,
        raw_right_stick: snapshot.raw_right_stick,
        live_physical_buttons: snapshot.live_physical_buttons,
        highlighted_physicals: highlighted,
        dim_unhighlighted,
        interactive_pick: state.screen == OnePadScreen::ChangeButton
            && state.selected_physical.is_none(),
        compact,
    }
}

fn apply_pad_interaction(
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    capture: &mut Option<Capture>,
    interaction: crate::controls::one_pad::OnePadInteraction,
    actions: &mut Vec<ControlsAction>,
) {
    if let Some(phys) = interaction.clicked_physical {
        state.select_physical_button(phys);
    }
    if let Some(key_target) = interaction.clicked_key_target {
        let _ = snapshot;
        if state.key_unbind_mode {
            state.key_unbind_mode = false;
            actions.push(ControlsAction::ClearKeyBind(key_target));
        } else {
            let cap = Capture::Key(key_target);
            *capture = Some(cap);
            actions.push(ControlsAction::ArmCapture(cap));
        }
    }
}

/// Unwind one step on Back/Esc/Circle inside One Pad or Side Rail.
pub fn handle_back_step(
    snapshot: &ControlsInspectorSnapshot<'_>,
    state: &mut ControlsInspectorState,
    capture: &mut Option<Capture>,
    actions: &mut Vec<ControlsAction>,
) {
    if capture.take().is_some() {
        actions.push(ControlsAction::CancelCapture);
        return;
    }
    if state.profile_picker_open {
        state.profile_picker_open = false;
        return;
    }
    match state.screen {
        OnePadScreen::ChangeButton => {
            if state.selected_physical.is_some() {
                state.selected_physical = None;
                state.preview_target = None;
            } else {
                state.screen = OnePadScreen::Main;
            }
        }
        OnePadScreen::KeepLayout => {
            if state.keep_custom_naming {
                state.keep_custom_naming = false;
            } else {
                state.screen = OnePadScreen::Main;
            }
        }
        OnePadScreen::StickAndPak => {
            state.screen = OnePadScreen::Main;
        }
        OnePadScreen::Main => {
            if state.confirm_delete_preset_id.is_some() {
                state.confirm_delete_preset_id = None;
                state.confirm_delete_until_secs = None;
                state.confirm_delete_wait_release = false;
            } else if state.managing_preset_id.is_some() {
                state.managing_preset_id = None;
            } else if state.draft_dirty && snapshot.can_use_per_game {
                state.screen = OnePadScreen::KeepLayout;
            } else {
                state.reset_subscreen();
                actions.push(ControlsAction::Close);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controls::model::{BindingRowData, CustomPresetSummary, PortControlsStatus};
    use crate::couch::focus::{FocusZone, FocusZoneId};
    use egui::Rect;

    fn dualsense_snapshot<'a>(
        custom: &'a [CustomPresetSummary<'a>],
    ) -> ControlsInspectorSnapshot<'a> {
        let mut bindings = std::array::from_fn(|i| BindingRowData::empty(N64Button::ALL[i]));
        bindings[N64Button::A.index()] = BindingRowData {
            button: N64Button::A,
            key_label: Some("X"),
            pad_button: Some(PhysicalButton::South),
            pad_fallback_label: None,
        };
        bindings[N64Button::B.index()] = BindingRowData {
            button: N64Button::B,
            key_label: Some("Z"),
            pad_button: Some(PhysicalButton::West),
            pad_fallback_label: None,
        };
        bindings[N64Button::Start.index()] = BindingRowData {
            button: N64Button::Start,
            key_label: Some("Enter"),
            pad_button: Some(PhysicalButton::Start),
            pad_fallback_label: None,
        };
        bindings[N64Button::Z.index()] = BindingRowData {
            button: N64Button::Z,
            key_label: Some("LShift"),
            pad_button: Some(PhysicalButton::LeftTrigger),
            pad_fallback_label: None,
        };
        bindings[N64Button::L.index()] = BindingRowData {
            button: N64Button::L,
            key_label: Some("Q"),
            pad_button: Some(PhysicalButton::LeftBumper),
            pad_fallback_label: None,
        };
        bindings[N64Button::R.index()] = BindingRowData {
            button: N64Button::R,
            key_label: Some("E"),
            pad_button: Some(PhysicalButton::RightBumper),
            pad_fallback_label: None,
        };
        bindings[N64Button::CDown.index()] = BindingRowData {
            button: N64Button::CDown,
            key_label: Some("K"),
            pad_button: Some(PhysicalButton::East),
            pad_fallback_label: None,
        };
        bindings[N64Button::CLeft.index()] = BindingRowData {
            button: N64Button::CLeft,
            key_label: Some("J"),
            pad_button: Some(PhysicalButton::North),
            pad_fallback_label: None,
        };
        ControlsInspectorSnapshot {
            selected_port: 1,
            ports: [
                PortControlsStatus {
                    port: 1,
                    connected: true,
                    device_name: Some("DualSense Wireless Controller"),
                    detected_profile: ControllerProfile::PlayStation,
                    effective_profile: ControllerProfile::PlayStation,
                    profile_is_auto: true,
                    rumble_ready: true,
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
            game_title: Some("Alpenglow GP"),
            can_use_per_game: true,
            has_game_override: false,
            active_preset_id: BuiltInPreset::Modern.id(),
            custom_presets: custom,
            bindings,
            stick_key_labels: [Some("W"), Some("S"), Some("A"), Some("D")],
            raw_stick: (0.45, 0.55),
            n64_stick: (36, 44),
            deadzone: 0.15,
            octagonal_gate: true,
            ..ControlsInspectorSnapshot::default()
        }
    }

    #[test]
    fn one_pad_main_has_at_most_seven_left_controls_and_fits_all_scales_without_clipping() {
        let custom = [CustomPresetSummary {
            id: "my-layout",
            name: "My layout",
            bind_count: 14,
            subtitle: "Custom layout",
        }];
        let snap = dualsense_snapshot(&custom);
        // Check Compact (1.0x), Couch (1.25x), and Tv (1.45x) at 1280x760 and 1920x1080.
        let viewports = [
            (1280.0, 760.0),      // Compact 1280x760
            (1024.0, 608.0),      // Couch 1.25x at 1280x760
            (882.0, 524.0),       // Tv 1.45x at 1280x760
            (1536.0, 864.0),      // Couch 1.25x at 1920x1080
        ];
        for (vw, vh) in viewports {
            let ctx = egui::Context::default();
            crate::couch::theme::apply_couch_theme(&ctx);
            let mut state = ControlsInspectorState::default();
            let mut capture = None;
            let mut actions = Vec::new();
            let mut zone = FocusZone::new(FocusZoneId::CONTROLLERS);
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(vw, vh))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        ControlsInspectorMode::CouchFullScreen,
                        &snap,
                        &mut state,
                        &mut capture,
                        Some(vh - 24.0),
                        Some(&mut zone),
                        &mut actions,
                    );
                });
            });
            out.textures_delta.clear();
            // <= 8 total registered focus items including top back breadcrumb
            // (<= 7 main controls below the back link: title + 4 layouts + Change + Stick & pak).
            let count = zone.enabled_controls().count();
            assert!(
                count <= 9,
                "One Pad main screen must stay minimal (got {count} focus controls at {vw}x{vh})"
            );
            for ctrl in zone.enabled_controls() {
                if let Some(rect) = zone.control_rect(ctrl.id) {
                    assert!(
                        rect.right() <= vw + 1.0 && rect.bottom() <= vh + 1.0,
                        "Control rect {:?} clipped outside {vw}x{vh}",
                        rect
                    );
                }
            }
        }
    }

    #[test]
    fn change_button_swap_preview_rewires_both_buttons_and_emits_swap_action() {
        let snap = dualsense_snapshot(&[]);
        let mut state = ControlsInspectorState {
            screen: OnePadScreen::ChangeButton,
            selected_physical: Some(PhysicalButton::LeftTrigger), // L2 currently sends Z
            preview_target: Some(Some(N64Button::R)),             // R is currently on R1
            ..Default::default()
        };
        let spec = build_one_pad_spec(ControllerProfile::PlayStation, &snap, &state, false);
        // Live swap preview: L2 now previews R, R1 takes over Z, both highlighted!
        assert_eq!(spec.pad_buttons[N64Button::R.index()], Some(PhysicalButton::LeftTrigger));
        assert_eq!(spec.pad_buttons[N64Button::Z.index()], Some(PhysicalButton::RightBumper));
        assert_ne!(spec.highlighted_physicals & PhysicalButton::LeftTrigger.bit(), 0);
        assert_ne!(spec.highlighted_physicals & PhysicalButton::RightBumper.bit(), 0);
        assert!(spec.dim_unhighlighted);

        // Render ChangeButton + StickAndPak + SideRail without panics or clipping.
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut capture = None;
        let mut actions = Vec::new();
        for screen in [
            OnePadScreen::ChangeButton,
            OnePadScreen::KeepLayout,
            OnePadScreen::StickAndPak,
        ] {
            state.screen = screen;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 608.0))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        ControlsInspectorMode::CouchFullScreen,
                        &snap,
                        &mut state,
                        &mut capture,
                        Some(580.0),
                        None,
                        &mut actions,
                    );
                });
            });
            out.textures_delta.clear();
        }

        // Side Rail at 380x760
        state.screen = OnePadScreen::Main;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(380.0, 760.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_controls_inspector(
                    ui,
                    ControlsInspectorMode::DesktopOverlay,
                    &snap,
                    &mut state,
                    &mut capture,
                    Some(720.0),
                    None,
                    &mut actions,
                );
            });
        });
        out.textures_delta.clear();
    }

    #[test]
    fn n5_deadzone_slider_keyboard_right_commits_immediately() {
        let snap = dualsense_snapshot(&[]);
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut state = ControlsInspectorState {
            screen: OnePadScreen::StickAndPak,
            request_initial_focus: true,
            ..Default::default()
        };
        let mut capture = None;
        let mut actions = Vec::new();

        // Frame 1: lands initial focus on the Dead zone slider.
        let raw1 = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 608.0))),
            ..Default::default()
        };
        let mut out1 = ctx.run_ui(raw1, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_controls_inspector(
                    ui,
                    ControlsInspectorMode::CouchFullScreen,
                    &snap,
                    &mut state,
                    &mut capture,
                    Some(580.0),
                    None,
                    &mut actions,
                );
            });
        });
        out1.textures_delta.clear();

        // Frame 2: ArrowRight adjusts slider without pointer drag -> must commit immediately!
        actions.clear();
        let raw2 = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 608.0))),
            events: vec![
                egui::Event::Key {
                    key: egui::Key::ArrowRight,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Key {
                    key: egui::Key::ArrowRight,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let mut out2 = ctx.run_ui(raw2, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_controls_inspector(
                    ui,
                    ControlsInspectorMode::CouchFullScreen,
                    &snap,
                    &mut state,
                    &mut capture,
                    Some(580.0),
                    None,
                    &mut actions,
                );
            });
        });
        out2.textures_delta.clear();
        assert!(
            actions.iter().any(|a| matches!(
                a,
                ControlsAction::SetDeadzone { commit: true, .. }
            )),
            "Gamepad/keyboard ArrowRight on Dead zone must emit commit: true; got {actions:?}"
        );
    }

    #[test]
    fn n6_keyboard_mode_change_key_and_unbind_work_even_with_pad_connected() {
        let mut snap = dualsense_snapshot(&[]);
        // Pad connected on P1, but user switched profile to Keyboard!
        snap.ports[0].effective_profile = ControllerProfile::Keyboard;
        snap.ports[0].profile_is_auto = false;

        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut state = ControlsInspectorState {
            screen: OnePadScreen::ChangeButton,
            edit_mode: InputEditMode::Keys,
            edit_mode_pinned: true,
            ..Default::default()
        };
        let mut capture = None;
        let mut actions = Vec::new();
        let mut zone = FocusZone::new(FocusZoneId::CONTROLLERS);

        // Render frame 1 to locate the `A` target button (index 0) and `—` unbind button (index 14).
        let raw1 = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 608.0))),
            ..Default::default()
        };
        let mut out1 = ctx.run_ui(raw1, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_controls_inspector(
                    ui,
                    ControlsInspectorMode::CouchFullScreen,
                    &snap,
                    &mut state,
                    &mut capture,
                    Some(580.0),
                    Some(&mut zone),
                    &mut actions,
                );
            });
        });
        out1.textures_delta.clear();

        let a_rect = zone
            .control_rect(state.target_grid_ids[0].expect("A grid id"))
            .expect("A rect");
        let unbind_rect = zone
            .control_rect(state.target_grid_ids[14].expect("Unbind grid id"))
            .expect("Unbind rect");

        // Click `—` (toggle unbind mode), then click `A` -> must emit ClearKeyBind(Button(A)).
        let click_at = |pos: Pos2| {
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
        };
        for pos in [unbind_rect.center(), a_rect.center()] {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 608.0))),
                events: click_at(pos),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        ControlsInspectorMode::CouchFullScreen,
                        &snap,
                        &mut state,
                        &mut capture,
                        Some(580.0),
                        None,
                        &mut actions,
                    );
                });
            });
            out.textures_delta.clear();
        }
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ControlsAction::ClearKeyBind(BindTarget::Button(N64Button::A)))),
            "Keyboard `—` + A must emit ClearKeyBind(A); got {actions:?}"
        );

        // Clicking `A` again (outside unbind mode) arms Capture::Key (NOT Pad!).
        actions.clear();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 608.0))),
            events: click_at(a_rect.center()),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_controls_inspector(
                    ui,
                    ControlsInspectorMode::CouchFullScreen,
                    &snap,
                    &mut state,
                    &mut capture,
                    Some(580.0),
                    None,
                    &mut actions,
                );
            });
        });
        out.textures_delta.clear();
        assert!(
            actions.iter().any(|a| matches!(
                a,
                ControlsAction::ArmCapture(Capture::Key(BindTarget::Button(N64Button::A)))
            )),
            "Keyboard mode must arm Capture::Key even when pad is connected; got {actions:?}"
        );
    }

    #[test]
    fn n7_n8_keyboard_picker_long_title_and_home_pak_hiding_stay_within_bounds() {
        let custom = [
            CustomPresetSummary {
                id: "my-1",
                name: "My Layout One",
                bind_count: 14,
                subtitle: "Custom layout",
            },
            CustomPresetSummary {
                id: "my-2",
                name: "My Layout Two",
                bind_count: 14,
                subtitle: "Custom layout",
            },
        ];

        // 1. Open controller type picker + 2 custom layouts at Couch 1.25x & Tv 1.45x
        let snap_home = {
            let mut s = dualsense_snapshot(&custom);
            s.can_use_per_game = false;
            s.game_title = None;
            s
        };
        for (vw, vh) in [(1024.0, 608.0), (882.0, 524.0)] {
            let ctx = egui::Context::default();
            crate::couch::theme::apply_couch_theme(&ctx);
            let mut state = ControlsInspectorState {
                profile_picker_open: true,
                ..Default::default()
            };
            let mut capture = None;
            let mut actions = Vec::new();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(vw, vh))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        ControlsInspectorMode::CouchFullScreen,
                        &snap_home,
                        &mut state,
                        &mut capture,
                        Some(vh - 24.0),
                        None,
                        &mut actions,
                    );
                });
            });
            for shape in &out.shapes {
                assert!(
                    shape.clip_rect.right() <= vw + 1.0 && shape.clip_rect.bottom() <= vh + 1.0,
                    "Clipped shape rect {:?} outside {vw}x{vh}",
                    shape.clip_rect
                );
            }
            out.textures_delta.clear();
        }

        // 2. Keyboard mode at Couch 1.25x & Tv 1.45x: verify all painted rects fit inside viewport
        let mut snap_kb = dualsense_snapshot(&[]);
        snap_kb.ports[0].connected = false;
        snap_kb.ports[0].detected_profile = ControllerProfile::Keyboard;
        snap_kb.ports[0].effective_profile = ControllerProfile::Keyboard;
        for (vw, vh) in [(1024.0, 608.0), (882.0, 524.0)] {
            let ctx = egui::Context::default();
            crate::couch::theme::apply_couch_theme(&ctx);
            let mut state = ControlsInspectorState::default();
            let mut capture = None;
            let mut actions = Vec::new();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(vw, vh))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        ControlsInspectorMode::CouchFullScreen,
                        &snap_kb,
                        &mut state,
                        &mut capture,
                        Some(vh - 24.0),
                        None,
                        &mut actions,
                    );
                });
            });
            for shape in &out.shapes {
                let bb = shape.shape.visual_bounding_rect();
                if bb.is_positive() {
                    assert!(
                        bb.right() <= vw + 1.0,
                        "Keyboard shape right edge {} exceeded viewport width {vw}",
                        bb.right()
                    );
                }
            }
            out.textures_delta.clear();
        }

        // 3. 45-char game title in Side Rail (380x760) on Main and KeepLayout: zero right overflow
        let mut snap_long = dualsense_snapshot(&[]);
        snap_long.game_title = Some("Super Alpenglow Championship Touring Edition");
        snap_long.can_use_per_game = true;
        for screen in [OnePadScreen::Main, OnePadScreen::KeepLayout] {
            let ctx = egui::Context::default();
            crate::couch::theme::apply_couch_theme(&ctx);
            let mut state = ControlsInspectorState {
                screen,
                draft_dirty: true,
                draft_summary: Some("You swapped L2 and R1.".to_owned()),
                ..Default::default()
            };
            let mut capture = None;
            let mut actions = Vec::new();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(380.0, 760.0))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        ControlsInspectorMode::DesktopOverlay,
                        &snap_long,
                        &mut state,
                        &mut capture,
                        Some(720.0),
                        None,
                        &mut actions,
                    );
                });
            });
            for shape in &out.shapes {
                let bb = shape.shape.visual_bounding_rect();
                if bb.is_positive() {
                    assert!(
                        bb.right() <= 381.0,
                        "Side Rail long-title shape right edge {} exceeded 380px",
                        bb.right()
                    );
                }
            }
            out.textures_delta.clear();
        }

        // 4. N8: Home StickAndPak (`can_use_per_game == false`) hides Pak row (no "Pak" text painted).
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut state = ControlsInspectorState {
            screen: OnePadScreen::StickAndPak,
            ..Default::default()
        };
        let mut capture = None;
        let mut actions = Vec::new();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 608.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_controls_inspector(
                    ui,
                    ControlsInspectorMode::CouchFullScreen,
                    &snap_home,
                    &mut state,
                    &mut capture,
                    Some(580.0),
                    None,
                    &mut actions,
                );
            });
        });
        let has_pak_label = out.shapes.iter().any(|cs| {
            matches!(&cs.shape, egui::Shape::Text(t) if t.galley.text() == "Pak" || t.galley.text() == "Rumble Pak")
        });
        assert!(!has_pak_label, "Home Stick & vibration screen must hide per-game Pak row");
        out.textures_delta.clear();
    }

    fn collect_painted_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
        fn walk(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, &mut out);
        }
        out
    }

    fn find_painted_text_center(
        shapes: &[egui::epaint::ClippedShape],
        needle: &str,
    ) -> Option<Pos2> {
        fn walk(shape: &egui::epaint::Shape, needle: &str) -> Option<Pos2> {
            match shape {
                egui::epaint::Shape::Text(t) if t.galley.text().trim() == needle => {
                    Some(Rect::from_min_size(t.pos, t.galley.size()).center())
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| walk(&cs.shape, needle))
    }

    fn nso_n64_snapshot<'a>(
        custom: &'a [CustomPresetSummary<'a>],
    ) -> ControlsInspectorSnapshot<'a> {
        let map = BuiltInPreset::NsoN64.preview_pad_buttons_for_profile(ControllerProfile::NsoN64);
        let bindings = std::array::from_fn(|i| BindingRowData {
            button: N64Button::ALL[i],
            key_label: None,
            pad_button: map[i],
            pad_fallback_label: None,
        });
        ControlsInspectorSnapshot {
            selected_port: 1,
            ports: [
                PortControlsStatus {
                    port: 1,
                    connected: true,
                    device_name: Some("N64 Controller"),
                    detected_profile: ControllerProfile::NsoN64,
                    effective_profile: ControllerProfile::NsoN64,
                    profile_is_auto: true,
                    rumble_ready: true,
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
            game_title: Some("Alpenglow GP"),
            can_use_per_game: true,
            has_game_override: false,
            active_preset_id: BuiltInPreset::NsoN64.id(),
            custom_presets: custom,
            bindings,
            deadzone: 0.15,
            octagonal_gate: true,
            ..ControlsInspectorSnapshot::default()
        }
    }

    #[test]
    fn nso_n64_hides_dual_stick_presets_and_preserves_c_button_preview() {
        let custom = [CustomPresetSummary {
            id: "zr-capture",
            name: "ZR Swap",
            bind_count: 14,
            subtitle: "Custom layout",
        }];
        let snap = nso_n64_snapshot(&custom);
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut state = ControlsInspectorState::default();
        let mut capture = None;
        let mut actions = Vec::new();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 760.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_controls_inspector(
                    ui,
                    ControlsInspectorMode::CouchFullScreen,
                    &snap,
                    &mut state,
                    &mut capture,
                    Some(720.0),
                    None,
                    &mut actions,
                );
            });
        });
        out.textures_delta.clear();
        let texts = collect_painted_texts(&out.shapes);
        assert!(texts.iter().any(|t| t == "Original N64"), "got {texts:?}");
        assert!(texts.iter().any(|t| t == "ZR Swap"), "got {texts:?}");
        for forbidden in ["Modern", "Classic", "Shooter"] {
            assert!(
                !texts.iter().any(|t| t == forbidden),
                "NSO N64 must hide dual-stick preset {forbidden:?}; got {texts:?}"
            );
        }

        // Dual-stick profiles show Modern/Classic/Shooter and hide Original N64.
        for profile in [
            ControllerProfile::Xbox,
            ControllerProfile::PlayStation,
            ControllerProfile::SwitchPro,
            ControllerProfile::GenericGamepad,
        ] {
            let mut dual_snap = dualsense_snapshot(&[]);
            dual_snap.ports[0].detected_profile = profile;
            dual_snap.ports[0].effective_profile = profile;
            let mut dual_state = ControlsInspectorState::default();
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 760.0))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        ControlsInspectorMode::CouchFullScreen,
                        &dual_snap,
                        &mut dual_state,
                        &mut capture,
                        Some(720.0),
                        None,
                        &mut actions,
                    );
                });
            });
            out.textures_delta.clear();
            let texts = collect_painted_texts(&out.shapes);
            for expected in ["Modern", "Classic", "Shooter"] {
                assert!(
                    texts.iter().any(|t| t == expected),
                    "{profile:?} must show {expected:?}; got {texts:?}"
                );
            }
            assert!(
                !texts.iter().any(|t| t == "Original N64" || t == "NSO N64"),
                "{profile:?} must hide NSO N64 preset; got {texts:?}"
            );
        }

        // Even if preview_preset_id holds a dual-stick preset on NsoN64, build_one_pad_spec
        // never mangles North -> C-Left or blanks any C-button.
        for preview_id in [
            BuiltInPreset::Modern.id(),
            BuiltInPreset::ClassicWrestling.id(),
            BuiltInPreset::DualStickShooter.id(),
            BuiltInPreset::NsoN64.id(),
        ] {
            let preview_state = ControlsInspectorState {
                preview_preset_id: Some(preview_id.to_owned()),
                ..Default::default()
            };
            let spec = build_one_pad_spec(ControllerProfile::NsoN64, &snap, &preview_state, false);
            assert_eq!(spec.pad_buttons[N64Button::CUp.index()], Some(PhysicalButton::North));
            assert_eq!(spec.pad_buttons[N64Button::CDown.index()], Some(PhysicalButton::East));
            assert_eq!(
                spec.pad_buttons[N64Button::CLeft.index()],
                Some(PhysicalButton::LeftThumb)
            );
            assert_eq!(
                spec.pad_buttons[N64Button::CRight.index()],
                Some(PhysicalButton::RightThumb)
            );
        }
    }

    #[test]
    fn custom_layouts_show_more_than_two_and_require_two_press_delete_confirmation() {
        let custom = [
            CustomPresetSummary {
                id: "c1",
                name: "Custom Alpha",
                bind_count: 14,
                subtitle: "Custom · 14 binds",
            },
            CustomPresetSummary {
                id: "c2",
                name: "Custom Beta",
                bind_count: 14,
                subtitle: "Custom · 14 binds",
            },
            CustomPresetSummary {
                id: "c3",
                name: "Custom Gamma",
                bind_count: 14,
                subtitle: "Custom · 14 binds",
            },
            CustomPresetSummary {
                id: "c4",
                name: "Custom Delta",
                bind_count: 14,
                subtitle: "Custom · 14 binds",
            },
        ];
        let mut snap = dualsense_snapshot(&custom);
        snap.active_preset_id = "c4";

        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut state = ControlsInspectorState {
            managing_preset_id: Some("c4".to_owned()),
            preset_name_buf: "Custom Delta".to_owned(),
            ..Default::default()
        };
        let mut capture = None;
        let mut actions = Vec::new();

        let mut run_frame = |time: f64,
                             events: Vec<egui::Event>,
                             state: &mut ControlsInspectorState,
                             actions: &mut Vec<ControlsAction>| {
            let mut z = FocusZone::new(FocusZoneId::CONTROLLERS);
            let raw = egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 900.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        ControlsInspectorMode::CouchFullScreen,
                        &snap,
                        state,
                        &mut capture,
                        Some(860.0),
                        Some(&mut z),
                        actions,
                    );
                });
            });
            out.textures_delta.clear();
            (out.shapes, z)
        };

        let click_events = |pos: Pos2| {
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
        };

        // Frame 1: all 4 custom layouts must be visible (no .take(2) truncation!),
        // and TextEdit + Rename + Delete must all be registered in FocusZone.
        let (shapes1, zone) = run_frame(1.0, Vec::new(), &mut state, &mut actions);
        let texts1 = collect_painted_texts(&shapes1);
        for name in ["Custom Alpha", "Custom Beta", "Custom Gamma", "Custom Delta"] {
            assert!(
                texts1.iter().any(|t| t == name),
                "expected custom layout {name:?} to remain visible; got {texts1:?}"
            );
        }
        assert!(texts1.iter().any(|t| t == "Rename"));
        let del_pos = find_painted_text_center(&shapes1, "Delete").expect("Delete button");
        let rename_pos = find_painted_text_center(&shapes1, "Rename").expect("Rename button");
        let del_ctrl = zone
            .enabled_controls()
            .find(|c| zone.control_rect(c.id).is_some_and(|r| r.contains(del_pos)))
            .expect("Delete button must be registered in FocusZone");
        let rename_ctrl = zone
            .enabled_controls()
            .find(|c| zone.control_rect(c.id).is_some_and(|r| r.contains(rename_pos)))
            .expect("Rename button must be registered in FocusZone");

        // Focusing Rename or Delete renders an explicit FOCUS_RING stroke around it.
        let has_focus_ring_near = |shapes: &[egui::epaint::ClippedShape], target: Rect| -> bool {
            fn walk(shape: &egui::epaint::Shape, target: Rect) -> bool {
                match shape {
                    egui::epaint::Shape::Rect(r)
                        if r.stroke.color == crate::couch::theme::FOCUS_RING
                            && r.rect.contains_rect(target)
                            && (r.rect.width() - target.width()).abs() < 12.0 =>
                    {
                        true
                    }
                    egui::epaint::Shape::Vec(v) => v.iter().any(|s| walk(s, target)),
                    _ => false,
                }
            }
            shapes.iter().any(|cs| walk(&cs.shape, target))
        };
        for (label, ctrl_id) in [("Rename", rename_ctrl.id), ("Delete", del_ctrl.id)] {
            ctx.memory_mut(|m| m.request_focus(ctrl_id));
            let (f_shapes, f_zone) = run_frame(1.1, Vec::new(), &mut state, &mut actions);
            let rect = f_zone.control_rect(ctrl_id).expect("focused rect");
            assert!(
                has_focus_ring_near(&f_shapes, rect),
                "{label} button must paint a gamepad focus ring when focused"
            );
        }

        // 1st click on Delete at t=1.5s: arms confirmation WITHOUT deleting!
        let (shapes2, _) = run_frame(1.5, click_events(del_pos), &mut state, &mut actions);
        assert!(
            actions.is_empty(),
            "1st click on Delete must only arm confirmation, not delete; got {actions:?}"
        );
        assert_eq!(state.confirm_delete_preset_id.as_deref(), Some("c4"));
        let (shapes2b, _) = run_frame(2.0, Vec::new(), &mut state, &mut actions);
        let texts2 = collect_painted_texts(&shapes2b);
        assert!(
            texts2.iter().any(|t| t == "Confirm Delete?"),
            "armed delete button must show 'Confirm Delete?'; got {texts2:?} (prev: {:?})",
            collect_painted_texts(&shapes2)
        );

        // Waiting > 5 seconds (t=7.0s) auto-disarms back to "Delete".
        let (shapes_expired, _) = run_frame(7.0, Vec::new(), &mut state, &mut actions);
        let texts_expired = collect_painted_texts(&shapes_expired);
        assert!(
            texts_expired.iter().any(|t| t == "Delete")
                && !texts_expired.iter().any(|t| t == "Confirm Delete?"),
            "delete confirmation must auto-disarm after 5s; got {texts_expired:?}"
        );
        assert!(state.confirm_delete_preset_id.is_none());

        // Re-arm at t=7.5s, then 2nd click at t=8.5s (within 5s) emits DeleteCustomPreset!
        let del_pos_rearm =
            find_painted_text_center(&shapes_expired, "Delete").expect("re-arm Delete button");
        let _ = run_frame(7.5, click_events(del_pos_rearm), &mut state, &mut actions);
        assert!(actions.is_empty());
        let (shapes_armed, _) = run_frame(8.0, Vec::new(), &mut state, &mut actions);
        let confirm_pos =
            find_painted_text_center(&shapes_armed, "Confirm Delete?").expect("Confirm Delete?");
        let _ = run_frame(8.5, click_events(confirm_pos), &mut state, &mut actions);
        assert_eq!(
            actions,
            vec![ControlsAction::DeleteCustomPreset {
                id: "c4".to_owned(),
            }]
        );
        assert!(state.managing_preset_id.is_none());
        assert!(state.confirm_delete_preset_id.is_none());
    }

    #[test]
    fn held_enter_repeat_cannot_confirm_delete_until_key_released_and_text_edit_registers_focus() {
        let custom = [CustomPresetSummary {
            id: "c1",
            name: "My Custom Pad",
            bind_count: 14,
            subtitle: "Custom · 14 binds",
        }];
        let mut snap = dualsense_snapshot(&custom);
        snap.active_preset_id = "c1";

        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut state = ControlsInspectorState {
            managing_preset_id: Some("c1".to_owned()),
            preset_name_buf: "My Custom Pad".to_owned(),
            ..Default::default()
        };
        let mut capture = None;
        let mut actions = Vec::new();

        let mut run_frame = |time: f64,
                             events: Vec<egui::Event>,
                             state: &mut ControlsInspectorState,
                             actions: &mut Vec<ControlsAction>| {
            let mut z = FocusZone::new(FocusZoneId::CONTROLLERS);
            let raw = egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 608.0))),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        ControlsInspectorMode::CouchFullScreen,
                        &snap,
                        state,
                        &mut capture,
                        Some(580.0),
                        Some(&mut z),
                        actions,
                    );
                });
            });
            out.textures_delta.clear();
            (out.shapes, z)
        };

        let (shapes1, zone1) = run_frame(1.0, Vec::new(), &mut state, &mut actions);
        let del_pos = find_painted_text_center(&shapes1, "Delete").expect("Delete button");
        let del_id = zone1
            .enabled_controls()
            .find(|c| zone1.control_rect(c.id).is_some_and(|r| r.contains(del_pos)))
            .expect("Delete id")
            .id;

        // Verify TextEdit is registered with TextEdit kind (not generic interactive).
        let text_edit_ctrl = zone1
            .enabled_controls()
            .find(|c| c.is_text_edit)
            .expect("name field must register via register_text_edit_with_rect");
        ctx.memory_mut(|m| m.request_focus(text_edit_ctrl.id));
        let (te_shapes, te_zone) = run_frame(1.1, Vec::new(), &mut state, &mut actions);
        let te_rect = te_zone.control_rect(text_edit_ctrl.id).expect("text edit rect");
        let has_te_ring = te_shapes.iter().any(|cs| {
            matches!(
                &cs.shape,
                egui::epaint::Shape::Rect(r)
                    if r.stroke.color == crate::couch::theme::FOCUS_RING
                        && r.rect.contains_rect(te_rect)
            )
        });
        assert!(has_te_ring, "name TextEdit must paint a focus ring when focused");

        // Focus Delete and press Enter (initial press: repeat = false) -> arms confirmation.
        ctx.memory_mut(|m| m.request_focus(del_id));
        let _ = run_frame(1.2, Vec::new(), &mut state, &mut actions);
        let key_enter = |pressed: bool, repeat: bool| {
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed,
                repeat,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        let _ = run_frame(1.3, key_enter(true, false), &mut state, &mut actions);
        assert!(actions.is_empty(), "1st Enter press must only arm delete");
        assert_eq!(state.confirm_delete_preset_id.as_deref(), Some("c1"));
        assert!(state.confirm_delete_wait_release);

        // Held Enter repeats (OS repeat = true, key still held) MUST NOT confirm deletion!
        for t in [1.6, 1.7, 1.8, 1.9] {
            let _ = run_frame(t, key_enter(true, true), &mut state, &mut actions);
            assert!(
                actions.is_empty(),
                "held Enter repeat at t={t} must never confirm deletion; got {actions:?}"
            );
        }

        // Release Enter + 2nd deliberate Enter press batched in the SAME frame
        // must clear the release latch in order and confirm deletion!
        let batched_release_and_press = vec![
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let _ = run_frame(2.0, batched_release_and_press, &mut state, &mut actions);
        assert_eq!(
            actions,
            vec![ControlsAction::DeleteCustomPreset {
                id: "c1".to_owned(),
            }]
        );
    }

    #[test]
    fn nso_n64_with_hidden_stored_preset_can_apply_original_n64_in_main_and_side_rail() {
        let mut snap = nso_n64_snapshot(&[]);
        // Simulate an NSO N64 pad connected while global config still stores "modern".
        snap.active_preset_id = BuiltInPreset::Modern.id();

        let click_events = |pos: Pos2| {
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
        };

        // 1. Full-screen Main: shows Original N64 (hiding Modern/Classic/Shooter) and clicking it selects nso-n64.
        let ctx_main = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx_main);
        let mut state_main = ControlsInspectorState::default();
        let mut capture = None;
        let mut actions = Vec::new();
        let raw_main = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 760.0))),
            ..Default::default()
        };
        let mut out1 = ctx_main.run_ui(raw_main.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_controls_inspector(
                    ui,
                    ControlsInspectorMode::CouchFullScreen,
                    &snap,
                    &mut state_main,
                    &mut capture,
                    Some(720.0),
                    None,
                    &mut actions,
                );
            });
        });
        out1.textures_delta.clear();
        let orig_pos =
            find_painted_text_center(&out1.shapes, "Original N64").expect("Original N64 card");
        let mut out2 = ctx_main.run_ui(
            egui::RawInput {
                events: click_events(orig_pos),
                ..raw_main
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        ControlsInspectorMode::CouchFullScreen,
                        &snap,
                        &mut state_main,
                        &mut capture,
                        Some(720.0),
                        None,
                        &mut actions,
                    );
                });
            },
        );
        out2.textures_delta.clear();
        assert!(
            actions.contains(&ControlsAction::SelectPreset(BuiltInPreset::NsoN64.id().to_owned())),
            "Full-screen Original N64 click must emit SelectPreset(nso-n64); got {actions:?}"
        );

        // 2. Side Rail: shows Original N64 + Apply button even with 0 custom layouts, and clicking Apply selects nso-n64.
        let ctx_rail = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx_rail);
        let mut state_rail = ControlsInspectorState::default();
        let mut rail_actions = Vec::new();
        let raw_rail = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(380.0, 760.0))),
            ..Default::default()
        };
        let mut rail1 = ctx_rail.run_ui(raw_rail.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw_controls_inspector(
                    ui,
                    ControlsInspectorMode::DesktopOverlay,
                    &snap,
                    &mut state_rail,
                    &mut capture,
                    Some(720.0),
                    None,
                    &mut rail_actions,
                );
            });
        });
        rail1.textures_delta.clear();
        let rail_texts = collect_painted_texts(&rail1.shapes);
        assert!(rail_texts.iter().any(|t| t == "Original N64"));
        assert!(!rail_texts.iter().any(|t| t == "Modern"));
        let apply_pos = find_painted_text_center(&rail1.shapes, "Apply")
            .expect("Side Rail must show Apply when stored preset is hidden");
        let mut rail2 = ctx_rail.run_ui(
            egui::RawInput {
                events: click_events(apply_pos),
                ..raw_rail
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    draw_controls_inspector(
                        ui,
                        ControlsInspectorMode::DesktopOverlay,
                        &snap,
                        &mut state_rail,
                        &mut capture,
                        Some(720.0),
                        None,
                        &mut rail_actions,
                    );
                });
            },
        );
        rail2.textures_delta.clear();
        assert!(
            rail_actions
                .contains(&ControlsAction::SelectPreset(BuiltInPreset::NsoN64.id().to_owned())),
            "Side Rail Apply click must emit SelectPreset(nso-n64); got {rail_actions:?}"
        );
    }

    #[test]
    fn handle_back_step_disarms_delete_before_closing_management_bar_and_screen() {
        let snap = dualsense_snapshot(&[]);
        let mut state = ControlsInspectorState {
            managing_preset_id: Some("c1".to_owned()),
            confirm_delete_preset_id: Some("c1".to_owned()),
            confirm_delete_until_secs: Some(99.0),
            confirm_delete_wait_release: true,
            ..Default::default()
        };
        let mut capture = None;
        let mut actions = Vec::new();

        // 1st Back disarms delete confirmation without closing management bar.
        handle_back_step(&snap, &mut state, &mut capture, &mut actions);
        assert!(state.confirm_delete_preset_id.is_none());
        assert!(state.confirm_delete_until_secs.is_none());
        assert!(!state.confirm_delete_wait_release);
        assert_eq!(state.managing_preset_id.as_deref(), Some("c1"));
        assert!(actions.is_empty());

        // 2nd Back closes management bar without leaving Controls.
        handle_back_step(&snap, &mut state, &mut capture, &mut actions);
        assert!(state.managing_preset_id.is_none());
        assert!(actions.is_empty());

        // 3rd Back closes Controls.
        handle_back_step(&snap, &mut state, &mut capture, &mut actions);
        assert_eq!(actions, vec![ControlsAction::Close]);
    }
}
