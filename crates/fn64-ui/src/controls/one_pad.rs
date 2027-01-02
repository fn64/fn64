//! Concept 1 ("One Pad") and Concept 4 ("Side Rail") vector controller painter.
//!
//! Draws ONE large, sculpted silhouette of the player's actual controller
//! (DualSense, Xbox, Switch Pro, NSO N64, 6-Button, Generic, or QWERTY
//! Keyboard) wearing the active N64 buttons painted directly onto its physical
//! controls (Blue A, Green B, Red S, Yellow C arrows / right-stick C-compass,
//! Silver L/R/Z/D-Pad).

use egui::epaint::{Mesh, Vertex, WHITE_UV};
use egui::{Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Shape, Stroke, Ui, Vec2};

use crate::controls::glyphs::paint_direction_triangle;
use crate::controls::model::{ControllerProfile, PhysicalButton};
use crate::couch::theme::{display_font, ui_medium, ui_semibold, TEXT, TEXT_MUTED};
use crate::model::{BindTarget, N64Button, StickDir};

fn paint_arrow_triangle(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    dir: (f32, f32),
    color: Color32,
) {
    paint_direction_triangle(painter, center, radius, Vec2::new(dir.0, dir.1), color);
}

const PAD_BODY: Color32 = Color32::from_rgb(0x1B, 0x20, 0x2C);
const PAD_STROKE: Color32 = Color32::from_rgb(0x2E, 0x36, 0x48);
const PAD_WELL: Color32 = Color32::from_rgb(0x23, 0x29, 0x39);
const PAD_SOCKET: Color32 = Color32::from_rgb(0x10, 0x13, 0x1B);
const PAD_UNMAPPED: Color32 = Color32::from_rgb(0x28, 0x2F, 0x40);
const PAD_UNMAPPED_STROKE: Color32 = Color32::from_rgb(0x36, 0x3F, 0x54);

const N64_BLUE: Color32 = Color32::from_rgb(0x2B, 0x6E, 0xF2);
const N64_GREEN: Color32 = Color32::from_rgb(0x18, 0xA3, 0x52);
const N64_RED: Color32 = Color32::from_rgb(0xDC, 0x26, 0x26);
const N64_GOLD: Color32 = Color32::from_rgb(0xF5, 0xB8, 0x1A);
const N64_SILVER: Color32 = Color32::from_rgb(0xC8, 0xD0, 0xDC);
const DARK_INK: Color32 = Color32::from_rgb(0x10, 0x13, 0x1A);
const IVORY: Color32 = Color32::from_rgb(0xF2, 0xF4, 0xF8);

