//! Small painted controls shared by the Obsidian Cinema Couch views.

use egui::{
    Align2, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use super::model::{CouchCommand, CouchPort, NativeStatus, PortOccupant, Toast};
use super::theme::{
    mono_medium, ui_medium, ui_regular, ui_semibold, ALERT, BUILDING, CANVAS, FOCUS_RING,
    HAIRLINE, HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED,
    TEXT_SECONDARY,
};

/// Text tab with a titanium-ivory underline when selected.
pub(super) fn tab(ui: &mut Ui, label: &str, selected: bool) -> bool {
    let color = if selected { TEXT } else { TEXT_MUTED };
    let font = if selected {
        ui_semibold(14.0)
    } else {
        ui_medium(14.0)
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

/// One-of-N choice row styled as a clean obsidian segmented control; returns a
/// newly picked value.
pub(super) fn segmented<T: Copy + PartialEq>(
    ui: &mut Ui,
    current: T,
    choices: &[(T, &str)],
) -> Option<T> {
    let mut picked = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for &(value, label) in choices {
            let active = value == current;
            let fill = if active {
                Color32::from_rgb(0x28, 0x2E, 0x3E)
            } else {
                SURFACE_ELEVATED
            };
            let stroke = if active {
                Stroke::new(1.0, HAIRLINE_STRONG)
            } else {
                Stroke::new(1.0, HAIRLINE)
            };
            let text_color = if active { TEXT } else { TEXT_MUTED };
            let btn = egui::Button::new(
                RichText::new(label)
                    .font(if active { ui_semibold(12.5) } else { ui_medium(12.5) })
                    .color(text_color),
            )
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(7));
            if ui.add(btn).clicked() && !active {
                picked = Some(value);
            }
        }
    });
    picked
}

/// Primary titanium-ivory CTA button (`FOCUS_RING` fill, `CANVAS` ink).
pub(super) fn primary_button(ui: &mut Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(ui_semibold(13.5))
                .color(CANVAS),
        )
        .fill(FOCUS_RING)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(9)),
    )
}

/// Secondary obsidian button (`SURFACE_ELEVATED` fill, crisp hairline rim).
pub(super) fn secondary_button(ui: &mut Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).font(ui_medium(13.5)).color(TEXT))
            .fill(SURFACE_ELEVATED)
            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
            .corner_radius(CornerRadius::same(9)),
    )
}

/// Quiet 7 px status indicator dot.
pub(super) fn status_dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(8.0, 14.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.5, color);
}

/// Small monochrome keycap pill (`F1`, `A`, `P1`, etc.).
pub(super) fn keycap(ui: &mut Ui, text: &str) {
    egui::Frame::new()
        .fill(RAISED)
        .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .font(mono_medium(11.0))
                    .color(TEXT_SECONDARY),
            );
        });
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
    let Some(mut on) = automatic else {
        return;
    };
    let label = RichText::new("Build native versions automatically")
        .font(ui_regular(12.0))
        .color(TEXT_MUTED);
    if ui.checkbox(&mut on, label).changed() {
        commands.push(CouchCommand::SetAutomaticNative(on));
    }
}

pub(super) const COMPILE_NATIVE: &str = "Compile Native";
pub(super) const STOP_NATIVE: &str = "Stop Building";

pub(super) fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::same(14))
}

pub(super) fn elevated_card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(12))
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
        Some(ping) => format!("{who} · {ready} · {ping} ms"),
        None => format!("{who} · {ready}"),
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
        CornerRadius::same(6),
        fill,
        Stroke::new(if port.speaking { 1.5 } else { 1.0 }, stroke_color),
        StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        format!("P{}", index + 1),
        mono_medium(11.0),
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
        CornerRadius::same(12),
        if hovering {
            Color32::from_rgba_unmultiplied(244, 245, 247, 18)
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
        CornerRadius::same(12),
        Color32::from_rgba_unmultiplied(10, 11, 15, 235),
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
