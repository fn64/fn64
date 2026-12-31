//! Player snapshots and controls. The shell owns paths, images and persistence.

use egui::{
    vec2, Color32, CornerRadius, Id, Key, Painter, Rect, Response, RichText, Sense, Shape, Stroke,
    StrokeKind, TextureId, Ui, Vec2,
};
use serde::{Deserialize, Serialize};

use super::focus::{
    FocusActivation, FocusBackOutcome, FocusDirection, FocusGraph, FocusZone, FocusZoneId,
    ZoneLayout, SCROLL_INTO_VIEW_MARGIN_PT,
};
use super::icons::{paint_icon, Icon};
use super::theme::{
    display_font, ui_medium, ui_semibold, CANVAS, FORM_RADIUS_CONTROL, HAIRLINE, HAIRLINE_STRONG,
    RAIL_CARD_HOVER, RAISED, SURFACE_ELEVATED, TEXT, TEXT_MUTED, TEXT_SECONDARY,
};
use super::widgets::{
    destructive_button, form_compact_button, form_primary_button, form_secondary_button,
    form_text_input, form_text_input_id, paint_focus_ring, paint_focus_ring_with_radius,
    FormTextInputOptions,
};
use crate::GamepadNavEvent;

pub const DEFAULT_PROFILE_ID: &str = "default";
pub const MAX_NAME_CHARS: usize = 24;
mod portraits;
pub use portraits::{Accent, BuiltInAvatar};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileAvatar {
    BuiltIn { icon: BuiltInAvatar },
    CustomImage,
}

impl Default for ProfileAvatar {
    fn default() -> Self {
        Self::BuiltIn {
            icon: BuiltInAvatar::ControllerPort,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserProfile {
    pub id: String,
    pub name: String,
    pub avatar: ProfileAvatar,
    #[serde(default)]
    pub accent: Accent,
    pub created_at_epoch_s: u64,
}

fn paint_avatar(
    ui: &Ui,
    rect: Rect,
    avatar: ProfileAvatar,
    accent: Accent,
    name: &str,
    texture: Option<TextureId>,
) {
    let radius = rect.width() * 0.5;
    match avatar {
        ProfileAvatar::BuiltIn { icon } => portraits::paint(ui.painter(), rect, icon, accent, name),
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

/// Compact circular avatar chip rendered in the top-right utility cluster of
/// the Cinema Gallery Home Shell (`32x32` desktop / `26x26` Couch TV).
pub fn draw_compact_avatar_chip(
    ui: &mut Ui,
    active: Option<&UserProfile>,
    texture: Option<TextureId>,
    diameter: f32,
    zone: &mut FocusZone,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(diameter), Sense::click());
    let radius = diameter * 0.5;
    let fill = if response.hovered() {
        Color32::from_rgb(0x23, 0x29, 0x3A)
    } else {
        Color32::from_rgb(0x1B, 0x20, 0x2D)
    };
    let border = if response.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 68)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 42)
    };
    ui.painter()
        .circle(rect.center(), radius, fill, Stroke::new(1.0, border));
    if let Some(profile) = active {
        if matches!(profile.avatar, ProfileAvatar::CustomImage) && texture.is_some() {
            paint_avatar(
                ui,
                rect.shrink(1.0),
                profile.avatar,
                profile.accent,
                &profile.name,
                texture,
            );
        } else {
            let initial = profile
                .name
                .trim()
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "P".to_owned());
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                initial,
                ui_semibold((diameter * 0.40).clamp(10.5, 13.0)),
                TEXT,
            );
        }
    } else {
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "P",
            ui_semibold((diameter * 0.40).clamp(10.5, 13.0)),
            TEXT,
        );
    }
    paint_focus_ring(ui, &response);
    let label = active.map_or("Profile", |p| p.name.as_str());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    zone.register_with_rect(response.id, response.rect);
    response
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
                    active.accent,
                    &active.name,
                    texture,
                );
                ui.painter()
                    .circle_stroke(center, 16., Stroke::new(1., active.accent.color()));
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

    CreateProfile {
        name: String,
        avatar: ProfileAvatar,
        accent: Accent,
    },
    UpdateProfile {
        id: String,
        name: String,
        avatar: ProfileAvatar,
        accent: Accent,
    },
    PickCustomAvatar,
    DiscardPhoto,
    DeleteProfile(String),
}

