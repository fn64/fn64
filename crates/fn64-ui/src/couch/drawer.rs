//! The docked in-game "Couch Drawer".

use egui::{CornerRadius, Rect, RichText, Sense, Stroke, Ui, Vec2};

use super::model::{
    AccessoriesState, ControlsState, CouchCommand, DrawerTab, EngineMode, ExportStatus,
    FastForwardHotkey, GameAspect, GameSnapshot, InternalResolution, LatencyPresetChoice,
    LiveStats, MouseRouteMode, P1AccessoryChoice, PortOccupant, PresentModeOption, RoomPhase,
    TextureAction, TextureImportAction, ViewFilter, VisualPreset,
};
use super::room::{chat_composer, chat_lines, link_indicator, notice_card};
use super::save_cards::{draw_active_save_summary, draw_saves_tab, SaveCardsState};
use super::theme::{ALERT, AMBER, CANVAS, EMERALD, HAIRLINE, SURFACE, TEXT, TEXT_MUTED};
use super::widgets::{
    automatic_native_switch, card_frame, child_at, hline, native_status, port_badge, port_status,
    primary_button, segmented, tab, COMPILE_NATIVE,
};

const CHAT_MIN_HEIGHT: f32 = 96.0;
/// Fixed height reserved at the bottom of the side panel for the live stats
/// card so fallback reasons never cause vertical layout jumps.
const LIVE_STATS_BASE_HEIGHT: f32 = 112.0;
const LIVE_STATS_EXTENDED_HEIGHT: f32 = 148.0;

#[derive(Debug, Default)]
pub(super) struct DrawerState {
    pub tab: DrawerTab,
    pub chat_input: String,
    pub save_cards: SaveCardsState,
}

/// Draw into `rect` and report whether the push-to-talk button is held.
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

    let (body_rect, stats_rect) = if let Some(stats) = snapshot.live_stats {
        let extra_rows = usize::from(stats.predicted_raster.is_some() || stats.hd_coverage.is_some())
            + usize::from(
                stats.negotiated_present_mode.is_some() || stats.audio_underrun_delta.is_some(),
            );
        let panel_height = if extra_rows > 0 {
            LIVE_STATS_EXTENDED_HEIGHT
        } else {
            LIVE_STATS_BASE_HEIGHT
        };
        let available = ui.available_rect_before_wrap();
        let split = (available.bottom() - panel_height).max(available.top());
        (
            Rect::from_min_max(available.min, egui::pos2(available.right(), split)),
            Some(Rect::from_min_max(
                egui::pos2(available.left(), split),
                available.max,
            )),
        )
    } else {
        (ui.available_rect_before_wrap(), None)
    };

    let mut body_ui = child_at(ui, body_rect);
    let ptt_held = match state.tab {
        DrawerTab::Couch => draw_couch_tab(&mut body_ui, snapshot, state, commands),
        DrawerTab::Saves => {
            scroll(&mut body_ui, "fn64-drawer-saves", |ui| {
                draw_saves_tab(
                    ui,
                    snapshot.save_states.as_ref(),
                    &mut state.save_cards,
                    commands,
                );
            });
            false
        }
        DrawerTab::VisualsAndMods => {
            scroll(&mut body_ui, "fn64-drawer-visuals", |ui| {
                draw_visuals_tab(ui, snapshot, commands);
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
    // Composer stays pinned; players and chat share the rest. When `live_stats`
    // is pinned at the bottom of the whole drawer, the legacy pill is omitted.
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
                            ui.add(egui::Label::new(RichText::new(port.name).strong()).truncate());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(port_status(port)).small().color(TEXT_MUTED),
                                )
                                .truncate(),
                            );
                        }
                    });
                });
            }
            if let Some(room) = &snapshot.room {
                let watching: Vec<&str> = room
                    .members
                    .iter()
                    .filter(|member| member.seat.is_none())
                    .map(|member| member.name)
                    .collect();
                if !watching.is_empty() {
                    let text = format!("Watching: {}", watching.join(", "));
                    ui.label(RichText::new(text).small().color(TEXT_MUTED));
                }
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
                    let label = if room.is_host { "End Match" } else { "Leave Match" };
                    if ui.button(label).clicked() {
                        commands.push(CouchCommand::EndMatch);
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                if ui.selectable_label(snapshot.muted, "Mute").clicked() {
                    commands.push(CouchCommand::SetMuted(!snapshot.muted));
                }
                if ui.selectable_label(snapshot.deafened, "Deafen").clicked() {
                    commands.push(CouchCommand::SetDeafened(!snapshot.deafened));
                }
                let ptt = ui.add_enabled(
                    snapshot.room.is_some() && !snapshot.muted,
                    egui::Button::new("PTT").sense(Sense::click_and_drag()),
                );
                ptt_held = ptt.is_pointer_button_down_on() && ptt.enabled();
            });
            if let Some(states) = snapshot.save_states.as_ref() {
                ui.add_space(6.0);
                if draw_active_save_summary(ui, states, &mut state.save_cards, commands) {
                    open_saves = true;
                }
            }
            if let Some(controls) = snapshot.controls {
                ui.add_space(6.0);
                draw_controls_section(ui, controls, commands);
            }
            if let Some(accessories) = snapshot.accessories.as_ref() {
                ui.add_space(6.0);
                draw_accessories_section(ui, accessories, commands);
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new("ROOM CHAT")
                    .small()
                    .strong()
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
            // Chat scrolls on its own so new lines never push the players away.
            let height = ui.available_height().max(CHAT_MIN_HEIGHT);
            chat_lines(ui, "fn64-drawer-chat", snapshot.chat, height);
        });
    if open_saves {
        state.tab = DrawerTab::Saves;
    }

    let mut lower_ui = child_at(ui, lower);
    let ui = &mut lower_ui;
    ui.add_space(6.0);
    let in_room = snapshot.room.is_some();
    chat_composer(ui, in_room, &mut state.chat_input, commands);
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
        .map_or_else(|| "-- VI/s".to_owned(), |v| format!("{v:.1} VI/s"));
    let ms = stats
        .frame_time_ms
        .filter(|v| v.is_finite())
        .map_or_else(|| "-- ms".to_owned(), |v| format!("{v:.1} ms"));
    format!("{fps} · {vi} · {ms}")
}

