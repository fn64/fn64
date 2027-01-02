//! Small painted controls shared by the Couch views.

use std::fmt::Debug;
use std::hash::Hash;
use std::sync::Arc;

use egui::{
    Align2, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use super::focus::FocusZone;
use super::icons::{paint_icon, Icon};
use super::model::{
    CouchCommand, CouchPort, EnginePillTone, EngineStatusPill, NativeStatus, PortOccupant, Toast,
};
use super::theme::{
    current_ui_scale_mode, focus_ring_stroke, font_body, font_body_semibold, font_caption,
    font_caption_mono, font_caption_semibold, font_label, font_label_semibold, mono_medium,
    ui_medium, ui_regular, ui_semibold, UiScaleMode, ALERT, ALERT_BG_HOVER, ALERT_BORDER,
    ALERT_HOVER_TINT, BUILDING, CANVAS, CTA_BG, CTA_BG_ACTIVE, CTA_FG, DROP_ZONE_HOVER_FILL,
    FOCUS_RING, FORM_BUTTON_HEIGHT, FORM_INPUT_HEIGHT, FORM_MENU_ROW_HEIGHT, FORM_RADIUS_CONTROL,
    FORM_RADIUS_PILL, FORM_RADIUS_TRACK, FORM_TOGGLE_MIN_HEIGHT, GLASS, HAIRLINE, HAIRLINE_STRONG,
    HOVER_WASH, INPUT_BG, RADIUS_LG, RADIUS_SM, RAIL_CARD_BG, RAIL_CARD_HOVER, RAISED, READY,
    SELECTED_FILL, SELECTED_FG, SELECTED_ROW_FILL, SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED,
    TEXT_SECONDARY, TYPE_CAPTION, TYPE_LABEL,
};

/// Text tab with a titanium-ivory underline when selected.
#[allow(dead_code)]
pub(super) fn tab(ui: &mut Ui, label: &str, selected: bool) -> bool {
    let color = if selected { TEXT } else { TEXT_MUTED };
    let font = if selected {
        font_body_semibold()
    } else {
        font_body()
    };
    let response = ui.add(
        egui::Button::new(RichText::new(label).font(font).color(color))
            .frame(false)
            .min_size(Vec2::new(0.0, 30.0)),
    );
    let line = response.rect.bottom() + 2.0;
    let underline = if selected {
        Some(FOCUS_RING)
    } else if response.has_focus() {
        Some(TEXT_SECONDARY)
    } else {
        None
    };
    if let Some(color) = underline {
        ui.painter()
            .hline(response.rect.x_range(), line, Stroke::new(2.0, color));
    }
    response.clicked()
}

/// Paint a radius-aware outer focus ring directly around `rect` at `scale`.
///
/// Visual rule across shelf, rail, and form controls:
/// **white ring = focus, fill = selected**.
///
/// The ring expands `rect` by 2.0 pt and rounds corners to
/// `corner_radius.saturating_add(2)`, clamped to half the expanded minimum
/// dimension so circular badges and full pills never over-radius.
pub(crate) fn paint_focus_ring_rect_for_scale(
    ui: &Ui,
    rect: Rect,
    corner_radius: u8,
    scale: UiScaleMode,
) {
    // with_clip_rect intersects the existing clip and cannot widen it.
    let mut painter = ui.painter().clone();
    painter.set_clip_rect(ui.clip_rect().expand(4.0));
    let expanded = rect.expand(2.0);
    let max_radius = (expanded.width().min(expanded.height()) * 0.5)
        .floor()
        .clamp(0.0, u8::MAX as f32) as u8;
    let ring_radius = corner_radius.saturating_add(2).min(max_radius);
    painter.rect_stroke(
        expanded,
        CornerRadius::same(ring_radius),
        focus_ring_stroke(scale),
        StrokeKind::Outside,
    );
}

/// Paint a radius-aware outer focus ring directly around `rect`, scaling ring
/// weight automatically from the context's active [`UiScaleMode`].
pub(crate) fn paint_focus_ring_rect(ui: &Ui, rect: Rect, corner_radius: u8) {
    paint_focus_ring_rect_for_scale(ui, rect, corner_radius, current_ui_scale_mode(ui.ctx()));
}

/// Paint an outer focus ring around `response` matching its corner geometry.
pub(crate) fn paint_focus_ring_with_radius(ui: &Ui, response: &egui::Response, corner_radius: u8) {
    if response.enabled() && response.has_focus() {
        paint_focus_ring_rect(ui, response.rect, corner_radius);
    }
}

/// Explicit button strokes replace egui's state stroke. The focus graph
/// synchronizes directional focus to egui and releases it on pointer motion.
pub(crate) fn paint_focus_ring(ui: &Ui, response: &egui::Response) {
    paint_focus_ring_with_radius(ui, response, FORM_RADIUS_TRACK);
}

/// Obsidian Cinema primary CTA button: titanium-ivory fill (`CTA_BG`), dark ink
/// (`CTA_FG`), 36 pt height, 9 px radius, and radius-matched outer focus ring.
pub(crate) fn scroll_focused_into_view(ui: &Ui, response: &egui::Response, rect: Rect) {
    let focused = response.has_focus() || ui.ctx().memory(|m| m.has_focus(response.id));
    if response.gained_focus() || (focused && !ui.clip_rect().contains_rect(rect)) {
        ui.scroll_to_rect(rect, Some(egui::Align::Center));
    }
}

#[allow(dead_code)]
pub(crate) fn form_primary_button(ui: &mut Ui, label: &str) -> egui::Response {
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.widgets.inactive.weak_bg_fill = CTA_BG;
        v.widgets.inactive.bg_fill = CTA_BG;
        v.widgets.inactive.bg_stroke = Stroke::NONE;
        v.widgets.hovered.weak_bg_fill = Color32::WHITE;
        v.widgets.hovered.bg_fill = Color32::WHITE;
        v.widgets.hovered.bg_stroke = Stroke::NONE;
        v.widgets.active.weak_bg_fill = CTA_BG_ACTIVE;
        v.widgets.active.bg_fill = CTA_BG_ACTIVE;
        v.widgets.active.bg_stroke = Stroke::NONE;
        let ink = if ui.is_enabled() { CTA_FG } else { TEXT_MUTED };
        let response = ui.add(
            egui::Button::new(RichText::new(label).font(font_label_semibold()).color(ink))
                .wrap_mode(egui::TextWrapMode::Extend)
                .min_size(Vec2::new(0.0, FORM_BUTTON_HEIGHT))
                .corner_radius(CornerRadius::same(FORM_RADIUS_TRACK)),
        );
        scroll_focused_into_view(ui, &response, response.rect);
        paint_focus_ring_with_radius(ui, &response, FORM_RADIUS_TRACK);
        response
    })
    .inner
}

/// Obsidian Cinema secondary button: `SURFACE_ELEVATED` fill, `HAIRLINE_STRONG`
/// border, equal 36 pt height, 9 px radius, and radius-matched outer focus ring.
#[allow(dead_code)]
pub(crate) fn form_secondary_button(ui: &mut Ui, label: &str) -> egui::Response {
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.widgets.inactive.weak_bg_fill = SURFACE_ELEVATED;
        v.widgets.inactive.bg_fill = SURFACE_ELEVATED;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, HAIRLINE_STRONG);
        v.widgets.hovered.weak_bg_fill = RAIL_CARD_HOVER;
        v.widgets.hovered.bg_fill = RAIL_CARD_HOVER;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, HAIRLINE_STRONG);
        v.widgets.active.weak_bg_fill = RAISED;
        v.widgets.active.bg_fill = RAISED;
        v.widgets.active.bg_stroke = Stroke::new(1.0, HAIRLINE_STRONG);
        let ink = if ui.is_enabled() { TEXT } else { TEXT_MUTED };
        let response = ui.add(
            egui::Button::new(RichText::new(label).font(ui_semibold(13.5)).color(ink))
                .wrap_mode(egui::TextWrapMode::Extend)
                .min_size(Vec2::new(0.0, FORM_BUTTON_HEIGHT))
                .corner_radius(CornerRadius::same(FORM_RADIUS_TRACK)),
        );
        scroll_focused_into_view(ui, &response, response.rect);
        paint_focus_ring_with_radius(ui, &response, FORM_RADIUS_TRACK);
        response
    })
    .inner
}

/// Obsidian Cinema destructive action button: `ALERT` text with subtle `ALERT`
/// border and hover tint, equal 36 pt height, 9 px radius, and focus ring.
#[allow(dead_code)]
pub(crate) fn destructive_button(ui: &mut Ui, label: &str) -> egui::Response {
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.widgets.inactive.weak_bg_fill = SURFACE_ELEVATED;
        v.widgets.inactive.bg_fill = SURFACE_ELEVATED;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, ALERT_BORDER);
        v.widgets.hovered.weak_bg_fill = ALERT_BG_HOVER;
        v.widgets.hovered.bg_fill = ALERT_BG_HOVER;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, ALERT);
        v.widgets.active.weak_bg_fill = ALERT_BG_HOVER;
        v.widgets.active.bg_fill = ALERT_BG_HOVER;
        v.widgets.active.bg_stroke = Stroke::new(1.0, ALERT);
        let ink = if ui.is_enabled() { ALERT } else { TEXT_MUTED };
        let response = ui.add(
            egui::Button::new(RichText::new(label).font(ui_semibold(13.5)).color(ink))
                .wrap_mode(egui::TextWrapMode::Extend)
                .min_size(Vec2::new(0.0, FORM_BUTTON_HEIGHT))
                .corner_radius(CornerRadius::same(FORM_RADIUS_TRACK)),
        );
        paint_focus_ring_with_radius(ui, &response, FORM_RADIUS_TRACK);
        response
    })
    .inner
}

/// Compact Obsidian Cinema inline action button (32 pt default height, 8 px
/// radius, radius-matched outer focus ring). Use `destructive = true` for
/// subtle `ALERT` hover-tinted actions (`Remove`, `Clear`, `Kick`, `Ban`).
pub(crate) fn form_compact_button(
    ui: &mut Ui,
    label: &str,
    height: f32,
    destructive: bool,
) -> egui::Response {
    form_compact_button_enabled(ui, label, height, destructive, true)
}

/// Enabled-aware variant of [`form_compact_button`] that adds a single direct
/// widget without nested `Ui` wrappers so `ui.horizontal_wrapped` line-wrapping
/// measures and wraps every button accurately.
pub(crate) fn form_compact_button_enabled(
    ui: &mut Ui,
    label: &str,
    height: f32,
    destructive: bool,
    enabled: bool,
) -> egui::Response {
    let h = height.max(26.0);
    let active_enabled = enabled && ui.is_enabled();
    let (fill, stroke, ink) = if !active_enabled {
        (SURFACE, Stroke::new(1.0, HAIRLINE), TEXT_MUTED)
    } else if destructive {
        (SURFACE_ELEVATED, Stroke::new(1.0, ALERT_BORDER), ALERT)
    } else {
        (SURFACE_ELEVATED, Stroke::new(1.0, HAIRLINE_STRONG), TEXT)
    };
    let response = ui.add_enabled(
        active_enabled,
        egui::Button::new(RichText::new(label).font(ui_medium(12.0)).color(ink))
            .wrap_mode(egui::TextWrapMode::Extend)
            .fill(fill)
            .stroke(stroke)
            .min_size(Vec2::new(0.0, h))
            .corner_radius(CornerRadius::same(FORM_RADIUS_CONTROL)),
    );
    if active_enabled && response.hovered() {
        let hover_stroke = if destructive {
            Stroke::new(1.0, ALERT)
        } else {
            Stroke::new(1.0, HAIRLINE_STRONG)
        };
        let hover_tint = if destructive {
            ALERT_HOVER_TINT
        } else {
            HOVER_WASH
        };
        ui.painter().rect(
            response.rect,
            CornerRadius::same(FORM_RADIUS_CONTROL),
            hover_tint,
            hover_stroke,
            StrokeKind::Inside,
        );
    }
    scroll_focused_into_view(ui, &response, response.rect);
    paint_focus_ring_with_radius(ui, &response, FORM_RADIUS_CONTROL);
    response
}

/// Horizontal progress bar used in the Build Queue panel for active native builds.
pub(super) fn build_progress_bar(ui: &mut Ui, progress_percent: u8, height: f32) {
    let h = height.max(6.0);
    let w = ui.available_width().max(64.0);
    let (track, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
    let radius = CornerRadius::same(((h * 0.5).ceil() as u8).max(3));
    ui.painter().rect(
        track,
        radius,
        SURFACE_ELEVATED,
        Stroke::new(1.0, HAIRLINE),
        StrokeKind::Inside,
    );
    let clamped = progress_percent.min(100);
    if clamped > 0 {
        let fill_w = ((track.width() * f32::from(clamped) / 100.0).max(h)).min(track.width());
        let fill_rect = Rect::from_min_size(track.min, Vec2::new(fill_w, track.height()));
        ui.painter().rect_filled(fill_rect, radius, BUILDING);
    }
}

pub(super) fn primary_button(ui: &mut Ui, label: &str) -> egui::Response {
    form_primary_button(ui, label)
}

pub(super) fn secondary_button(ui: &mut Ui, label: &str) -> egui::Response {
    form_secondary_button(ui, label)
}

/// Quiet 7 px status indicator dot.
pub(super) fn status_dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(8.0, 14.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.5, color);
}

/// One line saying where a game's native build stands: semantic accent on the
/// 7 px status dot only (body text stays neutral, except red on failures).
pub(super) fn native_status(ui: &mut Ui, status: NativeStatus<'_>, verbose: bool) {
    let Some(label) = status.label() else {
        return;
    };
    let dot_color = match status {
        NativeStatus::Ready => READY,
        NativeStatus::Failed { .. } => ALERT,
        _ if status.in_progress() => BUILDING,
        _ => TEXT_MUTED,
    };
    let text_color = match status {
        NativeStatus::Failed { .. } => ALERT,
        NativeStatus::Ready => TEXT_SECONDARY,
        _ => TEXT_MUTED,
    };
    let text = match status {
        NativeStatus::Failed { reason } if verbose => format!("{label}: {reason}"),
        _ => label.to_owned(),
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        status_dot(ui, dot_color);
        let response = ui.add(
            egui::Label::new(
                RichText::new(text)
                    .font(ui_regular(12.0))
                    .color(text_color),
            )
            .truncate(),
        );
        if let NativeStatus::Failed { reason } = status {
            response.on_hover_text(reason);
        }
    });
}

