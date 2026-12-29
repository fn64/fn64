//! Local profile snapshots and controls. The shell owns paths, images and persistence.

use egui::{
    vec2, Color32, CornerRadius, Id, Key, Painter, Rect, Response, RichText, Sense, Shape, Stroke,
    StrokeKind, TextureId, Ui, Vec2,
};
use serde::{Deserialize, Serialize};

use super::focus::{
    FocusActivation, FocusBackOutcome, FocusDirection, FocusGraph, FocusZone, FocusZoneId,
    ZoneLayout, SCROLL_INTO_VIEW_MARGIN_PT,
};
use super::theme::{
    display_font, ui_medium, ui_semibold, ALERT, CANVAS, FOCUS_RING, HAIRLINE, HAIRLINE_STRONG,
    RAISED, SURFACE, SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{paint_focus_ring, primary_button, secondary_button};
use crate::GamepadNavEvent;

pub const DEFAULT_PROFILE_ID: &str = "default";
pub const MAX_NAME_CHARS: usize = 24;
pub const ACCENTS: [[u8; 3]; 8] = [
    [115, 184, 255],
    [164, 148, 255],
    [241, 154, 216],
    [255, 139, 126],
    [255, 191, 107],
    [220, 225, 115],
    [113, 221, 166],
    [96, 212, 221],
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltInAvatar {
    ControllerPort,
    Star,
    Bolt,
    Crown,
    Rocket,
    Shield,
    Flame,
    Gem,
    Orbit,
    Wave,
    Prism,
    Spark,
}

impl BuiltInAvatar {
    pub const ALL: [Self; 12] = [
        Self::ControllerPort,
        Self::Star,
        Self::Bolt,
        Self::Crown,
        Self::Rocket,
        Self::Shield,
        Self::Flame,
        Self::Gem,
        Self::Orbit,
        Self::Wave,
        Self::Prism,
        Self::Spark,
    ];
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileAvatar {
    BuiltIn {
        icon: BuiltInAvatar,
        accent_rgb: [u8; 3],
    },
    CustomImage,
}

impl Default for ProfileAvatar {
    fn default() -> Self {
        Self::BuiltIn {
            icon: BuiltInAvatar::ControllerPort,
            accent_rgb: ACCENTS[0],
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserProfile {
    pub id: String,
    pub name: String,
    pub avatar: ProfileAvatar,
    pub created_at_epoch_s: u64,
}

fn color([r, g, b]: [u8; 3]) -> Color32 {
    Color32::from_rgb(r, g, b)
}

fn paint_glyph(painter: &Painter, rect: Rect, icon: BuiltInAvatar, accent: Color32) {
    let ink = if accent.intensity() < 0.45 {
        TEXT
    } else {
        CANVAS
    };
    let unit = rect.width() / 32.0;
    let at = |x: i8, y: i8| rect.center() + vec2(f32::from(x), f32::from(y)) * unit;
    let stroke = Stroke::new((unit * 2.0).max(1.3), ink);
    let line = |points: &[(i8, i8)]| {
        painter.add(Shape::line(
            points.iter().map(|&(x, y)| at(x, y)).collect(),
            stroke,
        ));
    };
    let outline = |points: &[(i8, i8)]| {
        painter.add(Shape::closed_line(
            points.iter().map(|&(x, y)| at(x, y)).collect(),
            stroke,
        ));
    };
    match icon {
        BuiltInAvatar::ControllerPort => super::paint_controller_port(painter, rect, ink, accent),
        BuiltInAvatar::Star => outline(&[
            (0, -10),
            (3, -3),
            (10, -3),
            (5, 2),
            (6, 9),
            (0, 5),
            (-6, 9),
            (-5, 2),
            (-10, -3),
            (-3, -3),
        ]),
        BuiltInAvatar::Bolt => outline(&[(2, -10), (-7, 2), (-1, 2), (-2, 10), (7, -2), (1, -2)]),
        BuiltInAvatar::Crown => {
            outline(&[
                (-10, -5),
                (-5, 0),
                (0, -8),
                (5, 0),
                (10, -5),
                (7, 5),
                (-7, 5),
            ]);
            line(&[(-6, 8), (6, 8)]);
        }
        BuiltInAvatar::Rocket => {
            outline(&[(-6, 1), (1, -6), (8, -8), (6, -1), (-1, 6)]);
            line(&[(-6, 1), (-9, 0), (-5, -4), (-1, -4)]);
            line(&[(-1, 6), (0, 9), (4, 5), (4, 1)]);
            line(&[(-5, 5), (-8, 8)]);
            painter.circle_filled(at(2, -2), 1.6 * unit, ink);
        }
        BuiltInAvatar::Shield => {
            outline(&[
                (0, -9),
                (8, -6),
                (7, 3),
                (4, 7),
                (0, 10),
                (-4, 7),
                (-7, 3),
                (-8, -6),
            ]);
            line(&[(-4, 0), (-1, 3), (4, -3)]);
        }
        BuiltInAvatar::Flame => {
            outline(&[
                (-3, 9),
                (-7, 5),
                (-8, 0),
                (-4, 2),
                (-4, -3),
                (0, -10),
                (2, -3),
                (6, -5),
                (8, 1),
                (6, 6),
                (3, 9),
            ]);
            line(&[(-2, 8), (-2, 5), (1, 1), (3, 7)]);
        }
        BuiltInAvatar::Gem => {
            outline(&[(-10, -2), (-6, -7), (6, -7), (10, -2), (0, 9)]);
            line(&[(-10, -2), (10, -2)]);
            line(&[(-3, -2), (0, 8), (3, -2)]);
        }
        BuiltInAvatar::Orbit => {
            painter.circle_stroke(rect.center(), 7.0 * unit, stroke);
            line(&[(-9, 2), (-11, 6), (-5, 6), (6, 1), (11, -5), (9, -6)]);
            painter.circle_filled(at(-5, -5), 2.5 * unit, ink);
        }
        BuiltInAvatar::Wave => {
            for y in [-3, 3] {
                line(&[
                    (-10, y + 1),
                    (-6, y - 2),
                    (-3, y - 2),
                    (3, y + 2),
                    (6, y + 2),
                    (10, y - 1),
                ]);
            }
        }
        BuiltInAvatar::Prism => {
            outline(&[(0, -10), (10, 7), (-10, 7)]);
            line(&[(-5, 6), (0, -3), (5, 6)]);
        }
        BuiltInAvatar::Spark => {
            outline(&[
                (-2, -9),
                (1, -1),
                (8, 2),
                (1, 4),
                (-2, 10),
                (-4, 4),
                (-10, 2),
                (-4, -1),
            ]);
            line(&[(6, -9), (6, -3)]);
            line(&[(3, -6), (9, -6)]);
        }
    }
}

fn paint_avatar(ui: &Ui, rect: Rect, avatar: ProfileAvatar, texture: Option<TextureId>) {
    let radius = rect.width() * 0.5;
    match avatar {
        ProfileAvatar::BuiltIn { icon, accent_rgb } => {
            let accent = color(accent_rgb);
            ui.painter().circle_filled(rect.center(), radius, accent);
            paint_glyph(ui.painter(), rect, icon, accent);
        }
        ProfileAvatar::CustomImage => {
            ui.painter().circle_filled(rect.center(), radius, RAISED);
            if let Some(id) = texture {
                egui::Image::new((id, rect.size()))
                    .corner_radius(radius as u8)
                    .paint_at(ui, rect);
            } else {
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "…",
                    ui_medium(radius),
                    TEXT_SECONDARY,
                );
            }
        }
    }
}

/// Draw at the right edge of the remaining header. Submit `zone` with the other
/// header controls and open the modal when the response is activated.
pub fn draw_profile_chip(
    ui: &mut Ui,
    active: &UserProfile,
    texture: Option<TextureId>,
    zone: &mut FocusZone,
) -> Response {
    let width = ui.available_width();
    let mut job =
        egui::text::LayoutJob::simple_singleline(active.name.clone(), ui_semibold(14.0), TEXT);
    job.wrap.max_width = (width - 70.0).clamp(1.0, 156.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let name = ui.painter().layout_job(job);
    let size = vec2((name.size().x + 70.0).min(width), 40.0);
    let response = ui
        .allocate_ui_with_layout(
            vec2(width, size.y),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                let (rect, response) = ui.allocate_exact_size(size, Sense::click());
                ui.painter().rect(
                    rect,
                    20,
                    if response.hovered() {
                        RAISED
                    } else {
                        SURFACE_ELEVATED
                    },
                    Stroke::new(1.0, HAIRLINE_STRONG),
                    StrokeKind::Inside,
                );
                let center = rect.left_center() + vec2(20.0, 0.0);
                paint_avatar(
                    ui,
                    Rect::from_center_size(center, Vec2::splat(30.0)),
                    active.avatar,
                    texture,
                );
                ui.painter().galley(
                    rect.left_center() + vec2(43.0, -0.5 * name.size().y),
                    name,
                    TEXT,
                );
                let arrow = rect.right_center() - vec2(16.0, 0.0);
                ui.painter().add(Shape::line(
                    vec![
                        arrow + vec2(-4.0, -2.0),
                        arrow + vec2(0.0, 2.0),
                        arrow + vec2(4.0, -2.0),
                    ],
                    Stroke::new(1.5, TEXT_SECONDARY),
                ));
                paint_focus_ring(ui, &response);
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &active.name)
                });
                response
            },
        )
        .inner;
    zone.register_with_rect(response.id, response.rect);
    response
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfilePickerAction {
    Close,
    SwitchProfile(String),
    CreateProfile {
        name: String,
        avatar: ProfileAvatar,
    },
    UpdateProfile {
        id: String,
        name: String,
        avatar: ProfileAvatar,
    },
    PickCustomAvatar(String),
    DeleteProfile(String),
}

#[derive(Default)]
struct Editor {
    id: Option<String>,
    name: String,
    avatar: ProfileAvatar,
    original: ProfileAvatar,
    confirming_delete: bool,
}

#[derive(Default)]
pub struct ProfilePickerState {
    focus: FocusGraph,
    editor: Option<Editor>,
    activation: Option<Id>,
    back: bool,
}

impl ProfilePickerState {
    pub fn focus_graph(&self) -> &FocusGraph {
        &self.focus
    }

    /// Route navigation here while the modal owns input. Back unwinds typing,
    /// delete confirmation, editor and switcher in that order.
    pub fn handle_gamepad_nav(&mut self, event: GamepadNavEvent) -> bool {
        use GamepadNavEvent::*;
        let direction = match event {
            ToggleOverlay => return false,
            Up => FocusDirection::Up,
            Down => FocusDirection::Down,
            Left => FocusDirection::Left,
            Right => FocusDirection::Right,
            PrevTab => FocusDirection::Prev,
            NextTab => FocusDirection::Next,
            Activate => {
                if self.focus.trap_guard().is_editing() {
                    self.focus.back();
                } else if let FocusActivation::ActivateControl(id) = self.focus.activate() {
                    self.activation = Some(id);
                }
                return true;
            }
            Back => {
                self.back = self.focus.back() == FocusBackOutcome::PropagateBack;
                return true;
            }
        };
        self.focus.navigate(direction);
        true
    }

    fn keyboard(&mut self, ui: &Ui) {
        use GamepadNavEvent::*;
        let editing = self.focus.trap_guard().is_editing();
        let event = ui.input_mut(|i| {
            if i.consume_key(egui::Modifiers::NONE, Key::Escape) {
                return Some(Back);
            }
            if i.consume_key(egui::Modifiers::NONE, Key::Enter) {
                return Some(Activate);
            }
            if editing {
                return None;
            }
            if i.consume_key(egui::Modifiers::SHIFT, Key::Tab) {
                return Some(PrevTab);
            }
            [
                (Key::Tab, NextTab),
                (Key::Space, Activate),
                (Key::ArrowUp, Up),
                (Key::ArrowDown, Down),
                (Key::ArrowLeft, Left),
                (Key::ArrowRight, Right),
            ]
            .into_iter()
            .find_map(|(k, e)| i.consume_key(egui::Modifiers::NONE, k).then_some(e))
        });
        if let Some(event) = event {
            self.handle_gamepad_nav(event);
        }
    }
}

enum Change {
    Edit(Editor),
    ConfirmDelete,
    Back,
    Emit(ProfilePickerAction),
}

struct Controls<'a> {
    graph: &'a mut FocusGraph,
    activation: Option<Id>,
    clicked: Option<(FocusZoneId, Id)>,
}

impl Controls<'_> {
    fn button(&mut self, zone: &mut FocusZone, response: Response) -> bool {
        zone.register_enabled_with_rect(response.id, response.enabled(), response.rect);
        if response.hovered() {
            self.graph.on_pointer_hover(zone.id(), response.id);
        }
        if response.clicked_by(egui::PointerButton::Primary) {
            self.clicked = Some((zone.id(), response.id));
        }
        response.enabled() && (response.clicked() || self.activation == Some(response.id))
    }

    fn name(&mut self, ui: &mut Ui, name: &mut String) {
        let mut zone = row("profiles.name");
        let response = ui.add(
            egui::TextEdit::singleline(name)
                .desired_width(f32::INFINITY)
                .char_limit(MAX_NAME_CHARS)
                .font(ui_medium(16.0))
                .hint_text("Display name"),
        );
        zone.register_text_edit_with_rect(response.id, true, response.rect);
        if response.hovered() {
            self.graph.on_pointer_hover(zone.id(), response.id);
        }
        if response.clicked_by(egui::PointerButton::Primary) {
            self.clicked = Some((zone.id(), response.id));
        } else if response.lost_focus() {
            self.graph.trap_guard_mut().clear();
        }
        if self.graph.is_focused_visible(response.id) && !response.has_focus() {
            ui.painter().rect_stroke(
                response.rect.expand(2.0),
                8,
                Stroke::new(1.5, FOCUS_RING),
                StrokeKind::Outside,
            );
        }
        self.graph.register_zone(zone);
    }
}

fn row(name: &'static str) -> FocusZone {
    FocusZone::new(FocusZoneId(name)).with_layout(ZoneLayout::HorizontalRow)
}

fn title(ui: &mut Ui, label: &str) {
    ui.label(RichText::new(label).font(display_font(23.0)).color(TEXT));
}

fn caption(ui: &mut Ui, label: &str) {
    ui.label(
        RichText::new(label)
            .font(ui_medium(13.0))
            .color(TEXT_SECONDARY),
    );
}

fn destructive(ui: &mut Ui, label: &str) -> Response {
    let response = ui.add(
        egui::Button::new(RichText::new(label).font(ui_medium(13.5)).color(ALERT))
            .fill(SURFACE_ELEVATED)
            .stroke(Stroke::new(1.0, HAIRLINE_STRONG))
            .corner_radius(9),
    );
    paint_focus_ring(ui, &response);
    response
}

fn list(
    ui: &mut Ui,
    nav: &mut Controls<'_>,
    profiles: &[UserProfile],
    active: &str,
    texture: &impl Fn(&str) -> Option<TextureId>,
) -> Option<Change> {
    let mut change = None;
    title(ui, "Profiles");
    caption(
        ui,
        "Each player has their own saves and settings on this device.",
    );
    ui.add_space(4.0);
    let mut players = FocusZone::new(FocusZoneId("profiles.list"));
    for player in profiles {
        let current = player.id == active;
        ui.push_id(&player.id, |ui| {
            egui::Frame::new()
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, HAIRLINE))
                .corner_radius(12)
                .inner_margin(10)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (rect, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
                        paint_avatar(ui, rect, player.avatar, texture(&player.id));
                        let name_width =
                            (ui.available_width() - if current { 65.0 } else { 137.0 }).max(20.0);
                        ui.allocate_ui_with_layout(
                            vec2(name_width, 40.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(name_width);
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&player.name)
                                            .font(ui_semibold(16.0))
                                            .color(TEXT),
                                    )
                                    .truncate(),
                                );
                                if current {
                                    caption(ui, "Active");
                                }
                            },
                        );
                        if !current && nav.button(&mut players, secondary_button(ui, "Switch")) {
                            change = Some(Change::Emit(ProfilePickerAction::SwitchProfile(
                                player.id.clone(),
                            )));
                        }
                        if nav.button(&mut players, secondary_button(ui, "Edit")) {
                            change = Some(Change::Edit(Editor {
                                id: Some(player.id.clone()),
                                name: player.name.clone(),
                                avatar: player.avatar,
                                original: player.avatar,
                                confirming_delete: false,
                            }));
                        }
                    });
                });
        });
    }
    nav.graph.register_zone(players);
    ui.add_space(5.0);
    let mut footer = row("profiles.footer");
    ui.horizontal(|ui| {
        if nav.button(&mut footer, primary_button(ui, "New profile")) {
            change = Some(Change::Edit(Editor {
                name: format!("Player {}", profiles.len() + 1),
                ..Default::default()
            }));
        }
        if nav.button(&mut footer, secondary_button(ui, "Close")) {
            change = Some(Change::Back);
        }
    });
    nav.graph.register_zone(footer);
    change
}

