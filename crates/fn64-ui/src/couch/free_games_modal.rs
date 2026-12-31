//! Curated Free Open-Source Games Shelf & Modal (`#1280`, `#1365`).
//!
//! Strictly opt-in: this view never triggers network activity until the user
//! opens it from zero-ROM FTUX or the Free Games tab or clicks Refresh /
//! Install. Aligned with the Obsidian Cinema Gallery visual system: crisp
//! `10:7` cover cards, quiet genre and SPDX license pills, 1-click Install /
//! Play + streaming progress state, and an honest GitHub-direct / SHA-256 note.

use egui::{Align2, Color32, CornerRadius, Id, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::cover::{paint_game_cover_rounded, CoverTextureCache};
use super::focus::{FocusGraph, FocusZone, FocusZoneId};
use super::icons::{paint_icon, Icon};
use super::model::{
    CouchCommand, CouchHomeSnapshot, HomebrewCatalogState, HomebrewGameItem,
    HomebrewInstallStatus, HomebrewShelfUi,
};
use super::theme::{
    display_font, mono_medium, ui_medium, ui_regular, ui_semibold, ALERT, BUILDING, CTA_BG,
    CTA_FG, DOCK_BG, HAIRLINE, HAIRLINE_STRONG, HOME_BG, RAIL_CARD_BG, RAISED, READY,
    SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{paint_focus_ring, status_dot};

pub const LAYER_ID_SALT: &str = "fn64-free-games-modal-layer";

const SOURCE_TRUST_NOTE: &str =
    "Curated open-source N64 games. Direct GitHub HTTPS downloads verified with SHA-256.";

/// Persistent UI state for the Free Open-Source Games shelf and modal.
#[derive(Debug, Default)]
pub struct FreeGamesModalState {
    pub focus: FocusGraph,
    cover_cache: CoverTextureCache,
}

impl FreeGamesModalState {
    pub fn focus_graph(&self) -> &FocusGraph {
        &self.focus
    }
}

/// Render the Free Open-Source Games shelf directly inside the Home Obsidian
/// Cinema Gallery canvas (below the live top bar).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_shelf(
    ui: &mut Ui,
    area: Rect,
    compact: bool,
    pad_x: f32,
    snapshot: &CouchHomeSnapshot<'_>,
    homebrew: &HomebrewShelfUi<'_>,
    state: &mut FreeGamesModalState,
    commands: &mut Vec<CouchCommand>,
) {
    state.focus.begin_frame();
    let mut zone = FocusZone::new(FocusZoneId::FREE_GAMES_MODAL);
    let ftue_active = snapshot.ftue.as_ref().is_some_and(|ftue| ftue.visible);

    ui.painter().rect_filled(area, CornerRadius::ZERO, HOME_BG);

    let pad_y = if compact { 10.0 } else { 18.0 };
    let inner = area.shrink2(Vec2::new(pad_x, pad_y));
    let mut content_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    content_ui.set_clip_rect(inner.intersect(ui.clip_rect()));

    draw_shelf_contents(
        &mut content_ui,
        homebrew,
        state,
        compact,
        false,
        ftue_active,
        &mut zone,
        commands,
    );

    state.focus.register_zone(zone);
    state.focus.ensure_valid_focus();
}

/// Render the Free Open-Source Games modal when open (over FTUE or standalone).
/// Returns `true` when painted.
pub fn draw(
    ui: &mut Ui,
    snapshot: &CouchHomeSnapshot<'_>,
    homebrew: &HomebrewShelfUi<'_>,
    state: &mut FreeGamesModalState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    if !homebrew.open {
        return false;
    }

    state.focus.begin_frame();
    let mut zone = FocusZone::new(FocusZoneId::FREE_GAMES_MODAL);

    let screen = ui.ctx().content_rect();
    let compact = screen.width() < 960.0 || screen.height() < 540.0;
    let margin = if compact { 24.0 } else { 48.0 };
    let modal_w = (screen.width() - margin).clamp(380.0, 920.0);
    let modal_h = (screen.height() - margin).clamp(360.0, 720.0);
    let modal_rect = Rect::from_center_size(screen.center(), Vec2::new(modal_w, modal_h));
    let ftue_active = snapshot.ftue.as_ref().is_some_and(|ftue| ftue.visible);

    egui::Area::new(Id::new(LAYER_ID_SALT))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ui.ctx(), |ui| {
            ui.set_min_size(screen.size());
            ui.set_max_size(screen.size());
            let full_rect = Rect::from_min_size(screen.min, screen.size());
            ui.painter().rect_filled(
                full_rect,
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(6, 7, 10, 212),
            );
            // Absorb pointer clicks strictly outside the modal card.
            let strips = [
                (
                    "fn64-free-games-scrim-top",
                    Rect::from_min_max(full_rect.min, egui::pos2(full_rect.right(), modal_rect.top())),
                ),
                (
                    "fn64-free-games-scrim-bottom",
                    Rect::from_min_max(
                        egui::pos2(full_rect.left(), modal_rect.bottom()),
                        full_rect.max,
                    ),
                ),
                (
                    "fn64-free-games-scrim-left",
                    Rect::from_min_max(
                        egui::pos2(full_rect.left(), modal_rect.top()),
                        egui::pos2(modal_rect.left(), modal_rect.bottom()),
                    ),
                ),
                (
                    "fn64-free-games-scrim-right",
                    Rect::from_min_max(
                        egui::pos2(modal_rect.right(), modal_rect.top()),
                        egui::pos2(full_rect.right(), modal_rect.bottom()),
                    ),
                ),
            ];
            for (salt, strip) in strips {
                if strip.is_positive() {
                    let _ = ui.interact(strip, Id::new(salt), Sense::CLICK);
                }
            }

            ui.painter().rect(
                modal_rect,
                CornerRadius::same(14),
                HOME_BG,
                Stroke::new(1.0, HAIRLINE_STRONG),
                StrokeKind::Inside,
            );
            let pad = if compact {
                Vec2::new(16.0, 14.0)
            } else {
                Vec2::new(22.0, 18.0)
            };
            let mut content_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(modal_rect.shrink2(pad))
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );

            draw_shelf_contents(
                &mut content_ui,
                homebrew,
                state,
                compact,
                true,
                ftue_active,
                &mut zone,
                commands,
            );
        });

    state.focus.register_zone(zone);
    state.focus.ensure_valid_focus();
    true
}