/// Inputs for rendering the One Pad controller (or Keyboard) illustration.
#[derive(Debug, Clone, Copy)]
pub struct OnePadVisualSpec<'a> {
    pub profile: ControllerProfile,
    /// Effective (or live-previewed) `[N64Button::index()] -> PhysicalButton`.
    pub pad_buttons: [Option<PhysicalButton>; 14],
    /// Effective keyboard key labels (`[N64Button::index()]`) for Keyboard mode.
    pub key_labels: [Option<&'a str>; 14],
    /// Effective stick key labels (`[Up, Down, Left, Right]`) for Keyboard mode.
    pub stick_key_labels: [Option<&'a str>; 4],
    pub raw_stick: (f32, f32),
    pub raw_right_stick: (f32, f32),
    pub live_physical_buttons: u32,
    /// Bitmask of [`PhysicalButton::bit`] entries to outline with a crisp ivory ring
    /// (used for Change a button swap preview and Keep this layout).
    pub highlighted_physicals: u32,
    /// Dim all non-highlighted buttons so swapped controls stand out immediately.
    pub dim_unhighlighted: bool,
    /// When true, clicking a physical button on the silhouette returns it.
    pub interactive_pick: bool,
    /// Compact mode for the in-game Side Rail mini pad.
    pub compact: bool,
}

/// Result returned by [`draw_one_pad`] for click interactions.
#[derive(Debug, Default, Clone, Copy)]
pub struct OnePadInteraction {
    pub clicked_physical: Option<PhysicalButton>,
    pub clicked_key_target: Option<BindTarget>,
}

/// Draw the One Pad controller (or Keyboard) illustration inside `rect`.
pub fn draw_one_pad(
    ui: &mut Ui,
    rect: Rect,
    spec: &OnePadVisualSpec<'_>,
) -> OnePadInteraction {
    if spec.profile == ControllerProfile::Keyboard {
        return draw_keyboard_pad(ui, rect, spec);
    }

    let mut out = OnePadInteraction::default();
    let painter = ui.painter().clone();

    // Shoulder pill row sits cleanly above the sculpted body.
    let top_h = if spec.compact {
        (rect.height() * 0.24).clamp(32.0, 48.0)
    } else {
        (rect.height() * 0.22).clamp(62.0, 96.0)
    };
    let shoulder_rect = Rect::from_min_max(
        rect.min,
        Pos2::new(rect.max.x, rect.min.y + top_h),
    );
    let body_area = Rect::from_min_max(
        Pos2::new(rect.min.x, shoulder_rect.max.y + if spec.compact { 4.0 } else { 8.0 }),
        rect.max,
    );

    // Maintain ideal controller aspect ratio centered inside `body_area`.
    let aspect = match spec.profile {
        ControllerProfile::NsoN64 => 1.38,
        ControllerProfile::SixButton => 1.72,
        _ => 1.54,
    };
    let mut bw = body_area.width();
    let mut bh = bw / aspect;
    if bh > body_area.height() {
        bh = body_area.height();
        bw = bh * aspect;
    }
    let body_rect = Rect::from_center_size(body_area.center(), Vec2::new(bw, bh));

    // 1. Shoulder & Trigger Pills above the body.
    draw_shoulder_pills(ui, &painter, shoulder_rect, body_rect, spec, &mut out);

    // 2. Sculpted controller silhouette + internal hardware details + N64 buttons.
    match spec.profile {
        ControllerProfile::PlayStation => {
            draw_dualsense(ui, &painter, body_rect, spec, &mut out);
        }
        ControllerProfile::Xbox | ControllerProfile::GenericGamepad => {
            draw_xbox(ui, &painter, body_rect, spec, &mut out);
        }
        ControllerProfile::SwitchPro => {
            draw_switch_pro(ui, &painter, body_rect, spec, &mut out);
        }
        ControllerProfile::NsoN64 => {
            draw_nso_n64(ui, &painter, body_rect, spec, &mut out);
        }
        ControllerProfile::SixButton => {
            draw_six_button(ui, &painter, body_rect, spec, &mut out);
        }
        ControllerProfile::Keyboard => {}
    }

    out
}

/// Which N64 button is currently assigned to physical control `phys`?
fn n64_for_physical(spec: &OnePadVisualSpec<'_>, phys: PhysicalButton) -> Option<N64Button> {
    spec.pad_buttons
        .iter()
        .enumerate()
        .find_map(|(idx, &mapped)| (mapped == Some(phys)).then_some(N64Button::ALL[idx]))
}

/// True when any of the 4 N64 C-buttons are driven by the right stick (unbound
/// digitally or explicitly mapped to RightStick*).
fn right_stick_drives_c(spec: &OnePadVisualSpec<'_>) -> bool {
    [
        N64Button::CUp,
        N64Button::CDown,
        N64Button::CLeft,
        N64Button::CRight,
    ]
    .iter()
    .any(|&b| {
        spec.pad_buttons[b.index()]
            .is_none_or(PhysicalButton::is_right_stick)
    })
}

fn n64_button_style(btn: N64Button) -> (Color32, Color32, &'static str) {
    match btn {
        N64Button::A => (N64_BLUE, Color32::WHITE, "A"),
        N64Button::B => (N64_GREEN, Color32::WHITE, "B"),
        N64Button::Start => (N64_RED, Color32::WHITE, "S"),
        N64Button::Z => (N64_SILVER, DARK_INK, "Z"),
        N64Button::L => (N64_SILVER, DARK_INK, "L"),
        N64Button::R => (N64_SILVER, DARK_INK, "R"),
        N64Button::CUp => (N64_GOLD, DARK_INK, ""),
        N64Button::CDown => (N64_GOLD, DARK_INK, ""),
        N64Button::CLeft => (N64_GOLD, DARK_INK, ""),
        N64Button::CRight => (N64_GOLD, DARK_INK, ""),
        N64Button::DUp => (N64_SILVER, DARK_INK, ""),
        N64Button::DDown => (N64_SILVER, DARK_INK, ""),
        N64Button::DLeft => (N64_SILVER, DARK_INK, ""),
        N64Button::DRight => (N64_SILVER, DARK_INK, ""),
    }
}

fn n64_arrow_dir(btn: N64Button) -> Option<(f32, f32)> {
    match btn {
        N64Button::CUp | N64Button::DUp => Some((0.0, -1.0)),
        N64Button::CDown | N64Button::DDown => Some((0.0, 1.0)),
        N64Button::CLeft | N64Button::DLeft => Some((-1.0, 0.0)),
        N64Button::CRight | N64Button::DRight => Some((1.0, 0.0)),
        _ => None,
    }
}

fn dim_color(color: Color32, factor: f32) -> Color32 {
    let bg = PAD_BODY;
    let lerp = |a: u8, b: u8| -> u8 {
        (a as f32 + (b as f32 - a as f32) * (1.0 - factor))
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(
        lerp(color.r(), bg.r()),
        lerp(color.g(), bg.g()),
        lerp(color.b(), bg.b()),
    )
}

fn draw_shoulder_pills(
    ui: &mut Ui,
    painter: &egui::Painter,
    shoulder_rect: Rect,
    body_rect: Rect,
    spec: &OnePadVisualSpec<'_>,
    out: &mut OnePadInteraction,
) {
    let pill_w = (body_rect.width() * if spec.compact { 0.24 } else { 0.205 }).clamp(46.0, 118.0);
    let pill_h = if spec.compact {
        (shoulder_rect.height() * 0.42).clamp(13.0, 18.0)
    } else {
        (shoulder_rect.height() * 0.39).clamp(24.0, 34.0)
    };
    let row_gap = if spec.compact { 4.0 } else { 8.0 };
    let total_h = pill_h * 2.0 + row_gap;
    let top_y = shoulder_rect.max.y - total_h - if spec.compact { 2.0 } else { 6.0 };
    let bot_y = top_y + pill_h + row_gap;

    let left_x = body_rect.left() + body_rect.width() * 0.21;
    let right_x = body_rect.right() - body_rect.width() * 0.21;

    let (lt_lbl, lb_lbl, rt_lbl, rb_lbl) = match spec.profile {
        ControllerProfile::PlayStation => ("L2", "L1", "R2", "R1"),
        ControllerProfile::Xbox => ("LT", "LB", "RT", "RB"),
        ControllerProfile::SwitchPro => ("ZL", "L", "ZR", "R"),
        ControllerProfile::NsoN64 => ("Z", "L", "ZR", "R"),
        ControllerProfile::SixButton => ("L2", "L", "R2", "R"),
        _ => ("L2", "L1", "R2", "R1"),
    };

    let pills = [
        (
            PhysicalButton::LeftTrigger,
            lt_lbl,
            Rect::from_center_size(Pos2::new(left_x, top_y + pill_h * 0.5), Vec2::new(pill_w, pill_h)),
            true,
        ),
        (
            PhysicalButton::LeftBumper,
            lb_lbl,
            Rect::from_center_size(Pos2::new(left_x, bot_y + pill_h * 0.5), Vec2::new(pill_w, pill_h)),
            true,
        ),
        (
            PhysicalButton::RightTrigger,
            rt_lbl,
            Rect::from_center_size(Pos2::new(right_x, top_y + pill_h * 0.5), Vec2::new(pill_w, pill_h)),
            false,
        ),
        (
            PhysicalButton::RightBumper,
            rb_lbl,
            Rect::from_center_size(Pos2::new(right_x, bot_y + pill_h * 0.5), Vec2::new(pill_w, pill_h)),
            false,
        ),
    ];

    let side_font = ui_medium(if spec.compact { 9.5 } else { 12.5 });
    for (phys, side_label, prect, label_left) in pills {
        // Side label (`L2`, `L1`, `R2`, `R1`)
        if !spec.compact {
            let highlighted = (spec.highlighted_physicals & phys.bit()) != 0;
            let text_col = if highlighted { IVORY } else { TEXT_MUTED };
            if label_left {
                painter.text(
                    Pos2::new(prect.left() - 10.0, prect.center().y),
                    Align2::RIGHT_CENTER,
                    side_label,
                    side_font.clone(),
                    text_col,
                );
            } else {
                painter.text(
                    Pos2::new(prect.right() + 10.0, prect.center().y),
                    Align2::LEFT_CENTER,
                    side_label,
                    side_font.clone(),
                    text_col,
                );
            }
        }
        draw_pill_control(ui, painter, prect, phys, spec, out);
    }
}

fn draw_pill_control(
    ui: &mut Ui,
    painter: &egui::Painter,
    rect: Rect,
    phys: PhysicalButton,
    spec: &OnePadVisualSpec<'_>,
    out: &mut OnePadInteraction,
) {
    let mapped = n64_for_physical(spec, phys);
    let highlighted = (spec.highlighted_physicals & phys.bit()) != 0;
    let live = (spec.live_physical_buttons & phys.bit()) != 0;
    let dimmed = spec.dim_unhighlighted && !highlighted && !live;

    let mut hovered = false;
    if spec.interactive_pick {
        let resp = ui.interact(
            rect.expand(4.0),
            ui.id().with(("onepad-pill", phys)),
            Sense::click(),
        );
        hovered = resp.hovered();
        if resp.clicked() {
            out.clicked_physical = Some(phys);
        }
    }

    let (base_fill, base_ink, text) = match mapped {
        Some(btn) => n64_button_style(btn),
        None => (PAD_UNMAPPED, TEXT_MUTED, ""),
    };
    let fill = if dimmed { dim_color(base_fill, 0.34) } else { base_fill };
    let ink = if dimmed { dim_color(base_ink, 0.40) } else { base_ink };
    let radius = (rect.height() * 0.5).round() as u8;

    if highlighted || live || hovered {
        let ring_col = if highlighted || live { IVORY } else { TEXT_MUTED };
        painter.rect_stroke(
            rect.expand(if spec.compact { 2.5 } else { 4.5 }),
            CornerRadius::same(radius.saturating_add(4)),
            Stroke::new(if spec.compact { 1.8 } else { 2.4 }, ring_col),
            egui::StrokeKind::Outside,
        );
    }

    painter.rect(
        rect,
        CornerRadius::same(radius),
        fill,
        if mapped.is_none() {
            Stroke::new(1.0, PAD_UNMAPPED_STROKE)
        } else {
            Stroke::NONE
        },
        egui::StrokeKind::Inside,
    );

    if let Some(btn) = mapped {
        if let Some(dir) = n64_arrow_dir(btn) {
            paint_arrow_triangle(painter, rect.center(), rect.height() * 0.28, dir, ink);
        } else {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                text,
                display_font(if spec.compact { 10.5 } else { 15.0 }),
                ink,
            );
        }
    }
}

fn draw_round_control(
    ui: &mut Ui,
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    phys: PhysicalButton,
    spec: &OnePadVisualSpec<'_>,
    out: &mut OnePadInteraction,
) {
    let mapped = n64_for_physical(spec, phys);
    let highlighted = (spec.highlighted_physicals & phys.bit()) != 0;
    let live = (spec.live_physical_buttons & phys.bit()) != 0;
    let dimmed = spec.dim_unhighlighted && !highlighted && !live;

    let mut hovered = false;
    if spec.interactive_pick {
        let hit = Rect::from_center_size(center, Vec2::splat(radius * 2.3));
        let resp = ui.interact(hit, ui.id().with(("onepad-btn", phys)), Sense::click());
        hovered = resp.hovered();
        if resp.clicked() {
            out.clicked_physical = Some(phys);
        }
    }

    let (base_fill, base_ink, text) = match mapped {
        Some(btn) => n64_button_style(btn),
        None => (PAD_UNMAPPED, TEXT_MUTED, ""),
    };
    let fill = if dimmed { dim_color(base_fill, 0.30) } else { base_fill };
    let ink = if dimmed { dim_color(base_ink, 0.38) } else { base_ink };

    if highlighted || live || hovered {
        let ring_col = if highlighted || live { IVORY } else { TEXT_MUTED };
        painter.circle_stroke(
            center,
            radius + if spec.compact { 2.5 } else { 4.5 },
            Stroke::new(if spec.compact { 1.8 } else { 2.4 }, ring_col),
        );
    }

    painter.circle_filled(center, radius, fill);
    if mapped.is_none() {
        painter.circle_stroke(center, radius, Stroke::new(1.0, PAD_UNMAPPED_STROKE));
    }

    if let Some(btn) = mapped {
        if let Some(dir) = n64_arrow_dir(btn) {
            paint_arrow_triangle(painter, center, radius * 0.44, dir, ink);
        } else {
            let font_sz = (radius * 1.05).clamp(8.5, 22.0);
            painter.text(center, Align2::CENTER_CENTER, text, display_font(font_sz), ink);
        }
    }
}

/// Geometry and live/highlight state for one directional arm of a D-pad cross.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DpadArmLayout {
    pub button: PhysicalButton,
    pub rect: Rect,
    pub corner_radius: CornerRadius,
    pub arrow_center: Pos2,
    pub arrow_dir: (f32, f32),
    pub live: bool,
    pub highlighted: bool,
}

