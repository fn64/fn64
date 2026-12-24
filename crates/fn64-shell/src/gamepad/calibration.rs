//! Per-model calibration in gilrs axis coordinates, before both dead zones.
use gilrs::{Axis, Event, EventType, Filter, Gilrs};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct AxisRange {
    center: f32,
    negative: f32,
    positive: f32,
}

impl AxisRange {
    fn scale(self, value: f32) -> f32 {
        let offset = value - self.center;
        let reach = if offset < 0.0 {
            self.center - self.negative
        } else {
            self.positive - self.center
        };
        // Leave 5% headroom for normal full pushes. Limit gain to 2x.
        (offset / (0.95 * reach).max(0.5)).clamp(-1.0, 1.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Calibration {
    x: AxisRange,
    y: AxisRange,
}

const NSO_N64: [u8; 16] = 0x030000007e0500001920000001000000_u128.to_be_bytes();

// gilrs 0.11.2 axis_value maps 0..=65535 with odd-span correction and
// positive Y up on macOS. See README "Controller calibration" for measurements.
const fn x(raw: u16) -> f32 {
    (raw as f32 - 32767.0) / 32768.0
}

const fn y(raw: u16) -> f32 {
    -x(raw)
}

const NSO_RANGE: Calibration = Calibration {
    x: AxisRange {
        center: x(32288),
        negative: x(10608),
        positive: x(53536),
    },
    y: AxisRange {
        center: y(31471),
        negative: y(54719),
        positive: y(8655),
    },
};

use crate::input_map::InputConfig;
use fn64_ui::{StickCalibration as Status, UiCommand};

use serde::{Deserialize, Serialize};

type Guid = [u8; 16];

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Profile {
    id: Guid,
    range: Calibration,
}

const MIN_TRAVEL: f32 = 0.4;

impl Calibration {
    fn valid(self) -> bool {
        [self.x, self.y].into_iter().all(|axis| {
            axis.center.abs() <= 0.2
                && axis.negative >= -1.
                && axis.positive <= 1.
                && axis.center - axis.negative >= MIN_TRAVEL
                && axis.positive - axis.center >= MIN_TRAVEL
        })
    }
}

// Use the least extreme of three consecutive reports, never repeated reads
// of the same cached value. One spike cannot reduce next session's sensitivity.
#[derive(Default)]
struct Travel {
    recent: [[f32; 3]; 2],
    lows: [f32; 2],
    highs: [f32; 2],
    samples: u32,
}

impl Travel {
    fn observe(&mut self, axis: usize, sample: f32) {
        let last = &mut self.recent[axis];
        last.rotate_left(1);
        last[2] = sample;
        let [a, b, c] = *last;
        self.lows[axis] = self.lows[axis].min(a.max(b).max(c));
        self.highs[axis] = self.highs[axis].max(a.min(b).min(c));
        self.samples = self.samples.saturating_add(1);
    }

    fn range(&self, center: [f32; 2]) -> Calibration {
        let axis = |i: usize| AxisRange {
            center: center[i],
            negative: self.lows[i],
            positive: self.highs[i],
        };
        Calibration {
            x: axis(0),
            y: axis(1),
        }
    }

    fn widen(&self, mut range: Calibration) -> Calibration {
        for (i, axis) in [&mut range.x, &mut range.y].into_iter().enumerate() {
            axis.negative = axis.negative.min(self.lows[i]);
            axis.positive = axis.positive.max(self.highs[i]);
        }
        range
    }
}

#[derive(Default)]
struct Device {
    raw: [f32; 2],
    observed: Travel,
    sweep: Option<([f32; 2], Travel)>,
    saved: bool,
    failed: bool,
}

#[derive(Default)]
pub(crate) struct Session {
    frozen: Vec<Profile>,
    enabled: bool,
    reset: bool,
    player: Option<(usize, Guid)>,
    device: Device,
}

impl Session {
    pub(crate) fn start(&mut self, config: &InputConfig, enabled: bool) {
        self.enabled = enabled && config.persist;
        self.frozen = config
            .stick_calibrations
            .iter()
            .copied()
            .filter(|p| p.range.valid())
            .collect();
    }

    pub(super) fn select(&mut self, player: Option<(usize, Guid)>) {
        if self.player != player {
            self.player = player;
            self.device = Device::default();
        }
    }

    fn profile(&self, id: Guid) -> Option<Calibration> {
        self.frozen
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.range)
            .or_else(|| seed(id).filter(|_| cfg!(target_os = "macos")))
    }

    fn observe(&mut self, pad: usize, id: Guid, axis: Axis, value: f32) {
        if self.enabled && self.player == Some((pad, id)) && value.is_finite() {
            let i = usize::from(axis == Axis::LeftStickY);
            self.device.raw[i] = value;
            self.device.observed.observe(i, value);
            if let Some((_, ref mut travel)) = self.device.sweep {
                travel.observe(i, value);
            }
        }
    }

    pub(crate) fn status(&self) -> Status {
        let Some((_, id)) = self.player else {
            return Status::Hidden;
        };
        if !self.enabled || id == [0; 16] {
            return Status::Hidden;
        }
        if let Some((center, ref travel)) = self.device.sweep {
            let range = travel.range(center);
            return Status::Measuring {
                ready: range.valid(),
            };
        }
        let observed = &self.device.observed;
        let largest = observed
            .highs
            .into_iter()
            .chain(observed.lows)
            .map(f32::abs)
            .fold(0., f32::max);
        let suggest = self.profile(id).is_none()
            && observed.samples >= 20
            && (MIN_TRAVEL..0.8).contains(&largest);
        Status::Idle {
            suggest,
            saved: self.device.saved,
            failed: self.device.failed,
            centered: self.device.raw.iter().all(|v| v.abs() <= 0.2),
        }
    }

    pub(crate) fn sync_overlay(&mut self, overlay: &mut fn64_ui::Overlay) {
        if overlay.take_input_exit() || !overlay.open || overlay.tab() != fn64_ui::Tab::Input {
            self.device.sweep = None;
        }
    }

    pub(crate) fn command(&mut self, command: &UiCommand, config: &mut InputConfig) {
        if matches!(command, UiCommand::RestoreInputDefaults) {
            self.device = Device::default();
            self.reset = true;
            return;
        }
        let Some((_, id)) = self.player else { return };
        match (command, self.status()) {
            (UiCommand::CalibrateStick, Status::Idle { centered: true, .. }) => {
                self.device.sweep = Some((self.device.raw, Travel::default()));
            }
            (UiCommand::CancelStick, _) => self.device.sweep = None,
            (UiCommand::SaveStick, Status::Measuring { ready: true }) => {
                let (center, travel) = self.device.sweep.take().unwrap();
                let range = travel.range(center);
                self.device.saved = save(config, Profile { id, range });
                self.device.failed = !self.device.saved;
            }
            _ => {}
        }
    }

    pub(crate) fn finish(&self, config: &mut InputConfig) {
        if !self.enabled || self.reset || self.device.saved || self.device.failed {
            return;
        }
        let Some((_, id)) = self.player else { return };
        // An explicit save followed by unplug/replug must win over this session's observations.
        if config.stick_calibrations.iter().find(|p| p.id == id)
            != self.frozen.iter().find(|p| p.id == id)
        {
            return;
        }
        let Some(old) = self.profile(id) else { return };
        let range = self.device.observed.widen(old);
        if range != old && range.valid() {
            save(config, Profile { id, range });
        }
    }
}

fn save(config: &mut InputConfig, profile: Profile) -> bool {
    let mut next = config.clone();
    next.stick_calibrations.retain(|p| p.id != profile.id);
    next.stick_calibrations.push(profile);
    if next.try_save() {
        *config = next;
        true
    } else {
        false
    }
}

fn seed(id: [u8; 16]) -> Option<Calibration> {
    (id == NSO_N64).then_some(NSO_RANGE)
}

impl Calibration {
    // gilrs 0.11.2 ev/filter.rs runs jitter before the radial dead zone. Its
    // paired-axis clear goes back on the raw queue, where a nonzero center
    // would turn that zero into motion. Commit both zeros directly instead.
    fn next_event(
        self,
        axis: Axis,
        raw: f32,
        previous: Option<f32>,
        paired: f32,
        deadzone: Option<f32>,
        clear_pair: impl FnOnce(),
    ) -> Option<f32> {
        let value = match axis {
            Axis::LeftStickX => self.x.scale(raw),
            Axis::LeftStickY => self.y.scale(raw),
            _ => unreachable!("only left-stick events are calibrated"),
        };
        if value != 0.
            && previous
                .is_some_and(|v| (value - v).abs() < gilrs::ev::filter::Jitter::new().threshold)
        {
            return None;
        }
        let Some(threshold) = deadzone else {
            return Some(value);
        };
        let magnitude = (value * value + paired * paired).sqrt().min(1.);
        if magnitude <= threshold {
            if paired != 0. {
                clear_pair();
            }
            return Some(0.);
        }
        let gain = ((magnitude - threshold) / (1. - threshold)) / magnitude;
        Some(value * gain)
    }
}

pub(super) fn next_event(gilrs: &mut Gilrs, session: &mut Session) -> Option<Event> {
    use gilrs::ev::filter::{axis_dpad_to_button, deadzone, Jitter};
    loop {
        let mut ev = gilrs.next_event().filter_ev(&axis_dpad_to_button, gilrs)?;
        if let EventType::AxisChanged(axis @ (Axis::LeftStickX | Axis::LeftStickY), raw, code) =
            ev.event
        {
            let pad = gilrs.gamepad(ev.id);
            session.observe(ev.id.into(), pad.uuid(), axis, raw);
            if let Some(range) = session.profile(pad.uuid()) {
                let previous = pad.state().axis_data(code).map(|d| d.value());
                let other = axis.second_axis().unwrap();
                let pair = pad.axis_code(other);
                let paired = pair.map_or(0., |c| pad.state().value(c));
                let threshold = pad.deadzone(code);
                let Some(value) = range.next_event(axis, raw, previous, paired, threshold, || {
                    let mut clear = ev;
                    clear.event =
                        EventType::AxisChanged(other, 0., pair.expect("nonzero paired axis"));
                    gilrs.update(&clear);
                }) else {
                    continue;
                };
                ev.event = EventType::AxisChanged(axis, value, code);
                gilrs.update(&ev);
                return Some(ev);
            }
        }
        let ev = Some(ev)
            .filter_ev(&Jitter::new(), gilrs)
            .filter_ev(&deadzone, gilrs)?;
        if !ev.is_dropped() {
            gilrs.update(&ev);
            return Some(ev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::map_n64_stick;
    use super::*;

    fn calibrated(id: [u8; 16], axis: Axis, value: f32) -> f32 {
        if !matches!(axis, Axis::LeftStickX | Axis::LeftStickY) {
            return value;
        }
        seed(id).map_or(value, |range| {
            range
                .next_event(axis, value, None, 0., None, || unreachable!())
                .unwrap()
        })
    }

    #[test]
    fn gain_never_exceeds_two_even_for_minimum_travel() {
        let short = AxisRange {
            center: 0.1,
            negative: -0.4,
            positive: 0.6,
        };
        for offset in [-0.25, 0.25] {
            assert_eq!(short.scale(short.center + offset), offset * 2.);
        }
    }

    #[test]
    fn calibrated_stick_release_clears_both_axes_before_jitter_can_drop_the_zero() {
        let mut cache = [None; 2];
        let mut event = |axis, value| {
            let index = usize::from(axis == Axis::LeftStickY);
            let other = 1 - index;
            if let Some(v) = NSO_RANGE.next_event(
                axis,
                value,
                cache[index],
                cache[other].unwrap_or(0.),
                Some(0.1),
                || cache[other] = Some(0.),
            ) {
                cache[index] = Some(v);
            }
            cache.map(Option::unwrap_or_default)
        };
        let [px, py] = event(Axis::LeftStickX, x(43000));
        assert!((px - 0.4785).abs() < 0.001 && py == 0.);
        let [px, py] = event(Axis::LeftStickY, y(32700));
        assert!((px - 0.4785).abs() < 0.001 && (py + 0.049).abs() < 0.001);
        let [sx, sy] = event(Axis::LeftStickX, x(32288));
        assert_eq!([sx, sy], [0., 0.]);
        for deadzone in [0., 0.15] {
            assert_eq!(map_n64_stick(sx, sy, deadzone, 1., true), (0, 0));
        }
        assert_eq!(event(Axis::LeftStickY, y(8655)), [0., 1.]);
    }

    fn sample(rx: u16, ry: u16) -> (i8, i8) {
        let sx = calibrated(NSO_N64, Axis::LeftStickX, x(rx));
        let sy = calibrated(NSO_N64, Axis::LeftStickY, y(ry));
        map_n64_stick(sx, sy, 0.15, 1.0, true)
    }

    #[test]
    fn measured_rest_travel_and_gate() {
        for rx in [32272, 32288, 32304] {
            for ry in [31455, 31471, 31487] {
                assert_eq!(sample(rx, ry), (0, 0));
            }
        }
        for (rx, ry, pad) in [
            (10608, 31471, (-80, 0)),
            (53536, 31471, (80, 0)),
            (32288, 8655, (0, 80)),
            (32288, 54719, (0, -80)),
            (11692, 31471, (-80, 0)),
            (52474, 31471, (80, 0)),
            (32288, 9795, (0, 80)),
            (32288, 53557, (0, -80)),
            (0, 65535, (-68, -68)),
            (65535, 0, (68, 68)),
        ] {
            assert_eq!(sample(rx, ry), pad);
        }
        // Integer rounding can move a coordinate by half a unit.
        for rx in (0..=u16::MAX).step_by(257) {
            for ry in (0..=u16::MAX).step_by(257) {
                let (sx, sy) = sample(rx, ry);
                let (a, b) = (i32::from(sx.abs()), i32::from(sy.abs()));
                assert!(17 * a.max(b) + 3 * a.min(b) <= 17 * 80 + 10);
            }
        }
    }

    #[test]
    fn ordinary_pads_and_other_axes_are_unchanged_and_extremes_do_not_retrain() {
        let xbox = 0x030000005e040000130b000011050000_u128.to_be_bytes();
        let before = sample(42120, 31471);
        for raw in 0..=u16::MAX {
            let value = x(raw);
            for axis in [Axis::LeftStickX, Axis::LeftStickY] {
                assert_eq!(calibrated(xbox, axis, value).to_bits(), value.to_bits());
                assert!(calibrated(NSO_N64, axis, value).abs() <= 1.);
            }
            assert_eq!(
                calibrated(NSO_N64, Axis::RightStickX, value).to_bits(),
                value.to_bits()
            );
        }
        assert_eq!(sample(42120, 31471), before);
    }

    impl Session {
        fn process(&mut self, pad: usize, id: Guid, axis: Axis, value: f32) -> f32 {
            self.observe(pad, id, axis, value);
            self.profile(id).map_or(value, |c| {
                c.next_event(axis, value, None, 0., None, || unreachable!())
                    .unwrap()
            })
        }
    }

    #[test]
    fn calibration_round_trip_is_frozen_until_next_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = InputConfig::load_in(Some(dir.path()));
        let mut s = Session::default();
        let id = [3; 16];
        s.start(&config, true);
        s.select(Some((1, id)));
        for _ in 0..20 {
            s.process(1, id, Axis::LeftStickX, 0.7);
        }
        assert!(matches!(
            s.status(),
            Status::Idle {
                suggest: true,
                centered: false,
                ..
            }
        ));
        s.command(&UiCommand::CalibrateStick, &mut config);
        assert!(s.device.sweep.is_none());
        s.process(1, id, Axis::LeftStickX, 0.03);
        s.process(1, id, Axis::LeftStickY, -0.02);
        s.command(&UiCommand::CalibrateStick, &mut config);
        for axis in [Axis::LeftStickX, Axis::LeftStickY] {
            for v in [-0.65, 0.71] {
                for _ in 0..3 {
                    s.process(1, id, axis, v);
                }
            }
        }
        assert!(matches!(s.status(), Status::Measuring { ready: true }));
        s.command(&UiCommand::SaveStick, &mut config);
        assert!(matches!(s.status(), Status::Idle { saved: true, .. }));
        assert_eq!(s.process(1, id, Axis::LeftStickX, 0.71), 0.71);
        s.finish(&mut config);
        let mut loaded = InputConfig::load_in(Some(dir.path()));
        assert_eq!(loaded.stick_calibrations.len(), 1);
        let mut next = Session::default();
        next.start(&loaded, true);
        next.select(Some((7, id)));
        assert_eq!(next.process(7, id, Axis::LeftStickX, 0.03), 0.);
        assert_eq!(next.process(7, id, Axis::LeftStickX, 0.71), 1.);
        assert_eq!(next.process(5, [4; 16], Axis::LeftStickX, 0.71), 0.71);
        for v in [1., 0., 0.] {
            next.process(7, id, Axis::LeftStickX, v);
        }
        next.finish(&mut loaded);
        assert_eq!(loaded.stick_calibrations[0].range.x.positive, 0.71);
        for v in [0.86, 0.91, 0.87] {
            next.process(7, id, Axis::LeftStickX, v);
        }
        next.finish(&mut loaded);
        assert_eq!(loaded.stick_calibrations[0].range.x.positive, 0.86);
        assert_eq!(next.process(7, id, Axis::LeftStickX, 0.71), 1.);
    }

    #[test]
    fn disable_cancel_and_hotplug_discard_partial_sweeps() {
        let mut config = InputConfig::default();
        let mut s = Session::default();
        let id = [4; 16];
        s.start(&config, false);
        s.select(Some((1, id)));
        s.command(&UiCommand::CalibrateStick, &mut config);
        assert!(matches!(s.status(), Status::Hidden));
        s.start(&config, true);
        s.command(&UiCommand::CalibrateStick, &mut config);
        s.command(&UiCommand::SaveStick, &mut config);
        assert!(matches!(s.status(), Status::Measuring { ready: false }));
        s.command(&UiCommand::CancelStick, &mut config);
        assert!(matches!(s.status(), Status::Idle { .. }));
        s.command(&UiCommand::CalibrateStick, &mut config);
        s.select(None);
        s.select(Some((2, id)));
        assert!(matches!(s.status(), Status::Idle { .. }));
        assert!(config.stick_calibrations.is_empty());
    }

    #[test]
    fn short_stick_suggestions_stop_at_eighty_percent_and_can_be_saved() {
        for (reach, suggest) in [
            (0.39, false),
            (0.4, true),
            (0.45, true),
            (0.799, true),
            (0.8, false),
            (1., false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = InputConfig::load_in(Some(dir.path()));
            let mut s = Session::default();
            let id = [3; 16];
            s.start(&config, true);
            s.select(Some((1, id)));
            for _ in 0..20 {
                s.observe(1, id, Axis::LeftStickX, reach);
            }
            assert!(
                matches!(s.status(), Status::Idle { suggest: shown, .. } if shown == suggest),
                "{reach}"
            );
            if !suggest {
                continue;
            }
            s.observe(1, id, Axis::LeftStickX, 0.);
            s.observe(1, id, Axis::LeftStickY, 0.);
            s.command(&UiCommand::CalibrateStick, &mut config);
            for axis in [Axis::LeftStickX, Axis::LeftStickY] {
                for v in [-reach, reach] {
                    for _ in 0..3 {
                        s.observe(1, id, axis, v);
                    }
                }
            }
            s.command(&UiCommand::SaveStick, &mut config);
            assert!(
                matches!(s.status(), Status::Idle { saved: true, .. }),
                "{reach}"
            );
            let profile = InputConfig::load_in(Some(dir.path())).stick_calibrations[0];
            assert!(profile.range.valid());
            assert!(profile.range.x.scale(reach) <= 2. * reach);
        }
    }

    #[test]
    fn leaving_input_discards_the_sweep_even_if_reopened_between_polls() {
        use fn64_ui::{GamepadNavEvent, Overlay, Tab};
        let mut config = InputConfig::default();
        let mut s = Session::default();
        let id = [3; 16];
        s.start(&config, true);
        s.select(Some((1, id)));
        let mut overlay = Overlay::new();
        for leave in [
            Overlay::close as fn(&mut Overlay),
            Overlay::toggle,
            |o| o.select_tab(Tab::Video),
            |o| {
                o.handle_gamepad_nav(GamepadNavEvent::Back);
            },
            |o| {
                o.handle_gamepad_nav(GamepadNavEvent::ToggleOverlay);
            },
            |o| {
                o.handle_gamepad_nav(GamepadNavEvent::NextTab);
            },
            |o| {
                o.handle_gamepad_nav(GamepadNavEvent::PrevTab);
            },
        ] {
            overlay.open = true;
            overlay.select_tab(Tab::Input);
            s.sync_overlay(&mut overlay);
            s.command(&UiCommand::CalibrateStick, &mut config);
            s.sync_overlay(&mut overlay);
            assert!(matches!(s.status(), Status::Measuring { .. }));
            leave(&mut overlay);
            overlay.open = true;
            overlay.select_tab(Tab::Input);
            s.sync_overlay(&mut overlay);
            assert!(matches!(s.status(), Status::Idle { .. }));
        }
    }

    #[test]
    fn reset_before_connection_disables_auto_widening() {
        let mut config = InputConfig::default();
        let mut s = Session::default();
        s.start(&config, true);
        s.command(&UiCommand::RestoreInputDefaults, &mut config);
        s.select(Some((1, NSO_N64)));
        assert!(s.reset);
    }
}
