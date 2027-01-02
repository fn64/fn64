//! Dual-input focus zone registration, spatial/grid traversal, smooth
//! scroll-into-view, pointer ↔ directional handoff, and `TextEdit`
//! trap-prevention API shared by every Couch screen and Quick Drawer sub-view.
//!
//! Each builder lane registers its own interactive controls into a [`FocusZone`]
//! and submits it to a [`FocusGraph`] each frame. [`FocusTrapGuard`] isolates
//! `TextEdit` widgets so directional navigation highlights them without
//! trapping gamepad focus; `Activate` enters typing mode and `Back` blurs
//! cleanly back to spatial traversal.

use egui::{Id, Pos2, Rect, Vec2};

/// Minimum pointer travel in logical points required to hand off from
/// directional focus to pointer mode, avoiding micro-jitter suppression.
pub const POINTER_HANDOFF_THRESHOLD_PT: f32 = 2.0;

/// Default vertical/horizontal margin added when scrolling a newly focused
/// control into view inside a scrollable container.
pub const SCROLL_INTO_VIEW_MARGIN_PT: f32 = 12.0;

/// Stable identifier for one logical focus zone on a screen or drawer panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FocusZoneId(pub &'static str);

impl FocusZoneId {
    pub const FTUE_STEP_1: Self = Self("ftue.step1");
    pub const FTUE_STEP_2: Self = Self("ftue.step2");
    pub const FTUE_STEP_3: Self = Self("ftue.step3");
    pub const HOME_TOP_BAR: Self = Self("home.top_bar");
    pub const HOME_FILTER_ROW: Self = Self("home.filter_row");
    pub const HOME_HERO: Self = Self("home.hero");
    pub const HOME_LIBRARY: Self = Self("home.library");
    pub const HOME_LAUNCH_DOCK: Self = Self("home.launch_dock");
    pub const HOME_MULTIPLAYER: Self = Self("home.multiplayer");
    pub const HOME_ROOM: Self = Self("home.room");
    pub const HOME_SETTINGS: Self = Self("home.settings");
    pub const HOME_GAME_SETTINGS: Self = Self("home.game_settings");
    pub const HOME_BUILD_QUEUE: Self = Self("home.build_queue");
    pub const HOME_OPTIONS: Self = Self("home.options");
    pub const HOME_ADD_ROM: Self = Self("home.add_rom");
    pub const HOME_LAUNCH: Self = Self("home.launch");
    pub const MOD_PREVIEW: Self = Self("modal.mod_preview");
    pub const JOIN_MODAL: Self = Self("modal.join");
    pub const FREE_GAMES_MODAL: Self = Self("modal.free_games");
    pub const ROOM_LEAVE_CONFIRM: Self = Self("modal.room_leave_confirm");
    pub const POPUP_MENU: Self = Self("modal.popup_menu");
    pub const DRAWER_DOCKED: Self = Self("drawer.docked");
    pub const QUICK_ROOT: Self = Self("drawer.quick_root");
    pub const ENHANCEMENTS: Self = Self("drawer.enhancements");
    pub const CONTROLLERS: Self = Self("drawer.controllers");
    pub const SAVES: Self = Self("drawer.saves");
    pub const QUICK_MODS: Self = Self("drawer.mods");
    pub const QUICK_ROOM: Self = Self("drawer.online_room");
    pub const QUICK_EXPORT: Self = Self("drawer.export");
    pub const SETTINGS: Self = Self("overlay.settings");

    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// Logical screen or modal scope used for deterministic initial focus and
/// clean focus restoration when closing overlays or modals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FocusViewScope {
    Ftue,
    HomeLibrary,
    HomeMultiplayer,
    HomeRoomLobby,
    HomeSettings,
    HomeGameSettings,
    HomeControls,
    HomeOptionsPopover,
    HomeBuildQueue,
    HomeAddRom,
    HomeLaunch,
    HomeModPreview,
    JoinModal,
    FreeGamesModal,
    RoomLeaveConfirm,
    DockedDrawer,
    QuickDrawerRoot,
    QuickDrawerSubview(u8),
    Settings,
}

/// Active focus presentation mode tracking pointer vs directional handoff.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum FocusInputMode {
    /// Gamepad or keyboard directional navigation is active; paint focus ring.
    #[default]
    Directional,
    /// Pointer motion took over; suppress stale directional focus ring until
    /// directional input resumes.
    Pointer,
}

/// Spatial arrangement of controls inside a [`FocusZone`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ZoneLayout {
    /// Single vertical stack (Up/Down traverse items; Left/Right cross zones).
    #[default]
    VerticalList,
    /// Single horizontal bar or card strip (Left/Right traverse items; Up/Down cross zones).
    HorizontalRow,
    /// Row-major 2D grid with `columns` columns (clamped to `>= 1`).
    Grid { columns: usize },
    /// Geometry-driven 2D spatial traversal using registered control `Rect`s.
    /// `Left`/`Right` prefer same-row neighbors (then adjacent columns);
    /// `Up`/`Down` move across rows preferring horizontal alignment and cross
    /// to neighboring zones past the top/bottom edges.
    Spatial2D,
}

/// Boundary policy when directional navigation reaches the edge of a [`FocusZone`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ZoneBoundary {
    /// Legacy default: wrap or cross to the next/previous zone in registration order.
    #[default]
    CrossZoneWrap,
    /// Keep primary-axis movement (`Left`/`Right` on `HorizontalRow`, `Left`/`Right`
    /// on `Spatial2D`) contained inside the zone (wrapping if `wrap` is true, else
    /// clamping), and cross zones on the orthogonal axis without wrapping past the
    /// first or last zone.
    ContainedPrimaryClampCross,
}

/// Interaction kind for a registered [`FocusControl`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum FocusControlKind {
    #[default]
    Interactive,
    TextEdit,
    /// Slider or numeric stepper whose value adjusts on `Left`/`Right`.
    Slider,
    /// One pill in a segmented choice row (`SelectableLabel`) where `Left`/`Right`
    /// steps across horizontal siblings in the same group.
    Choice,
}

/// Directional or sequential focus navigation command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FocusDirection {
    Up,
    Down,
    Left,
    Right,
    Next,
    Prev,
}

/// One registered focusable control inside a [`FocusZone`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusControl {
    pub id: Id,
    pub is_text_edit: bool,
    pub enabled: bool,
    pub kind: FocusControlKind,
}

impl FocusControl {
    pub const fn interactive(id: Id, enabled: bool) -> Self {
        Self {
            id,
            is_text_edit: false,
            enabled,
            kind: FocusControlKind::Interactive,
        }
    }

    pub const fn text_edit(id: Id, enabled: bool) -> Self {
        Self {
            id,
            is_text_edit: true,
            enabled,
            kind: FocusControlKind::TextEdit,
        }
    }

    pub const fn slider(id: Id, enabled: bool) -> Self {
        Self {
            id,
            is_text_edit: false,
            enabled,
            kind: FocusControlKind::Slider,
        }
    }

    pub const fn choice(id: Id, enabled: bool) -> Self {
        Self {
            id,
            is_text_edit: false,
            enabled,
            kind: FocusControlKind::Choice,
        }
    }

    pub const fn is_slider(self) -> bool {
        matches!(self.kind, FocusControlKind::Slider)
    }

    pub const fn is_choice(self) -> bool {
        matches!(self.kind, FocusControlKind::Choice)
    }
}

/// Ordered group of focusable controls owned by a screen section or panel.
#[derive(Debug, Clone, PartialEq)]
pub struct FocusZone {
    id: FocusZoneId,
    controls: Vec<FocusControl>,
    rects: Vec<Option<Rect>>,
    layout: ZoneLayout,
    boundary: ZoneBoundary,
    initial_focus: Option<Id>,
    wrap: bool,
}

impl FocusZone {
    pub fn new(id: FocusZoneId) -> Self {
        Self {
            id,
            controls: Vec::new(),
            rects: Vec::new(),
            layout: ZoneLayout::VerticalList,
            boundary: ZoneBoundary::CrossZoneWrap,
            initial_focus: None,
            wrap: true,
        }
    }

    pub fn with_wrap(mut self, wrap: bool) -> Self {
        self.wrap = wrap;
        self
    }

    pub fn with_boundary(mut self, boundary: ZoneBoundary) -> Self {
        self.boundary = boundary;
        self
    }

    pub fn with_layout(mut self, layout: ZoneLayout) -> Self {
        self.layout = match layout {
            ZoneLayout::Grid { columns } => ZoneLayout::Grid {
                columns: columns.max(1),
            },
            other => other,
        };
        self
    }

    /// Preferred deterministic initial focus target when entering this zone on
    /// a view or modal transition. Falls back to the first enabled control if
    /// absent or disabled.
    pub fn with_initial_focus(mut self, id: Id) -> Self {
        self.initial_focus = Some(id);
        self
    }

