//! Experimental two-field rollback: what a room negotiates, and the order in
//! which one member samples, predicts, confirms and publishes.
//!
//! No sockets, clocks or emulator here. [`SeatLog`] is everyone's authoritative
//! input, [`SpeculativeEngine`] is the rewindable game. This file names only
//! `fn64-runtime` types so that the engine's own tests can include it.

use fn64_runtime::{ContInput, ControllerPort, ControllerPortSet, SimulationStateDigest};
use std::ops::Range;

/// Bump on any change to what a speculating member must do. Members with
/// another version play delayed lockstep together.
pub const ROLLBACK_CAPABILITY_VERSION: u16 = 1;
pub const MAX_SPECULATIVE_FIELDS: u8 = 2;

/// Fields a match may speculate: the least that the room asked for and every
/// member supports. Zero is delayed lockstep.
pub fn negotiate(room: u8, members: impl IntoIterator<Item = u8>) -> u8 {
    members
        .into_iter()
        .fold(room.min(MAX_SPECULATIVE_FIELDS), u8::min)
}

/// Speculation hides one poll of the delay. One poll always remains, so a
/// member's own input is in its log before its game asks for it.
pub fn agreed_delay(lockstep: u8, max_speculative_fields: u8) -> u8 {
    if max_speculative_fields == 0 {
        lockstep
    } else {
        lockstep.saturating_sub(1).max(1)
    }
}

/// Every seat's authoritative pads, by controller poll.
pub trait SeatLog {
    /// `None` until this poll and all earlier ones are known for `port`. A
    /// pad that was returned once never changes.
    fn authority(&self, port: ControllerPort, poll: u64) -> Option<ContInput>;
    /// Log this member's pads, in ascending port order, and send them.
    fn local_input(&mut self, poll: u64, pads: Vec<ContInput>);
    /// Log the state that every seat's authority produced, and send it.
    fn local_digest(&mut self, poll: u64, digest: SimulationStateDigest);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// One video field ended.
    Field,
    /// The guest asks for this poll next.
    Waiting(u64),
    Committed(u64),
    /// Nothing ran. This poll's authority, and nothing else, lets it run on.
    Stalled(u64),
}

/// A game that predicts missing pads for a bounded number of guest fields and
/// corrects itself from a checkpoint.
pub trait SpeculativeEngine {
    type Error;

    /// Polls that still take input, from the oldest unpublished one.
    fn window(&self) -> Range<u64>;
    /// Returns whether `pad` contradicts a prediction that was already played.
    fn submit(
        &mut self,
        poll: u64,
        port: ControllerPort,
        pad: ContInput,
    ) -> Result<bool, Self::Error>;
    /// Correct what [`Self::submit`] contradicted, then run to one boundary.
    fn advance(&mut self) -> Result<Progress, Self::Error>;
    /// Publish, once and in order, polls that only authority produced.
    fn drain_confirmed(&mut self, publish: &mut dyn FnMut(u64, SimulationStateDigest));
}

/// The game stands still at its speculation horizon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stall {
    pub poll: u64,
    /// Seats whose input for that poll has not arrived.
    pub missing: ControllerPortSet,
    /// Steps taken without any progress, this one included.
    pub steps: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Ran(Progress),
    Stalled(Stall),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Steps that rewound at least one wrong prediction.
    pub corrections: u64,
    /// Separate waits at the horizon.
    pub stalls: u64,
    /// Steps spent in those waits.
    pub stalled_steps: u64,
}

pub struct Speculation {
    ports: ControllerPortSet,
    local: ControllerPortSet,
    delay: u64,
    /// Per port, the first poll the engine has no authority for.
    fed: [u64; 4],
    /// First poll this member has not sampled. A rewind never moves it back,
    /// so every local input is sampled and sent once.
    next_local: u64,
    waiting: Option<u64>,
    released: u64,
    stall: Option<Stall>,
    stats: Stats,
}

impl Speculation {
    /// `local` is the part of `ports` this member samples; a watcher has none.
    pub fn new(ports: ControllerPortSet, local: ControllerPortSet, delay: u8) -> Self {
        Self {
            ports,
            local,
            delay: delay.into(),
            fed: [0; 4],
            next_local: 0,
            waiting: None,
            released: 0,
            stall: None,
            stats: Stats::default(),
        }
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// The wait in progress, if the last step could not run.
    pub fn stall(&self) -> Option<Stall> {
        self.stall
    }

    /// Polls whose digests were released.
    pub fn released(&self) -> u64 {
        self.released
    }

    /// Feed what has arrived, run the engine to one boundary, and release what
    /// is now confirmed. `sample` reads a local controller for a given poll.
    ///
    /// A stall is not an error: call again once more input has arrived. When
    /// the room drops the missing seat, its idle pads are that input.
    pub fn step<E: SpeculativeEngine>(
        &mut self,
        engine: &mut E,
        log: &mut impl SeatLog,
        sample: impl FnMut(u64, ControllerPort) -> ContInput,
    ) -> Result<Step, E::Error> {
        self.sample(log, sample);
        let end = engine.window().end;
        let mut corrected = false;
        for port in self.ports.iter() {
            let fed = &mut self.fed[port.index()];
            while *fed < end {
                // No one could sample these in time, so no one waits for them.
                let agreed = (*fed < self.delay).then(ContInput::default);
                let Some(pad) = agreed.or_else(|| log.authority(port, *fed)) else {
                    break;
                };
                corrected |= engine.submit(*fed, port, pad)?;
                *fed += 1;
            }
        }
        self.stats.corrections += u64::from(corrected);
        let progress = engine.advance()?;
        let released = &mut self.released;
        engine.drain_confirmed(&mut |poll, digest| {
            assert_eq!(poll, *released, "confirmed polls are released in order");
            *released += 1;
            log.local_digest(poll, digest);
        });
        if let Progress::Waiting(poll) = progress {
            self.waiting = Some(poll);
        }
        let Progress::Stalled(poll) = progress else {
            self.stall = None;
            return Ok(Step::Ran(progress));
        };
        let missing = self.ports.iter();
        let missing = missing.filter(|&port| log.authority(port, poll).is_none());
        let stall = Stall {
            poll,
            missing: ControllerPortSet::from_ports(missing),
            steps: self.stall.map_or(1, |stall| stall.steps + 1),
        };
        self.stats.stalls += u64::from(stall.steps == 1);
        self.stats.stalled_steps += 1;
        self.stall = Some(stall);
        Ok(Step::Stalled(stall))
    }

    /// Polls before `delay` are idle for every seat. They are logged all the
    /// same, because a log has no gaps.
    fn sample(
        &mut self,
        log: &mut impl SeatLog,
        mut sample: impl FnMut(u64, ControllerPort) -> ContInput,
    ) {
        if self.local.is_empty() {
            return;
        }
        let end = self
            .waiting
            .map_or(self.delay, |poll| poll + self.delay + 1);
        for poll in self.next_local..end {
            let pads = self.local.iter().map(|port| match poll < self.delay {
                true => ContInput::default(),
                false => sample(poll, port),
            });
            log.local_input(poll, pads.collect());
        }
        self.next_local = self.next_local.max(end);
    }
}
