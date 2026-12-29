//! Floating Quick Drawer — Video Enhancements panel (`#1268`/`#1258`/`#1269`/
//! `#1270`/`#1271`/`#1246`).
//!
//! Renders the Obsidian Cinema Video Enhancements sub-view with strict
//! [`FeatureAvailability`] gating on every enhancement toggle so unshipped,
//! unsupported, or match-locked controls cannot emit commands and always
//! display an honest reason. Every interactive control registers with
//! [`FocusZoneId::ENHANCEMENTS`]. The drawer pins the hints below the panel.

use egui::{Align2, Color32, CornerRadius, Id, Pos2, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};

use super::focus::{FocusZone, FocusZoneId};
use super::model::{
    CouchCommand, EnhancementsState, FeatureAvailability, GameAspect, GameSnapshot, HudUpscaleMode,
    InternalResolution, LatencyPresetChoice, PresentModeOption, ViewFilter, VisualPreset,
    WidescreenMode,
};
use super::theme::{
    mono_medium, ui_medium, ui_regular, ui_semibold, BUILDING, CANVAS, FOCUS_RING, HAIRLINE,
    HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{secondary_button, status_dot};

const MATCH_LOCK_REASON: &str = "Locked during online matches";

/// Render the Video Enhancements sub-view inside the Floating Quick Drawer.
/// Always returns `true` so `drawer.rs` renders this panel instead of the
/// legacy fallback controls.
pub fn draw(ui: &mut Ui, snapshot: &GameSnapshot<'_>, commands: &mut Vec<CouchCommand>) -> bool {
    let mut zone = FocusZone::new(FocusZoneId::ENHANCEMENTS);
    draw_with_focus(ui, snapshot, &mut zone, commands)
}

/// Render the Video Enhancements sub-view while registering every control into
/// `zone` (`FocusZoneId::ENHANCEMENTS`) for dual-input traversal.
pub fn draw_with_focus(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    let enh = effective_enhancements(snapshot);

    draw_summary_strip(ui, snapshot, &enh);
    ui.add_space(10.0);

    // 1. Look Preset (3-up segmented; reuses CouchCommand::ApplyPreset).
    // Gate Studio Monitor CRT on its live FeatureAvailability so an
    // unavailable/locked CRT backend cannot emit ApplyPreset(Crt).
    section_header(ui, "LOOK PRESET");
    let active_preset = inferred_visual_preset(snapshot, &enh);
    if let Some(preset) = fullwidth_segmented_gated(
        ui,
        "look-preset",
        active_preset,
        &[
            (VisualPreset::Original, "Original", true, None),
            (VisualPreset::CrispHd, "Crisp HD", true, None),
            (
                VisualPreset::Crt,
                "Studio CRT",
                enh.studio_monitor_crt_availability.is_available(),
                enh.studio_monitor_crt_availability.reason(),
            ),
        ],
        zone,
    ) {
        commands.push(CouchCommand::ApplyPreset(preset));
    }
    if snapshot.can_restore || snapshot.preset_message.is_some() {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if snapshot.can_restore {
                let restore = secondary_button(ui, "Restore Previous");
                zone.register(restore.id);
                if restore.clicked() {
                    commands.push(CouchCommand::RestorePreset);
                }
            }
            if let Some(msg) = snapshot.preset_message {
                ui.label(RichText::new(msg).font(ui_regular(11.5)).color(TEXT_MUTED));
            }
        });
    }

    ui.add_space(12.0);

    // 2. Internal Resolution (4-up segmented; reuses CouchCommand::SetResolution).
    section_header(ui, "INTERNAL RESOLUTION");
    if let Some(res) = fullwidth_segmented(
        ui,
        "internal-resolution",
        snapshot.visuals.resolution,
        &[
            (InternalResolution::Original, "1×"),
            (InternalResolution::Double, "2× HD"),
            (InternalResolution::Quadruple, "4× HD"),
            (InternalResolution::Auto, "Auto"),
        ],
        true,
        zone,
    ) {
        commands.push(CouchCommand::SetResolution(res));
    }
    ui.add_space(4.0);
    draw_resolution_readout(ui, snapshot);

    ui.add_space(12.0);

    // 3. True Widescreen (#1258; reuses CouchCommand::SetAspect, strictly gated).
    section_header(ui, "TRUE WIDESCREEN");
    let widescreen_avail = enh.widescreen;
    if let Some(mode) = fullwidth_segmented(
        ui,
        "true-widescreen",
        enh.widescreen_mode,
        &[
            (WidescreenMode::Classic4x3, WidescreenMode::Classic4x3.label()),
            (WidescreenMode::Wide16x9, WidescreenMode::Wide16x9.label()),
            (WidescreenMode::Ultra21x9, WidescreenMode::Ultra21x9.label()),
        ],
        widescreen_avail.is_available(),
        zone,
    ) {
        if widescreen_avail.is_available() {
            commands.push(CouchCommand::SetAspect(mode.to_aspect()));
        }
    }
    ui.add_space(4.0);
    draw_availability_caption(
        ui,
        widescreen_avail,
        "Expands 3D camera field of view cleanly — HUD stays unstretched.",
    );

    ui.add_space(12.0);

    // 4. Core HD Clarity (#1268): 3 inline toggles inside one card.
    section_header(ui, "CORE HD CLARITY");
    draw_grouped_toggle_card(ui, "core-hd-clarity", |ui| {
        if let Some(next) = enhancement_toggle_row(
            ui,
            "anisotropic-16x",
            "16× Anisotropic Filtering",
            "Keeps angled roads and floors sharp at distance.",
            None,
            enh.anisotropic_16x,
            enh.anisotropic_16x_availability,
            false,
            zone,
        ) {
            commands.push(CouchCommand::SetAnisotropic16x(next));
        }
        draw_card_divider(ui);
        if let Some(next) = enhancement_toggle_row(
            ui,
            "deband-32bit",
            "32-Bit Color Debanding",
            "Smooths sky, fog, and shadow gradients.",
            None,
            enh.deband_32bit,
            enh.deband_32bit_availability,
            false,
            zone,
        ) {
            commands.push(CouchCommand::SetDeband32Bit(next));
        }
        draw_card_divider(ui);
        if let Some(next) = enhancement_toggle_row(
            ui,
            "float-precision",
            "High-Precision Geometry",
            "Reduces depth shimmer where surfaces overlap.",
            None,
            enh.float_precision,
            enh.float_precision_availability,
            false,
            zone,
        ) {
            commands.push(CouchCommand::SetFloatPrecision(next));
        }
    });

    ui.add_space(10.0);

    // 5. Remaster Lighting (#1269): Optional toggle card with amber badge.
    draw_grouped_toggle_card(ui, "remaster-lighting-card", |ui| {
        if let Some(next) = enhancement_toggle_row(
            ui,
            "remaster-lighting",
            "Remaster Lighting",
            "Contact Shadows add depth. Bright areas glow softly.",
            Some(PillBadge::amber("Optional")),
            enh.remaster_lighting,
            enh.remaster_lighting_availability,
            true,
            zone,
        ) {
            commands.push(CouchCommand::SetRemasterLighting(next));
        }
    });

    ui.add_space(12.0);

    // 6. 2D HUD & Sprites (#1270): 3-up segmented bar.
    section_header(ui, "2D HUD & SPRITES");
    let hud_avail = enh.hud_upscale_availability;
    if let Some(mode) = fullwidth_segmented(
        ui,
        "hud-sprites",
        enh.hud_upscale,
        &[
            (HudUpscaleMode::Original, HudUpscaleMode::Original.label()),
            (HudUpscaleMode::Sharp, HudUpscaleMode::Sharp.label()),
            (HudUpscaleMode::Smart2D, HudUpscaleMode::Smart2D.label()),
        ],
        hud_avail.is_available(),
        zone,
    ) {
        if hud_avail.is_available() {
            commands.push(CouchCommand::SetHudSpriteUpscale(mode));
        }
    }
    ui.add_space(4.0);
    draw_availability_caption(
        ui,
        hud_avail,
        "Cleanly upscales text, menus, and 2D overlays.",
    );

    ui.add_space(10.0);

    // 7 & 8. Studio Monitor CRT (#1271) + 120 Hz Smooth 3D Motion (#1246).
    let crt_on = enh.studio_monitor_crt;
    let smooth_enabled = snapshot.smooth_motion.is_some_and(|sm| sm.enabled);
    let smooth_active = snapshot
        .smooth_motion
        .is_some_and(|sm| sm.enabled && sm.active);
    let smooth_subtitle = snapshot
        .smooth_motion
        .filter(|sm| sm.enabled && !sm.active)
        .and_then(|sm| sm.inactive_reason)
        .unwrap_or("Smooth 3D camera motion keeps the HUD steady.");
    let smooth_badge = smooth_active.then_some(PillBadge::ready("Active"));

    draw_grouped_toggle_card(ui, "crt-and-motion-card", |ui| {
        if let Some(next) = enhancement_toggle_row(
            ui,
            "studio-monitor-crt",
            "Studio Monitor CRT",
            "Reference aperture grille & soft scanlines.",
            None,
            crt_on,
            enh.studio_monitor_crt_availability,
            false,
            zone,
        ) {
            let filter = if next {
                ViewFilter::StudioMonitorCrt
            } else {
                ViewFilter::Clean
            };
            commands.push(CouchCommand::SetFilter(filter));
        }
        draw_card_divider(ui);
        if let Some(next) = enhancement_toggle_row(
            ui,
            "smooth-3d-motion",
            "120 Hz Smooth 3D Motion",
            smooth_subtitle,
            smooth_badge,
            smooth_enabled,
            enh.smooth_motion_availability,
            false,
            zone,
        ) {
            commands.push(CouchCommand::SetSmoothMotion(next));
        }
    });

    ui.add_space(10.0);

    draw_grouped_toggle_card(ui, "instant-replay-card", |ui| {
        let enabled = snapshot.visuals.instant_replay;
        if let Some(next) = enhancement_toggle_row(
            ui,
            "instant-replay",
            "Instant Replay",
            "Keep the last 30 seconds of video and audio.",
            None,
            enabled,
            FeatureAvailability::Available,
            false,
            zone,
        ) {
            commands.push(CouchCommand::SetInstantReplay(next));
        }
        if enabled {
            let save = secondary_button(ui, "Save Last 30s Clip");
            zone.register(save.id);
            if save.clicked() {
                commands.push(CouchCommand::SaveInstantReplay);
            }
        }
    });
    ui.add_space(10.0);

    // 9. Collapsed Sync & Latency disclosure row.
    draw_sync_and_latency_disclosure(ui, snapshot, zone, commands);

    true
}

