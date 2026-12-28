//! Android audio backend wrapper over `fn64_audio::CpalBackend` (AAudio on
//! Android) with graceful silent fallback when running on a headless/muted
//! emulator without an active output device.

use fn64_audio::{
    AudioBackend, AudioConfig, AudioError, AudioStreamHealth, GuestPcm16, GuestSampleRateHz,
    HostFrameCount, HostSampleRateHz,
};
use fn64_runtime::device::AiSamplePeriod;

/// Silent sink used when `CpalBackend` cannot open an AAudio stream (for
/// example on a `-no-audio` emulator) or during headless unit tests.
pub struct SilentAudioBackend {
    ready: bool,
    queued_slots: u64,
}

impl SilentAudioBackend {
    pub fn new() -> Self {
        Self {
            ready: false,
            queued_slots: 0,
        }
    }
}

impl Default for SilentAudioBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for SilentAudioBackend {
    fn create(&mut self, _cfg: &AudioConfig) -> Result<(), AudioError> {
        self.ready = true;
        Ok(())
    }

    fn queue_samples(&mut self, _pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
        if !self.ready {
            return Err(AudioError::NotReady("silent sink not created"));
        }
        self.queued_slots = self.queued_slots.saturating_add(1);
        Ok(())
    }

    fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
        if !self.ready {
            return Err(AudioError::NotReady("silent sink not created"));
        }
        Ok(HostFrameCount::new(0))
    }

    fn set_frequency(&mut self, _sample_rate_hz: GuestSampleRateHz) {}

    fn set_sample_period(&mut self, _period: AiSamplePeriod) {}
}

/// Live `CpalBackend` (AAudio on Android) that degrades cleanly to
/// [`SilentAudioBackend`] if stream creation fails on a headless emulator.
pub struct AndroidAudioBackend {
    cpal: fn64_audio::CpalBackend,
    silent: SilentAudioBackend,
    using_silent_fallback: bool,
}

impl AndroidAudioBackend {
    pub fn new() -> Self {
        Self {
            cpal: fn64_audio::CpalBackend::new(),
            silent: SilentAudioBackend::new(),
            using_silent_fallback: false,
        }
    }
}

impl Default for AndroidAudioBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBackend for AndroidAudioBackend {
    fn create(&mut self, cfg: &AudioConfig) -> Result<(), AudioError> {
        match self.cpal.create(cfg) {
            Ok(()) => {
                self.using_silent_fallback = false;
                log::info!(
                    "audio: cpal AAudio stream active ({} Hz, {} ch)",
                    cfg.sample_rate_hz.get(),
                    cfg.channels.get()
                );
                Ok(())
            }
            Err(err) => {
                self.using_silent_fallback = true;
                log::warn!(
                    "audio: cpal AAudio init unavailable ({err}); falling back to silent sink"
                );
                self.silent.create(cfg)
            }
        }
    }

    fn queue_samples(&mut self, pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
        if self.using_silent_fallback {
            self.silent.queue_samples(pcm)
        } else {
            self.cpal.queue_samples(pcm)
        }
    }

    fn queue_dma(
        &mut self,
        id: fn64_runtime::AiDmaId,
        pcm: GuestPcm16<'_>,
    ) -> Result<(), AudioError> {
        if self.using_silent_fallback {
            self.silent.queue_dma(id, pcm)
        } else {
            self.cpal.queue_dma(id, pcm)
        }
    }

    fn notify_dma_started(&mut self, start: fn64_runtime::AiDmaStart) -> Result<(), AudioError> {
        if self.using_silent_fallback {
            self.silent.notify_dma_started(start)
        } else {
            self.cpal.notify_dma_started(start)
        }
    }

    fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
        if self.using_silent_fallback {
            self.silent.frames_remaining()
        } else {
            self.cpal.frames_remaining()
        }
    }

    fn set_frequency(&mut self, sample_rate_hz: GuestSampleRateHz) {
        if self.using_silent_fallback {
            self.silent.set_frequency(sample_rate_hz);
        } else {
            self.cpal.set_frequency(sample_rate_hz);
        }
    }

    fn set_sample_period(&mut self, period: AiSamplePeriod) {
        if self.using_silent_fallback {
            self.silent.set_sample_period(period);
        } else {
            self.cpal.set_sample_period(period);
        }
    }

    fn stream_rate_hz(&self) -> Option<HostSampleRateHz> {
        if self.using_silent_fallback {
            None
        } else {
            self.cpal.stream_rate_hz()
        }
    }

    fn stream_health(&self) -> Option<AudioStreamHealth> {
        if self.using_silent_fallback {
            None
        } else {
            self.cpal.stream_health()
        }
    }
}
