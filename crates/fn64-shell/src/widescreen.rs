use crate::video_config::CameraAspect;
use fn64_runtime::EmulatedInstant;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;

const SUPPORTED: u8 = 1 << 0;
const MATCH: u8 = 1 << 1;
// 2-bit aspect codes: 0 = Original (4:3), 1 = Widescreen (16:9), 2 = Ultrawide (21:9).
const REQUESTED_SHIFT: u8 = 2;
const REQUESTED_MASK: u8 = 0b11 << REQUESTED_SHIFT;
const ACTIVE_SHIFT: u8 = 4;
const ACTIVE_MASK: u8 = 0b11 << ACTIVE_SHIFT;

static STATE: AtomicU8 = AtomicU8::new(0);
static FIELDS: Mutex<FieldCameras> = Mutex::new(FieldCameras(BTreeMap::new()));

fn encode_aspect(aspect: CameraAspect) -> u8 {
    match aspect {
        CameraAspect::Original => 0,
        CameraAspect::Widescreen => 1,
        CameraAspect::Ultrawide => 2,
    }
}

fn decode_aspect(bits: u8) -> CameraAspect {
    match bits {
        0 => CameraAspect::Original,
        1 => CameraAspect::Widescreen,
        2 => CameraAspect::Ultrawide,
        other => unreachable!("invalid encoded CameraAspect bit pattern {other}"),
    }
}

#[derive(Default)]
struct FieldCameras(BTreeMap<u32, VecDeque<(EmulatedInstant, CameraAspect)>>);

impl FieldCameras {
    fn record(&mut self, origin: u32, instant: EmulatedInstant, aspect: CameraAspect) {
        if aspect == CameraAspect::Original && !self.0.contains_key(&origin) {
            return;
        }
        let history = self.0.entry(origin).or_default();
        if history
            .back()
            .is_none_or(|(_, previous)| *previous != aspect)
        {
            history.push_back((instant, aspect));
        }
    }

    fn at(&mut self, origin: u32, retrace: EmulatedInstant) -> CameraAspect {
        let Some(history) = self.0.get_mut(&origin) else {
            return CameraAspect::Original;
        };
        // Subsequent VI deliveries are chronological. Retain the last change
        // before this field and every pending change to the same buffer.
        while history.get(1).is_some_and(|(time, _)| *time <= retrace) {
            history.pop_front();
        }
        history
            .front()
            .filter(|(time, _)| *time <= retrace)
            .map_or(CameraAspect::Original, |(_, aspect)| *aspect)
    }
}

pub fn profile_id() -> Option<&'static str> {
    #[cfg(fn64_widescreen_profile)]
    if STATE.load(Ordering::Relaxed) & SUPPORTED != 0 {
        return Some(crate::widescreen_profile::ROM_SHA256);
    }
    None
}

pub fn initialize(rom_id: &str) {
    #[cfg(fn64_widescreen_profile)]
    let supported = rom_id == crate::widescreen_profile::ROM_SHA256;
    #[cfg(not(fn64_widescreen_profile))]
    let supported = {
        let _ = rom_id;
        false
    };
    STATE.store(if supported { SUPPORTED } else { 0 }, Ordering::Relaxed);
    FIELDS.lock().unwrap().0.clear();
}

fn update_bits(mask: u8, bits: u8) {
    let mut cur = STATE.load(Ordering::Relaxed);
    loop {
        let next = (cur & !mask) | (bits & mask);
        match STATE.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(observed) => cur = observed,
        }
    }
}

pub fn request(aspect: CameraAspect) {
    update_bits(REQUESTED_MASK, encode_aspect(aspect) << REQUESTED_SHIFT);
}

/// Active requested aspect if the linked title supports widescreen/ultrawide,
/// otherwise `CameraAspect::Original`.
pub fn requested_aspect() -> CameraAspect {
    let state = STATE.load(Ordering::Relaxed);
    if state & SUPPORTED == 0 {
        return CameraAspect::Original;
    }
    decode_aspect((state & REQUESTED_MASK) >> REQUESTED_SHIFT)
}

pub fn enabled() -> bool {
    requested_aspect() != CameraAspect::Original
}

pub fn match_active() -> bool {
    STATE.load(Ordering::Relaxed) & MATCH != 0
}

pub fn active_aspect() -> CameraAspect {
    let state = STATE.load(Ordering::Relaxed);
    decode_aspect((state & ACTIVE_MASK) >> ACTIVE_SHIFT)
}

pub fn camera_wide() -> bool {
    active_aspect() != CameraAspect::Original
}

pub fn set_camera_aspect(aspect: CameraAspect) {
    update_bits(ACTIVE_MASK, encode_aspect(aspect) << ACTIVE_SHIFT);
}

pub fn set_camera_wide(wide: bool) {
    set_camera_aspect(if wide {
        CameraAspect::Widescreen
    } else {
        CameraAspect::Original
    });
}

pub fn record_swap(origin: u32, submitted_match: bool) {
    update_bits(MATCH, if submitted_match { MATCH } else { 0 });
    let aspect = if submitted_match {
        active_aspect()
    } else {
        CameraAspect::Original
    };
    FIELDS
        .lock()
        .unwrap()
        .record(origin, fn64_abi::emulated_now(), aspect);
}

pub fn field_aspect(origin: Option<u32>, retrace: EmulatedInstant) -> CameraAspect {
    if profile_id().is_none() {
        return CameraAspect::Original;
    }
    origin.map_or(CameraAspect::Original, |value| {
        FIELDS.lock().unwrap().at(value, retrace)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_swap_never_widens_an_older_field_or_the_other_bank() {
        use CameraAspect::*;
        let mut fields = FieldCameras::default();
        let t = EmulatedInstant::new;
        fields.record(10, t(100), Widescreen);
        fields.record(20, t(110), Original);
        assert_eq!(fields.at(20, t(115)), Original);
        assert_eq!(fields.at(10, t(99)), Original);
        assert_eq!(fields.at(10, t(100)), Widescreen);
        fields.record(10, t(121), Original);
        fields.record(10, t(130), Ultrawide);
        assert_eq!(fields.at(10, t(117)), Widescreen);
        assert_eq!(fields.at(10, t(128)), Original);
        assert_eq!(fields.at(10, t(131)), Ultrawide);
        assert_eq!(fields.at(20, t(132)), Original);
    }

    #[test]
    fn atomic_state_roundtrips_all_camera_aspects() {
        for aspect in CameraAspect::ALL {
            set_camera_aspect(aspect);
            assert_eq!(active_aspect(), aspect);
            assert_eq!(camera_wide(), aspect != CameraAspect::Original);
        }
        set_camera_aspect(CameraAspect::Original);
    }
}
