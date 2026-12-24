//! Bounded playout for optional GPU fields. The producer and the window advance independently.
use crate::video_config::CameraAspect;
use fn64_render::{PresentationGeometryUnavailable, PresentedPostViField};
use fn64_render_wgpu::{GeometryTraceSelect, PresentationGeometryControl};
use std::collections::VecDeque;

pub(crate) const MAX_LAG_FIELDS: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
struct DisplayMode {
    scale: u32,
    crop: u32,
    camera: CameraAspect,
    interval: u64,
}

#[derive(Default)]
pub struct GeometryPlayback {
    pending: VecDeque<PresentedPostViField>,
    mode: Option<DisplayMode>,
    displayed_tick: Option<u64>,
    native_until_recovery: bool,
    pub eligible: u64,
    pub last_native_reason: Option<PresentationGeometryUnavailable>,
    pub enhanced: u64,
    pub native: u64,
    pub held: u64,
}

pub enum FrameChoice {
    Current,
    Hold,
    Buffered(PresentedPostViField),
}

impl GeometryPlayback {
    pub fn reset(&mut self) {
        self.pending.clear();
        self.displayed_tick = None;
        self.mode = None;
        self.native_until_recovery = false;
    }

    pub fn select(
        &mut self,
        current: Option<&PresentedPostViField>,
        completed: Option<PresentedPostViField>,
        scale: u32,
        crop: u32,
        camera: CameraAspect,
        interval: u64,
    ) -> FrameChoice {
        if !PresentationGeometryControl::trace_armed() {
            return self.select_traced(current, completed, scale, crop, camera, interval, &mut 0);
        }
        let tick = |field: &PresentedPostViField| field.presentation().noise_seed;
        let none = u64::MAX;
        let current_tick = current.map_or(none, tick);
        let completed_tick = completed.as_ref().map_or(none, tick);
        let mut completion = if completed.is_some() { 7 } else { 0 };
        let choice = self.select_traced(
            current,
            completed,
            scale,
            crop,
            camera,
            interval,
            &mut completion,
        );
        PresentationGeometryControl::trace_select(GeometryTraceSelect {
            current_tick,
            completed_tick,
            choice: match choice {
                FrameChoice::Buffered(ref field) if field.presentation_geometry().is_ok() => 0,
                FrameChoice::Buffered(_) => 1,
                FrameChoice::Hold => 2,
                FrameChoice::Current => 3,
            },
            completion,
            eligible: self.eligible,
            displayed_tick: self.displayed_tick.unwrap_or(none),
            pending_front: self.pending.front().map_or(none, tick),
            pending_back: self.pending.back().map_or(none, tick),
        });
        choice
    }

