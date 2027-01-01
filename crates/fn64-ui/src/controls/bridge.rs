//! Comp C Live Dual-Controller Visual Bridge.
//!
//! Custom-painted `egui` dual-controller diagram pairing the player's detected
//! physical controller silhouette (Xbox, DualSense, Switch Pro, NSO N64,
//! 6-Button Pad, Generic, or Keyboard) on the left with the authentic N64
//! trident silhouette on the right, bridged by an amber `ACTIVE MAPPING`
//! callout pill and live bi-directional highlight rings + dashed connector.

use egui::{
    Align2, Color32, CornerRadius, Painter, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Ui, Vec2,
};

use super::glyphs::{
    paint_direction_triangle, paint_ps_shape, PsShape, PS_CIRCLE_RED, PS_CROSS_BLUE,
    PS_SQUARE_PINK, PS_TRIANGLE_GREEN,
};
use super::model::{
    BindingRowData, ConflictMap, ControllerProfile, ControlsAction, ControlsInspectorSnapshot,
    InputEditMode, PhysicalButton,
};
use crate::couch::theme::{
    mono_medium, mono_semibold, ui_medium, ui_regular, ui_semibold, ALERT, BUILDING, HAIRLINE,
    HAIRLINE_STRONG, RAISED, READY, SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
use crate::input_visualizer::{N64_OCTAGON_DIAGONAL_RATIO, N64_STICK_VISUAL_SCALE};
use crate::model::{BindTarget, Capture, N64Button};
use crate::overlay::{A_BLUE, B_GREEN, C_YELLOW, START_RED};

const OUTLINE_STROKE: Color32 = Color32::from_rgb(0x47, 0x51, 0x6A);
const BODY_FILL: Color32 = Color32::from_rgb(0x13, 0x17, 0x22);
const SUBTLE_FILL: Color32 = Color32::from_rgb(0x1B, 0x21, 0x30);
const BRIDGE_BG: Color32 = Color32::from_rgb(0x0E, 0x11, 0x19);

/// Active highlight target resolved from capture, hover/focus, or live input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeHighlight {
    pub n64_target: BridgeN64Target,
    pub physical: Option<PhysicalButton>,
    pub key_label: Option<&'static str>,
    pub is_conflict: bool,
    pub is_live_press: bool,
    pub is_capturing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeN64Target {
    Button(N64Button),
    CCluster,
    AnalogStick,
}

/// Draw the Comp C Live Dual-Controller Visual Bridge above the binding grid.
///
/// Auto-compacts cleanly on narrower viewports while preserving full
/// bi-directional hover, focus, and live-input highlights. Clicking any N64
/// button on the right-hand trident arms rebinding for that button.
#[allow(clippy::too_many_arguments)]
pub fn draw_dual_controller_bridge(
    ui: &mut Ui,
    snapshot: &ControlsInspectorSnapshot<'_>,
    conflicts: &ConflictMap,
    edit_mode: InputEditMode,
    inspected_button: Option<N64Button>,
    inspecting_stick: bool,
    capture: Option<Capture>,
    compact: bool,
    actions: &mut Vec<ControlsAction>,
) {
    let port = snapshot.active_port();
    let profile = port.effective_profile;

    let avail_w = ui.available_width();
    let bridge_h = if compact { 128.0 } else { 148.0 };
    let (card_rect, card_resp) =
        ui.allocate_exact_size(Vec2::new(avail_w, bridge_h), Sense::hover());
    let painter = ui.painter().clone();

    painter.rect(
        card_rect,
        CornerRadius::same(12),
        BRIDGE_BG,
        Stroke::new(1.0, HAIRLINE_STRONG),
        StrokeKind::Inside,
    );

    // Resolve the currently highlighted N64 target and its mapped physical button.
    let highlight = resolve_highlight(
        snapshot,
        conflicts,
        edit_mode,
        inspected_button,
        inspecting_stick,
        capture,
    );

    // Layout three regions: Left (Your Controller), Center (Active Mapping pill), Right (N64 Trident).
    let inner = card_rect.shrink2(Vec2::new(12.0, 10.0));
    let header_h = 20.0;
    let body_rect = Rect::from_min_max(
        Pos2::new(inner.left(), inner.top() + header_h),
        inner.max,
    );
    let center_w = if compact {
        (inner.width() * 0.28).clamp(132.0, 188.0)
    } else {
        (inner.width() * 0.28).clamp(176.0, 224.0)
    };
    let side_w = ((body_rect.width() - center_w - 16.0) * 0.5).max(110.0);

    let left_rect = Rect::from_min_size(body_rect.min, Vec2::new(side_w, body_rect.height()));
    let center_rect = Rect::from_min_size(
        Pos2::new(left_rect.right() + 8.0, body_rect.top()),
        Vec2::new(center_w, body_rect.height()),
    );
    let right_rect = Rect::from_min_size(
        Pos2::new(center_rect.right() + 8.0, body_rect.top()),
        Vec2::new(side_w, body_rect.height()),
    );

    // Top-left header: connection dot + "Your Controller" + profile chip.
    let dot_pos = Pos2::new(inner.left() + 5.0, inner.top() + 9.0);
    painter.circle_filled(dot_pos, 3.5, if port.connected { READY } else { TEXT_MUTED });
    painter.text(
        Pos2::new(dot_pos.x + 9.0, dot_pos.y),
        Align2::LEFT_CENTER,
        if port.connected {
            port.device_name.unwrap_or(profile.label())
        } else {
            "Your Controller"
        },
        ui_semibold(12.0),
        TEXT,
    );
    // Top-right header: "N64 Controller · Port N"
    painter.text(
        Pos2::new(inner.right(), inner.top() + 9.0),
        Align2::RIGHT_CENTER,
        format!("N64 Controller  P{}", snapshot.selected_port),
        ui_semibold(12.0),
        TEXT_SECONDARY,
    );

    // Subtle inset backdrops for left and right silhouettes.
    painter.rect(
        left_rect,
        CornerRadius::same(9),
        SURFACE,
        Stroke::new(1.0, HAIRLINE),
        StrokeKind::Inside,
    );
    painter.rect(
        right_rect,
        CornerRadius::same(9),
        SURFACE,
        Stroke::new(1.0, HAIRLINE),
        StrokeKind::Inside,
    );

    // 1. Paint Left Silhouette (Detected Controller Profile) and retrieve anchor point.
    let left_anchor = paint_host_controller_silhouette(
        &painter,
        left_rect.shrink2(Vec2::new(8.0, 6.0)),
        profile,
        snapshot,
        highlight,
        conflicts,
    );

    // 2. Paint Right Silhouette (Authentic N64 Trident) with interactive click-to-rebind.
    let (right_anchor, clicked_n64) = paint_n64_trident_silhouette(
        ui,
        right_rect.shrink2(Vec2::new(8.0, 6.0)),
        snapshot,
        profile,
        highlight,
        conflicts,
        card_resp.hover_pos(),
    );
    if let Some(btn) = clicked_n64 {
        let cap = match edit_mode {
            InputEditMode::Pad => Capture::Pad(btn),
            InputEditMode::Keys => Capture::Key(BindTarget::Button(btn)),
        };
        actions.push(ControlsAction::ArmCapture(cap));
    }

    // 3. Paint Center Callout Pill ("ACTIVE MAPPING").
    let callout_rect = paint_center_mapping_callout(
        &painter,
        center_rect,
        profile,
        snapshot,
        highlight,
        edit_mode,
        compact,
    );

    // 4. Paint glowing dashed connector bridge from physical control -> callout -> N64 control.
    let bridge_color = if highlight.is_conflict {
        ALERT
    } else if highlight.is_live_press {
        READY
    } else {
        BUILDING
    };
    if let Some(src) = left_anchor {
        let mid_left = Pos2::new(callout_rect.left(), callout_rect.center().y);
        paint_dashed_curve(&painter, src, mid_left, bridge_color);
        painter.circle_filled(src, 3.0, bridge_color);
    }
    if let Some(dst) = right_anchor {
        let mid_right = Pos2::new(callout_rect.right(), callout_rect.center().y);
        paint_dashed_curve(&painter, mid_right, dst, bridge_color);
        painter.circle_filled(dst, 3.0, bridge_color);
    }
}

fn resolve_highlight(
    snapshot: &ControlsInspectorSnapshot<'_>,
    conflicts: &ConflictMap,
    edit_mode: InputEditMode,
    inspected_button: Option<N64Button>,
    inspecting_stick: bool,
    capture: Option<Capture>,
) -> BridgeHighlight {
    // 1. Active rebind capture takes top visual priority.
    if let Some(cap) = capture {
        match cap {
            Capture::Pad(btn) | Capture::Key(BindTarget::Button(btn)) => {
                let row = snapshot.bindings[btn.index()];
                return BridgeHighlight {
                    n64_target: BridgeN64Target::Button(btn),
                    physical: row.pad_button,
                    key_label: None,
                    is_conflict: conflicts.conflict_for(btn).is_some(),
                    is_live_press: false,
                    is_capturing: true,
                };
            }
            Capture::Key(BindTarget::Stick(_)) => {
                return BridgeHighlight {
                    n64_target: BridgeN64Target::AnalogStick,
                    physical: None,
                    key_label: None,
                    is_conflict: false,
                    is_live_press: false,
                    is_capturing: true,
                };
            }
        }
    }

    // 2. Live physical button or stick deflection on the controller lights up in real time!
    if snapshot.live_n64_buttons != 0 {
        for btn in N64Button::ALL {
            if (snapshot.live_n64_buttons & btn.bit()) != 0 {
                let row = snapshot.bindings[btn.index()];
                return BridgeHighlight {
                    n64_target: BridgeN64Target::Button(btn),
                    physical: row.pad_button.or_else(|| default_right_stick_for_c(btn)),
                    key_label: None,
                    is_conflict: conflicts.conflict_for(btn).is_some(),
                    is_live_press: true,
                    is_capturing: false,
                };
            }
        }
    }
    let (rx, ry) = snapshot.raw_right_stick;
    if rx.abs() > 0.35 || ry.abs() > 0.35 {
        let phys = if ry.abs() >= rx.abs() {
            if ry > 0.0 {
                PhysicalButton::RightStickUp
            } else {
                PhysicalButton::RightStickDown
            }
        } else if rx < 0.0 {
            PhysicalButton::RightStickLeft
        } else {
            PhysicalButton::RightStickRight
        };
        return BridgeHighlight {
            n64_target: BridgeN64Target::CCluster,
            physical: Some(phys),
            key_label: None,
            is_conflict: false,
            is_live_press: true,
            is_capturing: false,
        };
    }

    // 3. Hovered or gamepad-focused row.
    if inspecting_stick {
        return BridgeHighlight {
            n64_target: BridgeN64Target::AnalogStick,
            physical: None,
            key_label: None,
            is_conflict: false,
            is_live_press: false,
            is_capturing: false,
        };
    }
    if let Some(btn) = inspected_button {
        let row = snapshot.bindings[btn.index()];
        let is_conflict = conflicts.conflict_for(btn).is_some();
        let phys = if edit_mode == InputEditMode::Pad {
            row.pad_button.or_else(|| default_right_stick_for_c(btn))
        } else {
            row.pad_button
        };
        return BridgeHighlight {
            n64_target: BridgeN64Target::Button(btn),
            physical: phys,
            key_label: None,
            is_conflict,
            is_live_press: false,
            is_capturing: false,
        };
    }

    // 4. Default showcase highlight: Right Stick -> Yellow C-Buttons (matching Comp C!).
    let c_uses_right_stick = snapshot.bindings[N64Button::CUp.index()]
        .pad_button
        .is_none_or(PhysicalButton::is_right_stick);
    if c_uses_right_stick && edit_mode == InputEditMode::Pad {
        BridgeHighlight {
            n64_target: BridgeN64Target::CCluster,
            physical: Some(PhysicalButton::RightStickUp),
            key_label: None,
            is_conflict: false,
            is_live_press: false,
            is_capturing: false,
        }
    } else {
        let row = snapshot.bindings[N64Button::A.index()];
        BridgeHighlight {
            n64_target: BridgeN64Target::Button(N64Button::A),
            physical: row.pad_button,
            key_label: None,
            is_conflict: conflicts.conflict_for(N64Button::A).is_some(),
            is_live_press: false,
            is_capturing: false,
        }
    }
}

fn default_right_stick_for_c(button: N64Button) -> Option<PhysicalButton> {
    match button {
        N64Button::CUp => Some(PhysicalButton::RightStickUp),
        N64Button::CDown => Some(PhysicalButton::RightStickDown),
        N64Button::CLeft => Some(PhysicalButton::RightStickLeft),
        N64Button::CRight => Some(PhysicalButton::RightStickRight),
        _ => None,
    }
}

/// Paint the left-hand host controller silhouette matching `profile`.
/// Returns the screen anchor point of the highlighted physical control.
fn paint_host_controller_silhouette(
    painter: &Painter,
    rect: Rect,
    profile: ControllerProfile,
    snapshot: &ControlsInspectorSnapshot<'_>,
    highlight: BridgeHighlight,
    conflicts: &ConflictMap,
) -> Option<Pos2> {
    if profile == ControllerProfile::Keyboard {
        return paint_keyboard_silhouette(painter, rect, highlight);
    }
    if profile == ControllerProfile::NsoN64 {
        return paint_trident_outline_only(painter, rect, snapshot, profile, highlight, conflicts);
    }

    let w = rect.width();
    let h = rect.height();
    let cx = rect.center().x;
    let cy = rect.center().y + h * 0.08;
    let scale = (w / 220.0).min(h / 138.0).clamp(0.55, 1.35);
    let pt = |dx: f32, dy: f32| Pos2::new(cx + dx * scale, cy + dy * scale);

    // Top shoulder & trigger pills above the silhouette (L2/L1 & R2/R1 or LT/LB & RT/RB).
    let lt_center = pt(-56.0, -56.0);
    let lb_center = pt(-56.0, -40.0);
    let rt_center = pt(56.0, -56.0);
    let rb_center = pt(56.0, -40.0);

    let active_phys = highlight.physical;
    let live_mask = snapshot.live_physical_buttons;
    let is_lit = |b: PhysicalButton| active_phys == Some(b) || (live_mask & b.bit()) != 0;
    let is_conflict = |b: PhysicalButton| {
        N64Button::ALL.iter().any(|&n| {
            snapshot.bindings[n.index()].pad_button == Some(b) && conflicts.conflict_for(n).is_some()
        })
    };

    for (pos, phys) in [
        (lt_center, PhysicalButton::LeftTrigger),
        (lb_center, PhysicalButton::LeftBumper),
        (rt_center, PhysicalButton::RightTrigger),
        (rb_center, PhysicalButton::RightBumper),
    ] {
        paint_shoulder_tag(
            painter,
            pos,
            profile.glyph_label(phys),
            scale,
            is_lit(phys),
            is_conflict(phys),
        );
    }

    // Ergonomic dual-grip gamepad body contour (distinct proportions for PlayStation, Xbox, Switch, SixButton).
    // Fill with clean convex sub-shapes (upper bar + grips) so concave notches never triangulate across the body.
    let body_pts = if profile == ControllerProfile::SixButton {
        painter.rect_filled(
            Rect::from_min_max(pt(-82.0, -28.0), pt(82.0, 28.0)),
            CornerRadius::same(18),
            BODY_FILL,
        );
        vec![
            pt(-76.0, -24.0),
            pt(-44.0, -30.0),
            pt(44.0, -30.0),
            pt(76.0, -24.0),
            pt(88.0, -2.0),
            pt(82.0, 28.0),
            pt(54.0, 42.0),
            pt(22.0, 32.0),
            pt(-22.0, 32.0),
            pt(-54.0, 42.0),
            pt(-82.0, 28.0),
            pt(-88.0, -2.0),
        ]
    } else {
        painter.rect_filled(
            Rect::from_min_max(pt(-76.0, -30.0), pt(76.0, 18.0)),
            CornerRadius::same(16),
            BODY_FILL,
        );
        painter.rect_filled(
            Rect::from_min_max(pt(-84.0, -6.0), pt(-42.0, 44.0)),
            CornerRadius::same(14),
            BODY_FILL,
        );
        painter.rect_filled(
            Rect::from_min_max(pt(42.0, -6.0), pt(84.0, 44.0)),
            CornerRadius::same(14),
            BODY_FILL,
        );
        vec![
            pt(-62.0, -28.0),
            pt(-26.0, -31.0),
            pt(26.0, -31.0),
            pt(62.0, -28.0),
            pt(80.0, -8.0),
            pt(86.0, 24.0),
            pt(74.0, 48.0),
            pt(56.0, 44.0),
            pt(38.0, 20.0),
            pt(-38.0, 20.0),
            pt(-56.0, 44.0),
            pt(-74.0, 48.0),
            pt(-86.0, 24.0),
            pt(-80.0, -8.0),
        ]
    };
    painter.add(Shape::closed_line(
        body_pts,
        Stroke::new(1.3, OUTLINE_STROKE),
    ));

    // Center touchpad (DualSense) or Menu/View pills.
    if profile == ControllerProfile::PlayStation {
        let pad_rect = Rect::from_center_size(pt(0.0, -14.0), Vec2::new(42.0 * scale, 22.0 * scale));
        painter.rect(
            pad_rect,
            CornerRadius::same(4),
            SUBTLE_FILL,
            Stroke::new(1.0, OUTLINE_STROKE),
            StrokeKind::Inside,
        );
    }
    let start_pos = if profile == ControllerProfile::PlayStation {
        pt(28.0, -18.0)
    } else {
        pt(14.0, -12.0)
    };
    let select_pos = if profile == ControllerProfile::PlayStation {
        pt(-28.0, -18.0)
    } else {
        pt(-14.0, -12.0)
    };
    paint_small_capsule(
        painter,
        start_pos,
        scale,
        is_lit(PhysicalButton::Start),
        is_conflict(PhysicalButton::Start),
    );
    paint_small_capsule(
        painter,
        select_pos,
        scale,
        is_lit(PhysicalButton::Select),
        is_conflict(PhysicalButton::Select),
    );

    // Thumbstick & D-Pad placement: symmetric (PlayStation) vs asymmetric (Xbox / Switch Pro).
    let (lstick_pos, dpad_pos, rstick_pos) = match profile {
        ControllerProfile::PlayStation => (pt(-26.0, 12.0), pt(-56.0, -6.0), pt(26.0, 12.0)),
        ControllerProfile::SixButton => (pt(-52.0, 2.0), pt(-52.0, 2.0), pt(0.0, 0.0)),
        _ => (pt(-52.0, -8.0), pt(-28.0, 14.0), pt(26.0, 14.0)),
    };

    // D-pad cross.
    let dpad_lit = active_phys.is_some_and(PhysicalButton::is_dpad)
        || (live_mask
            & (PhysicalButton::DPadUp.bit()
                | PhysicalButton::DPadDown.bit()
                | PhysicalButton::DPadLeft.bit()
                | PhysicalButton::DPadRight.bit()))
            != 0;
    paint_mini_dpad(painter, dpad_pos, scale, dpad_lit);

    // Left stick (analog).
    if profile != ControllerProfile::SixButton {
        let stick_deflected = snapshot.raw_stick.0.abs() > 0.12 || snapshot.raw_stick.1.abs() > 0.12;
        let lstick_lit =
            highlight.n64_target == BridgeN64Target::AnalogStick || stick_deflected || is_lit(PhysicalButton::LeftThumb);
        paint_thumbstick(
            painter,
            lstick_pos,
            13.5 * scale,
            snapshot.raw_stick,
            lstick_lit,
            highlight.is_live_press && stick_deflected,
        );
    }

    // Right stick (C-buttons).
    if profile != ControllerProfile::SixButton {
        let r_deflected =
            snapshot.raw_right_stick.0.abs() > 0.20 || snapshot.raw_right_stick.1.abs() > 0.20;
        let rstick_lit = active_phys.is_some_and(PhysicalButton::is_right_stick)
            || highlight.n64_target == BridgeN64Target::CCluster
            || r_deflected
            || is_lit(PhysicalButton::RightThumb);
        paint_thumbstick(
            painter,
            rstick_pos,
            13.5 * scale,
            snapshot.raw_right_stick,
            rstick_lit,
            highlight.is_live_press && r_deflected,
        );
    }

    // Right face cluster.
    let face_center = pt(56.0, -6.0);
    let face_r = 15.0 * scale;
    let face_positions = [
        (PhysicalButton::North, face_center + Vec2::new(0.0, -face_r)),
        (PhysicalButton::East, face_center + Vec2::new(face_r, 0.0)),
        (PhysicalButton::South, face_center + Vec2::new(0.0, face_r)),
        (PhysicalButton::West, face_center + Vec2::new(-face_r, 0.0)),
    ];
    for &(phys, pos) in &face_positions {
        let lit = is_lit(phys);
        let conf = is_conflict(phys);
        paint_face_dot(painter, pos, 7.2 * scale, profile, phys, lit, conf);
    }
    if profile == ControllerProfile::SixButton {
        let c_pos = face_center + Vec2::new(face_r * 1.9, face_r * 0.45);
        let z_pos = face_center + Vec2::new(face_r * 1.9, -face_r * 0.65);
        paint_face_dot(
            painter,
            c_pos,
            6.5 * scale,
            profile,
            PhysicalButton::C,
            is_lit(PhysicalButton::C),
            is_conflict(PhysicalButton::C),
        );
        paint_face_dot(
            painter,
            z_pos,
            6.5 * scale,
            profile,
            PhysicalButton::Z,
            is_lit(PhysicalButton::Z),
            is_conflict(PhysicalButton::Z),
        );
    }

    // Return anchor of the highlighted physical control for the dashed connector line.
    if highlight.n64_target == BridgeN64Target::AnalogStick && profile != ControllerProfile::SixButton {
        return Some(lstick_pos);
    }
    let target_phys = active_phys?;
    let anchor = match target_phys {
        PhysicalButton::LeftTrigger => lt_center,
        PhysicalButton::LeftBumper => lb_center,
        PhysicalButton::RightTrigger => rt_center,
        PhysicalButton::RightBumper => rb_center,
        PhysicalButton::Start => start_pos,
        PhysicalButton::Select | PhysicalButton::Home => select_pos,
        PhysicalButton::North => face_positions[0].1,
        PhysicalButton::East => face_positions[1].1,
        PhysicalButton::South => face_positions[2].1,
        PhysicalButton::West => face_positions[3].1,
        PhysicalButton::LeftThumb => lstick_pos,
        PhysicalButton::RightThumb
        | PhysicalButton::RightStickUp
        | PhysicalButton::RightStickDown
        | PhysicalButton::RightStickLeft
        | PhysicalButton::RightStickRight => {
            if profile == ControllerProfile::SixButton {
                face_center
            } else {
                rstick_pos
            }
        }
        PhysicalButton::DPadUp
        | PhysicalButton::DPadDown
        | PhysicalButton::DPadLeft
        | PhysicalButton::DPadRight => dpad_pos,
        PhysicalButton::C => face_center + Vec2::new(face_r * 1.9, face_r * 0.45),
        PhysicalButton::Z => face_center + Vec2::new(face_r * 1.9, -face_r * 0.65),
    };
    Some(anchor)
}

fn paint_keyboard_silhouette(
    painter: &Painter,
    rect: Rect,
    highlight: BridgeHighlight,
) -> Option<Pos2> {
    let board = rect.shrink2(Vec2::new(10.0, 14.0));
    painter.rect(
        board,
        CornerRadius::same(8),
        BODY_FILL,
        Stroke::new(1.2, OUTLINE_STROKE),
        StrokeKind::Inside,
    );
    let cols = 7;
    let rows = 3;
    let pad = 7.0;
    let cell_w = ((board.width() - pad * 2.0) / cols as f32).max(12.0);
    let cell_h = ((board.height() - pad * 2.0) / rows as f32).max(12.0);
    let labels = [
        ["Q", "W", "E", "T", "I", "O", "P"],
        ["A", "S", "D", "F", "J", "K", "L"],
        ["Shift", "Z", "X", "Space", "B", "N", "Enter"],
    ];
    let mut anchor = board.center();
    for (r, row) in labels.iter().enumerate() {
        for (c, &key) in row.iter().enumerate() {
            let kr = Rect::from_min_size(
                Pos2::new(
                    board.left() + pad + c as f32 * cell_w + 1.5,
                    board.top() + pad + r as f32 * cell_h + 1.5,
                ),
                Vec2::new(cell_w - 3.0, cell_h - 3.0),
            );
            let lit = match highlight.n64_target {
                BridgeN64Target::AnalogStick => matches!(key, "W" | "A" | "S" | "D"),
                BridgeN64Target::CCluster => matches!(key, "I" | "J" | "K" | "L"),
                BridgeN64Target::Button(N64Button::A) => key == "X",
                BridgeN64Target::Button(N64Button::B) => key == "Z",
                BridgeN64Target::Button(N64Button::Z) => key == "Shift",
                BridgeN64Target::Button(N64Button::Start) => key == "Enter",
                BridgeN64Target::Button(N64Button::L) => key == "Q",
                BridgeN64Target::Button(N64Button::R) => key == "E",
                BridgeN64Target::Button(N64Button::CUp) => key == "I",
                BridgeN64Target::Button(N64Button::CDown) => key == "K",
                BridgeN64Target::Button(N64Button::CLeft) => key == "J",
                BridgeN64Target::Button(N64Button::CRight) => key == "L",
                _ => false,
            };
            if lit {
                anchor = kr.center();
            }
            painter.rect(
                kr,
                CornerRadius::same(4),
                if lit {
                    Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 44)
                } else {
                    SUBTLE_FILL
                },
                Stroke::new(if lit { 1.3 } else { 0.8 }, if lit { BUILDING } else { OUTLINE_STROKE }),
                StrokeKind::Inside,
            );
            painter.text(
                kr.center(),
                Align2::CENTER_CENTER,
                key,
                mono_medium(8.5),
                if lit { BUILDING } else { TEXT_MUTED },
            );
        }
    }
    Some(anchor)
}

