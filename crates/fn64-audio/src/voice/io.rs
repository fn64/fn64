//! Lazy, privacy-first `cpal` voice input/output driver with graceful
//! headless/no-device fallback.
//!
//! - Input capture stream is NEVER opened while muted or deafened.
//! - Output playback stream is dedicated to room voice and completely decoupled
//!   from the guest emulation `CpalBackend` and its underrun counters.
//! - Missing or unavailable hardware devices never panic or fail room join.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};
use crossbeam_queue::ArrayQueue;
use thiserror::Error;

use super::codec::VOICE_FRAME_SAMPLES;
use super::mixer::{CaptureDownsampler, PlayoutUpsampler};

#[derive(Debug, Error)]
enum VoiceIoError {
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
}

/// Lock-free capture queue capacity (~400 ms of 16 kHz mono samples).
const CAPTURE_QUEUE_SAMPLES: usize = VOICE_FRAME_SAMPLES * 20;
/// Lock-free playout queue capacity (~300 ms of 16 kHz mono samples).
const PLAYOUT_QUEUE_SAMPLES: usize = VOICE_FRAME_SAMPLES * 15;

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

struct ActiveCapture {
    _stream: Stream,
    device_name: Option<String>,
    queue: Arc<ArrayQueue<i16>>,
    failed: Arc<AtomicBool>,
}

struct ActivePlayout {
    _stream: Stream,
    queue: Arc<ArrayQueue<f32>>,
    failed: Arc<AtomicBool>,
}

/// Manages optional host `cpal` streams for room voice chat.
pub struct VoiceAudioIo {
    capture: Option<ActiveCapture>,
    playout: Option<ActivePlayout>,
    selected_input_device: Option<String>,
    input_status: Option<String>,
    output_status: Option<String>,
    /// Avoid re-probing missing hardware on every tick; retried when user
    /// changes mode or selects a device.
    capture_retry_suppressed: bool,
    playout_retry_suppressed: bool,
}

impl Default for VoiceAudioIo {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceAudioIo {
    pub fn new() -> Self {
        Self {
            capture: None,
            playout: None,
            selected_input_device: None,
            input_status: None,
            output_status: None,
            capture_retry_suppressed: false,
            playout_retry_suppressed: false,
        }
    }

    pub fn selected_input_device(&self) -> Option<&str> {
        self.selected_input_device.as_deref()
    }

    pub fn set_input_device(&mut self, device_name: Option<String>) {
        if self.selected_input_device != device_name {
            self.selected_input_device = device_name;
            self.capture = None;
            self.input_status = None;
            self.capture_retry_suppressed = false;
        }
    }

    /// Re-enable hardware open attempt after a mode switch.
    pub fn reset_capture_backoff(&mut self) {
        self.capture_retry_suppressed = false;
    }

    pub fn status(&self) -> Option<&str> {
        self.input_status
            .as_deref()
            .or(self.output_status.as_deref())
    }

    /// Synchronize microphone capture stream with `wants_mic_open`.
    ///
    /// When `false`, drops any open input stream immediately so the OS mic
    /// indicator turns off.
    pub fn sync_capture(&mut self, wants_mic_open: bool) {
        if !wants_mic_open {
            self.capture = None;
            return;
        }
        if let Some(active) = &self.capture {
            if active.failed.load(Ordering::Acquire)
                || active.device_name != self.selected_input_device
            {
                self.capture = None;
            } else {
                return;
            }
        }
        if self.capture_retry_suppressed {
            return;
        }
        match open_capture_stream(self.selected_input_device.as_deref()) {
            Ok(active) => {
                self.capture = Some(active);
                self.input_status = None;
            }
            Err(reason) => {
                self.input_status = Some(reason.to_string());
                self.capture_retry_suppressed = true;
            }
        }
    }

    /// Drain newly captured 16 kHz mono PCM samples from the host microphone.
    pub fn drain_capture_samples(&mut self, dst: &mut Vec<i16>) {
        let Some(active) = &self.capture else {
            return;
        };
        while let Some(sample) = active.queue.pop() {
            dst.push(sample);
        }
    }

