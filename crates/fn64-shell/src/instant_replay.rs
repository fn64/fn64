//! Host-only capture from submitted presentation textures and the final stereo mix.
//! Wall time drives both tracks. Missing pictures hold and missing PCM becomes silence.
use std::{
    collections::VecDeque,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use crate::{video_config::VideoConfig, zoom_fill::FramePresenter};
use fn64_audio::{AudioPresentationControls, HostSampleRateHz, OutputTap};

pub const SETTING: fn64_ui::SettingDecl = fn64_ui::SettingDecl {
    key: "instant-replay",
    label: "Instant replay",
    description: "Keep up to 30 seconds of presentation video and audio.",
    scope: fn64_ui::SettingScope::Presentation,
    requires_restart: false,
    kind: fn64_ui::SettingKind::Bool,
    default: fn64_ui::SettingDefault::Bool(false),
};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;
const FPS: usize = 15;
const FRAMES: usize = FPS * 30;
const RGB: usize = WIDTH as usize * HEIGHT as usize * 3;
const RATE: usize = 48_000;
const SAMPLES: usize = RATE * 30;
const QUEUE: usize = 128;
const CHUNK: usize = 512;
type Stereo = [i16; 2];
type Toast = Result<String, String>;

fn ticks(duration: Duration, rate: usize) -> usize {
    (duration.as_nanos() * rate as u128 / 1_000_000_000) as usize
}

// Keep PCM inline so the realtime callback never allocates or frees a packet.
#[allow(clippy::large_enum_variant)]
enum Event {
    Audio {
        at: Instant,
        rate: usize,
        len: usize,
        pcm: [Stereo; CHUNK],
    },
    Frame {
        at: Instant,
        buffer: wgpu::Buffer,
    },
    Save(Instant),
    Stop,
}

#[derive(Debug)]
struct Tap(SyncSender<Event>);

impl OutputTap for Tap {
    fn submit(&mut self, at: Instant, rate: HostSampleRateHz, stereo: &[f32]) {
        let rate = rate.get() as usize;
        for (index, chunk) in stereo.chunks(CHUNK * 2).enumerate() {
            let mut pcm = [[0; 2]; CHUNK];
            for (dst, src) in pcm.iter_mut().flatten().zip(chunk) {
                *dst = (src * 32768.0) as i16;
            }
            let offset = Duration::from_secs_f64((index * CHUNK) as f64 / rate as f64);
            if self
                .0
                .try_send(Event::Audio {
                    at: at + offset,
                    rate,
                    len: chunk.len() / 2,
                    pcm,
                })
                .is_err()
            {
                break;
            }
        }
    }
}

struct Ring {
    epoch: Instant,
    frames: VecDeque<(usize, Arc<[u8]>)>,
    audio: Vec<Stereo>,
    cursor: usize,
}

impl Ring {
    fn new(epoch: Instant) -> Self {
        Self {
            epoch,
            frames: VecDeque::with_capacity(FRAMES),
            audio: vec![[0; 2]; SAMPLES],
            cursor: 0,
        }
    }

    fn picture(&mut self, at: Instant, rgb: Arc<[u8]>) {
        let tick = ticks(at.duration_since(self.epoch), FPS);
        while self
            .frames
            .front()
            .is_some_and(|(old, _)| old + FRAMES <= tick)
        {
            self.frames.pop_front();
        }
        if self.frames.back().is_none_or(|(last, _)| *last < tick) {
            self.frames.push_back((tick, rgb));
        }
    }

    fn samples(&mut self, at: Instant, rate: usize, pcm: &[Stereo]) {
        let start = ticks(at.duration_since(self.epoch), RATE);
        // Absorb small callback scheduling jitter without cutting the waveform.
        if start.abs_diff(self.cursor) > RATE / 250 {
            for i in self.cursor.max(start.saturating_sub(SAMPLES))..start {
                self.audio[i % SAMPLES] = [0; 2];
            }
            self.cursor = start;
        }
        let count = (pcm.len() * RATE).div_ceil(rate);
        for i in 0..count {
            self.audio[self.cursor % SAMPLES] = pcm[i * rate / RATE];
            self.cursor += 1;
        }
    }

    fn clip(&self, at: Instant) -> Result<Clip, String> {
        let end = ticks(at.duration_since(self.epoch), FPS)
            .max(self.frames.back().map_or(0, |(tick, _)| tick + 1));
        let start = end.saturating_sub(FRAMES);
        let mut pictures = self
            .frames
            .iter()
            .filter(|(tick, _)| *tick >= start)
            .peekable();
        let Some((first, initial)) = pictures.next() else {
            return Err("No recent replay frames yet".into());
        };
        let mut frame = initial;
        let first = *first;
        let mut video = Vec::with_capacity(end - first);
        for tick in first..end {
            while let Some((_, next)) = pictures.next_if(|(time, _)| *time <= tick) {
                frame = next;
            }
            video.push(Arc::clone(frame));
        }
        let audio = (first * (RATE / FPS)..end * (RATE / FPS))
            .map(|i| {
                if i < self.cursor && self.cursor - i <= SAMPLES {
                    self.audio[i % SAMPLES]
                } else {
                    [0; 2]
                }
            })
            .collect();
        Ok(Clip { video, audio })
    }
}

struct Clip {
    video: Vec<Arc<[u8]>>,
    audio: Vec<Stereo>,
}

// Across toggles, at most one export may retain a snapshot alongside the live ring.
static EXPORTING: AtomicBool = AtomicBool::new(false);
struct ExportPermit;
impl Drop for ExportPermit {
    fn drop(&mut self) {
        EXPORTING.store(false, Ordering::Release);
    }
}

fn save(ring: &Ring, at: Instant, dir: &Path, notices: &SyncSender<Toast>) -> Result<(), String> {
    if EXPORTING.swap(true, Ordering::AcqRel) {
        return Err("A replay is already saving".into());
    }
    let permit = ExportPermit;
    let clip = ring.clip(at)?;
    let dir = dir.to_owned();
    let notices = notices.clone();
    thread::Builder::new()
        .name("clip-export".into())
        .spawn(move || {
            let _permit = permit;
            let result = clip.export(&dir, Path::new("ffmpeg"));
            drop(clip);
            let _ = notices.try_send(result);
        })
        .map_err(|e| format!("Cannot start replay export: {e}"))?;
    Ok(())
}

impl Clip {
    fn export(&self, dir: &Path, encoder: &Path) -> Toast {
        self.encode(dir, encoder)
            .map(|path| {
                eprintln!("[fn64-shell] replay saved: {}", path.display());
                format!("Saved {}s replay clip", self.video.len().div_ceil(FPS))
            })
            .map_err(|e| format!("Replay export failed: {e}"))
    }

    fn encode(&self, dir: &Path, encoder: &Path) -> io::Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        let temp = tempfile::tempdir_in(dir)?;
        let video = temp.path().join("video.rgb");
        let audio = temp.path().join("audio.pcm");
        let mp4 = temp.path().join("clip.mp4");
        let mut file = std::fs::File::create(&video)?;
        for frame in &self.video {
            file.write_all(frame)?;
        }
        drop(file);
        let mut file = io::BufWriter::new(std::fs::File::create(&audio)?);
        for sample in self.audio.iter().flatten() {
            file.write_all(&sample.to_le_bytes())?;
        }
        file.flush()?;
        drop(file);
        let mut child = Command::new(encoder)
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "-s",
            ])
            .arg(format!("{WIDTH}x{HEIGHT}"))
            .arg("-framerate")
            .arg(FPS.to_string())
            .arg("-i")
            .arg(video)
            .args(["-f", "s16le", "-ar"])
            .arg(RATE.to_string())
            .args(["-ac", "2", "-i"])
            .arg(audio)
            .args([
                "-c:v",
                "libx264",
                "-threads",
                "2",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart",
            ])
            .arg(&mp4)
            .stdin(Stdio::null())
            .spawn()
            .map_err(|e| io::Error::other(format!("cannot run ffmpeg: {e}")))?;
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    return Err(io::Error::other(
                        "ffmpeg failed; check H.264 and AAC encoders",
                    ));
                }
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::other("ffmpeg timed out"));
            }
            thread::sleep(Duration::from_millis(25));
        }
        let path = dir.join(format!(
            "replay-{}-{}.mp4",
            crate::screenshot::now_unix_millis(),
            std::process::id()
        ));
        std::fs::rename(mp4, &path)?;
        Ok(path)
    }
}