fn effective_enhancements<'a>(snapshot: &GameSnapshot<'a>) -> EnhancementsState<'a> {
    let base = snapshot.enhancements.unwrap_or_default();
    if snapshot.in_match {
        base.locked_for_match(MATCH_LOCK_REASON)
    } else {
        base
    }
}

fn inferred_visual_preset(snapshot: &GameSnapshot<'_>, enh: &EnhancementsState<'_>) -> VisualPreset {
    if enh.studio_monitor_crt || snapshot.visuals.filter == ViewFilter::StudioMonitorCrt {
        VisualPreset::Crt
    } else if snapshot.visuals.resolution != InternalResolution::Original {
        VisualPreset::CrispHd
    } else {
        VisualPreset::Original
    }
}

fn draw_summary_strip(ui: &mut Ui, snapshot: &GameSnapshot<'_>, enh: &EnhancementsState<'_>) {
    let title = snapshot.game_title.unwrap_or("Active Session");
    let res = match snapshot.visuals.resolution {
        InternalResolution::Original => "1×",
        InternalResolution::Double => "2× HD",
        InternalResolution::Quadruple => "4× HD",
        InternalResolution::Auto => match snapshot.visuals.resolved_scale {
            Some(4) => "Auto 4× HD",
            Some(2) => "Auto 2× HD",
            _ => "Auto",
        },
    };
    let aspect = match snapshot.visuals.aspect {
        GameAspect::FourThree => match enh.widescreen_mode {
            WidescreenMode::Classic4x3 => "4:3",
            WidescreenMode::Wide16x9 => "16:9",
            WidescreenMode::Ultra21x9 => "21:9",
        },
        GameAspect::Fill => "Fill",
        GameAspect::Wide16x9 => "16:9",
        GameAspect::Ultra21x9 => "21:9",
    };
    let hz = snapshot
        .fps
        .filter(|v| v.is_finite() && *v > 0.0)
        .map_or_else(|| "60 Hz".to_owned(), |v| format!("{v:.0} Hz"));

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        status_dot(ui, READY);
        ui.add(
            egui::Label::new(
                RichText::new(format!("{title}  ·  {res}  ·  {aspect}  ·  {hz}"))
                    .font(mono_medium(11.5))
                    .color(TEXT_SECONDARY),
            )
            .truncate(),
        );
    });
}