#[derive(Default)]
struct Editor {
    id: Option<String>,
    name: String,
    avatar: ProfileAvatar,
    accent: Accent,
}

#[derive(Default)]
pub struct ProfilePickerState {
    focus: FocusGraph,
    editor: Option<Editor>,
    deleting: Option<String>,
    focused_once: bool,
    activation: Option<Id>,
    back: bool,
}

impl ProfilePickerState {
    pub fn photo_selected(&mut self) {
        if let Some(draft) = &mut self.editor {
            draft.avatar = ProfileAvatar::CustomImage;
        }
    }
    pub fn focus_graph(&self) -> &FocusGraph {
        &self.focus
    }

    /// Route navigation here while the modal owns input. Back unwinds typing,
    /// delete confirmation, editor and switcher in that order.
    pub fn handle_gamepad_nav(&mut self, event: GamepadNavEvent) -> bool {
        use GamepadNavEvent::*;
        let direction = match event {
            ToggleOverlay | Options => return false,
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
    ConfirmDelete(String),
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
        let trimmed = name.trim();
        let valid = trimmed.chars().any(|c| !c.is_control() && !c.is_whitespace());
        let input_id = form_text_input_id(ui, "profile-display-name");
        let dpad_focused = self.graph.is_focused_visible(input_id);
        let out = form_text_input(
            ui,
            "profile-display-name",
            name,
            FormTextInputOptions::default()
                .with_placeholder("Display name")
                .with_char_limit(MAX_NAME_CHARS)
                .with_font_size(15.0)
                .with_dpad_focused(dpad_focused)
                .with_error((!valid).then_some("Enter a display name")),
            Some(&mut zone),
        );
        let response = out.response;
        if response.hovered() {
            self.graph.on_pointer_hover(zone.id(), response.id);
        }
        if response.clicked_by(egui::PointerButton::Primary) {
            self.clicked = Some((zone.id(), response.id));
        } else if response.lost_focus() {
            self.graph.trap_guard_mut().clear();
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
    destructive_button(ui, label)
}

fn player_editor(profile: &UserProfile) -> Editor {
    Editor {
        id: Some(profile.id.clone()),
        name: profile.name.clone(),
        avatar: profile.avatar,
        accent: profile.accent,
    }
}

fn badge(
    ui: &mut Ui,
    name: &str,
    avatar: ProfileAvatar,
    accent: Accent,
    texture: Option<TextureId>,
    suffix: &str,
    selected: bool,
) -> Response {
    let mut job = egui::text::LayoutJob::simple_singleline(name.to_owned(), ui_semibold(14.), TEXT);
    job.wrap.max_width = (ui.available_width() - 90.).clamp(24., 128.);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);
    let width = galley.size().x + if suffix.is_empty() { 50. } else { 84. };
    let (rect, r) = ui.allocate_exact_size(vec2(width, 36.), Sense::click());
    let tone = accent.color();
    let fill = if selected {
        tone.gamma_multiply(0.13)
    } else if r.hovered() {
        RAISED
    } else {
        Color32::from_white_alpha(18)
    };
    ui.painter().rect(
        rect,
        18,
        fill,
        Stroke::new(
            1.,
            if selected {
                tone.gamma_multiply(0.65)
            } else {
                HAIRLINE
            },
        ),
        StrokeKind::Inside,
    );
    paint_avatar(
        ui,
        Rect::from_center_size(rect.left_center() + vec2(19., 0.), Vec2::splat(26.)),
        avatar,
        accent,
        name,
        texture,
    );
    ui.painter().galley(
        rect.left_center() + vec2(39., -galley.size().y * 0.5),
        galley,
        TEXT,
    );
    if suffix == "P1" {
        ui.painter().rect_filled(
            Rect::from_center_size(rect.right_center() - vec2(20., 0.), vec2(28., 22.)),
            11,
            tone.gamma_multiply(0.18),
        );
    }
    ui.painter().text(
        rect.right_center() - vec2(12., 0.),
        egui::Align2::RIGHT_CENTER,
        suffix,
        ui_semibold(14.),
        tone,
    );
    paint_focus_ring(ui, &r);
    r.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, name));
    r
}