    pub const fn id(&self) -> FocusZoneId {
        self.id
    }

    pub const fn wrap(&self) -> bool {
        self.wrap
    }

    pub const fn boundary(&self) -> ZoneBoundary {
        self.boundary
    }

    pub const fn layout(&self) -> ZoneLayout {
        self.layout
    }

    pub const fn initial_focus(&self) -> Option<Id> {
        self.initial_focus
    }

    pub fn register(&mut self, id: Id) {
        self.register_enabled(id, true);
    }

    pub fn register_enabled(&mut self, id: Id, enabled: bool) {
        self.controls.push(FocusControl::interactive(id, enabled));
        self.rects.push(None);
    }

    pub fn register_text_edit(&mut self, id: Id, enabled: bool) {
        self.controls.push(FocusControl::text_edit(id, enabled));
        self.rects.push(None);
    }

    pub fn register_with_rect(&mut self, id: Id, rect: Rect) {
        self.register_enabled_with_rect(id, true, rect);
    }

    pub fn register_enabled_with_rect(&mut self, id: Id, enabled: bool, rect: Rect) {
        self.controls.push(FocusControl::interactive(id, enabled));
        self.rects.push(Some(rect));
    }

    pub fn register_text_edit_with_rect(&mut self, id: Id, enabled: bool, rect: Rect) {
        self.controls.push(FocusControl::text_edit(id, enabled));
        self.rects.push(Some(rect));
    }

    pub fn register_slider_with_rect(&mut self, id: Id, enabled: bool, rect: Rect) {
        self.controls.push(FocusControl::slider(id, enabled));
        self.rects.push(Some(rect));
    }

    pub fn register_choice_with_rect(&mut self, id: Id, enabled: bool, rect: Rect) {
        self.controls.push(FocusControl::choice(id, enabled));
        self.rects.push(Some(rect));
    }

    pub fn set_control_rect(&mut self, id: Id, rect: Rect) {
        if let Some(pos) = self.controls.iter().position(|ctrl| ctrl.id == id) {
            self.rects[pos] = Some(rect);
        }
    }

    pub fn control_rect(&self, id: Id) -> Option<Rect> {
        self.controls
            .iter()
            .position(|ctrl| ctrl.id == id)
            .and_then(|pos| self.rects.get(pos).copied().flatten())
    }

    pub fn controls(&self) -> &[FocusControl] {
        &self.controls
    }

    pub fn enabled_controls(&self) -> impl Iterator<Item = FocusControl> + '_ {
        self.controls.iter().copied().filter(|ctrl| ctrl.enabled)
    }

    fn enabled_entries(&self) -> Vec<(FocusControl, Option<Rect>)> {
        self.controls
            .iter()
            .copied()
            .zip(self.rects.iter().copied())
            .filter(|(ctrl, _)| ctrl.enabled)
            .collect()
    }

    pub fn has_enabled_controls(&self) -> bool {
        self.controls.iter().any(|ctrl| ctrl.enabled)
    }

    pub fn len(&self) -> usize {
        self.controls.len()
    }

    pub fn is_empty(&self) -> bool {
        self.controls.is_empty()
    }

    fn preferred_initial_control(&self) -> Option<FocusControl> {
        if let Some(preferred) = self.initial_focus {
            if let Some(found) = self.enabled_controls().find(|ctrl| ctrl.id == preferred) {
                return Some(found);
            }
        }
        self.enabled_controls().next()
    }
}

/// Guards `TextEdit` controls against gamepad focus traps: directional inputs
/// highlight the field without activating typing mode until `Activate` is
/// pressed, and `Back` blurs cleanly back to spatial traversal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FocusTrapGuard {
    editing_text_id: Option<Id>,
}

impl FocusTrapGuard {
    pub const fn new() -> Self {
        Self {
            editing_text_id: None,
        }
    }

    pub const fn is_editing(&self) -> bool {
        self.editing_text_id.is_some()
    }

    pub const fn editing_id(&self) -> Option<Id> {
        self.editing_text_id
    }

    pub fn enter_editing(&mut self, id: Id) {
        self.editing_text_id = Some(id);
    }

    pub fn exit_editing(&mut self) -> Option<Id> {
        self.editing_text_id.take()
    }

    pub fn clear(&mut self) {
        self.editing_text_id = None;
    }
}

/// Result of pressing `Activate` (`A` / `Enter` / `Space`) on the active focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusActivation {
    None,
    EnteredTextEdit(Id),
    ActivateControl(Id),
}

/// Result of pressing `Back` (`B` / `Esc`) against the focus graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusBackOutcome {
    BlurredTextEdit(Id),
    PropagateBack,
}

/// Trait implemented by views or sub-panels that register focus zones into a
/// screen's [`FocusGraph`].
pub trait FocusRegistrar {
    fn register_focus(&self, graph: &mut FocusGraph);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SavedScopeFocus {
    scope: FocusViewScope,
    zone: Option<FocusZoneId>,
    control: Option<Id>,
}

/// Ordered collection of [`FocusZone`]s driving deterministic dual-input
/// traversal with zero dead ends, smooth scroll-into-view, pointer ↔ gamepad
/// handoff, and `TextEdit` isolation.
#[derive(Debug, Clone, Default)]
pub struct FocusGraph {
    zones: Vec<FocusZone>,
    active_zone: Option<FocusZoneId>,
    active_control: Option<Id>,
    trap_guard: FocusTrapGuard,
    input_mode: FocusInputMode,
    last_pointer_pos: Option<Pos2>,
    hovered_target: Option<(FocusZoneId, Id)>,
    pending_scroll_rect: Option<Rect>,
    active_scope: Option<FocusViewScope>,
    modal_stack: Vec<SavedScopeFocus>,
}

impl FocusGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear per-frame zone registrations while preserving the active focus
    /// target, scope stack, input mode, and [`FocusTrapGuard`] across frames.
    pub fn begin_frame(&mut self) {
        self.zones.clear();
        self.hovered_target = None;
    }

    /// Register or replace a zone for the current frame.
    pub fn register_zone(&mut self, zone: FocusZone) {
        if let Some(existing) = self.zones.iter_mut().find(|z| z.id == zone.id) {
            *existing = zone;
        } else {
            self.zones.push(zone);
        }
    }

    pub fn zones(&self) -> &[FocusZone] {
        &self.zones
    }

    pub const fn active_zone(&self) -> Option<FocusZoneId> {
        self.active_zone
    }

    pub const fn active_control(&self) -> Option<Id> {
        self.active_control
    }

    pub const fn trap_guard(&self) -> &FocusTrapGuard {
        &self.trap_guard
    }

    pub fn trap_guard_mut(&mut self) -> &mut FocusTrapGuard {
        &mut self.trap_guard
    }

    pub const fn input_mode(&self) -> FocusInputMode {
        self.input_mode
    }

    pub const fn active_scope(&self) -> Option<FocusViewScope> {
        self.active_scope
    }

    /// True when the high-contrast directional focus ring should be rendered.
    /// Pointer movement suppresses stale focus rings until directional input
    /// resumes.
    pub const fn show_focus_ring(&self) -> bool {
        matches!(self.input_mode, FocusInputMode::Directional) && self.active_control.is_some()
    }

    /// True when `id` should paint the directional focus ring this frame.
    pub fn is_focused_visible(&self, id: Id) -> bool {
        self.show_focus_ring() && self.active_control == Some(id)
    }

    /// Switch to a new primary view scope (e.g. FTUE → Home Library, or
    /// switching top-level tabs), resetting focus so the destination view
    /// receives deterministic initial focus.
    pub fn transition_to_scope(&mut self, scope: FocusViewScope) {
        if self.active_scope == Some(scope) {
            return;
        }
        self.active_scope = Some(scope);
        self.modal_stack.clear();
        self.trap_guard.clear();
        self.active_zone = None;
        self.active_control = None;
        self.hovered_target = None;
        self.pending_scroll_rect = None;
    }

    /// Replace the active scope at the top of the modal stack in place without
    /// clearing saved underlying scopes (e.g. cycling Quick Drawer sub-views
    /// while preserving the underlying `DockedDrawer` scope to restore on close).
    pub fn replace_top_scope(&mut self, scope: FocusViewScope) {
        if self.active_scope == Some(scope) {
            return;
        }
        self.active_scope = Some(scope);
        self.trap_guard.clear();
        self.active_zone = None;
        self.active_control = None;
        self.hovered_target = None;
        self.pending_scroll_rect = None;
    }