/// Compute the 4 pairwise-disjoint directional arm rectangles and independent
/// live/highlight flags for a D-pad cross centered at `center`.
pub(crate) fn compute_dpad_arms(
    center: Pos2,
    arm_half: f32,
    live_physical_buttons: u32,
    highlighted_physicals: u32,
) -> [DpadArmLayout; 4] {
    let thick = arm_half * 0.66;
    let half_thick = thick * 0.5;
    let cr = (thick * 0.22).round().max(2.0) as u8;
    let arrow_dist = (half_thick + arm_half) * 0.5;

    let arm = |button: PhysicalButton,
               rect: Rect,
               corner_radius: CornerRadius,
               arrow_center: Pos2,
               arrow_dir: (f32, f32)| {
        let bit = button.bit();
        DpadArmLayout {
            button,
            rect,
            corner_radius,
            arrow_center,
            arrow_dir,
            live: (live_physical_buttons & bit) != 0,
            highlighted: (highlighted_physicals & bit) != 0,
        }
    };

    [
        arm(
            PhysicalButton::DPadUp,
            Rect::from_min_max(
                Pos2::new(center.x - half_thick, center.y - arm_half),
                Pos2::new(center.x + half_thick, center.y - half_thick),
            ),
            CornerRadius {
                nw: cr,
                ne: cr,
                sw: 0,
                se: 0,
            },
            Pos2::new(center.x, center.y - arrow_dist),
            (0.0, -1.0),
        ),
        arm(
            PhysicalButton::DPadDown,
            Rect::from_min_max(
                Pos2::new(center.x - half_thick, center.y + half_thick),
                Pos2::new(center.x + half_thick, center.y + arm_half),
            ),
            CornerRadius {
                nw: 0,
                ne: 0,
                sw: cr,
                se: cr,
            },
            Pos2::new(center.x, center.y + arrow_dist),
            (0.0, 1.0),
        ),
        arm(
            PhysicalButton::DPadLeft,
            Rect::from_min_max(
                Pos2::new(center.x - arm_half, center.y - half_thick),
                Pos2::new(center.x - half_thick, center.y + half_thick),
            ),
            CornerRadius {
                nw: cr,
                ne: 0,
                sw: cr,
                se: 0,
            },
            Pos2::new(center.x - arrow_dist, center.y),
            (-1.0, 0.0),
        ),
        arm(
            PhysicalButton::DPadRight,
            Rect::from_min_max(
                Pos2::new(center.x + half_thick, center.y - half_thick),
                Pos2::new(center.x + arm_half, center.y + half_thick),
            ),
            CornerRadius {
                nw: 0,
                ne: cr,
                sw: 0,
                se: cr,
            },
            Pos2::new(center.x + arrow_dist, center.y),
            (1.0, 0.0),
        ),
    ]
}

fn draw_dpad_cross(
    ui: &mut Ui,
    painter: &egui::Painter,
    center: Pos2,
    arm_half: f32,
    spec: &OnePadVisualSpec<'_>,
    out: &mut OnePadInteraction,
) {
    let thick = arm_half * 0.66;
    let arms = compute_dpad_arms(
        center,
        arm_half,
        spec.live_physical_buttons,
        spec.highlighted_physicals,
    );
    let any_live = arms.iter().any(|arm| arm.live);

    // Paint the neutral base cross first; step it back slightly while any arm is
    // actively pressed so lit arm(s) pop unmistakably (including diagonals).
    let base_col = if spec.dim_unhighlighted {
        dim_color(N64_SILVER, 0.30)
    } else if any_live {
        dim_color(N64_SILVER, 0.68)
    } else {
        N64_SILVER
    };

    let v_rect = Rect::from_center_size(center, Vec2::new(thick, arm_half * 2.0));
    let h_rect = Rect::from_center_size(center, Vec2::new(arm_half * 2.0, thick));
    let cr = CornerRadius::same((thick * 0.22).round().max(2.0) as u8);
    painter.rect_filled(v_rect, cr, base_col);
    painter.rect_filled(h_rect, cr, base_col);

    // Subtle center pivot dimple separates the four directional arms visually.
    let hub_col = if spec.dim_unhighlighted {
        dim_color(PAD_WELL, 0.45)
    } else {
        dim_color(base_col, 0.72)
    };
    painter.circle_filled(center, (thick * 0.22).max(2.0), hub_col);

    let arrow_radius = (thick * 0.24).clamp(2.4, 7.5);
    let idle_arrow_col = Color32::from_rgba_unmultiplied(DARK_INK.r(), DARK_INK.g(), DARK_INK.b(), 65);
    let ring_width = if spec.compact { 1.4 } else { 2.2 };

    for arm in arms {
        let mut hovered = false;
        if spec.interactive_pick {
            let resp = ui.interact(
                arm.rect,
                ui.id().with(("onepad-dpad", arm.button)),
                Sense::click(),
            );
            hovered = resp.hovered();
            if resp.clicked() {
                out.clicked_physical = Some(arm.button);
            }
        }

        // Keep arm highlight strokes strictly inside each disjoint arm rect at
        // both full and compact sizes so lit strokes never cross into unpressed arms.
        let stroke_rect = arm.rect;
        let stroke_kind = egui::StrokeKind::Inside;

        if arm.live {
            painter.rect_filled(arm.rect, arm.corner_radius, IVORY);
            painter.rect_stroke(
                stroke_rect,
                arm.corner_radius,
                Stroke::new(ring_width, IVORY),
                stroke_kind,
            );
            paint_arrow_triangle(painter, arm.arrow_center, arrow_radius, arm.arrow_dir, DARK_INK);
        } else if arm.highlighted {
            painter.rect_filled(arm.rect, arm.corner_radius, N64_SILVER);
            painter.rect_stroke(
                stroke_rect,
                arm.corner_radius,
                Stroke::new(ring_width, IVORY),
                stroke_kind,
            );
            paint_arrow_triangle(painter, arm.arrow_center, arrow_radius, arm.arrow_dir, DARK_INK);
        } else {
            if hovered {
                painter.rect_stroke(
                    stroke_rect,
                    arm.corner_radius,
                    Stroke::new(ring_width, TEXT_MUTED),
                    stroke_kind,
                );
            }
            if !spec.compact && !spec.dim_unhighlighted {
                paint_arrow_triangle(
                    painter,
                    arm.arrow_center,
                    arrow_radius * 0.85,
                    arm.arrow_dir,
                    idle_arrow_col,
                );
            }
        }
    }
}

fn draw_left_stick(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    raw_stick: (f32, f32),
    dimmed: bool,
) {
    painter.circle_filled(center, radius * 1.18, PAD_SOCKET);
    let max_travel = radius * 0.42;
    let tip = Pos2::new(
        center.x + raw_stick.0.clamp(-1.0, 1.0) * max_travel,
        center.y - raw_stick.1.clamp(-1.0, 1.0) * max_travel,
    );
    let outer = if dimmed { dim_color(N64_SILVER, 0.30) } else { N64_SILVER };
    let inner = if dimmed {
        dim_color(Color32::from_rgb(0xB4, 0xBC, 0xC9), 0.30)
    } else {
        Color32::from_rgb(0xB4, 0xBC, 0xC9)
    };
    painter.circle_filled(tip, radius * 0.92, outer);
    painter.circle_stroke(
        tip,
        radius * 0.64,
        Stroke::new((radius * 0.08).max(1.0), inner),
    );
}

fn draw_right_stick(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    spec: &OnePadVisualSpec<'_>,
) {
    painter.circle_filled(center, radius * 1.18, PAD_SOCKET);
    let c_mode = right_stick_drives_c(spec);
    let active = spec.raw_right_stick.0.hypot(spec.raw_right_stick.1) > 0.25;
    let dimmed = spec.dim_unhighlighted && !active;

    let max_travel = radius * 0.36;
    let tip = Pos2::new(
        center.x + spec.raw_right_stick.0.clamp(-1.0, 1.0) * max_travel,
        center.y - spec.raw_right_stick.1.clamp(-1.0, 1.0) * max_travel,
    );

    if c_mode {
        let gold = if dimmed { dim_color(N64_GOLD, 0.32) } else { N64_GOLD };
        let ink = if dimmed { dim_color(DARK_INK, 0.42) } else { DARK_INK };
        if active {
            painter.circle_stroke(tip, radius * 1.12, Stroke::new(2.2, IVORY));
        }
        painter.circle_filled(tip, radius * 0.96, gold);
        let arrow_off = radius * 0.52;
        let arrow_sz = radius * 0.23;
        paint_arrow_triangle(painter, Pos2::new(tip.x, tip.y - arrow_off), arrow_sz, (0.0, -1.0), ink);
        paint_arrow_triangle(painter, Pos2::new(tip.x, tip.y + arrow_off), arrow_sz, (0.0, 1.0), ink);
        paint_arrow_triangle(painter, Pos2::new(tip.x - arrow_off, tip.y), arrow_sz, (-1.0, 0.0), ink);
        paint_arrow_triangle(painter, Pos2::new(tip.x + arrow_off, tip.y), arrow_sz, (1.0, 0.0), ink);
    } else {
        let cap = if dimmed { dim_color(PAD_UNMAPPED, 0.4) } else { PAD_UNMAPPED };
        painter.circle_filled(tip, radius * 0.90, cap);
        painter.circle_stroke(tip, radius * 0.60, Stroke::new(1.2, PAD_STROKE));
    }
}