fn paint_trident_outline_only(
    painter: &Painter,
    rect: Rect,
    snapshot: &ControlsInspectorSnapshot<'_>,
    profile: ControllerProfile,
    highlight: BridgeHighlight,
    conflicts: &ConflictMap,
) -> Option<Pos2> {
    let (anchor, _) = paint_n64_trident_inner(
        painter,
        rect,
        snapshot,
        profile,
        highlight,
        conflicts,
        None,
        false,
    );
    anchor
}

/// Paint the right-hand authentic N64 3-prong trident silhouette.
/// Returns `(highlighted_anchor, clicked_button)`.
fn paint_n64_trident_silhouette(
    ui: &mut Ui,
    rect: Rect,
    snapshot: &ControlsInspectorSnapshot<'_>,
    profile: ControllerProfile,
    highlight: BridgeHighlight,
    conflicts: &ConflictMap,
    hover_pos: Option<Pos2>,
) -> (Option<Pos2>, Option<N64Button>) {
    let clicked_pos = ui.input(|i| {
        if i.pointer.primary_clicked() {
            i.pointer.interact_pos().filter(|p| rect.contains(*p))
        } else {
            None
        }
    });
    let (anchor, hit) = paint_n64_trident_inner(
        ui.painter(),
        rect,
        snapshot,
        profile,
        highlight,
        conflicts,
        clicked_pos.or(hover_pos),
        clicked_pos.is_some(),
    );
    (anchor, if clicked_pos.is_some() { hit } else { None })
}