fn format_scale_line(stats: &LiveStats<'_>) -> (String, ScaleTone) {
    let req = stats.requested_scale.max(1);
    let act = stats.actual_scale.max(1);
    if req <= 1 {
        ("1x (native)".to_owned(), ScaleTone::Normal)
    } else if act >= req {
        (format!("{req}x -> {act}x"), ScaleTone::Active)
    } else if let Some(progress) = stats.recovery {
        let reason = progress.last_blocker.unwrap_or("warming up");
        (
            format!(
                "{req}x -> {act}x · {}/{} · {reason}",
                progress.consecutive, progress.required
            ),
            ScaleTone::Fallback,
        )
    } else if let Some(reason) = stats.scale_fallback_reason {
        (
            format!("{req}x -> {act}x (fallback: {reason})"),
            ScaleTone::Fallback,
        )
    } else {
        (format!("{req}x -> {act}x (fallback)"), ScaleTone::Fallback)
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
        (Some(r), Some(c)) => Some(("HD", format!("{r} · {c}"))),
        (None, Some(c)) => Some(("HD", c)),
        (Some(r), None) => Some(("Raster", r)),
        (None, None) => None,
    }
}

fn format_latency_line(stats: &LiveStats<'_>) -> Option<(String, bool)> {
    let mut parts = Vec::new();
    if let Some(mode) = stats.negotiated_present_mode {
        if let Some(latency) = stats.max_frame_latency {
            parts.push(format!("{mode} (L{latency})"));
        } else {
            parts.push(mode.to_owned());
        }
    }
    if let Some(preset) = stats.latency_preset_label {
        parts.push(preset.to_owned());
    }
    let underrun_warn = stats.audio_underrun_delta.is_some_and(|delta| delta > 0);
    if let Some(delta) = stats.audio_underrun_delta {
        parts.push(format!("underruns +{delta}"));
    }
    (!parts.is_empty()).then(|| (parts.join(" · "), underrun_warn))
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
    let ui = &mut panel;
    let header = match snapshot.save_chip {
        Some(chip) if !chip.is_empty() => format!("LIVE STATS · {chip}"),
        _ => "LIVE STATS".to_owned(),
    };
    let rate_text = format_rate_line(&stats);
    let rate_measured = stats.present_fps.is_some()
        || stats.vi_fps.is_some()
        || stats.frame_time_ms.is_some();
    let (scale_text, scale_tone) = format_scale_line(&stats);
    let scale_color = match scale_tone {
        ScaleTone::Normal => TEXT,
        ScaleTone::Active => EMERALD,
        ScaleTone::Fallback => AMBER,
    };
    let hd_line = format_hd_line(&stats);
    let latency_line = format_latency_line(&stats);

    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.label(RichText::new(header).small().strong().color(TEXT_MUTED));
            ui.label(
                RichText::new(rate_text)
                    .monospace()
                    .small()
                    .color(if rate_measured { TEXT } else { TEXT_MUTED }),
            );
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new("Engine").small().color(TEXT_MUTED));
                ui.label(
                    RichText::new(snapshot.engine.stats_label())
                        .monospace()
                        .small()
                        .color(TEXT),
                );
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new("Scale").small().color(TEXT_MUTED));
                ui.label(
                    RichText::new(scale_text)
                        .monospace()
                        .small()
                        .color(scale_color),
                );
            });
            if let Some((prefix, text)) = hd_line {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(RichText::new(prefix).small().color(TEXT_MUTED));
                    ui.label(RichText::new(text).monospace().small().color(TEXT));
                });
            }
            if let Some((text, underrun_warn)) = latency_line {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(RichText::new("Latency").small().color(TEXT_MUTED));
                    ui.label(
                        RichText::new(text)
                            .monospace()
                            .small()
                            .color(if underrun_warn { AMBER } else { TEXT }),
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
        "{} · {fps} · {}",
        snapshot.save_chip.unwrap_or("no save"),
        snapshot.engine.label()
    );
    egui::Frame::new()
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(RichText::new(text).monospace().small().color(TEXT_MUTED));
        });
}