/// The one switch for builds nobody asked for. Hidden without an engine.
pub(super) fn automatic_native_switch(
    ui: &mut Ui,
    automatic: Option<bool>,
    commands: &mut Vec<CouchCommand>,
) {
    let Some(on) = automatic else {
        return;
    };
    if let Some(next) = form_toggle_row(
        ui,
        "automatic-native-switch",
        "Build native versions automatically",
        on,
        FormToggleOptions::default(),
        None,
    ) {
        commands.push(CouchCommand::SetAutomaticNative(next));
    }
}

pub(super) const COMPILE_NATIVE: &str = "Compile Native";
pub(super) const BUILD_NATIVE: &str = "Build Native";
pub(super) const RESTART_IN_NATIVE: &str = "Restart in Native";
pub(super) const STOP_NATIVE: &str = "Stop Building";

/// Crisp, scannable Native AOT status pill (`Ready`, `Preparing...`,
/// `Compiling...`, `Needs Setup`, or `Native Ready (Restart)`).
#[allow(dead_code)]
pub(super) fn engine_status_pill(
    ui: &mut Ui,
    pill: &EngineStatusPill,
    compact: bool,
) -> egui::Response {
    let (dot_color, stroke_color, text_color) = match pill.tone {
        EnginePillTone::Native => (READY, READY.gamma_multiply(0.55), TEXT),
        EnginePillTone::Building => (BUILDING, BUILDING.gamma_multiply(0.55), TEXT),
        EnginePillTone::Failed => (ALERT, ALERT.gamma_multiply(0.55), ALERT),
        EnginePillTone::InstantPlay => (TEXT_MUTED, HAIRLINE_STRONG, TEXT_SECONDARY),
    };
    let font_size = if compact { TYPE_CAPTION } else { TYPE_LABEL };
    let margin = if compact {
        egui::Margin::symmetric(8, 2)
    } else {
        egui::Margin::symmetric(10, 4)
    };
    let response = egui::Frame::new()
        .fill(SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, stroke_color))
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(margin)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                status_dot(ui, dot_color);
                ui.add(
                    egui::Label::new(
                        RichText::new(&pill.label)
                            .font(ui_medium(font_size))
                            .color(text_color),
                    )
                    .truncate(),
                );
            });
        })
        .response;
    if let Some(detail) = pill.detail.as_deref() {
        response.clone().on_hover_text(detail);
    }
    response
}

/// Compact 1-click action pill used beside engine status pills on shelf cards
/// and at the top of the in-game Quick Drawer.
pub(super) fn compact_action_button(ui: &mut Ui, label: &str) -> egui::Response {
    let response = ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(font_caption_semibold())
                .color(TEXT),
        )
        .min_size(Vec2::new(0.0, 24.0))
        .fill(RAISED)
        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
        .corner_radius(CornerRadius::same(RADIUS_LG)),
    );
    paint_focus_ring(ui, &response);
    response
}

pub(super) fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(egui::Margin::same(14))
}

pub(super) fn elevated_card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(egui::Margin::same(14))
}

pub(super) fn port_status(port: &CouchPort<'_>) -> String {
    let who = match port.occupant {
        PortOccupant::Empty => return "Open".to_owned(),
        PortOccupant::Local => "Local",
        PortOccupant::Remote => "Online",
    };
    let ready = if port.ready { "Ready" } else { "Not ready" };
    match port.ping_ms {
        Some(ping) => format!("{who} / {ready} / {ping} ms"),
        None => format!("{who} / {ready}"),
    }
}

/// Numbered port keycap badge with a subtle ready ring when speaking/remote.
pub(super) fn port_badge(ui: &mut Ui, index: usize, port: &CouchPort<'_>) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(30.0, 26.0), Sense::hover());
    paint_badge(ui, rect, index, port);
}

fn paint_badge(ui: &Ui, rect: Rect, index: usize, port: &CouchPort<'_>) {
    let painter = ui.painter();
    let occupied = port.occupant != PortOccupant::Empty;
    let fill = if occupied { RAISED } else { SURFACE };
    let stroke_color = if port.speaking {
        READY
    } else if occupied {
        HAIRLINE_STRONG
    } else {
        HAIRLINE
    };
    painter.rect(
        rect,
        CornerRadius::same(RADIUS_SM),
        fill,
        Stroke::new(if port.speaking { 1.5 } else { 1.0 }, stroke_color),
        StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        format!("P{}", index + 1),
        font_caption_mono(),
        if occupied { TEXT } else { TEXT_MUTED },
    );
    if port.occupant == PortOccupant::Remote {
        painter.circle(
            Pos2::new(rect.right() - 2.0, rect.top() + 2.0),
            3.5,
            READY,
            Stroke::new(1.2, SURFACE),
        );
    }
}

/// Fill and outline for a drop target.
pub(super) fn drop_zone(ui: &Ui, rect: Rect, hovering: bool) {
    let stroke = Stroke::new(
        if hovering { 1.5 } else { 1.0 },
        if hovering { FOCUS_RING } else { HAIRLINE },
    );
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_LG),
        if hovering {
            DROP_ZONE_HOVER_FILL
        } else {
            SURFACE
        },
        stroke,
        StrokeKind::Inside,
    );
}

/// A pill near the top of `area`, the visible game. Returns where it is.
pub(super) fn draw_toast(ui: &Ui, area: Rect, toast: &Toast<'_>) -> Rect {
    let color = if toast.failed { ALERT } else { TEXT };
    let galley = ui.painter().layout(
        toast.text.to_owned(),
        ui_medium(13.5),
        color,
        (area.width() - 64.0).max(80.0),
    );
    let pill = Rect::from_center_size(
        Pos2::new(area.center().x, area.top() + 24.0 + galley.size().y / 2.0),
        galley.size() + Vec2::new(28.0, 16.0),
    );
    ui.painter().rect(
        pill,
        CornerRadius::same(RADIUS_LG),
        GLASS,
        Stroke::new(
            1.0,
            if toast.failed {
                ALERT.gamma_multiply(0.6)
            } else {
                HAIRLINE_STRONG
            },
        ),
        StrokeKind::Inside,
    );
    let text = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), pill);
    ui.painter().galley(text.min, galley, color);
    pill
}

pub(super) fn child_at(ui: &mut Ui, rect: Rect) -> Ui {
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    child
}

pub(super) fn hline(ui: &Ui, rect: Rect, y: f32) {
    ui.painter().line_segment(
        [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
        Stroke::new(1.0, HAIRLINE),
    );
}

fn activated_by_click_or_key(ui: &Ui, response: &egui::Response) -> bool {
    response.enabled()
        && (response.clicked()
            || (response.has_focus()
                && ui.input(|i| {
                    i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Enter)
                })))
}

fn layout_single_line_truncated(
    painter: &egui::Painter,
    text: &str,
    font: egui::FontId,
    color: Color32,
    max_width: f32,
) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_width.max(1.0));
    painter.layout_job(job)
}

fn layout_wrapped_bounded(
    painter: &egui::Painter,
    text: &str,
    font: egui::FontId,
    color: Color32,
    max_width: f32,
    max_rows: usize,
) -> Arc<egui::Galley> {
    let limit = max_width.max(1.0);
    let mut job = egui::text::LayoutJob::simple(text.to_owned(), font.clone(), color, limit);
    job.wrap.max_rows = max_rows.max(1);
    job.wrap.break_anywhere = false;
    let galley = painter.layout_job(job);
    if galley.size().x <= limit + 0.5 {
        return galley;
    }
    let mut fallback = egui::text::LayoutJob::simple(text.to_owned(), font, color, limit);
    fallback.wrap.max_rows = max_rows.max(1);
    fallback.wrap.break_anywhere = true;
    painter.layout_job(fallback)
}

/// Sizing behavior for [`form_segmented`].
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SegmentedSizing {
    /// Expands to fill available width with equal-width slots (wrapping cleanly
    /// if measured labels exceed equal slot width).
    #[default]
    FullWidth,
    /// Sizes each pill to its measured label width inside a compact recessed
    /// track (ideal for right-aligned settings rows).
    Inline,
}

/// Configuration for [`form_segmented`].
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct FormSegmentedOptions<'a> {
    pub sizing: SegmentedSizing,
    pub height: f32,
    pub enabled: bool,
    pub disabled_reason: Option<&'a str>,
}

impl Default for FormSegmentedOptions<'_> {
    fn default() -> Self {
        Self {
            sizing: SegmentedSizing::FullWidth,
            height: 30.0,
            enabled: true,
            disabled_reason: None,
        }
    }
}

#[allow(dead_code)]
impl<'a> FormSegmentedOptions<'a> {
    pub const fn full_width() -> Self {
        Self {
            sizing: SegmentedSizing::FullWidth,
            height: 30.0,
            enabled: true,
            disabled_reason: None,
        }
    }

    pub const fn inline() -> Self {
        Self {
            sizing: SegmentedSizing::Inline,
            height: 30.0,
            enabled: true,
            disabled_reason: None,
        }
    }

    pub const fn with_height(mut self, height: f32) -> Self {
        self.height = height;
        self
    }

    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub const fn with_disabled_reason(mut self, reason: Option<&'a str>) -> Self {
        self.disabled_reason = reason;
        self
    }
}

/// Shared Obsidian Cinema segmented control: recessed `RAIL_CARD_BG` track,
/// 1 px `HAIRLINE` border, 3 px inner inset, `CTA_BG`/`CTA_FG` ivory active
/// pill, 7 px inner / 9 px outer radius, 30-34 pt pill height, and 4 px gaps.
#[allow(dead_code)]
pub(crate) fn form_segmented<T: Copy + PartialEq>(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    current: T,
    choices: &[(T, &str)],
    options: FormSegmentedOptions<'_>,
    mut zone: Option<&mut FocusZone>,
) -> Option<T> {
    if choices.is_empty() {
        return None;
    }
    let mut picked = None;
    let enabled = options.enabled && ui.is_enabled();
    let pill_h = options.height.clamp(30.0, 34.0);
    let gap = 4.0;
    let inset = 3.0;
    let pad_x = 11.0;

    let measured_widths: Vec<f32> = choices
        .iter()
        .map(|&(value, label)| {
            let font = if value == current {
                ui_semibold(12.0)
            } else {
                ui_medium(12.0)
            };
            let w = ui
                .painter()
                .layout_no_wrap(label.to_owned(), font, TEXT)
                .size()
                .x;
            (w + pad_x * 2.0).max(40.0)
        })
        .collect();

    let total_measured_w: f32 = measured_widths.iter().sum::<f32>()
        + gap * (choices.len().saturating_sub(1) as f32);

    let paint_segments = |ui: &mut Ui,
                          widths: &[f32],
                          wrap: bool,
                          zone: &mut Option<&mut FocusZone>,
                          picked: &mut Option<T>| {
        let draw_cells = |ui: &mut Ui| {
            ui.spacing_mut().item_spacing = Vec2::new(gap, gap);
            for (&(value, label), &w) in choices.iter().zip(widths.iter()) {
                let active = value == current;
                let sense = if enabled {
                    Sense::CLICK | Sense::FOCUSABLE
                } else {
                    Sense::hover()
                };
                let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(w, pill_h), sense);
                if !enabled {
                    if let Some(reason) = options.disabled_reason {
                        resp = resp.on_hover_text(reason);
                    }
                }
                if resp.gained_focus() {
                    resp.scroll_to_me(None);
                }
                scroll_focused_into_view(ui, &resp, rect);
                if let Some(z) = zone.as_deref_mut() {
                    z.register_enabled_with_rect(resp.id, enabled, rect);
                }

                // Visual rule: fill = selected, white outer ring = focus.
                let fill = if active && enabled {
                    SELECTED_FILL
                } else if active {
                    SELECTED_ROW_FILL
                } else if enabled && resp.hovered() {
                    RAIL_CARD_HOVER
                } else {
                    Color32::TRANSPARENT
                };
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(FORM_RADIUS_PILL), fill);
                paint_focus_ring_with_radius(ui, &resp, FORM_RADIUS_PILL);

                let text_color = match (enabled, active) {
                    (true, true) => SELECTED_FG,
                    (true, false) => TEXT_SECONDARY,
                    (false, true) => TEXT_SECONDARY,
                    (false, false) => TEXT_MUTED,
                };
                let font = if active {
                    ui_semibold(12.0)
                } else {
                    ui_medium(12.0)
                };
                let galley = layout_single_line_truncated(
                    ui.painter(),
                    label,
                    font,
                    text_color,
                    (rect.width() - 8.0).max(8.0),
                );
                let text_rect = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
                ui.painter().galley(text_rect.min, galley, text_color);

                resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        enabled,
                        active,
                        label,
                    )
                });
                if enabled && !active && activated_by_click_or_key(ui, &resp) {
                    *picked = Some(value);
                }
            }
        };
        if wrap {
            ui.horizontal_wrapped(draw_cells);
        } else {
            ui.horizontal(draw_cells);
        }
    };

    let track_stroke_w = 1.0;
    let frame_pad = inset + track_stroke_w;
    let track_frame = egui::Frame::new()
        .fill(RAIL_CARD_BG)
        .stroke(Stroke::new(track_stroke_w, HAIRLINE))
        .corner_radius(CornerRadius::same(FORM_RADIUS_TRACK))
        .inner_margin(egui::Margin::same(inset as i8));

    ui.push_id(("fn64-form-seg", id_salt), |ui| match options.sizing {
        SegmentedSizing::FullWidth => {
            let avail_outer = ui.available_width().max(46.0);
            let avail_inner = (avail_outer - frame_pad * 2.0).max(40.0);
            let count = choices.len() as f32;
            let equal_w = (avail_inner - gap * (count - 1.0)) / count;
            let max_needed = measured_widths
                .iter()
                .copied()
                .fold(0.0f32, f32::max);
            let use_wrap = equal_w < 40.0 || (max_needed > equal_w && total_measured_w > avail_inner);

            track_frame.show(ui, |ui| {
                ui.set_width(avail_inner);
                if use_wrap {
                    let clamped: Vec<f32> = measured_widths
                        .iter()
                        .map(|&w| w.min(avail_inner))
                        .collect();
                    paint_segments(ui, &clamped, true, &mut zone, &mut picked);
                } else {
                    let equal_widths = vec![equal_w; choices.len()];
                    paint_segments(ui, &equal_widths, false, &mut zone, &mut picked);
                }
            });
        }
        SegmentedSizing::Inline => {
            let avail_outer = ui.available_width().max(46.0);
            let avail_inner = (avail_outer - frame_pad * 2.0).max(40.0);
            let needs_wrap = total_measured_w > avail_inner;

            if ui.layout().main_dir() == egui::Direction::RightToLeft && !needs_wrap {
                let outer_size =
                    Vec2::new(total_measured_w + frame_pad * 2.0, pill_h + frame_pad * 2.0);
                let (group_rect, _) = ui.allocate_exact_size(outer_size, Sense::hover());
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(group_rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                track_frame.show(&mut child, |ui| {
                    paint_segments(ui, &measured_widths, false, &mut zone, &mut picked);
                });
            } else {
                track_frame.show(ui, |ui| {
                    if needs_wrap {
                        ui.set_width(avail_inner);
                        let clamped: Vec<f32> = measured_widths
                            .iter()
                            .map(|&w| w.min(avail_inner))
                            .collect();
                        paint_segments(ui, &clamped, true, &mut zone, &mut picked);
                    } else {
                        paint_segments(ui, &measured_widths, false, &mut zone, &mut picked);
                    }
                });
            }
        }
    });

    picked
}