fn choices(ui: &mut Ui, nav: &mut Controls<'_>, draft: &mut Editor) -> Option<Change> {
    let mut change = None;
    let width = ui.available_width();
    let left = width * 0.61;
    let tile = (left / 6.).min(61.);
    let right = width * 0.33;
    let mut icons =
        FocusZone::new(FocusZoneId("profiles.icons")).with_layout(ZoneLayout::Grid { columns: 6 });
    let mut colors =
        FocusZone::new(FocusZoneId("profiles.colors")).with_layout(ZoneLayout::Grid { columns: 4 });
    let mut upload = row("profiles.image");
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = width - left - right;
        ui.vertical(|ui| {
            ui.set_width(left);
            ui.label(RichText::new("Avatar").font(ui_semibold(15.)).color(TEXT));
            ui.spacing_mut().item_spacing = vec2((left - tile * 6.) / 5., 0.);
            for group in BuiltInAvatar::ALL.chunks(6) {
                ui.horizontal(|ui| {
                    for &icon in group {
                        let option = ProfileAvatar::BuiltIn { icon };
                        let (r, response) =
                            ui.allocate_exact_size(Vec2::splat(tile), Sense::click());
                        let face = r.shrink(tile * 0.108);
                        paint_avatar(ui, face, option, draft.accent, &draft.name, None);
                        if draft.avatar == option || response.hovered() {
                            ui.painter().circle_stroke(
                                r.center(),
                                tile * 0.46,
                                Stroke::new(
                                    2.,
                                    if draft.avatar == option {
                                        draft.accent.color()
                                    } else {
                                        TEXT_MUTED
                                    },
                                ),
                            );
                        }
                        paint_focus_ring(ui, &response);
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, icon.label())
                        });
                        if nav.button(&mut icons, response.on_hover_text(icon.label())) {
                            draft.avatar = option;
                        }
                    }
                });
            }
        });
        ui.vertical(|ui| {
            ui.set_width(right);
            ui.label(
                RichText::new("Accent Color")
                    .font(ui_semibold(15.))
                    .color(TEXT),
            );
            ui.spacing_mut().item_spacing = vec2(0., 0.);
            let size = right / 4.;
            for group in Accent::ALL.chunks(4) {
                ui.horizontal(|ui| {
                    for &accent in group {
                        let (r, response) =
                            ui.allocate_exact_size(Vec2::splat(size), Sense::click());
                        let c = r.center();
                        ui.painter().circle_filled(c, size * 0.33, accent.color());
                        if draft.accent == accent || response.hovered() {
                            ui.painter().circle_stroke(
                                c,
                                size * 0.40,
                                Stroke::new(2., accent.color()),
                            );
                        }
                        if draft.accent == accent {
                            ui.painter().add(Shape::line(
                                vec![c + vec2(-6., 0.), c + vec2(-2., 4.), c + vec2(7., -5.)],
                                Stroke::new(1.8, CANVAS),
                            ));
                        }
                        paint_focus_ring(ui, &response);
                        let label = format!("{accent:?}");
                        response.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label)
                        });
                        if nav.button(&mut colors, response.on_hover_text(label)) {
                            draft.accent = accent;
                        }
                    }
                });
            }
            ui.add_space(12.);
            let (r, response) = ui.allocate_exact_size(
                vec2(right, (4. * tile - 2. * size - 18.).max(64.)),
                Sense::click(),
            );
            let p = ui.painter();
            let edge = if response.hovered() { TEXT } else { TEXT_MUTED };
            let rim = r.shrink(2.);
            let corners = [
                rim.left_top(),
                rim.right_top(),
                rim.right_bottom(),
                rim.left_bottom(),
                rim.left_top(),
            ];
            p.extend(Shape::dashed_line(&corners, Stroke::new(1., edge), 4., 4.));
            let c = r.center() - vec2(0., 12.);
            let stroke = Stroke::new(1.7, TEXT_SECONDARY);
            p.rect_stroke(
                Rect::from_center_size(c, vec2(20., 14.)),
                3,
                stroke,
                StrokeKind::Middle,
            );
            p.circle_stroke(c, 4., stroke);
            p.line_segment([c + vec2(-4., -9.), c + vec2(4., -9.)], stroke);
            p.text(
                r.center() + vec2(0., 16.),
                egui::Align2::CENTER_CENTER,
                "Upload Photo…",
                ui_semibold(13.),
                TEXT_SECONDARY,
            );
            paint_focus_ring(ui, &response);
            if nav.button(&mut upload, response) {
                change = Some(Change::Emit(ProfilePickerAction::PickCustomAvatar));
            }
        });
    });
    nav.graph.register_zone(icons);
    nav.graph.register_zone(colors);
    nav.graph.register_zone(upload);
    change
}