fn section(ui: &mut Ui, label: &str) {
    ui.add_space(8.0);
    ui.label(RichText::new(label).small().strong().color(TEXT_MUTED));
}

fn draw_visuals_tab(ui: &mut Ui, snapshot: &GameSnapshot<'_>, commands: &mut Vec<CouchCommand>) {
    let visuals = snapshot.visuals;
    section(ui, "VISUAL PRESETS");
    ui.horizontal_wrapped(|ui| {
        for (preset, name) in [
            (VisualPreset::Original, "Original"),
            (VisualPreset::CrispHd, "Crisp HD"),
            (VisualPreset::Crt, "CRT"),
        ] {
            if ui.button(name).clicked() {
                commands.push(CouchCommand::ApplyPreset(preset));
            }
        }
        if snapshot.can_restore && ui.button("Restore").clicked() {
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
            (true, Some(scale), true) => format!("Auto -> {scale}× · {w}×{h} (8.4M px cap)"),
            (true, Some(scale), false) => format!("Auto -> {scale}× · {w}×{h}"),
            _ => format!("Predicted raster: {w}×{h}"),
        };
        ui.small(note);
    }
    section(ui, "ASPECT");
    if let Some(camera) = visuals.camera {
        ui.label(camera);
        ui.small(if snapshot.in_match {
            "Camera changes are locked during online matches."
        } else {
            "Change the camera in Settings (F1). Presets leave it unchanged."
        });
    } else {
        if let Some(value) = segmented(
            ui,
            visuals.aspect,
            &[(GameAspect::FourThree, "4:3"), (GameAspect::Fill, "Fill")],
        ) {
            commands.push(CouchCommand::SetAspect(value));
        }
        ui.small("No camera profile. Fill stretches the image without changing the view.");
    }
    section(ui, "FILTER");
    if let Some(value) = segmented(
        ui,
        visuals.filter,
        &[
            (ViewFilter::Clean, "Clean"),
            (ViewFilter::CrtScanlines, "Scanlines"),
            (ViewFilter::ApertureGrille, "Grille"),
            (ViewFilter::N64Blur, "N64 Blur"),
        ],
    ) {
        commands.push(CouchCommand::SetFilter(value));
    }
    section(ui, "SYNC");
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
            "Present: {} (max latency {})",
            latency.negotiated_present_mode, latency.max_frame_latency
        ));
        if latency.audio_available {
            let delta = latency.audio_underrun_delta.unwrap_or(0);
            ui.small(format!(
                "Audio queue target: {} ms · underrun delta +{delta}",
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

    section(ui, "LOCAL TEXTURES");
    let Some(pack) = snapshot.textures else {
        ui.small("Texture folders need a game profile.");
        return;
    };
    let drop_stroke = if pack.drop_hovered {
        Stroke::new(1.5, EMERALD)
    } else {
        Stroke::new(1.0, HAIRLINE)
    };
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(drop_stroke)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let prompt = if pack.drop_hovered {
                "Drop folder or .nrm archive to inspect/load textures"
            } else {
                "Drop a local pack folder or .nrm archive here, or use Import below."
            };
            let color = if pack.drop_hovered {
                EMERALD
            } else {
                TEXT_MUTED
            };
            ui.label(RichText::new(prompt).small().color(color));
        });

    let mut overrides_enabled = pack.overrides_enabled;
    let mut dump_enabled = pack.dumping;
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
                egui::Checkbox::new(&mut dump_enabled, "Dump textures"),
            )
            .changed()
        {
            commands.push(CouchCommand::Texture(TextureAction::SetDump(dump_enabled)));
        }
    });

    if let Some(count) = pack.indexed {
        let mut summary = format!("{count} indexed overrides");
        if pack.loaded_on_gpu > 0 {
            summary.push_str(&format!(" ({} loaded)", pack.loaded_on_gpu));
        }
        if pack.generation > 0 {
            summary.push_str(&format!(" · gen {}", pack.generation));
        }
        ui.label(summary);
    }
    if let Some(reason) = pack.inactive_reason {
        ui.label(RichText::new(reason).small().color(AMBER));
    }

    ui.horizontal_wrapped(|ui| {
        for (name, action) in [
            ("Choose Folder…", TextureAction::ChooseFolder),
            ("Open Texture Folder", TextureAction::OpenFolder),
            ("Copy Path", TextureAction::CopyPath),
            ("Reload", TextureAction::Reload),
        ] {
            let needs_renderer = matches!(
                action,
                TextureAction::ChooseFolder | TextureAction::Reload
            );
            let available = !needs_renderer || pack.indexed.is_some();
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
        if pack.busy && ui.button("Cancel").clicked() {
            commands.push(CouchCommand::Texture(TextureAction::Cancel));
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
            progress.push_str(&format!(" · {} existing", pack.skipped_existing_dumps));
        }
        if pack.dump_errors > 0 {
            progress.push_str(&format!(" · {} errors", pack.dump_errors));
        }
        ui.label(RichText::new(progress).monospace().small().color(TEXT_MUTED));
    }
    ui.small(format!("Dumps in {}", pack.dumps));
    if pack.observed_tiles > 0 || pack.observations_invalidated.is_some() {
        ui.label(
            RichText::new(format!("Observed tiles (session): {}", pack.observed_tiles))
                .monospace()
                .small()
                .color(TEXT_MUTED),
        );
    }
    if let Some(inv) = pack.observations_invalidated {
        ui.label(RichText::new(inv).small().color(AMBER));
    }
    if let Some(tree_hash) = pack.last_import_tree_hash {
        let short_tree = &tree_hash[..tree_hash.len().min(12)];
        ui.label(
            RichText::new(format!("Imported tree: {short_tree}…"))
                .monospace()
                .small()
                .color(EMERALD),
        );
    }

    ui.add_space(4.0);
    ui.label(
        RichText::new("CONVERT / INSPECT (EVIDENCE-BACKED)")
            .small()
            .strong()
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
                format!("INSPECT ONLY · Job #{}", preview.job_id)
            } else if preview.is_nrm {
                format!("NRM IMPORT PREVIEW · Job #{}", preview.job_id)
            } else {
                format!("IMPORT PREVIEW · Job #{}", preview.job_id)
            };
            ui.label(
                RichText::new(title)
                    .small()
                    .strong()
                    .color(if preview.inspection_only { AMBER } else { EMERALD }),
            );
            ui.add(
                egui::Label::new(RichText::new(preview.source_label).small().color(TEXT_MUTED))
                    .truncate(),
            );
            if let Some(nrm) = preview.nrm_info {
                let mut id_line = format!("{} v{}", nrm.id, nrm.version);
                if !nrm.game_id.is_empty() {
                    id_line.push_str(&format!(" · game_id: {}", nrm.game_id));
                }
                ui.label(RichText::new(id_line).monospace().small().color(TEXT));
                if let Some(name) = nrm.display_name {
                    ui.label(RichText::new(name).small().color(TEXT));
                }
                if !nrm.authors.is_empty() {
                    ui.small(format!("Authors: {}", nrm.authors));
                }
                if !nrm.dependencies.is_empty() {
                    ui.label(
                        RichText::new(format!("Dependencies: {}", nrm.dependencies))
                            .small()
                            .color(AMBER),
                    );
                }
                if !nrm.unknown_fields.is_empty() {
                    ui.small(format!("Unknown fields (not granted): {}", nrm.unknown_fields));
                }
                if let Some(reason) = nrm.metadata_only_reason {
                    ui.label(RichText::new(reason).small().color(AMBER));
                }
            }

            let counts_line = format!(
                "Proven {} · Manual {} · Unmatched {} · Ambiguous {} · Unsupported {} · Invalid {} · Unsafe {}",
                preview.proven_count,
                preview.manual_count,
                preview.unmatched_count,
                preview.ambiguous_count,
                preview.unsupported_count,
                preview.invalid_count,
                preview.unsafe_count
            );
            ui.label(RichText::new(counts_line).monospace().small().color(TEXT));
            if preview.coalesced_duplicates > 0 {
                ui.small(format!(
                    "Coalesced {} byte-identical duplicate(s).",
                    preview.coalesced_duplicates
                ));
            }

            for row in preview.rows {
                let tone = match row.category {
                    "proven" | "manual" => EMERALD,
                    "unmatched" | "ambiguous" | "unsupported" => AMBER,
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
                    .small()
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
                        .add_enabled(preview.page_index > 0 && !pack.busy, egui::Button::new("Prev").small())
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
                ui.label(RichText::new(reason).small().color(AMBER));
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

    if pack.busy {
        ui.label("Working…");
    }
    if let Some(message) = pack.message {
        let color = if pack.message_is_error { ALERT } else { TEXT };
        ui.label(RichText::new(message).color(color));
    }

    if pack.rejected_preview {
        ui.label(
            RichText::new("Last scan rejected — previous pack kept active.")
                .small()
                .color(ALERT),
        );
    }

    if pack.invalid_total > 0 {
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Invalid files ({})", pack.invalid_total))
                .small()
                .strong()
                .color(ALERT),
        );
        for bad in pack.invalid {
            ui.label(
                RichText::new(format!(
                    "{}: {} — {}",
                    bad.file_name, bad.category, bad.detail
                ))
                .small()
                .color(ALERT),
            );
        }
        if pack.invalid_total > pack.invalid.len() {
            ui.label(
                RichText::new(format!(
                    "+{} more invalid",
                    pack.invalid_total - pack.invalid.len()
                ))
                .small()
                .color(TEXT_MUTED),
            );
        }
    }

    if pack.conflicts_total > 0 {
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Format conflicts ({})", pack.conflicts_total))
                .small()
                .strong()
                .color(AMBER),
        );
        for conflict in pack.conflicts {
            ui.label(
                RichText::new(format!(
                    "{} shadows {}",
                    conflict.winner_file, conflict.shadowed_file
                ))
                .small()
                .color(AMBER),
            );
        }
        if pack.conflicts_total > pack.conflicts.len() {
            ui.label(
                RichText::new(format!(
                    "+{} more conflicts",
                    pack.conflicts_total - pack.conflicts.len()
                ))
                .small()
                .color(TEXT_MUTED),
            );
        }
    }

    if pack.matched_total > 0 {
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Matched keys ({})", pack.matched_total))
                .small()
                .strong()
                .color(TEXT_MUTED),
        );
        for item in pack.matched {
            let short_hash = &item.hash[..item.hash.len().min(12)];
            let label = if item.width > 0 && item.height > 0 {
                format!(
                    "{short_hash}… · {} · {}×{}",
                    item.format, item.width, item.height
                )
            } else {
                format!("{short_hash}… · {} · validating…", item.format)
            };
            ui.label(RichText::new(label).monospace().small().color(TEXT));
        }
        if pack.matched_total > pack.matched.len() {
            ui.label(
                RichText::new(format!(
                    "+{} more matched",
                    pack.matched_total - pack.matched.len()
                ))
                .small()
                .color(TEXT_MUTED),
            );
        }
    }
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
                    .small()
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
            if ui.button(label).clicked() {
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
            ExportStatus::Done { path } => (format!("Exported to {path}"), EMERALD),
            ExportStatus::Failed { message } => (format!("Export failed: {message}"), ALERT),
        };
        ui.label(RichText::new(text).color(color));
    });
}

