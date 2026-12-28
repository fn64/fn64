//! Asynchronous, privacy-first `cpal` voice input/output driver with
//! exponential reopen backoff, zero-allocation audio callbacks, and graceful
//! headless/no-device fallback.
//!
//! - All blocking `cpal` device enumeration and stream open/reopen operations
//!   run on a dedicated `fn64-voice-io` worker thread so the room supervisor
//!   thread never stalls lockstep frame relay.
//! - Input capture stream is NEVER opened while muted or deafened.
//! - Output playback stream is dedicated to room voice and completely decoupled
//!   from the guest emulation `CpalBackend` and its underrun counters.
//! - Device enumeration runs only on explicit user/UI refresh requests.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};
use crossbeam_queue::ArrayQueue;
use thiserror::Error;

use super::codec::VOICE_FRAME_SAMPLES;
use super::mixer::{CaptureDownsampler, PlayoutUpsampler};

/// Initial retry delay after a failed audio stream open or stream disconnect.
pub const INITIAL_REOPEN_BACKOFF: Duration = Duration::from_millis(250);
/// Maximum retry delay after repeated stream open failures.
pub const MAX_REOPEN_BACKOFF: Duration = Duration::from_secs(5);

/// Lock-free capture queue capacity (~400 ms of 16 kHz mono samples).
const CAPTURE_QUEUE_SAMPLES: usize = VOICE_FRAME_SAMPLES * 20;
/// Lock-free playout queue capacity (~300 ms of 16 kHz mono samples).
const PLAYOUT_QUEUE_SAMPLES: usize = VOICE_FRAME_SAMPLES * 15;
/// Fixed stack-buffer size used inside real-time audio callbacks to eliminate
/// heap allocations across non-`f32` host sample formats.
const CALLBACK_STACK_SAMPLES: usize = 512;

#[derive(Debug, Error)]
pub(crate) enum VoiceIoError {
    #[error("No microphone detected.")]
    NoInputDevice,
    #[error("Microphone '{0}' unavailable.")]
    InputDeviceUnavailable(String),
    #[error("Microphone config unavailable: {0}")]
    InputConfig(String),
    #[error("Microphone sample format {0:?} is not supported.")]
    InputSampleFormat(SampleFormat),
    #[error("Microphone stream failed: {0}")]
    InputStream(String),
    #[error("Microphone start failed: {0}")]
    InputStart(String),
    #[error("No audio output device detected.")]
    NoOutputDevice,
    #[error("Voice output config unavailable: {0}")]
    OutputConfig(String),
    #[error("Voice output sample format {0:?} is not supported.")]
    OutputSampleFormat(SampleFormat),
    #[error("Voice output stream failed: {0}")]
    OutputStream(String),
    #[error("Voice output start failed: {0}")]
    OutputStart(String),
    #[cfg(test)]
    #[error("{0}")]
    TestFault(String),
}

/// Enumerate available host audio input device names without panicking on
/// headless machines.
pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    let mut names: Vec<String> = devices
        .filter_map(|device| device.description().ok().map(|d| d.name().to_owned()))
        .filter(|name| !name.is_empty())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Exponential reopen backoff schedule (`250ms -> 500ms -> 1s -> 2s -> 4s -> 5s`).
#[derive(Clone, Debug)]
pub(crate) struct ReopenBackoff {
    delay: Duration,
    next_attempt: Option<Instant>,
}

impl Default for ReopenBackoff {
    fn default() -> Self {
        Self::new()
    }
}

impl ReopenBackoff {
    pub(crate) const fn new() -> Self {
        Self {
            delay: INITIAL_REOPEN_BACKOFF,
            next_attempt: None,
        }
    }

    pub(crate) fn is_ready(&self, now: Instant) -> bool {
        self.next_attempt.is_none_or(|due| now >= due)
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.next_attempt
    }