    /// Push a transient modal or drawer sub-view scope, remembering the prior
    /// scope's focus so [`Self::pop_modal_scope`] restores it cleanly on close.
    pub fn push_modal_scope(&mut self, scope: FocusViewScope) {
        if self.active_scope == Some(scope) {
            return;
        }
        if let Some(prev) = self.active_scope {
            self.modal_stack.push(SavedScopeFocus {
                scope: prev,
                zone: self.active_zone,
                control: self.active_control,
            });
        }
        self.active_scope = Some(scope);
        self.trap_guard.clear();
        self.active_zone = None;
        self.active_control = None;
        self.hovered_target = None;
        self.pending_scroll_rect = None;
    }

    /// Pop the top modal/sub-view scope and restore the previous scope's
    /// focus target (verified against registered zones on the next frame).
    pub fn pop_modal_scope(&mut self) -> Option<FocusViewScope> {
        self.trap_guard.clear();
        self.hovered_target = None;
        self.pending_scroll_rect = None;
        if let Some(saved) = self.modal_stack.pop() {
            self.active_scope = Some(saved.scope);
            self.active_zone = saved.zone;
            self.active_control = saved.control;
            Some(saved.scope)
        } else {
            self.active_zone = None;
            self.active_control = None;
            None
        }
    }

    /// Record pointer movement. Movement exceeding
    /// [`POINTER_HANDOFF_THRESHOLD_PT`] switches to [`FocusInputMode::Pointer`]
    /// and suppresses any stale directional focus ring.
    pub fn on_pointer_motion(&mut self, pos: Pos2) -> bool {
        let moved = match self.last_pointer_pos {
            Some(prev) => (pos - prev).length() >= POINTER_HANDOFF_THRESHOLD_PT,
            None => true,
        };
        if moved {
            self.last_pointer_pos = Some(pos);
            self.input_mode = FocusInputMode::Pointer;
            self.pending_scroll_rect = None;
        }
        moved
    }

    /// Record the currently pointer-hovered enabled control so a subsequent
    /// directional input can hand off smoothly from the hovered item.
    pub fn on_pointer_hover(&mut self, zone: FocusZoneId, control: Id) {
        if self.input_mode == FocusInputMode::Pointer {
            self.hovered_target = Some((zone, control));
        }
    }

    /// Return the currently hovered pointer target if any.
    pub const fn hovered_target(&self) -> Option<(FocusZoneId, Id)> {
        self.hovered_target
    }

    /// Record a pointer click on `control` in `zone`, syncing active focus
    /// while remaining in pointer mode (and arming [`FocusTrapGuard`] if the
    /// clicked widget is a `TextEdit`).
    pub fn on_pointer_click(&mut self, zone: FocusZoneId, control: Id) -> bool {
        self.input_mode = FocusInputMode::Pointer;
        self.pending_scroll_rect = None;
        let found = self
            .zones
            .iter()
            .find(|z| z.id == zone)
            .and_then(|z| z.enabled_controls().find(|c| c.id == control));
        let Some(ctrl) = found else {
            return false;
        };
        self.active_zone = Some(zone);
        self.active_control = Some(control);
        if ctrl.is_text_edit {
            self.trap_guard.enter_editing(control);
        } else {
            self.trap_guard.clear();
        }
        true
    }

    /// Switch input mode to [`FocusInputMode::Directional`] without forcing a
    /// fallback focus target when the caller intentionally leaves focus unset
    /// (such as the Library cover grid shelf).
    pub fn set_directional_mode(&mut self) {
        self.input_mode = FocusInputMode::Directional;
    }

    /// Hand control back to directional (gamepad or keyboard) navigation,
    /// restoring the focus ring cleanly. If the user was hovering an enabled
    /// control in pointer mode, anchor directional focus on that control first.
    pub fn on_directional_input(&mut self) -> Option<Id> {
        let was_pointer = self.input_mode == FocusInputMode::Pointer;
        self.input_mode = FocusInputMode::Directional;
        if was_pointer {
            if let Some((hz, hc)) = self.hovered_target.take() {
                if self.set_active(hz, hc) {
                    self.queue_scroll_for(hz, hc);
                    return Some(hc);
                }
            }
        }
        self.ensure_valid_focus()
    }

    /// Focus an explicit enabled control inside `zone`, returning `true` if
    /// found and enabled.
    pub fn set_active(&mut self, zone: FocusZoneId, control: Id) -> bool {
        let found = self
            .zones
            .iter()
            .find(|z| z.id == zone)
            .and_then(|z| z.enabled_controls().find(|c| c.id == control));
        if found.is_some() {
            if self.trap_guard.editing_id() != Some(control) {
                self.trap_guard.clear();
            }
            self.active_zone = Some(zone);
            self.active_control = Some(control);
            true
        } else {
            false
        }
    }

    /// Mirror the directional highlight state (`active_zone`, `active_control`,
    /// `input_mode`) from an authoritative graph so sub-views holding their own
    /// painting [`FocusGraph`] (such as `HomeState::focus`) render matching
    /// directional focus rings for highlighted `TextEdit` controls.
    pub fn mirror_visual_focus_from(&mut self, source: &Self) {
        self.active_zone = source.active_zone;
        self.active_control = source.active_control;
        self.input_mode = source.input_mode;
    }

    /// Clear the active zone and control (for example when returning focus to
    /// the Library cover grid shelf where selection is owned by `HomeState`).
    pub fn clear_active(&mut self) {
        self.trap_guard.clear();
        self.active_zone = None;
        self.active_control = None;
        self.pending_scroll_rect = None;
    }

    /// Return the currently active zone, control metadata, and layout rect.
    pub fn active_control_info(&self) -> Option<(FocusZoneId, FocusControl, Option<Rect>)> {
        let zid = self.active_zone?;
        let cid = self.active_control?;
        let zone = self.zones.iter().find(|z| z.id == zid)?;
        let pos = zone
            .controls
            .iter()
            .position(|c| c.enabled && c.id == cid)?;
        Some((zid, zone.controls[pos], zone.rects[pos]))
    }

    /// Enter a specific registered zone directly, choosing the control nearest
    /// to `preferred_x` (on its top row when `from_above`, bottom row when
    /// `!from_above`), or the zone's preferred initial control if no rects exist.
    pub fn enter_zone(
        &mut self,
        zone_id: FocusZoneId,
        preferred_x: Option<f32>,
        from_above: bool,
    ) -> Option<Id> {
        self.input_mode = FocusInputMode::Directional;
        let zone = self.zones.iter().find(|z| z.id == zone_id)?;
        let next_id = if let Some(x) = preferred_x {
            let synthetic = Rect::from_center_size(Pos2::new(x, 0.0), Vec2::splat(1.0));
            if from_above {
                ZoneEntryPick::NearestXOrFirst(Some(synthetic)).choose(zone)?
            } else {
                ZoneEntryPick::NearestXOrLast(Some(synthetic)).choose(zone)?
            }
        } else {
            zone.preferred_initial_control()?.id
        };
        if self.trap_guard.editing_id() != Some(next_id) {
            self.trap_guard.clear();
        }
        self.active_zone = Some(zone_id);
        self.active_control = Some(next_id);
        self.queue_scroll_for(zone_id, next_id);
        Some(next_id)
    }

    /// When the active control is a segmented [`FocusControlKind::Choice`] pill,
    /// step horizontally to the immediately adjacent enabled choice sibling on
    /// the same row. Returns `Some(next_id)` if a sibling in that choice group
    /// was focused, or `None` if already at the edge of the segmented group.
    pub fn step_horizontal_choice(&mut self, right: bool) -> Option<Id> {
        let (zid, ctrl, cur_rect) = self.active_control_info()?;
        if !ctrl.is_choice() {
            return None;
        }
        let cur_rect = cur_rect?;
        let zone = self.zones.iter().find(|z| z.id == zid)?;
        let max_dy = (cur_rect.height() * 0.6).max(8.0);
        // Segmented pills inside one `form_segmented` track sit ~4pt apart and
        // share the same pill height; capping horizontal gap prevents jumping
        // across multi-column gutters or into unrelated trailing buttons.
        let max_gap = 12.0;
        let mut best: Option<(f32, Id)> = None;
        for (cand, cand_rect) in zone.enabled_entries() {
            if cand.id == ctrl.id {
                continue;
            }
            let Some(rect) = cand_rect else {
                continue;
            };
            let sibling_choice = cand.is_choice()
                || ((rect.center().y - cur_rect.center().y).abs() <= 4.0
                    && (rect.height() - cur_rect.height()).abs() <= 1.5);
            if !sibling_choice {
                continue;
            }
            if (rect.center().y - cur_rect.center().y).abs() > max_dy {
                continue;
            }
            let gap = if right {
                if rect.center().x <= cur_rect.center().x + 1.0 {
                    continue;
                }
                (rect.left() - cur_rect.right()).max(0.0)
            } else {
                if rect.center().x >= cur_rect.center().x - 1.0 {
                    continue;
                }
                (cur_rect.left() - rect.right()).max(0.0)
            };
            if gap > max_gap {
                continue;
            }
            let dist = (rect.center().x - cur_rect.center().x).abs();
            if best.is_none_or(|(best_dist, _)| dist < best_dist) {
                best = Some((dist, cand.id));
            }
        }
        let (_, next_id) = best?;
        self.input_mode = FocusInputMode::Directional;
        self.active_control = Some(next_id);
        self.queue_scroll_for(zid, next_id);
        Some(next_id)
    }