#[allow(clippy::too_many_arguments)]
fn draw_shelf_contents(
    ui: &mut Ui,
    homebrew: &HomebrewShelfUi<'_>,
    state: &mut FreeGamesModalState,
    compact: bool,
    show_close: bool,
    ftue_active: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    // Calm Obsidian Cinema header row.
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = if compact { 1.5 } else { 3.0 };
            ui.label(
                RichText::new("Free Open-Source Games")
                    .font(display_font(if compact { 18.0 } else { 22.0 }))
                    .color(TEXT),
            );
            ui.label(
                RichText::new(SOURCE_TRUST_NOTE)
                    .font(ui_regular(if compact { 11.0 } else { 12.5 }))
                    .color(TEXT_MUTED),
            );
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if show_close {
                let close = cinema_secondary_button(ui, "Close", compact);
                zone.register_with_rect(close.id, close.rect);
                if close.clicked() {
                    commands.push(CouchCommand::CloseFreeGames);
                }
            }
            let loading = matches!(homebrew.catalog, HomebrewCatalogState::Loading);
            let refresh = ui
                .add_enabled_ui(!loading, |ui| cinema_secondary_button(ui, "Refresh", compact))
                .inner;
            zone.register_enabled_with_rect(refresh.id, !loading, refresh.rect);
            if refresh.clicked() {
                commands.push(CouchCommand::RefreshFreeGames);
            }
            if !compact
                && matches!(homebrew.catalog, HomebrewCatalogState::Ready)
                && !homebrew.entries.is_empty()
            {
                let count_label = if homebrew.entries.len() == 1 {
                    "1 title".to_owned()
                } else {
                    format!("{} titles", homebrew.entries.len())
                };
                header_count_pill(ui, &count_label);
            }
        });
    });

    ui.add_space(if compact { 7.0 } else { 10.0 });
    if let Some(notice) = homebrew.notice {
        egui::Frame::new()
            .fill(DOCK_BG)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(notice)
                        .font(ui_medium(if compact { 11.5 } else { 12.5 }))
                        .color(TEXT_SECONDARY),
                );
            });
        ui.add_space(if compact { 6.0 } else { 8.0 });
    }
    let sep_y = ui.cursor().top();
    ui.painter().line_segment(
        [
            Pos2::new(ui.max_rect().left(), sep_y),
            Pos2::new(ui.max_rect().right(), sep_y),
        ],
        Stroke::new(1.0, HAIRLINE),
    );
    ui.add_space(if compact { 8.0 } else { 12.0 });

    egui::ScrollArea::vertical()
        .id_salt("fn64-free-games-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = if compact { 10.0 } else { 14.0 };
            match homebrew.catalog {
                HomebrewCatalogState::Idle => {
                    egui::Frame::new()
                        .fill(RAIL_CARD_BG)
                        .stroke(Stroke::new(1.0, HAIRLINE))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(egui::Margin::same(18))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 8.0;
                            ui.label(
                                RichText::new("Browse curated open-source N64 games on demand.")
                                    .font(ui_semibold(14.5))
                                    .color(TEXT),
                            );
                            ui.label(
                                RichText::new(
                                    "No network requests run until you load the catalog. Downloads stream directly from GitHub over HTTPS and verify SHA-256 before install.",
                                )
                                .font(ui_regular(12.5))
                                .color(TEXT_SECONDARY),
                            );
                            ui.add_space(4.0);
                            let load = cinema_primary_button(ui, "Load Catalog", false, compact);
                            if load.gained_focus() {
                                load.scroll_to_me(None);
                            }
                            zone.register_with_rect(load.id, load.rect);
                            if load.clicked() {
                                commands.push(CouchCommand::RefreshFreeGames);
                            }
                        });
                }
                HomebrewCatalogState::Loading => {
                    egui::Frame::new()
                        .fill(RAIL_CARD_BG)
                        .stroke(Stroke::new(1.0, HAIRLINE))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(egui::Margin::same(18))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 10.0;
                            ui.horizontal(|ui| {
                                status_dot(ui, BUILDING);
                                ui.label(
                                    RichText::new("Loading free open-source games catalog...")
                                        .font(ui_medium(13.5))
                                        .color(TEXT),
                                );
                            });
                            let cancel = cinema_secondary_button(ui, "Cancel", compact);
                            if cancel.gained_focus() {
                                cancel.scroll_to_me(None);
                            }
                            zone.register_with_rect(cancel.id, cancel.rect);
                            if cancel.clicked() {
                                commands.push(CouchCommand::CancelFreeGame);
                            }
                        });
                }
                HomebrewCatalogState::Error { message } => {
                    egui::Frame::new()
                        .fill(RAIL_CARD_BG)
                        .stroke(Stroke::new(1.0, ALERT.gamma_multiply(0.5)))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(egui::Margin::same(18))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 10.0;
                            ui.label(RichText::new(message).font(ui_medium(13.0)).color(ALERT));
                            let retry = cinema_primary_button(ui, "Retry", false, compact);
                            if retry.gained_focus() {
                                retry.scroll_to_me(None);
                            }
                            zone.register_with_rect(retry.id, retry.rect);
                            if retry.clicked() {
                                commands.push(CouchCommand::RefreshFreeGames);
                            }
                        });
                }
                HomebrewCatalogState::Ready => {
                    if homebrew.entries.is_empty() {
                        ui.label(
                            RichText::new("No free games are currently available.")
                                .font(ui_regular(13.0))
                                .color(TEXT_MUTED),
                        );
                        return;
                    }
                    let avail_w = ui.available_width();
                    let columns = if avail_w >= 1040.0 {
                        4
                    } else if avail_w >= 660.0 {
                        3
                    } else if avail_w >= 430.0 {
                        2
                    } else {
                        1
                    };
                    let gap = if compact { 12.0 } else { 18.0 };
                    let card_w = ((avail_w - gap * (columns - 1) as f32) / columns as f32)
                        .floor()
                        .max(180.0);
                    let row_gap = if compact { 12.0 } else { 18.0 };
                    for row in homebrew.entries.chunks(columns) {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for item in row {
                                draw_card(
                                    ui,
                                    item,
                                    card_w,
                                    compact,
                                    homebrew.busy_id,
                                    ftue_active,
                                    &mut state.cover_cache,
                                    zone,
                                    commands,
                                );
                            }
                        });
                        ui.add_space(row_gap);
                    }
                }
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn draw_card(
    ui: &mut Ui,
    item: &HomebrewGameItem<'_>,
    width: f32,
    compact: bool,
    busy_id: Option<&str>,
    ftue_active: bool,
    cover_cache: &mut CoverTextureCache,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let another_busy = busy_id.is_some_and(|busy| busy != item.id);
    let pad = if compact { 8i8 } else { 10i8 };
    let inner_w = (width - f32::from(pad) * 2.0 - 2.0).max(140.0);
    let cover_h = (inner_w * 0.7).round();
    let cover_radius = if compact { 6 } else { 8 };

    ui.push_id(item.id, |ui| {
        ui.vertical(|ui| {
            ui.set_width(width);
            egui::Frame::new()
                .fill(RAIL_CARD_BG)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(CornerRadius::same(if compact { 10 } else { 12 }))
                .inner_margin(egui::Margin::same(pad))
                .show(ui, |ui| {
                    ui.set_min_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.spacing_mut().item_spacing.y = if compact { 5.0 } else { 7.0 };

                    // 1. Crisp 10:7 cover art (real PNG cover or deterministic procedural art).
                    let (cover_rect, _) =
                        ui.allocate_exact_size(Vec2::new(inner_w, cover_h), Sense::hover());
                    paint_game_cover_rounded(
                        ui.ctx(),
                        ui.painter(),
                        cover_rect,
                        cover_cache,
                        item.id,
                        item.cover,
                        item.id,
                        "",
                        cover_radius,
                        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 26)),
                    );

                    // 2. Title (clean single-line truncation).
                    ui.add(
                        egui::Label::new(
                            RichText::new(item.title)
                                .font(ui_semibold(if compact { 12.5 } else { 14.0 }))
                                .color(TEXT),
                        )
                        .truncate(),
                    );

                    // 3. Quiet genre + SPDX license pills (single calm row).
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        quiet_pill(ui, item.genre, TEXT_SECONDARY, false);
                        quiet_pill(ui, item.license, TEXT_MUTED, true);
                    });

                    // 4. Calm 1-line summary (hover reveals full text; fixed row rhythm).
                    let summary_text = item.summary.unwrap_or("");
                    let summary_resp = ui.add(
                        egui::Label::new(
                            RichText::new(summary_text)
                                .font(ui_regular(if compact { 10.5 } else { 11.5 }))
                                .color(TEXT_MUTED),
                        )
                        .truncate(),
                    );
                    if let Some(full) = item.summary.filter(|s| !s.is_empty()) {
                        let _ = summary_resp.on_hover_text(full);
                    }

                    // 5. Status / 1-click Install / Play / Progress footer.
                    let meta_line = format!(
                        "by {} / {} {}",
                        item.author,
                        format_size(item.size_bytes),
                        item.format.to_ascii_uppercase()
                    );
                    match item.status {
                        HomebrewInstallStatus::Available => {
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let install = ui
                                            .add_enabled_ui(!another_busy, |ui| {
                                                cinema_primary_button(ui, "Install", false, compact)
                                            })
                                            .inner;
                                        if install.gained_focus() {
                                            install.scroll_to_me(None);
                                        }
                                        zone.register_enabled_with_rect(
                                            install.id,
                                            !another_busy,
                                            install.rect,
                                        );
                                        if install.clicked() {
                                            commands.push(CouchCommand::InstallFreeGame {
                                                id: item.id.to_owned(),
                                            });
                                        }
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(meta_line)
                                                            .font(ui_regular(if compact {
                                                                10.0
                                                            } else {
                                                                11.0
                                                            }))
                                                            .color(TEXT_MUTED),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                        );
                                    },
                                );
                            });
                        }
                        HomebrewInstallStatus::Downloading {
                            received_bytes,
                            total_bytes,
                        } => {
                            let total = total_bytes.max(1);
                            let frac = (received_bytes as f32 / total as f32).clamp(0.0, 1.0);
                            let pct = (frac * 100.0).round() as u32;
                            let (bar, _) = ui.allocate_exact_size(
                                Vec2::new(inner_w, 4.0),
                                Sense::hover(),
                            );
                            ui.painter().rect_filled(bar, CornerRadius::same(2), RAISED);
                            ui.painter().rect_filled(
                                Rect::from_min_size(
                                    bar.min,
                                    Vec2::new(bar.width() * frac, bar.height()),
                                ),
                                CornerRadius::same(2),
                                BUILDING,
                            );
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let cancel = cinema_secondary_button(ui, "Cancel", compact);
                                        if cancel.gained_focus() {
                                            cancel.scroll_to_me(None);
                                        }
                                        zone.register_with_rect(cancel.id, cancel.rect);
                                        if cancel.clicked() {
                                            commands.push(CouchCommand::CancelFreeGame);
                                        }
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!(
                                                            "{pct}% ({} / {})",
                                                            format_size(received_bytes),
                                                            format_size(total_bytes)
                                                        ))
                                                        .font(mono_medium(if compact {
                                                            9.5
                                                        } else {
                                                            10.5
                                                        }))
                                                        .color(TEXT_SECONDARY),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                        );
                                    },
                                );
                            });
                        }
                        HomebrewInstallStatus::Verifying => {
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let cancel = cinema_secondary_button(ui, "Cancel", compact);
                                        if cancel.gained_focus() {
                                            cancel.scroll_to_me(None);
                                        }
                                        zone.register_with_rect(cancel.id, cancel.rect);
                                        if cancel.clicked() {
                                            commands.push(CouchCommand::CancelFreeGame);
                                        }
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                status_dot(ui, BUILDING);
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new("Verifying SHA-256...")
                                                            .font(ui_medium(if compact {
                                                                10.5
                                                            } else {
                                                                11.5
                                                            }))
                                                            .color(TEXT_SECONDARY),
                                                    )
                                                    .truncate(),
                                                );
                                            },
                                        );
                                    },
                                );
                            });
                        }
                        HomebrewInstallStatus::Installed { shelf_game_id } => {
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let play = cinema_primary_button(ui, "Play", true, compact);
                                        if play.gained_focus() {
                                            play.scroll_to_me(None);
                                        }
                                        zone.register_with_rect(play.id, play.rect);
                                        if play.clicked() {
                                            commands.push(CouchCommand::CloseFreeGames);
                                            if ftue_active {
                                                commands.push(CouchCommand::CompleteFtue);
                                            }
                                            commands.push(CouchCommand::Play {
                                                id: shelf_game_id.to_owned(),
                                            });
                                        }
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                status_dot(ui, READY);
                                                ui.label(
                                                    RichText::new("Installed")
                                                        .font(ui_semibold(if compact {
                                                            11.0
                                                        } else {
                                                            12.0
                                                        }))
                                                        .color(READY),
                                                );
                                            },
                                        );
                                    },
                                );
                            });
                        }
                        HomebrewInstallStatus::Failed { reason } => {
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let retry = ui
                                            .add_enabled_ui(!another_busy, |ui| {
                                                cinema_secondary_button(ui, "Retry", compact)
                                            })
                                            .inner;
                                        if retry.gained_focus() {
                                            retry.scroll_to_me(None);
                                        }
                                        zone.register_enabled_with_rect(
                                            retry.id,
                                            !another_busy,
                                            retry.rect,
                                        );
                                        if retry.clicked() {
                                            commands.push(CouchCommand::InstallFreeGame {
                                                id: item.id.to_owned(),
                                            });
                                        }
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                let err = ui.add(
                                                    egui::Label::new(
                                                        RichText::new(reason)
                                                            .font(ui_regular(if compact {
                                                                10.0
                                                            } else {
                                                                11.0
                                                            }))
                                                            .color(ALERT),
                                                    )
                                                    .truncate(),
                                                );
                                                let _ = err.on_hover_text(reason);
                                            },
                                        );
                                    },
                                );
                            });
                        }
                    }
                });
        });
    });
}

