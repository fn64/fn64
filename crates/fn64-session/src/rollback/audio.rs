use fn64_audio::{
    AudioBackend, AudioConfig, AudioError, GuestPcm16, GuestSampleRateHz, HostFrameCount,
};
use fn64_runtime::{device::AiSamplePeriod, AiDmaId, AiDmaStart, ControllerPort};
use std::{cell::RefCell, rc::Rc};

/// Guest AI only. Device playback and host idle padding belong after confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioEvent {
    Period(AiSamplePeriod),
    Rate(GuestSampleRateHz),
    Queue { dma: Option<AiDmaId>, slots: usize },
    Start(AiDmaStart),
    Retime(AiDmaId),
}

/// A Rumble Pak motor changing state at device time `at`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RumbleEvent {
    pub port: ControllerPort,
    pub on: bool,
    pub at: u64,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Cut {
    events: usize,
    rumble: usize,
    samples: usize,
}

/// Guest output staged until its poll is confirmed. All of it is cut at the
/// same point, so a rewind abandons motor changes together with their audio.
pub(super) struct Audio {
    pub events: Vec<AudioEvent>,
    pub rumble: Vec<RumbleEvent>,
    pub samples: Vec<i16>,
    pub overflow: bool,
}

impl Audio {
    pub fn new() -> Self {
        Self {
            events: Vec::with_capacity(1024),
            rumble: Vec::with_capacity(1024),
            samples: Vec::with_capacity(128 * 1024),
            overflow: false,
        }
    }

    pub fn cut(&self) -> Cut {
        Cut {
            events: self.events.len(),
            rumble: self.rumble.len(),
            samples: self.samples.len(),
        }
    }

    pub fn truncate(&mut self, cut: Cut) {
        self.events.truncate(cut.events);
        self.rumble.truncate(cut.rumble);
        self.samples.truncate(cut.samples);
        self.overflow = false;
    }

    fn push(&mut self, event: AudioEvent) {
        if self.events.len() == self.events.capacity() {
            self.overflow = true;
        } else {
            self.events.push(event);
        }
    }

    pub fn push_rumble(&mut self, event: RumbleEvent) {
        if self.rumble.len() == self.rumble.capacity() {
            self.overflow = true;
        } else {
            self.rumble.push(event);
        }
    }
}

pub(super) struct Pending(pub Rc<RefCell<Audio>>);

impl Pending {
    fn queue(&self, dma: Option<AiDmaId>, pcm: GuestPcm16<'_>) {
        let mut log = self.0.borrow_mut();
        let slots = pcm.samples().len();
        if slots > log.samples.capacity() - log.samples.len() {
            log.overflow = true;
            return;
        }
        log.push(AudioEvent::Queue { dma, slots });
        log.samples.extend_from_slice(pcm.samples());
    }
}

impl AudioBackend for Pending {
    fn create(&mut self, _: &AudioConfig) -> Result<(), AudioError> {
        Ok(())
    }

    fn queue_samples(&mut self, pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
        self.queue(None, pcm);
        Ok(())
    }

    fn queue_dma(&mut self, id: AiDmaId, pcm: GuestPcm16<'_>) -> Result<(), AudioError> {
        self.queue(Some(id), pcm);
        Ok(())
    }

    fn notify_dma_started(&mut self, start: AiDmaStart) -> Result<(), AudioError> {
        self.0.borrow_mut().push(AudioEvent::Start(start));
        Ok(())
    }

    fn notify_dma_retimed(&mut self, id: AiDmaId) {
        self.0.borrow_mut().push(AudioEvent::Retime(id));
    }

    fn frames_remaining(&self) -> Result<HostFrameCount, AudioError> {
        Ok(HostFrameCount::new(0))
    }

    fn set_frequency(&mut self, hz: GuestSampleRateHz) {
        self.0.borrow_mut().push(AudioEvent::Rate(hz));
    }

    fn set_sample_period(&mut self, period: AiSamplePeriod) {
        self.0.borrow_mut().push(AudioEvent::Period(period));
    }
}