#[allow(clippy::too_many_arguments)]
fn paint_n64_trident_inner(
    painter: &Painter,
    rect: Rect,
    snapshot: &ControlsInspectorSnapshot<'_>,
    profile: ControllerProfile,
    highlight: BridgeHighlight,
    conflicts: &ConflictMap,
    pointer_pos: Option<Pos2>,
    _is_click: bool,
) -> (Option<Pos2>, Option<N64Button>) {
    let w = rect.width();
    let h = rect.height();
    let cx = rect.center().x;
    let cy = rect.center().y + h * 0.04;
    let scale = (w / 220.0).min(h / 146.0).clamp(0.55, 1.35);
    let pt = |dx: f32, dy: f32| Pos2::new(cx + dx * scale, cy + dy * scale);

    // Authentic 3-prong N64 trident shell contour.
    let trident_pts = vec![
        pt(-68.0, -34.0),
        pt(-28.0, -39.0),
        pt(28.0, -39.0),
        pt(68.0, -34.0),
        pt(84.0, -10.0),
        pt(86.0, 26.0),
        pt(72.0, 54.0),
        pt(56.0, 48.0),
        pt(44.0, 14.0),
        pt(24.0, 16.0),
        pt(18.0, 58.0),
        pt(0.0, 64.0),
        pt(-18.0, 58.0),
        pt(-24.0, 16.0),
        pt(-44.0, 14.0),
        pt(-56.0, 48.0),
        pt(-72.0, 54.0),
        pt(-86.0, 26.0),
        pt(-84.0, -10.0),
    ];
    painter.add(Shape::closed_line(
        trident_pts.clone(),
        Stroke::new(1.3, OUTLINE_STROKE),
    ));
    // Soft trident body fill using upper bar + 3 prong ellipses/rects so concave silhouette stays crisp.
    painter.rect_filled(
        Rect::from_min_max(pt(-74.0, -36.0), pt(74.0, 14.0)),
        CornerRadius::same(18),
        Color32::from_rgba_unmultiplied(BODY_FILL.r(), BODY_FILL.g(), BODY_FILL.b(), 190),
    );
    for prong_x in [-64.0, 0.0, 64.0] {
        let prong_h = if prong_x == 0.0 { 54.0 } else { 44.0 };
        painter.rect_filled(
            Rect::from_center_size(pt(prong_x, 22.0), Vec2::new(34.0 * scale, prong_h * scale)),
            CornerRadius::same(14),
            Color32::from_rgba_unmultiplied(BODY_FILL.r(), BODY_FILL.g(), BODY_FILL.b(), 190),
        );
    }
    painter.add(Shape::closed_line(
        trident_pts,
        Stroke::new(1.3, OUTLINE_STROKE),
    ));

    let live_n64 = snapshot.live_n64_buttons;
    let is_lit = |b: N64Button| {
        highlight.n64_target == BridgeN64Target::Button(b)
            || (highlight.n64_target == BridgeN64Target::CCluster
                && matches!(
                    b,
                    N64Button::CUp | N64Button::CDown | N64Button::CLeft | N64Button::CRight
                ))
            || (live_n64 & b.bit()) != 0
    };
    let is_conf = |b: N64Button| conflicts.conflict_for(b).is_some();

    // L & R shoulder tags above the trident.
    let l_pos = pt(-52.0, -49.0);
    let r_pos = pt(52.0, -49.0);
    let l_tag = short_n64_shoulder_tag(snapshot, profile, N64Button::L, "L");
    let r_tag = short_n64_shoulder_tag(snapshot, profile, N64Button::R, "R");
    paint_shoulder_tag(painter, l_pos, &l_tag, scale, is_lit(N64Button::L), is_conf(N64Button::L));
    paint_shoulder_tag(painter, r_pos, &r_tag, scale, is_lit(N64Button::R), is_conf(N64Button::R));

    // Left prong: D-Pad.
    let dpad_pos = pt(-56.0, -8.0);
    let dpad_lit = is_lit(N64Button::DUp)
        || is_lit(N64Button::DDown)
        || is_lit(N64Button::DLeft)
        || is_lit(N64Button::DRight);
    paint_mini_dpad(painter, dpad_pos, scale, dpad_lit);

    // Center prong: Red START, Octagonal Analog Stick, and Z Trigger pill below.
    let start_pos = pt(0.0, -18.0);
    paint_n64_node(
        painter,
        start_pos,
        8.0 * scale,
        START_RED,
        "S",
        is_lit(N64Button::Start),
        is_conf(N64Button::Start),
    );

    let stick_pos = pt(0.0, 12.0);
    let stick_r = 15.0 * scale;
    let d = stick_r * N64_OCTAGON_DIAGONAL_RATIO;
    let oct_pts = vec![
        stick_pos + Vec2::new(0.0, -stick_r),
        stick_pos + Vec2::new(d, -d),
        stick_pos + Vec2::new(stick_r, 0.0),
        stick_pos + Vec2::new(d, d),
        stick_pos + Vec2::new(0.0, stick_r),
        stick_pos + Vec2::new(-d, d),
        stick_pos + Vec2::new(-stick_r, 0.0),
        stick_pos + Vec2::new(-d, -d),
    ];
    let stick_deflected = snapshot.n64_stick.0 != 0 || snapshot.n64_stick.1 != 0;
    let stick_lit = highlight.n64_target == BridgeN64Target::AnalogStick || stick_deflected;
    painter.add(Shape::convex_polygon(
        oct_pts,
        SUBTLE_FILL,
        Stroke::new(if stick_lit { 1.6 } else { 1.0 }, if stick_lit { BUILDING } else { OUTLINE_STROKE }),
    ));
    let nx = (f32::from(snapshot.n64_stick.0) / N64_STICK_VISUAL_SCALE).clamp(-1.0, 1.0);
    let ny = (f32::from(snapshot.n64_stick.1) / N64_STICK_VISUAL_SCALE).clamp(-1.0, 1.0);
    let stick_dot = stick_pos + Vec2::new(nx, -ny) * (stick_r * 0.72);
    painter.circle_filled(stick_dot, 4.2 * scale, if stick_lit { BUILDING } else { TEXT_SECONDARY });

    let z_pos = pt(0.0, 44.0);
    let z_tag = short_n64_shoulder_tag(snapshot, profile, N64Button::Z, "Z");
    paint_shoulder_tag(painter, z_pos, &z_tag, scale, is_lit(N64Button::Z), is_conf(N64Button::Z));

    // Right prong: Green B, Blue A, and 4-Yellow C-Cluster with outer glow ring when CCluster active.
    let b_pos = pt(36.0, 2.0);
    let a_pos = pt(49.0, 15.0);
    paint_n64_node(
        painter,
        b_pos,
        8.5 * scale,
        B_GREEN,
        "B",
        is_lit(N64Button::B),
        is_conf(N64Button::B),
    );
    paint_n64_node(
        painter,
        a_pos,
        8.5 * scale,
        A_BLUE,
        "A",
        is_lit(N64Button::A),
        is_conf(N64Button::A),
    );

    let c_center = pt(62.0, -14.0);
    let c_off = 12.0 * scale;
    let c_r = 5.6 * scale;
    let c_cluster_lit = highlight.n64_target == BridgeN64Target::CCluster;
    if c_cluster_lit {
        painter.circle(
            c_center,
            21.0 * scale,
            Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 26),
            Stroke::new(1.5, BUILDING),
        );
    }
    let c_nodes = [
        (N64Button::CUp, c_center + Vec2::new(0.0, -c_off), Vec2::new(0.0, -1.0)),
        (N64Button::CDown, c_center + Vec2::new(0.0, c_off), Vec2::new(0.0, 1.0)),
        (N64Button::CLeft, c_center + Vec2::new(-c_off, 0.0), Vec2::new(-1.0, 0.0)),
        (N64Button::CRight, c_center + Vec2::new(c_off, 0.0), Vec2::new(1.0, 0.0)),
    ];
    for (btn, pos, dir) in c_nodes {
        let lit = is_lit(btn);
        let conf = is_conf(btn);
        if lit || conf {
            painter.circle_stroke(
                pos,
                c_r + 2.5,
                Stroke::new(1.5, if conf { ALERT } else { BUILDING }),
            );
        }
        painter.circle_filled(pos, c_r, C_YELLOW);
        paint_direction_triangle(
            painter,
            pos,
            c_r * 0.56,
            dir,
            Color32::from_rgb(0x14, 0x16, 0x1E),
        );
    }

    // Hit-test pointer for click-to-rebind directly on the trident.
    let hit_button = pointer_pos.and_then(|p| {
        let candidates = [
            (N64Button::A, a_pos, 12.0 * scale),
            (N64Button::B, b_pos, 12.0 * scale),
            (N64Button::Start, start_pos, 12.0 * scale),
            (N64Button::Z, z_pos, 18.0 * scale),
            (N64Button::L, l_pos, 18.0 * scale),
            (N64Button::R, r_pos, 18.0 * scale),
            (N64Button::CUp, c_nodes[0].1, 9.0 * scale),
            (N64Button::CDown, c_nodes[1].1, 9.0 * scale),
            (N64Button::CLeft, c_nodes[2].1, 9.0 * scale),
            (N64Button::CRight, c_nodes[3].1, 9.0 * scale),
            (N64Button::DUp, dpad_pos, 14.0 * scale),
        ];
        candidates
            .into_iter()
            .find(|&(_, pos, r)| p.distance(pos) <= r)
            .map(|(btn, _, _)| btn)
    });

    // Resolve highlight anchor on the N64 trident.
    let anchor = match highlight.n64_target {
        BridgeN64Target::CCluster => Some(c_center),
        BridgeN64Target::AnalogStick => Some(stick_pos),
        BridgeN64Target::Button(btn) => Some(match btn {
            N64Button::A => a_pos,
            N64Button::B => b_pos,
            N64Button::Start => start_pos,
            N64Button::Z => z_pos,
            N64Button::L => l_pos,
            N64Button::R => r_pos,
            N64Button::CUp => c_nodes[0].1,
            N64Button::CDown => c_nodes[1].1,
            N64Button::CLeft => c_nodes[2].1,
            N64Button::CRight => c_nodes[3].1,
            N64Button::DUp | N64Button::DDown | N64Button::DLeft | N64Button::DRight => dpad_pos,
        }),
    };
    (anchor, hit_button)
}