fn draw_resolution_readout(ui: &mut Ui, snapshot: &GameSnapshot<'_>) {
    let visuals = snapshot.visuals;
    let left_text = match (
        visuals.predicted_raster,
        visuals.resolution == InternalResolution::Auto,
        visuals.resolved_scale,
        visuals.raster_budget_capped,
    ) {
        (Some((w, h)), true, Some(scale), true) => {
            format!("{w} × {h} · Auto {scale}× (8.4M px cap)")
        }
        (Some((w, h)), true, Some(scale), false) => {
            format!("{w} × {h} · Auto {scale}× · Per-game setting")
        }
        (Some((w, h)), _, _, _) => format!("{w} × {h} · Per-game setting"),
        (None, true, Some(scale), _) => format!("Auto {scale}× · Per-game setting"),
        (None, _, _, _) => "Per-game setting".to_owned(),
    };
    let hd_pct = snapshot
        .live_stats
        .and_then(|s| s.hd_coverage)
        .and_then(|cov| cov.hd_share_percent());

    ui.horizontal(|ui| {
        ui.label(
            RichText::new(left_text)
                .font(mono_medium(11.0))
                .color(TEXT_MUTED),
        );
        if let Some(pct) = hd_pct {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("{pct}% HD"))
                        .font(mono_medium(11.0))
                        .color(READY),
                );
            });
        }
    });
}

fn section_header(ui: &mut Ui, label: &str) {
    ui.label(
        RichText::new(label)
            .font(ui_semibold(11.0))
            .color(TEXT_MUTED),
    );
    ui.add_space(4.0);
}

fn draw_availability_caption(ui: &mut Ui, availability: FeatureAvailability<'_>, default_sub: &str) {
    let text = match availability {
        FeatureAvailability::Unavailable { reason } => reason,
        _ => default_sub,
    };
    ui.label(RichText::new(text).font(ui_regular(11.5)).color(TEXT_MUTED));
    if let FeatureAvailability::LockedInMatch { reason } = availability {
        paint_pill_badge(
            ui,
            PillBadge {
                label: reason,
                accent: TEXT_SECONDARY,
            },
        );
    }
}

fn fullwidth_segmented<T: Copy + PartialEq>(
    ui: &mut Ui,
    id_salt: &str,
    current: T,
    choices: &[(T, &str)],
    enabled: bool,
    zone: &mut FocusZone,
) -> Option<T> {
    let gated: Vec<(T, &str, bool, Option<&str>)> = choices
        .iter()
        .map(|&(value, label)| (value, label, enabled, None))
        .collect();
    fullwidth_segmented_gated(ui, id_salt, current, &gated, zone)
}

fn fullwidth_segmented_gated<T: Copy + PartialEq>(
    ui: &mut Ui,
    id_salt: &str,
    current: T,
    choices: &[(T, &str, bool, Option<&str>)],
    zone: &mut FocusZone,
) -> Option<T> {
    let mut picked = None;
    let any_enabled = choices.iter().any(|(_, _, en, _)| *en);
    let fill = if any_enabled { SURFACE_ELEVATED } else { SURFACE };
    ui.push_id(("fn64-enh-seg", id_salt), |ui| {
        egui::Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(egui::Margin::same(3))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let count = choices.len().max(1) as f32;
                let spacing = 4.0;
                let w = ((ui.available_width() - spacing * (count - 1.0)) / count).max(48.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    for &(value, label, opt_enabled, disabled_reason) in choices {
                        let active = value == current;
                        let sense = if opt_enabled {
                            Sense::CLICK | Sense::FOCUSABLE
                        } else {
                            Sense::hover()
                        };
                        let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(w, 28.0), sense);
                        if !opt_enabled {
                            if let Some(reason) = disabled_reason {
                                resp = resp.on_hover_text(reason);
                            }
                        }
                        zone.register_enabled(resp.id, opt_enabled);
                        let seg_fill = if active {
                            RAISED
                        } else if opt_enabled && resp.hovered() {
                            SURFACE
                        } else {
                            Color32::TRANSPARENT
                        };
                        let seg_stroke = if opt_enabled && resp.has_focus() {
                            Stroke::new(1.5, FOCUS_RING)
                        } else if active {
                            Stroke::new(1.0, HAIRLINE_STRONG)
                        } else {
                            Stroke::NONE
                        };
                        ui.painter().rect(
                            rect,
                            CornerRadius::same(7),
                            seg_fill,
                            seg_stroke,
                            StrokeKind::Inside,
                        );
                        let text_color = match (opt_enabled, active) {
                            (true, true) => TEXT,
                            (false, false) => TEXT_MUTED,
                            _ => TEXT_SECONDARY,
                        };
                        ui.painter().text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            label,
                            if active {
                                ui_semibold(12.0)
                            } else {
                                ui_medium(12.0)
                            },
                            text_color,
                        );
                        let activated = opt_enabled
                            && (resp.clicked()
                                || (resp.has_focus()
                                    && ui.input(|i| {
                                        i.key_pressed(egui::Key::Space)
                                            || i.key_pressed(egui::Key::Enter)
                                    })));
                        if activated && !active {
                            picked = Some(value);
                        }
                    }
                });
            });
    });
    picked
}

