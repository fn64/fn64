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
// Windows.Gaming.Input has no device version, so gilrs leaves it zero. The
// range below was measured on macOS; both backends pass the same 16-bit HID
// axes to gilrs, and no Windows measurement exists yet.
const NSO_N64_WINDOWS: [u8; 16] = 0x030000007e0500001920000000000000_u128.to_be_bytes();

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

use crate::input_map::{InputConfig, STICK_FULL};
use fn64_ui::couch::{ControllerFamily, ControllerPreset, LivePadPreview, StickCalibrationUiState};
use fn64_ui::{StickCalibration as Status, UiCommand};

/// Full-scale N64 analog stick coordinate (`OSContPad.stick_x/y`, `±80`).
pub const N64_STICK_MAX: i8 = STICK_FULL;

/// Shared 45-degree diagonal notch coordinate on the authentic N64 octagonal
/// gate (`68 / 80 = 0.85`).
pub const N64_OCTAGON_DIAGONAL_RATIO: f32 = fn64_ui::input_visualizer::N64_OCTAGON_DIAGONAL_RATIO;

/// What to do with a stick that reaches the edge of its travel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StickGate {
    /// Keep a round stick round (45° tops out near `±57`).
    Circular,
    /// Stretch a round stick onto the N64 octagon (45° reaches `±68`).
    ProjectOctagon,
    /// The stick sits in a real octagonal gate. Keep its direction and
    /// proportions, since stretching it again would bend the diagonals.
    NativeOctagon,
}

/// Tuning parameters driving radial deadzone, response curve sensitivity, and
/// authentic N64 octagonal-gate outer-range scaling.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StickTuning {
    pub deadzone: f32,
    pub sensitivity: f32,
    pub gate: StickGate,
}

impl Default for StickTuning {
    fn default() -> Self {
        Self {
            deadzone: 0.15,
            sensitivity: 1.0,
            gate: StickGate::ProjectOctagon,
        }
    }
}

impl StickTuning {
    /// Tuning for one pad. The player's octagonal-gate setting concerns round
    /// sticks only, so an N64 pad ignores it.
    pub fn for_pad(config: &InputConfig, n64_pad: bool) -> Self {
        let gate = if n64_pad {
            StickGate::NativeOctagon
        } else if config.effective_octagonal_gate() {
            StickGate::ProjectOctagon
        } else {
            StickGate::Circular
        };
        Self {
            deadzone: config.effective_deadzone(),
            sensitivity: config.effective_stick_sensitivity(),
            gate,
        }
        .sanitized()
    }

    pub fn sanitized(self) -> Self {
        let deadzone = if self.deadzone.is_finite() {
            self.deadzone.clamp(0.0, 0.9)
        } else {
            0.15
        };
        let sensitivity = if self.sensitivity.is_finite() {
            self.sensitivity.clamp(0.5, 2.0)
        } else {
            1.0
        };
        Self {
            deadzone,
            sensitivity,
            gate: self.gate,
        }
    }
}

/// Project a unit direction `(ux, uy)` onto the authentic 8-vertex N64
/// octagonal gate boundary joining `(±1, 0)`, `(0, ±1)`, and `(±0.85, ±0.85)`
/// with straight edges (`d * hi + (1 - d) * lo = d`).
pub fn project_octagonal_gate(ux: f32, uy: f32) -> (f32, f32) {
    if !ux.is_finite() || !uy.is_finite() {
        return (0.0, 0.0);
    }
    let ax = ux.abs();
    let ay = uy.abs();
    let hi = ax.max(ay);
    let lo = ax.min(ay);
    if hi == 0.0 {
        return (0.0, 0.0);
    }
    let d = N64_OCTAGON_DIAGONAL_RATIO;
    let denom = d * hi + (1.0 - d) * lo;
    if denom <= 0.0 || !denom.is_finite() {
        return (0.0, 0.0);
    }
    let r_oct = d / denom;
    (ux * r_oct, uy * r_oct)
}