fn cinema_primary_button(
    ui: &mut Ui,
    label: &str,
    with_play_icon: bool,
    compact: bool,
) -> egui::Response {
    let height = if compact { 25.0 } else { 29.0 };
    let pad_x = if compact { 10.0 } else { 13.0 };
    let font_size = if compact { 11.0 } else { 12.0 };
    let icon_size = if with_play_icon {
        if compact { 9.0 } else { 10.5 }
    } else {
        0.0
    };
    let icon_gap = if with_play_icon { 5.0 } else { 0.0 };
    let enabled = ui.is_enabled();
    let fg = if enabled { CTA_FG } else { TEXT_SECONDARY };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), ui_semibold(font_size), fg);
    let total_w = pad_x + icon_size + icon_gap + galley.size().x + pad_x;
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(total_w, height), Sense::CLICK | Sense::FOCUSABLE);
    let (fill, stroke) = if !enabled {
        (RAISED, Stroke::new(1.0, HAIRLINE_STRONG))
    } else if response.hovered() {
        (Color32::WHITE, Stroke::NONE)
    } else {
        (CTA_BG, Stroke::NONE)
    };
    ui.painter()
        .rect(rect, CornerRadius::same(7), fill, stroke, StrokeKind::Inside);
    let mut x = rect.left() + pad_x;
    if with_play_icon {
        let icon_rect = Rect::from_center_size(
            Pos2::new(x + icon_size * 0.5, rect.center().y),
            Vec2::splat(icon_size),
        );
        paint_icon(ui.painter(), icon_rect, Icon::Play, fg);
        x += icon_size + icon_gap;
    }
    ui.painter().galley(
        Pos2::new(x, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
    paint_focus_ring(ui, &response);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    response
}

fn cinema_secondary_button(ui: &mut Ui, label: &str, compact: bool) -> egui::Response {
    let height = if compact { 25.0 } else { 29.0 };
    let pad_x = if compact { 10.0 } else { 12.0 };
    let font_size = if compact { 11.0 } else { 12.0 };
    let enabled = ui.is_enabled();
    let fg = if !enabled {
        TEXT_MUTED
    } else {
        Color32::from_rgb(0xDF, 0xE4, 0xEE)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), ui_medium(font_size), fg);
    let total_w = galley.size().x + pad_x * 2.0;
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(total_w, height), Sense::CLICK | Sense::FOCUSABLE);
    let fill = if enabled && response.hovered() {
        Color32::from_rgb(0x24, 0x2B, 0x3C)
    } else {
        SURFACE_ELEVATED
    };
    let border = if enabled && response.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 52)
    } else {
        HAIRLINE_STRONG
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(7),
        fill,
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    ui.painter()
        .galley(pos.min, galley, if enabled && response.hovered() { TEXT } else { fg });
    paint_focus_ring(ui, &response);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    response
}