    pub(crate) fn record_success(&mut self) {
        self.delay = INITIAL_REOPEN_BACKOFF;
        self.next_attempt = None;
    }

    pub(crate) fn record_failure(&mut self, now: Instant) -> Duration {
        let wait = self.delay;
        self.next_attempt = Some(now + wait);
        self.delay = self.delay.saturating_mul(2).min(MAX_REOPEN_BACKOFF);
        wait
    }

    pub(crate) fn reset(&mut self) {
        self.delay = INITIAL_REOPEN_BACKOFF;
        self.next_attempt = None;
    }
}

/// Opaque handle keeping a live capture or playout stream alive on the worker.
pub(crate) trait VoiceStreamHandle: Send {}

impl VoiceStreamHandle for Stream {}

pub(crate) struct OpenedCapture {
    pub(crate) _stream: Box<dyn VoiceStreamHandle>,
    pub(crate) device_name: Option<String>,
    pub(crate) failed: Arc<AtomicBool>,
}

pub(crate) struct OpenedPlayout {
    pub(crate) _stream: Box<dyn VoiceStreamHandle>,
    pub(crate) failed: Arc<AtomicBool>,
}

/// Pluggable host audio backend so unit tests can inject slow/failing opens
/// and enumerations without touching real audio hardware.
pub(crate) trait VoiceIoBackend: Send + 'static {
    fn list_input_devices(&mut self) -> Vec<String>;
    fn open_capture(
        &mut self,
        preferred_name: Option<&str>,
        queue: Arc<ArrayQueue<i16>>,
    ) -> Result<OpenedCapture, VoiceIoError>;
    fn open_playout(
        &mut self,
        queue: Arc<ArrayQueue<f32>>,
    ) -> Result<OpenedPlayout, VoiceIoError>;
}

struct CpalVoiceBackend;

impl VoiceIoBackend for CpalVoiceBackend {
    fn list_input_devices(&mut self) -> Vec<String> {
        list_input_devices()
    }

    fn open_capture(
        &mut self,
        preferred_name: Option<&str>,
        queue: Arc<ArrayQueue<i16>>,
    ) -> Result<OpenedCapture, VoiceIoError> {
        open_capture_stream(preferred_name, queue)
    }

    fn open_playout(
        &mut self,
        queue: Arc<ArrayQueue<f32>>,
    ) -> Result<OpenedPlayout, VoiceIoError> {
        open_playout_stream(queue)
    }
}

#[derive(Default)]
struct SharedIoState {
    input_status: Option<String>,
    output_status: Option<String>,
    available_inputs: Vec<String>,
}

enum IoRequest {
    SyncCapture {
        open: bool,
        device: Option<String>,
        reset_backoff: bool,
    },
    ActivatePlayout,
    RefreshInputDevices,
    Shutdown,
}

struct WorkerState {
    capture: Option<OpenedCapture>,
    playout: Option<OpenedPlayout>,
    wants_capture: bool,
    selected_input_device: Option<String>,
    wants_playout: bool,
    capture_backoff: ReopenBackoff,
    playout_backoff: ReopenBackoff,
}

impl WorkerState {
    fn new() -> Self {
        Self {
            capture: None,
            playout: None,
            wants_capture: false,
            selected_input_device: None,
            wants_playout: false,
            capture_backoff: ReopenBackoff::new(),
            playout_backoff: ReopenBackoff::new(),
        }
    }

    fn handle_request(
        &mut self,
        req: IoRequest,
        backend: &mut dyn VoiceIoBackend,
        shared: &Mutex<SharedIoState>,
    ) -> bool {
        match req {
            IoRequest::SyncCapture {
                open,
                device,
                reset_backoff,
            } => {
                let device_changed = self.selected_input_device != device;
                self.wants_capture = open;
                self.selected_input_device = device;
                if device_changed || !open {
                    self.capture = None;
                }
                if device_changed || reset_backoff {
                    self.capture_backoff.reset();
                    let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    st.input_status = None;
                }
                false
            }
            IoRequest::ActivatePlayout => {
                self.wants_playout = true;
                false
            }
            IoRequest::RefreshInputDevices => {
                let devices = backend.list_input_devices();
                let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
                st.available_inputs = devices;
                false
            }
            IoRequest::Shutdown => true,
        }
    }

