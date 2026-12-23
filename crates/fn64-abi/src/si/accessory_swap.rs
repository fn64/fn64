//! Swapping the accessory in a running session's controller, as a player
//! pulling one out and pushing another in.
//!
//! The host moves a swap forward between guest steps. PIF commands execute
//! whole at their SI deadline, so each one meets the old accessory, an empty
//! slot or the new one, never a mixture; nothing here waits for SI traffic,
//! which a game that rereads one staged frame could keep up forever.
//!
//! The port itself records an empty slot and what goes in next, so a save
//! state carries that too. A loaded state can therefore end a swap or bring
//! back an unfinished one: see [`SwapStep::Superseded`].
//!
//! The three durations are host policy, recorded in
//! `docs/HARDWARE-AMBIGUITY.md` section 22. They count emulated cycles.

use super::*;
use fn64_runtime::{
    AccessoryLink, ControllerPort, Cycles, EmulatedInstant, PortState, SwapAccessory,
};

const QUIET: Cycles = Cycles::new(fn64_runtime::CPU_CLOCK_HZ / 2);
const QUIET_TIMEOUT: Cycles = Cycles::new(3 * fn64_runtime::CPU_CLOCK_HZ);
const EMPTY_SLOT: Cycles = Cycles::new(fn64_runtime::CPU_CLOCK_HZ);

/// Why a swap did not start or was given up. The old accessory stays in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwapRefusal {
    /// The port has no standard controller, or holds a device swaps do not
    /// cover (a Transfer Pak).
    NoSwappableAccessory,
    AlreadyInserted,
    /// The slot is empty for a swap already: see [`AccessorySwap::unfinished`].
    AlreadySwapping,
    /// No Controller Pak is mounted. A swap never makes a blank one.
    NoControllerPak,
    /// Netplay or another recorded input stream owns the controllers.
    InputIsAuthoritative,
    /// The game kept writing to the Controller Pak.
    StillWriting,
    /// The game has written to the Controller Pak and left its notes
    /// unreadable, as part way through a save.
    UnfinishedNotes,
    /// The host could not store the Controller Pak before its removal.
    NotStored(String),
}

/// What [`AccessorySwap::advance`] left to do.
#[must_use = "a waiting swap must be advanced again, or the slot can stay empty"]
#[derive(Debug, PartialEq, Eq)]
pub enum SwapStep {
    Waiting(AccessorySwap),
    Inserted,
    Refused(SwapRefusal),
    /// The port no longer holds what this swap left there, because a save
    /// state was loaded or another swap got there first. Nothing was done.
    /// Continue with [`AccessorySwap::unfinished`], if it returns a swap.
    Superseded,
}

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    /// A Controller Pak is in and may still be written.
    Settling {
        requested: EmulatedInstant,
        quiet_since: EmulatedInstant,
        writes: u64,
    },
    /// Nothing in the slot holds the player's data.
    Removable {
        state: PortState,
    },
    Empty {
        since: EmulatedInstant,
    },
}

/// One swap in progress, owned by the host that requested it.
#[must_use = "a swap does nothing until it is advanced"]
#[derive(Debug, PartialEq, Eq)]
pub struct AccessorySwap {
    port: ControllerPort,
    accessory: SwapAccessory,
    phase: Phase,
}

fn elapsed(since: EmulatedInstant, now: EmulatedInstant) -> Cycles {
    now.checked_duration_since(since)
        .expect("emulated time ran backward during an accessory swap")
}

fn pak_writes(executor: &fn64_runtime::Executor, port: ControllerPort) -> u64 {
    executor
        .retained_controller_pak(port.index())
        .expect("Controller Pak identity exists without ControllerPak storage")
        .writes()
}

impl AccessorySwap {
    /// The swap that emptied `port`'s slot, as a loaded save state may have.
    /// The host must advance it, or the slot stays empty.
    pub fn unfinished(port: ControllerPort) -> Option<Self> {
        match with_executor(|executor| executor.pif().accessory_link(port.index())) {
            AccessoryLink::Removed { insert, since } => Some(Self {
                port,
                accessory: insert,
                phase: Phase::Empty { since },
            }),
            AccessoryLink::Wired
            | AccessoryLink::Unidentified
            | AccessoryLink::Identified { .. } => None,
        }
    }