    /// Guarantee focus points to an enabled control whenever at least one
    /// enabled control exists anywhere in the graph (zero dead ends).
    ///
    /// On a fresh view/modal transition (when no active control is set),
    /// resolves deterministically to the first zone's preferred
    /// [`FocusZone::initial_focus`] if enabled, else its first enabled control.
    pub fn ensure_valid_focus(&mut self) -> Option<Id> {
        if let (Some(zone_id), Some(ctrl_id)) = (self.active_zone, self.active_control) {
            if let Some(zone) = self.zones.iter().find(|z| z.id == zone_id) {
                if zone.enabled_controls().any(|c| c.id == ctrl_id) {
                    return Some(ctrl_id);
                }
                if let Some(fallback) = zone.preferred_initial_control() {
                    self.trap_guard.clear();
                    self.active_control = Some(fallback.id);
                    return Some(fallback.id);
                }
            }
        }
        self.trap_guard.clear();
        for zone in &self.zones {
            if let Some(initial) = zone.preferred_initial_control() {
                self.active_zone = Some(zone.id);
                self.active_control = Some(initial.id);
                return Some(initial.id);
            }
        }
        self.active_zone = None;
        self.active_control = None;
        None
    }

    /// Move focus along `dir`. Restores directional focus visibility if coming
    /// from pointer mode, supports `VerticalList`, `HorizontalRow`, and 2D
    /// `Grid` zones with spatial cross-zone matching, and queues smooth
    /// scroll-into-view whenever the destination control has a registered rect.
    ///
    /// While [`FocusTrapGuard::is_editing`] is active, directional inputs
    /// remain captured inside the active `TextEdit`.
    pub fn navigate(&mut self, dir: FocusDirection) -> Option<Id> {
        let was_pointer = self.input_mode == FocusInputMode::Pointer;
        self.input_mode = FocusInputMode::Directional;
        if was_pointer {
            if let Some((hz, hc)) = self.hovered_target.take() {
                if self.set_active(hz, hc) {
                    // Handing off from pointer hover lands cleanly on the
                    // hovered control before stepping further.
                    self.queue_scroll_for(hz, hc);
                    return Some(hc);
                }
            }
        }

        let current = self.ensure_valid_focus()?;
        if self.trap_guard.is_editing() {
            return Some(current);
        }
        let non_empty: Vec<usize> = self
            .zones
            .iter()
            .enumerate()
            .filter_map(|(idx, zone)| zone.has_enabled_controls().then_some(idx))
            .collect();
        if non_empty.is_empty() {
            return None;
        }
        let cur_zone_pos = self
            .active_zone
            .and_then(|id| non_empty.iter().position(|&idx| self.zones[idx].id == id))
            .unwrap_or(0);
        let zone = &self.zones[non_empty[cur_zone_pos]];
        let entries = zone.enabled_entries();
        let cur_ctrl_pos = entries
            .iter()
            .position(|(c, _)| c.id == current)
            .unwrap_or(0);
        let cur_rect = entries[cur_ctrl_pos].1;

        let step = match (zone.layout, dir) {
            // Sequential Next / Prev always walk linearly across controls & zones.
            (_, FocusDirection::Next) => {
                if cur_ctrl_pos + 1 < entries.len() {
                    NavOutcome::Stay(entries[cur_ctrl_pos + 1].0.id)
                } else {
                    NavOutcome::CrossZone {
                        delta: 1,
                        pick: ZoneEntryPick::First,
                    }
                }
            }
            (_, FocusDirection::Prev) => {
                if cur_ctrl_pos > 0 {
                    NavOutcome::Stay(entries[cur_ctrl_pos - 1].0.id)
                } else {
                    NavOutcome::CrossZone {
                        delta: -1,
                        pick: ZoneEntryPick::Last,
                    }
                }
            }

            // VerticalList: Up/Down step inside the list; Left/Right cross zones.
            (ZoneLayout::VerticalList, FocusDirection::Down) => {
                if cur_ctrl_pos + 1 < entries.len() {
                    NavOutcome::Stay(entries[cur_ctrl_pos + 1].0.id)
                } else {
                    NavOutcome::CrossZone {
                        delta: 1,
                        pick: ZoneEntryPick::NearestXOrFirst(cur_rect),
                    }
                }
            }
            (ZoneLayout::VerticalList, FocusDirection::Up) => {
                if cur_ctrl_pos > 0 {
                    NavOutcome::Stay(entries[cur_ctrl_pos - 1].0.id)
                } else {
                    NavOutcome::CrossZone {
                        delta: -1,
                        pick: ZoneEntryPick::NearestXOrLast(cur_rect),
                    }
                }
            }
            (ZoneLayout::VerticalList, FocusDirection::Right) => {
                if non_empty.len() > 1 {
                    NavOutcome::CrossZone {
                        delta: 1,
                        pick: ZoneEntryPick::NearestYOrFirst(cur_rect),
                    }
                } else if cur_ctrl_pos + 1 < entries.len() {
                    NavOutcome::Stay(entries[cur_ctrl_pos + 1].0.id)
                } else if zone.wrap {
                    NavOutcome::Stay(entries[0].0.id)
                } else {
                    NavOutcome::Stay(current)
                }
            }
            (ZoneLayout::VerticalList, FocusDirection::Left) => {
                if non_empty.len() > 1 {
                    NavOutcome::CrossZone {
                        delta: -1,
                        pick: ZoneEntryPick::NearestYOrFirst(cur_rect),
                    }
                } else if cur_ctrl_pos > 0 {
                    NavOutcome::Stay(entries[cur_ctrl_pos - 1].0.id)
                } else if zone.wrap {
                    NavOutcome::Stay(entries[entries.len() - 1].0.id)
                } else {
                    NavOutcome::Stay(current)
                }
            }

            // HorizontalRow: Left/Right step inside the row; Up/Down cross zones.
            (ZoneLayout::HorizontalRow, FocusDirection::Right) => {
                if cur_ctrl_pos + 1 < entries.len() {
                    NavOutcome::Stay(entries[cur_ctrl_pos + 1].0.id)
                } else if zone.boundary == ZoneBoundary::ContainedPrimaryClampCross {
                    if zone.wrap {
                        NavOutcome::Stay(entries[0].0.id)
                    } else {
                        NavOutcome::Stay(current)
                    }
                } else {
                    NavOutcome::CrossZone {
                        delta: 1,
                        pick: ZoneEntryPick::First,
                    }
                }
            }
            (ZoneLayout::HorizontalRow, FocusDirection::Left) => {
                if cur_ctrl_pos > 0 {
                    NavOutcome::Stay(entries[cur_ctrl_pos - 1].0.id)
                } else if zone.boundary == ZoneBoundary::ContainedPrimaryClampCross {
                    if zone.wrap {
                        NavOutcome::Stay(entries[entries.len() - 1].0.id)
                    } else {
                        NavOutcome::Stay(current)
                    }
                } else {
                    NavOutcome::CrossZone {
                        delta: -1,
                        pick: ZoneEntryPick::Last,
                    }
                }
            }
            (ZoneLayout::HorizontalRow, FocusDirection::Down) => {
                if non_empty.len() > 1 {
                    NavOutcome::CrossZone {
                        delta: 1,
                        pick: ZoneEntryPick::NearestXOrFirst(cur_rect),
                    }
                } else if zone.boundary == ZoneBoundary::ContainedPrimaryClampCross {
                    NavOutcome::Stay(current)
                } else if cur_ctrl_pos + 1 < entries.len() {
                    NavOutcome::Stay(entries[cur_ctrl_pos + 1].0.id)
                } else if zone.wrap {
                    NavOutcome::Stay(entries[0].0.id)
                } else {
                    NavOutcome::Stay(current)
                }
            }
            (ZoneLayout::HorizontalRow, FocusDirection::Up) => {
                if non_empty.len() > 1 {
                    NavOutcome::CrossZone {
                        delta: -1,
                        pick: ZoneEntryPick::NearestXOrLast(cur_rect),
                    }
                } else if zone.boundary == ZoneBoundary::ContainedPrimaryClampCross {
                    NavOutcome::Stay(current)
                } else if cur_ctrl_pos > 0 {
                    NavOutcome::Stay(entries[cur_ctrl_pos - 1].0.id)
                } else if zone.wrap {
                    NavOutcome::Stay(entries[entries.len() - 1].0.id)
                } else {
                    NavOutcome::Stay(current)
                }
            }

            // Spatial2D: geometry-driven 2D navigation across rows and columns.
            (
                ZoneLayout::Spatial2D,
                FocusDirection::Up
                | FocusDirection::Down
                | FocusDirection::Left
                | FocusDirection::Right,
            ) => {
                if let Some(next_id) =
                    spatial_2d_neighbor(&entries, cur_ctrl_pos, cur_rect, dir)
                {
                    NavOutcome::Stay(next_id)
                } else {
                    match dir {
                        FocusDirection::Down => NavOutcome::CrossZone {
                            delta: 1,
                            pick: ZoneEntryPick::NearestXOrFirst(cur_rect),
                        },
                        FocusDirection::Up => NavOutcome::CrossZone {
                            delta: -1,
                            pick: ZoneEntryPick::NearestXOrLast(cur_rect),
                        },
                        FocusDirection::Left | FocusDirection::Right => {
                            // Stay put when no horizontal sibling/column exists so
                            // Left/Right never unexpectedly jumps rows.
                            NavOutcome::Stay(current)
                        }
                        FocusDirection::Next | FocusDirection::Prev => unreachable!(),
                    }
                }
            }

            // 2D Grid: Left/Right move within row/sequence; Up/Down jump by +/-columns.
            (ZoneLayout::Grid { columns }, FocusDirection::Right) => {
                let cols = columns.max(1);
                let col = cur_ctrl_pos % cols;
                let row_end = (cur_ctrl_pos - col + cols).min(entries.len());
                if cur_ctrl_pos + 1 < row_end {
                    NavOutcome::Stay(entries[cur_ctrl_pos + 1].0.id)
                } else if cur_ctrl_pos + 1 < entries.len() {
                    NavOutcome::Stay(entries[cur_ctrl_pos + 1].0.id)
                } else {
                    NavOutcome::CrossZone {
                        delta: 1,
                        pick: ZoneEntryPick::First,
                    }
                }
            }
            (ZoneLayout::Grid { .. }, FocusDirection::Left) => {
                if cur_ctrl_pos > 0 {
                    NavOutcome::Stay(entries[cur_ctrl_pos - 1].0.id)
                } else {
                    NavOutcome::CrossZone {
                        delta: -1,
                        pick: ZoneEntryPick::Last,
                    }
                }
            }
            (ZoneLayout::Grid { columns }, FocusDirection::Down) => {
                let cols = columns.max(1);
                let row = cur_ctrl_pos / cols;
                let col = cur_ctrl_pos % cols;
                let last_row = (entries.len() - 1) / cols;
                if row < last_row {
                    let target_idx = ((row + 1) * cols + col).min(entries.len() - 1);
                    NavOutcome::Stay(entries[target_idx].0.id)
                } else {
                    NavOutcome::CrossZone {
                        delta: 1,
                        pick: ZoneEntryPick::NearestXOrFirst(cur_rect),
                    }
                }
            }
            (ZoneLayout::Grid { columns }, FocusDirection::Up) => {
                let cols = columns.max(1);
                if cur_ctrl_pos >= cols {
                    NavOutcome::Stay(entries[cur_ctrl_pos - cols].0.id)
                } else {
                    NavOutcome::CrossZone {
                        delta: -1,
                        pick: ZoneEntryPick::NearestXOrLast(cur_rect),
                    }
                }
            }
        };

        match step {
            NavOutcome::Stay(next_id) => {
                let zid = zone.id;
                self.active_control = Some(next_id);
                self.queue_scroll_for(zid, next_id);
            }
            NavOutcome::CrossZone { delta, pick } => {
                let clamp_cross = zone.boundary == ZoneBoundary::ContainedPrimaryClampCross;
                if non_empty.len() > 1 {
                    let target_pos = if delta > 0 {
                        if cur_zone_pos + 1 < non_empty.len() {
                            Some(cur_zone_pos + 1)
                        } else if clamp_cross {
                            None
                        } else {
                            Some(0)
                        }
                    } else if cur_zone_pos > 0 {
                        Some(cur_zone_pos - 1)
                    } else if clamp_cross {
                        None
                    } else {
                        Some(non_empty.len() - 1)
                    };
                    if let Some(target_pos) = target_pos {
                        let target_zone = &self.zones[non_empty[target_pos]];
                        let next_id = pick.choose(target_zone)?;
                        let zid = target_zone.id;
                        self.active_zone = Some(zid);
                        self.active_control = Some(next_id);
                        self.queue_scroll_for(zid, next_id);
                    }
                } else if zone.wrap && !clamp_cross {
                    let next_id = if delta > 0 {
                        entries[0].0.id
                    } else {
                        entries[entries.len() - 1].0.id
                    };
                    let zid = zone.id;
                    self.active_control = Some(next_id);
                    self.queue_scroll_for(zid, next_id);
                }
            }
        }
        self.active_control
    }

