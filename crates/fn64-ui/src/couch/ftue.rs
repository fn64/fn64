//! First launch and live controller check.
use egui::{vec2, Color32, Pos2, Rect, RichText, Sense, Shape, Stroke, Ui, Vec2};
use super::focus::{FocusGraph, FocusZone, FocusZoneId};
use super::logo::paint_app_mark;
use super::model::{CouchCommand, CouchGame, FtueState, LivePadPreview};
use super::theme::{
    display_font, mono_medium, ui_medium, ui_semibold, BUILDING, CANVAS, FOCUS_RING, HAIRLINE,
    HAIRLINE_STRONG, READY, TEXT, TEXT_SECONDARY,
};
use super::widgets::{child_at, primary_button, secondary_button};

const N64_OCTAGON_DIAGONAL_RATIO: f32 = 0.85;
const N64_STICK_MAX: f32 = 80.;

#[derive(Default, Debug)]
pub struct FtueViewState {
    pub active_step: usize,
    pub focus: FocusGraph,
}

impl FtueViewState {
    pub fn focus_graph(&self) -> &FocusGraph {
        &self.focus
    }
}

pub fn draw(
    ui: &mut Ui,
    state: &FtueState<'_>,
    view: &mut FtueViewState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    draw_with_games(ui, state, &[], false, view, commands)
}

fn cartridge(ui: &mut Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(134., 92.), Sense::hover());
    let p = ui.painter();
    let at = |x: f32, y: f32| r.center() + egui::emath::Rot2::from_angle(-0.16) * vec2(x, y);
    let poly = |vertices: &[(f32, f32)], color| {
        p.add(Shape::convex_polygon(
            vertices.iter().map(|&(x, y)| at(x, y)).collect(),
            color,
            Stroke::NONE,
        ));
    };
    let plate = |w: f32, h: f32, y: f32, color| {
        poly(&[(-w, y - h), (w, y - h), (w, y + h), (-w, y + h)], color)
    };
    plate(55., 31., 5., Color32::from_rgb(106, 125, 159));
    poly(
        &[
            (-56., -25.),
            (-32., -33.),
            (0., -36.),
            (32., -33.),
            (56., -25.),
            (56., 32.),
            (-56., 32.),
        ],
        Color32::from_rgb(219, 230, 245),
    );
    plate(39., 29., -2., Color32::from_rgb(148, 169, 198));
    plate(37., 28., -3., Color32::from_rgb(219, 230, 245));
    plate(33., 22., -2., Color32::from_rgb(34, 44, 70));
    p.circle_filled(at(4., -5.), 11., Color32::from_rgb(255, 241, 190));
    poly(
        &[(-33., 6.), (-15., -10.), (12., 17.), (-33., 17.)],
        Color32::from_rgb(151, 94, 175),
    );
    poly(
        &[(-1., 18.), (33., -7.), (33., 18.)],
        Color32::from_rgb(255, 191, 116),
    );
    poly(
        &[(-33., 12.), (-16., 6.), (7., 18.), (-33., 20.)],
        Color32::from_rgb(59, 76, 131),
    );
    for x in [-51., 42.] {
        for y in [3., 8., 13.] {
            p.line_segment(
                [at(x, y), at(x + 9., y)],
                Stroke::new(2., Color32::from_rgb(144, 167, 192)),
            );
        }
    }
    for (x, y) in [(-43., -39.), (55., -29.)] {
        for (a, b) in [(2., 8.), (7., 2.)] {
            poly(
                &[(x - a, y), (x, y - b), (x + a, y), (x, y + b)],
                Color32::from_rgb(255, 210, 138),
            );
        }
    }
}

