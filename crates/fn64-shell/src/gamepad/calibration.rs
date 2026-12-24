//! Per-model calibration in gilrs axis coordinates, before both dead zones.
use gilrs::{Axis, Event, EventType, Filter, Gilrs};

#[derive(Clone, Copy)]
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

#[derive(Clone, Copy)]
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

pub(super) fn next_event(gilrs: &mut Gilrs) -> Option<Event> {
    use gilrs::ev::filter::{axis_dpad_to_button, deadzone, Jitter};
    loop {
        let mut ev = gilrs.next_event().filter_ev(&axis_dpad_to_button, gilrs)?;
        if let EventType::AxisChanged(axis @ (Axis::LeftStickX | Axis::LeftStickY), raw, code) =
            ev.event
        {
            let pad = gilrs.gamepad(ev.id);
            if let Some(range) = seed(pad.uuid()).filter(|_| cfg!(target_os = "macos")) {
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
}
