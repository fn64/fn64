use crate::video_config::CameraAspect;
use fn64_runtime::EmulatedInstant;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;

const SUPPORTED: u8 = 1;
const REQUESTED: u8 = 2;
const MATCH: u8 = 4;
const CAMERA_WIDE: u8 = 8;
static STATE: AtomicU8 = AtomicU8::new(0);
static FIELDS: Mutex<FieldCameras> = Mutex::new(FieldCameras(BTreeMap::new()));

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

fn set(flag: u8, value: bool) {
    if value {
        STATE.fetch_or(flag, Ordering::Relaxed);
    } else {
        STATE.fetch_and(!flag, Ordering::Relaxed);
    }
}
pub fn request(aspect: CameraAspect) {
    set(REQUESTED, aspect == CameraAspect::Widescreen);
}
pub fn enabled() -> bool {
    STATE.load(Ordering::Relaxed) & (SUPPORTED | REQUESTED) == (SUPPORTED | REQUESTED)
}
pub fn match_active() -> bool {
    STATE.load(Ordering::Relaxed) & MATCH != 0
}
pub fn camera_wide() -> bool {
    STATE.load(Ordering::Relaxed) & CAMERA_WIDE != 0
}
pub fn set_camera_wide(wide: bool) {
    set(CAMERA_WIDE, wide);
}

pub fn record_swap(origin: u32, submitted_match: bool) {
    set(MATCH, submitted_match);
    let aspect = if submitted_match && camera_wide() {
        CameraAspect::Widescreen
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
        fields.record(10, t(130), Widescreen);
        assert_eq!(fields.at(10, t(117)), Widescreen);
        assert_eq!(fields.at(10, t(128)), Original);
        assert_eq!(fields.at(10, t(131)), Widescreen);
        assert_eq!(fields.at(20, t(132)), Original);
    }
}