/// Apply radial deadzone, response sensitivity curve, and optional authentic
/// N64 octagonal-gate outer-range scaling. Always finite and strictly bounded
/// within `[-80, 80]` (`[-N64_STICK_MAX, N64_STICK_MAX]`).
pub fn scale_n64_stick(raw_x: f32, raw_y: f32, tuning: StickTuning) -> (i8, i8) {
    if !raw_x.is_finite() || !raw_y.is_finite() {
        return (0, 0);
    }
    let clean = tuning.sanitized();
    let mag = (raw_x * raw_x + raw_y * raw_y).sqrt();
    if !mag.is_finite() || mag <= clean.deadzone || mag == 0.0 {
        return (0, 0);
    }
    let (ux, uy) = (raw_x / mag, raw_y / mag);
    // `edge` is full output in this direction and `reach` is the raw
    // deflection that produces it.
    let (edge, reach) = match clean.gate {
        StickGate::Circular => ((ux, uy), 1.0),
        StickGate::ProjectOctagon => (project_octagonal_gate(ux, uy), 1.0),
        StickGate::NativeOctagon => {
            let edge = project_octagonal_gate(ux, uy);
            (edge, edge.0.hypot(edge.1))
        }
    };
    let norm_mag = ((mag - clean.deadzone) / (reach - clean.deadzone)).clamp(0.0, 1.0);
    let curved = norm_mag.powf(1.0 / clean.sensitivity);
    let (mx, my) = (edge.0 * curved, edge.1 * curved);

    let full = f32::from(N64_STICK_MAX);
    let to_n64 = |v: f32| {
        if v.is_finite() {
            (v * full).round().clamp(-full, full) as i8
        } else {
            0
        }
    };
    (to_n64(mx), to_n64(my))
}

/// Owned live P1 pad telemetry snapshot that borrows cleanly into
/// [`LivePadPreview`] for FTUE Step 02 and the Quick Drawer calibration canvas.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnedLivePadPreview {
    pub device_name: String,
    pub family: ControllerFamily,
    pub connected: bool,
    pub preset: ControllerPreset,
    pub raw_stick_x: f32,
    pub raw_stick_y: f32,
    pub n64_stick_x: i8,
    pub n64_stick_y: i8,
    pub buttons_mask: u16,
}

impl OwnedLivePadPreview {
    pub fn as_ui(&self) -> LivePadPreview<'_> {
        LivePadPreview {
            device_name: &self.device_name,
            family: self.family,
            connected: self.connected,
            preset: self.preset,
            raw_stick_x: self.raw_stick_x,
            raw_stick_y: self.raw_stick_y,
            n64_stick_x: self.n64_stick_x,
            n64_stick_y: self.n64_stick_y,
            buttons_mask: self.buttons_mask,
        }
    }
}

fn sanitize_raw_axis(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Generate a sanitized [`LivePadPreview`] snapshot from live stick axes,
/// active button mask, and stick tuning for FTUE Step 02 & the calibration UI.
pub fn build_live_pad_preview<'a>(
    device_name: &'a str,
    family: ControllerFamily,
    connected: bool,
    preset: ControllerPreset,
    raw_stick: (f32, f32),
    buttons_mask: u16,
    tuning: StickTuning,
) -> LivePadPreview<'a> {
    let raw_x = sanitize_raw_axis(raw_stick.0);
    let raw_y = sanitize_raw_axis(raw_stick.1);
    let (n64_x, n64_y) = scale_n64_stick(raw_x, raw_y, tuning);
    LivePadPreview {
        device_name,
        family,
        connected,
        preset,
        raw_stick_x: raw_x,
        raw_stick_y: raw_y,
        n64_stick_x: n64_x,
        n64_stick_y: n64_y,
        buttons_mask,
    }
}