fn editor(
    ui: &mut Ui,
    nav: &mut Controls<'_>,
    draft: &mut Editor,
    profiles: &[UserProfile],
    active: &str,
    deleting: Option<&str>,
    texture: &impl Fn(&str) -> Option<TextureId>,
) -> Option<Change> {
    let mut change = None;
    if let Some(player) = profiles.iter().find(|p| Some(p.id.as_str()) == deleting) {
        title(ui, "Delete player?");
        ui.label(RichText::new(&player.name).font(ui_semibold(17.)));
        caption(
            ui,
            "This permanently removes this player’s saves, settings and avatar.",
        );
        let mut zone = row("profiles.delete");
        ui.horizontal(|ui| {
            if nav.button(&mut zone, form_secondary_button(ui, "Cancel")) {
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
    let mut players = row("profiles.list");
    let mut close = row("profiles.close");
    ui.horizontal(|ui| {
        title(ui, "Your Profile");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let (rect, resp) =
                ui.allocate_exact_size(Vec2::splat(28.0), Sense::CLICK | Sense::FOCUSABLE);
            let fill = if resp.hovered() || resp.has_focus() {
                RAIL_CARD_HOVER
            } else {
                SURFACE_ELEVATED
            };
            let stroke = if resp.hovered() {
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
            paint_icon(
                ui.painter(),
                Rect::from_center_size(rect.center(), Vec2::splat(13.0)),
                Icon::Close,
                if resp.hovered() || resp.has_focus() {
                    TEXT
                } else {
                    TEXT_SECONDARY
                },
            );
            paint_focus_ring_with_radius(ui, &resp, FORM_RADIUS_CONTROL);
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Close"));
            if nav.button(&mut close, resp.on_hover_text("Close")) {
                change = Some(Change::Back);
            }
        });
    });
    egui::ScrollArea::horizontal()
        .id_salt("player-switch")
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                for player in profiles {
                    let selected = draft.id.as_ref() == Some(&player.id);
                    let r = badge(
                        ui,
                        &player.name,
                        player.avatar,
                        player.accent,
                        texture(&player.id),
                        if selected { "✓" } else { "" },
                        selected,
                    );
                    if nav.button(&mut players, r) {
                        change = Some(Change::Edit(player_editor(player)));
                    }
                    if !selected
                        && player.id != active
                        && player.id != DEFAULT_PROFILE_ID
                        && nav.button(
                            &mut players,
                            form_compact_button(ui, "Delete", 28.0, true)
                                .on_hover_text("Delete player"),
                        )
                    {
                        change = Some(Change::ConfirmDelete(player.id.clone()));
                    }
                }
                if nav.button(&mut players, form_secondary_button(ui, "+ Add Player")) {
                    change = Some(Change::Edit(Editor {
                        name: format!("Player {}", profiles.len() + 1),
                        ..Default::default()
                    }));
                }
            });
        });
    nav.graph.register_zone(players);
    ui.separator();
    let photo = texture("").or_else(|| draft.id.as_deref().and_then(texture));
    let width = ui.available_width();
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 16.;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(84.), Sense::hover());
        for i in 1..=6 {
            ui.painter().circle_stroke(
                r.center(),
                40. + i as f32,
                Stroke::new(2., draft.accent.color().gamma_multiply(0.02)),
            );
        }
        ui.painter()
            .circle_stroke(r.center(), 40., Stroke::new(3., draft.accent.color()));
        paint_avatar(
            ui,
            r.shrink(6.),
            draft.avatar,
            draft.accent,
            &draft.name,
            photo,
        );
        ui.vertical(|ui| {
            ui.set_width((width * 0.415).max(126.));
            caption(ui, "Display Name");
            nav.name(ui, &mut draft.name);
        });
        ui.vertical(|ui| {
            ui.set_width((width * 0.36).max(140.));
            caption(ui, "Online Room Preview");
            badge(
                ui,
                draft.name.trim(),
                draft.avatar,
                draft.accent,
                photo,
                "P1",
                true,
            );
        });
    });
    ui.separator();
    if let Some(action) = choices(ui, nav, draft) {
        change = Some(action);
    }
    nav.graph.register_zone(close);
    change
}