/// Draw a smooth DualSense controller silhouette wearing N64 controls.
fn draw_dualsense(
    ui: &mut Ui,
    painter: &egui::Painter,
    rect: Rect,
    spec: &OnePadVisualSpec<'_>,
    out: &mut OnePadInteraction,
) {
    let pt = |nx: f32, ny: f32| {
        Pos2::new(rect.left() + nx * rect.width(), rect.top() + ny * rect.height())
    };
    let outline = sample_closed_beziers(&[
        // Top bridge (left shoulder -> right shoulder)
        (pt(0.22, 0.04), pt(0.36, 0.02), pt(0.64, 0.02), pt(0.78, 0.04)),
        // Right shoulder curve down into right grip outer wall
        (pt(0.78, 0.04), pt(0.89, 0.06), pt(0.95, 0.28), pt(0.985, 0.66)),
        // Right grip bottom rounded tip
        (pt(0.985, 0.66), pt(1.005, 0.88), pt(0.93, 1.00), pt(0.84, 0.985)),
        // Right grip inner wall up to bottom center bridge
        (pt(0.84, 0.985), pt(0.77, 0.965), pt(0.75, 0.80), pt(0.69, 0.72)),
        // Center bottom bridge
        (pt(0.69, 0.72), pt(0.60, 0.71), pt(0.40, 0.71), pt(0.31, 0.72)),
        // Left grip inner wall down to left grip tip
        (pt(0.31, 0.72), pt(0.25, 0.80), pt(0.23, 0.965), pt(0.16, 0.985)),
        // Left grip bottom rounded tip
        (pt(0.16, 0.985), pt(0.07, 1.00), pt(-0.005, 0.88), pt(0.015, 0.66)),
        // Left grip outer wall up to left shoulder
        (pt(0.015, 0.66), pt(0.05, 0.28), pt(0.11, 0.06), pt(0.22, 0.04)),
    ], 12);
    paint_smooth_body(painter, &outline, spec.compact);

    // Center touchpad
    let tp = Rect::from_min_max(pt(0.355, 0.07), pt(0.645, 0.34));
    painter.rect_filled(tp, CornerRadius::same(if spec.compact { 4 } else { 9 }), PAD_WELL);

    // Subtle Create dot (left of touchpad) & PS Home dot (bottom center)
    let dot_r = (rect.width() * 0.014).max(2.5);
    painter.circle_filled(pt(0.30, 0.145), dot_r, PAD_UNMAPPED);
    painter.circle_filled(pt(0.50, 0.56), dot_r * 1.25, PAD_UNMAPPED);

    // Red Start (`Options` position, right of touchpad — matching v2 comp!)
    let start_r = (rect.width() * 0.029).clamp(6.0, 18.0);
    draw_round_control(ui, painter, pt(0.70, 0.145), start_r, PhysicalButton::Start, spec, out);

    // Left D-Pad
    let dpad_arm = (rect.width() * 0.072).clamp(13.0, 44.0);
    draw_dpad_cross(ui, painter, pt(0.195, 0.315), dpad_arm, spec, out);

    // Symmetric Analog Sticks
    let stick_r = (rect.width() * 0.066).clamp(12.0, 40.0);
    draw_left_stick(
        painter,
        pt(0.355, 0.545),
        stick_r,
        spec.raw_stick,
        spec.dim_unhighlighted,
    );
    draw_right_stick(painter, pt(0.645, 0.545), stick_r, spec);

    // Right 4 Face Buttons (diamond)
    let face_r = (rect.width() * 0.044).clamp(8.0, 26.5);
    let fc = pt(0.805, 0.315);
    let fd = rect.width() * 0.072;
    draw_round_control(ui, painter, Pos2::new(fc.x, fc.y - fd), face_r, PhysicalButton::North, spec, out);
    draw_round_control(ui, painter, Pos2::new(fc.x + fd, fc.y), face_r, PhysicalButton::East, spec, out);
    draw_round_control(ui, painter, Pos2::new(fc.x, fc.y + fd), face_r, PhysicalButton::South, spec, out);
    draw_round_control(ui, painter, Pos2::new(fc.x - fd, fc.y), face_r, PhysicalButton::West, spec, out);
}

/// Draw a smooth Xbox Wireless controller silhouette wearing N64 controls.
fn draw_xbox(
    ui: &mut Ui,
    painter: &egui::Painter,
    rect: Rect,
    spec: &OnePadVisualSpec<'_>,
    out: &mut OnePadInteraction,
) {
    let pt = |nx: f32, ny: f32| {
        Pos2::new(rect.left() + nx * rect.width(), rect.top() + ny * rect.height())
    };
    let outline = sample_closed_beziers(&[
        (pt(0.20, 0.06), pt(0.38, 0.01), pt(0.62, 0.01), pt(0.80, 0.06)),
        (pt(0.80, 0.06), pt(0.92, 0.10), pt(0.97, 0.36), pt(0.985, 0.72)),
        (pt(0.985, 0.72), pt(0.995, 0.92), pt(0.91, 1.00), pt(0.81, 0.97)),
        (pt(0.81, 0.97), pt(0.73, 0.93), pt(0.72, 0.77), pt(0.66, 0.71)),
        (pt(0.66, 0.71), pt(0.58, 0.69), pt(0.42, 0.69), pt(0.34, 0.71)),
        (pt(0.34, 0.71), pt(0.28, 0.77), pt(0.27, 0.93), pt(0.19, 0.97)),
        (pt(0.19, 0.97), pt(0.09, 1.00), pt(0.005, 0.92), pt(0.015, 0.72)),
        (pt(0.015, 0.72), pt(0.03, 0.36), pt(0.08, 0.10), pt(0.20, 0.06)),
    ], 12);
    paint_smooth_body(painter, &outline, spec.compact);

    // Xbox Guide dome + View dot
    let guide_r = (rect.width() * 0.038).clamp(7.0, 20.0);
    painter.circle_filled(pt(0.50, 0.18), guide_r, PAD_WELL);
    painter.circle_stroke(pt(0.50, 0.18), guide_r, Stroke::new(1.2, PAD_STROKE));
    let dot_r = (rect.width() * 0.018).clamp(3.0, 9.0);
    painter.circle_filled(pt(0.415, 0.32), dot_r, PAD_UNMAPPED);

    // Menu = Start
    let start_r = (rect.width() * 0.029).clamp(6.0, 17.0);
    draw_round_control(ui, painter, pt(0.585, 0.32), start_r, PhysicalButton::Start, spec, out);

    // Asymmetric Xbox sticks: Left Stick upper-left, D-Pad lower-left, Right Stick lower-right
    let stick_r = (rect.width() * 0.066).clamp(12.0, 39.0);
    draw_left_stick(
        painter,
        pt(0.22, 0.30),
        stick_r,
        spec.raw_stick,
        spec.dim_unhighlighted,
    );
    let dpad_arm = (rect.width() * 0.066).clamp(12.0, 38.0);
    draw_dpad_cross(ui, painter, pt(0.355, 0.535), dpad_arm, spec, out);
    draw_right_stick(painter, pt(0.645, 0.535), stick_r, spec);

    // Right face diamond
    let face_r = (rect.width() * 0.044).clamp(8.0, 26.0);
    let fc = pt(0.79, 0.30);
    let fd = rect.width() * 0.070;
    draw_round_control(ui, painter, Pos2::new(fc.x, fc.y - fd), face_r, PhysicalButton::North, spec, out);
    draw_round_control(ui, painter, Pos2::new(fc.x + fd, fc.y), face_r, PhysicalButton::East, spec, out);
    draw_round_control(ui, painter, Pos2::new(fc.x, fc.y + fd), face_r, PhysicalButton::South, spec, out);
    draw_round_control(ui, painter, Pos2::new(fc.x - fd, fc.y), face_r, PhysicalButton::West, spec, out);
}