fn draw_controls_section(
    ui: &mut Ui,
    controls: ControlsState<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    let header = if controls.per_game_profile {
        "CONTROLS · Per-Game"
    } else {
        "CONTROLS · Global"
    };
    egui::CollapsingHeader::new(RichText::new(header).small().strong().color(TEXT_MUTED))
        .id_salt("fn64-drawer-controls")
        .default_open(false)
        .show(ui, |ui| {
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
                let cap_note = if controls.mouse_captured {
                    "Mouse captured (Esc, Tab, or focus loss releases)."
                } else {
                    "Close drawer (Tab) and click game to capture. Esc or focus loss releases."
                };
                ui.small(cap_note);
            }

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
            if let Some(reason) = controls.fast_forward_blocked {
                ui.label(RichText::new(reason).small().color(AMBER));
            } else if controls.fast_forward_active {
                ui.label(
                    RichText::new("Fast-forward active (audio muted).")
                        .small()
                        .color(EMERALD),
                );
            } else {
                ui.small("Hold key to accelerate eligible offline play.");
            }
        });
}

fn draw_accessories_section(
    ui: &mut Ui,
    accessories: &AccessoriesState<'_>,
    commands: &mut Vec<CouchCommand>,
) {
    let header = format!("ACCESSORIES · P1 {}", accessories.active_p1.label());
    egui::CollapsingHeader::new(RichText::new(header).small().strong().color(TEXT_MUTED))
        .id_salt("fn64-drawer-accessories")
        .default_open(false)
        .show(ui, |ui| {
            section(ui, "P1-P4 PORT MAP & RUMBLE");
            for port in &accessories.ports {
                card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let dev = port.device_name.unwrap_or("Disconnected");
                        ui.label(RichText::new(format!("P{}: {dev}", port.port)).strong());
                    });
                    let guest_motor = if port.guest_motor_active {
                        "Guest motor: ON"
                    } else {
                        "Guest motor: Off"
                    };
                    let host_haptics = port.host_haptics.label();
                    ui.label(
                        RichText::new(format!("{guest_motor} · {host_haptics}"))
                            .small()
                            .color(if port.guest_motor_active {
                                EMERALD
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
                ui.label(RichText::new(reason).small().color(AMBER));
            } else if accessories.p1_restart_required {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Active: {}. Restart to switch to {}.",
                            accessories.active_p1.label(),
                            accessories.saved_p1.label()
                        ))
                        .small()
                        .color(AMBER),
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
                                .small(),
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
                ui.label(RichText::new(status).small().color(TEXT_MUTED));
            }
        });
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
            texts.iter().any(|t| t.contains("CONTROLS · Per-Game")),
            "expected controls header in {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("ACCESSORIES · P1 Rumble Pak")),
            "expected accessories header in {texts:?}"
        );
        assert!(frame.commands.is_empty() || frame.commands.iter().all(|c| !matches!(c, CouchCommand::RestorePakBackup { .. })));
    }
}