fn editor_footer(ui: &mut Ui, nav: &mut Controls<'_>, draft: &Editor) -> Option<Change> {
    let mut change = None;
    ui.separator();
    let mut footer = row("profiles.save");
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), 40.),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let name = draft.name.trim();
            let valid = name.chars().any(|c| !c.is_control() && !c.is_whitespace());
            let save = ui
                .add_enabled_ui(valid, |ui| form_primary_button(ui, "Save Profile"))
                .inner;
            if nav.button(&mut footer, save) {
                change = Some(Change::Emit(match &draft.id {
                    Some(id) => ProfilePickerAction::UpdateProfile {
                        id: id.clone(),
                        name: name.into(),
                        avatar: draft.avatar,
                        accent: draft.accent,
                    },
                    None => ProfilePickerAction::CreateProfile {
                        name: name.into(),
                        avatar: draft.avatar,
                        accent: draft.accent,
                    },
                }));
            }
            if nav.button(&mut footer, form_secondary_button(ui, "Cancel")) {
                change = Some(Change::Back);
            }
        },
    );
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
    if state.editor.is_none() {
        state.editor = Some(player_editor(profiles.iter().find(|p| p.id == active)?));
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
    let compact_modal = screen.height() <= 540.0;
    let margin = if compact_modal { 16i8 } else { 22i8 };
    let outer_pad = if compact_modal { 48.0 } else { 72.0 };
    let height = (screen.height() - outer_pad).max(160.0);
    let id = Id::new("profiles.modal");
    let modal = egui::Modal::new(id)
        .area(egui::Modal::default_area(id).fade_in(false))
        .backdrop_color(Color32::from_black_alpha(185))
        .frame(
            egui::Frame::new()
                .inner_margin(margin)
                .corner_radius(CornerRadius::same(14))
                .fill(SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, HAIRLINE_STRONG)),
        )
        .show(ui.ctx(), |ui| {
            ui.set_width((screen.width() - outer_pad).clamp(244.0, 634.0));
            ui.set_max_height(height);
            ui.spacing_mut().item_spacing = vec2(8.0, if compact_modal { 10.0 } else { 12.0 });
            ui.spacing_mut().button_padding = vec2(12.0, 8.0);
            let page = state.deleting.is_some();
            let footer_reserve = if page { 0.0 } else { 64.0 };
            let scroll_max_h = (height - footer_reserve).max(96.0);
            let mut change = egui::ScrollArea::vertical()
                .id_salt(("profile.page", page))
                .max_height(scroll_max_h)
                .show(ui, |ui| {
                    let body_change = editor(
                        ui,
                        &mut nav,
                        state.editor.as_mut().unwrap(),
                        profiles,
                        active,
                        state.deleting.as_deref(),
                        &texture,
                    );
                    nav.graph
                        .apply_scroll_into_view(ui, SCROLL_INTO_VIEW_MARGIN_PT);
                    body_change
                })
                .inner;
            // Pin Cancel + Save Profile outside ScrollArea so primary actions
            // never scroll off-screen at 1280x720 in Couch (1.25x) or TV (1.5x).
            if !page {
                if let Some(footer_change) =
                    editor_footer(ui, &mut nav, state.editor.as_ref().unwrap())
                {
                    change = Some(footer_change);
                }
            }
            if let Some((zone, id)) = nav.clicked {
                nav.graph.on_pointer_click(zone, id);
            }
            if !state.focused_once && !page {
                let zone = FocusZoneId("profiles.list");
                let first = nav
                    .graph
                    .zones()
                    .iter()
                    .find(|z| z.id() == zone)
                    .and_then(|z| z.enabled_controls().next())
                    .map(|c| c.id);
                if let Some(id) = first {
                    state.focused_once = nav.graph.set_active(zone, id);
                }
            }
            nav.graph.ensure_valid_focus();
            change
        });

    state.focus.sync_egui_focus(ui.ctx());
    let change = if std::mem::take(&mut state.back) || modal.backdrop_response.clicked() {
        Change::Back
    } else {
        modal.inner?
    };
    match change {
        Change::Edit(draft) => {
            state.editor = Some(draft);
            state.focus = FocusGraph::new();
            ui.ctx().request_repaint();
            return Some(ProfilePickerAction::DiscardPhoto);
        }
        Change::ConfirmDelete(id) => state.deleting = Some(id),
        Change::Back => {
            if state.deleting.take().is_none() {
                *state = ProfilePickerState::default();
                return Some(ProfilePickerAction::Close);
            }
        }
        Change::Emit(action) => {
            if !matches!(action, ProfilePickerAction::PickCustomAvatar) {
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
    use super::super::theme::FOCUS_RING;
    use super::*;
    use crate::couch::theme::apply_couch_theme;
    use egui::{Event, FullOutput, Modifiers, Pos2, RawInput};
    use GamepadNavEvent::*;

    fn player(id: &str, name: &str) -> UserProfile {
        UserProfile {
            id: id.into(),
            name: name.into(),
            avatar: ProfileAvatar::default(),
            accent: Accent::Gold,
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
                    .any(|s| matches!(&s.shape, Shape::Circle(c) if c.stroke.color == Accent::Gold.color())));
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
        for label_text in [
            "Your Profile",
            "Display Name",
            "Online Room Preview",
            "P1",
            "Sky",
            "Upload Photo…",
            "Save Profile",
        ] {
            assert!(label(&picker.output, label_text).is_some(), "{label_text}");
        }
        assert_eq!(picker.zone("profiles.icons").len(), 24);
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
                    icon: BuiltInAvatar::Rumble,
                },
                accent: Accent::Cyan,
            })
        );
    }

    #[test]
    fn custom_photo_stays_a_draft_and_can_be_replaced_by_a_monogram() {
        let mut picker = Picker::new();
        assert_eq!(
            picker.click("profiles.image", 0),
            Some(ProfilePickerAction::PickCustomAvatar)
        );
        picker.state.photo_selected();
        picker.settle();
        assert_eq!(picker.click("profiles.colors", 4), None);
        assert_eq!(
            picker.state.editor.as_ref().unwrap().avatar,
            ProfileAvatar::CustomImage
        );
        picker.click("profiles.icons", 23);
        picker.settle();
        assert!(label(&picker.output, "R").is_some());
        assert_eq!(
            picker.click("profiles.save", 0),
            Some(ProfilePickerAction::UpdateProfile {
                id: "default".into(),
                name: "River".into(),
                avatar: ProfileAvatar::BuiltIn {
                    icon: BuiltInAvatar::Monogram
                },
                accent: Accent::Violet
            })
        );
    }

    #[test]
    fn gamepad_moves_in_grid_and_back_blurs_name_before_leaving_editor() {
        let mut picker = Picker::new();
        picker.pad(Down);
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
                icon: BuiltInAvatar::Cat,
                ..
            }
        ));
        assert_eq!(picker.pad(Back), Some(ProfilePickerAction::Close));
    }

    #[test]
    fn keyboard_switches_and_new_profile_has_a_controller_ready_name() {
        let mut picker = Picker::new();
        picker.run(key(Key::ArrowRight));
        assert_eq!(
            picker.run(key(Key::Enter)),
            Some(ProfilePickerAction::DiscardPhoto)
        );
        picker.settle();
        assert_eq!(
            picker.state.editor.as_ref().unwrap().id.as_deref(),
            Some("other")
        );
        assert!(
            matches!(picker.click("profiles.save",0),Some(ProfilePickerAction::UpdateProfile{id,..}) if id=="other")
        );
        picker.settle();
        picker.click("profiles.list", 3);
        picker.settle();
        assert_eq!(
            picker.click("profiles.save", 0),
            Some(ProfilePickerAction::CreateProfile {
                name: "Player 3".into(),
                avatar: ProfileAvatar::default(),
                accent: Accent::Gold
            })
        );
    }
    #[test]
    fn deleting_an_inactive_profile_requires_a_separate_confirmation() {
        let mut picker = Picker::new();
        picker.state.editor.as_mut().unwrap().name = "Unsaved".into();
        assert_eq!(picker.click("profiles.list", 2), None);
        picker.settle();
        assert!(label(&picker.output, "Delete player?").is_some());
        assert!(label(&picker.output, "Sky").is_some());
        assert!(label(&picker.output, "Unsaved").is_none());
        assert_eq!(picker.pad(Activate), None);
        picker.settle();
        assert_eq!(picker.click("profiles.list", 2), None);
        picker.settle();
        picker.pad(Right);
        assert_eq!(
            picker.pad(Activate),
            Some(ProfilePickerAction::DeleteProfile("other".into()))
        );
    }

    #[test]
    fn profile_picker_distinguishes_icon_close_from_labeled_delete_and_hints_blank_name() {
        let mut picker = Picker::new();
        let unclipped_rect = |output: &egui::FullOutput, needle: &str| {
            output.shapes.iter().find_map(|c| match &c.shape {
                Shape::Text(t) if t.galley.text() == needle => Some(t.visual_bounding_rect()),
                _ => None,
            })
        };

        // Close button is an icon button (no boxy "x" text glyph), while Delete is a labeled
        // destructive button in the profile row.
        assert!(
            unclipped_rect(&picker.output, "x").is_none()
                && unclipped_rect(&picker.output, "\u{d7}").is_none(),
            "Close and Delete must not both render boxy 'x' text buttons"
        );
        let delete_rect = unclipped_rect(&picker.output, "Delete")
            .expect("inactive profile must expose a labeled Delete button");
        let close_zone = picker.zone("profiles.close");
        let close_rect = close_zone
            .control_rect(close_zone.controls()[0].id)
            .expect("Close button rect");
        assert!(
            !close_rect.intersects(delete_rect),
            "Close icon ({close_rect:?}) and labeled Delete ({delete_rect:?}) must be distinct"
        );

        // Blank display name shows inline hint directly below the input and disables Save Profile.
        picker.state.editor.as_mut().unwrap().name = "   ".into();
        picker.settle();
        let hint_rect = unclipped_rect(&picker.output, "Enter a display name")
            .expect("blank display name must show inline 'Enter a display name' hint");
        let name_zone = picker.zone("profiles.name");
        let input_rect = name_zone
            .control_rect(name_zone.controls()[0].id)
            .expect("display name input rect");
        assert!(
            hint_rect.top() >= input_rect.bottom(),
            "blank name hint ({hint_rect:?}) must sit directly beneath the input ({input_rect:?})"
        );
        let save_zone = picker.zone("profiles.save");
        assert!(
            !save_zone.controls()[0].enabled,
            "Save Profile must be disabled when display name is blank"
        );
    }
}
