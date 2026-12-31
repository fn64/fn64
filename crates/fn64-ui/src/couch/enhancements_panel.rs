//! Floating Quick Drawer — Video Enhancements panel (`#1268`/`#1258`/`#1269`/
//! `#1270`/`#1271`/`#1246`).
//!
//! Renders the Video Enhancements sub-view with strict
//! [`FeatureAvailability`] gating on every enhancement toggle so unshipped,
//! unsupported, or match-locked controls cannot emit commands and always
//! display an honest reason. Every interactive control registers with
//! [`FocusZoneId::ENHANCEMENTS`]. The drawer pins the hints below the panel.

use egui::{Color32, CornerRadius, RichText, Stroke, Ui};

use super::focus::FocusZone;
#[cfg(test)]
use super::focus::FocusZoneId;
use super::model::{
    CouchCommand, EnhancementsState, FeatureAvailability, GameAspect, GameSnapshot, HudUpscaleMode,
    InternalResolution, LatencyPresetChoice, PresentModeOption, ViewFilter, VisualPreset,
    WidescreenMode,
};
use super::theme::{
    mono_medium, ui_regular, ui_semibold, BUILDING, HAIRLINE, READY, SURFACE, SURFACE_ELEVATED,
    TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{
    form_disclosure, form_secondary_button, form_segmented, form_toggle_row, hline, status_dot,
    FormSegmentedOptions, FormToggleOptions,
};

pub(super) const SAVE_CLIP: &str = "Save Last 15s Clip";
const MATCH_LOCK_REASON: &str = "Locked during online matches";

/// Render only the advanced Display controls that are NOT already shown in the
/// primary `Esc -> Display` rail (omitting Look Preset, Internal Resolution,
/// True Widescreen, and Studio Monitor CRT to prevent duplicate controls).
pub fn draw_advanced_with_focus(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let enh = effective_enhancements(snapshot);
    draw_advanced_sections(ui, snapshot, &enh, false, zone, commands);
}

/// Render the full Video Enhancements sub-view while registering every control
/// into `zone` (`FocusZoneId::ENHANCEMENTS`) for dual-input traversal.
#[allow(dead_code)]
pub fn draw_with_focus(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let enh = effective_enhancements(snapshot);

    draw_summary_strip(ui, snapshot, &enh);
    ui.add_space(10.0);

    // 1. Look Preset (reuses CouchCommand::ApplyPreset).
    section_header(ui, "LOOK PRESET");
    draw_look_presets(ui, snapshot, &enh, zone, commands);
    if snapshot.can_restore || snapshot.preset_message.is_some() {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if snapshot.can_restore {
                let restore = form_secondary_button(ui, "Restore Previous");
                zone.register_with_rect(restore.id, restore.rect);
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
    if let Some(res) = form_segmented(
        ui,
        "internal-resolution",
        snapshot.visuals.resolution,
        &[
            (InternalResolution::Original, "1x"),
            (InternalResolution::Double, "2x HD"),
            (InternalResolution::Quadruple, "4x HD"),
            (InternalResolution::Auto, "Auto"),
        ],
        FormSegmentedOptions::full_width().with_height(30.0),
        Some(zone),
    ) {
        commands.push(CouchCommand::SetResolution(res));
    }
    ui.add_space(4.0);
    draw_resolution_readout(ui, snapshot);

    ui.add_space(12.0);

    // 3. True Widescreen (#1258; reuses CouchCommand::SetAspect, strictly gated).
    section_header(ui, "TRUE WIDESCREEN");
    let widescreen_avail = enh.widescreen;
    if let Some(mode) = form_segmented(
        ui,
        "true-widescreen",
        enh.widescreen_mode,
        &[
            (WidescreenMode::Classic4x3, WidescreenMode::Classic4x3.label()),
            (WidescreenMode::Wide16x9, WidescreenMode::Wide16x9.label()),
            (WidescreenMode::Ultra21x9, WidescreenMode::Ultra21x9.label()),
        ],
        FormSegmentedOptions::full_width()
            .with_height(30.0)
            .with_enabled(widescreen_avail.is_available())
            .with_disabled_reason(widescreen_avail.reason()),
        Some(zone),
    ) {
        if widescreen_avail.is_available() {
            commands.push(CouchCommand::SetAspect(mode.to_aspect()));
        }
    }
    ui.add_space(4.0);
    draw_availability_caption(
        ui,
        widescreen_avail,
        "Expands 3D camera field of view cleanly - HUD stays unstretched.",
    );

    ui.add_space(12.0);
    draw_advanced_sections(ui, snapshot, &enh, true, zone, commands);
}

fn draw_advanced_sections(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    enh: &EnhancementsState<'_>,
    include_crt: bool,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    // Core HD Clarity (#1268): 3 toggles using shared form_toggle_row.
    let hd_pct = snapshot
        .live_stats
        .and_then(|s| s.hd_coverage)
        .and_then(|cov| cov.hd_share_percent());
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("CORE HD CLARITY")
                .font(ui_semibold(11.0))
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
    ui.add_space(4.0);
    draw_grouped_toggle_card(ui, "core-hd-clarity", |ui| {
        if let Some(next) = draw_enh_toggle(
            ui,
            "anisotropic-16x",
            "16x Anisotropic Filtering",
            "Keeps angled roads and floors sharp at distance.",
            None,
            enh.anisotropic_16x,
            enh.anisotropic_16x_availability,
            None,
            zone,
        ) {
            commands.push(CouchCommand::SetAnisotropic16x(next));
        }
        draw_card_divider(ui);
        if let Some(next) = draw_enh_toggle(
            ui,
            "deband-32bit",
            "32-Bit Color Debanding",
            "Smooths sky, fog, and shadow gradients.",
            None,
            enh.deband_32bit,
            enh.deband_32bit_availability,
            None,
            zone,
        ) {
            commands.push(CouchCommand::SetDeband32Bit(next));
        }
        draw_card_divider(ui);
        if let Some(next) = draw_enh_toggle(
            ui,
            "float-precision",
            "High-Precision Geometry",
            "Reduces depth shimmer where surfaces overlap.",
            None,
            enh.float_precision,
            enh.float_precision_availability,
            None,
            zone,
        ) {
            commands.push(CouchCommand::SetFloatPrecision(next));
        }
    });

    ui.add_space(10.0);

    // Remaster Lighting (#1269): Optional toggle card.
    draw_grouped_toggle_card(ui, "remaster-lighting-card", |ui| {
        if let Some(next) = draw_enh_toggle(
            ui,
            "remaster-lighting",
            "Remaster Lighting",
            "Contact Shadows add depth. Bright areas glow softly.",
            Some("Optional"),
            enh.remaster_lighting,
            enh.remaster_lighting_availability,
            Some(BUILDING),
            zone,
        ) {
            commands.push(CouchCommand::SetRemasterLighting(next));
        }
    });

    ui.add_space(12.0);

    // 2D HUD & Sprites (#1270): shared form_segmented bar.
    section_header(ui, "2D HUD & SPRITES");
    let hud_avail = enh.hud_upscale_availability;
    if let Some(mode) = form_segmented(
        ui,
        "hud-sprites",
        enh.hud_upscale,
        &[
            (HudUpscaleMode::Original, HudUpscaleMode::Original.label()),
            (HudUpscaleMode::Sharp, HudUpscaleMode::Sharp.label()),
            (HudUpscaleMode::Smart2D, HudUpscaleMode::Smart2D.label()),
        ],
        FormSegmentedOptions::full_width()
            .with_height(30.0)
            .with_enabled(hud_avail.is_available())
            .with_disabled_reason(hud_avail.reason()),
        Some(zone),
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

    // Studio Monitor CRT (full panel only) + 120 Hz Smooth 3D Motion (#1246).
    let crt_on = enh.studio_monitor_crt;
    let smooth_enabled = snapshot.smooth_motion.is_some_and(|sm| sm.enabled);
    let smooth_active = snapshot
        .smooth_motion
        .is_some_and(|sm| sm.enabled && sm.active);
    let smooth_subtitle = snapshot
        .smooth_motion
        .filter(|sm| sm.enabled && !sm.active)
        .and_then(|sm| sm.inactive_reason)
        .unwrap_or("Smooth 3D camera motion adds 17-50 ms of visual latency.");
    let smooth_badge = smooth_active.then_some("Active");

    draw_grouped_toggle_card(ui, "crt-and-motion-card", |ui| {
        if include_crt {
            if let Some(next) = draw_enh_toggle(
                ui,
                "studio-monitor-crt",
                "Studio Monitor CRT",
                "Reference aperture grille & soft scanlines.",
                None,
                crt_on,
                enh.studio_monitor_crt_availability,
                None,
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
        }
        if let Some(next) = draw_enh_toggle(
            ui,
            "smooth-3d-motion",
            "120 Hz Smooth 3D Motion",
            smooth_subtitle,
            smooth_badge,
            smooth_enabled,
            enh.smooth_motion_availability,
            None,
            zone,
        ) {
            commands.push(CouchCommand::SetSmoothMotion(next));
        }
    });

    ui.add_space(10.0);

    draw_grouped_toggle_card(ui, "instant-replay-card", |ui| {
        let enabled = snapshot.visuals.instant_replay;
        if let Some(next) = draw_enh_toggle(
            ui,
            "instant-replay",
            "Instant Replay",
            "Keep up to 15 seconds of video and audio.",
            None,
            enabled,
            FeatureAvailability::Available,
            None,
            zone,
        ) {
            commands.push(CouchCommand::SetInstantReplay(next));
        }
        if enabled {
            ui.add_space(4.0);
            let save = form_secondary_button(ui, SAVE_CLIP);
            zone.register_with_rect(save.id, save.rect);
            if save.clicked() {
                commands.push(CouchCommand::SaveInstantReplay);
            }
        }
    });
    ui.add_space(10.0);

    // Collapsed Sync & Latency disclosure row using shared form_disclosure.
    draw_sync_and_latency_disclosure(ui, snapshot, zone, commands);
}

#[allow(dead_code)]
pub(super) fn draw_look_presets(
    ui: &mut Ui,
    snapshot: &GameSnapshot<'_>,
    enh: &EnhancementsState<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let active_preset = inferred_visual_preset(snapshot, enh);
    let crt_ok = enh.studio_monitor_crt_availability.is_available();
    if let Some(preset) = form_segmented(
        ui,
        "look-preset",
        active_preset,
        &[
            (VisualPreset::Original, "Original"),
            (VisualPreset::CrispHd, "Crisp HD"),
            (VisualPreset::Remaster, "Remaster"),
            (VisualPreset::Crt, "Studio CRT"),
        ],
        FormSegmentedOptions::full_width().with_height(30.0),
        Some(zone),
    ) {
        if preset != VisualPreset::Crt || crt_ok {
            commands.push(CouchCommand::ApplyPreset(preset));
        }
    }
}

pub(super) fn effective_enhancements<'a>(snapshot: &GameSnapshot<'a>) -> EnhancementsState<'a> {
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
    } else if enh.remaster_lighting {
        VisualPreset::Remaster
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
                RichText::new(format!("{title}   /   {res}   /   {aspect}   /   {hz}"))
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
            format!("{w} × {h} / Auto {scale}× (8.4M px cap)")
        }
        (Some((w, h)), true, Some(scale), false) => {
            format!("{w} × {h} / Auto {scale}× / Per-game setting")
        }
        (Some((w, h)), _, _, _) => format!("{w} × {h} / Per-game setting"),
        (None, true, Some(scale), _) => format!("Auto {scale}× / Per-game setting"),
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

fn draw_grouped_toggle_card(ui: &mut Ui, id_salt: &str, body: impl FnOnce(&mut Ui)) {
    ui.push_id(("fn64-enh-card", id_salt), |ui| {
        egui::Frame::new()
            .fill(SURFACE_ELEVATED)
            .stroke(Stroke::new(1.0, HAIRLINE))
            .corner_radius(CornerRadius::same(11))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0;
                body(ui);
            });
    });
}

fn draw_card_divider(ui: &mut Ui) {
    let rect = ui.available_rect_before_wrap();
    hline(ui, rect, ui.cursor().top() + 2.0);
    ui.add_space(5.0);
}

#[allow(clippy::too_many_arguments)]
fn draw_enh_toggle(
    ui: &mut Ui,
    id_salt: &str,
    title: &str,
    subtitle: &str,
    status_badge: Option<&str>,
    checked: bool,
    availability: FeatureAvailability<'_>,
    active_tint: Option<Color32>,
    zone: &mut FocusZone,
) -> Option<bool> {
    let enabled = availability.is_available();
    // Only Unavailable forces the switch visual to OFF; LockedInMatch
    // preserves the real checked state while staying non-interactive.
    let effective_checked = match availability {
        FeatureAvailability::Available | FeatureAvailability::LockedInMatch { .. } => checked,
        FeatureAvailability::Unavailable { .. } => false,
    };
    let effective_subtitle = match availability {
        FeatureAvailability::Unavailable { reason } => reason,
        FeatureAvailability::Available | FeatureAvailability::LockedInMatch { .. } => subtitle,
    };
    let out = form_toggle_row(
        ui,
        ("fn64-enh-toggle", id_salt),
        title,
        effective_checked,
        FormToggleOptions::default()
            .with_subtitle(Some(effective_subtitle))
            .with_status_text(status_badge)
            .with_enabled(enabled)
            .with_disabled_reason(availability.reason())
            .with_active_tint(active_tint)
            .with_fill(Some(SURFACE)),
        Some(zone),
    );
    if let FeatureAvailability::LockedInMatch { reason } = availability {
        paint_pill_badge(
            ui,
            PillBadge {
                label: reason,
                accent: TEXT_SECONDARY,
            },
        );
    }
    out
}

#[derive(Clone, Copy)]
struct PillBadge<'a> {
    label: &'a str,
    accent: Color32,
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
    let summary = match snapshot.latency {
        Some(lat) => format!(
            "{} {} ms / {}",
            lat.preset.label(),
            lat.audio_target_ms,
            PresentModeOption::negotiated_label(lat.negotiated_present_mode)
        ),
        None => format!("V-Sync {}", if snapshot.visuals.vsync { "On" } else { "Off" }),
    };

    let _ = form_disclosure(
        ui,
        "fn64-enh-sync-latency-open",
        "Sync & Latency",
        Some(&summary),
        false,
        Some(zone),
        |ui, inner_zone| {
            let mut z = inner_zone;
            ui.spacing_mut().item_spacing.y = 6.0;
            let vsync_avail = match snapshot.visuals.vsync_locked {
                Some(reason) => FeatureAvailability::Unavailable { reason },
                None => FeatureAvailability::Available,
            };
            if let Some(z_ref) = z.as_deref_mut() {
                if let Some(next) = draw_enh_toggle(
                    ui,
                    "vsync-toggle",
                    "V-Sync",
                    "Syncs presentation with display refresh to prevent tearing.",
                    None,
                    snapshot.visuals.vsync,
                    vsync_avail,
                    None,
                    z_ref,
                ) {
                    commands.push(CouchCommand::SetVsync(next));
                }
            }

            if let Some(latency) = snapshot.latency {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("LATENCY PRESET")
                        .font(ui_semibold(10.5))
                        .color(TEXT_MUTED),
                );
                if let Some(picked) = form_segmented(
                    ui,
                    "latency-preset",
                    latency.preset,
                    &[
                        (LatencyPresetChoice::Safe, "Safe (80 ms)"),
                        (LatencyPresetChoice::Low, "Low (40 ms)"),
                    ],
                    FormSegmentedOptions::full_width().with_height(30.0),
                    z.as_deref_mut(),
                ) {
                    commands.push(CouchCommand::SetLatencyPreset(picked));
                }

                if latency.supported_present_modes.len() > 1 {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("PRESENT MODE")
                            .font(ui_semibold(10.5))
                            .color(TEXT_MUTED),
                    );
                    let mut options =
                        Vec::with_capacity(latency.supported_present_modes.len() + 1);
                    options.push((PresentModeOption::Auto, PresentModeOption::Auto.label()));
                    for &mode in latency.supported_present_modes {
                        if mode != PresentModeOption::Auto {
                            options.push((mode, mode.label()));
                        }
                    }
                    if let Some(picked) = form_segmented(
                        ui,
                        "present-mode",
                        latency.selected_present_mode,
                        &options,
                        FormSegmentedOptions::full_width().with_height(30.0),
                        z,
                    ) {
                        commands.push(CouchCommand::SetPresentMode(picked));
                    }
                }
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Pos2, Rect, Vec2};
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
        let mut commands = Vec::new();
        let mut zone = FocusZone::new(FocusZoneId::ENHANCEMENTS);
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.set_max_width(400.0);
                draw_with_focus(ui, snapshot, &mut zone, &mut commands);
            });
        });
        output.textures_delta.clear();
        let texts = collect_texts(&output.shapes);
        let switches = collect_switch_rects(&output.shapes);
        PanelRun {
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
            let save = panel.texts.iter().find(|(t, _)| t == "Save Last 15s Clip");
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
    fn draw_renders_all_sections_and_reuses_existing_commands() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        let modes = [PresentModeOption::Fifo, PresentModeOption::Mailbox];
        let snap = full_available_snapshot(&modes);

        let PanelRun {
            zone,
            texts,
            switches,
            ..
        } = run_panel(&ctx, base_input(), &snap);
        assert!(zone.has_enabled_controls());

        let has = |needle: &str| texts.iter().any(|(t, _)| t == needle);
        assert!(has("LOOK PRESET"));
        assert!(has("INTERNAL RESOLUTION"));
        assert!(has("TRUE WIDESCREEN"));
        assert!(has("CORE HD CLARITY"));
        assert!(has("16x Anisotropic Filtering"));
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

        // Clicking Internal Resolution -> 2x HD reuses CouchCommand::SetResolution.
        let pos = texts.iter().find(|(t, _)| t == "2x HD").unwrap().1;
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
                "16x Anisotropic Filtering",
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
            let mut output = ctx.run_ui(base_input(), |ui| {
                ui.set_width(300.0);
                let state_id = ui.make_persistent_id((
                    "fn64-form-disclosure",
                    "fn64-enh-sync-latency-open",
                ));
                ui.ctx().data_mut(|data| data.insert_temp(state_id, open));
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
                    egui::Shape::Path(path) if !path.closed && path.points.len() == 3 => {
                        Some(&path.points)
                    }
                    _ => None,
                })
                .expect("painted disclosure chevron");
            // ChevronDown has endpoints at equal y (horizontal top); ChevronRight has equal x (vertical left).
            assert_eq!((points[0].y - points[2].y).abs() < 0.5, open);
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
            "16x Anisotropic Filtering",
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
                draw_with_focus(ui, &snap, &mut zone, &mut cmds);
            });
        });
        output.textures_delta.clear();
        let texts = collect_texts(&output.shapes);
        let switches = collect_switch_rects(&output.shapes);

        fn collect_knobs(shapes: &[egui::epaint::ClippedShape]) -> Vec<Pos2> {
            fn visit(shape: &egui::Shape, out: &mut Vec<Pos2>) {
                match shape {
                    egui::Shape::Circle(c) if (6.0..=7.5).contains(&c.radius) => out.push(c.center),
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

        let PanelRun { texts, .. } = run_panel(&ctx, base_input(), &snap);
        assert!(texts
            .iter()
            .any(|(t, _)| t == "Not available in this build"));

        let wide_pos = texts.iter().find(|(t, _)| t == "16:9 Wide").unwrap().1;
        assert!(click_at(&ctx, wide_pos, &snap).is_empty());
    }
}