/// Draw a smooth Nintendo Switch Pro silhouette wearing N64 controls.
fn draw_switch_pro(
    ui: &mut Ui,
    painter: &egui::Painter,
    rect: Rect,
    spec: &OnePadVisualSpec<'_>,
    out: &mut OnePadInteraction,
) {
    let pt = |nx: f32, ny: f32| {
        Pos2::new(rect.left() + nx * rect.width(), rect.top() + ny * rect.height())
    };
    let outline = sample_closed_beziers(&[
        (pt(0.22, 0.05), pt(0.38, 0.02), pt(0.62, 0.02), pt(0.78, 0.05)),
        (pt(0.78, 0.05), pt(0.90, 0.09), pt(0.96, 0.34), pt(0.975, 0.70)),
        (pt(0.975, 0.70), pt(0.985, 0.90), pt(0.90, 0.99), pt(0.81, 0.965)),
        (pt(0.81, 0.965), pt(0.74, 0.93), pt(0.72, 0.76), pt(0.67, 0.70)),
        (pt(0.67, 0.70), pt(0.58, 0.69), pt(0.42, 0.69), pt(0.33, 0.70)),
        (pt(0.33, 0.70), pt(0.28, 0.76), pt(0.26, 0.93), pt(0.19, 0.965)),
        (pt(0.19, 0.965), pt(0.10, 0.99), pt(0.015, 0.90), pt(0.025, 0.70)),
        (pt(0.025, 0.70), pt(0.04, 0.34), pt(0.10, 0.09), pt(0.22, 0.05)),
    ], 12);
    paint_smooth_body(painter, &outline, spec.compact);

    // Subtle Switch Pro center faceplate accent
    let center_well = Rect::from_min_max(pt(0.37, 0.08), pt(0.63, 0.36));
    painter.rect_filled(center_well, CornerRadius::same(if spec.compact { 4 } else { 8 }), PAD_WELL);
    let dot_r = (rect.width() * 0.016).clamp(3.0, 8.0);
    painter.circle_filled(pt(0.41, 0.18), dot_r, PAD_UNMAPPED); // Minus
    painter.rect_filled(
        Rect::from_center_size(pt(0.43, 0.30), Vec2::splat(dot_r * 1.6)),
        CornerRadius::same(2),
        PAD_UNMAPPED,
    ); // Capture
    painter.circle_filled(pt(0.57, 0.30), dot_r * 1.2, PAD_UNMAPPED); // Home

    // Plus = Start
    let start_r = (rect.width() * 0.028).clamp(6.0, 17.0);
    draw_round_control(ui, painter, pt(0.59, 0.18), start_r, PhysicalButton::Start, spec, out);

    // Asymmetric sticks
    let stick_r = (rect.width() * 0.065).clamp(12.0, 38.0);
    draw_left_stick(
        painter,
        pt(0.22, 0.30),
        stick_r,
        spec.raw_stick,
        spec.dim_unhighlighted,
    );
    let dpad_arm = (rect.width() * 0.064).clamp(12.0, 36.0);
    draw_dpad_cross(ui, painter, pt(0.355, 0.535), dpad_arm, spec, out);
    draw_right_stick(painter, pt(0.645, 0.535), stick_r, spec);

    // Right face diamond
    let face_r = (rect.width() * 0.044).clamp(8.0, 26.0);
    let fc = pt(0.79, 0.30);
    let fd = rect.width() * 0.070;
    draw_round_control(ui, painter, Pos2::new(fc.x, fc.y - fd), face_r, PhysicalButton::North, spec, out);
    draw_round_control(ui, painter, Pos2::new(fc.x + fd, fc.y), face_r, PhysicalButton::East, spec, out);
    draw_round_control(ui, painter, Pos2::new(fc.x, fc.y + fd), face_r, PhysicalButton::South, spec, out);
    draw_round_control(ui, painter, Pos2::new(fc.x - fd, fc.y), face_r, PhysicalButton::West, spec, out);
}

/// Draw a smooth 3-prong NSO N64 trident silhouette wearing N64 controls.
fn draw_nso_n64(
    ui: &mut Ui,
    painter: &egui::Painter,
    rect: Rect,
    spec: &OnePadVisualSpec<'_>,
    out: &mut OnePadInteraction,
) {
    let pt = |nx: f32, ny: f32| {
        Pos2::new(rect.left() + nx * rect.width(), rect.top() + ny * rect.height())
    };
    let outline = sample_closed_beziers(&[
        // Top curve across shoulders
        (pt(0.18, 0.06), pt(0.36, 0.01), pt(0.64, 0.01), pt(0.82, 0.06)),
        // Right prong outer edge
        (pt(0.82, 0.06), pt(0.94, 0.14), pt(0.98, 0.48), pt(0.94, 0.86)),
        // Right prong tip
        (pt(0.94, 0.86), pt(0.91, 0.98), pt(0.81, 0.98), pt(0.78, 0.85)),
        // Inner right arch up into center prong
        (pt(0.78, 0.85), pt(0.75, 0.64), pt(0.66, 0.56), pt(0.60, 0.60)),
        // Center prong right wall -> tip -> left wall
        (pt(0.60, 0.60), pt(0.59, 0.84), pt(0.57, 1.00), pt(0.50, 1.00)),
        (pt(0.50, 1.00), pt(0.43, 1.00), pt(0.41, 0.84), pt(0.40, 0.60)),
        // Inner left arch down into left prong
        (pt(0.40, 0.60), pt(0.34, 0.56), pt(0.25, 0.64), pt(0.22, 0.85)),
        // Left prong tip
        (pt(0.22, 0.85), pt(0.19, 0.98), pt(0.09, 0.98), pt(0.06, 0.86)),
        // Left prong outer edge up to shoulder
        (pt(0.06, 0.86), pt(0.02, 0.48), pt(0.06, 0.14), pt(0.18, 0.06)),
    ], 10);
    paint_smooth_body(painter, &outline, spec.compact);

    // Left D-Pad
    let dpad_arm = (rect.width() * 0.072).clamp(12.0, 40.0);
    draw_dpad_cross(ui, painter, pt(0.20, 0.34), dpad_arm, spec, out);

    // Center Start + Center Analog Stick
    let start_r = (rect.width() * 0.036).clamp(7.0, 20.0);
    draw_round_control(ui, painter, pt(0.50, 0.25), start_r, PhysicalButton::Start, spec, out);

    let stick_r = (rect.width() * 0.066).clamp(12.0, 38.0);
    draw_left_stick(
        painter,
        pt(0.50, 0.55),
        stick_r,
        spec.raw_stick,
        spec.dim_unhighlighted,
    );

    // Right face: A (South), B (West), and 4 C buttons
    let ab_r = (rect.width() * 0.044).clamp(8.0, 25.0);
    let c_r = (rect.width() * 0.033).clamp(6.0, 19.0);
    draw_round_control(ui, painter, pt(0.75, 0.45), ab_r, PhysicalButton::South, spec, out);
    draw_round_control(ui, painter, pt(0.67, 0.34), ab_r, PhysicalButton::West, spec, out);
    let cc = pt(0.83, 0.27);
    let cd = rect.width() * 0.056;
    draw_round_control(ui, painter, Pos2::new(cc.x, cc.y - cd), c_r, PhysicalButton::North, spec, out);
    draw_round_control(ui, painter, Pos2::new(cc.x, cc.y + cd), c_r, PhysicalButton::East, spec, out);
    draw_round_control(ui, painter, Pos2::new(cc.x - cd, cc.y), c_r, PhysicalButton::LeftThumb, spec, out);
    draw_round_control(ui, painter, Pos2::new(cc.x + cd, cc.y), c_r, PhysicalButton::RightThumb, spec, out);
}

/// Draw a smooth 6-button controller silhouette (e.g. M30 / Saturn-style).
fn draw_six_button(
    ui: &mut Ui,
    painter: &egui::Painter,
    rect: Rect,
    spec: &OnePadVisualSpec<'_>,
    out: &mut OnePadInteraction,
) {
    let pt = |nx: f32, ny: f32| {
        Pos2::new(rect.left() + nx * rect.width(), rect.top() + ny * rect.height())
    };
    let outline = sample_closed_beziers(&[
        (pt(0.24, 0.08), pt(0.40, 0.04), pt(0.60, 0.04), pt(0.76, 0.08)),
        (pt(0.76, 0.08), pt(0.94, 0.14), pt(1.00, 0.38), pt(0.97, 0.66)),
        (pt(0.97, 0.66), pt(0.94, 0.90), pt(0.78, 0.98), pt(0.64, 0.92)),
        (pt(0.64, 0.92), pt(0.56, 0.86), pt(0.44, 0.86), pt(0.36, 0.92)),
        (pt(0.36, 0.92), pt(0.22, 0.98), pt(0.06, 0.90), pt(0.03, 0.66)),
        (pt(0.03, 0.66), pt(0.00, 0.38), pt(0.06, 0.14), pt(0.24, 0.08)),
    ], 12);
    paint_smooth_body(painter, &outline, spec.compact);

    let dpad_arm = (rect.width() * 0.085).clamp(14.0, 44.0);
    draw_dpad_cross(ui, painter, pt(0.22, 0.50), dpad_arm, spec, out);

    let start_r = (rect.width() * 0.030).clamp(6.0, 17.0);
    draw_round_control(ui, painter, pt(0.50, 0.38), start_r, PhysicalButton::Start, spec, out);

    // 2x3 six-button cluster on the right
    let r = (rect.width() * 0.043).clamp(8.0, 24.0);
    draw_round_control(ui, painter, pt(0.66, 0.36), r, PhysicalButton::West, spec, out);
    draw_round_control(ui, painter, pt(0.76, 0.30), r, PhysicalButton::North, spec, out);
    draw_round_control(ui, painter, pt(0.86, 0.26), r, PhysicalButton::RightThumb, spec, out);
    draw_round_control(ui, painter, pt(0.68, 0.58), r, PhysicalButton::South, spec, out);
    draw_round_control(ui, painter, pt(0.78, 0.52), r, PhysicalButton::East, spec, out);
    draw_round_control(ui, painter, pt(0.88, 0.48), r, PhysicalButton::LeftThumb, spec, out);
}

