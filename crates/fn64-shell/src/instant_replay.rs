//! Host-only capture from submitted presentation textures and the final stereo mix.
//! Wall time drives both tracks. Missing pictures hold and missing PCM becomes silence.
mod timeline;

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use timeline::{ticks, Clip, Ring, FPS, RATE};

use crate::{video_config::VideoConfig, zoom_fill::FramePresenter};
use fn64_audio::{AudioPresentationControls, HostSampleRateHz, OutputTap};

pub const SETTING: fn64_ui::SettingDecl = fn64_ui::SettingDecl {
    key: "instant-replay",
    label: "Instant replay",
    description: "Keep up to 15 seconds of presentation video and audio.",
    scope: fn64_ui::SettingScope::Presentation,
    requires_restart: false,
    kind: fn64_ui::SettingKind::Bool,
    default: fn64_ui::SettingDefault::Bool(false),
};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 240;
const RGB: usize = WIDTH as usize * HEIGHT as usize * 3;

const QUEUE: usize = 128;
const CHUNK: usize = 512;
type Stereo = [i16; 2];
type Toast = Result<String, String>;

// Keep PCM inline so the realtime callback never allocates or frees a packet.
#[allow(clippy::large_enum_variant)]
enum Event {
    Audio {
        at: Instant,
        rate: usize,
        len: usize,
        pcm: [Stereo; CHUNK],
    },
    #[cfg(all(test, fn64_runtime_rom))]
    SyntheticFrame,
    Frame {
        at: Instant,
        buffer: wgpu::Buffer,
    },
    Save {
        at: Instant,
        pending_tick: usize,
    },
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

#[derive(Clone, Default)]
struct Export(Arc<std::sync::Mutex<Option<thread::JoinHandle<()>>>>);

impl Export {
    fn start(
        &self,
        ring: &Ring,
        at: Instant,
        dir: &Path,
        notices: &SyncSender<Toast>,
        cancel: &Arc<AtomicBool>,
        encoder: &Path,
    ) -> Result<(), String> {
        let mut active = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if active.as_ref().is_some_and(|worker| !worker.is_finished()) {
            return Err("A replay is already saving".into());
        }
        if let Some(worker) = active.take() {
            worker.join().map_err(|_| "Replay worker failed")?;
        }
        let clip = ring.clip(at)?;
        let dir = dir.to_owned();
        let notices = notices.clone();
        let cancel = cancel.clone();
        let encoder = encoder.to_owned();
        *active = Some(
            thread::Builder::new()
                .name("clip-export".into())
                .spawn(move || {
                    let result = clip.export(&dir, &encoder, &cancel);
                    let _ = notices.try_send(result);
                })
                .map_err(|e| format!("Cannot start replay export: {e}"))?,
        );
        Ok(())
    }

    fn join(&self) {
        if let Some(worker) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = worker.join();
        }
    }
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "replay cancelled",
        ));
    }
    Ok(())
}

impl Clip {
    fn export(&self, dir: &Path, encoder: &Path, cancel: &AtomicBool) -> Toast {
        self.encode(dir, encoder, cancel)
            .map(|path| {
                eprintln!("[fn64-shell] replay saved: {}", path.display());
                let seconds = self.video.len() as f64 / FPS as f64;
                let audio = if self.has_audio {
                    ""
                } else {
                    " (audio unavailable, saved with silence)"
                };
                format!("Saved {seconds:.1}s clip{audio} to {}", path.display())
            })
            .map_err(|e| format!("Replay export failed: {e}"))
    }

    fn encode(&self, dir: &Path, encoder: &Path, cancel: &AtomicBool) -> io::Result<PathBuf> {
        check_cancel(cancel)?;
        std::fs::create_dir_all(dir)?;
        let temp = tempfile::tempdir_in(dir)?;
        let video = temp.path().join("video.rgb");
        let audio = temp.path().join("audio.pcm");
        let mp4 = temp.path().join("clip.mp4");
        let mut file = std::fs::File::create(&video)?;
        for frame in &self.video {
            check_cancel(cancel)?;
            file.write_all(frame)?;
        }
        drop(file);
        let mut file = io::BufWriter::new(std::fs::File::create(&audio)?);
        for chunk in self.audio.chunks(CHUNK) {
            check_cancel(cancel)?;
            for sample in chunk.iter().flatten() {
                file.write_all(&sample.to_le_bytes())?;
            }
        }
        file.flush()?;
        drop(file);
        check_cancel(cancel)?;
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
                "-b:a",
                "192k",
                "-movflags",
                "+faststart",
            ])
            .arg(&mp4)
            .stdin(Stdio::null())
            .spawn()
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => io::Error::new(
                    e.kind(),
                    "ffmpeg not found. Install ffmpeg with H.264 and AAC support on PATH.",
                ),
                _ => io::Error::other(format!("cannot run ffmpeg: {e}")),
            })?;
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let poll = check_cancel(cancel).and_then(|()| child.try_wait());
            let error = match poll {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => {
                    return Err(io::Error::other(
                        "ffmpeg failed. Check H.264 and AAC encoders",
                    ))
                }
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
                Ok(None) => io::Error::other("ffmpeg timed out"),
                Err(error) => error,
            };
            let _ = child.kill();
            child.wait()?;
            return Err(error);
        }
        check_cancel(cancel)?;
        let path = dir.join(format!(
            "replay-{}-{}.mp4",
            crate::screenshot::now_unix_millis(),
            std::process::id()
        ));
        std::fs::rename(mp4, &path)?;
        Ok(path)
    }
}