fn draw_grouped_toggle_card(ui: &mut Ui, id_salt: &str, body: impl FnOnce(&mut Ui)) {
    ui.push_id(("fn64-enh-card", id_salt), |ui| {
        egui::Frame::new()
            .fill(SURFACE_ELEVATED)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::same(11))
            .inner_margin(egui::Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0;
                body(ui);
            });
    });
}

fn draw_card_divider(ui: &mut Ui) {
    let rect = ui.available_rect_before_wrap();
    let y = ui.cursor().top() + 2.0;
    ui.painter().line_segment(
        [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
        Stroke::new(1.0, HAIRLINE),
    );
    ui.add_space(5.0);
}

#[derive(Clone, Copy)]
struct PillBadge<'a> {
    label: &'a str,
    accent: Color32,
}

impl<'a> PillBadge<'a> {
    const fn amber(label: &'a str) -> Self {
        Self {
            label,
            accent: BUILDING,
        }
    }

    const fn ready(label: &'a str) -> Self {
        Self {
            label,
            accent: READY,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn enhancement_toggle_row(
    ui: &mut Ui,
    id_salt: &str,
    title: &str,
    subtitle: &str,
    badge: Option<PillBadge<'_>>,
    checked: bool,
    availability: FeatureAvailability<'_>,
    warm_accent: bool,
    zone: &mut FocusZone,
) -> Option<bool> {
    let enabled = availability.is_available();
    let locked = availability.is_locked_in_match();
    let mut toggled = None;
    // Only Unavailable forces the switch visual to OFF; LockedInMatch
    // preserves the real checked state while staying non-interactive.
    let effective_checked = match availability {
        FeatureAvailability::Available | FeatureAvailability::LockedInMatch { .. } => checked,
        FeatureAvailability::Unavailable { .. } => false,
    };

    ui.push_id(("fn64-enh-toggle", id_salt), |ui| {
        ui.horizontal(|ui| {
            let switch_w = 38.0;
            let text_w = (ui.available_width() - switch_w - 8.0).max(120.0);
            ui.vertical(|ui| {
                ui.set_max_width(text_w);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(
                        RichText::new(title)
                            .font(ui_medium(13.0))
                            .color(if enabled {
                                TEXT
                            } else if locked {
                                TEXT_SECONDARY
                            } else {
                                TEXT_MUTED
                            }),
                    );
                    if let Some(pill) = badge {
                        paint_pill_badge(ui, pill);
                    }
                });
                draw_availability_caption(ui, availability, subtitle);
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let sense = if enabled {
                    Sense::CLICK | Sense::FOCUSABLE
                } else {
                    Sense::hover()
                };
                let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(36.0, 20.0), sense);
                if let Some(reason) = availability.reason() {
                    resp = resp.on_hover_text(reason);
                }
                zone.register_enabled(resp.id, enabled);

                let track_fill = if locked {
                    if effective_checked {
                        TEXT_SECONDARY
                    } else {
                        SURFACE
                    }
                } else if !enabled {
                    SURFACE
                } else if effective_checked {
                    if warm_accent {
                        BUILDING
                    } else {
                        FOCUS_RING
                    }
                } else {
                    RAISED
                };
                let track_stroke = if enabled && resp.has_focus() {
                    Stroke::new(1.5, FOCUS_RING)
                } else if locked || (enabled && resp.hovered()) {
                    Stroke::new(1.0, HAIRLINE_STRONG)
                } else {
                    Stroke::new(1.0, HAIRLINE)
                };
                ui.painter().rect(
                    rect,
                    CornerRadius::same(10),
                    track_fill,
                    track_stroke,
                    StrokeKind::Inside,
                );
                let knob_x = if effective_checked {
                    rect.right() - 10.0
                } else {
                    rect.left() + 10.0
                };
                let knob_color = if effective_checked {
                    CANVAS
                } else if enabled {
                    TEXT_SECONDARY
                } else {
                    TEXT_MUTED
                };
                ui.painter()
                    .circle_filled(Pos2::new(knob_x, rect.center().y), 6.5, knob_color);

                let activated = enabled
                    && (resp.clicked()
                        || (resp.has_focus()
                            && ui.input(|i| {
                                i.key_pressed(egui::Key::Space)
                                    || i.key_pressed(egui::Key::Enter)
                            })));
                if activated {
                    toggled = Some(!checked);
                }
            });
        });
    });

    toggled
}

fn paint_pill_badge(ui: &mut Ui, pill: PillBadge<'_>) {
    let fill = Color32::from_rgba_unmultiplied(pill.accent.r(), pill.accent.g(), pill.accent.b(), 34);
    let stroke = Color32::from_rgba_unmultiplied(pill.accent.r(), pill.accent.g(), pill.accent.b(), 110);
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(
                RichText::new(pill.label)
                    .font(ui_semibold(10.0))
                    .color(pill.accent),
            );
        });
}