fn input_check(
    ui: &mut Ui,
    state: &FtueState<'_>,
    zone: &mut FocusZone,
    commands: &mut Vec<CouchCommand>,
) {
    let pad = state.pad_preview.unwrap_or_default();
    let gamepad = pad.connected && state.glyph_set.is_gamepad();
    let moving = pad.n64_stick_x != 0 || pad.n64_stick_y != 0;
    let active = moving || pad.buttons_mask != 0;
    let device = if gamepad { pad.device_name } else { "Keyboard" };
    ui.label(
        RichText::new(format!("1   Check input       {device}"))
            .font(ui_semibold(14.))
            .color(TEXT_SECONDARY),
    );
    ui.add_space(3.);
    let keys = if gamepad {
        [
            ("A", 0x8000),
            ("B", 0x4000),
            ("Z", 0x2000),
            ("Start", 0x1000),
            ("L", 0x20),
            ("R", 0x10),
            ("C", 0xf),
        ]
    } else {
        [
            ("WASD", 0),
            ("Arrows", 0),
            ("Z", 0x4000),
            ("X", 0x8000),
            ("Shift", 0x2000),
            ("Enter", 0x1000),
            ("IJKL", 0xf),
        ]
    };
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 5.;
        let gap = (ui.available_width() - if gamepad { 276. } else { 356. }) * 0.5;
        ui.add_space(gap.max(0.));
        if gamepad && state.has_analog_stick {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(40.), Sense::hover());
            paint_octagon_stick(ui.painter(), r, &pad);
        }
        for (key, mask) in keys {
            let lit = if mask == 0 {
                moving
            } else {
                pad.buttons_mask & mask != 0
            };
            egui::Frame::new()
                .fill(if lit {
                    READY
                } else {
                    Color32::from_rgb(36, 45, 62)
                })
                .inner_margin(egui::Margin::symmetric(7, 5))
                .corner_radius(6)
                .stroke(Stroke::new(1., HAIRLINE_STRONG))
                .show(ui, |ui| {
                    ui.label(RichText::new(key).font(mono_medium(12.)).color(if lit {
                        CANVAS
                    } else {
                        TEXT
                    }));
                });
        }
    });
    if state.has_analog_stick && gamepad {
        let r = secondary_button(ui, "Calibrate Stick…");
        zone.register(r.id);
        if r.clicked() {
            commands.push(CouchCommand::BeginStickCalibration);
        }
    }
    ui.label(
        RichText::new(if active {
            "Input detected"
        } else if gamepad {
            "Press a button"
        } else {
            "Press WASD, Z, or X"
        })
        .font(ui_medium(13.))
        .color(if active { READY } else { TEXT_SECONDARY }),
    );
}