/// Configuration for [`form_toggle_row`].
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct FormToggleOptions<'a> {
    pub subtitle: Option<&'a str>,
    /// Optional right-aligned mono status text placed left of the capsule switch.
    pub status_text: Option<&'a str>,
    pub enabled: bool,
    pub disabled_reason: Option<&'a str>,
    /// Optional semantic track color override when checked (defaults to `READY`).
    pub active_tint: Option<Color32>,
    /// Optional resting card fill override (defaults to `RAIL_CARD_BG`).
    pub fill: Option<Color32>,
}

impl Default for FormToggleOptions<'_> {
    fn default() -> Self {
        Self {
            subtitle: None,
            status_text: None,
            enabled: true,
            disabled_reason: None,
            active_tint: None,
            fill: None,
        }
    }
}

#[allow(dead_code)]
impl<'a> FormToggleOptions<'a> {
    pub const fn with_subtitle(mut self, subtitle: Option<&'a str>) -> Self {
        self.subtitle = subtitle;
        self
    }

    pub const fn with_status_text(mut self, status_text: Option<&'a str>) -> Self {
        self.status_text = status_text;
        self
    }

    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub const fn with_disabled_reason(mut self, reason: Option<&'a str>) -> Self {
        self.disabled_reason = reason;
        self
    }

    pub const fn with_active_tint(mut self, tint: Option<Color32>) -> Self {
        self.active_tint = tint;
        self
    }

    pub const fn with_fill(mut self, fill: Option<Color32>) -> Self {
        self.fill = fill;
        self
    }
}

/// Shared Obsidian Cinema full-row toggle switch (`>= 38 pt` min height).
///
/// Renders a 36x20 capsule switch (`READY` emerald track + white knob when on,
/// `RAISED` track + `TEXT_SECONDARY` knob when off, or an optional semantic
/// `active_tint`), bounds title/subtitle strictly to `width - switch_reserve`
/// so text never collides with the switch even at 280 pt rail width, and paints
/// a full-row outer focus ring via [`paint_focus_ring_with_radius`].
#[allow(dead_code)]
pub(crate) fn form_toggle_row(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    label: &str,
    checked: bool,
    options: FormToggleOptions<'_>,
    zone: Option<&mut FocusZone>,
) -> Option<bool> {
    let enabled = options.enabled && ui.is_enabled();
    let row_width = ui.available_width().max(120.0);
    let pad_x = 12.0;
    let pad_y = 9.0;
    let switch_w = 36.0;
    let switch_h = 20.0;
    let text_to_right_gap = 12.0;

    let active_tint = options.active_tint.unwrap_or(READY);
    let status_galley = options.status_text.map(|status| {
        let status_max_w = (row_width * 0.28).clamp(24.0, 92.0);
        let status_color = if checked && enabled {
            active_tint
        } else {
            TEXT_MUTED
        };
        layout_single_line_truncated(
            ui.painter(),
            status,
            font_caption_mono(),
            status_color,
            status_max_w,
        )
    });
    let status_reserve = status_galley
        .as_ref()
        .map_or(0.0, |g| g.size().x + 8.0);
    let switch_reserve = pad_x + switch_w + status_reserve + text_to_right_gap;
    let text_max_w = (row_width - pad_x - switch_reserve).max(36.0);

    let title_color = if enabled { TEXT } else { TEXT_MUTED };
    let title_galley = layout_single_line_truncated(
        ui.painter(),
        label,
        font_label(),
        title_color,
        text_max_w,
    );
    let subtitle_galley = options.subtitle.map(|sub| {
        layout_wrapped_bounded(
            ui.painter(),
            sub,
            font_caption(),
            TEXT_MUTED,
            text_max_w,
            3,
        )
    });

    let text_gap = if subtitle_galley.is_some() { 3.0 } else { 0.0 };
    let text_block_h = title_galley.size().y
        + text_gap
        + subtitle_galley.as_ref().map_or(0.0, |g| g.size().y);
    let row_h = (text_block_h + pad_y * 2.0).max(FORM_TOGGLE_MIN_HEIGHT);

    let sense = if enabled {
        Sense::CLICK | Sense::FOCUSABLE
    } else {
        Sense::hover()
    };
    let (rect, mut response) = ui.push_id(("fn64-form-toggle", id_salt), |ui| {
        ui.allocate_exact_size(Vec2::new(row_width, row_h), sense)
    })
    .inner;

    if !enabled {
        if let Some(reason) = options.disabled_reason {
            response = response.on_hover_text(reason);
        }
    }
    scroll_focused_into_view(ui, &response, rect);
    if let Some(z) = zone {
        z.register_enabled_with_rect(response.id, enabled, rect);
    }

    let resting_fill = options.fill.unwrap_or(RAIL_CARD_BG);
    let fill = if !enabled {
        SURFACE
    } else if response.hovered() || response.has_focus() {
        RAIL_CARD_HOVER
    } else {
        resting_fill
    };
    let stroke = if enabled && response.hovered() {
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
    paint_focus_ring_with_radius(ui, &response, FORM_RADIUS_TRACK);

    // Clip painted text strictly to the left text column so even unbreakable
    // tokens can never collide with the status text or capsule switch.
    let text_clip = Rect::from_min_max(
        Pos2::new(rect.left() + pad_x, rect.top() + 2.0),
        Pos2::new(rect.right() - switch_reserve, rect.bottom() - 2.0),
    )
    .intersect(ui.clip_rect());
    let text_painter = ui.painter().with_clip_rect(text_clip);
    let text_top = rect.center().y - text_block_h * 0.5;
    let title_h = title_galley.size().y;
    text_painter.galley(Pos2::new(rect.left() + pad_x, text_top), title_galley, title_color);
    if let Some(sub_galley) = subtitle_galley {
        text_painter.galley(
            Pos2::new(rect.left() + pad_x, text_top + title_h + text_gap),
            sub_galley,
            TEXT_MUTED,
        );
    }

    let switch_rect = Rect::from_center_size(
        Pos2::new(rect.right() - pad_x - switch_w * 0.5, rect.center().y),
        Vec2::new(switch_w, switch_h),
    );
    if let Some(status_g) = status_galley {
        let status_color = if checked && enabled {
            active_tint
        } else {
            TEXT_MUTED
        };
        let status_pos = Pos2::new(
            switch_rect.left() - 8.0 - status_g.size().x,
            rect.center().y - status_g.size().y * 0.5,
        );
        ui.painter().galley(status_pos, status_g, status_color);
    }

    let track_fill = if !enabled {
        if checked {
            TEXT_SECONDARY
        } else {
            SURFACE
        }
    } else if checked {
        active_tint
    } else {
        RAISED
    };
    let track_stroke = if !enabled {
        Stroke::new(1.0, HAIRLINE)
    } else if checked {
        Stroke::NONE
    } else {
        Stroke::new(1.0, HAIRLINE_STRONG)
    };
    ui.painter().rect(
        switch_rect,
        CornerRadius::same(10),
        track_fill,
        track_stroke,
        StrokeKind::Inside,
    );
    let knob_x = if checked {
        switch_rect.right() - 10.0
    } else {
        switch_rect.left() + 10.0
    };
    let knob_color = if !enabled {
        TEXT_MUTED
    } else if checked {
        Color32::WHITE
    } else {
        TEXT_SECONDARY
    };
    ui.painter()
        .circle_filled(Pos2::new(knob_x, switch_rect.center().y), 7.0, knob_color);

    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, enabled, checked, label)
    });

    if activated_by_click_or_key(ui, &response) {
        Some(!checked)
    } else {
        None
    }
}

/// Configuration for [`form_text_input`] and [`form_multiline_input`].
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct FormTextInputOptions<'a> {
    pub placeholder: &'a str,
    pub width: Option<f32>,
    pub mono: bool,
    pub password: bool,
    pub enabled: bool,
    /// Set to `focus.is_focused_visible(id)` so D-pad/gamepad-highlighted
    /// text inputs paint the 1.5 px `FOCUS_RING` even while `FocusGraph`
    /// keeps egui's `TextEdit` unfocused to avoid trapping directional input.
    pub dpad_focused: bool,
    pub char_limit: Option<usize>,
    /// Optional inline validation error rendered directly beneath the field.
    pub error: Option<&'a str>,
    /// Reserves height for one error caption line even when `error` is `None`.
    pub reserve_error_line: bool,
    pub font_size: Option<f32>,
    /// Visible row count for [`form_multiline_input`] (defaults to 4).
    pub desired_rows: usize,
}

impl Default for FormTextInputOptions<'_> {
    fn default() -> Self {
        Self {
            placeholder: "",
            width: None,
            mono: false,
            password: false,
            enabled: true,
            dpad_focused: false,
            char_limit: None,
            error: None,
            reserve_error_line: false,
            font_size: None,
            desired_rows: 4,
        }
    }
}

#[allow(dead_code)]
impl<'a> FormTextInputOptions<'a> {
    pub const fn with_placeholder(mut self, placeholder: &'a str) -> Self {
        self.placeholder = placeholder;
        self
    }

    pub const fn with_width(mut self, width: f32) -> Self {
        self.width = Some(width);
        self
    }

    pub const fn with_mono(mut self, mono: bool) -> Self {
        self.mono = mono;
        self
    }

    pub const fn with_password(mut self, password: bool) -> Self {
        self.password = password;
        self
    }

    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub const fn with_dpad_focused(mut self, dpad_focused: bool) -> Self {
        self.dpad_focused = dpad_focused;
        self
    }

    pub const fn with_char_limit(mut self, limit: usize) -> Self {
        self.char_limit = Some(limit);
        self
    }

    pub const fn with_error(mut self, error: Option<&'a str>) -> Self {
        self.error = error;
        self
    }

    pub const fn with_reserve_error_line(mut self, reserve: bool) -> Self {
        self.reserve_error_line = reserve;
        self
    }

    pub const fn with_font_size(mut self, size: f32) -> Self {
        self.font_size = Some(size);
        self
    }

    pub const fn with_desired_rows(mut self, rows: usize) -> Self {
        self.desired_rows = rows;
        self
    }
}

/// Output of [`form_text_input`] and [`form_multiline_input`].
#[allow(dead_code)]
pub(crate) struct FormTextOutput {
    pub response: egui::Response,
    pub frame_rect: Rect,
    pub changed: bool,
    pub submitted: bool,
}

/// Deterministic `egui::Id` used by [`form_text_input`] and
/// [`form_multiline_input`] so callers can query `focus.is_focused_visible(id)`
/// before rendering the field.
#[allow(dead_code)]
pub(crate) fn form_text_input_id(ui: &Ui, id_salt: impl Hash + Debug) -> egui::Id {
    ui.make_persistent_id(("fn64-form-text-input", id_salt))
}

/// Shared Obsidian Cinema single-line text input: recessed `#0A0C12` fill,
/// 8 px radius, 34 pt min height, 1 px `HAIRLINE_STRONG` resting stroke,
/// 1.5 px `FOCUS_RING` when focused or D-pad highlighted, 1.5 px `ALERT`
/// stroke when an error is present, and inline validation caption below.
#[allow(dead_code)]
pub(crate) fn form_text_input(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    value: &mut String,
    options: FormTextInputOptions<'_>,
    zone: Option<&mut FocusZone>,
) -> FormTextOutput {
    draw_form_text_input(ui, id_salt, value, options, false, None, zone)
}

/// Variant of [`form_text_input`] with a custom `TextEdit` layouter (for secret
/// masking in invite link fields while preserving shared Obsidian Cinema input
/// framing, focus rings, and validation geometry).
pub(crate) fn form_text_input_with_layouter<'a>(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    value: &mut String,
    options: FormTextInputOptions<'_>,
    layouter: &'a mut dyn FnMut(&Ui, &dyn egui::TextBuffer, f32) -> Arc<egui::Galley>,
    zone: Option<&mut FocusZone>,
) -> FormTextOutput {
    draw_form_text_input(ui, id_salt, value, options, false, Some(layouter), zone)
}

/// Shared Obsidian Cinema multiline text input (for GameShark hex codes and
/// multi-line notes) matching [`form_text_input`] styling and focus semantics.
#[allow(dead_code)]
pub(crate) fn form_multiline_input(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    value: &mut String,
    options: FormTextInputOptions<'_>,
    zone: Option<&mut FocusZone>,
) -> FormTextOutput {
    draw_form_text_input(ui, id_salt, value, options, true, None, zone)
}

