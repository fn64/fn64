//! Socket-free rollback on the dynamic GuestKernel lane. The pump stops
//! before SI admission so a missing input can never run without a checkpoint.

mod audio;
#[cfg(test)]
mod tests;

use crate::{InstalledRom, StartOptions, GUEST_RDRAM_LEN};
pub use audio::AudioEvent;
use audio::{Audio, Cut, Pending};
use fn64_abi::save_moment_census::field_ordinal;
use fn64_abi::save_state::{
    self,
    rollback::{Checkpoint, Machine, Readback},
    SaveStateError,
};
use fn64_render_wgpu::{DpcReadbackMode, WgpuBackend};
use fn64_runtime::{
    ContInput, ControllerPollOrdinal as Poll, ControllerPort as Port, ControllerPortSet,
    InMemorySaveStorage, InputBundle, NetplaySessionId, SimulationStateDigest,
};
use std::{cell::RefCell, rc::Rc};

pub const HORIZON_FIELDS: u64 = 2;
pub const WINDOW_POLLS: usize = 4;
pub const OWNER_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    State(#[from] SaveStateError),
    #[error(transparent)]
    Digest(#[from] fn64_abi::SimulationStateDigestError),
    #[error("rollback boot failed: {0}")]
    Boot(#[from] crate::SessionError),
    #[error("rollback guest stopped: {0}")]
    Guest(Box<fn64_abi::GuestCrashReport>),
    #[error("poll {0:?} is outside the rollback window")]
    Horizon(Poll),
    #[error("input for {0:?} is missing")]
    Missing(Poll),
    #[error("invalid or conflicting input")]
    Input,
    #[error("pending guest audio exceeded the rollback budget")]
    AudioCapacity,
    #[error("the simulation is not at the expected SI boundary")]
    Boundary,
}

impl From<fn64_abi::GuestCrashReport> for Error {
    fn from(report: fn64_abi::GuestCrashReport) -> Self {
        Self::Guest(Box::new(report))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    Field,
    Waiting(Poll),
    Committed(Poll),
}

/// Only the in-order confirmed drain can expose these to a host sink.
pub struct Confirmed<'a> {
    pub poll: Poll,
    pub digest: SimulationStateDigest,
    pub audio: &'a [AudioEvent],
    pub pcm: &'a [i16],
    /// Only transitions are published. Unchanged media similarly yields None.
    pub rumble: [Option<bool>; 4],
    pub cartridge: Option<&'a [u8]>,
    pub pak: Option<&'a [u8]>,
}

#[derive(Default)]
struct Effects {
    rumble: [bool; 4],
    cartridge: Option<Vec<u8>>,
    pak: Option<Vec<u8>>,
}

impl Effects {
    fn current() -> Self {
        let (cartridge, pak) = save_state::live_saves();
        Self {
            rumble: std::array::from_fn(fn64_abi::rumble_active),
            cartridge,
            pak,
        }
    }
}

struct Entry {
    checkpoint: Checkpoint,
    authority: [Option<ContInput>; 4],
    used: Option<InputBundle>,
    field: u64,
    audio_cut: Cut,
    audio: Audio,
    effects: Effects,
    digest: Option<SimulationStateDigest>,
}

impl Entry {
    fn new() -> Self {
        Self {
            checkpoint: Checkpoint::new(OWNER_BYTES),
            authority: [None; 4],
            used: None,
            field: 0,
            audio_cut: Cut::default(),
            audio: Audio::new(),
            effects: Effects::default(),
            digest: None,
        }
    }

    fn complete(&self, ports: ControllerPortSet) -> bool {
        ports.iter().all(|p| self.authority[p.index()].is_some())
    }

    fn mismatch(&self) -> bool {
        self.used.is_some_and(|used| {
            used.inputs()
                .any(|(port, pad)| self.authority[port.index()].is_some_and(|actual| actual != pad))
        })
    }
}

pub struct Rollback {
    machine: Machine,
    session: NetplaySessionId,
    ports: ControllerPortSet,
    ring: [Entry; WINDOW_POLLS],
    first: Poll,
    next: Poll,
    previous: Option<InputBundle>,
    published: Effects,
    pending: Rc<RefCell<Audio>>,
    // The ABI field census never rewinds. Subtract abandoned VI work only.
    discarded_fields: u64,
    ack: [Option<Poll>; 4],
    boundary: Boundary,
}

impl Rollback {
    /// Consumes the actual backend before trait erasure and boots with no
    /// generated bank. No file-backed store or device audio sink is installed.
    pub fn start(
        installed: InstalledRom,
        renderer: WgpuBackend,
        dpc: fn64_render::RawDpcAbiSession,
        session: NetplaySessionId,
        ports: ControllerPortSet,
        media: Option<(fn64_abi::CartridgeSaveType, InMemorySaveStorage)>,
    ) -> Result<Self, Error> {
        if ports.is_empty()
            || media.as_ref().is_some_and(|(chip, store)| {
                chip.byte_len() != fn64_runtime::SaveStorage::len(store)
            })
        {
            return Err(Error::Input);
        }
        if installed.rom().uses_host_kernel() {
            return Err(SaveStateError::Unsupported("rollback requires GuestKernel").into());
        }
        let readback = match renderer.dpc_readback_mode() {
            DpcReadbackMode::MaterializeHostDigest => Readback::MaterializeHostDigest,
            DpcReadbackMode::DeferredGpuResident => Readback::DeferredGpuResident,
        };
        if let Some(reason) = readback.blocker() {
            return Err(SaveStateError::from(reason).into());
        }
        crate::configure_interactive_observation();
        fn64_abi::set_audio_task_lle_accuracy();
        let pending = Rc::new(RefCell::new(Audio::new()));
        fn64_abi::set_audio_backend(Box::new(Pending(pending.clone())), GUEST_RDRAM_LEN);
        match media {
            Some((kind, storage)) => fn64_abi::set_cartridge_save(kind, Box::new(storage)),
            None => fn64_abi::configure_no_cartridge_save(),
        }
        installed.bind_flash_handle();
        fn64_abi::set_threaded_render_backend(Box::new(renderer), GUEST_RDRAM_LEN);
        fn64_abi::set_raw_dpc_session(dpc);
        installed.start(StartOptions::default())?;
        let machine = Machine::install(readback, session, ports, Poll::ZERO, OWNER_BYTES)?;
        Ok(Self {
            machine,
            session,
            ports,
            ring: std::array::from_fn(|_| Entry::new()),
            first: Poll::ZERO,
            next: Poll::ZERO,
            previous: None,
            published: Effects::current(),
            pending,
            discarded_fields: 0,
            ack: [None; 4],
            boundary: Boundary::Field,
        })
    }

    fn index(&self, poll: Poll) -> Result<usize, Error> {
        if poll < self.first || poll.get() - self.first.get() >= WINDOW_POLLS as u64 {
            return Err(Error::Horizon(poll));
        }
        Ok(poll.get() as usize % WINDOW_POLLS)
    }

    fn used(&self) -> impl Iterator<Item = (Poll, &Entry)> {
        (self.first.get()..self.next.get())
            .map(|i| (Poll::new(i), &self.ring[i as usize % WINDOW_POLLS]))
    }

    fn field(&self) -> u64 {
        field_ordinal() - self.discarded_fields
    }

    /// The transport watermark has no representation in a checkpoint.
    pub fn acknowledge(&mut self, port: Port, through: Poll) -> Result<(), Error> {
        if !self.ports.contains(port) {
            return Err(Error::Input);
        }
        let ack = &mut self.ack[port.index()];
        *ack = (*ack).max(Some(through));
        Ok(())
    }

    pub fn acknowledged(&self, port: Port) -> Option<Poll> {
        self.ack[port.index()]
    }

    pub fn submit(&mut self, poll: Poll, port: Port, pad: ContInput) -> Result<(), Error> {
        let i = self.index(poll)?;
        let slot = &self.ring[i];
        if !self.ports.contains(port) || slot.authority[port.index()].is_some_and(|v| v != pad) {
            return Err(Error::Input);
        }
        if slot.used.is_some_and(|b| b.input(port) != Some(pad))
            && self.field() - slot.field > HORIZON_FIELDS
        {
            return Err(Error::Horizon(poll));
        }
        self.ring[i].authority[port.index()] = Some(pad);
        Ok(())
    }

    fn check_horizon(&self) -> Result<(), Error> {
        if let Some((poll, entry)) = self
            .used()
            .find(|(_, e)| !e.complete(self.ports) || e.mismatch())
        {
            if self.field() - entry.field >= HORIZON_FIELDS {
                return Err(Error::Horizon(poll));
            }
        }
        Ok(())
    }

    /// Advance to one VI edge or the next SI wait, whichever comes first.
    /// Call again at a wait to supply that poll from the input log.
    pub fn advance(&mut self) -> Result<Boundary, Error> {
        if fn64_abi::authoritative_controller_poll_ordinal() != Some(self.next) {
            return Err(Error::Boundary);
        }
        self.reconcile()?;
        self.pump()
    }

    fn pump(&mut self) -> Result<Boundary, Error> {
        self.check_horizon()?;
        if fn64_abi::controller_input_wait().is_some() {
            return self.commit();
        }
        let start = field_ordinal();
        loop {
            if !fn64_abi::try_run_one_step()? && fn64_abi::controller_input_wait().is_none() {
                let deadline = fn64_abi::next_device_deadline().ok_or(Error::Boundary)?;
                fn64_abi::try_advance_virtual_time(deadline.max(fn64_abi::sim_time()))?;
            }
            if self.pending.borrow().overflow {
                return Err(Error::AudioCapacity);
            }
            if let Some(wait) = fn64_abi::controller_input_wait() {
                self.boundary = Boundary::Waiting(wait.ordinal);
                break;
            }
            if field_ordinal() != start {
                self.boundary = Boundary::Field;
                break;
            }
        }
        Ok(self.boundary)
    }

    fn commit(&mut self) -> Result<Boundary, Error> {
        let poll = self.next;
        let i = self.index(poll)?;
        let next = poll.checked_next().ok_or(Error::Horizon(poll))?;
        let previous = self
            .used()
            .last()
            .and_then(|(_, e)| e.used)
            .or(self.previous);
        let field = self.field();
        let entry = &mut self.ring[i];
        let mut pads = entry.authority;
        if !entry.complete(self.ports) {
            for port in self.ports.iter() {
                let pad = &mut pads[port.index()];
                if pad.is_none() {
                    *pad = Some(
                        previous
                            .and_then(|b| b.input(port))
                            .ok_or(Error::Missing(poll))?,
                    );
                }
            }
            self.machine.capture(&mut entry.checkpoint)?;
        }
        let bundle = InputBundle::try_new(
            self.session,
            poll,
            self.ports
                .iter()
                .map(|port| (port, pads[port.index()].expect("resolved seat"))),
        )
        .map_err(|_| Error::Input)?;
        entry.audio_cut = self.pending.borrow().cut();
        self.machine.supply(bundle)?;
        fn64_abi::try_resume_held_controller_time_target()?;
        if fn64_abi::authoritative_controller_poll_ordinal() != Some(next) {
            return Err(Error::Boundary);
        }
        entry.digest = Some(fn64_abi::simulation_state_digest()?);
        entry.field = field;
        entry.used = Some(bundle);
        entry.effects = Effects::current();
        let mut pending = self.pending.borrow_mut();
        if pending.overflow {
            return Err(Error::AudioCapacity);
        }
        std::mem::swap(&mut *pending, &mut entry.audio);
        pending.truncate(Cut::default());
        self.next = next;
        self.boundary = Boundary::Committed(poll);
        Ok(self.boundary)
    }

    /// Rewind once at the earliest disagreement. Neither the seat log nor
    /// transport state is rewound. Only the corrected suffix can be drained.
    pub fn reconcile(&mut self) -> Result<(), Error> {
        let Some(poll) = self.used().find(|(_, e)| e.mismatch()).map(|(p, _)| p) else {
            return Ok(());
        };
        let target = (self.field(), self.boundary);
        let i = self.index(poll)?;
        let depth = target.0 - self.ring[i].field;
        if depth > HORIZON_FIELDS {
            return Err(Error::Horizon(poll));
        }
        let entry = &mut self.ring[i];
        if self.machine.restore(&entry.checkpoint)? != poll {
            return Err(Error::Boundary);
        }
        std::mem::swap(&mut *self.pending.borrow_mut(), &mut entry.audio);
        self.pending.borrow_mut().truncate(entry.audio_cut);
        for n in poll.get()..self.next.get() {
            let slot = &mut self.ring[n as usize % WINDOW_POLLS];
            slot.used = None;
            slot.digest = None;
            slot.audio.truncate(Cut::default());
            slot.effects = Effects::default();
        }
        self.discarded_fields += depth;
        self.next = poll;
        self.boundary = Boundary::Waiting(poll);
        while (self.field(), self.boundary) != target {
            self.pump()?;
            if self.field() > target.0 {
                return Err(Error::Boundary);
            }
        }
        Ok(())
    }

    pub fn drain_confirmed(&mut self, mut publish: impl FnMut(Confirmed<'_>)) {
        while self.first < self.next {
            let poll = self.first;
            let entry = &mut self.ring[poll.get() as usize % WINDOW_POLLS];
            if !entry.complete(self.ports) || entry.mismatch() {
                break;
            }
            self.first = poll
                .checked_next()
                .expect("committed ordinal has a successor");
            self.previous = entry.used.take();
            entry.authority = [None; 4];
            let last = std::mem::replace(&mut self.published, std::mem::take(&mut entry.effects));
            let current = &self.published;
            publish(Confirmed {
                poll,
                digest: entry.digest.take().expect("committed poll has a digest"),
                audio: &entry.audio.events,
                pcm: &entry.audio.samples,
                rumble: std::array::from_fn(|p| {
                    (current.rumble[p] != last.rumble[p]).then_some(current.rumble[p])
                }),
                cartridge: current
                    .cartridge
                    .as_deref()
                    .filter(|bytes| Some(*bytes) != last.cartridge.as_deref()),
                pak: current
                    .pak
                    .as_deref()
                    .filter(|bytes| Some(*bytes) != last.pak.as_deref()),
            });
            entry.audio.truncate(Cut::default());
        }
    }
}
