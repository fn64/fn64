//! Dual-input focus zone registration, spatial traversal, and `TextEdit`
//! trap-prevention API shared by every Couch screen and Quick Drawer sub-view.
//!
//! Each builder lane registers its own interactive controls into a [`FocusZone`]
//! and submits it to a [`FocusGraph`] each frame. [`FocusTrapGuard`] isolates
//! `TextEdit` widgets so directional navigation highlights them without
//! trapping gamepad focus; `Activate` enters typing mode and `Back` blurs
//! cleanly back to spatial traversal.

use egui::Id;

/// Stable identifier for one logical focus zone on a screen or drawer panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FocusZoneId(pub &'static str);

impl FocusZoneId {
    pub const FTUE_STEP_1: Self = Self("ftue.step1");
    pub const FTUE_STEP_2: Self = Self("ftue.step2");
    pub const FTUE_STEP_3: Self = Self("ftue.step3");
    pub const HOME_HERO: Self = Self("home.hero");
    pub const HOME_LIBRARY: Self = Self("home.library");
    pub const JOIN_MODAL: Self = Self("modal.join");
    pub const QUICK_ROOT: Self = Self("drawer.quick_root");
    pub const ENHANCEMENTS: Self = Self("drawer.enhancements");
    pub const CONTROLLERS: Self = Self("drawer.controllers");
    pub const SAVES: Self = Self("drawer.saves");

    pub const fn as_str(self) -> &'static str {
        self.0
    }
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
}

impl FocusControl {
    pub const fn interactive(id: Id, enabled: bool) -> Self {
        Self {
            id,
            is_text_edit: false,
            enabled,
        }
    }

    pub const fn text_edit(id: Id, enabled: bool) -> Self {
        Self {
            id,
            is_text_edit: true,
            enabled,
        }
    }
}

/// Ordered group of focusable controls owned by a screen section or panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusZone {
    id: FocusZoneId,
    controls: Vec<FocusControl>,
    wrap: bool,
}

impl FocusZone {
    pub fn new(id: FocusZoneId) -> Self {
        Self {
            id,
            controls: Vec::new(),
            wrap: true,
        }
    }

    pub fn with_wrap(mut self, wrap: bool) -> Self {
        self.wrap = wrap;
        self
    }

    pub const fn id(&self) -> FocusZoneId {
        self.id
    }

    pub const fn wrap(&self) -> bool {
        self.wrap
    }

    pub fn register(&mut self, id: Id) {
        self.register_enabled(id, true);
    }

    pub fn register_enabled(&mut self, id: Id, enabled: bool) {
        self.controls.push(FocusControl::interactive(id, enabled));
    }

    pub fn register_text_edit(&mut self, id: Id, enabled: bool) {
        self.controls.push(FocusControl::text_edit(id, enabled));
    }

    pub fn controls(&self) -> &[FocusControl] {
        &self.controls
    }

