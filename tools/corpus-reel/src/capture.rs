//! Capture sinks: guest PCM, the ffmpeg video pipe, and poster selection.

use fn64_audio::{
    AudioBackend, AudioConfig, AudioError, GuestPcm16, GuestSampleRateHz, HostFrameCount,
};
use fn64_runtime::TvType;
use std::io::Write as _;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};

pub const OUT_WIDTH: usize = 640;
pub const OUT_HEIGHT: usize = 480;
pub const AUDIO_OUT_RATE_HZ: u32 = 32_000;
const DEFAULT_GUEST_RATE_HZ: u32 = 32_000;

struct Segment {
    rate_hz: u32,
    stereo: Vec<i16>,
}

#[derive(Default)]
struct AudioInner {
    rate_hz: u32,
    segments: Vec<Segment>,
}

/// Shared handle onto the PCM the guest delivered to the audio backend.
#[derive(Clone, Default)]
pub struct AudioCapture(Arc<Mutex<AudioInner>>);

struct CaptureBackend(AudioCapture);

impl AudioCapture {
    pub fn backend(&self) -> Box<dyn AudioBackend> {
        Box::new(CaptureBackend(self.clone()))
    }

    pub fn guest_seconds(&self) -> f64 {
        let inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .segments
            .iter()
            .map(|s| (s.stereo.len() / 2) as f64 / f64::from(s.rate_hz))
            .sum()
    }

    /// Interleaved stereo at `AUDIO_OUT_RATE_HZ`, buffers placed back to back in
    /// delivery order, zero padded or truncated to exactly `video_fields`.
    pub fn render(&self, video_fields: u64, tv_type: TvType) -> Vec<i16> {
        let fps = u64::from(tv_type.nominal_field_hz());
        let want_frames = (video_fields * u64::from(AUDIO_OUT_RATE_HZ) / fps) as usize;
        let inner = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<i16> = Vec::with_capacity(want_frames * 2);
        for seg in &inner.segments {
            if out.len() / 2 >= want_frames {
                break;
            }
            let in_frames = seg.stereo.len() / 2;
            if seg.rate_hz == AUDIO_OUT_RATE_HZ {
                out.extend_from_slice(&seg.stereo);
                continue;
            }
            let out_frames = in_frames * AUDIO_OUT_RATE_HZ as usize / seg.rate_hz as usize;
            for i in 0..out_frames {
                let pos = i as f64 * f64::from(seg.rate_hz) / f64::from(AUDIO_OUT_RATE_HZ);
                let i0 = (pos as usize).min(in_frames - 1);
                let i1 = (i0 + 1).min(in_frames - 1);
                let frac = pos - i0 as f64;
                for ch in 0..2 {
                    let a = f64::from(seg.stereo[i0 * 2 + ch]);
                    let b = f64::from(seg.stereo[i1 * 2 + ch]);
                    out.push((a + (b - a) * frac).round() as i16);
                }
            }
        }
        out.resize(want_frames * 2, 0);
        out
    }
}

impl AudioBackend for CaptureBackend {
    fn create(&mut self, cfg: &AudioConfig) -> Result<(), AudioError> {
        let mut inner = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
        inner.rate_hz = cfg.sample_rate_hz.get();
        Ok(())
    }

    fn queue_samples(&mut self, pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
        // Convert (and possibly panic) before taking the lock: the panic hook
        // locks this mutex to render audio on the same thread, so a panic with
        // the guard held would deadlock it.
        let samples = pcm.samples();
        let stereo = match pcm.channels().as_usize() {
            2 => samples.to_vec(),
            1 => samples.iter().flat_map(|&s| [s, s]).collect(),
            n => panic!("corpus-reel captures mono/stereo guest PCM, got {n} channels"),
        };
        let mut inner = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
        let rate_hz = if inner.rate_hz == 0 {
            DEFAULT_GUEST_RATE_HZ
        } else {
            inner.rate_hz
        };
        inner.segments.push(Segment { rate_hz, stereo });
        Ok(())
    }

    fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
        Ok(HostFrameCount::ZERO)
    }

    fn set_frequency(&mut self, sample_rate_hz: GuestSampleRateHz) {
        let mut inner = self.0 .0.lock().unwrap_or_else(|e| e.into_inner());
        inner.rate_hz = sample_rate_hz.get();
    }
}

