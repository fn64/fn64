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
            let response = ui.add(btn);
            paint_focus_ring(ui, &response);
            if response.clicked() && !active {
                picked = Some(value);
            }
        }
    });
    picked
}

/// Explicit button strokes replace egui's state stroke. The focus graph
/// synchronizes directional focus to egui and releases it on pointer motion.
pub(super) fn paint_focus_ring(ui: &Ui, response: &egui::Response) {
    if response.enabled() && response.has_focus() {
        // with_clip_rect intersects the existing clip and cannot widen it.
        let mut painter = ui.painter().clone();
        painter.set_clip_rect(ui.clip_rect().expand(4.0));
        painter.rect_stroke(
            response.rect.expand(2.0),
            CornerRadius::same(11),
            Stroke::new(1.5, FOCUS_RING),
            StrokeKind::Outside,
        );
    }
}

/// Primary titanium-ivory CTA button (`FOCUS_RING` fill, `CANVAS` ink).
pub(super) fn primary_button(ui: &mut Ui, label: &str) -> egui::Response {
    let response = ui.add(
        egui::Button::new(
            RichText::new(label)
                .font(ui_semibold(13.5))
                .color(CANVAS),
        )
        .fill(FOCUS_RING)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(9)),
    );
    paint_focus_ring(ui, &response);
    response
}

/// Secondary obsidian button (`SURFACE_ELEVATED` fill, crisp hairline rim).
pub(super) fn secondary_button(ui: &mut Ui, label: &str) -> egui::Response {
    let response = ui.add(
        egui::Button::new(RichText::new(label).font(ui_medium(13.5)).color(TEXT))
            .fill(SURFACE_ELEVATED)
            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
            .corner_radius(CornerRadius::same(9)),
    );
    paint_focus_ring(ui, &response);
    response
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

/// Direction emitted by [`stepper_row`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StepperDelta {
    Decrement,
    Increment,
}

impl StepperDelta {
    #[allow(dead_code)]
    pub(super) const fn signed_step(self) -> i8 {
        match self {
            Self::Decrement => -1,
            Self::Increment => 1,
        }
    }

    #[allow(dead_code)]
    pub(super) fn apply_u8(self, value: u8, step: u8, min: u8, max: u8) -> u8 {
        match self {
            Self::Decrement => value.saturating_sub(step).max(min),
            Self::Increment => value.saturating_add(step).min(max),
        }
    }
}

/// Shared Obsidian Cinema section container card with title and optional
/// 1-line muted subtitle.
#[allow(dead_code)]
pub(super) fn section_card(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    add_contents: impl FnOnce(&mut Ui),
) {
    card_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.label(RichText::new(title).font(ui_semibold(13.0)).color(TEXT));
        if let Some(sub) = subtitle {
            ui.label(RichText::new(sub).font(ui_regular(11.5)).color(TEXT_MUTED));
        }
        ui.add_space(4.0);
        add_contents(ui);
    });
}

/// Shared Obsidian Cinema one-way toggle row: paints a crisp vector capsule
/// switch and returns `Some(!checked)` when activated while `enabled == true`.
#[allow(dead_code)]
pub(super) fn toggle_row(
    ui: &mut Ui,
    label: &str,
    subtitle: Option<&str>,
    checked: bool,
    enabled: bool,
) -> Option<bool> {
    let mut toggled = None;
    let fill = if enabled { SURFACE_ELEVATED } else { SURFACE };
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new(label)
                            .font(ui_medium(13.0))
                            .color(if enabled { TEXT } else { TEXT_MUTED }),
                    );
                    if let Some(sub) = subtitle {
                        ui.label(RichText::new(sub).font(ui_regular(11.5)).color(TEXT_MUTED));
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let sense = if enabled {
                        Sense::CLICK | Sense::FOCUSABLE
                    } else {
                        Sense::hover()
                    };
                    let (rect, response) = ui.allocate_exact_size(Vec2::new(34.0, 18.0), sense);
                    let track_fill = if !enabled {
                        SURFACE
                    } else if checked {
                        READY
                    } else {
                        RAISED
                    };
                    let track_stroke = if response.has_focus() {
                        Stroke::new(1.5, FOCUS_RING)
                    } else if enabled && response.hovered() {
                        Stroke::new(1.0, HAIRLINE_STRONG)
                    } else {
                        Stroke::new(1.0, HAIRLINE)
                    };
                    ui.painter().rect(
                        rect,
                        CornerRadius::same(9),
                        track_fill,
                        track_stroke,
                        StrokeKind::Inside,
                    );
                    let knob_x = if checked {
                        rect.right() - 9.0
                    } else {
                        rect.left() + 9.0
                    };
                    let knob_color = if !enabled {
                        TEXT_MUTED
                    } else if checked {
                        CANVAS
                    } else {
                        TEXT_SECONDARY
                    };
                    ui.painter()
                        .circle_filled(Pos2::new(knob_x, rect.center().y), 6.0, knob_color);

                    let keyboard_activate = enabled
                        && response.has_focus()
                        && ui.input(|i| {
                            i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Enter)
                        });
                    if enabled && (response.clicked() || keyboard_activate) {
                        toggled = Some(!checked);
                    }
                });
            });
        });
    toggled
}

