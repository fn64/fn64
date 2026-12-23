//! 160x120 thumbnail downscaling, rate-limited live drawer preview sampling,
//! and timestamp/play-time formatting for save-state cards.

use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub use fn64_ui::couch::{THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH};

pub const THUMBNAIL_RGBA_LEN: usize =
    (THUMBNAIL_WIDTH as usize) * (THUMBNAIL_HEIGHT as usize) * 4;

/// Maximum refresh cadence for the drawer's live "now" preview (2 Hz).
pub const LIVE_PREVIEW_MIN_INTERVAL: Duration = Duration::from_millis(500);

static NEXT_THUMBNAIL_ID: AtomicU64 = AtomicU64::new(1);

/// Owned 160x120 RGBA8888 thumbnail shared cheaply between the board and UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thumbnail {
    id: u64,
    width: u32,
    height: u32,
    rgba: Arc<[u8]>,
}

impl Thumbnail {
    /// Wrap a tightly packed 160x120 RGBA8888 buffer.
    pub fn from_rgba(rgba: Vec<u8>) -> Option<Self> {
        if rgba.len() != THUMBNAIL_RGBA_LEN {
            return None;
        }
        Some(Self {
            id: NEXT_THUMBNAIL_ID.fetch_add(1, Ordering::Relaxed),
            width: THUMBNAIL_WIDTH,
            height: THUMBNAIL_HEIGHT,
            rgba: Arc::from(rgba),
        })
    }

    /// Downscale an RGBA8888 frame to 160x120 using a box filter.
    pub fn downscale_from(rgba: &[u8], width: u32, height: u32) -> Option<Self> {
        let scaled = downscale_rgba_box(rgba, width, height, THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT)?;
        Self::from_rgba(scaled)
    }

    #[cfg(test)]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[cfg(test)]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[cfg(test)]
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    pub fn as_ui(&self) -> fn64_ui::couch::ThumbnailImage<'_> {
        fn64_ui::couch::ThumbnailImage {
            id: self.id,
            width: self.width,
            height: self.height,
            rgba: &self.rgba,
        }
    }

    #[cfg(fn64_runtime_rom)]
    pub fn to_slot_thumbnail(&self) -> fn64_session::save_states::SlotThumbnail {
        fn64_session::save_states::SlotThumbnail::new(self.width, self.height, self.rgba.to_vec())
            .expect("Thumbnail always validates 160x120 RGBA8888")
    }

    #[cfg(fn64_runtime_rom)]
    pub fn from_slot_thumbnail(slot: &fn64_session::save_states::SlotThumbnail) -> Self {
        Self::from_rgba(slot.rgba().to_vec())
            .expect("SlotThumbnail always validates 160x120 RGBA8888")
    }
}

/// Downscale tightly packed RGBA8888 pixels to `dst_w` x `dst_h` with a box
/// filter. Returns `None` if any dimension is zero or `src.len()` does not
/// match `src_w * src_h * 4`.
pub fn downscale_rgba_box(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Option<Vec<u8>> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return None;
    }
    let expected = (src_w as usize).checked_mul(src_h as usize)?.checked_mul(4)?;
    if src.len() != expected {
        return None;
    }
    let dst_len = (dst_w as usize).checked_mul(dst_h as usize)?.checked_mul(4)?;
    let mut dst = vec![0u8; dst_len];
    let sw = src_w as u64;
    let sh = src_h as u64;
    let dw = dst_w as u64;
    let dh = dst_h as u64;

    for dy in 0..dh {
        let y0 = ((dy * sh) / dh) as usize;
        let y1 = ((((dy + 1) * sh) / dh) as usize).max(y0 + 1).min(src_h as usize);
        for dx in 0..dw {
            let x0 = ((dx * sw) / dw) as usize;
            let x1 = ((((dx + 1) * sw) / dw) as usize).max(x0 + 1).min(src_w as usize);
            let mut r = 0u64;
            let mut g = 0u64;
            let mut b = 0u64;
            let mut a = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                let row = sy * (src_w as usize);
                for sx in x0..x1 {
                    let idx = (row + sx) * 4;
                    r += u64::from(src[idx]);
                    g += u64::from(src[idx + 1]);
                    b += u64::from(src[idx + 2]);
                    a += u64::from(src[idx + 3]);
                    count += 1;
                }
            }
            let half = count / 2;
            let out_idx = ((dy as usize) * (dst_w as usize) + (dx as usize)) * 4;
            dst[out_idx] = ((r + half) / count) as u8;
            dst[out_idx + 1] = ((g + half) / count) as u8;
            dst[out_idx + 2] = ((b + half) / count) as u8;
            dst[out_idx + 3] = ((a + half) / count) as u8;
        }
    }
    Some(dst)
}

/// Rate-limited sampler for the Couch Drawer's live "now" preview.
///
/// Guarantees zero frame readback or downscaling work while `active` is false
/// (e.g. drawer closed) and caps refreshes to at most 2 Hz while open.
#[derive(Debug)]
pub struct PreviewSampler {
    min_interval: Duration,
    last_sampled_at: Option<Instant>,
    last_seq: Option<u64>,
    current: Option<Thumbnail>,
    sample_count: u64,
}

impl Default for PreviewSampler {
    fn default() -> Self {
        Self::new(LIVE_PREVIEW_MIN_INTERVAL)
    }
}