    fn queue_scroll_for(&mut self, zone_id: FocusZoneId, ctrl_id: Id) {
        self.pending_scroll_rect = self
            .zones
            .iter()
            .find(|z| z.id == zone_id)
            .and_then(|z| z.control_rect(ctrl_id));
    }

    /// Peek at the rectangle waiting to be scrolled into view after directional
    /// navigation, if any.
    pub const fn pending_scroll_rect(&self) -> Option<Rect> {
        self.pending_scroll_rect
    }

    /// Consume any pending scroll-into-view rectangle queued by directional
    /// navigation.
    pub fn take_scroll_into_view(&mut self) -> Option<Rect> {
        self.pending_scroll_rect.take()
    }

    /// Smoothly scroll the current scrollable `ui` just enough to reveal the
    /// newly focused control with `margin` logical points of breathing room.
    /// Returns `true` when a scroll request was issued.
    pub fn apply_scroll_into_view(&mut self, ui: &mut egui::Ui, margin: f32) -> bool {
        let Some(rect) = self.pending_scroll_rect.take() else {
            return false;
        };
        let padded = rect.expand2(Vec2::splat(margin.max(0.0)));
        ui.scroll_to_rect(padded, None);
        true
    }

    /// Synchronize `egui`'s keyboard focus memory with this graph:
    /// - In pointer mode (when not editing a `TextEdit`), clears any stale
    ///   keyboard focus ring.
    /// - In directional mode, focuses the active non-text control (or actively
    ///   editing `TextEdit`), while never trapping an unfocused `TextEdit`.
    pub fn sync_egui_focus(&self, ctx: &egui::Context) {
        ctx.memory_mut(|memory| {
            if self.trap_guard.is_editing() {
                if let Some(edit_id) = self.trap_guard.editing_id() {
                    if memory.focused() != Some(edit_id) {
                        memory.request_focus(edit_id);
                    }
                }
                return;
            }
            if self.input_mode == FocusInputMode::Pointer {
                if let Some(focused) = memory.focused() {
                    memory.surrender_focus(focused);
                }
                return;
            }
            if let (Some(zid), Some(cid)) = (self.active_zone, self.active_control) {
                let is_text = self
                    .zones
                    .iter()
                    .find(|z| z.id == zid)
                    .and_then(|z| z.enabled_controls().find(|c| c.id == cid))
                    .is_some_and(|c| c.is_text_edit);
                if is_text {
                    // Highlighted without entering typing mode: keep egui
                    // TextEdit unfocused so directional inputs stay free, and
                    // clear any prior button's stale focus ring.
                    if let Some(focused) = memory.focused() {
                        memory.surrender_focus(focused);
                    }
                } else if memory.focused() != Some(cid) {
                    memory.request_focus(cid);
                }
            }
        });
    }

    /// Activate the currently focused control. If it is a `TextEdit` not yet in
    /// editing mode, enters typing mode via [`FocusTrapGuard`].
    pub fn activate(&mut self) -> FocusActivation {
        self.input_mode = FocusInputMode::Directional;
        let Some(ctrl_id) = self.ensure_valid_focus() else {
            return FocusActivation::None;
        };
        let is_text = self
            .active_zone
            .and_then(|zid| self.zones.iter().find(|z| z.id == zid))
            .and_then(|z| z.enabled_controls().find(|c| c.id == ctrl_id))
            .is_some_and(|c| c.is_text_edit);
        if is_text && !self.trap_guard.is_editing() {
            self.trap_guard.enter_editing(ctrl_id);
            return FocusActivation::EnteredTextEdit(ctrl_id);
        }
        FocusActivation::ActivateControl(ctrl_id)
    }

    /// Handle `Back` (`B` / `Esc`): blurs an editing `TextEdit` before allowing
    /// the caller to close a panel or modal.
    pub fn back(&mut self) -> FocusBackOutcome {
        if let Some(id) = self.trap_guard.exit_editing() {
            FocusBackOutcome::BlurredTextEdit(id)
        } else {
            FocusBackOutcome::PropagateBack
        }
    }
}