fn short_n64_shoulder_tag(
    snapshot: &ControlsInspectorSnapshot<'_>,
    profile: ControllerProfile,
    button: N64Button,
    prefix: &str,
) -> String {
    match snapshot.bindings[button.index()].pad_button {
        Some(phys) => format!("{prefix} · {}", profile.glyph_label(phys)),
        None => prefix.to_owned(),
    }
}

fn paint_center_mapping_callout(
    painter: &Painter,
    rect: Rect,
    profile: ControllerProfile,
    snapshot: &ControlsInspectorSnapshot<'_>,
    highlight: BridgeHighlight,
    edit_mode: InputEditMode,
    compact: bool,
) -> Rect {
    let callout_h: f32 = if compact { 92.0 } else { 114.0 };
    let callout = Rect::from_center_size(
        rect.center(),
        Vec2::new(rect.width().max(124.0), callout_h.min(rect.height())),
    );
    let accent = if highlight.is_conflict {
        ALERT
    } else if highlight.is_live_press {
        READY
    } else {
        BUILDING
    };
    let fill = if highlight.is_conflict {
        Color32::from_rgba_unmultiplied(ALERT.r(), ALERT.g(), ALERT.b(), 18)
    } else {
        SURFACE_ELEVATED
    };
    painter.rect(
        callout,
        CornerRadius::same(10),
        fill,
        Stroke::new(1.3, accent),
        StrokeKind::Inside,
    );

    let header = if highlight.is_capturing {
        "LISTENING..."
    } else if highlight.is_conflict {
        "SHARED BINDING"
    } else if highlight.is_live_press {
        "LIVE INPUT"
    } else {
        "ACTIVE MAPPING"
    };
    let dot_pos = Pos2::new(callout.left() + 14.0, callout.top() + 16.0);
    painter.circle_filled(dot_pos, 3.2, accent);
    painter.text(
        Pos2::new(dot_pos.x + 8.0, dot_pos.y),
        Align2::LEFT_CENTER,
        header,
        ui_semibold(9.5),
        accent,
    );

    let (src_text, dst_text, detail_text) = match highlight.n64_target {
        BridgeN64Target::CCluster => (
            "Right Stick".to_owned(),
            "C-Buttons".to_owned(),
            format!(
                "Tilt threshold {}% · live bridge",
                snapshot.right_stick_threshold_percent
            ),
        ),
        BridgeN64Target::AnalogStick => (
            if edit_mode == InputEditMode::Keys {
                "WASD Keys".to_owned()
            } else {
                "Left Stick".to_owned()
            },
            "N64 Analog".to_owned(),
            format!(
                "Octagonal 0.85 · DZ {}%",
                (snapshot.deadzone * 100.0).round() as u8
            ),
        ),
        BridgeN64Target::Button(btn) => {
            let row = snapshot.bindings[btn.index()];
            let src = if edit_mode == InputEditMode::Keys {
                row.key_label.unwrap_or("Unbound").to_owned()
            } else if let Some(phys) = highlight.physical {
                if phys.is_right_stick() {
                    "Right Stick".to_owned()
                } else {
                    profile.glyph_label(phys).to_owned()
                }
            } else {
                row.pad_fallback_label.unwrap_or("Unbound").to_owned()
            };
            let dst = BindingRowData::display_name(btn).to_owned();
            let detail = if highlight.is_capturing {
                "Press any button or Esc to cancel".to_owned()
            } else if highlight.is_conflict {
                "Two N64 controls share this input".to_owned()
            } else {
                BindingRowData::role_hint(btn).to_owned()
            };
            (src, dst, detail)
        }
    };

    // Row: `<Profile>` -> `N64`
    let sub_y = callout.top() + 34.0;
    painter.text(
        Pos2::new(callout.left() + 12.0, sub_y),
        Align2::LEFT_CENTER,
        if edit_mode == InputEditMode::Keys {
            "Keyboard"
        } else {
            profile.short_label()
        },
        ui_regular(10.0),
        TEXT_MUTED,
    );
    painter.text(
        Pos2::new(callout.right() - 12.0, sub_y),
        Align2::RIGHT_CENTER,
        "N64",
        ui_regular(10.0),
        TEXT_MUTED,
    );

    // Main mapping line: `<src>  ->  <dst>`
    let main_y = callout.top() + 52.0;
    painter.text(
        Pos2::new(callout.left() + 12.0, main_y),
        Align2::LEFT_CENTER,
        &src_text,
        ui_semibold(if compact { 11.5 } else { 12.5 }),
        TEXT,
    );
    painter.text(
        Pos2::new(callout.right() - 12.0, main_y),
        Align2::RIGHT_CENTER,
        &dst_text,
        ui_semibold(if compact { 11.5 } else { 12.5 }),
        accent,
    );
    // Crisp vector arrow in center.
    let arrow_c = Pos2::new(callout.center().x, main_y);
    painter.line_segment(
        [Pos2::new(arrow_c.x - 6.0, arrow_c.y), Pos2::new(arrow_c.x + 3.0, arrow_c.y)],
        Stroke::new(1.5, accent),
    );
    paint_direction_triangle(
        painter,
        Pos2::new(arrow_c.x + 4.0, arrow_c.y),
        3.2,
        Vec2::new(1.0, 0.0),
        accent,
    );

    // Detail caption.
    if !compact || callout.height() >= 84.0 {
        painter.text(
            Pos2::new(callout.center().x, callout.bottom() - 18.0),
            Align2::CENTER_CENTER,
            &detail_text,
            ui_medium(10.0),
            TEXT_MUTED,
        );
    }

    callout
}