struct Readback {
    target: wgpu::Texture,
    buffer: wgpu::Buffer,
}

impl Readback {
    fn new(device: &wgpu::Device) -> Self {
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
        Self { target, buffer }
    }
}

pub struct Replay {
    events: SyncSender<Event>,
    notices: Receiver<Toast>,
    controls: Option<AudioPresentationControls>,
    stopped: Arc<AtomicBool>,
    capture_worker: Option<thread::JoinHandle<()>>,
    export: Export,
    pending: Arc<AtomicUsize>,
    readback: Option<Readback>,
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
        // An already received Save can publish its handle after cancellation.
        // Join its producer before taking the final export handle.
        if let Some(worker) = self.capture_worker.take() {
            let _ = worker.join();
        }
        self.export.join();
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
        let pending = Arc::new(AtomicUsize::new(0));
        let stop = stopped.clone();
        let busy = pending.clone();
        let dir = dir.to_owned();
        let export = Export::default();
        let saving = export.clone();
        let capture_worker = thread::Builder::new()
            .name("clip-buffer".into())
            .spawn(move || {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let mut ring = Ring::new(epoch);
                let save = |ring: &Ring, at| {
                    if let Err(e) = saving.start(ring, at, &dir, &tx, &stop, Path::new("ffmpeg")) {
                        let _ = tx.try_send(Err(e));
                    }
                };
                let mut waiting: Option<(Instant, usize)> = None;
                loop {
                    // A click can overtake the one outstanding GPU callback.
                    // Only the capture worker waits, and continues consuming PCM.
                    let event = if let Some((at, tick)) = waiting {
                        let remaining = Duration::from_millis(100).saturating_sub(at.elapsed());
                        if remaining.is_zero() || busy.load(Ordering::Acquire) != tick {
                            waiting = None;
                            save(&ring, at);
                            continue;
                        }
                        match rx.recv_timeout(remaining) {
                            Ok(event) => event,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(_) => break,
                        }
                    } else if let Ok(event) = rx.recv() {
                        event
                    } else {
                        break;
                    };
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    match event {
                        Event::Stop => break,
                        #[cfg(all(test, fn64_runtime_rom))]
                        Event::SyntheticFrame => ring.picture(epoch, vec![127; RGB].into()),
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
                            busy.store(0, Ordering::Release);
                        }
                        Event::Save { .. } if waiting.is_some() => {
                            let _ = tx.try_send(Err("A replay is already saving".into()));
                        }
                        Event::Save {
                            at,
                            pending_tick: 0,
                        } => save(&ring, at),
                        Event::Save { at, pending_tick } => waiting = Some((at, pending_tick)),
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
            capture_worker: Some(capture_worker),
            export,
            pending,
            readback: None,
            epoch,
            next: 0,
        }))
    }

    #[cfg(all(test, fn64_runtime_rom))]
    pub(crate) fn request_synthetic_clip(&self) {
        self.events.try_send(Event::SyntheticFrame).unwrap();
        Tap(self.events.clone()).submit(
            self.epoch,
            HostSampleRateHz::new(48_000),
            &[0.25; CHUNK * 2],
        );
        self.request_at(self.epoch + Duration::from_secs(1))
            .unwrap();
    }

    pub fn notice(&self) -> Option<Toast> {
        self.notices.try_recv().ok()
    }

    #[cfg(all(test, fn64_runtime_rom))]
    pub(crate) fn wait_for_notice(&self) -> Toast {
        self.notices.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    pub fn request(&self) -> Result<(), String> {
        self.request_at(Instant::now())
    }

    fn request_at(&self, at: Instant) -> Result<(), String> {
        let pending_tick = if self.next <= ticks(at.duration_since(self.epoch), FPS) {
            self.pending.load(Ordering::Acquire)
        } else {
            0
        };
        self.events
            .try_send(Event::Save { at, pending_tick })
            .map_err(|_| "Replay busy. Try again.".into())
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
        // One-based so zero means free. A new submission after a click must
        // never extend that click's wait or overwrite its oldest picture.
        if tick < self.next
            || self
                .pending
                .compare_exchange(0, tick + 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        self.next = tick + 1;
        let Readback { target, buffer } =
            self.readback.get_or_insert_with(|| Readback::new(device));
        let mut encoder = device.create_command_encoder(&Default::default());
        renderer.encode_replay(&mut encoder, target, video);
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer,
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
        let mapped = buffer.clone();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                if result.is_ok() {
                    if events
                        .try_send(Event::Frame {
                            at,
                            buffer: mapped.clone(),
                        })
                        .is_ok()
                    {
                        return;
                    }
                    mapped.unmap();
                }
                pending.store(0, Ordering::Release);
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

    #[cfg(unix)]
    #[test]
    fn drop_reaps_running_encoder_and_removes_temporary_files() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("encoder");
        let pid_file = temp.path().join("encoder.pid");
        std::fs::write(&script, "#!/bin/sh\necho $$ > \"$0.pid\"\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = temp.path().join("captures");
        let replay = Replay::start(true, &dir, None).unwrap().unwrap();
        let mut ring = Ring::new(replay.epoch);
        ring.picture(replay.epoch, vec![0; RGB].into());
        let (tx, rx) = sync_channel(1);
        replay
            .export
            .start(
                &ring,
                replay.epoch + Duration::from_secs(1),
                &dir,
                &tx,
                &replay.stopped,
                &script,
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(Instant::now() < deadline, "encoder failed to start");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let error = replay
            .export
            .start(
                &ring,
                replay.epoch + Duration::from_secs(1),
                &dir,
                &tx,
                &replay.stopped,
                &script,
            )
            .unwrap_err();
        assert!(error.contains("already saving"));
        let start = Instant::now();
        drop(replay);
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(rx.try_recv().unwrap().unwrap_err().contains("cancelled"));
        assert!(!Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .output()
            .unwrap()
            .status
            .success());
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
    }

    fn fixture() -> Clip {
        let epoch = Instant::now();
        let mut ring = Ring::new(epoch);
        ring.picture(epoch, vec![50; RGB].into());
        ring.picture(epoch + Duration::from_secs(8), vec![200; RGB].into());
        ring.samples(epoch, 32_000, &[[1024, -1024]; 320]);
        ring.samples(epoch + Duration::from_secs(14), RATE, &[[4096, -4096]; 480]);
        let clip = ring.clip(epoch + Duration::from_secs(15)).unwrap();
        assert_eq!(clip.audio[479], [1024, -1024]);
        assert_eq!(clip.audio[480], [0, 0]);
        assert_eq!(clip.video[119][0], 50);
        assert_eq!(clip.video[120][0], 200);
        clip
    }

    #[test]
    fn missing_encoder_returns_error_toast_and_leaves_no_partial_file() {
        let temp = tempfile::tempdir().unwrap();
        let mut clip = fixture();
        clip.video.truncate(1);
        clip.audio.truncate(RATE / FPS);
        let error = clip
            .export(
                temp.path(),
                &temp.path().join("missing"),
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert!(error.contains("ffmpeg not found"));
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[test]
    #[ignore = "requires a host graphics adapter and ffmpeg"]
    fn submitted_texture_reaches_background_export() {
        verify_texture_export(false);
    }

    #[test]
    #[ignore = "requires a host graphics adapter and ffmpeg"]
    fn smooth_motion_captures_submitted_subframes_only() {
        verify_texture_export(true);
    }

    fn verify_texture_export(motion: bool) {
        use crate::present::pollster_block_on;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster_block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) =
            pollster_block_on(adapter.request_device(&Default::default())).unwrap();
        let solid = |color: [u8; 4]| {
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
                &color.repeat(4),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(8),
                    rows_per_image: Some(2),
                },
                source.size(),
            );
            source
        };
        let source = solid([255, 0, 0, 255]);
        let mut renderer = FramePresenter::from_texture(&device, &queue, &source, source.format());
        let temp = tempfile::tempdir().unwrap();
        let mut replay = Replay::start(true, temp.path(), None).unwrap().unwrap();
        let video = VideoConfig::default();
        if motion {
            use crate::present::{PresentError, PresentOutcome};
            struct Offscreen<'a> {
                device: &'a wgpu::Device,
                queue: &'a wgpu::Queue,
                ordinary: &'a wgpu::Texture,
                skip: bool,
            }
            impl crate::zoom_fill::MotionSurface for Offscreen<'_> {
                fn staged_source(&self) -> (&wgpu::Device, &wgpu::Queue, &wgpu::Texture) {
                    (self.device, self.queue, self.ordinary)
                }

                fn submit_motion(
                    &mut self,
                    chain: &mut fn64_render_wgpu::PostProcessChain,
                    surface_size: (u32, u32),
                    _: (u32, u32),
                    video: &VideoConfig,
                ) -> Result<PresentOutcome, PresentError> {
                    if self.skip {
                        return Ok(PresentOutcome::Skipped);
                    }
                    let target = self.device.create_texture(&wgpu::TextureDescriptor {
                        label: None,
                        size: self.ordinary.size(),
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: self.ordinary.format(),
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                        view_formats: &[],
                    });
                    let mut encoder = self.device.create_command_encoder(&Default::default());
                    chain.encode(
                        &mut encoder,
                        &target.create_view(&Default::default()),
                        crate::zoom_fill::presentation_viewport(surface_size, video.frame_shape()),
                        video.post_process_config(),
                        fn64_render_wgpu::PostOutputEncoding::SdrSrgb,
                    );
                    self.queue.submit([encoder.finish()]);
                    Ok(PresentOutcome::Presented)
                }
            }
            let resident = solid([0, 255, 0, 255]);
            let mut surface = Offscreen {
                device: &device,
                queue: &queue,
                ordinary: &source,
                skip: true,
            };
            renderer
                .render_resident_motion(&mut surface, &resident, (2, 2), &video, Some(&mut replay))
                .unwrap();
            assert_eq!(replay.next, 0);
            surface.skip = false;
            renderer
                .render_resident_motion(&mut surface, &resident, (2, 2), &video, Some(&mut replay))
                .unwrap();
            assert!(replay.next > 0);
        } else {
            replay.capture(&device, &queue, &mut renderer, &video, Instant::now());
        }
        // Force the save ahead of the readback notification.
        replay
            .request_at(replay.epoch + Duration::from_secs(2))
            .unwrap();
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(5)),
            })
            .unwrap();
        let notice = replay
            .notices
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert!(notice.contains("audio unavailable"));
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
        let bright = usize::from(motion);
        assert!(decoded
            .stdout
            .as_chunks::<3>()
            .0
            .iter()
            .all(|p| p[bright] > 245 && p[1 - bright] < 10 && p[2] < 10));
    }

    #[test]
    fn real_faststart_mp4_with_stereo_audio() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let message = fixture()
            .export(temp.path(), Path::new("ffmpeg"), &AtomicBool::new(false))
            .unwrap();
        let mut entries = std::fs::read_dir(temp.path()).unwrap();
        let path = entries.next().unwrap().unwrap().path();
        assert!(entries.next().is_none());
        assert_eq!(message, format!("Saved 15.0s clip to {}", path.display()));
        assert_eq!(path.extension().unwrap(), "mp4");
        let data = std::fs::read(&path).unwrap();
        let atom = |name: &[u8]| data.windows(4).position(|v| v == name).unwrap();
        assert!(atom(b"moov") < atom(b"mdat"));
        let probe = Command::new("ffprobe")
            .args(["-v", "error", "-count_frames", "-show_entries"])
            .arg("stream=codec_name,pix_fmt,channels,sample_rate,width,height,nb_read_frames,avg_frame_rate,start_time,duration:format=duration")
            .args(["-of", "default=nw=1"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(probe.status.success());
        let info = String::from_utf8(probe.stdout).unwrap();
        eprintln!("moov={} mdat={}\n{info}", atom(b"moov"), atom(b"mdat"));
        assert_eq!(
            info.lines()
                .filter(|line| *line == "start_time=0.000000")
                .count(),
            2
        );
        assert_eq!(
            info.lines()
                .filter(|line| *line == "duration=15.000000")
                .count(),
            3
        );
        let decoded = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-vn", "-f", "s16le", "-"])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        let audio = decoded.stdout.as_chunks::<4>().0;
        assert!(audio.len().abs_diff(15 * RATE) < 1024);
        for second in [0, 14] {
            assert!(audio[second * RATE..second * RATE + 480]
                .iter()
                .any(|&[a, b, c, d]| {
                    i16::from_le_bytes([a, b]) > 512 && i16::from_le_bytes([c, d]) < -512
                }));
        }
        for field in [
            "codec_name=h264",
            "pix_fmt=yuv420p",
            "width=320",
            "height=240",
            "nb_read_frames=225",
            "avg_frame_rate=15/1",
            "codec_name=aac",
            "sample_rate=48000",
            "channels=2",
        ] {
            assert!(info.lines().any(|s| s == field), "{info}");
        }
    }
}