enum NavOutcome {
    Stay(Id),
    CrossZone { delta: isize, pick: ZoneEntryPick },
}

enum ZoneEntryPick {
    First,
    Last,
    NearestXOrFirst(Option<Rect>),
    NearestXOrLast(Option<Rect>),
    NearestYOrFirst(Option<Rect>),
}

impl ZoneEntryPick {
    fn choose(self, zone: &FocusZone) -> Option<Id> {
        let entries = zone.enabled_entries();
        if entries.is_empty() {
            return None;
        }
        match self {
            Self::First => Some(entries[0].0.id),
            Self::Last => Some(entries[entries.len() - 1].0.id),
            Self::NearestXOrFirst(Some(src)) => {
                nearest_x_in_edge_band(&entries, src.center().x, true)
                    .or_else(|| Some(entries[0].0.id))
            }
            Self::NearestXOrFirst(None) => Some(entries[0].0.id),
            Self::NearestXOrLast(Some(src)) => {
                nearest_x_in_edge_band(&entries, src.center().x, false)
                    .or_else(|| Some(entries[entries.len() - 1].0.id))
            }
            Self::NearestXOrLast(None) => Some(entries[entries.len() - 1].0.id),
            Self::NearestYOrFirst(Some(src)) => {
                nearest_by_axis(&entries, src.center().y, false).or_else(|| Some(entries[0].0.id))
            }
            Self::NearestYOrFirst(None) => Some(entries[0].0.id),
        }
    }
}

/// Choose the control closest to `target_x` within the top row (`top_band == true`)
/// or bottom row (`top_band == false`) of `entries`, so crossing from a top bar
/// into a multi-row body lands on the first row instead of jumping deep down.
fn nearest_x_in_edge_band(
    entries: &[(FocusControl, Option<Rect>)],
    target_x: f32,
    top_band: bool,
) -> Option<Id> {
    let edge_y = if top_band {
        entries
            .iter()
            .filter_map(|(_, r)| r.map(|rect| rect.min.y))
            .reduce(f32::min)?
    } else {
        entries
            .iter()
            .filter_map(|(_, r)| r.map(|rect| rect.max.y))
            .reduce(f32::max)?
    };
    let band_tol = 28.0;
    let mut best: Option<(f32, Id)> = None;
    for &(ctrl, rect) in entries {
        let Some(rect) = rect else {
            continue;
        };
        let in_band = if top_band {
            rect.min.y <= edge_y + band_tol
        } else {
            rect.max.y >= edge_y - band_tol
        };
        if !in_band {
            continue;
        }
        let dist = (rect.center().x - target_x).abs();
        if best.is_none_or(|(best_dist, _)| dist < best_dist) {
            best = Some((dist, ctrl.id));
        }
    }
    best.map(|(_, id)| id)
}

fn horizontal_gap(a: Rect, b: Rect) -> f32 {
    if a.right() < b.left() {
        b.left() - a.right()
    } else if b.right() < a.left() {
        a.left() - b.right()
    } else {
        0.0
    }
}

fn vertical_overlap(a: Rect, b: Rect) -> f32 {
    (a.bottom().min(b.bottom()) - a.top().max(b.top())).max(0.0)
}

fn same_choice_group(
    entries: &[(FocusControl, Option<Rect>)],
    a_idx: usize,
    b_idx: usize,
) -> bool {
    let (a, b) = (a_idx.min(b_idx), a_idx.max(b_idx));
    if a == b {
        return entries[a].0.is_choice();
    }
    for i in a..b {
        let (c0, r0) = entries[i];
        let (c1, r1) = entries[i + 1];
        if !c0.is_choice() || !c1.is_choice() {
            return false;
        }
        let (Some(rect0), Some(rect1)) = (r0, r1) else {
            return false;
        };
        let max_dy = (rect0.height().max(rect1.height()) * 0.6).max(8.0);
        if (rect0.center().y - rect1.center().y).abs() > max_dy {
            return false;
        }
        if horizontal_gap(rect0, rect1) > 24.0 {
            return false;
        }
    }
    true
}

/// Geometry-driven 2D spatial neighbor selection inside a [`ZoneLayout::Spatial2D`]
/// zone:
/// - `Left`/`Right` traverse geometrically across the same horizontal row, then
///   across adjacent columns.
/// - `Up`/`Down` walk deterministically in visual reading order `(y, x)`,
///   treating each horizontal segmented [`FocusControlKind::Choice`] group as
///   one vertical step so `Down`/`Up` never waste presses stepping across pills
///   and never skip side-by-side buttons or columns.
fn spatial_2d_neighbor(
    entries: &[(FocusControl, Option<Rect>)],
    cur_pos: usize,
    cur_rect: Option<Rect>,
    dir: FocusDirection,
) -> Option<Id> {
    match dir {
        FocusDirection::Left | FocusDirection::Right => {
            let Some(cur) = cur_rect else {
                return match dir {
                    FocusDirection::Right => entries.get(cur_pos + 1).map(|(c, _)| c.id),
                    FocusDirection::Left => cur_pos
                        .checked_sub(1)
                        .and_then(|i| entries.get(i))
                        .map(|(c, _)| c.id),
                    _ => None,
                };
            };
            let right = dir == FocusDirection::Right;
            // Tier 1: controls sharing the same horizontal row.
            let mut same_row_best: Option<(f32, f32, Id)> = None;
            // Tier 2: controls strictly in an adjacent column (non-overlapping X).
            let mut adj_col_best: Option<(f32, Id)> = None;

            for (idx, &(ctrl, rect)) in entries.iter().enumerate() {
                if idx == cur_pos {
                    continue;
                }
                let Some(cand) = rect else {
                    continue;
                };
                let dx_center = if right {
                    cand.center().x - cur.center().x
                } else {
                    cur.center().x - cand.center().x
                };
                if dx_center <= 1.0 {
                    continue;
                }
                let dy = (cand.center().y - cur.center().y).abs();
                let min_h = cur.height().min(cand.height()).max(1.0);
                let v_overlap = vertical_overlap(cur, cand);
                if v_overlap >= min_h * 0.25
                    || dy <= (cur.height().max(cand.height()) * 0.55).max(8.0)
                {
                    if same_row_best.is_none_or(|(bdx, bdy, _)| {
                        dx_center < bdx - 0.5 || ((dx_center - bdx).abs() <= 0.5 && dy < bdy)
                    }) {
                        same_row_best = Some((dx_center, dy, ctrl.id));
                    }
                    continue;
                }
                // Cross-column jump only when horizontally disjoint (genuine side-by-side column).
                let disjoint_x = if right {
                    cand.left() >= cur.right() - 4.0
                } else {
                    cand.right() <= cur.left() + 4.0
                };
                if disjoint_x && dy <= 180.0 {
                    let gap_x = horizontal_gap(cur, cand);
                    let score = gap_x + 2.5 * dy;
                    if adj_col_best.is_none_or(|(best_s, _)| score < best_s) {
                        adj_col_best = Some((score, ctrl.id));
                    }
                }
            }
            same_row_best
                .map(|(_, _, id)| id)
                .or_else(|| adj_col_best.map(|(_, id)| id))
        }
        FocusDirection::Down => {
            let mut next = cur_pos + 1;
            while next < entries.len() && same_choice_group(entries, cur_pos, next) {
                next += 1;
            }
            entries.get(next).map(|(c, _)| c.id)
        }
        FocusDirection::Up => {
            let mut group_start = cur_pos;
            while group_start > 0 && same_choice_group(entries, group_start - 1, cur_pos) {
                group_start -= 1;
            }
            let prev = group_start.checked_sub(1)?;
            let mut target = prev;
            while target > 0 && same_choice_group(entries, target - 1, prev) {
                target -= 1;
            }
            entries.get(target).map(|(c, _)| c.id)
        }
        FocusDirection::Next | FocusDirection::Prev => None,
    }
}