/// Draw the Concept 1 Keyboard visual (3-row QWERTY deck wearing N64 colors).
fn draw_keyboard_pad(
    ui: &mut Ui,
    rect: Rect,
    spec: &OnePadVisualSpec<'_>,
) -> OnePadInteraction {
    let mut out = OnePadInteraction::default();
    let painter = ui.painter().clone();

    let gap = if spec.compact { 3.5 } else { 6.0 };
    // Row 0 = 11.4u, Row 1 = 12.4u (1.7 + 9*1.0 + 1.7), Row 2 = 12.1u (2.1 + 10*1.0).
    // Size from the true widest row (12.4 units + 10 gaps) so Enter and `/`
    // never clip at Couch 1.25x or Tv scales.
    let max_units = 12.4_f32;
    let unit_w = ((rect.width() - gap * 10.0) / max_units).clamp(14.0, 56.0);
    let key_h = (unit_w * 0.98).min((rect.height() - gap * 2.0) / 3.0);
    let total_w = unit_w * max_units + gap * 10.0;
    let total_h = key_h * 3.0 + gap * 2.0;
    let origin = Pos2::new(
        (rect.center().x - total_w * 0.5).max(rect.left()),
        rect.center().y - total_h * 0.5,
    );

    // Key rows matching `v2-concept-1-one-pad-keyboard.png`
    let row0: [(&str, f32); 11] = [
        ("Tab", 1.4),
        ("Q", 1.0),
        ("W", 1.0),
        ("E", 1.0),
        ("R", 1.0),
        ("T", 1.0),
        ("Y", 1.0),
        ("U", 1.0),
        ("I", 1.0),
        ("O", 1.0),
        ("P", 1.0),
    ];
    let row1: [(&str, f32); 11] = [
        ("Caps", 1.7),
        ("A", 1.0),
        ("S", 1.0),
        ("D", 1.0),
        ("F", 1.0),
        ("G", 1.0),
        ("H", 1.0),
        ("J", 1.0),
        ("K", 1.0),
        ("L", 1.0),
        ("Enter", 1.7),
    ];
    let row2: [(&str, f32); 11] = [
        ("LShift", 2.1),
        ("Z", 1.0),
        ("X", 1.0),
        ("C", 1.0),
        ("V", 1.0),
        ("B", 1.0),
        ("N", 1.0),
        ("M", 1.0),
        (",", 1.0),
        (".", 1.0),
        ("/", 1.0),
    ];

    let rows: [&[(&str, f32)]; 3] = [&row0, &row1, &row2];
    let cr = CornerRadius::same(if spec.compact { 4 } else { 8 });

    for (r_idx, row) in rows.iter().enumerate() {
        let mut x = origin.x;
        let y = origin.y + r_idx as f32 * (key_h + gap);
        for &(key_id, mult) in *row {
            let kw = unit_w * mult;
            let krect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(kw, key_h));
            x += kw + gap;

            // Find if this key is bound to an N64 button or analog stick direction.
            let target = find_target_for_key_label(key_id, spec);
            let display_cap = match key_id {
                "LShift" => "Shift",
                "Tab" | "Caps" => "",
                other => other,
            };

            let (fill, ink, n64_text, arrow_dir) = match target {
                Some(BindTarget::Button(btn)) => {
                    let (f, i, t) = n64_button_style(btn);
                    (f, i, t, n64_arrow_dir(btn))
                }
                Some(BindTarget::Stick(dir)) => {
                    let arrow = match dir {
                        StickDir::Up => (0.0, -1.0),
                        StickDir::Down => (0.0, 1.0),
                        StickDir::Left => (-1.0, 0.0),
                        StickDir::Right => (1.0, 0.0),
                    };
                    (N64_SILVER, DARK_INK, "", Some(arrow))
                }
                None => (PAD_BODY, TEXT_MUTED, "", None),
            };

            let mut hovered = false;
            if spec.interactive_pick {
                if let Some(t) = target {
                    let resp = ui.interact(krect, ui.id().with(("onepad-key", key_id)), Sense::click());
                    hovered = resp.hovered();
                    if resp.clicked() {
                        out.clicked_key_target = Some(t);
                    }
                }
            }

            if hovered {
                painter.rect_stroke(
                    krect.expand(2.5),
                    CornerRadius::same(10),
                    Stroke::new(2.0, IVORY),
                    egui::StrokeKind::Outside,
                );
            }
            painter.rect(
                krect,
                cr,
                fill,
                if target.is_none() {
                    Stroke::new(1.0, PAD_STROKE)
                } else {
                    Stroke::NONE
                },
                egui::StrokeKind::Inside,
            );

            if target.is_some() {
                if !display_cap.is_empty() && !spec.compact {
                    painter.text(
                        Pos2::new(krect.left() + 6.0, krect.top() + 5.0),
                        Align2::LEFT_TOP,
                        display_cap,
                        ui_medium((key_h * 0.21).clamp(8.5, 11.5)),
                        Color32::from_rgba_unmultiplied(ink.r(), ink.g(), ink.b(), 190),
                    );
                }
                let center = Pos2::new(krect.center().x + 2.0, krect.center().y + if spec.compact { 0.0 } else { 4.0 });
                if let Some(dir) = arrow_dir {
                    paint_arrow_triangle(&painter, center, (key_h * 0.22).clamp(5.0, 11.0), dir, ink);
                } else {
                    painter.text(
                        center,
                        Align2::CENTER_CENTER,
                        n64_text,
                        display_font((key_h * 0.36).clamp(10.0, 19.0)),
                        ink,
                    );
                }
            }
        }
    }

    out
}

fn find_target_for_key_label(key_id: &str, spec: &OnePadVisualSpec<'_>) -> Option<BindTarget> {
    let matches_key = |label: &str| -> bool {
        if label.eq_ignore_ascii_case(key_id) {
            return true;
        }
        matches!(
            (key_id, label),
            ("LShift", "Shift" | "L-Shift" | "LeftShift" | "ShiftLeft")
                | ("Enter", "Return")
        )
    };
    for (idx, dir) in StickDir::ALL.iter().enumerate() {
        if let Some(lbl) = spec.stick_key_labels[idx] {
            if matches_key(lbl) {
                return Some(BindTarget::Stick(*dir));
            }
        }
    }
    for (idx, btn) in N64Button::ALL.iter().enumerate() {
        if let Some(lbl) = spec.key_labels[idx] {
            if matches_key(lbl) {
                return Some(BindTarget::Button(*btn));
            }
        }
    }
    None
}

/// Paint the large, calm Stick and Pak octagonal gate visualizer matching
/// `v2-concept-1-one-pad-stick-and-pak.png`.
pub fn paint_large_octagonal_gate(
    ui: &mut Ui,
    size: f32,
    raw_stick: (f32, f32),
    deadzone: f32,
    octagonal_gate: bool,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let painter = ui.painter();
    let center = rect.center();
    let radius = size * 0.45;

    // Outer N64 octagonal gate (or circle when circular mode is selected).
    if octagonal_gate {
        let diag = radius * 0.85 * std::f32::consts::SQRT_2;
        let offset = diag * std::f32::consts::FRAC_1_SQRT_2;
        let pts = vec![
            Pos2::new(center.x + radius, center.y),
            Pos2::new(center.x + offset, center.y - offset),
            Pos2::new(center.x, center.y - radius),
            Pos2::new(center.x - offset, center.y - offset),
            Pos2::new(center.x - radius, center.y),
            Pos2::new(center.x - offset, center.y + offset),
            Pos2::new(center.x, center.y + radius),
            Pos2::new(center.x + offset, center.y + offset),
        ];
        painter.add(Shape::convex_polygon(
            pts,
            PAD_BODY,
            Stroke::new(1.3, PAD_STROKE),
        ));
    } else {
        painter.circle(center, radius, PAD_BODY, Stroke::new(1.3, PAD_STROKE));
    }

    // Quiet crosshair axes
    let axis_col = Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 18);
    painter.line_segment(
        [Pos2::new(center.x - radius * 0.90, center.y), Pos2::new(center.x + radius * 0.90, center.y)],
        Stroke::new(1.0, axis_col),
    );
    painter.line_segment(
        [Pos2::new(center.x, center.y - radius * 0.90), Pos2::new(center.x, center.y + radius * 0.90)],
        Stroke::new(1.0, axis_col),
    );

    // Deadzone disc at center
    let dz_r = (deadzone.clamp(0.0, 0.5) * radius).max(4.0);
    painter.circle_filled(center, dz_r, PAD_WELL);
    painter.circle_stroke(center, dz_r, Stroke::new(1.0, PAD_STROKE));

    // Live stick vector line + glowing ivory tip dot
    let rx = raw_stick.0.clamp(-1.0, 1.0);
    let ry = raw_stick.1.clamp(-1.0, 1.0);
    let mag = rx.hypot(ry).min(1.0);
    let (nx, ny) = if mag > 1e-4 {
        let scale = mag / rx.hypot(ry);
        (rx * scale, ry * scale)
    } else {
        (0.0, 0.0)
    };
    let tip = Pos2::new(center.x + nx * radius * 0.90, center.y - ny * radius * 0.90);

    if mag > 0.02 {
        painter.line_segment([center, tip], Stroke::new(2.2, IVORY));
    }
    let dot_r = (size * 0.036).clamp(5.0, 13.0);
    painter.circle_filled(tip, dot_r, IVORY);
}

/// Paint a minimal bottom-right legend item (`(X) Choose   (O) Back`), using
/// vector PlayStation shapes when PlayStation is active. Designed to sit inside
/// a right-to-left parent layout so it hugs the right edge while reading
/// left-to-right as `(X) Choose   (O) Back`.
pub fn paint_one_pad_legend(
    ui: &mut Ui,
    profile: ControllerProfile,
    primary_label: &str,
    back_label: &str,
) {
    let (confirm_cap, _, _, _, back_cap) = profile.action_legend_caps();
    // In a right-to-left parent layout, emit the rightmost item (`Back`) first
    // and the leftmost item (`Choose`) second so the visual order reads
    // `(X) Choose   (O) Back`.
    if !back_label.is_empty() {
        paint_minimal_legend_pair_rtl(ui, profile, back_cap, back_label);
    }
    if !primary_label.is_empty() && !back_label.is_empty() {
        ui.add_space(16.0);
    }
    if !primary_label.is_empty() {
        paint_minimal_legend_pair_rtl(ui, profile, confirm_cap, primary_label);
    }
}