fn header_count_pill(ui: &mut Ui, text: &str) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), mono_medium(11.0), TEXT_MUTED);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(galley.size().x + 18.0, 29.0), Sense::hover());
    ui.painter().rect(
        rect,
        CornerRadius::same(7),
        Color32::from_rgba_unmultiplied(255, 255, 255, 6),
        Stroke::new(1.0, HAIRLINE),
        StrokeKind::Inside,
    );
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    ui.painter().galley(pos.min, galley, TEXT_MUTED);
}

fn quiet_pill(ui: &mut Ui, text: &str, color: Color32, mono: bool) {
    let font = if mono {
        mono_medium(10.0)
    } else {
        ui_medium(10.5)
    };
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(255, 255, 255, 8))
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(text).font(font).color(color)).truncate());
        });
}

fn format_size(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.0} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::couch::theme::apply_couch_theme;

    fn run_modal(
        ctx: &egui::Context,
        snap: &CouchHomeSnapshot<'_>,
        homebrew: &HomebrewShelfUi<'_>,
        state: &mut FreeGamesModalState,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Vec<CouchCommand>, bool) {
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(1280.0, 720.0),
            )),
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
            painted = draw(ui, snap, homebrew, state, &mut commands);
        });
        out.textures_delta.clear();
        (out, commands, painted)
    }

    fn find_label(out: &egui::FullOutput, text: &str) -> Option<egui::Pos2> {
        out.shapes.iter().find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(shape) if shape.galley.text() == text => {
                Some(shape.visual_bounding_rect().center())
            }
            _ => None,
        })
    }

    fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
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
    fn modal_displays_metadata_and_transitions_install_cancel_play_and_retry() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut state = FreeGamesModalState::default();
        let snap = CouchHomeSnapshot::default();

        // 1. Ready state with available + installed cards.
        let entries = [
            HomebrewGameItem {
                id: "alpha-kart",
                title: "Alpha Kart",
                author: "dev-a",
                genre: "Kart Racing",
                license: "MIT",
                summary: Some("Arcade kart racing showcase."),
                size_bytes: 2 * 1024 * 1024,
                format: "z64",
                status: HomebrewInstallStatus::Available,
                cover: None,
            },
            HomebrewGameItem {
                id: "beta-blocks",
                title: "Beta Blocks",
                author: "dev-b",
                genre: "Puzzle",
                license: "Unlicense",
                summary: None,
                size_bytes: 512 * 1024,
                format: "zip",
                status: HomebrewInstallStatus::Installed {
                    shelf_game_id: "/roms/Beta Blocks.zip",
                },
                cover: None,
            },
        ];
        let hb = HomebrewShelfUi {
            open: true,
            catalog: HomebrewCatalogState::Ready,
            entries: &entries,
            busy_id: None,
            notice: None,
        };
        let _ = run_modal(&ctx, &snap, &hb, &mut state, vec![]);
        let (out, _, painted) = run_modal(&ctx, &snap, &hb, &mut state, vec![]);
        assert!(painted);
        for expected in [
            "Free Open-Source Games",
            "Alpha Kart",
            "Kart Racing",
            "MIT",
            "Beta Blocks",
            "Puzzle",
            "Unlicense",
            "Installed",
        ] {
            assert!(find_label(&out, expected).is_some(), "missing {expected}");
        }

        // Clicking Install emits InstallFreeGame.
        let install_pos = find_label(&out, "Install").unwrap();
        let (_, cmds, _) = run_modal(&ctx, &snap, &hb, &mut state, click_events(install_pos));
        assert_eq!(
            cmds,
            [CouchCommand::InstallFreeGame {
                id: "alpha-kart".into()
            }]
        );

        // Clicking Play emits CloseFreeGames + Play.
        let play_pos = find_label(&out, "Play").unwrap();
        let (_, cmds, _) = run_modal(&ctx, &snap, &hb, &mut state, click_events(play_pos));
        assert_eq!(
            cmds,
            [
                CouchCommand::CloseFreeGames,
                CouchCommand::Play {
                    id: "/roms/Beta Blocks.zip".into()
                }
            ]
        );

        // 2. Downloading state exposes Cancel and emits CancelFreeGame.
        let downloading = [HomebrewGameItem {
            status: HomebrewInstallStatus::Downloading {
                received_bytes: 1024 * 1024,
                total_bytes: 2 * 1024 * 1024,
            },
            ..entries[0]
        }];
        let hb_dl = HomebrewShelfUi {
            open: true,
            catalog: HomebrewCatalogState::Ready,
            entries: &downloading,
            busy_id: Some("alpha-kart"),
            notice: None,
        };
        let _ = run_modal(&ctx, &snap, &hb_dl, &mut state, vec![]);
        let (out, _, _) = run_modal(&ctx, &snap, &hb_dl, &mut state, vec![]);
        let cancel_pos = find_label(&out, "Cancel").unwrap();
        let (_, cmds, _) = run_modal(&ctx, &snap, &hb_dl, &mut state, click_events(cancel_pos));
        assert_eq!(cmds, [CouchCommand::CancelFreeGame]);

        // 3. Error state exposes Retry and emits RefreshFreeGames.
        let hb_err = HomebrewShelfUi {
            open: true,
            catalog: HomebrewCatalogState::Error {
                message: "Offline: could not reach catalog.",
            },
            entries: &[],
            busy_id: None,
            notice: None,
        };
        let _ = run_modal(&ctx, &snap, &hb_err, &mut state, vec![]);
        let (out, _, _) = run_modal(&ctx, &snap, &hb_err, &mut state, vec![]);
        let retry_pos = find_label(&out, "Retry").unwrap();
        let (_, cmds, _) = run_modal(&ctx, &snap, &hb_err, &mut state, click_events(retry_pos));
        assert_eq!(cmds, [CouchCommand::RefreshFreeGames]);
    }

    #[test]
    fn sixteen_item_catalog_scrolls_focused_card_into_visible_modal_viewport() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut state = FreeGamesModalState::default();
        let snap = CouchHomeSnapshot::default();

        let owned: Vec<(String, String, String)> = (1..=16)
            .map(|i| {
                (
                    format!("game-{i:02}"),
                    format!("Showcase Game {i:02}"),
                    format!("Curated open-source showcase entry number {i:02}."),
                )
            })
            .collect();
        let entries: Vec<HomebrewGameItem<'_>> = owned
            .iter()
            .map(|(id, title, summary)| HomebrewGameItem {
                id: id.as_str(),
                title: title.as_str(),
                author: "author",
                genre: "Action",
                license: "MIT",
                summary: Some(summary.as_str()),
                size_bytes: 1024 * 1024,
                format: "z64",
                status: HomebrewInstallStatus::Available,
                cover: None,
            })
            .collect();
        let hb = HomebrewShelfUi {
            open: true,
            catalog: HomebrewCatalogState::Ready,
            entries: &entries,
            busy_id: None,
            notice: None,
        };

        // Modal rect matches draw() at 1280x720: center=(640,360), size=(920, 672).
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 720.0));
        let modal_rect = Rect::from_center_size(
            screen.center(),
            Vec2::new(
                (screen.width() - 48.0).clamp(380.0, 920.0),
                (screen.height() - 48.0).clamp(360.0, 720.0),
            ),
        );

        let tab_events = || {
            vec![
                egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        let mut sim_time = 0.0f64;
        let mut step_frame = |events: Vec<egui::Event>| {
            sim_time += 0.05;
            let mut raw = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(sim_time),
                events,
                ..Default::default()
            };
            raw.viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .native_pixels_per_point = Some(1.0);
            let mut cmds = Vec::new();
            let mut out = ctx.run_ui(raw, |ui| {
                draw(ui, &snap, &hb, &mut state, &mut cmds);
            });
            out.textures_delta.clear();
        };

        // Initial settle frames.
        step_frame(vec![]);
        step_frame(vec![]);

        // Header has 2 buttons (Close, Refresh) + 16 Install cards.
        let mut distinct_focused = std::collections::HashSet::new();
        for step in 0..18 {
            step_frame(tab_events());
            for _ in 0..8 {
                step_frame(vec![]);
            }
            let focused_id = ctx
                .memory(|m| m.focused())
                .unwrap_or_else(|| panic!("step {step}: expected a focused modal control"));
            distinct_focused.insert(focused_id);
            let rect = ctx
                .read_response(focused_id)
                .unwrap_or_else(|| panic!("step {step}: missing response rect for focused widget"))
                .rect;
            assert!(
                rect.top() >= modal_rect.top() && rect.bottom() <= modal_rect.bottom(),
                "step {step}: focused button rect {rect:?} escaped visible modal viewport {modal_rect:?}"
            );
        }
        assert_eq!(distinct_focused.len(), 18);
    }

    #[test]
    fn card_renders_decoded_cover_texture_and_falls_back_to_procedural_when_absent() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut state = FreeGamesModalState::default();
        let snap = CouchHomeSnapshot::default();
        let rgba = [32u8, 160, 240, 255].repeat(20 * 14);
        let entries = [
            HomebrewGameItem {
                id: "with-cover",
                title: "With Cover",
                author: "dev-a",
                genre: "Action",
                license: "MIT",
                summary: Some("Has a real sourced cover."),
                size_bytes: 1024 * 1024,
                format: "z64",
                status: HomebrewInstallStatus::Available,
                cover: Some(crate::couch::model::ThumbnailImage {
                    id: 77,
                    width: 20,
                    height: 14,
                    rgba: &rgba,
                }),
            },
            HomebrewGameItem {
                id: "without-cover",
                title: "Without Cover",
                author: "dev-b",
                genre: "Puzzle",
                license: "MIT",
                summary: Some("Uses procedural fallback."),
                size_bytes: 512 * 1024,
                format: "z64",
                status: HomebrewInstallStatus::Available,
                cover: None,
            },
        ];
        let hb = HomebrewShelfUi {
            open: true,
            catalog: HomebrewCatalogState::Ready,
            entries: &entries,
            busy_id: None,
            notice: None,
        };
        let _ = run_modal(&ctx, &snap, &hb, &mut state, vec![]);
        let (out, _, painted) = run_modal(&ctx, &snap, &hb, &mut state, vec![]);
        assert!(painted);
        fn collect_textured_rects(shape: &egui::Shape, acc: &mut Vec<Rect>) {
            match shape {
                egui::Shape::Rect(rect_shape) if rect_shape.brush.is_some() => {
                    acc.push(rect_shape.rect);
                }
                egui::Shape::Vec(shapes) => {
                    for s in shapes {
                        collect_textured_rects(s, acc);
                    }
                }
                _ => {}
            }
        }
        let mut textured_rects = Vec::new();
        for clipped in &out.shapes {
            collect_textured_rects(&clipped.shape, &mut textured_rects);
        }
        assert_eq!(
            textured_rects.len(),
            1,
            "expected exactly 1 textured cover card for with-cover"
        );
        let aspect = textured_rects[0].aspect_ratio();
        assert!(
            (aspect - (10.0 / 7.0)).abs() < 0.05,
            "expected ~10:7 cover aspect ratio, got {aspect}"
        );
    }
}