fn paint_shoulder_tag(
    painter: &Painter,
    center: Pos2,
    label: &str,
    scale: f32,
    lit: bool,
    conflict: bool,
) {
    let font = mono_semibold((9.5 * scale).clamp(8.0, 10.5));
    let fg = if conflict {
        ALERT
    } else if lit {
        Color32::from_rgb(0x11, 0x13, 0x1A)
    } else {
        TEXT_SECONDARY
    };
    let galley = painter.layout_no_wrap(label.to_owned(), font, fg);
    let w = (galley.size().x + 12.0).max(28.0 * scale);
    let h = (14.0 * scale).clamp(13.0, 18.0);
    let rect = Rect::from_center_size(center, Vec2::new(w, h));
    let fill = if conflict {
        Color32::from_rgba_unmultiplied(ALERT.r(), ALERT.g(), ALERT.b(), 44)
    } else if lit {
        BUILDING
    } else {
        RAISED
    };
    let stroke = if conflict {
        Stroke::new(1.2, ALERT)
    } else if lit {
        Stroke::new(1.2, BUILDING)
    } else {
        Stroke::new(0.9, OUTLINE_STROKE)
    };
    painter.rect(rect, CornerRadius::same(5), fill, stroke, StrokeKind::Inside);
    let pos = Align2::CENTER_CENTER.align_size_within_rect(galley.size(), rect);
    painter.galley(pos.min, galley, fg);
}