/// Nearest-neighbour scale of a source RGBA field into the fixed output size.
pub fn scale_to_output(src: &[u8], w: usize, h: usize, dst: &mut Vec<u8>) {
    dst.clear();
    dst.resize(OUT_WIDTH * OUT_HEIGHT * 4, 0);
    if w == 0 || h == 0 {
        return;
    }
    for y in 0..OUT_HEIGHT {
        let sy = y * h / OUT_HEIGHT;
        for x in 0..OUT_WIDTH {
            let sx = x * w / OUT_WIDTH;
            let s = (sy * w + sx) * 4;
            let d = (y * OUT_WIDTH + x) * 4;
            dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
}

pub fn is_uniform_rgba(rgba: &[u8]) -> bool {
    match rgba.get(..4) {
        None => true,
        Some(first) => rgba.as_chunks::<4>().0.iter().all(|px| px == first),
    }
}

/// At least 1% of pixels have a channel at or above 16/255.
pub fn is_non_black(rgba: &[u8]) -> bool {
    if rgba.len() < 4 {
        return false;
    }
    let lit = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[0].max(px[1]).max(px[2]) >= 16)
        .count();
    lit * 100 >= rgba.len() / 4
}

pub struct VideoSink {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl VideoSink {
    pub fn spawn(ffmpeg: &Path, silent_out: &Path, tv_type: TvType) -> std::io::Result<Self> {
        let mut child = Command::new(ffmpeg)
            .args(["-y", "-hide_banner", "-loglevel", "error"])
            .args(["-f", "rawvideo", "-pix_fmt", "rgba"])
            .args(["-s:v", &format!("{OUT_WIDTH}x{OUT_HEIGHT}")])
            .args(["-framerate", &tv_type.nominal_field_hz().to_string(), "-i", "pipe:0", "-an"])
            .args(["-fflags", "+bitexact", "-flags:v", "+bitexact", "-map_metadata", "-1"])
            .args(["-c:v", "libx264", "-preset", "fast", "-crf", "22"])
            .args(["-pix_fmt", "yuv420p", "-threads", "1"])
            .args(["-x264-params", "threads=1:deterministic=1"])
            .args(["-movflags", "+faststart", "-f", "mp4"])
            .arg(silent_out)
            .stdin(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take();
        Ok(Self { child, stdin })
    }

    pub fn write_frame(&mut self, rgba: &[u8]) -> std::io::Result<()> {
        self.stdin
            .as_mut()
            .expect("video sink already finished")
            .write_all(rgba)
    }

    pub fn finish(mut self) -> std::io::Result<()> {
        drop(self.stdin.take());
        let status = self.child.wait()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("ffmpeg video encode exited {status}")))
        }
    }
}

pub fn mux_audio(
    ffmpeg: &Path,
    silent: &Path,
    pcm: &Path,
    seconds: f64,
    out: &Path,
) -> std::io::Result<()> {
    let status = Command::new(ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .arg("-i")
        .arg(silent)
        .args(["-f", "s16le", "-ar", &AUDIO_OUT_RATE_HZ.to_string(), "-ac", "2", "-i"])
        .arg(pcm)
        .args(["-map", "0:v:0", "-map", "1:a:0", "-c:v", "copy"])
        .args(["-c:a", "aac", "-b:a", "128k", "-threads", "1"])
        .args(["-t", &format!("{seconds:.6}")])
        .args(["-fflags", "+bitexact", "-flags:a", "+bitexact", "-map_metadata", "-1"])
        .args(["-movflags", "+faststart"])
        .arg(out)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("ffmpeg mux exited {status}")))
    }
}

pub fn write_png(ffmpeg: &Path, rgba: &[u8], out: &Path) -> std::io::Result<()> {
    let mut child = Command::new(ffmpeg)
        .args(["-y", "-hide_banner", "-loglevel", "error"])
        .args(["-f", "rawvideo", "-pix_fmt", "rgba"])
        .args(["-s:v", &format!("{OUT_WIDTH}x{OUT_HEIGHT}"), "-i", "pipe:0"])
        .args(["-frames:v", "1", "-map_metadata", "-1"])
        .args(["-fflags", "+bitexact", "-flags:v", "+bitexact"])
        .arg(out)
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().expect("piped stdin").write_all(rgba)?;
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("ffmpeg png exited {status}")))
    }
}

/// Which captured field represents the ROM on its poster.
pub struct PosterPick {
    pub field: u64,
    pub reason: &'static str,
    pub rgba: Vec<u8>,
}

/// Last non-black field at or before the cutoff, else the last non-black field
/// after it, else the last field captured.
#[derive(Default)]
pub struct PosterTracker {
    early: Option<(u64, Vec<u8>)>,
    late: Option<(u64, Vec<u8>)>,
    last: Option<(u64, Vec<u8>)>,
}