fn draw_sync_and_latency_disclosure(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let state_id = Id::new("fn64-enh-sync-latency-open");
    let mut open = ui.ctx().data_mut(|d| d.get_temp::<bool>(state_id).unwrap_or(false));

    let summary = match snapshot.latency {
        Some(lat) => format!(
            "Sync & Latency · {} {} ms · {}",
            lat.preset.label(),
            lat.audio_target_ms,
            PresentModeOption::negotiated_label(lat.negotiated_present_mode)
        ),
        None => format!(
            "Sync & Latency · V-Sync {}",
            if snapshot.visuals.vsync { "On" } else { "Off" }
        ),
    };

    egui::Frame::new()
        .fill(SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (rect, resp) = ui.allocate_exact_size(
                Vec2::new(ui.available_width(), 22.0),
                Sense::CLICK | Sense::FOCUSABLE,
            );
            zone.register(resp.id);
            if resp.has_focus() {
                ui.painter().rect_stroke(
                    rect.expand(2.0),
                    CornerRadius::same(6),
                    Stroke::new(1.5, FOCUS_RING),
                    StrokeKind::Outside,
                );
            }
            ui.painter().text(
                Pos2::new(rect.left(), rect.center().y),
                Align2::LEFT_CENTER,
                &summary,
                mono_medium(11.5),
                TEXT_SECONDARY,
            );
            let center = Pos2::new(rect.right() - 6.0, rect.center().y);
            let triangle = if open {
                [(-4.0, -2.5), (4.0, -2.5), (0.0, 3.0)]
            } else {
                [(-2.5, -4.0), (-2.5, 4.0), (3.0, 0.0)]
            };
            ui.painter().add(egui::Shape::convex_polygon(
                triangle.map(|(x, y)| center + Vec2::new(x, y)).to_vec(),
                TEXT_MUTED,
                Stroke::NONE,
            ));
            let toggle = resp.clicked()
                || (resp.has_focus()
                    && ui.input(|i| {
                        i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Enter)
                    }));
            if toggle {
                open = !open;
                ui.ctx().data_mut(|d| d.insert_temp(state_id, open));
            }

            if open {
                ui.add_space(8.0);
                draw_card_divider(ui);

                let vsync_avail = match snapshot.visuals.vsync_locked {
                    Some(reason) => FeatureAvailability::Unavailable { reason },
                    None => FeatureAvailability::Available,
                };
                if let Some(next) = enhancement_toggle_row(
                    ui,
                    "vsync-toggle",
                    "V-Sync",
                    "Syncs presentation with display refresh to prevent tearing.",
                    None,
                    snapshot.visuals.vsync,
                    vsync_avail,
                    false,
                    zone,
                ) {
                    commands.push(CouchCommand::SetVsync(next));
                }

                if let Some(latency) = snapshot.latency {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("LATENCY PRESET")
                            .font(ui_semibold(10.5))
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(3.0);
                    if let Some(picked) = fullwidth_segmented(
                        ui,
                        "latency-preset",
                        latency.preset,
                        &[
                            (LatencyPresetChoice::Safe, "Safe (80 ms)"),
                            (LatencyPresetChoice::Low, "Low (40 ms)"),
                        ],
                        true,
                        zone,
                    ) {
                        commands.push(CouchCommand::SetLatencyPreset(picked));
                    }

                    if latency.supported_present_modes.len() > 1 {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("PRESENT MODE")
                                .font(ui_semibold(10.5))
                                .color(TEXT_MUTED),
                        );
                        ui.add_space(3.0);
                        let mut options =
                            Vec::with_capacity(latency.supported_present_modes.len() + 1);
                        options.push((PresentModeOption::Auto, PresentModeOption::Auto.label()));
                        for &mode in latency.supported_present_modes {
                            if mode != PresentModeOption::Auto {
                                options.push((mode, mode.label()));
                            }
                        }
                        if let Some(picked) = fullwidth_segmented(
                            ui,
                            "present-mode",
                            latency.selected_present_mode,
                            &options,
                            true,
                            zone,
                        ) {
                            commands.push(CouchCommand::SetPresentMode(picked));
                        }
                    }
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Rect;
    use crate::couch::focus::{FocusDirection, FocusGraph};
    use crate::couch::model::{
        HdCoverageStats, InputGlyphSet, LatencyState, LiveStats, SmoothMotionState, VisualsState,
    };

    fn collect_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Pos2)> {
        fn visit(shape: &egui::Shape, out: &mut Vec<(String, Pos2)>) {
            match shape {
                egui::Shape::Text(t) => {
                    out.push((t.galley.text().to_owned(), t.visual_bounding_rect().center()));
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        visit(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            visit(&clipped.shape, &mut out);
        }
        out
    }

    struct PanelRun {
        rendered: bool,
        commands: Vec<CouchCommand>,
        zone: FocusZone,
        texts: Vec<(String, Pos2)>,
        switches: Vec<Rect>,
    }

    fn run_panel(
        ctx: &egui::Context,
        input: egui::RawInput,
        snapshot: &GameSnapshot<'_>,
    ) -> PanelRun {
        let mut rendered = false;
        let mut commands = Vec::new();
        let mut zone = FocusZone::new(FocusZoneId::ENHANCEMENTS);
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.set_max_width(400.0);
                rendered = draw_with_focus(ui, snapshot, &mut zone, &mut commands);
            });
        });
        output.textures_delta.clear();
        let texts = collect_texts(&output.shapes);
        let switches = collect_switch_rects(&output.shapes);
        PanelRun {
            rendered,
            commands,
            zone,
            texts,
            switches,
        }
    }

    fn collect_switch_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<Rect> {
        fn visit(shape: &egui::Shape, out: &mut Vec<Rect>) {
            match shape {
                egui::Shape::Rect(r) => {
                    let s = r.rect.size();
                    if (34.0..=38.0).contains(&s.x) && (18.0..=22.0).contains(&s.y) {
                        out.push(r.rect);
                    }
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        visit(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            visit(&clipped.shape, &mut out);
        }
        out
    }

    fn switch_near(switches: &[Rect], row_y: f32) -> Pos2 {
        switches
            .iter()
            .min_by(|a, b| (a.center().y - row_y).abs().total_cmp(&(b.center().y - row_y).abs()))
            .expect("painted toggle switch rect on row")
            .center()
    }

    fn click_input(pos: Pos2, pressed: bool) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 1400.0))),
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        }
    }

    fn base_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(500.0, 1400.0))),
            ..Default::default()
        }
    }

    fn click_at(
        ctx: &egui::Context,
        pos: Pos2,
        snapshot: &GameSnapshot<'_>,
    ) -> Vec<CouchCommand> {
        let _ = run_panel(ctx, click_input(pos, true), snapshot);
        run_panel(ctx, click_input(pos, false), snapshot).commands
    }

    fn full_available_snapshot<'a>(modes: &'a [PresentModeOption]) -> GameSnapshot<'a> {
        GameSnapshot {
            game_title: Some("Alpenglow GP"),
            fps: Some(120.0),
            visuals: VisualsState {
                resolution: InternalResolution::Quadruple,
                predicted_raster: Some((2560, 1440)),
                aspect: GameAspect::Wide16x9,
                filter: ViewFilter::Clean,
                vsync: true,
                ..VisualsState::default()
            },
            live_stats: Some(LiveStats {
                hd_coverage: Some(HdCoverageStats {
                    total_fields: 100,
                    enhanced_fields: 100,
                    refused_fields: 0,
                    suppressed_fields: 0,
                }),
                ..LiveStats::default()
            }),
            smooth_motion: Some(SmoothMotionState {
                enabled: true,
                active: true,
                inactive_reason: None,
                guest_frames: 60,
                interpolated_subframes: 60,
                distinct_scene_hz: Some(60),
            }),
            latency: Some(LatencyState {
                preset: LatencyPresetChoice::Low,
                audio_target_ms: 40,
                audio_available: true,
                audio_underrun_delta: Some(0),
                negotiated_present_mode: "Mailbox",
                max_frame_latency: 1,
                selected_present_mode: PresentModeOption::Auto,
                supported_present_modes: modes,
            }),
            enhancements: Some(EnhancementsState {
                widescreen_mode: WidescreenMode::Wide16x9,
                solo_screen_crop_availability: FeatureAvailability::Available,
                widescreen: FeatureAvailability::Available,
                anisotropic_16x: true,
                anisotropic_16x_availability: FeatureAvailability::Available,
                deband_32bit: true,
                deband_32bit_availability: FeatureAvailability::Available,
                float_precision: true,
                float_precision_availability: FeatureAvailability::Available,
                remaster_lighting: false,
                remaster_lighting_availability: FeatureAvailability::Available,
                hud_upscale: HudUpscaleMode::Smart2D,
                hud_upscale_availability: FeatureAvailability::Available,
                studio_monitor_crt: false,
                studio_monitor_crt_availability: FeatureAvailability::Available,
                smooth_motion_availability: FeatureAvailability::Available,
            }),
            glyph_set: InputGlyphSet::StandardAbxy,
            ..GameSnapshot::default()
        }
    }

    #[test]
    fn instant_replay_toggle_and_save_follow_capture_state() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        let mut snap = full_available_snapshot(&[]);
        for enabled in [false, true] {
            snap.visuals.instant_replay = enabled;
            let panel = run_panel(&ctx, base_input(), &snap);
            let row = panel
                .texts
                .iter()
                .find(|(t, _)| t == "Instant Replay")
                .unwrap()
                .1;
            assert_eq!(
                click_at(&ctx, switch_near(&panel.switches, row.y), &snap),
                [CouchCommand::SetInstantReplay(!enabled)]
            );
            let save = panel.texts.iter().find(|(t, _)| t == "Save Last 30s Clip");
            assert_eq!(save.is_some(), enabled);
            if let Some((_, pos)) = save {
                assert_eq!(
                    click_at(&ctx, *pos, &snap),
                    [CouchCommand::SaveInstantReplay]
                );
            }
        }
    }

    #[test]
    fn draw_returns_true_renders_all_sections_and_reuses_existing_commands() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        let modes = [PresentModeOption::Fifo, PresentModeOption::Mailbox];
        let snap = full_available_snapshot(&modes);

        let mut direct_cmds = Vec::new();
        let mut direct_rendered = false;
        let mut out = ctx.run_ui(base_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.set_max_width(400.0);
                direct_rendered = draw(ui, &snap, &mut direct_cmds);
            });
        });
        out.textures_delta.clear();
        assert!(direct_rendered, "enhancements_panel::draw must return true");

        let PanelRun {
            rendered,
            zone,
            texts,
            switches,
            ..
        } = run_panel(&ctx, base_input(), &snap);
        assert!(rendered);
        assert!(zone.has_enabled_controls());

        let has = |needle: &str| texts.iter().any(|(t, _)| t == needle);
        assert!(has("LOOK PRESET"));
        assert!(has("INTERNAL RESOLUTION"));
        assert!(has("TRUE WIDESCREEN"));
        assert!(has("CORE HD CLARITY"));
        assert!(has("16× Anisotropic Filtering"));
        assert!(has("32-Bit Color Debanding"));
        assert!(has("High-Precision Geometry"));
        for term in [
            "Contact Shadows",
            "depth shimmer",
            "Smooth 3D camera motion",
            "Low Latency",
        ] {
            assert!(texts.iter().any(|(text, _)| text.contains(term)), "{term}");
        }
        for term in [
            "SSAO",
            "z-fighting",
            "Guarded 3D camera interpolation",
            "Mailbox",
        ] {
            assert!(!texts.iter().any(|(text, _)| text.contains(term)), "{term}");
        }
        assert!(has("Remaster Lighting"));
        assert!(has("Optional"));
        assert!(has("2D HUD & SPRITES"));
        assert!(has("Studio Monitor CRT"));
        assert!(has("120 Hz Smooth 3D Motion"));
        assert!(has("Active"));
        assert!(has("100% HD"));

        // Clicking Look Preset -> Original reuses CouchCommand::ApplyPreset.
        let pos = texts.iter().find(|(t, _)| t == "Original").unwrap().1;
        assert_eq!(
            click_at(&ctx, pos, &snap),
            vec![CouchCommand::ApplyPreset(VisualPreset::Original)]
        );

        // Clicking Internal Resolution -> 2× HD reuses CouchCommand::SetResolution.
        let pos = texts.iter().find(|(t, _)| t == "2× HD").unwrap().1;
        assert_eq!(
            click_at(&ctx, pos, &snap),
            vec![CouchCommand::SetResolution(InternalResolution::Double)]
        );

        // Clicking True Widescreen -> 21:9 Ultra reuses CouchCommand::SetAspect.
        let pos = texts.iter().find(|(t, _)| t == "21:9 Ultra").unwrap().1;
        assert_eq!(
            click_at(&ctx, pos, &snap),
            vec![CouchCommand::SetAspect(GameAspect::Ultra21x9)]
        );

        for (title, expected) in [
            (
                "16× Anisotropic Filtering",
                CouchCommand::SetAnisotropic16x(false),
            ),
            (
                "32-Bit Color Debanding",
                CouchCommand::SetDeband32Bit(false),
            ),
            (
                "High-Precision Geometry",
                CouchCommand::SetFloatPrecision(false),
            ),
            ("Remaster Lighting", CouchCommand::SetRemasterLighting(true)),
        ] {
            let row = texts.iter().find(|(t, _)| t == title).unwrap().1;
            assert_eq!(
                click_at(&ctx, switch_near(&switches, row.y), &snap),
                [expected]
            );
        }

        // Clicking 2D HUD & Sprites -> Sharp emits SetHudSpriteUpscale.
        let pos = texts.iter().find(|(t, _)| t == "Sharp").unwrap().1;
        assert_eq!(
            click_at(&ctx, pos, &snap),
            vec![CouchCommand::SetHudSpriteUpscale(HudUpscaleMode::Sharp)]
        );

        // Clicking Studio Monitor CRT toggle switch reuses CouchCommand::SetFilter.
        let crt_row = texts
            .iter()
            .filter(|(t, _)| t == "Studio Monitor CRT")
            .max_by(|a, b| a.1.y.total_cmp(&b.1.y))
            .unwrap()
            .1;
        let crt_switch_pos = switch_near(&switches, crt_row.y);
        assert_eq!(
            click_at(&ctx, crt_switch_pos, &snap),
            vec![CouchCommand::SetFilter(ViewFilter::StudioMonitorCrt)]
        );

        // Clicking 120 Hz Smooth 3D Motion switch reuses CouchCommand::SetSmoothMotion.
        let sm_row = texts
            .iter()
            .find(|(t, _)| t == "120 Hz Smooth 3D Motion")
            .unwrap()
            .1;
        let sm_switch_pos = switch_near(&switches, sm_row.y);
        assert_eq!(
            click_at(&ctx, sm_switch_pos, &snap),
            vec![CouchCommand::SetSmoothMotion(false)]
        );
    }

    #[test]
    fn sync_disclosure_paints_a_directional_triangle_for_both_states() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        for open in [false, true] {
            ctx.data_mut(|data| data.insert_temp(Id::new("fn64-enh-sync-latency-open"), open));
            let mut output = ctx.run_ui(base_input(), |ui| {
                ui.set_width(300.0);
                draw_sync_and_latency_disclosure(
                    ui,
                    &GameSnapshot::default(),
                    &mut FocusZone::new(FocusZoneId::ENHANCEMENTS),
                    &mut Vec::new(),
                );
            });
            output.textures_delta.clear();
            let points = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Path(path) if path.closed && path.points.len() == 3 => {
                        Some(&path.points)
                    }
                    _ => None,
                })
                .expect("painted disclosure");
            assert_eq!(points[0].y == points[1].y, open);
        }
    }

    #[test]
    fn unavailable_and_locked_in_match_toggles_display_reasons_and_never_emit_commands() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);

        let snap = GameSnapshot {
            game_title: Some("Starlight Harbor"),
            in_match: true,
            enhancements: Some(EnhancementsState {
                widescreen_mode: WidescreenMode::Classic4x3,
                solo_screen_crop_availability: FeatureAvailability::Available,
                widescreen: FeatureAvailability::Available, // locked by in_match
                anisotropic_16x: false,
                anisotropic_16x_availability: FeatureAvailability::Unavailable {
                    reason: "Anisotropic backend not wired",
                },
                deband_32bit: false,
                deband_32bit_availability: FeatureAvailability::Unavailable {
                    reason: "Debanding backend not wired",
                },
                float_precision: false,
                float_precision_availability: FeatureAvailability::Unavailable {
                    reason: "Float geometry backend not wired",
                },
                remaster_lighting: false,
                remaster_lighting_availability: FeatureAvailability::Unavailable {
                    reason: "Lighting backend not wired",
                },
                hud_upscale: HudUpscaleMode::Original,
                hud_upscale_availability: FeatureAvailability::Unavailable {
                    reason: "HUD upscale requires wgpu",
                },
                studio_monitor_crt: false,
                studio_monitor_crt_availability: FeatureAvailability::Unavailable {
                    reason: "CRT filter unavailable",
                },
                smooth_motion_availability: FeatureAvailability::Available, // locked by in_match
            }),
            ..GameSnapshot::default()
        };

        let PanelRun {
            zone,
            texts,
            switches,
            ..
        } = run_panel(&ctx, base_input(), &snap);
        let has = |needle: &str| texts.iter().any(|(t, _)| t == needle);
        assert!(has(MATCH_LOCK_REASON));
        assert!(has("Anisotropic backend not wired"));
        assert!(has("Debanding backend not wired"));
        assert!(has("Float geometry backend not wired"));
        assert!(has("Lighting backend not wired"));
        assert!(has("HUD upscale requires wgpu"));
        assert!(has("CRT filter unavailable"));

        // Clicking the Look Preset Studio CRT segment when CRT is
        // Unavailable MUST NOT emit ApplyPreset(VisualPreset::Crt).
        let crt_preset_pos = texts
            .iter()
            .filter(|(t, _)| t == "Studio CRT")
            .min_by(|a, b| a.1.y.total_cmp(&b.1.y))
            .expect("Look Preset CRT segment")
            .1;
        assert!(
            click_at(&ctx, crt_preset_pos, &snap).is_empty(),
            "disabled Look Preset CRT segment must not emit ApplyPreset(Crt)"
        );

        // Clicking locked widescreen or unavailable HUD upscale emits ZERO commands.
        let wide_pos = texts.iter().find(|(t, _)| t == "16:9 Wide").unwrap().1;
        assert!(click_at(&ctx, wide_pos, &snap).is_empty());

        let smart_pos = texts.iter().find(|(t, _)| t == "Smart 2D").unwrap().1;
        assert!(click_at(&ctx, smart_pos, &snap).is_empty());

        // Clicking every unavailable/locked toggle switch emits ZERO commands.
        for label in [
            "16× Anisotropic Filtering",
            "32-Bit Color Debanding",
            "High-Precision Geometry",
            "Remaster Lighting",
            "120 Hz Smooth 3D Motion",
        ] {
            let row = texts.iter().find(|(t, _)| t == label).unwrap().1;
            let switch_pos = switch_near(&switches, row.y);
            assert!(
                click_at(&ctx, switch_pos, &snap).is_empty(),
                "disabled toggle {label} must not emit commands"
            );
        }

        // FocusGraph skips every disabled/locked control cleanly with zero dead ends.
        let mut graph = FocusGraph::new();
        graph.register_zone(zone);
        let first = graph.ensure_valid_focus().expect("enabled presets/resolution exist");
        let next = graph.navigate(FocusDirection::Down).expect("next control");
        assert_ne!(first, next);
    }

    #[test]
    fn locked_in_match_enabled_toggle_renders_checked_while_ignoring_clicks() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);

        let snap = GameSnapshot {
            game_title: Some("Cobalt Drift"),
            in_match: true,
            smooth_motion: Some(SmoothMotionState {
                enabled: true,
                active: true,
                inactive_reason: None,
                guest_frames: 60,
                interpolated_subframes: 60,
                distinct_scene_hz: Some(60),
            }),
            enhancements: Some(EnhancementsState {
                smooth_motion_availability: FeatureAvailability::Available, // locked by in_match
                ..EnhancementsState::default()
            }),
            ..GameSnapshot::default()
        };

        let mut zone = FocusZone::new(FocusZoneId::ENHANCEMENTS);
        let mut cmds = Vec::new();
        let mut output = ctx.run_ui(base_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.set_max_width(400.0);
                let _ = draw_with_focus(ui, &snap, &mut zone, &mut cmds);
            });
        });
        output.textures_delta.clear();
        let texts = collect_texts(&output.shapes);
        let switches = collect_switch_rects(&output.shapes);

        fn collect_knobs(shapes: &[egui::epaint::ClippedShape]) -> Vec<Pos2> {
            fn visit(shape: &egui::Shape, out: &mut Vec<Pos2>) {
                match shape {
                    egui::Shape::Circle(c) if (c.radius - 6.5).abs() < 0.2 => out.push(c.center),
                    egui::Shape::Vec(v) => {
                        for s in v {
                            visit(s, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for clipped in shapes {
                visit(&clipped.shape, &mut out);
            }
            out
        }
        let knobs = collect_knobs(&output.shapes);

        let sm_row_y = texts
            .iter()
            .find(|(t, _)| t == "120 Hz Smooth 3D Motion")
            .expect("Smooth 3D Motion row")
            .1
            .y;
        let sm_switch = switches
            .iter()
            .min_by(|a, b| {
                (a.center().y - sm_row_y)
                    .abs()
                    .total_cmp(&(b.center().y - sm_row_y).abs())
            })
            .expect("Smooth 3D Motion switch rect");
        let sm_knob = knobs
            .iter()
            .copied()
            .find(|k| sm_switch.contains(*k))
            .expect("knob inside Smooth 3D Motion switch");
        assert!(
            sm_knob.x > sm_switch.center().x,
            "LockedInMatch toggle with checked=true must render knob on the ON (right) side: knob={sm_knob:?}, switch={sm_switch:?}"
        );

        assert!(texts
            .iter()
            .any(|(text, _)| text.starts_with("Smooth 3D camera motion")));
        assert!(texts.iter().any(|(text, _)| text == "Active"));
        assert!(output
            .shapes
            .iter()
            .any(|s| matches!(&s.shape, egui::Shape::Rect(r)
            if r.rect == *sm_switch && r.fill == TEXT_SECONDARY)));
        let segment_color = |label: &str| {
            output.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => Some(t.fallback_color),
                _ => None,
            })
        };
        assert_eq!(
            segment_color(WidescreenMode::Classic4x3.label()),
            Some(TEXT_SECONDARY)
        );
        assert_eq!(
            segment_color(WidescreenMode::Wide16x9.label()),
            Some(TEXT_MUTED)
        );

        // Clicking the locked switch must emit zero commands.
        assert!(click_at(&ctx, sm_switch.center(), &snap).is_empty());
    }

    #[test]
    fn none_enhancements_snapshot_fails_closed_for_all_gated_controls() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        let snap = GameSnapshot {
            enhancements: None,
            ..GameSnapshot::default()
        };

        let PanelRun {
            rendered, texts, ..
        } = run_panel(&ctx, base_input(), &snap);
        assert!(rendered);
        assert!(texts.iter().any(|(t, _)| t == "Not available in this build"));

        let wide_pos = texts.iter().find(|(t, _)| t == "16:9 Wide").unwrap().1;
        assert!(click_at(&ctx, wide_pos, &snap).is_empty());
    }
}