fn paint_small_capsule(
    painter: &Painter,
    center: Pos2,
    scale: f32,
    lit: bool,
    conflict: bool,
) {
    let rect = Rect::from_center_size(center, Vec2::new(7.5 * scale, 12.0 * scale));
    let stroke_color = if conflict {
        ALERT
    } else if lit {
        BUILDING
    } else {
        OUTLINE_STROKE
    };
    let fill = if lit {
        Color32::from_rgba_unmultiplied(stroke_color.r(), stroke_color.g(), stroke_color.b(), 55)
    } else {
        SUBTLE_FILL
    };
    painter.rect(rect, CornerRadius::same(4), fill, Stroke::new(1.1, stroke_color), StrokeKind::Inside);
}

fn paint_mini_dpad(painter: &Painter, center: Pos2, scale: f32, lit: bool) {
    let arm = 12.0 * scale;
    let thick = 7.5 * scale;
    let fill = if lit {
        Color32::from_rgba_unmultiplied(BUILDING.r(), BUILDING.g(), BUILDING.b(), 55)
    } else {
        SUBTLE_FILL
    };
    let stroke = Stroke::new(if lit { 1.3 } else { 0.9 }, if lit { BUILDING } else { OUTLINE_STROKE });
    let h = Rect::from_center_size(center, Vec2::new(arm * 2.0, thick));
    let v = Rect::from_center_size(center, Vec2::new(thick, arm * 2.0));
    painter.rect(h, CornerRadius::same(2), fill, stroke, StrokeKind::Inside);
    painter.rect(v, CornerRadius::same(2), fill, stroke, StrokeKind::Inside);
}