/// Shared Obsidian Cinema compact stepper row (`-` / value / `+`) returning
/// [`StepperDelta`] when a bound-enabled step button is activated.
#[allow(dead_code)]
pub(super) fn stepper_row(
    ui: &mut Ui,
    label: &str,
    value_label: &str,
    can_decrement: bool,
    can_increment: bool,
    enabled: bool,
) -> Option<StepperDelta> {
    let mut delta = None;
    let fill = if enabled { SURFACE_ELEVATED } else { SURFACE };
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, HAIRLINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(label)
                        .font(ui_medium(13.0))
                        .color(if enabled { TEXT } else { TEXT_MUTED }),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let plus = ui.add_enabled(
                        enabled && can_increment,
                        egui::Button::new(RichText::new("+").font(mono_medium(13.0)).color(TEXT))
                            .fill(RAISED)
                            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(26.0, 24.0)),
                    );
                    paint_focus_ring(ui, &plus);
                    if plus.clicked() {
                        delta = Some(StepperDelta::Increment);
                    }
                    ui.label(
                        RichText::new(value_label)
                            .font(mono_medium(12.5))
                            .color(if enabled { TEXT } else { TEXT_MUTED }),
                    );
                    let minus = ui.add_enabled(
                        enabled && can_decrement,
                        egui::Button::new(RichText::new("-").font(mono_medium(13.0)).color(TEXT))
                            .fill(RAISED)
                            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
                            .corner_radius(CornerRadius::same(6))
                            .min_size(Vec2::new(26.0, 24.0)),
                    );
                    paint_focus_ring(ui, &minus);
                    if minus.clicked() {
                        delta = Some(StepperDelta::Decrement);
                    }
                });
            });
        });
    delta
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
    fn stepper_delta_clamps_within_bounds() {
        assert_eq!(StepperDelta::Decrement.signed_step(), -1);
        assert_eq!(StepperDelta::Increment.signed_step(), 1);
        assert_eq!(StepperDelta::Decrement.apply_u8(5, 1, 5, 25), 5);
        assert_eq!(StepperDelta::Decrement.apply_u8(12, 1, 5, 25), 11);
        assert_eq!(StepperDelta::Increment.apply_u8(25, 1, 5, 25), 25);
        assert_eq!(StepperDelta::Increment.apply_u8(12, 1, 5, 25), 13);
    }

    #[test]
    fn section_card_toggle_row_and_stepper_row_render_cleanly() {
        let ctx = egui::Context::default();
        super::super::theme::apply_couch_theme(&ctx);
        let mut toggle_enabled_result = None;
        let mut toggle_disabled_result = None;
        let mut stepper_result = None;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                section_card(ui, "Core Clarity", Some("Subtle per-pixel controls"), |ui| {
                    toggle_enabled_result = toggle_row(
                        ui,
                        "16x Anisotropic Filtering",
                        Some("Crisp roads and floors"),
                        true,
                        true,
                    );
                    toggle_disabled_result = toggle_row(
                        ui,
                        "Remaster Lighting",
                        Some("Requires hardware backend"),
                        false,
                        false,
                    );
                    stepper_result = stepper_row(ui, "Deadzone", "15%", true, true, true);
                });
            });
        });
        output.textures_delta.clear();
        assert!(!output.shapes.is_empty());
        assert_eq!(toggle_enabled_result, None);
        assert_eq!(toggle_disabled_result, None);
        assert_eq!(stepper_result, None);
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
}