pub(super) fn draw_with_games(
    ui: &mut Ui,
    state: &FtueState<'_>,
    games: &[CouchGame<'_>],
    hovering: bool,
    view: &mut FtueViewState,
    commands: &mut Vec<CouchCommand>,
) -> bool {
    if !state.visible {
        return false;
    }
    view.focus.begin_frame();
    let mut input = FocusZone::new(FocusZoneId::FTUE_STEP_1);
    let mut actions = FocusZone::new(FocusZoneId::FTUE_STEP_2);
    let screen = ui.ctx().content_rect();
    let p = ui.painter();
    p.rect_filled(screen, 0, Color32::from_rgb(12, 16, 25));
    let origin = screen.min + screen.size() * vec2(0.64, 0.10);
    for k in (1..=48).rev() {
        p.circle_filled(
            origin,
            screen.width() * k as f32 / 65.,
            Color32::from_rgba_unmultiplied(67, 106, 170, 3),
        );
    }
    let pos = screen.min + vec2(screen.width() * 0.045, 14.);
    paint_app_mark(p, Rect::from_min_size(pos, Vec2::splat(37.)));
    p.text(
        pos + vec2(46., 18.),
        egui::Align2::LEFT_CENTER,
        "fn64",
        display_font(25.),
        TEXT,
    );
    let mut body = child_at(
        ui,
        Rect::from_min_max(screen.min + vec2(10., 62.), screen.max - vec2(10., 8.)),
    );
    let ready = state.indexed_game_count > 0;
    view.active_step = usize::from(ready);
    let height = body.available_height();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(&mut body, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(((height - 502.) * 0.5).max(0.));
                let width = (ui.available_width() - 48.).min(466.);
                egui::Frame::new()
                    .inner_margin(22)
                    .corner_radius(26)
                    .fill(Color32::from_rgba_unmultiplied(30, 38, 54, 222))
                    .stroke(Stroke::new(
                        1.,
                        if hovering { READY } else { HAIRLINE_STRONG },
                    ))
                    .show(ui, |ui| {
                        ui.set_width(width);
                        ui.spacing_mut().item_spacing.y = 8.;
                        if height > 435. {
                            cartridge(ui);
                        }
                        ui.label(
                            RichText::new(if hovering {
                                "Release to add"
                            } else {
                                "Drop a game to play."
                            })
                            .font(display_font(33.))
                            .color(TEXT),
                        );
                        ui.add_space(6.);
                        input_check(ui, state, &mut input, commands);
                        ui.add_space(3.);
                        ui.separator();
                        ui.label(
                            RichText::new(
                                "2   Choose a folder with .z64, .n64, .v64 or .zip files",
                            )
                            .font(ui_semibold(14.))
                            .color(TEXT_SECONDARY),
                        );
                        if ready {
                            if let Some(game) = games.iter().find(|g| g.available) {
                                ui.label(RichText::new(game.title).color(TEXT));
                            }
                            let r = primary_button(ui, "Start Playing");
                            actions.register(r.id);
                            if r.clicked() {
                                commands.push(CouchCommand::CompleteFtue);
                                if let Some(game) = games.iter().find(|g| g.available) {
                                    commands.push(CouchCommand::Play {
                                        id: game.id.to_owned(),
                                    });
                                }
                            }
                        } else {
                            let r = primary_button(ui, "Add Games Folder…");
                            actions.register(r.id);
                            if r.clicked() {
                                commands.push(CouchCommand::AddLibraryFolder);
                            }
                            let free = secondary_button(ui, "Try Free Open-Source Games");
                            actions.register(free.id);
                            if free.clicked() {
                                commands.push(CouchCommand::OpenFreeGames);
                            }
                            ui.label(
                                RichText::new("Optional curated open-source N64 games downloaded on demand")
                                    .font(ui_medium(12.))
                                    .color(TEXT_SECONDARY),
                            );
                        }
                        let mut auto = state.auto_fetch_art;
                        let art = ui
                            .scope(|ui| {
                                ui.visuals_mut().widgets.inactive.bg_stroke =
                                    Stroke::new(1.5, TEXT_SECONDARY);
                                ui.visuals_mut().widgets.hovered.bg_stroke = Stroke::new(1.5, TEXT);
                                ui.checkbox(
                                    &mut auto,
                                    RichText::new("Fetch Box Art Automatically")
                                        .font(ui_medium(13.))
                                        .color(TEXT_SECONDARY),
                                )
                            })
                            .inner;
                        actions.register(art.id);
                        if art.changed() {
                            commands.push(CouchCommand::SetAutoFetchArt(auto));
                        }
                        ui.horizontal(|ui| {
                            ui.add_space(((width - 275.) * 0.5).max(0.));
                            let join = secondary_button(ui, "Join a Room");
                            actions.register(join.id);
                            if join.clicked() {
                                commands.push(CouchCommand::OpenJoinModal);
                            }
                            let skip = secondary_button(ui, "Skip to Library");
                            actions.register(skip.id);
                            if skip.clicked() {
                                commands.push(CouchCommand::SkipFtue);
                            }
                        });
                    });
            });
        });
    view.focus.register_zone(input);
    view.focus.register_zone(actions);
    view.focus.ensure_valid_focus();
    true
}