fn paint_thumbstick(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    raw: (f32, f32),
    lit: bool,
    live: bool,
) {
    let accent = if live { READY } else { BUILDING };
    if lit {
        painter.circle(
            center,
            radius + 3.5,
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 28),
            Stroke::new(1.5, accent),
        );
    }
    painter.circle(
        center,
        radius,
        SUBTLE_FILL,
        Stroke::new(if lit { 1.4 } else { 1.0 }, if lit { accent } else { OUTLINE_STROKE }),
    );
    let dx = raw.0.clamp(-1.0, 1.0);
    let dy = raw.1.clamp(-1.0, 1.0);
    let cap = center + Vec2::new(dx, -dy) * (radius * 0.45);
    painter.circle(
        cap,
        radius * 0.56,
        if lit {
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 65)
        } else {
            RAISED
        },
        Stroke::new(1.0, if lit { accent } else { OUTLINE_STROKE }),
    );
}

fn paint_face_dot(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    profile: ControllerProfile,
    button: PhysicalButton,
    lit: bool,
    conflict: bool,
) {
    let ring = if conflict {
        ALERT
    } else if lit {
        BUILDING
    } else {
        match (profile, button) {
            (ControllerProfile::PlayStation, PhysicalButton::South) => PS_CROSS_BLUE,
            (ControllerProfile::PlayStation, PhysicalButton::East) => PS_CIRCLE_RED,
            (ControllerProfile::PlayStation, PhysicalButton::West) => PS_SQUARE_PINK,
            (ControllerProfile::PlayStation, PhysicalButton::North) => PS_TRIANGLE_GREEN,
            (ControllerProfile::Xbox, PhysicalButton::South) => READY,
            (ControllerProfile::Xbox, PhysicalButton::East) => ALERT,
            (ControllerProfile::Xbox, PhysicalButton::West) => A_BLUE,
            (ControllerProfile::Xbox, PhysicalButton::North) => BUILDING,
            _ => OUTLINE_STROKE,
        }
    };
    if lit || conflict {
        painter.circle(
            center,
            radius + 3.0,
            Color32::from_rgba_unmultiplied(ring.r(), ring.g(), ring.b(), 34),
            Stroke::new(1.4, ring),
        );
    }
    painter.circle(center, radius, SUBTLE_FILL, Stroke::new(1.2, ring));
    if profile == ControllerProfile::PlayStation {
        let shape = match button {
            PhysicalButton::South => PsShape::Cross,
            PhysicalButton::East => PsShape::Circle,
            PhysicalButton::West => PsShape::Square,
            _ => PsShape::Triangle,
        };
        paint_ps_shape(painter, center, radius * 0.45, shape, ring);
    } else {
        painter.text(
            center,
            Align2::CENTER_CENTER,
            profile.glyph_label(button),
            ui_semibold((radius * 1.15).clamp(7.5, 11.0)),
            if lit || conflict { TEXT } else { ring },
        );
    }
}