    fn reconcile(
        &mut self,
        backend: &mut dyn VoiceIoBackend,
        capture_queue: &Arc<ArrayQueue<i16>>,
        playout_queue: &Arc<ArrayQueue<f32>>,
        shared: &Mutex<SharedIoState>,
    ) {
        // Capture reconciliation.
        if !self.wants_capture {
            self.capture = None;
        } else {
            let now = Instant::now();
            if let Some(active) = &self.capture {
                if active.failed.load(Ordering::Acquire) {
                    self.capture = None;
                    self.capture_backoff.record_failure(now);
                    let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    st.input_status = Some("Microphone disconnected; retrying.".to_owned());
                } else if active.device_name != self.selected_input_device {
                    self.capture = None;
                }
            }
            if self.capture.is_none() && self.capture_backoff.is_ready(now) {
                match backend.open_capture(
                    self.selected_input_device.as_deref(),
                    Arc::clone(capture_queue),
                ) {
                    Ok(opened) => {
                        self.capture = Some(opened);
                        self.capture_backoff.record_success();
                        let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        st.input_status = None;
                    }
                    Err(err) => {
                        // Anchor backoff AFTER the blocking open returns so a
                        // slow failing backend cannot expire its own cooldown.
                        self.capture_backoff.record_failure(Instant::now());
                        let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        st.input_status = Some(err.to_string());
                    }
                }
            }
        }

        // Playout reconciliation.
        if self.wants_playout {
            let now = Instant::now();
            if let Some(active) = &self.playout {
                if active.failed.load(Ordering::Acquire) {
                    self.playout = None;
                    self.playout_backoff.record_failure(now);
                    let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    st.output_status = Some("Voice output disconnected; retrying.".to_owned());
                }
            }
            if self.playout.is_none() && self.playout_backoff.is_ready(now) {
                match backend.open_playout(Arc::clone(playout_queue)) {
                    Ok(opened) => {
                        self.playout = Some(opened);
                        self.playout_backoff.record_success();
                        let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        st.output_status = None;
                    }
                    Err(err) => {
                        self.playout_backoff.record_failure(Instant::now());
                        let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
                        st.output_status = Some(err.to_string());
                    }
                }
            }
        }
    }

    fn next_wakeup(&self) -> Option<Instant> {
        let mut wake: Option<Instant> = None;
        let mut consider = |candidate: Instant| {
            wake = Some(wake.map_or(candidate, |cur| cur.min(candidate)));
        };

        if self.wants_capture {
            if self.capture.is_none() {
                if let Some(due) = self.capture_backoff.next_deadline() {
                    consider(due);
                }
            } else {
                // Poll active stream health periodically so runtime disconnect
                // flags trigger backed-off reopen without burning CPU.
                consider(Instant::now() + Duration::from_millis(100));
            }
        }
        if self.wants_playout {
            if self.playout.is_none() {
                if let Some(due) = self.playout_backoff.next_deadline() {
                    consider(due);
                }
            } else {
                consider(Instant::now() + Duration::from_millis(100));
            }
        }
        wake
    }
}

