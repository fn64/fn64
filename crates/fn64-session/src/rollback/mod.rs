//! Socket-free rollback on the dynamic GuestKernel lane. The pump stops
//! before SI admission so a missing input can never run without a checkpoint.

mod audio;
#[cfg(test)]
mod tests;

use crate::{InstalledRom, StartOptions, GUEST_RDRAM_LEN};
use audio::{Audio, Cut, Pending};
pub use audio::{AudioEvent, RumbleEvent};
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
/// Retained polls. A guest that polls more than twice per field exhausts this
/// before the field horizon, and waits there the same way.
pub const WINDOW_POLLS: usize = 4;
/// More CPU cycles than any NTSC or PAL field. It bounds a prediction that
/// turned the VI off, whose fields would otherwise never elapse.
const FIELD_CYCLES: u64 = 2_000_000;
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
    #[error("the guest idles with no device event left to wake it")]
    Halted,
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
    /// The guest crashed or halted while this poll still held a prediction.
    /// Only its authoritative input can rewind the fault or make it real.
    Faulted(Poll),
}

/// Only the in-order confirmed drain can expose these to a host sink.
pub struct Confirmed<'a> {
    pub poll: Poll,
    pub digest: SimulationStateDigest,
    pub audio: &'a [AudioEvent],
    pub pcm: &'a [i16],
    /// Every motor transition since the previous confirmed poll, in order.
    pub rumble: &'a [RumbleEvent],
    /// Save media yields its image only when it changed since the last poll.
    pub cartridge: Option<&'a [u8]>,
    pub paks: [Option<&'a [u8]>; 4],
}

#[derive(Default)]
struct Effects {
    cartridge: Option<Vec<u8>>,
    paks: [Option<Vec<u8>>; 4],
}

impl Effects {
    fn current() -> Self {
        Self {
            cartridge: save_state::live_saves().0,
            paks: save_state::rollback::controller_paks(),
        }
    }
}

fn motors() -> [bool; 4] {
    std::array::from_fn(fn64_abi::rumble_active)
}

fn changed<'a>(now: &'a Option<Vec<u8>>, last: &Option<Vec<u8>>) -> Option<&'a [u8]> {
    now.as_deref()
        .filter(|bytes| Some(*bytes) != last.as_deref())
}

/// Why no further instruction can run on the current timeline.
enum Stop {
    Crashed(Box<fn64_abi::GuestCrashReport>),
    Halted,
}