impl PreviewSampler {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_sampled_at: None,
            last_seq: None,
            current: None,
            sample_count: 0,
        }
    }

    /// Sample the staged frame if and only if `active` is true, `frame_seq` is
    /// newer than the last sampled frame, and at least `min_interval` has
    /// elapsed since the previous sample.
    pub fn maybe_sample<'a>(
        &mut self,
        active: bool,
        now: Instant,
        frame_seq: u64,
        capture: impl FnOnce() -> Option<(u32, u32, Cow<'a, [u8]>)>,
    ) -> bool {
        if !active {
            return false;
        }
        if self.last_seq == Some(frame_seq) {
            return false;
        }
        if self
            .last_sampled_at
            .is_some_and(|last| now.saturating_duration_since(last) < self.min_interval)
        {
            return false;
        }
        let Some((width, height, rgba)) = capture() else {
            return false;
        };
        let Some(thumb) = Thumbnail::downscale_from(&rgba, width, height) else {
            return false;
        };
        self.current = Some(thumb);
        self.last_sampled_at = Some(now);
        self.last_seq = Some(frame_seq);
        self.sample_count += 1;
        true
    }

    pub fn current(&self) -> Option<&Thumbnail> {
        self.current.as_ref()
    }

    #[cfg(test)]
    pub const fn sample_count(&self) -> u64 {
        self.sample_count
    }
}

/// Format an absolute timestamp for hover tooltips (`YYYY-MM-DD HH:MM:SS UTC`).
pub fn format_absolute_utc(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();
    let days = secs / 86_400;
    let secs_of_day = secs % 86_400;
    let h = secs_of_day / 3600;
    let mi = (secs_of_day % 3600) / 60;
    let s = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (public domain).
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02} UTC")
}

/// Compact human-readable guest play time.
pub fn format_play_time(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_filter_downscales_320x240_to_160x120() {
        // 2x2 blocks alternating (20, 40, 60, 255) and (60, 80, 100, 255)
        // horizontally must average to (40, 60, 80, 255).
        let mut src = vec![0u8; 320 * 240 * 4];
        for y in 0..240 {
            for x in 0..320 {
                let idx = (y * 320 + x) * 4;
                if x % 2 == 0 {
                    src[idx..idx + 4].copy_from_slice(&[20, 40, 60, 255]);
                } else {
                    src[idx..idx + 4].copy_from_slice(&[60, 80, 100, 255]);
                }
            }
        }
        let thumb = Thumbnail::downscale_from(&src, 320, 240).expect("downscale");
        assert_eq!((thumb.width(), thumb.height()), (160, 120));
        assert_eq!(thumb.rgba().len(), THUMBNAIL_RGBA_LEN);
        for px in thumb.rgba().chunks_exact(4) {
            assert_eq!(px, [40, 60, 80, 255]);
        }
        assert!(downscale_rgba_box(&src, 0, 240, 160, 120).is_none());
        assert!(downscale_rgba_box(&src[..10], 320, 240, 160, 120).is_none());
    }

    #[test]
    fn closed_drawer_performs_zero_thumbnail_work() {
        let mut sampler = PreviewSampler::default();
        let start = Instant::now();
        let mut capture_calls = 0u64;
        for seq in 1..=120u64 {
            let t = start + Duration::from_millis(seq * 16);
            let sampled = sampler.maybe_sample(false, t, seq, || {
                capture_calls += 1;
                Some((4, 4, Cow::Owned(vec![0xff; 4 * 4 * 4])))
            });
            assert!(!sampled);
        }
        assert_eq!(capture_calls, 0);
        assert_eq!(sampler.sample_count(), 0);
        assert!(sampler.current().is_none());
    }

    #[test]
    fn open_drawer_caps_preview_refresh_to_at_most_2_hz() {
        let mut sampler = PreviewSampler::default();
        let start = Instant::now();
        let frame = vec![0x80; 4 * 4 * 4];

        // 120 frames at 60 Hz (~1.98s) must sample at most 4 times (t=0, 0.5, 1.0, 1.5s).
        for seq in 0..120u64 {
            let t = start + Duration::from_millis(seq * 16);
            sampler.maybe_sample(true, t, seq + 1, || Some((4, 4, Cow::Borrowed(&frame))));
        }
        assert_eq!(sampler.sample_count(), 4);
        assert!(sampler.current().is_some());

        // After the 500ms window, frame 120 (newer than the last sampled frame)
        // samples once, and repeating frame 120 again does not resample.
        let later = start + Duration::from_secs(5);
        assert!(sampler.maybe_sample(true, later, 120, || Some((4, 4, Cow::Borrowed(&frame)))));
        assert_eq!(sampler.sample_count(), 5);
        assert!(!sampler.maybe_sample(true, later + Duration::from_secs(5), 120, || {
            panic!("unchanged frame must not trigger capture")
        }));
        assert_eq!(sampler.sample_count(), 5);
    }

    #[test]
    fn formats_absolute_timestamps_and_play_times() {
        assert_eq!(format_absolute_utc(UNIX_EPOCH), "1970-01-01 00:00:00 UTC");
        // 2024-02-29 12:34:56 UTC (leap day)
        let leap = UNIX_EPOCH + Duration::from_secs(1_709_210_096);
        assert_eq!(format_absolute_utc(leap), "2024-02-29 12:34:56 UTC");

        assert_eq!(format_play_time(0), "0s");
        assert_eq!(format_play_time(42), "42s");
        assert_eq!(format_play_time(65), "1m 05s");
        assert_eq!(format_play_time(3_600), "1h 00m");
        assert_eq!(format_play_time(5_025), "1h 23m");
    }
}