fn paint_minimal_legend_pair_rtl(
    ui: &mut Ui,
    profile: ControllerProfile,
    cap: &str,
    action: &str,
) {
    // Emit text first, then cap icon in RTL so the icon sits to the LEFT of the text.
    ui.label(
        egui::RichText::new(action)
            .font(ui_medium(13.0))
            .color(TEXT_MUTED),
    );
    let is_key = profile == ControllerProfile::Keyboard
        || (cap.len() > 2 && !matches!(cap, "Cross" | "Circle"));
    let w = if is_key {
        (cap.len() as f32 * 7.2 + 12.0).max(26.0)
    } else {
        21.0
    };
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 21.0), Sense::hover());
    let p = ui.painter();
    let c = rect.center();
    if is_key {
        p.rect(
            rect,
            CornerRadius::same(5),
            PAD_BODY,
            Stroke::new(1.0, PAD_STROKE),
            egui::StrokeKind::Inside,
        );
        p.text(c, Align2::CENTER_CENTER, cap, ui_semibold(11.0), TEXT);
    } else {
        let r = 9.5;
        p.circle(c, r, PAD_BODY, Stroke::new(1.1, PAD_STROKE));
        match (profile, cap) {
            (ControllerProfile::PlayStation, "Cross") => {
                let s = 3.8;
                p.line_segment(
                    [Pos2::new(c.x - s, c.y - s), Pos2::new(c.x + s, c.y + s)],
                    Stroke::new(1.5, TEXT),
                );
                p.line_segment(
                    [Pos2::new(c.x + s, c.y - s), Pos2::new(c.x - s, c.y + s)],
                    Stroke::new(1.5, TEXT),
                );
            }
            (ControllerProfile::PlayStation, "Circle") => {
                p.circle_stroke(c, 4.2, Stroke::new(1.5, TEXT));
            }
            _ => {
                p.text(
                    c,
                    Align2::CENTER_CENTER,
                    cap,
                    FontId::proportional(11.0),
                    TEXT,
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Smooth Bezier sampling + ear-clipping triangulation for concave controller
// silhouettes (pure safe Rust, zero dependencies, zero concave artifacts).
// ---------------------------------------------------------------------------

fn sample_closed_beziers(
    segments: &[(Pos2, Pos2, Pos2, Pos2)],
    steps_per_seg: usize,
) -> Vec<Pos2> {
    let mut pts = Vec::with_capacity(segments.len() * steps_per_seg);
    for &(p0, p1, p2, p3) in segments {
        for i in 0..steps_per_seg {
            let t = i as f32 / steps_per_seg as f32;
            let u = 1.0 - t;
            let tt = t * t;
            let uu = u * u;
            let uuu = uu * u;
            let ttt = tt * t;
            let x = uuu * p0.x + 3.0 * uu * t * p1.x + 3.0 * u * tt * p2.x + ttt * p3.x;
            let y = uuu * p0.y + 3.0 * uu * t * p1.y + 3.0 * u * tt * p2.y + ttt * p3.y;
            pts.push(Pos2::new(x, y));
        }
    }
    pts
}

fn paint_smooth_body(painter: &egui::Painter, pts: &[Pos2], compact: bool) {
    if pts.len() < 3 {
        return;
    }
    let mesh = triangulate_simple_polygon(pts, PAD_BODY);
    painter.add(Shape::mesh(mesh));
    painter.add(Shape::closed_line(
        pts.to_vec(),
        Stroke::new(if compact { 1.1 } else { 1.5 }, PAD_STROKE),
    ));
}

fn triangulate_simple_polygon(pts: &[Pos2], color: Color32) -> Mesh {
    let mut mesh = Mesh::default();
    mesh.vertices.reserve(pts.len());
    for &pos in pts {
        mesh.vertices.push(Vertex {
            pos,
            uv: WHITE_UV,
            color,
        });
    }

    // Ensure consistent winding (screen space: Y down, positive signed area = CW).
    let mut area2 = 0.0f32;
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        area2 += (b.x - a.x) * (b.y + a.y);
    }
    let mut idx: Vec<usize> = if area2 <= 0.0 {
        (0..pts.len()).collect()
    } else {
        (0..pts.len()).rev().collect()
    };

    let cross = |a: Pos2, b: Pos2, c: Pos2| -> f32 {
        (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
    };
    let point_in_tri = |p: Pos2, a: Pos2, b: Pos2, c: Pos2| -> bool {
        let c1 = cross(a, b, p);
        let c2 = cross(b, c, p);
        let c3 = cross(c, a, p);
        (c1 >= 0.0 && c2 >= 0.0 && c3 >= 0.0) || (c1 <= 0.0 && c2 <= 0.0 && c3 <= 0.0)
    };

    let mut guard = idx.len() * idx.len();
    while idx.len() > 3 && guard > 0 {
        guard -= 1;
        let n = idx.len();
        let mut clipped = false;
        for i in 0..n {
            let prev = idx[(i + n - 1) % n];
            let curr = idx[i];
            let next = idx[(i + 1) % n];
            let (a, b, c) = (pts[prev], pts[curr], pts[next]);
            // Convex corner in CW screen-space winding has positive cross product.
            if cross(a, b, c) <= 1e-4 {
                continue;
            }
            let any_inside = idx.iter().any(|&other| {
                other != prev
                    && other != curr
                    && other != next
                    && point_in_tri(pts[other], a, b, c)
            });
            if !any_inside {
                mesh.indices.push(prev as u32);
                mesh.indices.push(curr as u32);
                mesh.indices.push(next as u32);
                idx.remove(i);
                clipped = true;
                break;
            }
        }
        if !clipped {
            break;
        }
    }
    if idx.len() == 3 {
        mesh.indices.push(idx[0] as u32);
        mesh.indices.push(idx[1] as u32);
        mesh.indices.push(idx[2] as u32);
    }
    mesh
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controls::model::BuiltInPreset;

    #[test]
    fn compute_dpad_arms_are_disjoint_and_track_cardinals_and_diagonals() {
        let center = Pos2::new(100.0, 100.0);
        let arm_half = 36.0;
        let idle = compute_dpad_arms(center, arm_half, 0, 0);

        // Every arm has positive area and is pairwise disjoint (no overlap).
        for i in 0..4 {
            assert!(idle[i].rect.width() > 0.0 && idle[i].rect.height() > 0.0);
            assert!(!idle[i].live && !idle[i].highlighted);
            for j in (i + 1)..4 {
                let inter = idle[i].rect.intersect(idle[j].rect);
                assert!(
                    !inter.is_positive(),
                    "D-pad arms {:?} and {:?} overlapped: {:?}",
                    idle[i].button,
                    idle[j].button,
                    inter
                );
            }
        }

        // Single cardinal directions: exactly 1 arm lit, 3 arms unlit.
        for dir in [
            PhysicalButton::DPadUp,
            PhysicalButton::DPadDown,
            PhysicalButton::DPadLeft,
            PhysicalButton::DPadRight,
        ] {
            let arms = compute_dpad_arms(center, arm_half, dir.bit(), 0);
            for arm in arms {
                assert_eq!(
                    arm.live,
                    arm.button == dir,
                    "pressing {dir:?} must light only {dir:?}, got {:?}",
                    arm
                );
            }
        }

        // Diagonals: exactly 2 pressed arms lit, 2 unpressed arms unlit.
        for (a, b) in [
            (PhysicalButton::DPadUp, PhysicalButton::DPadRight),
            (PhysicalButton::DPadUp, PhysicalButton::DPadLeft),
            (PhysicalButton::DPadDown, PhysicalButton::DPadRight),
            (PhysicalButton::DPadDown, PhysicalButton::DPadLeft),
        ] {
            let arms = compute_dpad_arms(center, arm_half, a.bit() | b.bit(), 0);
            for arm in arms {
                assert_eq!(
                    arm.live,
                    arm.button == a || arm.button == b,
                    "diagonal {a:?}+{b:?} lit unexpected arm {:?}",
                    arm
                );
            }
        }
    }

    #[test]
    fn draw_one_pad_dpad_highlights_each_pressed_arm_and_diagonal_independently() {
        fn collect_ivory_rects(shapes: &[egui::epaint::ClippedShape]) -> (Vec<Rect>, Vec<Rect>) {
            fn walk(
                shape: &egui::epaint::Shape,
                fills: &mut Vec<Rect>,
                strokes: &mut Vec<Rect>,
            ) {
                match shape {
                    egui::epaint::Shape::Rect(r) => {
                        if r.fill == IVORY {
                            fills.push(r.rect);
                        }
                        if r.stroke.color == IVORY {
                            strokes.push(r.rect);
                        }
                    }
                    egui::epaint::Shape::Vec(v) => {
                        for s in v {
                            walk(s, fills, strokes);
                        }
                    }
                    _ => {}
                }
            }
            let mut fills = Vec::new();
            let mut strokes = Vec::new();
            for clipped in shapes {
                walk(&clipped.shape, &mut fills, &mut strokes);
            }
            (fills, strokes)
        }

        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let pad_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 420.0));

        // Compute the exact D-pad center and arm rects used by draw_nso_n64 for `pad_rect`.
        let top_h = (pad_rect.height() * 0.22).clamp(62.0, 96.0);
        let body_area = Rect::from_min_max(
            Pos2::new(pad_rect.min.x, pad_rect.min.y + top_h + 8.0),
            pad_rect.max,
        );
        let aspect = 1.38;
        let mut bw = body_area.width();
        let mut bh = bw / aspect;
        if bh > body_area.height() {
            bh = body_area.height();
            bw = bh * aspect;
        }
        let body_rect = Rect::from_center_size(body_area.center(), Vec2::new(bw, bh));
        let dpad_center = Pos2::new(
            body_rect.left() + 0.20 * body_rect.width(),
            body_rect.top() + 0.34 * body_rect.height(),
        );
        let dpad_arm = (body_rect.width() * 0.072).clamp(12.0, 40.0);
        let expected_arms = compute_dpad_arms(dpad_center, dpad_arm, 0, 0);

        let render_live = |live_bits: u32| {
            let spec = OnePadVisualSpec {
                profile: ControllerProfile::NsoN64,
                pad_buttons: BuiltInPreset::NsoN64
                    .preview_pad_buttons_for_profile(ControllerProfile::NsoN64),
                key_labels: [None; 14],
                stick_key_labels: [None; 4],
                raw_stick: (0.0, 0.0),
                raw_right_stick: (0.0, 0.0),
                live_physical_buttons: live_bits,
                highlighted_physicals: 0,
                dim_unhighlighted: false,
                interactive_pick: false,
                compact: false,
            };
            let raw = egui::RawInput {
                screen_rect: Some(pad_rect),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        let _ = draw_one_pad(ui, pad_rect, &spec);
                    });
            });
            out.textures_delta.clear();
            collect_ivory_rects(&out.shapes)
        };

        // Idle: zero IVORY arm fills or strokes in the D-pad region.
        let dpad_bounds = Rect::from_center_size(dpad_center, Vec2::splat(dpad_arm * 2.2));
        let (idle_fills, idle_strokes) = render_live(0);
        let idle_ivory: Vec<_> = idle_fills
            .into_iter()
            .chain(idle_strokes)
            .filter(|r| dpad_bounds.intersects(*r))
            .collect();
        assert!(
            idle_ivory.is_empty(),
            "idle D-pad must not paint IVORY fills or strokes, got {idle_ivory:?}"
        );

        // Each cardinal direction lights ONLY its arm rect (fills AND strokes never
        // intrude into unpressed arms).
        for (idx, expected) in expected_arms.iter().enumerate() {
            let (fills, strokes) = render_live(expected.button.bit());
            let lit_fills: Vec<_> = fills
                .into_iter()
                .filter(|r| dpad_bounds.intersects(*r))
                .collect();
            let lit_strokes: Vec<_> = strokes
                .into_iter()
                .filter(|r| dpad_bounds.intersects(*r))
                .collect();
            assert_eq!(
                lit_fills.len(),
                1,
                "pressing {:?} must paint exactly 1 IVORY arm fill, got {lit_fills:?}",
                expected.button
            );
            assert_eq!(
                lit_strokes.len(),
                1,
                "pressing {:?} must paint exactly 1 IVORY arm stroke, got {lit_strokes:?}",
                expected.button
            );
            assert!(
                (lit_fills[0].center() - expected.rect.center()).length() < 1.0,
                "lit rect {:?} did not match {:?} arm {:?}",
                lit_fills[0],
                expected.button,
                expected.rect
            );
            for (other_idx, other) in expected_arms.iter().enumerate() {
                if other_idx != idx {
                    assert!(
                        !lit_fills[0].intersect(other.rect).is_positive(),
                        "pressing {:?} fill overlapped unpressed arm {:?}",
                        expected.button,
                        other.button
                    );
                    assert!(
                        !lit_strokes[0].intersect(other.rect).is_positive(),
                        "pressing {:?} stroke ({:?}) overlapped unpressed arm {:?} ({:?})",
                        expected.button,
                        lit_strokes[0],
                        other.button,
                        other.rect
                    );
                }
            }
        }

        // Diagonal (Up + Right): lights BOTH Up and Right arms (fills & strokes) and
        // NEVER overlaps Down or Left.
        let diag_bits = PhysicalButton::DPadUp.bit() | PhysicalButton::DPadRight.bit();
        let (diag_fills, diag_strokes) = render_live(diag_bits);
        let diag_lit: Vec<_> = diag_fills
            .into_iter()
            .filter(|r| dpad_bounds.intersects(*r))
            .collect();
        let diag_stroke_rects: Vec<_> = diag_strokes
            .into_iter()
            .filter(|r| dpad_bounds.intersects(*r))
            .collect();
        assert_eq!(
            diag_lit.len(),
            2,
            "diagonal Up+Right must paint exactly 2 IVORY arm fills, got {diag_lit:?}"
        );
        assert_eq!(
            diag_stroke_rects.len(),
            2,
            "diagonal Up+Right must paint exactly 2 IVORY arm strokes, got {diag_stroke_rects:?}"
        );
        assert!(diag_lit
            .iter()
            .any(|r| r.contains(expected_arms[0].arrow_center))); // Up
        assert!(diag_lit
            .iter()
            .any(|r| r.contains(expected_arms[3].arrow_center))); // Right
        for r in diag_lit.iter().chain(diag_stroke_rects.iter()) {
            assert!(
                !r.intersect(expected_arms[1].rect).is_positive(),
                "Up+Right rect {r:?} overlapped unpressed Down arm"
            );
            assert!(
                !r.intersect(expected_arms[2].rect).is_positive(),
                "Up+Right rect {r:?} overlapped unpressed Left arm"
            );
        }
    }

    #[test]
    fn compact_dpad_arms_keep_strokes_disjoint_and_highlight_independently() {
        let ctx = egui::Context::default();
        crate::couch::theme::apply_couch_theme(&ctx);
        let pad_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(260.0, 140.0));
        let top_h = (pad_rect.height() * 0.24).clamp(32.0, 48.0);
        let body_area = Rect::from_min_max(
            Pos2::new(pad_rect.min.x, pad_rect.min.y + top_h + 4.0),
            pad_rect.max,
        );
        let aspect = 1.38;
        let mut bw = body_area.width();
        let mut bh = bw / aspect;
        if bh > body_area.height() {
            bh = body_area.height();
            bw = bh * aspect;
        }
        let body_rect = Rect::from_center_size(body_area.center(), Vec2::new(bw, bh));
        let dpad_center = Pos2::new(
            body_rect.left() + 0.20 * body_rect.width(),
            body_rect.top() + 0.34 * body_rect.height(),
        );
        let dpad_arm = (body_rect.width() * 0.072).clamp(12.0, 40.0);
        let expected_arms = compute_dpad_arms(dpad_center, dpad_arm, 0, 0);
        let dpad_bounds = Rect::from_center_size(dpad_center, Vec2::splat(dpad_arm * 2.2));

        let spec = OnePadVisualSpec {
            profile: ControllerProfile::NsoN64,
            pad_buttons: BuiltInPreset::NsoN64
                .preview_pad_buttons_for_profile(ControllerProfile::NsoN64),
            key_labels: [None; 14],
            stick_key_labels: [None; 4],
            raw_stick: (0.0, 0.0),
            raw_right_stick: (0.0, 0.0),
            live_physical_buttons: PhysicalButton::DPadLeft.bit() | PhysicalButton::DPadDown.bit(),
            highlighted_physicals: 0,
            dim_unhighlighted: false,
            interactive_pick: true,
            compact: true,
        };
        let raw = egui::RawInput {
            screen_rect: Some(pad_rect),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    let _ = draw_one_pad(ui, pad_rect, &spec);
                });
        });
        out.textures_delta.clear();

        let mut ivory_rects = Vec::new();
        for cs in &out.shapes {
            if let egui::epaint::Shape::Rect(r) = &cs.shape {
                if (r.fill == IVORY || r.stroke.color == IVORY) && dpad_bounds.intersects(r.rect) {
                    ivory_rects.push(r.rect);
                }
            }
        }
        assert!(
            ivory_rects.len() >= 2,
            "compact diagonal Left+Down must paint lit arm fill/stroke rects"
        );
        // Every painted IVORY rect in compact D-pad stays strictly inside either the
        // Left or Down arm rect and never intrudes into Up or Right.
        let down_rect = expected_arms[1].rect;
        let left_rect = expected_arms[2].rect;
        let up_rect = expected_arms[0].rect;
        let right_rect = expected_arms[3].rect;
        for r in &ivory_rects {
            assert!(
                !r.intersect(up_rect).is_positive() && !r.intersect(right_rect).is_positive(),
                "compact lit arm rect {r:?} overlapped unpressed Up ({up_rect:?}) or Right ({right_rect:?})"
            );
            assert!(
                r.intersect(down_rect).is_positive() || r.intersect(left_rect).is_positive(),
                "compact lit rect {r:?} did not match Down or Left arm"
            );
        }
    }
}