fn run_io_worker(
    mut backend: Box<dyn VoiceIoBackend>,
    rx: mpsc::Receiver<IoRequest>,
    capture_queue: Arc<ArrayQueue<i16>>,
    playout_queue: Arc<ArrayQueue<f32>>,
    shared: Arc<Mutex<SharedIoState>>,
) {
    let mut state = WorkerState::new();
    loop {
        let next_wake = state.next_wakeup();
        let incoming = match next_wake {
            None => rx.recv().ok(),
            Some(deadline) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(wait) {
                    Ok(req) => Some(req),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        };

        if let Some(first) = incoming {
            if state.handle_request(first, backend.as_mut(), &shared) {
                break;
            }
            // Coalesce any queued requests before reconciling streams.
            while let Ok(more) = rx.try_recv() {
                if state.handle_request(more, backend.as_mut(), &shared) {
                    return;
                }
            }
        } else if next_wake.is_none() {
            // Channel disconnected.
            break;
        }

        state.reconcile(
            backend.as_mut(),
            &capture_queue,
            &playout_queue,
            &shared,
        );
    }
}

/// Non-blocking handle to the dedicated `fn64-voice-io` worker thread.
///
/// Every method on `VoiceAudioIo` returns immediately without blocking on OS
/// audio APIs.
pub struct VoiceAudioIo {
    tx: Option<Sender<IoRequest>>,
    worker: Option<JoinHandle<()>>,
    capture_queue: Arc<ArrayQueue<i16>>,
    playout_queue: Arc<ArrayQueue<f32>>,
    shared: Arc<Mutex<SharedIoState>>,
    selected_input_device: Option<String>,
    last_wants_capture: bool,
    playout_requested: bool,
    cached_status: Option<String>,
    cached_inputs: Vec<String>,
}

impl Default for VoiceAudioIo {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceAudioIo {
    pub fn new() -> Self {
        Self::with_backend(Box::new(CpalVoiceBackend))
    }

    pub(crate) fn with_backend(backend: Box<dyn VoiceIoBackend>) -> Self {
        let (tx, rx) = mpsc::channel();
        let capture_queue = Arc::new(ArrayQueue::new(CAPTURE_QUEUE_SAMPLES));
        let playout_queue = Arc::new(ArrayQueue::new(PLAYOUT_QUEUE_SAMPLES));
        let shared = Arc::new(Mutex::new(SharedIoState::default()));

        let worker_capture = Arc::clone(&capture_queue);
        let worker_playout = Arc::clone(&playout_queue);
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("fn64-voice-io".to_owned())
            .spawn(move || {
                run_io_worker(backend, rx, worker_capture, worker_playout, worker_shared);
            })
            .ok();

        Self {
            tx: worker.as_ref().map(|_| tx),
            worker,
            capture_queue,
            playout_queue,
            shared,
            selected_input_device: None,
            last_wants_capture: false,
            playout_requested: false,
            cached_status: None,
            cached_inputs: Vec::new(),
        }
    }

    pub fn selected_input_device(&self) -> Option<&str> {
        self.selected_input_device.as_deref()
    }

    pub fn set_input_device(&mut self, device_name: Option<String>) {
        if self.selected_input_device != device_name {
            self.selected_input_device = device_name;
            self.send(IoRequest::SyncCapture {
                open: self.last_wants_capture,
                device: self.selected_input_device.clone(),
                reset_backoff: true,
            });
        }
    }

    /// Re-enable immediate capture open attempt after an explicit mode switch.
    pub fn reset_capture_backoff(&mut self) {
        self.send(IoRequest::SyncCapture {
            open: self.last_wants_capture,
            device: self.selected_input_device.clone(),
            reset_backoff: true,
        });
    }

    /// Ask the background worker to refresh the host input device list.
    pub fn request_input_device_refresh(&mut self) {
        self.send(IoRequest::RefreshInputDevices);
    }

    /// Pull latest worker status & device list without blocking.
    pub fn poll_worker_state(&mut self) {
        if let Ok(st) = self.shared.try_lock() {
            self.cached_status = st.input_status.clone().or_else(|| st.output_status.clone());
            self.cached_inputs = st.available_inputs.clone();
        }
    }

    pub fn status(&self) -> Option<&str> {
        self.cached_status.as_deref()
    }

    pub fn available_input_devices(&self) -> &[String] {
        &self.cached_inputs
    }

    /// Synchronize microphone capture desire with the background worker without
    /// blocking. When `wants_mic_open` is `false`, any open stream is dropped
    /// on the worker so the OS mic indicator turns off.
    pub fn sync_capture(&mut self, wants_mic_open: bool) {
        if wants_mic_open != self.last_wants_capture {
            self.last_wants_capture = wants_mic_open;
            if !wants_mic_open {
                while self.capture_queue.pop().is_some() {}
            }
            self.send(IoRequest::SyncCapture {
                open: wants_mic_open,
                device: self.selected_input_device.clone(),
                reset_backoff: wants_mic_open,
            });
        }
        self.poll_worker_state();
    }

    /// Drain newly captured 16 kHz mono PCM samples from the lock-free capture queue.
    pub fn drain_capture_samples(&mut self, dst: &mut Vec<i16>) {
        while let Some(sample) = self.capture_queue.pop() {
            dst.push(sample);
        }
    }

    /// Request lazy background playout stream open on first remote audio and
    /// push one 20 ms mixed 16 kHz mono frame into the lock-free playout queue.
    pub fn push_playout_frame(&mut self, frame: &[f32; VOICE_FRAME_SAMPLES], has_audio: bool) {
        if has_audio && !self.playout_requested {
            self.playout_requested = true;
            self.send(IoRequest::ActivatePlayout);
        }
        if self.playout_requested {
            for &sample in frame {
                if self.playout_queue.push(sample).is_err() {
                    let _ = self.playout_queue.pop();
                    let _ = self.playout_queue.push(sample);
                }
            }
        }
        self.poll_worker_state();
    }

    fn send(&self, req: IoRequest) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(req);
        }
    }
}