fn choices(ui: &mut Ui, nav: &mut Controls<'_>, avatar: &mut ProfileAvatar) {
    let (icon, accent_rgb) = match *avatar {
        ProfileAvatar::BuiltIn { icon, accent_rgb } => (icon, accent_rgb),
        ProfileAvatar::CustomImage => (BuiltInAvatar::ControllerPort, ACCENTS[0]),
    };
    let width = ui.available_width();
    let gap = 8.0;
    let tile = ((width - 5.0 * gap) / 6.0).min(62.0);
    let mut icons =
        FocusZone::new(FocusZoneId("profiles.icons")).with_layout(ZoneLayout::Grid { columns: 6 });
    caption(ui, "Built-in avatars");
    for group in BuiltInAvatar::ALL.chunks(6) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for &choice in group {
                let option = ProfileAvatar::BuiltIn {
                    icon: choice,
                    accent_rgb,
                };
                let (rect, response) = ui.allocate_exact_size(Vec2::splat(tile), Sense::click());
                let selected = option == *avatar;
                ui.painter().rect(
                    rect,
                    10,
                    if response.hovered() || selected {
                        RAISED
                    } else {
                        SURFACE_ELEVATED
                    },
                    if selected {
                        Stroke::new(2.0, color(accent_rgb))
                    } else {
                        Stroke::new(1.0, HAIRLINE)
                    },
                    StrokeKind::Inside,
                );
                paint_avatar(ui, rect.shrink(tile * 0.15), option, None);
                paint_focus_ring(ui, &response);
                let label = if choice == BuiltInAvatar::ControllerPort {
                    "Controller port".to_owned()
                } else {
                    format!("{choice:?}")
                };
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label)
                });
                if nav.button(&mut icons, response.on_hover_text(label)) {
                    *avatar = option;
                }
            }
        });
    }
    nav.graph.register_zone(icons);

    caption(ui, "Accent color");
    let mut colors = row("profiles.colors");
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        let size = ((width - 7.0 * gap) / 8.0).min(44.0);
        for (accent, label) in ACCENTS.into_iter().zip([
            "Sky", "Violet", "Orchid", "Coral", "Apricot", "Lime", "Mint", "Aqua",
        ]) {
            let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
            let option = ProfileAvatar::BuiltIn {
                icon,
                accent_rgb: accent,
            };
            let radius = size * 0.37;
            ui.painter()
                .circle_filled(rect.center(), radius, color(accent));
            if *avatar == option || response.hovered() {
                ui.painter().circle_stroke(
                    rect.center(),
                    radius + 3.0,
                    Stroke::new(2.0, if *avatar == option { TEXT } else { TEXT_MUTED }),
                );
            }
            paint_focus_ring(ui, &response);
            response
                .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
            if nav.button(&mut colors, response.on_hover_text(label)) {
                *avatar = option;
            }
        }
    });
    nav.graph.register_zone(colors);
}