#[allow(clippy::type_complexity)]
fn draw_form_text_input<'a>(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    value: &mut String,
    options: FormTextInputOptions<'_>,
    multiline: bool,
    layouter: Option<&'a mut dyn FnMut(&Ui, &dyn egui::TextBuffer, f32) -> Arc<egui::Galley>>,
    zone: Option<&mut FocusZone>,
) -> FormTextOutput {
    let enabled = options.enabled && ui.is_enabled();
    let input_id = form_text_input_id(ui, id_salt);
    let font_size = options
        .font_size
        .unwrap_or(if options.mono { 12.5 } else { 13.0 });
    let font = if options.mono {
        mono_medium(font_size)
    } else {
        ui_regular(font_size)
    };
    let outer_w = options
        .width
        .unwrap_or_else(|| ui.available_width())
        .max(60.0);
    let pad_x = if options.mono { 12.0 } else { 10.0 };
    let pad_y = 8.0;
    let inner_w = (outer_w - pad_x * 2.0).max(24.0);
    let min_inner_h = if multiline {
        (options.desired_rows.max(2) as f32) * (font_size + 4.0)
    } else {
        (FORM_INPUT_HEIGHT - pad_y * 2.0).max(18.0)
    };

    let mut out_response: Option<egui::Response> = None;
    let frame_resp = ui
        .vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let frame = egui::Frame::new()
                .fill(if enabled { INPUT_BG } else { SURFACE })
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(FORM_RADIUS_CONTROL))
                .inner_margin(egui::Margin::symmetric(pad_x as i8, pad_y as i8))
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(min_inner_h);
                    ui.add_enabled_ui(enabled, |ui| {
                        let mut edit = if multiline {
                            egui::TextEdit::multiline(value)
                                .desired_rows(options.desired_rows.max(2))
                        } else {
                            egui::TextEdit::singleline(value).password(options.password)
                        };
                        edit = edit
                            .id(input_id)
                            .frame(egui::Frame::NONE)
                            .margin(egui::Margin::ZERO)
                            .desired_width(inner_w)
                            .font(font.clone())
                            .text_color(if enabled { TEXT } else { TEXT_MUTED })
                            .interactive(enabled);
                        if let Some(layout_fn) = layouter {
                            edit = edit.layouter(layout_fn);
                        }
                        if !options.placeholder.is_empty() {
                            edit = edit.hint_text(
                                RichText::new(options.placeholder)
                                    .font(font.clone())
                                    .color(TEXT_MUTED),
                            );
                        }
                        if let Some(limit) = options.char_limit {
                            edit = edit.char_limit(limit);
                        }
                        let resp = if multiline {
                            ui.add(edit)
                        } else {
                            ui.allocate_ui_with_layout(
                                Vec2::new(inner_w, min_inner_h),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| ui.add(edit),
                            )
                            .inner
                        };
                        out_response = Some(resp);
                    });
                });

            let frame_rect = frame.response.rect;
            let text_resp = out_response.expect("TextEdit always renders inside frame");
            if text_resp.gained_focus() {
                text_resp.scroll_to_me(None);
            }

            // Clicking anywhere inside the unoccluded padded frame focuses the inner TextEdit.
            if enabled
                && !text_resp.has_focus()
                && ui.rect_contains_pointer(frame_rect)
                && ui.input(|i| i.pointer.primary_clicked())
            {
                text_resp.request_focus();
            }

            let is_focused = enabled && (text_resp.has_focus() || options.dpad_focused);
            let border_stroke = if options.error.is_some() {
                Stroke::new(1.5, ALERT)
            } else if is_focused {
                focus_ring_stroke(current_ui_scale_mode(ui.ctx()))
            } else if enabled {
                Stroke::new(1.0, HAIRLINE_STRONG)
            } else {
                Stroke::new(1.0, HAIRLINE)
            };
            ui.painter().rect_stroke(
                frame_rect,
                CornerRadius::same(FORM_RADIUS_CONTROL),
                border_stroke,
                StrokeKind::Inside,
            );
            // Keep focus visible even when an error stroke owns the frame border.
            if is_focused && options.error.is_some() {
                paint_focus_ring_rect(ui, frame_rect, FORM_RADIUS_CONTROL);
            }

            if let Some(z) = zone {
                z.register_text_edit_with_rect(text_resp.id, enabled, frame_rect);
            }

            if let Some(err) = options.error {
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(err)
                            .font(font_caption())
                            .color(ALERT),
                    )
                    .wrap(),
                );
            } else if options.reserve_error_line {
                ui.add_space(4.0);
                let _ = ui.allocate_exact_size(Vec2::new(outer_w, 15.0), Sense::hover());
            }

            let changed = text_resp.changed();
            let submitted = !multiline
                && text_resp.lost_focus()
                && ui.input(|i| i.key_pressed(egui::Key::Enter));

            FormTextOutput {
                response: text_resp,
                frame_rect,
                changed,
                submitted,
            }
        })
        .inner;

    frame_resp
}

/// Configuration for [`form_slider_row`] and [`form_slider_row_with_action`].
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct FormSliderOptions<'a> {
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub enabled: bool,
    /// Fixed width reserved for the right-aligned mono readout (defaults to 48 pt).
    pub readout_width: f32,
    /// Optional explicit readout text; defaults to `format!("{}%", value.round() as i32)`.
    pub readout: Option<&'a str>,
}

impl Default for FormSliderOptions<'_> {
    fn default() -> Self {
        Self {
            min: 0.0,
            max: 100.0,
            step: 1.0,
            enabled: true,
            readout_width: 48.0,
            readout: None,
        }
    }
}

#[allow(dead_code)]
impl<'a> FormSliderOptions<'a> {
    pub const fn range(min: f32, max: f32) -> Self {
        Self {
            min,
            max,
            step: 1.0,
            enabled: true,
            readout_width: 48.0,
            readout: None,
        }
    }

    pub const fn with_step(mut self, step: f32) -> Self {
        self.step = step;
        self
    }

    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub const fn with_readout_width(mut self, width: f32) -> Self {
        self.readout_width = width;
        self
    }

    pub const fn with_readout(mut self, readout: Option<&'a str>) -> Self {
        self.readout = readout;
        self
    }
}

/// Output of [`form_slider_row`] and [`form_slider_row_with_action`].
#[allow(dead_code)]
pub(crate) struct FormSliderOutput {
    pub response: egui::Response,
    /// True whenever `*value` changed on this frame (drag preview, click, or key step).
    pub changed: bool,
    /// True when an adjustment completed (drag release, click, or key step).
    pub commit: bool,
}

/// Shared Obsidian Cinema slider row: label on the left, fixed-width mono
/// readout on the right, custom-painted `CTA_BG` active fill track, crisp
/// circular handle, radius-matched focus ring, Left/Right stepping, and
/// drag-preview vs commit signaling.
#[allow(dead_code)]
pub(crate) fn form_slider_row(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    label: &str,
    value: &mut f32,
    options: FormSliderOptions<'_>,
    zone: Option<&mut FocusZone>,
) -> FormSliderOutput {
    form_slider_row_with_action(ui, id_salt, label, value, options, zone, |_, _| ()).0
}

/// Variant of [`form_slider_row`] that places a caller-supplied trailing action
/// (such as a Mute button) inline to the right of the fixed-width mono readout,
/// threading `zone` through so callers can register the action in the same
/// [`FocusZone`] without overlapping mutable borrows.
#[allow(dead_code)]
pub(crate) fn form_slider_row_with_action<R>(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    label: &str,
    value: &mut f32,
    options: FormSliderOptions<'_>,
    mut zone: Option<&mut FocusZone>,
    trailing_action: impl FnOnce(&mut Ui, Option<&mut FocusZone>) -> R,
) -> (FormSliderOutput, R) {
    let enabled = options.enabled && ui.is_enabled();
    let min = options.min.min(options.max);
    let max = options.max.max(options.min);
    let span = (max - min).max(f32::EPSILON);
    let step = if options.step > 0.0 {
        options.step
    } else {
        1.0
    };
    let snap = |raw: f32| -> f32 {
        let steps = ((raw - min) / step).round();
        (min + steps * step).clamp(min, max)
    };
    *value = value.clamp(min, max);

    let mut action_result: Option<R> = None;
    let output = ui
        .push_id(("fn64-form-slider", id_salt), |ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let row_w = ui.available_width().max(120.0);

                // Header row: label left, fixed-width mono readout + optional action right.
                ui.horizontal(|ui| {
                    ui.set_width(row_w);
                    let label_color = if enabled { TEXT } else { TEXT_MUTED };
                    let readout_text = options
                        .readout
                        .map_or_else(|| format!("{}%", value.round() as i32), str::to_owned);
                    let readout_w = options.readout_width.max(32.0);
                    let label_max_w = (row_w - readout_w - 64.0).max(48.0);
                    let label_galley = layout_single_line_truncated(
                        ui.painter(),
                        label,
                        ui_medium(12.5),
                        label_color,
                        label_max_w,
                    );
                    let (label_rect, _) = ui.allocate_exact_size(
                        Vec2::new(label_galley.size().x, label_galley.size().y.max(20.0)),
                        Sense::hover(),
                    );
                    ui.painter().galley(
                        Pos2::new(
                            label_rect.left(),
                            label_rect.center().y - label_galley.size().y * 0.5,
                        ),
                        label_galley,
                        label_color,
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        action_result = Some(trailing_action(ui, zone.as_deref_mut()));
                        let (readout_rect, _) =
                            ui.allocate_exact_size(Vec2::new(readout_w, 20.0), Sense::hover());
                        let readout_galley = layout_single_line_truncated(
                            ui.painter(),
                            &readout_text,
                            mono_medium(12.0),
                            if enabled { TEXT_SECONDARY } else { TEXT_MUTED },
                            readout_w,
                        );
                        ui.painter().galley(
                            Pos2::new(
                                readout_rect.right() - readout_galley.size().x,
                                readout_rect.center().y - readout_galley.size().y * 0.5,
                            ),
                            readout_galley,
                            if enabled { TEXT_SECONDARY } else { TEXT_MUTED },
                        );
                    });
                });

                // Interactive slider track.
                let track_sense = if enabled {
                    Sense::CLICK | Sense::DRAG | Sense::FOCUSABLE
                } else {
                    Sense::hover()
                };
                let (track_rect, response) =
                    ui.allocate_exact_size(Vec2::new(row_w, 24.0), track_sense);
                if response.gained_focus() {
                    response.scroll_to_me(None);
                }
                if let Some(z) = zone {
                    z.register_enabled_with_rect(response.id, enabled, track_rect);
                }

                let handle_r = 7.0;
                let usable_left = track_rect.left() + handle_r;
                let usable_right = (track_rect.right() - handle_r).max(usable_left + 1.0);
                let usable_w = (usable_right - usable_left).max(1.0);

                let mut changed = false;
                let mut commit = false;

                if enabled {
                    if response.dragged() || response.clicked() || response.is_pointer_button_down_on() {
                        if let Some(pos) = response.interact_pointer_pos() {
                            let t = ((pos.x - usable_left) / usable_w).clamp(0.0, 1.0);
                            let next = snap(min + t * span);
                            if (next - *value).abs() > f32::EPSILON {
                                *value = next;
                                changed = true;
                            }
                        }
                    }
                    if response.drag_stopped() || (response.clicked() && !response.dragged()) {
                        commit = true;
                    }
                    if response.has_focus() {
                        ui.memory_mut(|m| {
                            m.set_focus_lock_filter(
                                response.id,
                                egui::EventFilter {
                                    horizontal_arrows: true,
                                    ..Default::default()
                                },
                            );
                        });
                        let key_target = ui.input(|i| {
                            if i.key_pressed(egui::Key::ArrowRight) {
                                Some(snap(*value + step))
                            } else if i.key_pressed(egui::Key::ArrowLeft) {
                                Some(snap(*value - step))
                            } else if i.key_pressed(egui::Key::Home) {
                                Some(min)
                            } else if i.key_pressed(egui::Key::End) {
                                Some(max)
                            } else {
                                None
                            }
                        });
                        if let Some(next) = key_target {
                            if (next - *value).abs() > f32::EPSILON {
                                *value = next;
                                changed = true;
                                commit = true;
                            }
                        }
                    }
                }

                // Paint 4 px rounded track, CTA_BG active fill, crisp handle, and focus ring.
                let t = ((*value - min) / span).clamp(0.0, 1.0);
                let handle_x = usable_left + t * usable_w;
                let bar_y = track_rect.center().y;
                let bg_bar = Rect::from_min_max(
                    Pos2::new(usable_left, bar_y - 2.0),
                    Pos2::new(usable_right, bar_y + 2.0),
                );
                ui.painter()
                    .rect_filled(bg_bar, CornerRadius::same(2), RAISED);

                let active_fill = if enabled { CTA_BG } else { TEXT_MUTED };
                let fill_bar = Rect::from_min_max(
                    Pos2::new(usable_left, bar_y - 2.0),
                    Pos2::new(handle_x, bar_y + 2.0),
                );
                if fill_bar.width() > 0.5 {
                    ui.painter()
                        .rect_filled(fill_bar, CornerRadius::same(2), active_fill);
                }

                let handle_color = if !enabled {
                    TEXT_MUTED
                } else if response.hovered() || response.dragged() || response.has_focus() {
                    Color32::WHITE
                } else {
                    CTA_BG
                };
                ui.painter().circle(
                    Pos2::new(handle_x, bar_y),
                    handle_r,
                    handle_color,
                    Stroke::new(1.5, CANVAS),
                );

                paint_focus_ring_with_radius(ui, &response, 6);
                response.widget_info(|| {
                    egui::WidgetInfo::slider(enabled, f64::from(*value), label)
                });

                FormSliderOutput {
                    response,
                    changed,
                    commit,
                }
            })
            .inner
        })
        .inner;

    (output, action_result.expect("trailing action always executes"))
}

/// Shared Obsidian Cinema select dropdown: full-width `RAIL_CARD_BG` trigger
/// with `HAIRLINE_STRONG` border, 8 px radius, right-aligned `ChevronDown`,
/// outer focus ring, and styled popup option list.
#[allow(dead_code)]
pub(crate) fn form_select_row<T: Copy + PartialEq>(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    current: T,
    choices: &[(T, &str)],
    enabled: bool,
    zone: Option<&mut FocusZone>,
) -> Option<T> {
    form_select_row_state(ui, id_salt, current, choices, enabled, zone).0
}