    pub fn request(port: ControllerPort, accessory: SwapAccessory) -> Result<Self, SwapRefusal> {
        if with_authoritative_polls(|_| ()).is_some() {
            return Err(SwapRefusal::InputIsAuthoritative);
        }
        let now = crate::emulated_now();
        if Self::unfinished(port).is_some() {
            return Err(SwapRefusal::AlreadySwapping);
        }
        with_executor(|executor| {
            let phase = match executor.pif().port_state(port.index()) {
                state if state == accessory.port_state() => {
                    return Err(SwapRefusal::AlreadyInserted)
                }
                PortState::StandardControllerControllerPak => Phase::Settling {
                    requested: now,
                    quiet_since: now,
                    writes: pak_writes(executor, port),
                },
                state @ (PortState::StandardControllerRumblePak
                | PortState::StandardControllerNoPak) => Phase::Removable { state },
                PortState::StandardControllerTransferPak
                | PortState::VoiceRecognitionUnit
                | PortState::Absent => return Err(SwapRefusal::NoSwappableAccessory),
            };
            if accessory == SwapAccessory::ControllerPak
                && executor.retained_controller_pak(port.index()).is_none()
            {
                return Err(SwapRefusal::NoControllerPak);
            }
            Ok(Self {
                port,
                accessory,
                phase,
            })
        })
    }

    /// Move the swap as far as emulated time allows. `store_pak` runs once,
    /// right before a Controller Pak comes out, and must leave its bytes in
    /// the player's file; an error keeps the pak in.
    pub fn advance(self, store_pak: impl FnOnce() -> std::io::Result<()>) -> SwapStep {
        let Self {
            port,
            accessory,
            phase,
        } = self;
        let now = crate::emulated_now();
        let (state, link) = with_executor(|executor| {
            let pif = executor.pif();
            (
                pif.port_state(port.index()),
                pif.accessory_link(port.index()),
            )
        });
        let emptied_at = match link {
            AccessoryLink::Removed { insert, since } => Some((insert, since)),
            _ => None,
        };
        let current = match &phase {
            Phase::Settling { .. } => state == PortState::StandardControllerControllerPak,
            Phase::Removable { state: left } => state == *left && emptied_at.is_none(),
            Phase::Empty { since } => emptied_at == Some((accessory, *since)),
        };
        if !current {
            return SwapStep::Superseded;
        }
        let waiting = |phase| {
            SwapStep::Waiting(Self {
                port,
                accessory,
                phase,
            })
        };
        match phase {
            Phase::Settling {
                requested,
                quiet_since,
                writes,
            } => {
                let (seen, consistent) = with_executor(|executor| {
                    let pak = executor
                        .retained_controller_pak(port.index())
                        .expect("Controller Pak identity exists without ControllerPak storage");
                    (
                        pak.writes(),
                        pak.writes() == 0 || pak.notes_are_consistent(),
                    )
                });
                // A loaded save state can put emulated time before the request.
                let requested = requested.min(now);
                let quiet_since = if seen == writes {
                    quiet_since.min(now)
                } else {
                    now
                };
                let quiet = elapsed(quiet_since, now) >= QUIET;
                if !quiet || !consistent {
                    return if elapsed(requested, now) < QUIET_TIMEOUT {
                        waiting(Phase::Settling {
                            requested,
                            quiet_since,
                            writes: seen,
                        })
                    } else if quiet {
                        SwapStep::Refused(SwapRefusal::UnfinishedNotes)
                    } else {
                        SwapStep::Refused(SwapRefusal::StillWriting)
                    };
                }
                if let Err(error) = store_pak() {
                    return SwapStep::Refused(SwapRefusal::NotStored(error.to_string()));
                }
            }
            Phase::Removable { .. } => {}
            Phase::Empty { since } => {
                // A state file could hold any instant.
                if elapsed(since.min(now), now) < EMPTY_SLOT {
                    return waiting(Phase::Empty { since });
                }
                with_executor(|executor| executor.insert_accessory(port.index()));
                return SwapStep::Inserted;
            }
        }
        with_executor(|executor| executor.remove_accessory(port.index(), accessory));
        waiting(Phase::Empty { since: now })
    }
}