fn editor(
    ui: &mut Ui,
    nav: &mut Controls<'_>,
    draft: &mut Editor,
    saved: Option<&UserProfile>,
    active: &str,
    texture: &impl Fn(&str) -> Option<TextureId>,
) -> Option<Change> {
    let mut change = None;
    let id = draft.id.as_deref();
    let deletable = saved.filter(|p| p.id != DEFAULT_PROFILE_ID && p.id != active);
    if let Some(player) = deletable.filter(|_| draft.confirming_delete) {
        title(ui, "Delete profile?");
        ui.label(RichText::new(&player.name).font(ui_semibold(17.0)));
        caption(
            ui,
            "This permanently removes this player’s local saves, settings and avatar.",
        );
        let mut zone = row("profiles.delete");
        ui.horizontal(|ui| {
            if nav.button(&mut zone, secondary_button(ui, "Cancel")) {
                change = Some(Change::Back);
            }
            if nav.button(&mut zone, destructive(ui, "Delete permanently")) {
                change = Some(Change::Emit(ProfilePickerAction::DeleteProfile(
                    player.id.clone(),
                )));
            }
        });
        nav.graph.register_zone(zone);
        return change;
    }

    title(
        ui,
        if id.is_some() {
            "Edit profile"
        } else {
            "New profile"
        },
    );
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(64.0), Sense::hover());
        paint_avatar(ui, rect, draft.avatar, id.and_then(texture));
        ui.vertical(|ui| {
            caption(ui, "Display name · also shown in online rooms");
            nav.name(ui, &mut draft.name);
        });
    });
    ui.add_space(2.0);
    choices(ui, nav, &mut draft.avatar);
    if let Some(id) = id {
        let mut images = row("profiles.image");
        ui.horizontal_wrapped(|ui| {
            if nav.button(&mut images, secondary_button(ui, "Choose Image…")) {
                if draft.original == ProfileAvatar::CustomImage {
                    draft.avatar = draft.original;
                }
                change = Some(Change::Emit(ProfilePickerAction::PickCustomAvatar(
                    id.to_owned(),
                )));
            }
            if draft.avatar == ProfileAvatar::CustomImage
                && nav.button(&mut images, secondary_button(ui, "Reset to Built-In"))
            {
                draft.avatar = ProfileAvatar::default();
            }
        });
        nav.graph.register_zone(images);
    } else {
        caption(ui, "After creating your profile, you can choose a photo.");
    }
    ui.add_space(5.0);
    ui.separator();
    let mut footer = row("profiles.save");
    ui.horizontal_wrapped(|ui| {
        let name = draft.name.trim();
        let valid = name.chars().any(|c| !c.is_control() && !c.is_whitespace());
        let label = if id.is_some() { "Save" } else { "Create" };
        let save = ui
            .add_enabled_ui(valid, |ui| primary_button(ui, label))
            .inner;
        if nav.button(&mut footer, save) {
            change = Some(Change::Emit(match id {
                Some(id) => ProfilePickerAction::UpdateProfile {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    avatar: draft.avatar,
                },
                None => ProfilePickerAction::CreateProfile {
                    name: name.to_owned(),
                    avatar: draft.avatar,
                },
            }));
        }
        if nav.button(&mut footer, secondary_button(ui, "Cancel")) {
            change = Some(Change::Back);
        }
        if deletable.is_some() && nav.button(&mut footer, destructive(ui, "Delete profile")) {
            change = Some(Change::ConfirmDelete);
        }
    });
    nav.graph.register_zone(footer);
    change
}