/// Variant of [`form_select_row`] that also reports whether the option popup
/// is currently open so callers (e.g. microphone device pickers) can refresh
/// dynamic lists on open.
pub(crate) fn form_select_row_state<T: Copy + PartialEq>(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    current: T,
    choices: &[(T, &str)],
    enabled: bool,
    zone: Option<&mut FocusZone>,
) -> (Option<T>, bool) {
    let enabled = enabled && ui.is_enabled();
    let selected_label = choices
        .iter()
        .find(|&&(v, _)| v == current)
        .map_or("", |&(_, label)| label);
    let mut picked = None;
    let mut popup_open = false;

    ui.push_id(("fn64-form-select", id_salt), |ui| {
        let width = ui.available_width().max(80.0);
        let sense = if enabled {
            Sense::CLICK | Sense::FOCUSABLE
        } else {
            Sense::hover()
        };
        let (rect, response) =
            ui.allocate_exact_size(Vec2::new(width, FORM_INPUT_HEIGHT), sense);
        if response.gained_focus() {
            response.scroll_to_me(None);
        }
        if let Some(z) = zone {
            z.register_enabled_with_rect(response.id, enabled, rect);
        }

        let popup_id = egui::Popup::default_response_id(&response);
        let toggle_open = enabled && activated_by_click_or_key(ui, &response);
        let is_open = egui::Popup::is_id_open(ui.ctx(), popup_id);

        let fill = if !enabled {
            SURFACE
        } else if response.hovered() || response.has_focus() || is_open {
            RAIL_CARD_HOVER
        } else {
            RAIL_CARD_BG
        };
        let stroke = if enabled {
            Stroke::new(1.0, HAIRLINE_STRONG)
        } else {
            Stroke::new(1.0, HAIRLINE)
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(FORM_RADIUS_CONTROL),
            fill,
            stroke,
            StrokeKind::Inside,
        );
        paint_focus_ring_with_radius(ui, &response, FORM_RADIUS_CONTROL);

        let text_color = if enabled { TEXT } else { TEXT_MUTED };
        let label_galley = layout_single_line_truncated(
            ui.painter(),
            selected_label,
            ui_medium(12.5),
            text_color,
            (rect.width() - 38.0).max(16.0),
        );
        ui.painter().galley(
            Pos2::new(
                rect.left() + 12.0,
                rect.center().y - label_galley.size().y * 0.5,
            ),
            label_galley,
            text_color,
        );

        let chev_rect = Rect::from_center_size(
            Pos2::new(rect.right() - 14.0, rect.center().y),
            Vec2::splat(11.0),
        );
        paint_icon(
            ui.painter(),
            chev_rect,
            Icon::ChevronDown,
            if enabled { TEXT_SECONDARY } else { TEXT_MUTED },
        );

        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, enabled, selected_label)
        });

        if enabled {
            egui::Popup::menu(&response)
                .id(popup_id)
                .open_memory(toggle_open.then_some(egui::SetOpenCommand::Toggle))
                .show(|ui| {
                    popup_open = true;
                    ui.set_min_width((width - 8.0).max(120.0));
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for &(value, label) in choices {
                        let active = value == current;
                        let row_w = ui.available_width().max(100.0);
                        let (opt_rect, opt_resp) = ui.allocate_exact_size(
                            Vec2::new(row_w, 30.0),
                            Sense::CLICK | Sense::FOCUSABLE,
                        );
                        // Visual rule: fill = selected, white ring = focus.
                        let opt_fill = if opt_resp.hovered() || opt_resp.has_focus() {
                            RAIL_CARD_HOVER
                        } else if active {
                            SELECTED_ROW_FILL
                        } else {
                            Color32::TRANSPARENT
                        };
                        ui.painter().rect_filled(
                            opt_rect,
                            CornerRadius::same(RADIUS_SM),
                            opt_fill,
                        );
                        paint_focus_ring_with_radius(ui, &opt_resp, RADIUS_SM);
                        let opt_color = if active { TEXT } else { TEXT_SECONDARY };
                        let opt_galley = layout_single_line_truncated(
                            ui.painter(),
                            label,
                            if active {
                                ui_semibold(12.5)
                            } else {
                                ui_medium(12.5)
                            },
                            opt_color,
                            (opt_rect.width() - 32.0).max(16.0),
                        );
                        ui.painter().galley(
                            Pos2::new(
                                opt_rect.left() + 10.0,
                                opt_rect.center().y - opt_galley.size().y * 0.5,
                            ),
                            opt_galley,
                            opt_color,
                        );
                        if active {
                            let check_rect = Rect::from_center_size(
                                Pos2::new(opt_rect.right() - 12.0, opt_rect.center().y),
                                Vec2::splat(11.0),
                            );
                            paint_icon(ui.painter(), check_rect, Icon::Check, READY);
                        }
                        if activated_by_click_or_key(ui, &opt_resp) {
                            if !active {
                                picked = Some(value);
                            }
                            ui.close();
                        }
                    }
                });
        }
    });

    (picked, popup_open)
}

/// Output of [`form_disclosure`].
#[allow(dead_code)]
pub(crate) struct FormDisclosureOutput<R> {
    pub open: bool,
    pub header_response: egui::Response,
    pub body: Option<R>,
}

/// Shared Obsidian Cinema collapsible disclosure card replacing raw
/// `egui::CollapsingHeader` triangles with a full-row focusable trigger using
/// `Icon::ChevronRight` / `Icon::ChevronDown`. Threads `zone` into `body` so
/// inner controls can register into the same [`FocusZone`] without borrow
/// conflicts.
#[allow(dead_code)]
pub(crate) fn form_disclosure<R>(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    title: &str,
    summary: Option<&str>,
    default_open: bool,
    mut zone: Option<&mut FocusZone>,
    body: impl FnOnce(&mut Ui, Option<&mut FocusZone>) -> R,
) -> FormDisclosureOutput<R> {
    let enabled = ui.is_enabled();
    let state_id = ui.make_persistent_id(("fn64-form-disclosure", id_salt));
    let mut open = ui
        .ctx()
        .data_mut(|d| d.get_temp::<bool>(state_id).unwrap_or(default_open));

    let mut header_response: Option<egui::Response> = None;
    let mut body_out: Option<R> = None;

    egui::Frame::new()
        .fill(RAIL_CARD_BG)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(FORM_RADIUS_CONTROL))
        .inner_margin(egui::Margin::same(0))
        .show(ui, |ui| {
            let full_w = ui.available_width().max(120.0);
            ui.set_width(full_w);
            ui.spacing_mut().item_spacing.y = 0.0;

            let hdr_sense = if enabled {
                Sense::CLICK | Sense::FOCUSABLE
            } else {
                Sense::hover()
            };
            let (hdr_rect, resp) =
                ui.allocate_exact_size(Vec2::new(full_w, FORM_MENU_ROW_HEIGHT), hdr_sense);
            if resp.gained_focus()
                || (resp.has_focus() && !ui.clip_rect().contains_rect(hdr_rect))
            {
                resp.scroll_to_me(Some(egui::Align::Center));
            }
            if let Some(z) = &mut zone {
                z.register_enabled_with_rect(resp.id, enabled, hdr_rect);
            }
            if enabled && (resp.hovered() || resp.has_focus()) {
                ui.painter().rect_filled(
                    hdr_rect,
                    CornerRadius::same(FORM_RADIUS_CONTROL),
                    RAIL_CARD_HOVER,
                );
            }
            paint_focus_ring_with_radius(ui, &resp, FORM_RADIUS_CONTROL);

            let chev_rect = Rect::from_center_size(
                Pos2::new(hdr_rect.left() + 14.0, hdr_rect.center().y),
                Vec2::splat(11.0),
            );
            paint_icon(
                ui.painter(),
                chev_rect,
                if open {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                },
                if enabled { TEXT_SECONDARY } else { TEXT_MUTED },
            );

            let title_x = chev_rect.right() + 8.0;
            let right_pad = 12.0;
            let mut title_right_limit = hdr_rect.right() - right_pad;

            if let Some(sum) = summary {
                let sum_max_w = ((hdr_rect.width() - (title_x - hdr_rect.left()) - right_pad) * 0.42)
                    .max(24.0);
                let sum_galley = layout_single_line_truncated(
                    ui.painter(),
                    sum,
                    font_caption_mono(),
                    TEXT_MUTED,
                    sum_max_w,
                );
                let sum_x = hdr_rect.right() - right_pad - sum_galley.size().x;
                ui.painter().galley(
                    Pos2::new(sum_x, hdr_rect.center().y - sum_galley.size().y * 0.5),
                    sum_galley,
                    TEXT_MUTED,
                );
                title_right_limit = (sum_x - 10.0).max(title_x + 16.0);
            }

            let title_color = if !enabled {
                TEXT_MUTED
            } else if open || resp.hovered() || resp.has_focus() {
                TEXT
            } else {
                TEXT_SECONDARY
            };
            let title_galley = layout_single_line_truncated(
                ui.painter(),
                title,
                ui_medium(12.5),
                title_color,
                (title_right_limit - title_x).max(16.0),
            );
            ui.painter().galley(
                Pos2::new(title_x, hdr_rect.center().y - title_galley.size().y * 0.5),
                title_galley,
                title_color,
            );

            resp.widget_info(|| {
                egui::WidgetInfo::selected(egui::WidgetType::Button, enabled, open, title)
            });

            if enabled && activated_by_click_or_key(ui, &resp) {
                open = !open;
                ui.ctx().data_mut(|d| d.insert_temp(state_id, open));
            }
            header_response = Some(resp);

            if open {
                hline(ui, hdr_rect, hdr_rect.bottom());
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(12, 10))
                    .show(ui, |ui| {
                        ui.set_width((full_w - 24.0).max(60.0));
                        body_out = Some(body(ui, zone));
                    });
            }
        });

    FormDisclosureOutput {
        open,
        header_response: header_response.expect("disclosure header always renders"),
        body: body_out,
    }
}

/// Configuration for [`form_menu_row`].
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct FormMenuRowOptions<'a> {
    /// Optional right-aligned muted hint or value string (e.g. "Host Room").
    pub hint: Option<&'a str>,
    /// Optional color override for the right-aligned hint (defaults to `TEXT_MUTED`).
    pub hint_color: Option<Color32>,
    /// Optional 6 px semantic status dot shown next to the hint.
    pub dot: Option<Color32>,
    /// Show a right-aligned `ChevronRight` icon.
    pub chevron: bool,
    /// Optional leading vector icon.
    pub icon: Option<Icon>,
    pub enabled: bool,
    /// Row height in logical points (defaults to `FORM_MENU_ROW_HEIGHT` = 34 pt).
    pub height: f32,
    /// Optional resting fill (defaults to transparent).
    pub fill: Option<Color32>,
    /// Optional resting border stroke (defaults to `Stroke::NONE`).
    pub stroke: Option<Stroke>,
}

impl Default for FormMenuRowOptions<'_> {
    fn default() -> Self {
        Self {
            hint: None,
            hint_color: None,
            dot: None,
            chevron: false,
            icon: None,
            enabled: true,
            height: FORM_MENU_ROW_HEIGHT,
            fill: None,
            stroke: None,
        }
    }
}

#[allow(dead_code)]
impl<'a> FormMenuRowOptions<'a> {
    pub const fn with_hint(mut self, hint: Option<&'a str>) -> Self {
        self.hint = hint;
        self
    }

    pub const fn with_hint_color(mut self, color: Option<Color32>) -> Self {
        self.hint_color = color;
        self
    }

    pub const fn with_dot(mut self, dot: Option<Color32>) -> Self {
        self.dot = dot;
        self
    }

    pub const fn with_chevron(mut self, chevron: bool) -> Self {
        self.chevron = chevron;
        self
    }

    pub const fn with_icon(mut self, icon: Option<Icon>) -> Self {
        self.icon = icon;
        self
    }

    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub const fn with_height(mut self, height: f32) -> Self {
        self.height = height;
        self
    }

    pub const fn with_fill(mut self, fill: Option<Color32>) -> Self {
        self.fill = fill;
        self
    }

    pub const fn with_stroke(mut self, stroke: Option<Stroke>) -> Self {
        self.stroke = stroke;
        self
    }
}

/// Output of [`form_menu_row`].
#[allow(dead_code)]
pub(crate) struct FormMenuRowOutput {
    pub activated: bool,
    pub response: egui::Response,
}