    /// Lazily open the dedicated voice output stream and push one 20 ms mixed
    /// 16 kHz mono frame. Silently no-ops on headless hosts.
    pub fn push_playout_frame(&mut self, frame: &[f32; VOICE_FRAME_SAMPLES], has_audio: bool) {
        if let Some(active) = &self.playout {
            if active.failed.load(Ordering::Acquire) {
                self.playout = None;
                self.output_status = Some("Voice output device disconnected.".to_owned());
                self.playout_retry_suppressed = true;
            }
        }
        if self.playout.is_none() {
            if !has_audio || self.playout_retry_suppressed {
                return;
            }
            match open_playout_stream() {
                Ok(active) => {
                    self.playout = Some(active);
                    self.output_status = None;
                }
                Err(reason) => {
                    self.output_status = Some(reason.to_string());
                    self.playout_retry_suppressed = true;
                    return;
                }
            }
        }
        if let Some(active) = &self.playout {
            for &sample in frame {
                if active.queue.push(sample).is_err() {
                    let _ = active.queue.pop();
                    let _ = active.queue.push(sample);
                }
            }
        }
    }
}

fn open_capture_stream(preferred_name: Option<&str>) -> Result<ActiveCapture, VoiceIoError> {
    let host = cpal::default_host();
    let device = if let Some(target_name) = preferred_name {
        let found = host
            .input_devices()
            .ok()
            .and_then(|mut iter| {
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
    let channels = config.channels;
    let rate_hz = config.sample_rate;

    let queue = Arc::new(ArrayQueue::new(CAPTURE_QUEUE_SAMPLES));
    let failed = Arc::new(AtomicBool::new(false));

    let q_cb = Arc::clone(&queue);
    let err_flag = Arc::clone(&failed);
    let err_fn = move |_err| {
        err_flag.store(true, Ordering::Release);
    };

    let stream = match sample_format {
        SampleFormat::F32 => {
            let mut down = CaptureDownsampler::new(rate_hz, channels);
            let mut scratch = Vec::with_capacity(VOICE_FRAME_SAMPLES * 2);
            device.build_input_stream(
                config,
                move |data: &[f32], _| {
                    scratch.clear();
                    down.push_interleaved_f32(data, &mut scratch);
                    push_ring_i16(&q_cb, &scratch);
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I16 => {
            let mut down = CaptureDownsampler::new(rate_hz, channels);
            let mut f32_buf = Vec::new();
            let mut scratch = Vec::with_capacity(VOICE_FRAME_SAMPLES * 2);
            device.build_input_stream(
                config,
                move |data: &[i16], _| {
                    f32_buf.clear();
                    f32_buf.extend(data.iter().map(|&s| f32::from(s) / f32::from(i16::MAX)));
                    scratch.clear();
                    down.push_interleaved_f32(&f32_buf, &mut scratch);
                    push_ring_i16(&q_cb, &scratch);
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut down = CaptureDownsampler::new(rate_hz, channels);
            let mut f32_buf = Vec::new();
            let mut scratch = Vec::with_capacity(VOICE_FRAME_SAMPLES * 2);
            device.build_input_stream(
                config,
                move |data: &[u16], _| {
                    f32_buf.clear();
                    f32_buf.extend(
                        data.iter()
                            .map(|&s| (f32::from(s) - 32768.0) / 32768.0),
                    );
                    scratch.clear();
                    down.push_interleaved_f32(&f32_buf, &mut scratch);
                    push_ring_i16(&q_cb, &scratch);
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I32 => {
            let mut down = CaptureDownsampler::new(rate_hz, channels);
            let mut f32_buf = Vec::new();
            let mut scratch = Vec::with_capacity(VOICE_FRAME_SAMPLES * 2);
            device.build_input_stream(
                config,
                move |data: &[i32], _| {
                    f32_buf.clear();
                    f32_buf.extend(data.iter().map(|&s| (s as f32) / (i32::MAX as f32)));
                    scratch.clear();
                    down.push_interleaved_f32(&f32_buf, &mut scratch);
                    push_ring_i16(&q_cb, &scratch);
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

    Ok(ActiveCapture {
        _stream: stream,
        device_name: preferred_name.map(ToOwned::to_owned),
        queue,
        failed,
    })
}

fn push_ring_i16(queue: &ArrayQueue<i16>, samples: &[i16]) {
    for &sample in samples {
        if queue.push(sample).is_err() {
            let _ = queue.pop();
            let _ = queue.push(sample);
        }
    }
}

fn open_playout_stream() -> Result<ActivePlayout, VoiceIoError> {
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

    let queue = Arc::new(ArrayQueue::new(PLAYOUT_QUEUE_SAMPLES));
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
            let mut scratch = Vec::new();
            device.build_output_stream(
                config,
                move |data: &mut [i16], _| {
                    scratch.resize(data.len(), 0.0);
                    up.render_interleaved(&mut scratch, channels, || q_cb.pop());
                    for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                        *dst = (src.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut up = PlayoutUpsampler::new(rate_hz);
            let mut scratch = Vec::new();
            device.build_output_stream(
                config,
                move |data: &mut [u16], _| {
                    scratch.resize(data.len(), 0.0);
                    up.render_interleaved(&mut scratch, channels, || q_cb.pop());
                    for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                        *dst = ((src.clamp(-1.0, 1.0) * 0.5 + 0.5) * 65535.0).round() as u16;
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I32 => {
            let mut up = PlayoutUpsampler::new(rate_hz);
            let mut scratch = Vec::new();
            device.build_output_stream(
                config,
                move |data: &mut [i32], _| {
                    scratch.resize(data.len(), 0.0);
                    up.render_interleaved(&mut scratch, channels, || q_cb.pop());
                    for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                        *dst = (src.clamp(-1.0, 1.0) * (i32::MAX as f32)).round() as i32;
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

    Ok(ActivePlayout {
        _stream: stream,
        queue,
        failed,
    })
}