/// Call only while open. The texture lookup borrows the host cache, keyed by
/// profile ID. Keep the picker open for `PickCustomAvatar` and refresh the
/// snapshot after import. Other commands finish the current editing session.
pub fn draw_profile_modal(
    ui: &mut Ui,
    profiles: &[UserProfile],
    active: &str,
    texture: impl Fn(&str) -> Option<TextureId>,
    state: &mut ProfilePickerState,
) -> Option<ProfilePickerAction> {
    let saved = state
        .editor
        .as_ref()
        .and_then(|draft| draft.id.as_ref())
        .and_then(|id| profiles.iter().find(|p| p.id == *id));
    if let Some(draft) = &mut state.editor {
        if let Some(player) = saved {
            if player.avatar != draft.original {
                draft.original = player.avatar;
                draft.avatar = player.avatar;
            }
            if player.id == active {
                draft.confirming_delete = false;
            }
        } else if draft.id.is_some() {
            *state = ProfilePickerState::default();
        }
    }
    if let Some(pos) = ui.input(|i| i.pointer.hover_pos()) {
        state.focus.on_pointer_motion(pos);
    }
    state.keyboard(ui);
    state.focus.sync_egui_focus(ui.ctx());
    state.focus.begin_frame();
    let mut nav = Controls {
        graph: &mut state.focus,
        activation: state.activation.take(),
        clicked: None,
    };
    let screen = ui.ctx().content_rect();
    let height = (screen.height() - 72.0).max(90.0);
    let modal = egui::Modal::new(Id::new("profiles.modal"))
        .backdrop_color(Color32::from_black_alpha(185))
        .frame(
            egui::Frame::new()
                .inner_margin(22)
                .corner_radius(CornerRadius::same(18))
                .fill(SURFACE)
                .stroke(Stroke::new(1.0, HAIRLINE_STRONG)),
        )
        .show(ui.ctx(), |ui| {
            ui.set_width((screen.width() - 72.0).clamp(220.0, 432.0));
            ui.set_max_height(height);
            ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
            ui.spacing_mut().button_padding = vec2(12.0, 8.0);
            let page = state.editor.as_ref().map(|e| e.confirming_delete);
            egui::ScrollArea::vertical()
                .id_salt(("profile.page", page))
                .max_height(height)
                .show(ui, |ui| {
                    let change = match &mut state.editor {
                        Some(draft) => editor(ui, &mut nav, draft, saved, active, &texture),
                        None => list(ui, &mut nav, profiles, active, &texture),
                    };
                    if let Some((zone, id)) = nav.clicked {
                        nav.graph.on_pointer_click(zone, id);
                    }
                    nav.graph.ensure_valid_focus();
                    nav.graph
                        .apply_scroll_into_view(ui, SCROLL_INTO_VIEW_MARGIN_PT);
                    change
                })
                .inner
        });

    state.focus.sync_egui_focus(ui.ctx());
    let change = if std::mem::take(&mut state.back) || modal.backdrop_response.clicked() {
        Change::Back
    } else {
        modal.inner?
    };
    match change {
        Change::Edit(draft) => state.editor = Some(draft),
        Change::ConfirmDelete => {
            state
                .editor
                .as_mut()
                .expect("editing a profile")
                .confirming_delete = true
        }
        Change::Back => match &mut state.editor {
            Some(draft) if draft.confirming_delete => draft.confirming_delete = false,
            Some(_) => state.editor = None,
            None => return Some(ProfilePickerAction::Close),
        },
        Change::Emit(action) => {
            if !matches!(action, ProfilePickerAction::PickCustomAvatar(_)) {
                *state = ProfilePickerState::default();
            }
            return Some(action);
        }
    }
    state.focus = FocusGraph::new();
    ui.ctx().request_repaint();
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::couch::theme::apply_couch_theme;
    use egui::{Event, FullOutput, Modifiers, Pos2, RawInput};
    use GamepadNavEvent::*;

    fn player(id: &str, name: &str) -> UserProfile {
        UserProfile {
            id: id.into(),
            name: name.into(),
            avatar: ProfileAvatar::default(),
            created_at_epoch_s: 1,
        }
    }

    fn input(events: Vec<Event>) -> RawInput {
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900.0, 720.0))),
            events,
            ..Default::default()
        }
    }

    fn key(key: Key) -> Vec<Event> {
        [true, false]
            .map(|pressed| Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Modifiers::NONE,
            })
            .into()
    }

    fn label(output: &FullOutput, name: &str) -> Option<Pos2> {
        output.shapes.iter().find_map(|s| match &s.shape {
            Shape::Text(text) if text.galley.text() == name => {
                Some(text.visual_bounding_rect().center())
            }
            _ => None,
        })
    }

    #[test]
    fn chip_registers_top_right_focus_renders_custom_texture_and_activates() {
        let ctx = egui::Context::default();
        apply_couch_theme(&ctx);
        let mut graph = FocusGraph::new();
        let mut active = player("default", "River");
        for custom in [false, true] {
            if custom {
                active.avatar = ProfileAvatar::CustomImage;
            }
            let events = if custom { key(Key::Enter) } else { vec![] };
            let mut clicked = false;
            let mut output = ctx.run_ui(input(events), |ui| {
                graph.begin_frame();
                let mut zone = FocusZone::new(FocusZoneId::HOME_TOP_BAR);
                let response = draw_profile_chip(ui, &active, Some(TextureId::User(42)), &mut zone);
                clicked |= response.clicked();
                assert_eq!(zone.control_rect(response.id), Some(response.rect));
                assert!(response.rect.right() >= 895.0 && response.rect.top() < 5.0);
                graph.register_zone(zone);
                graph.ensure_valid_focus();
                graph.sync_egui_focus(&ctx);
                assert!(graph.is_focused_visible(response.id));
            });
            output.textures_delta.clear();
            assert!(label(&output, "River").is_some());
            assert_eq!(clicked, custom);
            if custom {
                assert!(output
                    .shapes
                    .iter()
                    .any(|s| matches!(&s.shape, Shape::Rect(r) if r.stroke.color == FOCUS_RING)));
                let meshes = ctx.tessellate(output.shapes, output.pixels_per_point);
                assert!(meshes.iter().any(|p| matches!(&p.primitive, egui::epaint::Primitive::Mesh(m) if m.texture_id == TextureId::User(42))));
            } else {
                assert!(output
                    .shapes
                    .iter()
                    .any(|s| matches!(&s.shape, Shape::Circle(c) if c.fill == color(ACCENTS[0]))));
            }
        }
    }

    struct Picker {
        ctx: egui::Context,
        state: ProfilePickerState,
        profiles: [UserProfile; 2],
        output: FullOutput,
    }

    impl Picker {
        fn new() -> Self {
            let mut picker = Self {
                ctx: egui::Context::default(),
                profiles: [player("default", "River"), player("other", "Sky")],
                state: ProfilePickerState::default(),
                output: FullOutput::default(),
            };
            apply_couch_theme(&picker.ctx);
            picker.settle();
            picker
        }

        fn run(&mut self, events: Vec<Event>) -> Option<ProfilePickerAction> {
            let mut action = None;
            self.output = self.ctx.run_ui(input(events), |ui| {
                if let Some(next) = draw_profile_modal(
                    ui,
                    &self.profiles,
                    "default",
                    |_| Some(TextureId::User(5)),
                    &mut self.state,
                ) {
                    action = Some(next);
                }
            });
            self.output.textures_delta.clear();
            action
        }

        fn settle(&mut self) {
            for _ in 0..3 {
                assert_eq!(self.run(vec![]), None);
            }
        }

        fn pad(&mut self, event: GamepadNavEvent) -> Option<ProfilePickerAction> {
            assert!(self.state.handle_gamepad_nav(event));
            self.run(vec![])
        }

        fn zone(&self, name: &str) -> &FocusZone {
            self.state
                .focus_graph()
                .zones()
                .iter()
                .find(|z| z.id().as_str() == name)
                .unwrap()
        }

        fn click(&mut self, zone: &str, index: usize) -> Option<ProfilePickerAction> {
            let zone = self.zone(zone);
            let pos = zone
                .control_rect(zone.controls()[index].id)
                .unwrap()
                .center();
            let pointer = |pressed| Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            self.run(vec![
                Event::PointerMoved(pos),
                pointer(true),
                pointer(false),
            ])
        }
    }

    #[test]
    fn modal_mouse_picks_glyph_and_accent_then_saves() {
        let mut picker = Picker::new();
        assert!(label(&picker.output, "Profiles").is_some());
        assert!(label(&picker.output, "Sky").is_some());
        assert_eq!(picker.click("profiles.list", 0), None);
        picker.settle();
        assert!(label(&picker.output, "Edit profile").is_some());
        assert_eq!(picker.zone("profiles.icons").len(), 12);
        assert_eq!(picker.zone("profiles.colors").len(), 8);
        assert_eq!(picker.zone("profiles.save").len(), 2);
        assert_eq!(picker.click("profiles.icons", 4), None);
        assert_eq!(picker.click("profiles.colors", 6), None);
        assert_eq!(
            picker.click("profiles.save", 0),
            Some(ProfilePickerAction::UpdateProfile {
                id: "default".into(),
                name: "River".into(),
                avatar: ProfileAvatar::BuiltIn {
                    icon: BuiltInAvatar::Rocket,
                    accent_rgb: ACCENTS[6]
                },
            })
        );
    }

    #[test]
    fn custom_image_action_targets_edited_player_and_reset_changes_draft() {
        let mut picker = Picker::new();
        assert_eq!(picker.click("profiles.list", 2), None);
        picker.settle();
        assert!(label(&picker.output, "Choose Image…").is_some());
        assert_eq!(
            picker.click("profiles.image", 0),
            Some(ProfilePickerAction::PickCustomAvatar("other".into()))
        );
        picker.profiles[1].avatar = ProfileAvatar::CustomImage;
        picker.settle();
        assert!(label(&picker.output, "Reset to Built-In").is_some());
        assert_eq!(picker.click("profiles.image", 1), None);
        assert_eq!(
            picker.click("profiles.save", 0),
            Some(ProfilePickerAction::UpdateProfile {
                id: "other".into(),
                name: "Sky".into(),
                avatar: ProfileAvatar::default()
            })
        );
    }

    #[test]
    fn gamepad_moves_in_grid_and_back_blurs_name_before_leaving_editor() {
        let mut picker = Picker::new();
        assert_eq!(picker.pad(Activate), None);
        picker.settle();
        assert_eq!(
            picker.state.focus.active_zone(),
            Some(FocusZoneId("profiles.name"))
        );
        picker.pad(Activate);
        assert!(picker.state.focus.trap_guard().is_editing());
        picker.run(vec![Event::Text("s".into())]);
        assert_eq!(picker.pad(Back), None);
        assert!(!picker.state.focus.trap_guard().is_editing());
        assert_eq!(picker.state.editor.as_ref().unwrap().name, "Rivers");
        picker.pad(NextTab);
        picker.pad(Right);
        picker.pad(Down);
        let gem = picker.zone("profiles.icons").controls()[7].id;
        assert!(picker.state.focus.is_focused_visible(gem));
        picker.pad(Activate);
        assert!(matches!(
            picker.state.editor.as_ref().unwrap().avatar,
            ProfileAvatar::BuiltIn {
                icon: BuiltInAvatar::Gem,
                ..
            }
        ));
        picker.pad(Back);
        picker.settle();
        assert_eq!(picker.pad(Back), Some(ProfilePickerAction::Close));
    }

    #[test]
    fn keyboard_switches_and_new_profile_has_a_controller_ready_name() {
        let mut picker = Picker::new();
        picker.run(key(Key::ArrowDown));
        assert_eq!(
            picker.run(key(Key::Enter)),
            Some(ProfilePickerAction::SwitchProfile("other".into()))
        );
        picker.settle();
        picker.click("profiles.footer", 0);
        picker.settle();
        assert_eq!(
            picker.click("profiles.save", 0),
            Some(ProfilePickerAction::CreateProfile {
                name: "Player 3".into(),
                avatar: ProfileAvatar::default()
            })
        );
    }

    #[test]
    fn deleting_an_inactive_profile_requires_a_separate_confirmation() {
        let mut picker = Picker::new();
        picker.click("profiles.list", 2);
        picker.settle();
        picker.state.editor.as_mut().unwrap().name = "Unsaved".into();
        assert_eq!(picker.click("profiles.save", 2), None);
        picker.settle();
        assert!(label(&picker.output, "Delete profile?").is_some());
        assert!(label(&picker.output, "Sky").is_some());
        assert!(label(&picker.output, "Unsaved").is_none());
        assert_eq!(picker.pad(Activate), None);
        picker.settle();
        assert_eq!(picker.click("profiles.save", 2), None);
        picker.settle();
        picker.pad(Right);
        assert_eq!(
            picker.pad(Activate),
            Some(ProfilePickerAction::DeleteProfile("other".into()))
        );
    }
}