fn nearest_by_axis(
    entries: &[(FocusControl, Option<Rect>)],
    coord: f32,
    use_x: bool,
) -> Option<Id> {
    let mut best: Option<(f32, Id)> = None;
    for &(ctrl, rect) in entries {
        let Some(rect) = rect else {
            continue;
        };
        let center = if use_x {
            rect.center().x
        } else {
            rect.center().y
        };
        let dist = (center - coord).abs();
        if best.is_none_or(|(best_dist, _)| dist < best_dist) {
            best = Some((dist, ctrl.id));
        }
    }
    best.map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> Id {
        Id::new(name)
    }

    fn rect_at(x: f32, y: f32) -> Rect {
        Rect::from_min_size(Pos2::new(x, y), Vec2::new(120.0, 36.0))
    }

    #[test]
    fn traverses_across_zones_skipping_disabled_controls_with_zero_dead_ends() {
        let mut graph = FocusGraph::new();
        let mut z1 = FocusZone::new(FocusZoneId::FTUE_STEP_1);
        z1.register(id("choose-folder"));
        z1.register_enabled(id("disabled-row"), false);
        z1.register(id("open-rom"));

        let mut z2 = FocusZone::new(FocusZoneId::FTUE_STEP_2);
        z2.register_enabled(id("empty-disabled"), false);

        let mut z3 = FocusZone::new(FocusZoneId::FTUE_STEP_3);
        z3.register(id("start-playing"));

        graph.register_zone(z1);
        graph.register_zone(z2);
        graph.register_zone(z3);

        assert_eq!(graph.ensure_valid_focus(), Some(id("choose-folder")));
        assert_eq!(graph.active_zone(), Some(FocusZoneId::FTUE_STEP_1));

        // Down skips disabled control in zone 1.
        assert_eq!(graph.navigate(FocusDirection::Down), Some(id("open-rom")));
        // Down crosses empty/disabled zone 2 straight into zone 3.
        assert_eq!(
            graph.navigate(FocusDirection::Down),
            Some(id("start-playing"))
        );
        assert_eq!(graph.active_zone(), Some(FocusZoneId::FTUE_STEP_3));

        // Wrapping Down returns cleanly to zone 1's first enabled control.
        assert_eq!(
            graph.navigate(FocusDirection::Down),
            Some(id("choose-folder"))
        );
        assert_eq!(graph.active_zone(), Some(FocusZoneId::FTUE_STEP_1));

        // Up from first control wraps cleanly to last enabled control in zone 3.
        assert_eq!(
            graph.navigate(FocusDirection::Up),
            Some(id("start-playing"))
        );
        assert_eq!(graph.active_zone(), Some(FocusZoneId::FTUE_STEP_3));
    }

    #[test]
    fn text_edit_focus_trap_guard_enters_on_activate_and_blurs_on_back() {
        let mut graph = FocusGraph::new();
        let mut zone = FocusZone::new(FocusZoneId::JOIN_MODAL);
        zone.register_text_edit(id("invite-input"), true);
        zone.register(id("join-btn"));
        graph.register_zone(zone);

        // Navigating to a TextEdit highlights it without trapping focus.
        assert_eq!(graph.ensure_valid_focus(), Some(id("invite-input")));
        assert!(!graph.trap_guard().is_editing());
        assert_eq!(graph.navigate(FocusDirection::Down), Some(id("join-btn")));
        assert_eq!(graph.navigate(FocusDirection::Up), Some(id("invite-input")));

        // Activate enters typing mode; directional nav stays inside TextEdit.
        assert_eq!(
            graph.activate(),
            FocusActivation::EnteredTextEdit(id("invite-input"))
        );
        assert!(graph.trap_guard().is_editing());
        assert_eq!(
            graph.navigate(FocusDirection::Down),
            Some(id("invite-input"))
        );

        // First Back blurs cleanly back to spatial traversal; second Back propagates.
        assert_eq!(
            graph.back(),
            FocusBackOutcome::BlurredTextEdit(id("invite-input"))
        );
        assert!(!graph.trap_guard().is_editing());
        assert_eq!(graph.back(), FocusBackOutcome::PropagateBack);
        assert_eq!(graph.navigate(FocusDirection::Down), Some(id("join-btn")));
    }

    #[test]
    fn disappearing_active_control_recovers_to_next_enabled_control() {
        let mut graph = FocusGraph::new();
        let mut z = FocusZone::new(FocusZoneId::ENHANCEMENTS);
        z.register(id("toggle-a"));
        z.register(id("toggle-b"));
        graph.register_zone(z);
        assert!(graph.set_active(FocusZoneId::ENHANCEMENTS, id("toggle-b")));

        // Next frame: toggle-b becomes disabled.
        graph.begin_frame();
        let mut z_next = FocusZone::new(FocusZoneId::ENHANCEMENTS);
        z_next.register(id("toggle-a"));
        z_next.register_enabled(id("toggle-b"), false);
        graph.register_zone(z_next);

        assert_eq!(graph.ensure_valid_focus(), Some(id("toggle-a")));
    }

    #[test]
    fn grid_and_horizontal_row_zones_support_2d_and_spatial_cross_zone_navigation() {
        let mut graph = FocusGraph::new();

        // Top horizontal CTA row: [Play (x=40), Host (x=200), Join (x=360)]
        let mut hero = FocusZone::new(FocusZoneId::HOME_HERO)
            .with_layout(ZoneLayout::HorizontalRow);
        hero.register_with_rect(id("play"), rect_at(40.0, 20.0));
        hero.register_with_rect(id("host"), rect_at(200.0, 20.0));
        hero.register_with_rect(id("join"), rect_at(360.0, 20.0));

        // 2-column library grid with 3 items (partial second row):
        // [G0 (x=40,y=120), G1 (x=200,y=120)]
        // [G2 (x=40,y=220)]
        let mut grid = FocusZone::new(FocusZoneId::HOME_LIBRARY)
            .with_layout(ZoneLayout::Grid { columns: 2 });
        grid.register_with_rect(id("g0"), rect_at(40.0, 120.0));
        grid.register_with_rect(id("g1"), rect_at(200.0, 120.0));
        grid.register_with_rect(id("g2"), rect_at(40.0, 220.0));

        graph.register_zone(hero);
        graph.register_zone(grid);

        assert_eq!(graph.ensure_valid_focus(), Some(id("play")));
        // Right steps horizontally across hero CTAs.
        assert_eq!(graph.navigate(FocusDirection::Right), Some(id("host")));
        // Down crosses into the grid and lands on spatial X-nearest item g1 (x=200).
        assert_eq!(graph.navigate(FocusDirection::Down), Some(id("g1")));
        assert_eq!(graph.active_zone(), Some(FocusZoneId::HOME_LIBRARY));
        // Down from g1 (col 1, row 0) clamps to last item g2 in partial second row.
        assert_eq!(graph.navigate(FocusDirection::Down), Some(id("g2")));
        // Up from g2 (idx 2, cols 2) lands cleanly on g0 (idx 0).
        assert_eq!(graph.navigate(FocusDirection::Up), Some(id("g0")));
        // Up from top row of grid crosses back to hero on spatial X-nearest play (x=40).
        assert_eq!(graph.navigate(FocusDirection::Up), Some(id("play")));
        assert_eq!(graph.active_zone(), Some(FocusZoneId::HOME_HERO));
        // Pending scroll rect was recorded for the last navigated control.
        assert_eq!(graph.take_scroll_into_view(), Some(rect_at(40.0, 20.0)));
        assert_eq!(graph.take_scroll_into_view(), None);
    }

    #[test]
    fn pointer_motion_suppresses_focus_ring_and_directional_input_restores_from_hover() {
        let mut graph = FocusGraph::new();
        let mut zone = FocusZone::new(FocusZoneId::QUICK_ROOT);
        zone.register_with_rect(id("resume"), rect_at(10.0, 10.0));
        zone.register_with_rect(id("saves"), rect_at(10.0, 60.0));
        zone.register_with_rect(id("display"), rect_at(10.0, 110.0));
        graph.register_zone(zone);

        assert_eq!(graph.ensure_valid_focus(), Some(id("resume")));
        assert!(graph.show_focus_ring());
        assert!(graph.is_focused_visible(id("resume")));

        // Real pointer motion switches to Pointer mode and hides stale focus ring.
        assert!(graph.on_pointer_motion(Pos2::new(50.0, 75.0)));
        assert_eq!(graph.input_mode(), FocusInputMode::Pointer);
        assert!(!graph.show_focus_ring());
        assert!(!graph.is_focused_visible(id("resume")));

        // Sub-threshold jitter does not re-trigger pointer motion.
        assert!(!graph.on_pointer_motion(Pos2::new(50.5, 75.5)));

        // Hovering "display" then pressing Down hands off cleanly to "display"
        // with focus ring restored and scroll-into-view queued.
        graph.on_pointer_hover(FocusZoneId::QUICK_ROOT, id("display"));
        assert_eq!(graph.navigate(FocusDirection::Down), Some(id("display")));
        assert_eq!(graph.input_mode(), FocusInputMode::Directional);
        assert!(graph.show_focus_ring());
        assert!(graph.is_focused_visible(id("display")));
        assert_eq!(graph.pending_scroll_rect(), Some(rect_at(10.0, 110.0)));
    }

    #[test]
    fn scope_transitions_apply_deterministic_initial_focus_and_restore_on_modal_close() {
        let mut graph = FocusGraph::new();
        graph.transition_to_scope(FocusViewScope::HomeLibrary);

        let mut lib = FocusZone::new(FocusZoneId::HOME_LIBRARY)
            .with_initial_focus(id("continue-cta"));
        lib.register(id("search"));
        lib.register(id("continue-cta"));
        lib.register(id("join-open"));
        graph.register_zone(lib);

        // Deterministic initial focus selects explicit preferred control.
        assert_eq!(graph.ensure_valid_focus(), Some(id("continue-cta")));
        assert_eq!(graph.navigate(FocusDirection::Down), Some(id("join-open")));

        // Opening Join Modal pushes scope and starts on modal's initial focus.
        graph.push_modal_scope(FocusViewScope::JoinModal);
        graph.begin_frame();
        let mut modal = FocusZone::new(FocusZoneId::JOIN_MODAL)
            .with_initial_focus(id("modal-input"));
        modal.register_text_edit(id("modal-input"), true);
        modal.register(id("modal-join"));
        graph.register_zone(modal);
        assert_eq!(graph.ensure_valid_focus(), Some(id("modal-input")));

        // Closing Join Modal restores exact prior control ("join-open") on HomeLibrary.
        assert_eq!(graph.pop_modal_scope(), Some(FocusViewScope::HomeLibrary));
        graph.begin_frame();
        let mut lib_again = FocusZone::new(FocusZoneId::HOME_LIBRARY)
            .with_initial_focus(id("continue-cta"));
        lib_again.register(id("search"));
        lib_again.register(id("continue-cta"));
        lib_again.register(id("join-open"));
        graph.register_zone(lib_again);
        assert_eq!(graph.ensure_valid_focus(), Some(id("join-open")));
    }

    #[test]
    fn sync_egui_focus_clears_stale_ring_on_pointer_and_avoids_text_edit_trap() {
        let ctx = egui::Context::default();
        let mut graph = FocusGraph::new();
        let mut zone = FocusZone::new(FocusZoneId::JOIN_MODAL);
        zone.register_text_edit(id("invite-box"), true);
        zone.register(id("submit-btn"));
        graph.register_zone(zone);

        // Directional highlight on TextEdit does NOT focus it in egui memory.
        assert_eq!(graph.ensure_valid_focus(), Some(id("invite-box")));
        graph.sync_egui_focus(&ctx);
        assert_eq!(ctx.memory(|m| m.focused()), None);

        // Activating enters editing mode and focuses it in egui memory.
        assert_eq!(
            graph.activate(),
            FocusActivation::EnteredTextEdit(id("invite-box"))
        );
        graph.sync_egui_focus(&ctx);
        assert_eq!(ctx.memory(|m| m.focused()), Some(id("invite-box")));

        // Back blurs it; navigating to button focuses the button.
        assert_eq!(
            graph.back(),
            FocusBackOutcome::BlurredTextEdit(id("invite-box"))
        );
        assert_eq!(graph.navigate(FocusDirection::Down), Some(id("submit-btn")));
        graph.sync_egui_focus(&ctx);
        assert_eq!(ctx.memory(|m| m.focused()), Some(id("submit-btn")));

        // Pointer motion clears the stale egui focus ring.
        assert!(graph.on_pointer_motion(Pos2::new(120.0, 80.0)));
        graph.sync_egui_focus(&ctx);
        assert_eq!(ctx.memory(|m| m.focused()), None);
    }

    #[test]
    fn contained_horizontal_bar_wraps_within_bar_and_clamps_top_edge() {
        let mut graph = FocusGraph::new();

        let mut top = FocusZone::new(FocusZoneId::HOME_TOP_BAR)
            .with_layout(ZoneLayout::HorizontalRow)
            .with_boundary(ZoneBoundary::ContainedPrimaryClampCross);
        top.register_with_rect(id("library"), rect_at(100.0, 10.0));
        top.register_with_rect(id("free-games"), rect_at(240.0, 10.0));
        top.register_with_rect(id("profile"), rect_at(420.0, 10.0));

        let mut filter = FocusZone::new(FocusZoneId::HOME_FILTER_ROW)
            .with_layout(ZoneLayout::HorizontalRow)
            .with_boundary(ZoneBoundary::ContainedPrimaryClampCross);
        filter.register_with_rect(id("all"), rect_at(100.0, 70.0));
        filter.register_with_rect(id("favorites"), rect_at(240.0, 70.0));

        graph.register_zone(top);
        graph.register_zone(filter);

        assert_eq!(graph.enter_zone(FocusZoneId::HOME_TOP_BAR, Some(110.0), true), Some(id("library")));
        // Up at top bar clamps instead of wrapping to bottom.
        assert_eq!(graph.navigate(FocusDirection::Up), Some(id("library")));
        assert_eq!(graph.active_zone(), Some(FocusZoneId::HOME_TOP_BAR));

        // Right traverses all top-bar items and wraps strictly inside top bar.
        assert_eq!(graph.navigate(FocusDirection::Right), Some(id("free-games")));
        assert_eq!(graph.navigate(FocusDirection::Right), Some(id("profile")));
        assert_eq!(graph.navigate(FocusDirection::Right), Some(id("library")));
        assert_eq!(graph.active_zone(), Some(FocusZoneId::HOME_TOP_BAR));

        // Down crosses cleanly to nearest-X pill in filter row.
        assert_eq!(graph.navigate(FocusDirection::Right), Some(id("free-games")));
        assert_eq!(graph.navigate(FocusDirection::Down), Some(id("favorites")));
        assert_eq!(graph.active_zone(), Some(FocusZoneId::HOME_FILTER_ROW));

        // Up returns cleanly to top bar.
        assert_eq!(graph.navigate(FocusDirection::Up), Some(id("free-games")));
        assert_eq!(graph.active_zone(), Some(FocusZoneId::HOME_TOP_BAR));
    }

    #[test]
    fn spatial_2d_and_segmented_choice_stepping_respect_rows_and_columns() {
        let mut graph = FocusGraph::new();

        let mut top = FocusZone::new(FocusZoneId::HOME_TOP_BAR)
            .with_layout(ZoneLayout::HorizontalRow)
            .with_boundary(ZoneBoundary::ContainedPrimaryClampCross);
        top.register_with_rect(id("tab-settings"), rect_at(260.0, 10.0));

        let mut body = FocusZone::new(FocusZoneId::HOME_SETTINGS)
            .with_layout(ZoneLayout::Spatial2D)
            .with_boundary(ZoneBoundary::ContainedPrimaryClampCross);
        // Row 0 left column: segmented choice [Compact | Couch | Tv]
        body.register_choice_with_rect(id("scale-compact"), true, Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(64.0, 32.0)));
        body.register_choice_with_rect(id("scale-couch"), true, Rect::from_min_size(Pos2::new(168.0, 100.0), Vec2::new(64.0, 32.0)));
        body.register_choice_with_rect(id("scale-tv"), true, Rect::from_min_size(Pos2::new(236.0, 100.0), Vec2::new(64.0, 32.0)));
        // Row 1 left column: volume slider
        body.register_slider_with_rect(id("volume-slider"), true, Rect::from_min_size(Pos2::new(100.0, 160.0), Vec2::new(200.0, 24.0)));
        // Row 0 right column: Add Folder button (disjoint X across column gutter)
        body.register_with_rect(id("add-folder"), Rect::from_min_size(Pos2::new(420.0, 100.0), Vec2::new(120.0, 32.0)));

        graph.register_zone(top);
        graph.register_zone(body);

        assert_eq!(graph.enter_zone(FocusZoneId::HOME_SETTINGS, None, true), Some(id("scale-compact")));
        // Choice stepping moves across siblings in the same segmented control only.
        assert_eq!(graph.step_horizontal_choice(true), Some(id("scale-couch")));
        assert_eq!(graph.step_horizontal_choice(true), Some(id("scale-tv")));
        // At rightmost choice pill, step_horizontal_choice stops (does not jump across column gutter).
        assert_eq!(graph.step_horizontal_choice(true), None);
        // Spatial Right can still cross across the column gutter to Add Folder.
        assert_eq!(graph.navigate(FocusDirection::Right), Some(id("add-folder")));
        // Spatial Left returns to scale-tv.
        assert_eq!(graph.navigate(FocusDirection::Left), Some(id("scale-tv")));
        // Down skips remaining segmented pills and visits volume-slider in row 1.
        assert_eq!(graph.navigate(FocusDirection::Down), Some(id("volume-slider")));
        assert!(graph.active_control_info().is_some_and(|(_, c, _)| c.is_slider()));
        // Up returns cleanly to the segmented row in one step, and a second Up crosses to top bar.
        assert_eq!(graph.navigate(FocusDirection::Up), Some(id("scale-compact")));
        assert_eq!(graph.navigate(FocusDirection::Up), Some(id("tab-settings")));
        assert_eq!(graph.active_zone(), Some(FocusZoneId::HOME_TOP_BAR));
    }
}