/// Shared Obsidian Cinema full-width menu row (34 pt default, transparent at
/// rest -> `RAIL_CARD_HOVER` on hover/focus, 8 px radius).
///
/// Strictly truncates both left label and optional right-side hint via
/// `LayoutJob` with a guaranteed 12 pt gutter so labels and right-side tags
/// never overlap even at 280 pt rail width.
#[allow(dead_code)]
pub(crate) fn form_menu_row(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    label: &str,
    options: FormMenuRowOptions<'_>,
    zone: Option<&mut FocusZone>,
) -> FormMenuRowOutput {
    let enabled = options.enabled && ui.is_enabled();
    let row_w = ui.available_width().max(100.0);
    let row_h = options.height.max(FORM_MENU_ROW_HEIGHT);
    let sense = if enabled {
        Sense::CLICK | Sense::FOCUSABLE
    } else {
        Sense::hover()
    };

    let (rect, response) = ui
        .push_id(("fn64-form-menu-row", id_salt), |ui| {
            ui.allocate_exact_size(Vec2::new(row_w, row_h), sense)
        })
        .inner;

    scroll_focused_into_view(ui, &response, rect);
    if let Some(z) = zone {
        z.register_enabled_with_rect(response.id, enabled, rect);
    }

    let fill = if enabled && (response.hovered() || response.has_focus()) {
        RAIL_CARD_HOVER
    } else {
        options.fill.unwrap_or(Color32::TRANSPARENT)
    };
    let stroke = if enabled && response.hovered() && options.stroke.is_some() {
        Stroke::new(1.0, HAIRLINE_STRONG)
    } else {
        options.stroke.unwrap_or(Stroke::NONE)
    };
    if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
        ui.painter().rect(
            rect,
            CornerRadius::same(FORM_RADIUS_CONTROL),
            fill,
            stroke,
            StrokeKind::Inside,
        );
    }
    paint_focus_ring_with_radius(ui, &response, FORM_RADIUS_CONTROL);

    let pad_x = 10.0;
    let mut left_x = rect.left() + pad_x;
    if let Some(icon) = options.icon {
        let icon_rect = Rect::from_center_size(
            Pos2::new(left_x + 7.0, rect.center().y),
            Vec2::splat(13.0),
        );
        paint_icon(
            ui.painter(),
            icon_rect,
            icon,
            if enabled { TEXT_SECONDARY } else { TEXT_MUTED },
        );
        left_x = icon_rect.right() + 8.0;
    }

    let mut right_cursor = rect.right() - pad_x;
    if options.chevron {
        let chev_rect = Rect::from_center_size(
            Pos2::new(right_cursor - 5.5, rect.center().y),
            Vec2::splat(11.0),
        );
        paint_icon(ui.painter(), chev_rect, Icon::ChevronRight, TEXT_MUTED);
        right_cursor = chev_rect.left() - 6.0;
    }

    let inner_span = (right_cursor - left_x).max(24.0);
    let gutter = 12.0;
    let mut label_right_limit = right_cursor;

    if let Some(hint) = options.hint {
        let dot_reserve = if options.dot.is_some() { 11.0 } else { 0.0 };
        let hint_max_w = ((inner_span - dot_reserve - gutter) * 0.42).max(20.0);
        let hint_color = if enabled {
            options.hint_color.unwrap_or(TEXT_MUTED)
        } else {
            TEXT_MUTED
        };
        let hint_galley = layout_single_line_truncated(
            ui.painter(),
            hint,
            ui_regular(12.0),
            hint_color,
            hint_max_w,
        );
        let hint_x = right_cursor - hint_galley.size().x;
        let hint_clip = Rect::from_min_max(
            Pos2::new(hint_x, rect.top()),
            Pos2::new(right_cursor, rect.bottom()),
        )
        .intersect(ui.clip_rect());
        ui.painter().with_clip_rect(hint_clip).galley(
            Pos2::new(hint_x, rect.center().y - hint_galley.size().y * 0.5),
            hint_galley,
            hint_color,
        );
        let mut right_block_left = hint_x;
        if let Some(dot_color) = options.dot {
            let dot_cx = hint_x - 7.5;
            ui.painter()
                .circle_filled(Pos2::new(dot_cx, rect.center().y), 3.0, dot_color);
            right_block_left = dot_cx - 3.5;
        }
        label_right_limit = (right_block_left - gutter).max(left_x + 12.0);
    } else if let Some(dot_color) = options.dot {
        let dot_cx = right_cursor - 3.5;
        ui.painter()
            .circle_filled(Pos2::new(dot_cx, rect.center().y), 3.0, dot_color);
        label_right_limit = (dot_cx - 3.5 - gutter).max(left_x + 12.0);
    }

    let label_max_w = (label_right_limit - left_x).max(12.0);
    let label_color = if enabled { TEXT } else { TEXT_MUTED };
    let label_galley = layout_single_line_truncated(
        ui.painter(),
        label,
        ui_medium(13.0),
        label_color,
        label_max_w,
    );
    let label_clip = Rect::from_min_max(
        Pos2::new(left_x, rect.top()),
        Pos2::new(label_right_limit, rect.bottom()),
    )
    .intersect(ui.clip_rect());
    ui.painter().with_clip_rect(label_clip).galley(
        Pos2::new(left_x, rect.center().y - label_galley.size().y * 0.5),
        label_galley,
        label_color,
    );

    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
    let activated = activated_by_click_or_key(ui, &response);
    FormMenuRowOutput {
        activated,
        response,
    }
}

/// Shared one-way toggle row: delegates to [`form_toggle_row`].
#[cfg(test)]
pub(super) fn toggle_row(
    ui: &mut Ui,
    label: &str,
    subtitle: Option<&str>,
    checked: bool,
    enabled: bool,
) -> Option<bool> {
    form_toggle_row(
        ui,
        label,
        label,
        checked,
        FormToggleOptions::default()
            .with_subtitle(subtitle)
            .with_enabled(enabled),
        None,
    )
}

#[cfg(test)]
mod primitive_tests {
    use super::*;
    use crate::couch::focus::{FocusDirection, FocusGraph, FocusZone, FocusZoneId};