impl Drop for VoiceAudioIo {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(IoRequest::Shutdown);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn push_sample_i16(queue: &ArrayQueue<i16>, sample: i16) {
    if queue.push(sample).is_err() {
        let _ = queue.pop();
        let _ = queue.push(sample);
    }
}

fn open_capture_stream(
    preferred_name: Option<&str>,
    queue: Arc<ArrayQueue<i16>>,
) -> Result<OpenedCapture, VoiceIoError> {
    let host = cpal::default_host();
    let device = if let Some(target_name) = preferred_name {
        let found = host.input_devices().ok().and_then(|mut iter| {
            iter.find(|dev| {
                dev.description()
                    .ok()
                    .is_some_and(|d| d.name() == target_name)
            })
        });
        match found {
            Some(dev) => dev,
            None => host
                .default_input_device()
                .ok_or_else(|| VoiceIoError::InputDeviceUnavailable(target_name.to_owned()))?,
        }
    } else {
        host.default_input_device()
            .ok_or(VoiceIoError::NoInputDevice)?
    };

    let supported = device
        .default_input_config()
        .map_err(|err| VoiceIoError::InputConfig(err.to_string()))?;
    let sample_format = supported.sample_format();
    let config = supported.config();
    let channels = config.channels.max(1);
    let rate_hz = config.sample_rate;
    let chunk_samples = (CALLBACK_STACK_SAMPLES / usize::from(channels)).max(1) * usize::from(channels);

    let failed = Arc::new(AtomicBool::new(false));
    let q_cb = Arc::clone(&queue);
    let err_flag = Arc::clone(&failed);
    let err_fn = move |_err| {
        err_flag.store(true, Ordering::Release);
    };

    let stream = match sample_format {
        SampleFormat::F32 => {
            let mut down = CaptureDownsampler::new(rate_hz, channels);
            device.build_input_stream(
                config,
                move |data: &[f32], _| {
                    down.push_interleaved_f32_each(data, |s| push_sample_i16(&q_cb, s));
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I16 => {
            let mut down = CaptureDownsampler::new(rate_hz, channels);
            let mut f32_chunk = [0.0f32; CALLBACK_STACK_SAMPLES];
            device.build_input_stream(
                config,
                move |data: &[i16], _| {
                    for part in data.chunks(chunk_samples) {
                        let buf = &mut f32_chunk[..part.len()];
                        for (dst, &src) in buf.iter_mut().zip(part.iter()) {
                            *dst = f32::from(src) / f32::from(i16::MAX);
                        }
                        down.push_interleaved_f32_each(buf, |s| push_sample_i16(&q_cb, s));
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut down = CaptureDownsampler::new(rate_hz, channels);
            let mut f32_chunk = [0.0f32; CALLBACK_STACK_SAMPLES];
            device.build_input_stream(
                config,
                move |data: &[u16], _| {
                    for part in data.chunks(chunk_samples) {
                        let buf = &mut f32_chunk[..part.len()];
                        for (dst, &src) in buf.iter_mut().zip(part.iter()) {
                            *dst = (f32::from(src) - 32768.0) / 32768.0;
                        }
                        down.push_interleaved_f32_each(buf, |s| push_sample_i16(&q_cb, s));
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I32 => {
            let mut down = CaptureDownsampler::new(rate_hz, channels);
            let mut f32_chunk = [0.0f32; CALLBACK_STACK_SAMPLES];
            device.build_input_stream(
                config,
                move |data: &[i32], _| {
                    for part in data.chunks(chunk_samples) {
                        let buf = &mut f32_chunk[..part.len()];
                        for (dst, &src) in buf.iter_mut().zip(part.iter()) {
                            *dst = (src as f32) / (i32::MAX as f32);
                        }
                        down.push_interleaved_f32_each(buf, |s| push_sample_i16(&q_cb, s));
                    }
                },
                err_fn,
                None,
            )
        }
        other => {
            return Err(VoiceIoError::InputSampleFormat(other));
        }
    }
    .map_err(|err| VoiceIoError::InputStream(err.to_string()))?;

    stream
        .play()
        .map_err(|err| VoiceIoError::InputStart(err.to_string()))?;

    Ok(OpenedCapture {
        _stream: Box::new(stream),
        device_name: preferred_name.map(ToOwned::to_owned),
        failed,
    })
}

fn open_playout_stream(queue: Arc<ArrayQueue<f32>>) -> Result<OpenedPlayout, VoiceIoError> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or(VoiceIoError::NoOutputDevice)?;
    let supported = device
        .default_output_config()
        .map_err(|err| VoiceIoError::OutputConfig(err.to_string()))?;
    let sample_format = supported.sample_format();
    let config = supported.config();
    let channels = usize::from(config.channels.max(1));
    let rate_hz = config.sample_rate;
    let chunk_samples = (CALLBACK_STACK_SAMPLES / channels).max(1) * channels;

    let failed = Arc::new(AtomicBool::new(false));
    let q_cb = Arc::clone(&queue);
    let err_flag = Arc::clone(&failed);
    let err_fn = move |_err| {
        err_flag.store(true, Ordering::Release);
    };

    let stream = match sample_format {
        SampleFormat::F32 => {
            let mut up = PlayoutUpsampler::new(rate_hz);
            device.build_output_stream(
                config,
                move |data: &mut [f32], _| {
                    up.render_interleaved(data, channels, || q_cb.pop());
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I16 => {
            let mut up = PlayoutUpsampler::new(rate_hz);
            let mut scratch = [0.0f32; CALLBACK_STACK_SAMPLES];
            device.build_output_stream(
                config,
                move |data: &mut [i16], _| {
                    for part in data.chunks_mut(chunk_samples) {
                        let buf = &mut scratch[..part.len()];
                        up.render_interleaved(buf, channels, || q_cb.pop());
                        for (dst, &src) in part.iter_mut().zip(buf.iter()) {
                            *dst = (src.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
                        }
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut up = PlayoutUpsampler::new(rate_hz);
            let mut scratch = [0.0f32; CALLBACK_STACK_SAMPLES];
            device.build_output_stream(
                config,
                move |data: &mut [u16], _| {
                    for part in data.chunks_mut(chunk_samples) {
                        let buf = &mut scratch[..part.len()];
                        up.render_interleaved(buf, channels, || q_cb.pop());
                        for (dst, &src) in part.iter_mut().zip(buf.iter()) {
                            *dst = ((src.clamp(-1.0, 1.0) * 0.5 + 0.5) * 65535.0).round() as u16;
                        }
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I32 => {
            let mut up = PlayoutUpsampler::new(rate_hz);
            let mut scratch = [0.0f32; CALLBACK_STACK_SAMPLES];
            device.build_output_stream(
                config,
                move |data: &mut [i32], _| {
                    for part in data.chunks_mut(chunk_samples) {
                        let buf = &mut scratch[..part.len()];
                        up.render_interleaved(buf, channels, || q_cb.pop());
                        for (dst, &src) in part.iter_mut().zip(buf.iter()) {
                            *dst = (src.clamp(-1.0, 1.0) * (i32::MAX as f32)).round() as i32;
                        }
                    }
                },
                err_fn,
                None,
            )
        }
        other => {
            return Err(VoiceIoError::OutputSampleFormat(other));
        }
    }
    .map_err(|err| VoiceIoError::OutputStream(err.to_string()))?;

    stream
        .play()
        .map_err(|err| VoiceIoError::OutputStart(err.to_string()))?;

    Ok(OpenedPlayout {
        _stream: Box::new(stream),
        failed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct DummyStream;
    impl VoiceStreamHandle for DummyStream {}

    struct FakeBackend {
        delay: Duration,
        fail_capture: Arc<AtomicBool>,
        fail_playout: Arc<AtomicBool>,
        list_calls: Arc<AtomicUsize>,
        capture_opens: Arc<AtomicUsize>,
        playout_opens: Arc<AtomicUsize>,
        devices: Vec<String>,
    }

    impl VoiceIoBackend for FakeBackend {
        fn list_input_devices(&mut self) -> Vec<String> {
            self.list_calls.fetch_add(1, Ordering::AcqRel);
            if !self.delay.is_zero() {
                thread::sleep(self.delay);
            }
            self.devices.clone()
        }

        fn open_capture(
            &mut self,
            preferred_name: Option<&str>,
            _queue: Arc<ArrayQueue<i16>>,
        ) -> Result<OpenedCapture, VoiceIoError> {
            self.capture_opens.fetch_add(1, Ordering::AcqRel);
            if !self.delay.is_zero() {
                thread::sleep(self.delay);
            }
            if self.fail_capture.load(Ordering::Acquire) {
                return Err(VoiceIoError::TestFault("capture unavailable".into()));
            }
            Ok(OpenedCapture {
                _stream: Box::new(DummyStream),
                device_name: preferred_name.map(ToOwned::to_owned),
                failed: Arc::new(AtomicBool::new(false)),
            })
        }

        fn open_playout(
            &mut self,
            _queue: Arc<ArrayQueue<f32>>,
        ) -> Result<OpenedPlayout, VoiceIoError> {
            self.playout_opens.fetch_add(1, Ordering::AcqRel);
            if !self.delay.is_zero() {
                thread::sleep(self.delay);
            }
            if self.fail_playout.load(Ordering::Acquire) {
                return Err(VoiceIoError::TestFault("output unavailable".into()));
            }
            Ok(OpenedPlayout {
                _stream: Box::new(DummyStream),
                failed: Arc::new(AtomicBool::new(false)),
            })
        }
    }

    #[test]
    fn reopen_backoff_doubles_from_250ms_and_caps_at_5s() {
        let mut backoff = ReopenBackoff::new();
        let mut now = Instant::now();
        assert!(backoff.is_ready(now));

        let expected_ms = [250u64, 500, 1000, 2000, 4000, 5000, 5000];
        for ms in expected_ms {
            let wait = backoff.record_failure(now);
            assert_eq!(wait, Duration::from_millis(ms));
            assert!(!backoff.is_ready(now + Duration::from_millis(ms - 1)));
            now += wait;
            assert!(backoff.is_ready(now));
        }

        backoff.record_success();
        assert!(backoff.is_ready(now));
        assert_eq!(backoff.record_failure(now), INITIAL_REOPEN_BACKOFF);
    }

    #[test]
    fn muted_io_never_enumerates_or_opens_capture() {
        let list_calls = Arc::new(AtomicUsize::new(0));
        let capture_opens = Arc::new(AtomicUsize::new(0));
        let backend = FakeBackend {
            delay: Duration::ZERO,
            fail_capture: Arc::new(AtomicBool::new(false)),
            fail_playout: Arc::new(AtomicBool::new(false)),
            list_calls: Arc::clone(&list_calls),
            capture_opens: Arc::clone(&capture_opens),
            playout_opens: Arc::new(AtomicUsize::new(0)),
            devices: vec!["Studio Mic".into()],
        };
        let mut io = VoiceAudioIo::with_backend(Box::new(backend));
        for _ in 0..10 {
            io.sync_capture(false);
        }
        thread::sleep(Duration::from_millis(40));
        assert_eq!(list_calls.load(Ordering::Acquire), 0);
        assert_eq!(capture_opens.load(Ordering::Acquire), 0);
        assert!(io.available_input_devices().is_empty());
    }

    #[test]
    fn slow_device_open_and_enumeration_never_block_caller_and_respect_backoff() {
        let list_calls = Arc::new(AtomicUsize::new(0));
        let capture_opens = Arc::new(AtomicUsize::new(0));
        let playout_opens = Arc::new(AtomicUsize::new(0));
        let fail_capture = Arc::new(AtomicBool::new(true));
        let backend = FakeBackend {
            delay: Duration::from_millis(120),
            fail_capture: Arc::clone(&fail_capture),
            fail_playout: Arc::new(AtomicBool::new(false)),
            list_calls: Arc::clone(&list_calls),
            capture_opens: Arc::clone(&capture_opens),
            playout_opens: Arc::clone(&playout_opens),
            devices: vec!["USB Headset".into()],
        };
        let mut io = VoiceAudioIo::with_backend(Box::new(backend));

        // Caller methods must return immediately despite 120 ms backend latency.
        let t0 = Instant::now();
        io.request_input_device_refresh();
        io.sync_capture(true);
        io.push_playout_frame(&[0.25; VOICE_FRAME_SAMPLES], true);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(30),
            "caller blocked for {elapsed:?} on slow audio backend"
        );

        // Wait for background worker to finish first pass (enum + capture + playout).
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            io.poll_worker_state();
            if io.available_input_devices() == ["USB Headset"]
                && io.status().is_some()
                && playout_opens.load(Ordering::Acquire) == 1
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(io.available_input_devices(), ["USB Headset"]);
        assert_eq!(io.status(), Some("capture unavailable"));
        assert_eq!(list_calls.load(Ordering::Acquire), 1);
        assert_eq!(playout_opens.load(Ordering::Acquire), 1);

        // During the 250 ms backoff window after capture failure, repeated
        // sync_capture(true) calls must NOT trigger another open attempt.
        let opens_after_first = capture_opens.load(Ordering::Acquire);
        assert_eq!(opens_after_first, 1);
        for _ in 0..8 {
            io.sync_capture(true);
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(capture_opens.load(Ordering::Acquire), 1);

        // Once backoff elapses and backend recovers, capture opens cleanly.
        fail_capture.store(false, Ordering::Release);
        let retry_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < retry_deadline {
            io.poll_worker_state();
            if io.status().is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(io.status(), None);
        assert!(capture_opens.load(Ordering::Acquire) >= 2);
    }
}