fn paint_octagon_stick(painter: &egui::Painter, rect: Rect, pad: &LivePadPreview<'_>) {
    let center = rect.center();
    let radius = (rect.width().min(rect.height()) * 0.44).max(16.0);

    // Subtle outer raw circle.
    painter.circle_stroke(center, radius, Stroke::new(1.0, HAIRLINE));

    // 8-vertex N64 octagonal gate (`±80` cardinals, `±68` diagonals = 0.85 ratio).
    let mut oct = Vec::with_capacity(8);
    for i in 0..8 {
        let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
        let r = if i % 2 == 0 {
            radius
        } else {
            radius * N64_OCTAGON_DIAGONAL_RATIO * std::f32::consts::SQRT_2 * 0.707_106_77
        };
        oct.push(Pos2::new(
            center.x + r * angle.cos(),
            center.y - r * angle.sin(),
        ));
    }
    painter.add(Shape::convex_polygon(
        oct.clone(),
        Color32::from_rgba_unmultiplied(20, 23, 32, 220),
        Stroke::new(1.2, HAIRLINE_STRONG),
    ));

    // Cardinal crosshair hairlines.
    painter.line_segment(
        [
            Pos2::new(center.x - radius, center.y),
            Pos2::new(center.x + radius, center.y),
        ],
        Stroke::new(0.8, HAIRLINE),
    );
    painter.line_segment(
        [
            Pos2::new(center.x, center.y - radius),
            Pos2::new(center.x, center.y + radius),
        ],
        Stroke::new(0.8, HAIRLINE),
    );

    // Live deflection vector (prefers calibrated N64 output, falls back to raw).
    let (nx, ny) = if pad.n64_stick_x != 0 || pad.n64_stick_y != 0 {
        (
            (pad.n64_stick_x as f32 / N64_STICK_MAX).clamp(-1.0, 1.0),
            (pad.n64_stick_y as f32 / N64_STICK_MAX).clamp(-1.0, 1.0),
        )
    } else {
        (
            pad.raw_stick_x.clamp(-1.0, 1.0),
            pad.raw_stick_y.clamp(-1.0, 1.0),
        )
    };
    let tip = Pos2::new(center.x + nx * radius, center.y - ny * radius);
    painter.line_segment([center, tip], Stroke::new(1.8, BUILDING));
    painter.circle_filled(tip, 4.5, FOCUS_RING);
    painter.circle_stroke(tip, 4.5, Stroke::new(1.2, BUILDING));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::couch::model::{
        ControllerFamily, ControllerPreset, InputGlyphSet, LaunchRoute, NativeStatus,
    };
    use crate::couch::theme::apply_couch_theme;

    fn run_ftue(
        ctx: &egui::Context,
        state: &FtueState<'_>,
        games: &[CouchGame<'_>],
        view: &mut FtueViewState,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Vec<CouchCommand>, bool) {
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0))),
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
            painted = draw_with_games(ui, state, games, false, view, &mut commands);
        });
        out.textures_delta.clear();
        (out, commands, painted)
    }

    fn find_label(out: &egui::FullOutput, text: &str) -> Option<Pos2> {
        out.shapes.iter().find_map(|clipped| match &clipped.shape {
            Shape::Text(shape) if shape.galley.text() == text => {
                Some(shape.visual_bounding_rect().center())
            }
            _ => None,
        })
    }

    fn click_events(pos: Pos2) -> Vec<egui::Event> {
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
    fn keyboard_preview_lights_immediately_and_hides_analog_controls() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut view = FtueViewState::default();
        let mut state = FtueState {
            visible: true,
            pad_preview: Some(LivePadPreview::default()),
            ..Default::default()
        };
        let (idle, _, _) = run_ftue(&ctx, &state, &[], &mut view, vec![]);
        for label in ["Calibrate Stick…", "Use Keyboard", "Input detected"] {
            assert!(find_label(&idle, label).is_none(), "{label}");
        }
        for label in ["Press WASD, Z, or X", "WASD", "Z", "X", "Shift", "Enter"] {
            assert!(find_label(&idle, label).is_some(), "{label}");
        }
        state.pad_preview.as_mut().unwrap().buttons_mask = 0x4000;
        let (pressed, _, _) = run_ftue(&ctx, &state, &[], &mut view, vec![]);
        assert!(find_label(&pressed, "Input detected").is_some());
        state.pad_preview.as_mut().unwrap().buttons_mask = 0;
        state.pad_preview.as_mut().unwrap().n64_stick_x = 80;
        let (moving, _, _) = run_ftue(&ctx, &state, &[], &mut view, vec![]);
        assert!(find_label(&moving, "Input detected").is_some());
    }

    #[test]
    fn ftue_hidden_returns_false_without_painting() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut view = FtueViewState::default();
        let state = FtueState {
            visible: false,
            ..FtueState::default()
        };
        let (_, cmds, painted) = run_ftue(&ctx, &state, &[], &mut view, Vec::new());
        assert!(!painted);
        assert!(cmds.is_empty());
    }

    #[test]
    fn ftue_analog_input_and_games_folder_actions() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut view = FtueViewState::default();
        let state = FtueState {
            visible: true,
            completed: false,
            indexed_game_count: 0,
            has_analog_stick: true,
            auto_fetch_art: true,
            pad_preview: Some(LivePadPreview {
                device_name: "USB Gamepad",
                family: ControllerFamily::Generic,
                connected: true,
                preset: ControllerPreset::ModernDualStick,
                raw_stick_x: 0.5,
                raw_stick_y: 0.4,
                n64_stick_x: 40,
                n64_stick_y: 34,
                buttons_mask: 0x8000,
            }),
            auto_save_on_exit: true,
            glyph_set: ControllerFamily::Generic.glyph_set(),
        };
        // Two frames for layout settlement.
        let _ = run_ftue(&ctx, &state, &[], &mut view, Vec::new());
        let (out, _, painted) = run_ftue(&ctx, &state, &[], &mut view, Vec::new());
        assert!(painted);
        for (label, command) in [
            ("Calibrate Stick…", CouchCommand::BeginStickCalibration),
            ("Add Games Folder…", CouchCommand::AddLibraryFolder),
            ("Try Free Open-Source Games", CouchCommand::OpenFreeGames),
            ("Join a Room", CouchCommand::OpenJoinModal),
            ("Skip to Library", CouchCommand::SkipFtue),
            (
                "Fetch Box Art Automatically",
                CouchCommand::SetAutoFetchArt(false),
            ),
        ] {
            let pos = find_label(&out, label).unwrap_or_else(|| panic!("missing {label}"));
            let (_, commands, _) = run_ftue(&ctx, &state, &[], &mut view, click_events(pos));
            assert_eq!(commands, [command]);
        }
        assert_eq!(view.focus_graph().zones().len(), 2);
        let digital = FtueState {
            has_analog_stick: false,
            ..state
        };
        let (out, _, _) = run_ftue(&ctx, &digital, &[], &mut view, vec![]);
        assert!(find_label(&out, "Calibrate Stick…").is_none());
    }

    #[test]
    fn ftue_step_progression_enables_start_playing_once_games_are_indexed() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut view = FtueViewState::default();
        let games = [CouchGame {
            id: "alpenglow",
            title: "Alpenglow GP",
            raw_title: None,
            genre: Some("Racing"),
            year: None,
            developer: None,
            players: None,
            summary: None,
            detail: Some("USA / Cached Native"),
            disambiguator: None,
            content_hash: "aa",
            native: NativeStatus::Ready,
            native_elapsed: None,
            recent: false,
            available: true,
            launch_route: LaunchRoute::CachedNative,
            favorite: false,
            duplicate_count: 0,
            custom_cover: None,
            has_custom_cover: false,
        }];
        let state = FtueState {
            visible: true,
            completed: false,
            indexed_game_count: 1,
            has_analog_stick: false,
            auto_fetch_art: true,
            pad_preview: None,
            auto_save_on_exit: true,
            glyph_set: InputGlyphSet::KeyboardMouse,
        };
        let _ = run_ftue(&ctx, &state, &games, &mut view, Vec::new());
        let (out, _, _) = run_ftue(&ctx, &state, &games, &mut view, Vec::new());
        assert!(find_label(&out, "Add Games Folder…").is_none());
        assert!(find_label(&out, "Alpenglow GP").is_some());
        assert_eq!(view.active_step, 1);

        let start_pos = find_label(&out, "Start Playing").unwrap();
        let (_, cmds, _) = run_ftue(&ctx, &state, &games, &mut view, click_events(start_pos));
        assert_eq!(
            cmds,
            [
                CouchCommand::CompleteFtue,
                CouchCommand::Play {
                    id: "alpenglow".into(),
                },
            ]
        );
    }
}