fn paint_n64_node(
    painter: &Painter,
    center: Pos2,
    radius: f32,
    color: Color32,
    label: &str,
    lit: bool,
    conflict: bool,
) {
    if lit || conflict {
        let halo = if conflict { ALERT } else { BUILDING };
        painter.circle(
            center,
            radius + 3.2,
            Color32::from_rgba_unmultiplied(halo.r(), halo.g(), halo.b(), 36),
            Stroke::new(1.5, halo),
        );
    }
    painter.circle_filled(center, radius, color);
    painter.text(
        center,
        Align2::CENTER_CENTER,
        label,
        ui_semibold((radius * 1.1).clamp(7.5, 11.5)),
        Color32::WHITE,
    );
}

/// Paint a crisp dashed quadratic Bezier curve between `a` and `b`.
fn paint_dashed_curve(painter: &Painter, a: Pos2, b: Pos2, color: Color32) {
    let ctrl = Pos2::new((a.x + b.x) * 0.5, a.y.min(b.y) - 10.0);
    let steps = 16usize;
    let stroke = Stroke::new(1.6, color);
    for i in (0..steps).step_by(2) {
        let t0 = i as f32 / steps as f32;
        let t1 = ((i + 1) as f32 / steps as f32).min(1.0);
        let p0 = eval_quad(a, ctrl, b, t0);
        let p1 = eval_quad(a, ctrl, b, t1);
        painter.line_segment([p0, p1], stroke);
    }
}

fn eval_quad(p0: Pos2, p1: Pos2, p2: Pos2, t: f32) -> Pos2 {
    let u = 1.0 - t;
    Pos2::new(
        u * u * p0.x + 2.0 * u * t * p1.x + t * t * p2.x,
        u * u * p0.y + 2.0 * u * t * p1.y + t * t * p2.y,
    )
}