    #[test]
    fn shared_buttons_paint_an_outer_ring_only_for_the_focused_control() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut graph = FocusGraph::new();
        for focus in [None, Some(0), Some(1)] {
            if focus.is_some() {
                let id = if focus == Some(0) {
                    graph.ensure_valid_focus()
                } else {
                    graph.navigate(FocusDirection::Next)
                }
                .unwrap();
                assert!(graph.is_focused_visible(id));
                graph.sync_egui_focus(&ctx);
            }
            let mut zone = FocusZone::new(FocusZoneId::QUICK_ROOT);
            let mut rects = Vec::new();
            let mut output = ctx.run_ui(Default::default(), |ui| {
                ui.set_clip_rect(ui.available_rect_before_wrap());
                ui.add_space(8.0);
                for response in [primary_button(ui, "Play"), secondary_button(ui, "Cancel")] {
                    zone.register(response.id);
                    rects.push(response.rect);
                }
            });
            output.textures_delta.clear();
            graph.register_zone(zone);
            for (index, rect) in rects.iter().enumerate() {
                let ring = output.shapes.iter().find(|s| {
                    matches!(&s.shape,
                    egui::Shape::Rect(r) if r.rect == rect.expand(2.0)
                        && r.stroke == Stroke::new(1.5, FOCUS_RING)
                        && r.stroke_kind == StrokeKind::Outside)
                });
                assert_eq!(
                    ring.is_some(),
                    focus == Some(index),
                    "button {index}, focus {focus:?}"
                );
                if let Some(ring) = ring {
                    assert!(ring.clip_rect.contains_rect(rect.expand(3.5)));
                }
            }
        }
    }

    #[test]
    fn toggle_row_emits_new_value_on_click_and_ignores_when_disabled() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        let mut toggle_rect = Rect::NOTHING;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let start = ui.cursor().min;
                let _ = toggle_row(ui, "Auto-Save", None, false, true);
                let end = ui.cursor().min;
                toggle_rect = Rect::from_min_max(start, Pos2::new(ui.max_rect().right(), end.y));
            });
        });
        out.textures_delta.clear();
        // Click near the right edge where the pill switch sits.
        let click_pos = Pos2::new(toggle_rect.right() - 24.0, toggle_rect.center().y);
        let click_input = |pressed| egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };

        let mut out = ctx.run_ui(click_input(true), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = toggle_row(ui, "Auto-Save", None, false, true);
            });
        });
        out.textures_delta.clear();
        let mut enabled_emit = None;
        let mut out = ctx.run_ui(click_input(false), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                enabled_emit = toggle_row(ui, "Auto-Save", None, false, true);
            });
        });
        out.textures_delta.clear();
        assert_eq!(enabled_emit, Some(true));

        let mut out = ctx.run_ui(click_input(true), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = toggle_row(ui, "Auto-Save", None, false, false);
            });
        });
        out.textures_delta.clear();
        let mut disabled_emit = None;
        let mut out = ctx.run_ui(click_input(false), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                disabled_emit = toggle_row(ui, "Auto-Save", None, false, false);
            });
        });
        out.textures_delta.clear();
        assert_eq!(disabled_emit, None);
    }

    fn rail_280_screen() -> Rect {
        // CentralPanel applies an 8 pt horizontal margin on each side -> 280 pt inner width.
        Rect::from_min_size(Pos2::ZERO, Vec2::new(296.0, 720.0))
    }

    fn rail_280_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(rail_280_screen()),
            ..Default::default()
        }
    }

    fn rail_280_pointer_click(pos: Pos2, pressed: bool) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(rail_280_screen()),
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

    fn rail_280_key_press(key: egui::Key) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(rail_280_screen()),
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        }
    }

    fn pointer_click_events(pos: Pos2, pressed: bool) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 720.0))),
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

    fn find_focus_ring_radius(shapes: &[egui::epaint::ClippedShape], target: Rect) -> Option<u8> {
        let want = target.expand(2.0);
        shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Rect(r)
                if r.rect == want
                    && r.stroke == Stroke::new(1.5, FOCUS_RING)
                    && r.stroke_kind == StrokeKind::Outside =>
            {
                Some(r.corner_radius.nw)
            }
            _ => None,
        })
    }

    #[test]
    fn focus_ring_with_radius_tracks_corner_radius_and_clamps_circles() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let stepper = Rect::from_min_size(Pos2::new(10.0, 10.0), Vec2::new(32.0, 32.0));
        let input = Rect::from_min_size(Pos2::new(60.0, 10.0), Vec2::new(160.0, 34.0));
        let avatar = Rect::from_min_size(Pos2::new(240.0, 10.0), Vec2::new(36.0, 36.0));
        let pill = Rect::from_min_size(Pos2::new(300.0, 10.0), Vec2::new(120.0, 36.0));

        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                paint_focus_ring_rect(ui, stepper, 6);
                paint_focus_ring_rect(ui, input, FORM_RADIUS_CONTROL);
                paint_focus_ring_rect(ui, avatar, 18);
                paint_focus_ring_rect(ui, pill, 24);
            });
        });
        out.textures_delta.clear();

        assert_eq!(find_focus_ring_radius(&out.shapes, stepper), Some(8));
        assert_eq!(find_focus_ring_radius(&out.shapes, input), Some(10));
        assert_eq!(find_focus_ring_radius(&out.shapes, avatar), Some(20));
        // Expanded 36 pt pill has height 40 pt -> clamped to half-height (20).
        assert_eq!(find_focus_ring_radius(&out.shapes, pill), Some(20));
    }

    #[test]
    fn form_segmented_fullwidth_and_inline_support_click_keyboard_and_disabled() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let choices = [(0u8, "4:3"), (1u8, "16:9"), (2u8, "21:9")];

        let mut zone = FocusZone::new(FocusZoneId::ENHANCEMENTS);
        let mut panel_rect = Rect::NOTHING;
        let mut out = ctx.run_ui(rail_280_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert!((ui.available_width() - 280.0).abs() < 0.5);
                panel_rect = ui.available_rect_before_wrap();
                let _ = form_segmented(
                    ui,
                    "aspect-fw",
                    0u8,
                    &choices,
                    FormSegmentedOptions::full_width(),
                    Some(&mut zone),
                );
                let _ = form_segmented(
                    ui,
                    "aspect-inline",
                    1u8,
                    &choices,
                    FormSegmentedOptions::inline(),
                    None,
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let _ = form_segmented(
                        ui,
                        "aspect-inline-rtl",
                        2u8,
                        &choices,
                        FormSegmentedOptions::inline(),
                        None,
                    );
                });
            });
        });
        out.textures_delta.clear();
        assert_eq!(zone.len(), 3);
        let seg1_id = zone.controls()[1].id;
        let seg1_rect = zone.control_rect(seg1_id).expect("segment rect registered");
        assert!((seg1_rect.height() - 30.0).abs() < 0.5);

        // Verify all recessed tracks fit strictly within the 280 pt rail width (zero 2 pt overflow).
        let tracks: Vec<Rect> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Rect(r)
                    if r.fill == RAIL_CARD_BG
                        && r.corner_radius == CornerRadius::same(FORM_RADIUS_TRACK) =>
                {
                    Some(r.rect)
                }
                _ => None,
            })
            .collect();
        assert_eq!(tracks.len(), 3, "expected FullWidth, Inline, and RTL Inline tracks");
        for (idx, tr) in tracks.iter().enumerate() {
            assert!(
                tr.width() <= 280.0 + 0.05 && tr.right() <= panel_rect.right() + 0.05,
                "segmented track {idx} rect {:?} overflowed 280 pt panel {:?}",
                tr,
                panel_rect
            );
        }
        let has_active_pill = out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Rect(r)
                if r.fill == CTA_BG && r.corner_radius == CornerRadius::same(FORM_RADIUS_PILL))
        });
        assert!(has_active_pill, "segmented control should paint CTA_BG active pill");

        // Click second segment ("16:9") and verify selection.
        let click_pos = seg1_rect.center();
        let mut out = ctx.run_ui(rail_280_pointer_click(click_pos, true), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = form_segmented(
                    ui,
                    "aspect-fw",
                    0u8,
                    &choices,
                    FormSegmentedOptions::full_width(),
                    None,
                );
            });
        });
        out.textures_delta.clear();
        let mut picked = None;
        let mut out = ctx.run_ui(rail_280_pointer_click(click_pos, false), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                picked = form_segmented(
                    ui,
                    "aspect-fw",
                    0u8,
                    &choices,
                    FormSegmentedOptions::full_width(),
                    None,
                );
            });
        });
        out.textures_delta.clear();
        assert_eq!(picked, Some(1u8));

        // Keyboard Space activation on focused segment + radius-matched outer focus ring.
        ctx.memory_mut(|m| m.request_focus(seg1_id));
        let mut kb_picked = None;
        let mut out = ctx.run_ui(rail_280_key_press(egui::Key::Space), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                kb_picked = form_segmented(
                    ui,
                    "aspect-fw",
                    0u8,
                    &choices,
                    FormSegmentedOptions::full_width(),
                    None,
                );
            });
        });
        out.textures_delta.clear();
        assert_eq!(kb_picked, Some(1u8));
        assert_eq!(
            find_focus_ring_radius(&out.shapes, seg1_rect),
            Some(FORM_RADIUS_PILL + 2)
        );

        // Disabled state ignores click and marks zone entries disabled.
        let mut disabled_zone = FocusZone::new(FocusZoneId::ENHANCEMENTS);
        let mut out = ctx.run_ui(rail_280_pointer_click(click_pos, true), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = form_segmented(
                    ui,
                    "aspect-fw",
                    0u8,
                    &choices,
                    FormSegmentedOptions::full_width().with_enabled(false),
                    Some(&mut disabled_zone),
                );
            });
        });
        out.textures_delta.clear();
        let mut disabled_picked = None;
        let mut out = ctx.run_ui(rail_280_pointer_click(click_pos, false), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                disabled_picked = form_segmented(
                    ui,
                    "aspect-fw",
                    0u8,
                    &choices,
                    FormSegmentedOptions::full_width().with_enabled(false),
                    None,
                );
            });
        });
        out.textures_delta.clear();
        assert_eq!(disabled_picked, None);
        assert!(!disabled_zone.has_enabled_controls());
    }

    #[test]
    fn form_toggle_row_click_keyboard_disabled_tint_and_no_overlap_at_280pt() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let long_title = "Fetch Box Art Automatically For Unmatched ROMs";
        let long_sub =
            "Matches exact ROM hashes locally against fn64.app/art/index.json without network leaks.";
        let opts = FormToggleOptions::default()
            .with_subtitle(Some(long_sub))
            .with_status_text(Some("Top-Left (P1)"))
            .with_active_tint(Some(BUILDING));

        let mut zone = FocusZone::new(FocusZoneId::HOME_SETTINGS);
        let mut out = ctx.run_ui(rail_280_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert!((ui.available_width() - 280.0).abs() < 0.5);
                let _ = form_toggle_row(ui, "boxart", long_title, true, opts, Some(&mut zone));
            });
        });
        out.textures_delta.clear();

        let toggle_id = zone.controls()[0].id;
        let row_rect = zone.control_rect(toggle_id).expect("toggle rect registered");
        assert!((row_rect.width() - 280.0).abs() < 0.5);
        assert!(row_rect.height() >= FORM_TOGGLE_MIN_HEIGHT);

        // Locate the 36x20 switch capsule (tinted BUILDING) and verify unclipped text bounds
        // never overlap the status text or switch at true 280 pt rail width.
        let switch_rect = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Rect(r)
                    if (r.rect.width() - 36.0).abs() < 0.5
                        && (r.rect.height() - 20.0).abs() < 0.5
                        && r.fill == BUILDING =>
                {
                    Some(r.rect)
                }
                _ => None,
            })
            .expect("36x20 switch capsule with custom BUILDING tint");

        let mut saw_title = false;
        let mut saw_sub = false;
        let mut saw_status = false;
        let mut status_left = switch_rect.left();
        for clipped in &out.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                let bounds = text.visual_bounding_rect();
                let raw = text.galley.text();
                if raw.starts_with("Top-Left") {
                    saw_status = true;
                    status_left = bounds.left();
                    assert!(
                        bounds.right() <= switch_rect.left(),
                        "unclipped status text right {} collided with switch left {}",
                        bounds.right(),
                        switch_rect.left()
                    );
                } else if raw.starts_with("Fetch Box Art") {
                    saw_title = true;
                    assert!(
                        bounds.right() <= switch_rect.left() - 8.0,
                        "unclipped title '{}' right {} collided with switch left {}",
                        raw,
                        bounds.right(),
                        switch_rect.left()
                    );
                } else if raw.starts_with("Matches exact") {
                    saw_sub = true;
                    assert!(
                        bounds.right() <= switch_rect.left() - 8.0,
                        "unclipped subtitle '{}' right {} collided with switch left {}",
                        raw,
                        bounds.right(),
                        switch_rect.left()
                    );
                }
            }
        }
        assert!(saw_title && saw_sub && saw_status);
        for clipped in &out.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                let bounds = text.visual_bounding_rect();
                let raw = text.galley.text();
                if raw.starts_with("Fetch Box Art") || raw.starts_with("Matches exact") {
                    assert!(
                        bounds.right() <= status_left,
                        "unclipped left text '{}' right {} overlapped status left {}",
                        raw,
                        bounds.right(),
                        status_left
                    );
                }
            }
        }

        // Full-row click on the LEFT side (far from the switch) activates the toggle.
        let left_click = Pos2::new(row_rect.left() + 18.0, row_rect.center().y);
        let mut out = ctx.run_ui(rail_280_pointer_click(left_click, true), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = form_toggle_row(ui, "boxart", long_title, true, opts, None);
            });
        });
        out.textures_delta.clear();
        let mut clicked_emit = None;
        let mut out = ctx.run_ui(rail_280_pointer_click(left_click, false), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                clicked_emit = form_toggle_row(ui, "boxart", long_title, true, opts, None);
            });
        });
        out.textures_delta.clear();
        assert_eq!(clicked_emit, Some(false));

        // Keyboard Space activation + full-row outer focus ring.
        ctx.memory_mut(|m| m.request_focus(toggle_id));
        let mut kb_emit = None;
        let mut out = ctx.run_ui(rail_280_key_press(egui::Key::Space), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                kb_emit = form_toggle_row(ui, "boxart", long_title, false, opts, None);
            });
        });
        out.textures_delta.clear();
        assert_eq!(kb_emit, Some(true));
        assert_eq!(
            find_focus_ring_radius(&out.shapes, row_rect),
            Some(FORM_RADIUS_TRACK + 2)
        );
    }

    #[test]
    fn form_text_input_geometry_focus_dpad_highlight_mono_password_and_error() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);

        let mut relay = "http://bad-relay".to_owned();
        let mut invite = "ABCD-1234".to_owned();
        let mut zone = FocusZone::new(FocusZoneId::HOME_MULTIPLAYER);

        // 1. Resting state inside both CentralPanel and ScrollArea::vertical():
        // exact 34 pt height (never expanding to panel height), INPUT_BG fill,
        // and 1 px HAIRLINE_STRONG stroke.
        let mut resting_rect = Rect::NOTHING;
        let mut scroll_rect = Rect::NOTHING;
        let mut expected_relay_id = egui::Id::NULL;
        let mut actual_relay_id = egui::Id::NULL;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 720.0))),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    expected_relay_id = form_text_input_id(ui, "relay-url");
                    let res = form_text_input(
                        ui,
                        "relay-url",
                        &mut relay,
                        FormTextInputOptions::default()
                            .with_placeholder("wss://relay.fn64.app")
                            .with_width(260.0)
                            .with_mono(true),
                        Some(&mut zone),
                    );
                    resting_rect = res.frame_rect;
                    actual_relay_id = res.response.id;
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        let sres = form_text_input(
                            ui,
                            "invite-mask",
                            &mut invite,
                            FormTextInputOptions::default()
                                .with_password(true)
                                .with_mono(true)
                                .with_width(220.0),
                            Some(&mut zone),
                        );
                        scroll_rect = sres.frame_rect;
                    });
                });
            },
        );
        out.textures_delta.clear();
        assert!(
            (resting_rect.height() - FORM_INPUT_HEIGHT).abs() < 0.5,
            "CentralPanel input height {} != {FORM_INPUT_HEIGHT}",
            resting_rect.height()
        );
        assert!(
            (scroll_rect.height() - FORM_INPUT_HEIGHT).abs() < 0.5,
            "ScrollArea input height {} != {FORM_INPUT_HEIGHT}",
            scroll_rect.height()
        );
        assert_eq!(actual_relay_id, expected_relay_id);
        assert_eq!(zone.len(), 2);
        assert!(zone.controls()[0].is_text_edit);
        assert!(zone.controls()[1].is_text_edit);
        assert!(out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Rect(r)
                if r.rect == resting_rect && r.fill == INPUT_BG
                    && r.corner_radius == CornerRadius::same(FORM_RADIUS_CONTROL))
        }));
        assert!(out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Rect(r)
                if r.rect == resting_rect && r.stroke == Stroke::new(1.0, HAIRLINE_STRONG))
        }));

        // 2. D-pad highlighted while unfocused: paints 1.5 px FOCUS_RING even though
        // egui TextEdit has no keyboard focus (FocusGraph::sync_egui_focus invariant).
        let mut dpad_has_egui_focus = true;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let res = form_text_input(
                    ui,
                    "relay-url",
                    &mut relay,
                    FormTextInputOptions::default()
                        .with_width(260.0)
                        .with_mono(true)
                        .with_dpad_focused(true),
                    None,
                );
                dpad_has_egui_focus = res.response.has_focus();
                resting_rect = res.frame_rect;
            });
        });
        out.textures_delta.clear();
        assert!(!dpad_has_egui_focus);
        assert!(out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Rect(r)
                if r.rect == resting_rect && r.stroke == Stroke::new(1.5, FOCUS_RING))
        }));

        // 3. Error + D-pad highlight: paints 1.5 px ALERT border, error caption below,
        // and outer FOCUS_RING halo so focus stays visible.
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let res = form_text_input(
                    ui,
                    "relay-url",
                    &mut relay,
                    FormTextInputOptions::default()
                        .with_width(260.0)
                        .with_mono(true)
                        .with_dpad_focused(true)
                        .with_error(Some("Must start with ws:// or wss://")),
                    None,
                );
                resting_rect = res.frame_rect;
            });
        });
        out.textures_delta.clear();
        assert!(out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Rect(r)
                if r.rect == resting_rect && r.stroke == Stroke::new(1.5, ALERT))
        }));
        assert_eq!(
            find_focus_ring_radius(&out.shapes, resting_rect),
            Some(FORM_RADIUS_CONTROL + 2)
        );
        let err_below = out.shapes.iter().any(|s| match &s.shape {
            egui::Shape::Text(t) => {
                t.galley.text().contains("Must start with ws://")
                    && t.pos.y >= resting_rect.bottom()
            }
            _ => false,
        });
        assert!(err_below, "error caption must render below the input rect");
    }

    #[test]
    fn form_text_input_padding_click_focuses_but_occluding_area_blocks_it() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut text = String::new();
        let mut frame_rect = Rect::NOTHING;

        let render_scene = |ctx: &egui::Context,
                            input: egui::RawInput,
                            text: &mut String,
                            occlude: bool,
                            frame_rect: &mut Rect|
         -> bool {
            let mut focused = false;
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let res = form_text_input(
                        ui,
                        "occlude-field",
                        text,
                        FormTextInputOptions::default().with_width(240.0),
                        None,
                    );
                    *frame_rect = res.frame_rect;
                    focused = res.response.has_focus();
                });
                if occlude {
                    egui::Area::new(egui::Id::new("occluding-overlay"))
                        .order(egui::Order::Foreground)
                        .fixed_pos(Pos2::ZERO)
                        .show(ui.ctx(), |ui| {
                            let _ = ui.allocate_exact_size(
                                Vec2::new(400.0, 200.0),
                                Sense::click(),
                            );
                        });
                }
            });
            out.textures_delta.clear();
            focused
        };

        // Prime frame with occluding foreground layer covering the field.
        let _ = render_scene(
            &ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 720.0))),
                ..Default::default()
            },
            &mut text,
            true,
            &mut frame_rect,
        );
        let pad_click = Pos2::new(frame_rect.left() + 3.0, frame_rect.center().y);

        // Clicking the occluded padding strip must NOT focus the underlying TextEdit.
        let _ = render_scene(&ctx, pointer_click_events(pad_click, true), &mut text, true, &mut frame_rect);
        let focused_while_occluded =
            render_scene(&ctx, pointer_click_events(pad_click, false), &mut text, true, &mut frame_rect);
        assert!(
            !focused_while_occluded,
            "clicking through an occluding foreground Area must not focus form_text_input"
        );

        // Once the occluding layer is gone, clicking the 10 pt left padding strip focuses it.
        let _ = render_scene(&ctx, pointer_click_events(pad_click, true), &mut text, false, &mut frame_rect);
        let _ = render_scene(&ctx, pointer_click_events(pad_click, false), &mut text, false, &mut frame_rect);
        let focused_after_unoccluded = render_scene(
            &ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 720.0))),
                ..Default::default()
            },
            &mut text,
            false,
            &mut frame_rect,
        );
        assert!(
            focused_after_unoccluded,
            "clicking unoccluded frame padding strip should focus form_text_input"
        );
    }

    #[test]
    fn form_multiline_input_mono_dpad_focus_and_error_caption() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut codes = "80100000 0063\n81100004 FFFF".to_owned();
        let mut zone = FocusZone::new(FocusZoneId::QUICK_MODS);
        let mut frame_rect = Rect::NOTHING;

        let mut out = ctx.run_ui(rail_280_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert!((ui.available_width() - 280.0).abs() < 0.5);
                let res = form_multiline_input(
                    ui,
                    "cheats-hex",
                    &mut codes,
                    FormTextInputOptions::default()
                        .with_mono(true)
                        .with_desired_rows(4)
                        .with_dpad_focused(true)
                        .with_error(Some("Line 2 invalid address")),
                    Some(&mut zone),
                );
                frame_rect = res.frame_rect;
            });
        });
        out.textures_delta.clear();
        assert!(frame_rect.height() > 60.0);
        assert!((frame_rect.width() - 280.0).abs() < 0.5);
        assert_eq!(zone.len(), 1);
        assert!(zone.controls()[0].is_text_edit);
        assert!(out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Rect(r)
                if r.rect == frame_rect && r.stroke == Stroke::new(1.5, ALERT))
        }));
        assert_eq!(
            find_focus_ring_radius(&out.shapes, frame_rect),
            Some(FORM_RADIUS_CONTROL + 2)
        );
    }

    #[test]
    fn form_slider_row_drag_preview_commit_keyboard_step_and_action_slot() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut volume = 50.0f32;
        let mut zone = FocusZone::new(FocusZoneId::HOME_SETTINGS);
        let opts = FormSliderOptions::range(0.0, 100.0).with_step(5.0);

        let mut track_rect = Rect::NOTHING;
        let mut slider_id = egui::Id::NULL;
        let mut action_ran = false;
        let mut out = ctx.run_ui(rail_280_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert!((ui.available_width() - 280.0).abs() < 0.5);
                let (slider, ran) = form_slider_row_with_action(
                    ui,
                    "game-volume",
                    "Game Volume",
                    &mut volume,
                    opts,
                    Some(&mut zone),
                    |ui, z| {
                        let btn = ui.small_button("Mute");
                        if let Some(z) = z {
                            z.register_with_rect(btn.id, btn.rect);
                        }
                        true
                    },
                );
                track_rect = slider.response.rect;
                slider_id = slider.response.id;
                action_ran = ran;
            });
        });
        out.textures_delta.clear();
        assert!(action_ran);
        // Both trailing Mute button and slider track registered in the same FocusZone.
        assert_eq!(zone.len(), 2);

        // Drag across track -> live preview (changed=true, commit=false), then release -> commit=true.
        let drag_start = Pos2::new(track_rect.left() + track_rect.width() * 0.25, track_rect.center().y);
        let drag_end = Pos2::new(track_rect.left() + track_rect.width() * 0.80, track_rect.center().y);
        let mut out = ctx.run_ui(rail_280_pointer_click(drag_start, true), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = form_slider_row(ui, "game-volume", "Game Volume", &mut volume, opts, None);
            });
        });
        out.textures_delta.clear();
        let mut preview_changed = false;
        let mut preview_commit = true;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(rail_280_screen()),
                events: vec![egui::Event::PointerMoved(drag_end)],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let res =
                        form_slider_row(ui, "game-volume", "Game Volume", &mut volume, opts, None);
                    preview_changed = res.changed;
                    preview_commit = res.commit;
                });
            },
        );
        out.textures_delta.clear();
        assert!(preview_changed);
        assert!(!preview_commit);
        assert!(volume >= 70.0);

        let mut release_commit = false;
        let mut out = ctx.run_ui(rail_280_pointer_click(drag_end, false), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let res =
                    form_slider_row(ui, "game-volume", "Game Volume", &mut volume, opts, None);
                release_commit = res.commit;
            });
        });
        out.textures_delta.clear();
        assert!(release_commit);

        // Keyboard ArrowRight steps by 5.0 and commits immediately, painting focus ring.
        volume = 50.0;
        ctx.memory_mut(|m| m.request_focus(slider_id));
        let mut kb_out = (false, false);
        let mut out = ctx.run_ui(rail_280_key_press(egui::Key::ArrowRight), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let res =
                    form_slider_row(ui, "game-volume", "Game Volume", &mut volume, opts, None);
                kb_out = (res.changed, res.commit);
            });
        });
        out.textures_delta.clear();
        assert_eq!(kb_out, (true, true));
        assert!((volume - 55.0).abs() < 0.01);
        assert_eq!(find_focus_ring_radius(&out.shapes, track_rect), Some(8));
    }

    #[test]
    fn form_select_row_renders_full_width_and_focus_ring() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let choices = [(0u8, "Auto"), (1u8, "EEPROM 4K"), (2u8, "SRAM 32K")];
        let mut zone = FocusZone::new(FocusZoneId::SAVES);

        let mut out = ctx.run_ui(rail_280_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert!((ui.available_width() - 280.0).abs() < 0.5);
                let _ = form_select_row(ui, "save-chip", 0u8, &choices, true, Some(&mut zone));
            });
        });
        out.textures_delta.clear();
        assert_eq!(zone.len(), 1);
        let select_id = zone.controls()[0].id;
        let rect = zone.control_rect(select_id).expect("select rect registered");
        assert!((rect.width() - 280.0).abs() < 0.5);
        assert!((rect.height() - FORM_INPUT_HEIGHT).abs() < 0.5);
        assert!(out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Rect(r)
                if r.rect == rect
                    && r.fill == RAIL_CARD_BG
                    && r.stroke == Stroke::new(1.0, HAIRLINE_STRONG)
                    && r.corner_radius == CornerRadius::same(FORM_RADIUS_CONTROL))
        }));

        ctx.memory_mut(|m| m.request_focus(select_id));
        let mut out = ctx.run_ui(rail_280_key_press(egui::Key::Space), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = form_select_row(ui, "save-chip", 0u8, &choices, true, None);
            });
        });
        out.textures_delta.clear();
        assert_eq!(
            find_focus_ring_radius(&out.shapes, rect),
            Some(FORM_RADIUS_CONTROL + 2)
        );
        // Opening via Space renders popup options; clicking "EEPROM 4K" selects it.
        let mut out = ctx.run_ui(rail_280_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = form_select_row(ui, "save-chip", 0u8, &choices, true, None);
            });
        });
        out.textures_delta.clear();
        let option_pos = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text().contains("EEPROM 4K") => {
                    Some(t.visual_bounding_rect().center())
                }
                _ => None,
            })
            .expect("popup option list should open on Space");

        let mut out = ctx.run_ui(rail_280_pointer_click(option_pos, true), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = form_select_row(ui, "save-chip", 0u8, &choices, true, None);
            });
        });
        out.textures_delta.clear();
        let mut selected = None;
        let mut out = ctx.run_ui(rail_280_pointer_click(option_pos, false), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                selected = form_select_row(ui, "save-chip", 0u8, &choices, true, None);
            });
        });
        out.textures_delta.clear();
        assert_eq!(selected, Some(1u8));
    }

    #[test]
    fn form_disclosure_toggles_open_on_click_and_keyboard() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut zone = FocusZone::new(FocusZoneId::HOME_MULTIPLAYER);

        let mut hdr_rect = Rect::NOTHING;
        let mut hdr_id = egui::Id::NULL;
        let mut initially_open = true;
        let mut out = ctx.run_ui(rail_280_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert!((ui.available_width() - 280.0).abs() < 0.5);
                let res = form_disclosure(
                    ui,
                    "custom-relay",
                    "Custom Relay (Advanced)",
                    Some("Default"),
                    false,
                    Some(&mut zone),
                    |ui, z| {
                        let btn = form_secondary_button(ui, "Reset Relay");
                        if let Some(z) = z {
                            z.register_with_rect(btn.id, btn.rect);
                        }
                    },
                );
                hdr_rect = res.header_response.rect;
                hdr_id = res.header_response.id;
                initially_open = res.open;
                assert!(res.body.is_none());
            });
        });
        out.textures_delta.clear();
        assert!(!initially_open);
        assert_eq!(zone.len(), 1);

        // Click header to open and verify body receives the same FocusZone cleanly.
        let mut out = ctx.run_ui(rail_280_pointer_click(hdr_rect.center(), true), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = form_disclosure(
                    ui,
                    "custom-relay",
                    "Custom Relay (Advanced)",
                    Some("Default"),
                    false,
                    None,
                    |ui, _| {
                        let _ = form_secondary_button(ui, "Reset Relay");
                    },
                );
            });
        });
        out.textures_delta.clear();
        let mut opened = false;
        let mut body_rendered = false;
        let mut open_zone = FocusZone::new(FocusZoneId::HOME_MULTIPLAYER);
        let mut out = ctx.run_ui(rail_280_pointer_click(hdr_rect.center(), false), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let res = form_disclosure(
                    ui,
                    "custom-relay",
                    "Custom Relay (Advanced)",
                    Some("Default"),
                    false,
                    Some(&mut open_zone),
                    |ui, z| {
                        let btn = form_secondary_button(ui, "Reset Relay");
                        if let Some(z) = z {
                            z.register_with_rect(btn.id, btn.rect);
                        }
                    },
                );
                opened = res.open;
                body_rendered = res.body.is_some();
            });
        });
        out.textures_delta.clear();
        assert!(opened && body_rendered);
        assert_eq!(open_zone.len(), 2, "header + inner control registered in same FocusZone");

        // Space when focused closes it again.
        ctx.memory_mut(|m| m.request_focus(hdr_id));
        let mut closed = true;
        let mut out = ctx.run_ui(rail_280_key_press(egui::Key::Space), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let res = form_disclosure(
                    ui,
                    "custom-relay",
                    "Custom Relay (Advanced)",
                    Some("Default"),
                    false,
                    None,
                    |ui, _| {
                        let _ = form_secondary_button(ui, "Reset Relay");
                    },
                );
                closed = !res.open;
            });
        });
        out.textures_delta.clear();
        assert!(closed);

        // Disabled UI propagates `ui.is_enabled()` to FocusZone header registration.
        let mut disabled_zone = FocusZone::new(FocusZoneId::HOME_MULTIPLAYER);
        let mut out = ctx.run_ui(rail_280_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.add_enabled_ui(false, |ui| {
                    let _ = form_disclosure(
                        ui,
                        "disabled-relay",
                        "Custom Relay (Advanced)",
                        None,
                        false,
                        Some(&mut disabled_zone),
                        |_, _| {},
                    );
                });
            });
        });
        out.textures_delta.clear();
        assert_eq!(disabled_zone.len(), 1);
        assert!(!disabled_zone.has_enabled_controls());
    }

    #[test]
    fn form_menu_row_truncates_and_never_overlaps_at_280pt_rail_width() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut zone = FocusZone::new(FocusZoneId::QUICK_ROOT);
        let opts = FormMenuRowOptions::default()
            .with_hint(Some("Top-Left (P1) Active"))
            .with_dot(Some(READY))
            .with_chevron(true);

        let mut row_rect = Rect::NOTHING;
        let mut row_id = egui::Id::NULL;
        let mut out = ctx.run_ui(rail_280_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                assert!((ui.available_width() - 280.0).abs() < 0.5);
                let res = form_menu_row(
                    ui,
                    "long-menu-row",
                    "Manage Offline GameShark Cheats & Per-Game Settings",
                    opts,
                    Some(&mut zone),
                );
                row_rect = res.response.rect;
                row_id = res.response.id;
            });
        });
        out.textures_delta.clear();
        assert!((row_rect.width() - 280.0).abs() < 0.5);
        assert!((row_rect.height() - FORM_MENU_ROW_HEIGHT).abs() < 0.5);
        assert_eq!(zone.len(), 1);

        let mut label_bounds: Option<Rect> = None;
        let mut hint_bounds: Option<Rect> = None;
        for clipped in &out.shapes {
            if let egui::Shape::Text(text) = &clipped.shape {
                let bounds = text.visual_bounding_rect();
                let raw = text.galley.text();
                if raw.starts_with("Manage Offline") {
                    label_bounds = Some(bounds);
                } else if raw.starts_with("Top-Left") {
                    hint_bounds = Some(bounds);
                }
            }
        }
        let lb = label_bounds.expect("menu row label painted");
        let hb = hint_bounds.expect("menu row hint painted");
        assert!(
            lb.right() + 8.0 < hb.left(),
            "unclipped menu row label right {} overlapped hint left {} at true 280 pt width",
            lb.right(),
            hb.left()
        );

        // Space activation when focused + RAIL_CARD_HOVER fill + outer focus ring.
        ctx.memory_mut(|m| m.request_focus(row_id));
        let mut activated = false;
        let mut out = ctx.run_ui(rail_280_key_press(egui::Key::Space), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let res = form_menu_row(
                    ui,
                    "long-menu-row",
                    "Manage Offline GameShark Cheats & Per-Game Settings",
                    opts,
                    None,
                );
                activated = res.activated;
            });
        });
        out.textures_delta.clear();
        assert!(activated);
        assert!(out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Rect(r) if r.rect == row_rect && r.fill == RAIL_CARD_HOVER)
        }));
        assert_eq!(
            find_focus_ring_radius(&out.shapes, row_rect),
            Some(FORM_RADIUS_CONTROL + 2)
        );
    }

    #[test]
    fn obsidian_cta_and_destructive_buttons_share_36pt_height_radius_and_focus_ring() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let mut graph = FocusGraph::new();
        for focus in [None, Some(0), Some(1), Some(2)] {
            if focus.is_some() {
                let id = if focus == Some(0) {
                    graph.ensure_valid_focus()
                } else {
                    graph.navigate(FocusDirection::Next)
                }
                .unwrap();
                assert!(graph.is_focused_visible(id));
                graph.sync_egui_focus(&ctx);
            }
            let mut zone = FocusZone::new(FocusZoneId::QUICK_ROOT);
            let mut rects = Vec::new();
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_clip_rect(ui.available_rect_before_wrap());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    for resp in [
                        form_primary_button(ui, "Host Room"),
                        form_secondary_button(ui, "Cancel"),
                        destructive_button(ui, "Leave Match"),
                    ] {
                        zone.register(resp.id);
                        rects.push(resp.rect);
                    }
                });
            });
            out.textures_delta.clear();
            graph.register_zone(zone);
            for (index, rect) in rects.iter().enumerate() {
                assert!(
                    (rect.height() - FORM_BUTTON_HEIGHT).abs() < 0.5,
                    "button {index} height {} != {FORM_BUTTON_HEIGHT}",
                    rect.height()
                );
                let ring = find_focus_ring_radius(&out.shapes, *rect);
                assert_eq!(
                    ring,
                    (focus == Some(index)).then_some(FORM_RADIUS_TRACK + 2),
                    "button {index}, focus {focus:?}"
                );
            }
        }
    }

    #[test]
    fn focus_ring_scales_in_tv_mode_and_segmented_uses_fill_for_selected() {
        use crate::couch::theme::{
            set_ctx_ui_scale_mode, UiScaleMode, FOCUS_RING_WIDTH_BASE, FOCUS_RING_WIDTH_TV,
        };

        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let rect = Rect::from_min_size(Pos2::new(20.0, 20.0), Vec2::new(120.0, 36.0));

        for (mode, expected_w) in [
            (UiScaleMode::Compact, FOCUS_RING_WIDTH_BASE),
            (UiScaleMode::Couch, FOCUS_RING_WIDTH_BASE),
            (UiScaleMode::Tv, FOCUS_RING_WIDTH_TV),
        ] {
            set_ctx_ui_scale_mode(&ctx, mode);
            let mut out = ctx.run_ui(Default::default(), |ui| {
                paint_focus_ring_rect(ui, rect, FORM_RADIUS_TRACK);
            });
            out.textures_delta.clear();
            let found = out.shapes.iter().any(|s| {
                matches!(
                    &s.shape,
                    egui::Shape::Rect(r)
                        if r.rect == rect.expand(2.0)
                            && r.stroke == Stroke::new(expected_w, FOCUS_RING)
                            && r.stroke_kind == StrokeKind::Outside
                )
            });
            assert!(found, "expected {expected_w}pt FOCUS_RING for {mode:?}");
        }

        // Visual rule: fill = selected, white ring = focus (unfocused selected pill paints fill, no ring).
        set_ctx_ui_scale_mode(&ctx, UiScaleMode::Couch);
        let mut out = ctx.run_ui(Default::default(), |ui| {
            let _ = form_segmented(
                ui,
                "visual-rule-seg",
                0u8,
                &[(0u8, "Authentic"), (1u8, "Crisp HD")],
                FormSegmentedOptions::full_width(),
                None,
            );
        });
        out.textures_delta.clear();
        let has_selected_fill = out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Rect(r) if r.fill == SELECTED_FILL)
        });
        let has_focus_ring = out.shapes.iter().any(|s| {
            matches!(&s.shape, egui::Shape::Rect(r) if r.stroke.color == FOCUS_RING && r.stroke_kind == StrokeKind::Outside)
        });
        assert!(has_selected_fill, "selected segment must paint SELECTED_FILL");
        assert!(!has_focus_ring, "unfocused selected segment must not paint FOCUS_RING");
    }
}
