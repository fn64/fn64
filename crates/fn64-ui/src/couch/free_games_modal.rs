//! Curated Free Open-Source Games modal (`#1280`).
//!
//! Strictly opt-in: this view never triggers network activity until the user
//! opens it from zero-ROM FTUX or Library (`+ Free Games`) or clicks Refresh
//! / Install. Each card displays title, author, genre, SPDX license, size, and
//! a 1-click Install / Cancel / Installed / Play action.

use egui::{Color32, CornerRadius, Id, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::focus::{FocusGraph, FocusZone, FocusZoneId};
use super::model::{
    CouchCommand, CouchHomeSnapshot, HomebrewCatalogState, HomebrewGameItem,
    HomebrewInstallStatus, HomebrewShelfUi,
};
use super::theme::{
    display_font, mono_medium, ui_medium, ui_regular, ui_semibold, ALERT, BUILDING, CANVAS,
    HAIRLINE, HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED,
    TEXT_SECONDARY,
};
use super::widgets::{primary_button, secondary_button, status_dot};

pub const LAYER_ID_SALT: &str = "fn64-free-games-modal-layer";

/// Persistent UI state for the Free Open-Source Games modal.
#[derive(Debug, Default)]
pub struct FreeGamesModalState {
    pub focus: FocusGraph,
}

impl FreeGamesModalState {
    pub fn focus_graph(&self) -> &FocusGraph {
        &self.focus
    }
}

/// Render the Free Open-Source Games modal when open. Returns `true` when painted.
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
    let modal_w = (screen.width() - 48.0).clamp(380.0, 920.0);
    let modal_h = (screen.height() - 48.0).clamp(360.0, 720.0);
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
                Color32::from_rgba_unmultiplied(6, 7, 10, 204),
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
                SURFACE_ELEVATED,
                Stroke::new(1.0, HAIRLINE_STRONG),
                StrokeKind::Inside,
            );
            let mut content_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(modal_rect.shrink2(Vec2::new(22.0, 18.0)))
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );

            // Header row.
            content_ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new("Free Open-Source Games")
                            .font(display_font(22.0))
                            .color(TEXT),
                    );
                    ui.label(
                        RichText::new(
                            "Curated open-source N64 games. Downloads verify SHA-256 before install.",
                        )
                        .font(ui_regular(12.5))
                        .color(TEXT_MUTED),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    let close = secondary_button(ui, "Close");
                    zone.register(close.id);
                    if close.clicked() {
                        commands.push(CouchCommand::CloseFreeGames);
                    }
                    let loading = matches!(homebrew.catalog, HomebrewCatalogState::Loading);
                    let refresh = ui
                        .add_enabled_ui(!loading, |ui| secondary_button(ui, "Refresh"))
                        .inner;
                    zone.register_enabled(refresh.id, !loading);
                    if refresh.clicked() {
                        commands.push(CouchCommand::RefreshFreeGames);
                    }
                });
            });
            content_ui.add_space(8.0);
            if let Some(notice) = homebrew.notice {
                content_ui.label(
                    RichText::new(notice)
                        .font(ui_medium(12.5))
                        .color(TEXT_SECONDARY),
                );
                content_ui.add_space(6.0);
            }
            content_ui.separator();
            content_ui.add_space(8.0);

            egui::ScrollArea::vertical()
                .id_salt("fn64-free-games-scroll")
                .auto_shrink([false, false])
                .show(&mut content_ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 10.0;
                    match homebrew.catalog {
                        HomebrewCatalogState::Idle => {
                            ui.label(
                                RichText::new(
                                    "Browse curated open-source N64 games on demand. No network requests run until you load the catalog.",
                                )
                                .font(ui_regular(13.0))
                                .color(TEXT_SECONDARY),
                            );
                            let load = primary_button(ui, "Load Catalog");
                            if load.gained_focus() {
                                load.scroll_to_me(None);
                            }
                            zone.register(load.id);
                            if load.clicked() {
                                commands.push(CouchCommand::RefreshFreeGames);
                            }
                        }
                        HomebrewCatalogState::Loading => {
                            ui.horizontal(|ui| {
                                status_dot(ui, BUILDING);
                                ui.label(
                                    RichText::new("Loading free open-source games catalog...")
                                        .font(ui_medium(13.5))
                                        .color(TEXT),
                                );
                            });
                            let cancel = secondary_button(ui, "Cancel");
                            if cancel.gained_focus() {
                                cancel.scroll_to_me(None);
                            }
                            zone.register(cancel.id);
                            if cancel.clicked() {
                                commands.push(CouchCommand::CancelFreeGame);
                            }
                        }
                        HomebrewCatalogState::Error { message } => {
                            ui.label(
                                RichText::new(message)
                                    .font(ui_medium(13.0))
                                    .color(ALERT),
                            );
                            let retry = primary_button(ui, "Retry");
                            if retry.gained_focus() {
                                retry.scroll_to_me(None);
                            }
                            zone.register(retry.id);
                            if retry.clicked() {
                                commands.push(CouchCommand::RefreshFreeGames);
                            }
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
                            let columns = if avail_w >= 640.0 { 2 } else { 1 };
                            let gap = 12.0;
                            let card_w = (avail_w - gap * (columns - 1) as f32) / columns as f32;
                            for row in homebrew.entries.chunks(columns) {
                                ui.horizontal_top(|ui| {
                                    ui.spacing_mut().item_spacing.x = gap;
                                    for item in row {
                                        draw_card(
                                            ui,
                                            item,
                                            card_w,
                                            homebrew.busy_id,
                                            ftue_active,
                                            &mut zone,
                                            commands,
                                        );
                                    }
                                });
                            }
                        }
                    }
                });
        });

    state.focus.register_zone(zone);
    state.focus.ensure_valid_focus();
    true
}