/// Owned counterpart of [`build_live_pad_preview`] for shell state storage.
pub fn build_owned_live_pad_preview(
    device_name: impl Into<String>,
    family: ControllerFamily,
    connected: bool,
    preset: ControllerPreset,
    raw_stick: (f32, f32),
    buttons_mask: u16,
    tuning: StickTuning,
) -> OwnedLivePadPreview {
    let name = device_name.into();
    let LivePadPreview {
        family,
        connected,
        preset,
        raw_stick_x,
        raw_stick_y,
        n64_stick_x,
        n64_stick_y,
        buttons_mask,
        ..
    } = build_live_pad_preview(
        &name,
        family,
        connected,
        preset,
        raw_stick,
        buttons_mask,
        tuning,
    );
    OwnedLivePadPreview {
        device_name: name,
        family,
        connected,
        preset,
        raw_stick_x,
        raw_stick_y,
        n64_stick_x,
        n64_stick_y,
        buttons_mask,
    }
}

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
            .or_else(|| seed(id).filter(|_| cfg!(any(windows, target_os = "macos"))))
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

    /// Start a guided 360-degree sweep from the Quick Drawer studio panel.
    pub fn begin_studio_sweep(&mut self) -> bool {
        if self.player.is_none() || !self.enabled {
            return false;
        }
        if self.device.raw.iter().all(|v| v.abs() <= 0.2) {
            self.device.sweep = Some((self.device.raw, Travel::default()));
            true
        } else {
            false
        }
    }

    /// Cancel any active studio calibration sweep.
    pub fn cancel_studio_sweep(&mut self) {
        self.device.sweep = None;
    }

    /// Clear any persisted custom stick calibration for the active device.
    pub fn reset_active_device(&mut self, config: &mut InputConfig) {
        self.device = Device::default();
        self.reset = true;
        if let Some((_, id)) = self.player {
            self.frozen.retain(|p| p.id != id);
            config.stick_calibrations.retain(|p| p.id != id);
            config.save();
        }
    }

    /// True when the active controller currently has a saved calibration profile.
    pub fn has_custom_calibration(&self) -> bool {
        let Some((_, id)) = self.player else {
            return false;
        };
        self.frozen.iter().any(|p| p.id == id)
    }

    /// Percentage (`0..=100`) of cardinal travel observed during a guided sweep.
    pub fn sweep_progress_percent(&self) -> u8 {
        let Some((center, ref travel)) = self.device.sweep else {
            return 0;
        };
        let reach = [
            (center[0] - travel.lows[0]).max(0.0),
            (travel.highs[0] - center[0]).max(0.0),
            (center[1] - travel.lows[1]).max(0.0),
            (travel.highs[1] - center[1]).max(0.0),
        ];
        let avg = reach
            .into_iter()
            .map(|r| (r / MIN_TRAVEL).clamp(0.0, 1.0))
            .sum::<f32>()
            / 4.0;
        (avg * 100.0).round().clamp(0.0, 100.0) as u8
    }

    /// Studio UI calibration status surfaced into `ControllerStudioState`.
    pub fn studio_state(&self) -> StickCalibrationUiState {
        if self.device.sweep.is_some() {
            StickCalibrationUiState::Sweeping {
                progress_percent: self.sweep_progress_percent(),
            }
        } else {
            StickCalibrationUiState::Idle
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
    [NSO_N64, NSO_N64_WINDOWS]
        .contains(&id)
        .then_some(NSO_RANGE)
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
    fn measured_travel_fills_a_native_gate_on_both_guids() {
        let config = InputConfig::default();
        for id in [NSO_N64, NSO_N64_WINDOWS] {
            let native = |rx, ry| {
                scale_n64_stick(
                    calibrated(id, Axis::LeftStickX, x(rx)),
                    calibrated(id, Axis::LeftStickY, y(ry)),
                    StickTuning::for_pad(&config, true),
                )
            };
            assert_eq!(native(32288, 31471), (0, 0));
            assert_eq!(native(10608, 31471), (-80, 0));
            assert_eq!(native(53536, 31471), (80, 0));
            assert_eq!(native(32288, 8655), (0, 80));
            assert_eq!(native(32288, 54719), (0, -80));
            // 85% of the measured travel on both axes is the notch.
            assert_eq!(native(50349, 12078), (68, 68));
            assert_eq!(native(0, 65535), (-68, -68));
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

    #[test]
    fn octagonal_gate_scaling_is_monotonic_bounded_and_nan_safe() {
        let tuning = StickTuning {
            deadzone: 0.15,
            sensitivity: 1.0,
            gate: StickGate::ProjectOctagon,
        };

        // Zero NaN or infinity leaks on garbage coordinates or tuning.
        for (rx, ry) in [
            (f32::NAN, 0.0),
            (0.0, f32::NAN),
            (f32::INFINITY, 0.5),
            (-f32::INFINITY, f32::INFINITY),
        ] {
            assert_eq!(scale_n64_stick(rx, ry, tuning), (0, 0));
        }
        let nan_tuning = StickTuning {
            deadzone: f32::NAN,
            sensitivity: f32::INFINITY,
            gate: StickGate::ProjectOctagon,
        };
        assert_eq!(scale_n64_stick(1.0, 0.0, nan_tuning), (80, 0));

        // Deadzone clamps small noise strictly to (0, 0).
        for step in 0..=15 {
            let v = step as f32 * 0.01;
            assert_eq!(scale_n64_stick(v, 0.0, tuning), (0, 0));
            assert_eq!(scale_n64_stick(0.0, -v, tuning), (0, 0));
        }

        // Exact cardinal (+/-80) and 45-degree diagonal (+/-68) maxima.
        assert_eq!(scale_n64_stick(1.0, 0.0, tuning), (80, 0));
        assert_eq!(scale_n64_stick(-1.0, 0.0, tuning), (-80, 0));
        assert_eq!(scale_n64_stick(0.0, 1.0, tuning), (0, 80));
        assert_eq!(scale_n64_stick(0.0, -1.0, tuning), (0, -80));
        let d = std::f32::consts::FRAC_1_SQRT_2;
        assert_eq!(scale_n64_stick(d, d, tuning), (68, 68));
        assert_eq!(scale_n64_stick(-d, d, tuning), (-68, 68));

        // Monotonic along cardinal and diagonal rays across sensitivity curves,
        // and strictly bounded within [-80, 80] even for out-of-range raw inputs.
        for sens in [0.5_f32, 1.0, 1.75, 2.0] {
            let t = StickTuning {
                deadzone: 0.12,
                sensitivity: sens,
                gate: StickGate::ProjectOctagon,
            };
            let mut prev_card = 0i8;
            let mut prev_diag = 0i8;
            for step in 0..=25 {
                let r = step as f32 / 20.0; // tests beyond 1.0 saturation too
                let (cx, cy) = scale_n64_stick(r, 0.0, t);
                assert_eq!(cy, 0);
                assert!((-80..=80).contains(&cx));
                assert!(cx >= prev_card, "cardinal non-monotonic at r={r}, sens={sens}");
                prev_card = cx;

                let (dx, dy) = scale_n64_stick(r * d, r * d, t);
                assert_eq!(dx, dy);
                assert!((-80..=80).contains(&dx));
                assert!(dx >= prev_diag, "diagonal non-monotonic at r={r}, sens={sens}");
                prev_diag = dx;
            }
            assert_eq!(prev_card, 80);
            assert_eq!(prev_diag, 68);
        }
    }

    #[test]
    fn live_pad_preview_generator_sanitizes_raw_and_computes_calibrated_coords() {
        let tuning = StickTuning {
            deadzone: 0.10,
            sensitivity: 1.0,
            gate: StickGate::ProjectOctagon,
        };
        let d = std::f32::consts::FRAC_1_SQRT_2;
        let owned = build_owned_live_pad_preview(
            "Classic 6-Button Controller",
            ControllerFamily::ClassicSixButton,
            true,
            ControllerPreset::ClassicSixButton,
            (d, d),
            crate::input_map::BTN_A | crate::input_map::BTN_Z,
            tuning,
        );
        let ui = owned.as_ui();
        assert_eq!(ui.device_name, "Classic 6-Button Controller");
        assert_eq!(ui.family, ControllerFamily::ClassicSixButton);
        assert!(ui.connected);
        assert_eq!(ui.preset, ControllerPreset::ClassicSixButton);
        assert_eq!((ui.n64_stick_x, ui.n64_stick_y), (68, 68));
        assert_eq!(
            ui.buttons_mask,
            crate::input_map::BTN_A | crate::input_map::BTN_Z
        );

        // NaN raw axes sanitize cleanly to (0.0, 0.0) and (0, 0).
        let sanitized = build_live_pad_preview(
            "Gamepad",
            ControllerFamily::StandardAbxy,
            true,
            ControllerPreset::ModernDualStick,
            (f32::NAN, f32::INFINITY),
            0,
            tuning,
        );
        assert_eq!(sanitized.raw_stick_x, 0.0);
        assert_eq!(sanitized.raw_stick_y, 0.0);
        assert_eq!((sanitized.n64_stick_x, sanitized.n64_stick_y), (0, 0));
    }

    #[test]
    fn studio_sweep_progress_and_reset_update_state_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = InputConfig::load_in(Some(dir.path()));
        let mut s = Session::default();
        let id = [7u8; 16];
        s.start(&config, true);
        s.select(Some((1, id)));
        assert_eq!(s.studio_state(), StickCalibrationUiState::Idle);
        assert!(s.begin_studio_sweep());
        assert_eq!(
            s.studio_state(),
            StickCalibrationUiState::Sweeping {
                progress_percent: 0
            }
        );

        for axis in [Axis::LeftStickX, Axis::LeftStickY] {
            for v in [-0.6, 0.6] {
                for _ in 0..3 {
                    s.observe(1, id, axis, v);
                }
            }
        }
        assert_eq!(s.sweep_progress_percent(), 100);
        assert_eq!(
            s.studio_state(),
            StickCalibrationUiState::Sweeping {
                progress_percent: 100
            }
        );
        s.command(&UiCommand::SaveStick, &mut config);
        assert_eq!(config.stick_calibrations.len(), 1);
        s.start(&config, true);
        assert!(s.has_custom_calibration());
        s.reset_active_device(&mut config);
        assert!(!s.has_custom_calibration());
        assert!(config.stick_calibrations.is_empty());
    }
}
