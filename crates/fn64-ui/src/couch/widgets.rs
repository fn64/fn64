//! Small painted controls shared by the Couch views.

use egui::{
    Align2, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui,
    Vec2,
};

use super::model::{CouchCommand, CouchPort, NativeStatus, PortOccupant, Toast};
use super::theme::{ALERT, AMBER, CANVAS, EMERALD, HAIRLINE, SURFACE, TEXT, TEXT_MUTED};

/// Text tab with an amber underline when selected.
pub(super) fn tab(ui: &mut Ui, label: &str, selected: bool) -> bool {
    let color = if selected { AMBER } else { TEXT_MUTED };
    let response = ui.add(
        egui::Button::new(RichText::new(label).color(color).strong())
            .frame(false)
            .min_size(Vec2::new(0.0, 30.0)),
    );
    let line = response.rect.bottom() + 1.0;
    let underline = if selected {
        Some(AMBER)
    } else if response.has_focus() {
        Some(TEXT)
    } else {
        None
    };
    if let Some(color) = underline {
        ui.painter()
            .hline(response.rect.x_range(), line, Stroke::new(2.0, color));
    }
    response.clicked()
}

/// One-of-N choice row; returns a newly picked value.
pub(super) fn segmented<T: Copy + PartialEq>(
    ui: &mut Ui,
    current: T,
    choices: &[(T, &str)],
) -> Option<T> {
    let mut picked = None;
    ui.horizontal_wrapped(|ui| {
        for &(value, label) in choices {
            if ui.selectable_label(value == current, label).clicked() && value != current {
                picked = Some(value);
            }
        }
    });
    picked
}

pub(super) fn primary_button(ui: &mut Ui, label: &str) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(label).color(CANVAS).strong()).fill(AMBER))
}

/// One line saying where a game's native build stands; the failure reason is
/// on hover, and spelled out when `verbose`.
pub(super) fn native_status(ui: &mut Ui, status: NativeStatus<'_>, verbose: bool) {
    let Some(label) = status.label() else {
        return;
    };
    let color = match status {
        NativeStatus::Ready => EMERALD,
        NativeStatus::Failed { .. } => ALERT,
        _ if status.in_progress() => AMBER,
        _ => TEXT_MUTED,
    };
    let text = match status {
        NativeStatus::Failed { reason } if verbose => format!("{label}: {reason}"),
        _ => label.to_owned(),
    };
    let response = ui.add(egui::Label::new(RichText::new(text).small().color(color)).truncate());
    if let NativeStatus::Failed { reason } = status {
        response.on_hover_text(reason);
    }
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
        .color(TEXT_MUTED)
        .small();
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
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(14))
}

pub(super) fn port_status(port: &CouchPort<'_>) -> String {
    let who = match port.occupant {
        PortOccupant::Empty => return "Open slot".to_owned(),
        PortOccupant::Local => "Local",
        PortOccupant::Remote => "Online",
    };
    let ready = if port.ready { "Ready" } else { "Not ready" };
    match port.ping_ms {
        Some(ping) => format!("{who} · {ready} · {ping} ms"),
        None => format!("{who} · {ready}"),
    }
}

/// Numbered port badge with the emerald speaking ring.
pub(super) fn port_badge(ui: &mut Ui, index: usize, port: &CouchPort<'_>) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
    paint_badge(ui, rect, index, port);
}

fn paint_badge(ui: &Ui, rect: Rect, index: usize, port: &CouchPort<'_>) {
    let painter = ui.painter();
    let center = rect.center();
    let occupied = port.occupant != PortOccupant::Empty;
    painter.circle(
        center,
        13.0,
        if occupied {
            HAIRLINE
        } else {
            Color32::TRANSPARENT
        },
        Stroke::new(1.0, HAIRLINE),
    );
    if port.speaking {
        painter.circle_stroke(center, 16.0, Stroke::new(2.0, EMERALD));
    }
    painter.text(
        center,
        Align2::CENTER_CENTER,
        format!("P{}", index + 1),
        FontId::proportional(11.0),
        if occupied { TEXT } else { TEXT_MUTED },
    );
    if port.occupant == PortOccupant::Remote {
        painter.circle(
            center + Vec2::new(10.0, 10.0),
            4.0,
            EMERALD,
            Stroke::new(1.5, SURFACE),
        );
    }
}

/// Fill and outline for a drop target.
pub(super) fn drop_zone(ui: &Ui, rect: Rect, hovering: bool) {
    let stroke = Stroke::new(
        if hovering { 2.0 } else { 1.0 },
        if hovering { AMBER } else { HAIRLINE },
    );
    ui.painter().rect(
        rect,
        CornerRadius::same(12),
        if hovering {
            AMBER.gamma_multiply(0.08)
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
        FontId::proportional(14.0),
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
        SURFACE.gamma_multiply(0.92),
        Stroke::new(1.0, HAIRLINE),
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