    /// `completion` receives the trace code for what happened to `completed`; see
    /// `GeometryTraceSelect::completion`. 7 means a reset discarded it unexamined.
    #[allow(clippy::too_many_arguments)]
    fn select_traced(
        &mut self,
        current: Option<&PresentedPostViField>,
        completed: Option<PresentedPostViField>,
        scale: u32,
        crop: u32,
        camera: CameraAspect,
        interval: u64,
        completion: &mut u8,
    ) -> FrameChoice {
        let mode = DisplayMode {
            scale,
            crop,
            camera,
            interval,
        };
        if self.mode != Some(mode) {
            self.reset();
            self.mode = Some(mode);
        }
        if let Some(field) = current {
            if let Err(reason) = field.presentation_geometry() {
                if reason != PresentationGeometryUnavailable::Pending {
                    self.last_native_reason = Some(reason);
                    self.reset();
                    return FrameChoice::Current;
                }
            }
            if self.pending.back().is_some_and(|last| {
                (last.width(), last.height()) != (field.width(), field.height())
            }) {
                self.pending.clear();
                self.displayed_tick = None;
                self.native_until_recovery = false;
            }
            self.eligible += 1;
            self.pending.push_back(field.share_native_field());
            while self.pending.len() > MAX_LAG_FIELDS + 1 {
                self.pending.pop_front();
            }
        }
        let Some(newest) = self.pending.back() else {
            return FrameChoice::Current;
        };
        let tick = |field: &PresentedPostViField| field.presentation().noise_seed;
        let oldest_tick =
            tick(newest).saturating_sub(interval.saturating_mul(MAX_LAG_FIELDS as u64));
        while self.pending.front().is_some_and(|f| tick(f) < oldest_tick) {
            self.pending.pop_front();
        }
        // Only a completion from the same native allocation, camera and settings can win.
        if completed.is_some() {
            *completion = 2;
        }
        if let Some(field) = completed.filter(|field| {
            self.pending
                .iter()
                .any(|candidate| field.same_native_field(candidate))
        }) {
            let time = tick(&field);
            let current_or_newer = self.displayed_tick.is_none_or(|previous| time >= previous);
            *completion = match field.presentation_geometry() {
                Ok(image) if image.scale() != scale => 4,
                _ if !current_or_newer => 3,
                Ok(_) => 1,
                Err(PresentationGeometryUnavailable::Pending) => 6,
                Err(_) => 5,
            };
            match field.presentation_geometry() {
                Ok(image) if image.scale() == scale => {
                    self.native_until_recovery = false;
                    if current_or_newer {
                        self.displayed_tick = Some(time);
                        self.enhanced += 1;
                        return FrameChoice::Buffered(field);
                    }
                }
                Err(reason)
                    if current_or_newer && reason != PresentationGeometryUnavailable::Pending =>
                {
                    self.last_native_reason = Some(reason);
                    self.native_until_recovery = true;
                }
                _ => {}
            }
        }
        let native = if self.native_until_recovery {
            self.pending.back()
        } else {
            self.pending.front()
        }
        .expect("the newest field is always in bounds");
        if self.displayed_tick.is_none_or(|time| time < tick(native)) {
            self.displayed_tick = Some(tick(native));
            self.native += 1;
            return FrameChoice::Buffered(native.share_native_field());
        }
        self.held += 1;
        FrameChoice::Hold
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_render::{PresentationGeometry, ViPresentation, ViScanoutRegisters, ViScanoutState};
    fn field(tick: u64) -> PresentedPostViField {
        let mut words = [0; ViScanoutRegisters::WORD_COUNT];
        words[0] = 2;
        words[2] = 3;
        words[9] = 3;
        words[10] = 4;
        let presentation = ViPresentation {
            noise_seed: tick,
            scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
            ..Default::default()
        };
        let mut field = PresentedPostViField::rgba8888(presentation, 3, 2, vec![1; 24]).unwrap();
        field.set_presentation_geometry(Err(PresentationGeometryUnavailable::Pending));
        field
    }
    fn complete(field: &PresentedPostViField) -> PresentedPostViField {
        let mut copy = field.share_native_field();
        copy.set_presentation_geometry(Ok(
            PresentationGeometry::rgba8888(0, 2, 6, 4, vec![1; 96]).unwrap()
        ));
        copy
    }
    fn rejected(
        field: &PresentedPostViField,
        reason: PresentationGeometryUnavailable,
    ) -> PresentedPostViField {
        let mut copy = field.share_native_field();
        copy.set_presentation_geometry(Err(reason));
        copy
    }

    #[test]
    fn worker_rejection_advances_native_until_a_matching_gpu_result_recovers() {
        use PresentationGeometryUnavailable::{GpuRenderFailed, UnsupportedTask};
        let frames: Vec<_> = (0..8).map(|i| field(10 * i)).collect();
        let mut buffer = GeometryPlayback::default();
        let select = |buffer: &mut GeometryPlayback, i: usize, result| {
            buffer.select(Some(&frames[i]), result, 2, 1, CameraAspect::Original, 10)
        };
        assert!(matches!(
            select(&mut buffer, 0, None),
            FrameChoice::Buffered(_)
        ));
        assert!(matches!(
            select(&mut buffer, 1, Some(rejected(&field(0), UnsupportedTask))),
            FrameChoice::Hold
        ));
        assert_eq!(buffer.last_native_reason, None);
        for (i, result) in [
            (2, Some(rejected(&frames[0], GpuRenderFailed))),
            (3, None),
            (4, Some(rejected(&frames[3], GpuRenderFailed))),
        ] {
            assert!(matches!(
                select(&mut buffer, i, result), FrameChoice::Buffered(f)
                    if f.same_native_field(&frames[i]) && f.presentation_geometry().is_err()
            ));
            assert_eq!(buffer.last_native_reason, Some(GpuRenderFailed));
        }
        assert!(matches!(
            select(&mut buffer, 5, Some(complete(&frames[4]))), FrameChoice::Buffered(f)
                if f.same_native_field(&frames[4]) && f.presentation_geometry().is_ok()
        ));
        assert!(matches!(
            select(&mut buffer, 6, Some(complete(&frames[6]))), FrameChoice::Buffered(f)
                if f.same_native_field(&frames[6]) && f.presentation_geometry().is_ok()
        ));
        assert!(matches!(
            select(&mut buffer, 7, Some(rejected(&frames[5], UnsupportedTask))),
            FrameChoice::Hold
        ));
        assert_eq!(buffer.last_native_reason, Some(GpuRenderFailed));
    }
    #[test]
    fn selects_only_the_original_field_and_never_reverses_or_exceeds_two_retraces() {
        let mut buffer = GeometryPlayback::default();
        let frames: Vec<_> = (0..8).map(|i| field(10 * i)).collect();
        let mut select = |i: usize, result| {
            buffer.select(Some(&frames[i]), result, 2, 1, CameraAspect::Original, 10)
        };
        assert!(matches!(select(0, None), FrameChoice::Buffered(_)));
        assert!(matches!(
            select(1, Some(complete(&field(0)))),
            FrameChoice::Hold
        ));
        assert!(
            matches!(select(2,Some(complete(&frames[1]))), FrameChoice::Buffered(f) if f.same_native_field(&frames[1]) && f.presentation_geometry().is_ok())
        );
        assert!(matches!(
            select(3, Some(complete(&frames[0]))),
            FrameChoice::Hold
        ));
        assert!(
            matches!(select(4,None), FrameChoice::Buffered(f) if f.same_native_field(&frames[2]) && f.presentation_geometry().is_err())
        );
        assert!(
            matches!(select(7,Some(complete(&frames[3]))), FrameChoice::Buffered(f) if f.same_native_field(&frames[7]))
        );
    }
    #[test]
    fn trace_completion_codes_name_why_a_completion_did_not_win() {
        let frames: Vec<_> = (0..6).map(|i| field(10 * i)).collect();
        let mut buffer = GeometryPlayback::default();
        let mut code = 0;
        let select = |buffer: &mut GeometryPlayback,
                      i: usize,
                      result: Option<PresentedPostViField>,
                      code: &mut u8| {
            *code = if result.is_some() { 7 } else { 0 };
            buffer.select_traced(
                Some(&frames[i]),
                result,
                2,
                1,
                CameraAspect::Original,
                10,
                code,
            )
        };
        select(&mut buffer, 0, None, &mut code);
        assert_eq!(code, 0);
        select(&mut buffer, 1, Some(complete(&field(0))), &mut code);
        assert_eq!(
            code, 2,
            "a different allocation is never in the pending window"
        );
        assert!(matches!(
            select(&mut buffer, 2, Some(complete(&frames[2])), &mut code),
            FrameChoice::Buffered(_)
        ));
        assert_eq!(code, 1);
        assert!(matches!(
            select(&mut buffer, 3, Some(complete(&frames[1])), &mut code),
            FrameChoice::Hold
        ));
        assert_eq!(code, 3, "older than the displayed enhanced field");
        let mut wrong_scale = frames[3].share_native_field();
        wrong_scale.set_presentation_geometry(Ok(PresentationGeometry::rgba8888(
            0,
            4,
            12,
            8,
            vec![1; 384],
        )
        .unwrap()));
        select(&mut buffer, 4, Some(wrong_scale), &mut code);
        assert_eq!(code, 4);
    }

    #[test]
    fn a_camera_change_or_native_scene_invalidates_a_ready_completion() {
        let mut buffer = GeometryPlayback::default();
        let old = field(10);
        let now = field(20);
        buffer.select(Some(&old), None, 2, 1, CameraAspect::Original, 10);
        assert!(
            matches!(buffer.select(Some(&now),Some(complete(&old)),2,1,CameraAspect::Widescreen,10),FrameChoice::Buffered(f) if f.same_native_field(&now))
        );
        let menu = field(30).share_native_field();
        assert!(matches!(
            buffer.select(
                Some(&menu),
                Some(complete(&now)),
                2,
                1,
                CameraAspect::Widescreen,
                10
            ),
            FrameChoice::Current
        ));
    }
}