    pub fn enabled_controls(&self) -> impl Iterator<Item = FocusControl> + '_ {
        self.controls.iter().copied().filter(|ctrl| ctrl.enabled)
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

/// Ordered collection of [`FocusZone`]s driving deterministic dual-input
/// traversal with zero dead ends and `TextEdit` isolation.
#[derive(Debug, Clone, Default)]
pub struct FocusGraph {
    zones: Vec<FocusZone>,
    active_zone: Option<FocusZoneId>,
    active_control: Option<Id>,
    trap_guard: FocusTrapGuard,
}

impl FocusGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear per-frame zone registrations while preserving the active focus
    /// target and [`FocusTrapGuard`] across frames.
    pub fn begin_frame(&mut self) {
        self.zones.clear();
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

    /// Guarantee focus points to an enabled control whenever at least one
    /// enabled control exists anywhere in the graph (zero dead ends).
    pub fn ensure_valid_focus(&mut self) -> Option<Id> {
        if let (Some(zone_id), Some(ctrl_id)) = (self.active_zone, self.active_control) {
            if let Some(zone) = self.zones.iter().find(|z| z.id == zone_id) {
                if zone.enabled_controls().any(|c| c.id == ctrl_id) {
                    return Some(ctrl_id);
                }
                if let Some(first) = zone.enabled_controls().next() {
                    self.trap_guard.clear();
                    self.active_control = Some(first.id);
                    return Some(first.id);
                }
            }
        }
        self.trap_guard.clear();
        for zone in &self.zones {
            if let Some(first) = zone.enabled_controls().next() {
                self.active_zone = Some(zone.id);
                self.active_control = Some(first.id);
                return Some(first.id);
            }
        }
        self.active_zone = None;
        self.active_control = None;
        None
    }

    /// Move focus along `dir`. While [`FocusTrapGuard::is_editing`] is active,
    /// directional inputs remain captured inside the active `TextEdit`.
    pub fn navigate(&mut self, dir: FocusDirection) -> Option<Id> {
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
        let enabled: Vec<FocusControl> = zone.enabled_controls().collect();
        let cur_ctrl_pos = enabled
            .iter()
            .position(|c| c.id == current)
            .unwrap_or(0);

        match dir {
            FocusDirection::Down | FocusDirection::Next => {
                if cur_ctrl_pos + 1 < enabled.len() {
                    self.active_control = Some(enabled[cur_ctrl_pos + 1].id);
                } else if non_empty.len() > 1 {
                    let next_pos = (cur_zone_pos + 1) % non_empty.len();
                    let next_zone = &self.zones[non_empty[next_pos]];
                    let first = next_zone.enabled_controls().next()?;
                    self.active_zone = Some(next_zone.id);
                    self.active_control = Some(first.id);
                } else if zone.wrap {
                    self.active_control = Some(enabled[0].id);
                }
            }
            FocusDirection::Up | FocusDirection::Prev => {
                if cur_ctrl_pos > 0 {
                    self.active_control = Some(enabled[cur_ctrl_pos - 1].id);
                } else if non_empty.len() > 1 {
                    let prev_pos = if cur_zone_pos == 0 {
                        non_empty.len() - 1
                    } else {
                        cur_zone_pos - 1
                    };
                    let prev_zone = &self.zones[non_empty[prev_pos]];
                    let last = prev_zone.enabled_controls().last()?;
                    self.active_zone = Some(prev_zone.id);
                    self.active_control = Some(last.id);
                } else if zone.wrap {
                    self.active_control = Some(enabled[enabled.len() - 1].id);
                }
            }
            FocusDirection::Right => {
                if non_empty.len() > 1 {
                    let next_pos = (cur_zone_pos + 1) % non_empty.len();
                    let next_zone = &self.zones[non_empty[next_pos]];
                    let first = next_zone.enabled_controls().next()?;
                    self.active_zone = Some(next_zone.id);
                    self.active_control = Some(first.id);
                } else if cur_ctrl_pos + 1 < enabled.len() {
                    self.active_control = Some(enabled[cur_ctrl_pos + 1].id);
                } else if zone.wrap {
                    self.active_control = Some(enabled[0].id);
                }
            }
            FocusDirection::Left => {
                if non_empty.len() > 1 {
                    let prev_pos = if cur_zone_pos == 0 {
                        non_empty.len() - 1
                    } else {
                        cur_zone_pos - 1
                    };
                    let prev_zone = &self.zones[non_empty[prev_pos]];
                    let first = prev_zone.enabled_controls().next()?;
                    self.active_zone = Some(prev_zone.id);
                    self.active_control = Some(first.id);
                } else if cur_ctrl_pos > 0 {
                    self.active_control = Some(enabled[cur_ctrl_pos - 1].id);
                } else if zone.wrap {
                    self.active_control = Some(enabled[enabled.len() - 1].id);
                }
            }
        }
        self.active_control
    }

    /// Activate the currently focused control. If it is a `TextEdit` not yet in
    /// editing mode, enters typing mode via [`FocusTrapGuard`].
    pub fn activate(&mut self) -> FocusActivation {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn id(name: &str) -> Id {
        Id::new(name)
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
}