struct Entry {
    checkpoint: Checkpoint,
    authority: [Option<ContInput>; 4],
    used: Option<InputBundle>,
    field: u64,
    time: u64,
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
            time: 0,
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
    horizon: u64,
    motors: [bool; 4],
    stop: Option<Stop>,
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
            horizon: HORIZON_FIELDS,
            motors: motors(),
            stop: None,
        })
    }

    /// Lower the speculation cap. Zero never predicts: a poll then waits for
    /// every seat, which is delayed lockstep.
    pub fn limit_fields(&mut self, fields: u64) -> Result<(), Error> {
        if fields > HORIZON_FIELDS || self.unconfirmed().is_some() {
            return Err(Error::Input);
        }
        self.horizon = fields;
        Ok(())
    }

    /// The next poll the simulation will admit.
    pub fn next(&self) -> Poll {
        self.next
    }

    /// The oldest admitted poll that still rests on a prediction.
    pub fn unconfirmed(&self) -> Option<Poll> {
        self.used()
            .find(|(_, e)| !e.complete(self.ports) || e.mismatch())
            .map(|(poll, _)| poll)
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

    /// Log one seat's authoritative pad. Returns whether it contradicts what
    /// the guest was already given.
    pub fn submit(&mut self, poll: Poll, port: Port, pad: ContInput) -> Result<bool, Error> {
        let i = self.index(poll)?;
        let slot = &self.ring[i];
        if !self.ports.contains(port) || slot.authority[port.index()].is_some_and(|v| v != pad) {
            return Err(Error::Input);
        }
        let wrong = slot.used.is_some_and(|b| b.input(port) != Some(pad));
        if wrong && self.field() - slot.field > self.horizon {
            return Err(Error::Horizon(poll));
        }
        self.ring[i].authority[port.index()] = Some(pad);
        Ok(wrong)
    }

    /// Whether input still in transit can clear this [`Self::advance`] error.
    pub fn awaits_input(&self, error: &Error) -> bool {
        match error {
            Error::Horizon(_) | Error::Missing(_) => true,
            // A rewind abandons the lost audio with the prediction.
            Error::AudioCapacity => self.unconfirmed().is_some(),
            // Only a prediction needs the checkpoint that was refused.
            Error::State(SaveStateError::Busy(_)) => {
                let next = &self.ring[self.next.get() as usize % WINDOW_POLLS];
                !next.complete(self.ports)
            }
            _ => false,
        }
    }

    /// The guest time at which the oldest prediction must stop.
    fn check_horizon(&self) -> Result<Option<(Poll, u64)>, Error> {
        let Some(poll) = self.unconfirmed() else {
            return Ok(None);
        };
        let entry = &self.ring[self.index(poll)?];
        if self.field() - entry.field >= self.horizon {
            return Err(Error::Horizon(poll));
        }
        Ok(Some((poll, entry.time + self.horizon * FIELD_CYCLES)))
    }

    /// Advance to one VI edge or the next SI wait, whichever comes first.
    /// Call again at a wait to supply that poll from the input log.
    ///
    /// [`Error::Horizon`], [`Error::Missing`], [`Error::AudioCapacity`] and
    /// `Busy` refusals admit nothing, so the same call may be repeated once
    /// more input has arrived.
    pub fn advance(&mut self) -> Result<Boundary, Error> {
        self.reconcile()?;
        if self.stop.is_some() {
            return self.stopped();
        }
        self.check_audio()?;
        if fn64_abi::authoritative_controller_poll_ordinal() != Some(self.next) {
            return Err(Error::Boundary);
        }
        self.pump()
    }

    fn stopped(&mut self) -> Result<Boundary, Error> {
        if let Some(poll) = self.unconfirmed() {
            self.boundary = Boundary::Faulted(poll);
            return Ok(self.boundary);
        }
        Err(match self.stop.as_ref().expect("the guest stopped") {
            Stop::Crashed(report) => Error::Guest(report.clone()),
            Stop::Halted => Error::Halted,
        })
    }

    /// Lost guest audio cannot be recovered, except by rewinding past it.
    fn check_audio(&self) -> Result<(), Error> {
        if self.pending.borrow().overflow || self.used().any(|(_, e)| e.audio.overflow) {
            return Err(Error::AudioCapacity);
        }
        Ok(())
    }

    fn observe_motors(&mut self) {
        let now = motors();
        for port in Port::ALL {
            let on = now[port.index()];
            if on != self.motors[port.index()] {
                let at = fn64_abi::sim_time();
                self.pending
                    .borrow_mut()
                    .push_rumble(RumbleEvent { port, on, at });
            }
        }
        self.motors = now;
    }

    /// One scheduler step, or one jump to the next device event when idle.
    fn step(&mut self) -> Result<(), Stop> {
        let crashed = |report| Stop::Crashed(Box::new(report));
        if !fn64_abi::try_run_one_step().map_err(crashed)?
            && fn64_abi::controller_input_wait().is_none()
        {
            let deadline = fn64_abi::next_device_deadline().ok_or(Stop::Halted)?;
            fn64_abi::try_advance_virtual_time(deadline.max(fn64_abi::sim_time()))
                .map_err(crashed)?;
        }
        Ok(())
    }

    fn pump(&mut self) -> Result<Boundary, Error> {
        let limit = self.check_horizon()?;
        if fn64_abi::controller_input_wait().is_some() {
            return self.commit();
        }
        let start = field_ordinal();
        loop {
            if let Some((poll, _)) = limit.filter(|(_, until)| fn64_abi::sim_time() >= *until) {
                return Err(Error::Horizon(poll));
            }
            if let Err(stop) = self.step() {
                self.stop = Some(stop);
                return self.stopped();
            }
            self.observe_motors();
            self.check_audio()?;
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
        self.check_audio()?;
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
                            .filter(|_| self.horizon != 0)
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
        let cut = self.pending.borrow().cut();
        let time = fn64_abi::sim_time();
        self.machine.supply(bundle)?;
        // The guest owns this poll from here on, so log it before anything
        // that can fail: a later correction finds its rewind point here.
        let resumed = fn64_abi::try_resume_held_controller_time_target();
        self.observe_motors();
        let entry = &mut self.ring[i];
        entry.audio_cut = cut;
        entry.field = field;
        entry.time = time;
        entry.used = Some(bundle);
        entry.digest = None;
        let mut pending = self.pending.borrow_mut();
        std::mem::swap(&mut *pending, &mut entry.audio);
        pending.truncate(Cut::default());
        drop(pending);
        self.next = next;
        self.boundary = Boundary::Committed(poll);
        if let Err(report) = resumed {
            self.stop = Some(Stop::Crashed(Box::new(report)));
            return self.stopped();
        }
        if fn64_abi::authoritative_controller_poll_ordinal() != Some(next) {
            return Err(Error::Boundary);
        }
        let entry = &mut self.ring[i];
        entry.effects = Effects::current();
        entry.digest = Some(fn64_abi::simulation_state_digest()?);
        Ok(self.boundary)
    }

    /// Rewind once at the earliest disagreement and replay to the field the
    /// abandoned timeline had reached. The corrected guest may poll at other
    /// instants, so which boundary it stops at there is its own business.
    /// Neither the seat log nor transport state is rewound. Only the
    /// corrected suffix can be drained.
    pub fn reconcile(&mut self) -> Result<(), Error> {
        let Some(poll) = self.used().find(|(_, e)| e.mismatch()).map(|(p, _)| p) else {
            return Ok(());
        };
        let target = self.field();
        let i = self.index(poll)?;
        let depth = target - self.ring[i].field;
        if depth > self.horizon {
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
        self.stop = None;
        self.motors = motors();
        while self.field() < target && self.stop.is_none() {
            match self.pump() {
                Ok(_) => (),
                // Nothing was admitted. The next advance reports it again.
                Err(Error::Horizon(_) | Error::State(SaveStateError::Busy(_))) => break,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn drain_confirmed(&mut self, mut publish: impl FnMut(Confirmed<'_>)) {
        while self.first < self.next {
            let poll = self.first;
            let entry = &mut self.ring[poll.get() as usize % WINDOW_POLLS];
            if !entry.complete(self.ports) || entry.mismatch() || entry.audio.overflow {
                break;
            }
            // A poll whose admission crashed the guest has no state to attest.
            let Some(digest) = entry.digest.take() else {
                break;
            };
            self.first = poll
                .checked_next()
                .expect("committed ordinal has a successor");
            self.previous = entry.used.take();
            entry.authority = [None; 4];
            let last = std::mem::replace(&mut self.published, std::mem::take(&mut entry.effects));
            let current = &self.published;
            publish(Confirmed {
                poll,
                digest,
                audio: &entry.audio.events,
                pcm: &entry.audio.samples,
                rumble: &entry.audio.rumble,
                cartridge: changed(&current.cartridge, &last.cartridge),
                paks: std::array::from_fn(|p| changed(&current.paks[p], &last.paks[p])),
            });
            entry.audio.truncate(Cut::default());
        }
    }
}