fn draw_card(
    ui: &mut Ui,
    item: &HomebrewGameItem<'_>,
    width: f32,
    busy_id: Option<&str>,
    ftue_active: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let another_busy = busy_id.is_some_and(|busy| busy != item.id);
    let inner_w = (width - 28.0).max(160.0);
    ui.push_id(item.id, |ui| {
    ui.vertical(|ui| {
        ui.set_width(width);
        egui::Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_min_width(inner_w);
                ui.set_max_width(inner_w);
                ui.spacing_mut().item_spacing.y = 6.0;

                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(item.title)
                                .font(ui_semibold(15.0))
                                .color(TEXT),
                        )
                        .truncate(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        badge(ui, item.license, TEXT_SECONDARY);
                    });
                });

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    badge(ui, item.genre, TEXT);
                    ui.label(
                        RichText::new(format!(
                            "by {} / {} / {}",
                            item.author,
                            format_size(item.size_bytes),
                            item.format.to_ascii_uppercase()
                        ))
                        .font(ui_regular(11.5))
                        .color(TEXT_MUTED),
                    );
                });

                if let Some(summary) = item.summary {
                    ui.label(
                        RichText::new(summary)
                            .font(ui_regular(12.0))
                            .color(TEXT_SECONDARY),
                    );
                }

                ui.add_space(2.0);
                match item.status {
                    HomebrewInstallStatus::Available => {
                        let install = ui
                            .add_enabled_ui(!another_busy, |ui| primary_button(ui, "Install"))
                            .inner;
                        if install.gained_focus() {
                            install.scroll_to_me(None);
                        }
                        zone.register_enabled(install.id, !another_busy);
                        if install.clicked() {
                            commands.push(CouchCommand::InstallFreeGame {
                                id: item.id.to_owned(),
                            });
                        }
                    }
                    HomebrewInstallStatus::Downloading {
                        received_bytes,
                        total_bytes,
                    } => {
                        let total = total_bytes.max(1);
                        let frac = (received_bytes as f32 / total as f32).clamp(0.0, 1.0);
                        let pct = (frac * 100.0).round() as u32;
                        let (bar, _) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 5.0),
                            Sense::hover(),
                        );
                        ui.painter().rect_filled(bar, CornerRadius::same(3), RAISED);
                        ui.painter().rect_filled(
                            Rect::from_min_size(
                                bar.min,
                                Vec2::new(bar.width() * frac, bar.height()),
                            ),
                            CornerRadius::same(3),
                            BUILDING,
                        );
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Downloading {pct}% ({} / {})",
                                    format_size(received_bytes),
                                    format_size(total_bytes)
                                ))
                                .font(mono_medium(11.0))
                                .color(TEXT_SECONDARY),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let cancel = secondary_button(ui, "Cancel");
                                    if cancel.gained_focus() {
                                        cancel.scroll_to_me(None);
                                    }
                                    zone.register(cancel.id);
                                    if cancel.clicked() {
                                        commands.push(CouchCommand::CancelFreeGame);
                                    }
                                },
                            );
                        });
                    }
                    HomebrewInstallStatus::Verifying => {
                        ui.horizontal(|ui| {
                            status_dot(ui, BUILDING);
                            ui.label(
                                RichText::new("Verifying SHA-256...")
                                    .font(ui_medium(12.0))
                                    .color(TEXT_SECONDARY),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let cancel = secondary_button(ui, "Cancel");
                                    if cancel.gained_focus() {
                                        cancel.scroll_to_me(None);
                                    }
                                    zone.register(cancel.id);
                                    if cancel.clicked() {
                                        commands.push(CouchCommand::CancelFreeGame);
                                    }
                                },
                            );
                        });
                    }
                    HomebrewInstallStatus::Installed { shelf_game_id } => {
                        ui.horizontal(|ui| {
                            status_dot(ui, READY);
                            ui.label(
                                RichText::new("Installed")
                                    .font(ui_semibold(12.5))
                                    .color(READY),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let play = primary_button(ui, "Play");
                                    if play.gained_focus() {
                                        play.scroll_to_me(None);
                                    }
                                    zone.register(play.id);
                                    if play.clicked() {
                                        commands.push(CouchCommand::CloseFreeGames);
                                        if ftue_active {
                                            commands.push(CouchCommand::CompleteFtue);
                                        }
                                        commands.push(CouchCommand::Play {
                                            id: shelf_game_id.to_owned(),
                                        });
                                    }
                                },
                            );
                        });
                    }
                    HomebrewInstallStatus::Failed { reason } => {
                        ui.label(
                            RichText::new(reason)
                                .font(ui_regular(11.5))
                                .color(ALERT),
                        );
                        let retry = ui
                            .add_enabled_ui(!another_busy, |ui| secondary_button(ui, "Retry"))
                            .inner;
                        if retry.gained_focus() {
                            retry.scroll_to_me(None);
                        }
                        zone.register_enabled(retry.id, !another_busy);
                        if retry.clicked() {
                            commands.push(CouchCommand::InstallFreeGame {
                                id: item.id.to_owned(),
                            });
                        }
                    }
                }
            });
    });
    });
}

fn badge(ui: &mut Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(CANVAS)
        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).font(mono_medium(10.5)).color(color));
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

        // 1. Ready state with available + installed + failed cards.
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
            Vec2::new((screen.width() - 48.0).clamp(380.0, 920.0), (screen.height() - 48.0).clamp(360.0, 720.0)),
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

        // Header has 2 buttons (Close, Refresh) + 16 Install cards (8 rows).
        let mut distinct_focused = std::collections::HashSet::new();
        for step in 0..18 {
            step_frame(tab_events());
            // Allow `gained_focus() -> scroll_to_me(None)` and smooth ScrollArea
            // animation (~0.25s) to settle cleanly.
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
        // All 18 controls (2 header + 16 Install buttons across all 8 rows) were visited.
        assert_eq!(distinct_focused.len(), 18);
    }
}