pub struct Replay {
    events: SyncSender<Event>,
    notices: Receiver<Toast>,
    controls: Option<AudioPresentationControls>,
    stopped: Arc<AtomicBool>,
    pending: Arc<AtomicBool>,
    epoch: Instant,
    next: usize,
}

impl Drop for Replay {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.events.try_send(Event::Stop);
        if let Some(controls) = &self.controls {
            controls.set_output_tap(None);
        }
        // Detached workers own only bounded host data. Never join a GPU or encoder on exit.
    }
}

impl Replay {
    pub fn start(
        enabled: bool,
        dir: &Path,
        controls: Option<&AudioPresentationControls>,
    ) -> Result<Option<Self>, String> {
        if !enabled {
            return Ok(None);
        }
        let (events, rx) = sync_channel(QUEUE);
        let (tx, notices) = sync_channel(4);
        let epoch = Instant::now();
        let stopped = Arc::new(AtomicBool::new(false));
        let pending = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let busy = pending.clone();
        let dir = dir.to_owned();
        thread::Builder::new()
            .name("clip-buffer".into())
            .spawn(move || {
                // A fast off/on can start this worker before its predecessor drops the ring.
                static OWNER: std::sync::Mutex<()> = std::sync::Mutex::new(());
                let _owner = OWNER.lock().unwrap_or_else(|e| e.into_inner());
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let mut ring = Ring::new(epoch);
                while let Ok(event) = rx.recv() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    match event {
                        Event::Stop => break,
                        Event::Audio { at, rate, len, pcm } => ring.samples(at, rate, &pcm[..len]),
                        Event::Frame { at, buffer } => {
                            match buffer.slice(..).get_mapped_range() {
                                Ok(bytes) => {
                                    let mut rgb = Vec::with_capacity(RGB);
                                    for pixel in bytes.as_chunks::<4>().0 {
                                        rgb.extend_from_slice(&pixel[..3]);
                                    }
                                    ring.picture(at, rgb.into());
                                }
                                Err(_) => {
                                    let _ = tx.try_send(Err("Replay readback failed".into()));
                                }
                            }
                            buffer.unmap();
                            busy.store(false, Ordering::Release);
                        }
                        Event::Save(at) => {
                            if let Err(e) = save(&ring, at, &dir, &tx) {
                                let _ = tx.try_send(Err(e));
                            }
                        }
                    }
                }
            })
            .map_err(|e| format!("Cannot start replay: {e}"))?;
        if let Some(audio) = controls {
            audio.set_output_tap(Some(Box::new(Tap(events.clone()))));
        }
        Ok(Some(Self {
            events,
            notices,
            controls: controls.cloned(),
            stopped,
            pending,
            epoch,
            next: 0,
        }))
    }

    pub fn notice(&self) -> Option<Toast> {
        self.notices.try_recv().ok()
    }
    pub fn request(&self) -> Result<(), String> {
        self.events
            .try_send(Event::Save(Instant::now()))
            .map_err(|_| "Replay busy; try again".into())
    }

    pub fn capture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        renderer: &mut FramePresenter,
        video: &VideoConfig,
        at: Instant,
    ) {
        let tick = ticks(at.duration_since(self.epoch), FPS);
        if tick < self.next || self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        self.next = tick + 1;
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Replay"),
            size: wgpu::Extent3d {
                width: WIDTH,
                height: HEIGHT,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Replay readback"),
            size: u64::from(WIDTH * HEIGHT * 4),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        renderer.encode_replay(&mut encoder, &target, video);
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(WIDTH * 4),
                    rows_per_image: Some(HEIGHT),
                },
            },
            target.size(),
        );
        queue.submit([encoder.finish()]);
        let events = self.events.clone();
        let pending = self.pending.clone();
        buffer
            .clone()
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                if result.is_err() || events.try_send(Event::Frame { at, buffer }).is_err() {
                    pending.store(false, Ordering::Release);
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_has_no_capture_state_or_files() {
        let video = VideoConfig::default();
        assert!(!video.replay_enabled());
        assert_eq!(SETTING.scope, fn64_ui::SettingScope::Presentation);
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("absent");
        assert!(Replay::start(false, &dir, None).unwrap().is_none());
        assert!(!dir.exists());
    }

    #[test]
    fn evicts_by_wall_time_and_caps_both_tracks_even_during_export() {
        let epoch = Instant::now();
        let mut ring = Ring::new(epoch);
        let rgb: Arc<[u8]> = vec![42; RGB].into();
        for i in 0..2 * FRAMES {
            let at = epoch + Duration::from_nanos((i as u64 * 1_000_000_000).div_ceil(FPS as u64));
            ring.picture(at, rgb.clone());
            ring.picture(at, rgb.clone());
            assert!(ring.frames.len() <= FRAMES);
        }
        assert_eq!(ring.frames.len(), FRAMES);
        assert_eq!(ring.frames[0].0, FRAMES);
        ring.samples(epoch, RATE, &[[2, 3]]);
        ring.samples(epoch + Duration::from_secs(30), RATE, &[[4, 5]]);
        let clip = ring.clip(epoch + Duration::from_secs(60)).unwrap();
        assert_eq!(clip.video.len(), FRAMES);
        assert_eq!(clip.audio.len(), SAMPLES);
        assert_eq!(clip.audio[0], [4, 5]);
        assert_eq!(clip.audio[1], [0; 2]);
        assert!(ring.clip(epoch + Duration::from_secs(91)).is_err());
        let tracks = FRAMES * RGB + SAMPLES * size_of::<Stereo>();
        let staging = QUEUE * size_of::<Event>() + 2 * RGB + (WIDTH * HEIGHT * 8) as usize;
        assert!(2 * tracks + staging < 256 * 1024 * 1024);
    }

    #[test]
    fn full_queue_drops_without_waiting_or_replacing_audio() {
        let (tx, rx) = sync_channel(1);
        let mut tap = Tap(tx);
        let at = Instant::now();
        let rate = HostSampleRateHz::new(32_000);
        tap.submit(at, rate, &[0.5, -0.5]);
        tap.submit(at, rate, &[1.0, 1.0]);
        let Event::Audio { pcm, len, rate, .. } = rx.try_recv().unwrap() else {
            panic!("expected PCM")
        };
        assert_eq!(pcm[0], [16384, -16384]);
        assert_eq!((rate, len), (32_000, 1));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn drop_does_not_wait_for_an_outstanding_producer() {
        let replay = Replay::start(true, Path::new("."), None).unwrap().unwrap();
        let producer = replay.events.clone();
        let start = Instant::now();
        drop(replay);
        assert!(start.elapsed() < Duration::from_millis(250));
        drop(producer);
    }

    fn fixture() -> Clip {
        let epoch = Instant::now();
        let mut ring = Ring::new(epoch);
        ring.picture(epoch, vec![50; RGB].into());
        ring.picture(epoch + Duration::from_secs(15), vec![200; RGB].into());
        ring.samples(epoch, 32_000, &[[1024, -1024]; 320]);
        let clip = ring.clip(epoch + Duration::from_secs(30)).unwrap();
        assert_eq!(clip.audio[479], [1024, -1024]);
        assert_eq!(clip.audio[480], [0, 0]);
        assert_eq!(clip.video[224][0], 50);
        assert_eq!(clip.video[225][0], 200);
        clip
    }

    #[test]
    fn missing_encoder_returns_error_toast_and_leaves_no_partial_file() {
        let temp = tempfile::tempdir().unwrap();
        let mut clip = fixture();
        clip.video.truncate(1);
        clip.audio.truncate(RATE / FPS);
        let error = clip
            .export(temp.path(), &temp.path().join("missing"))
            .unwrap_err();
        assert!(error.contains("cannot run ffmpeg"));
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[test]
    #[ignore = "requires a host graphics adapter and ffmpeg"]
    fn submitted_texture_reaches_background_export() {
        use crate::present::pollster_block_on;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster_block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) =
            pollster_block_on(adapter.request_device(&Default::default())).unwrap();
        let source = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            source.as_image_copy(),
            &[255, 0, 0, 255].repeat(4),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(2),
            },
            source.size(),
        );
        let mut renderer = FramePresenter::from_texture(&device, &queue, &source, source.format());
        let temp = tempfile::tempdir().unwrap();
        let mut replay = Replay::start(true, temp.path(), None).unwrap().unwrap();
        replay.capture(
            &device,
            &queue,
            &mut renderer,
            &VideoConfig::default(),
            Instant::now(),
        );
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(5)),
            })
            .unwrap();
        replay.request().unwrap();
        replay
            .notices
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        let file = std::fs::read_dir(temp.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let decoded = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(file)
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        assert_eq!(decoded.stdout.len(), RGB);
        assert!(decoded
            .stdout
            .as_chunks::<3>()
            .0
            .iter()
            .all(|p| p[0] > 245 && p[1] < 10 && p[2] < 10));
    }

    #[test]
    fn real_faststart_mp4_with_stereo_audio() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let message = fixture().export(temp.path(), Path::new("ffmpeg")).unwrap();
        assert_eq!(message, "Saved 30s replay clip");
        let mut entries = std::fs::read_dir(temp.path()).unwrap();
        let path = entries.next().unwrap().unwrap().path();
        assert!(entries.next().is_none());
        let data = std::fs::read(&path).unwrap();
        let atom = |name: &[u8]| data.windows(4).position(|v| v == name).unwrap();
        assert!(atom(b"moov") < atom(b"mdat"));
        let probe = Command::new("ffprobe").args(["-v","error","-show_entries","stream=codec_name,pix_fmt,channels,sample_rate,width,height,nb_frames:format=duration","-of","default=nw=1"]).arg(&path).output().unwrap();
        assert!(probe.status.success());
        let info = String::from_utf8(probe.stdout).unwrap();
        eprintln!("moov={} mdat={}\n{info}", atom(b"moov"), atom(b"mdat"));
        for field in [
            "codec_name=h264",
            "pix_fmt=yuv420p",
            "width=320",
            "height=240",
            "nb_frames=450",
            "codec_name=aac",
            "sample_rate=48000",
            "channels=2",
            "duration=30.000000",
        ] {
            assert!(info.lines().any(|s| s == field), "{info}");
        }
    }
}