fn store(slot: &mut Option<(u64, Vec<u8>)>, field: u64, rgba: &[u8]) {
    match slot {
        Some((f, buf)) => {
            *f = field;
            buf.clear();
            buf.extend_from_slice(rgba);
        }
        None => *slot = Some((field, rgba.to_vec())),
    }
}

impl PosterTracker {
    pub fn observe(&mut self, field: u64, rgba: &[u8], non_black: bool, cutoff_field: u64) {
        store(&mut self.last, field, rgba);
        if non_black {
            if field <= cutoff_field {
                store(&mut self.early, field, rgba);
            } else {
                store(&mut self.late, field, rgba);
            }
        }
    }

    pub fn pick(self) -> Option<PosterPick> {
        if let Some((field, rgba)) = self.early {
            return Some(PosterPick { field, reason: "last_non_black_by_cutoff", rgba });
        }
        if let Some((field, rgba)) = self.late {
            return Some(PosterPick { field, reason: "last_non_black_after_cutoff", rgba });
        }
        self.last
            .map(|(field, rgba)| PosterPick { field, reason: "last_captured", rgba })
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_black_requires_one_percent_lit_pixels() {
        let mut px = vec![0u8; 400 * 4];
        assert!(!is_non_black(&px));
        px[0] = 200;
        px[4 * 3] = 200;
        assert!(!is_non_black(&px));
        for i in 0..4 {
            px[i * 4 + 1] = 100;
        }
        assert!(is_non_black(&px));
    }

    #[test]
    fn empty_and_tiny_fields_are_not_non_black() {
        assert!(!is_non_black(&[]));
        assert!(!is_non_black(&[255, 255, 255]));
    }

    #[test]
    fn pal_capture_keeps_one_second_of_stereo_for_fifty_fields() {
        let cap = AudioCapture::default();
        assert_eq!(cap.render(50, TvType::Pal).len(), AUDIO_OUT_RATE_HZ as usize * 2);
    }

    #[test]
    fn mono_pcm_is_duplicated_to_stereo_and_rate_change_applies() {
        let cap = AudioCapture::default();
        let mut b = cap.backend();
        b.create(&AudioConfig::new(32_000, 2)).unwrap();
        b.set_frequency(GuestSampleRateHz::new(32_000));
        b.queue_samples(GuestPcm16::new(&[7, 9], fn64_audio::ChannelCount::MONO)).unwrap();
        let out = cap.render(1, TvType::Ntsc);
        assert_eq!(&out[..4], &[7, 7, 9, 9]);
    }

    #[test]
    fn scale_with_zero_dimensions_yields_black() {
        let mut dst = Vec::new();
        scale_to_output(&[], 0, 0, &mut dst);
        assert_eq!(dst.len(), OUT_WIDTH * OUT_HEIGHT * 4);
        assert!(dst.iter().all(|&b| b == 0));
    }

    #[test]
    fn poster_prefers_early_then_late_then_last() {
        let cutoff = 600;
        let mut t = PosterTracker::default();
        t.observe(10, &[1; 4], false, cutoff);
        t.observe(20, &[2; 4], false, cutoff);
        assert_eq!(t.pick().unwrap().reason, "last_captured");

        let mut t = PosterTracker::default();
        t.observe(700, &[3; 4], true, cutoff);
        t.observe(800, &[4; 4], false, cutoff);
        let p = t.pick().unwrap();
        assert_eq!((p.field, p.reason), (700, "last_non_black_after_cutoff"));

        let mut t = PosterTracker::default();
        t.observe(100, &[5; 4], true, cutoff);
        t.observe(600, &[6; 4], true, cutoff);
        t.observe(900, &[7; 4], true, cutoff);
        let p = t.pick().unwrap();
        assert_eq!((p.field, p.reason), (600, "last_non_black_by_cutoff"));
    }

    #[test]
    fn audio_render_is_exactly_the_video_length() {
        let cap = AudioCapture::default();
        let mut b = cap.backend();
        b.create(&AudioConfig::new(16_000, 2)).unwrap();
        let pcm = vec![1000i16; 16_000 * 2];
        b.queue_samples(GuestPcm16::new(&pcm, fn64_audio::ChannelCount::STEREO))
            .unwrap();
        let out = cap.render(120, TvType::Ntsc);
        assert_eq!(out.len(), 64_000 * 2);
        assert!(out[..60_000].iter().all(|&s| s == 1000));
        assert!(out[out.len() - 100..].iter().all(|&s| s == 0));
    }
}
