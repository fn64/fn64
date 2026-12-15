//! `FN64_TRACE_PI_RAW=1`: one stderr line per register-level PI event.
//!
//! `FN64_TRACE_PI_DMA` (fn64-abi) only sees transfers submitted through a host
//! shim. A guest that writes `PI_WR_LEN`/`PI_RD_LEN` directly bypasses it, so a
//! dropped, aborted or never-started transfer is invisible there. This trace
//! logs each raw length-register start the fabric admits, each accepted
//! `PI_STATUS` command, and each completion event that still owns the pending
//! transfer, whichever path started it. The gate is cached after its first
//! resolution; with the variable unset each call site costs one relaxed atomic
//! load.

use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};

use super::PiDmaRequest;
use crate::rom::PiDeviceAddress;
use crate::EmulatedInstant;

const UNRESOLVED: u8 = 0;
const OFF: u8 = 1;
const ON: u8 = 2;

static STATE: AtomicU8 = AtomicU8::new(UNRESOLVED);

#[inline]
pub(crate) fn enabled() -> bool {
    #[cfg(test)]
    if capture::active() {
        return true;
    }
    match STATE.load(Ordering::Relaxed) {
        OFF => false,
        ON => true,
        _ => resolve(),
    }
}

#[cold]
#[inline(never)]
fn resolve() -> bool {
    let on = crate::diag_env::diag_env_present("FN64_TRACE_PI_RAW");
    STATE.store(if on { ON } else { OFF }, Ordering::Relaxed);
    on
}

#[cold]
#[inline(never)]
pub(crate) fn emit(event: PiRawTraceEvent) {
    #[cfg(test)]
    if capture::record(event) {
        return;
    }
    // Callers sit mid device transition (before a PI reset, between busy-clear
    // and the PI interrupt): a failed diagnostic write must not unwind there.
    let _ = writeln!(std::io::stderr().lock(), "{event}");
}

#[cfg(test)]
pub(crate) mod capture {
    use std::cell::RefCell;

    use super::PiRawTraceEvent;

    thread_local! {
        static EVENTS: RefCell<Option<Vec<PiRawTraceEvent>>> = const { RefCell::new(None) };
    }

    pub(super) fn active() -> bool {
        EVENTS.with(|events| events.borrow().is_some())
    }

    pub(super) fn record(event: PiRawTraceEvent) -> bool {
        EVENTS.with(|events| match events.borrow_mut().as_mut() {
            Some(events) => {
                events.push(event);
                true
            }
            None => false,
        })
    }

    /// Runs `body` with the trace on for this thread only, returning what it emitted.
    pub(crate) fn events_during(body: impl FnOnce()) -> Vec<PiRawTraceEvent> {
        EVENTS.with(|events| *events.borrow_mut() = Some(Vec::new()));
        body();
        EVENTS.with(|events| events.borrow_mut().take())
            .expect("a nested events_during disarmed this capture")
    }
}

/// Which length register started a raw transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PiLengthRegister {
    /// `PI_RD_LEN`: RDRAM to cartridge.
    Read,
    /// `PI_WR_LEN`: cartridge to RDRAM.
    Write,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PiRawTraceEvent {
    Start {
        at: EmulatedInstant,
        register: PiLengthRegister,
        request: PiDmaRequest,
    },
    /// A `PI_STATUS` command write. `aborted` is the in-flight transfer whose
    /// pending completion and PI interrupt bit 0 (reset) cancelled; bytes a
    /// shim already committed eagerly stay in RDRAM.
    StatusCommand {
        at: EmulatedInstant,
        value: u32,
        aborted: Option<PiDmaRequest>,
    },
    Complete {
        at: EmulatedInstant,
        request: PiDmaRequest,
    },
}

struct Request(PiDmaRequest);

impl fmt::Display for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let request = self.0;
        let (space, offset) = match request.device {
            PiDeviceAddress::RomOffset(offset) => ("rom", offset),
            PiDeviceAddress::SramOffset(offset) => ("sram", offset),
            PiDeviceAddress::Dom1Addr3Offset(offset) => ("dom1a3", offset),
        };
        write!(
            f,
            "dir={:?} device={space}+{offset:#x} dram={:#010x} len={:#x}",
            request.direction,
            request.dram_addr.offset(),
            request.len
        )
    }
}

impl fmt::Display for PiRawTraceEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Start {
                at,
                register,
                request,
            } => {
                let register = match register {
                    PiLengthRegister::Read => "PI_RD_LEN",
                    PiLengthRegister::Write => "PI_WR_LEN",
                };
                write!(
                    f,
                    "[fn64-runtime/pi-raw] at={} start {register} {}",
                    at.get(),
                    Request(request)
                )
            }
            Self::StatusCommand { at, value, aborted } => {
                write!(
                    f,
                    "[fn64-runtime/pi-raw] at={} status-write value={value:#x}",
                    at.get()
                )?;
                match aborted {
                    Some(request) => write!(f, " aborted {}", Request(request)),
                    None => Ok(()),
                }
            }
            Self::Complete { at, request } => {
                write!(
                    f,
                    "[fn64-runtime/pi-raw] at={} complete {}",
                    at.get(),
                    Request(request)
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rdram::RdramAddr;
    use crate::trace::DmaDirection;

    fn request() -> PiDmaRequest {
        PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0x0019_1330),
            device: PiDeviceAddress::RomOffset(0x01e8_99b0),
            len: 0x2_0000,
        }
    }

    #[test]
    fn a_raw_start_names_its_length_register_and_the_whole_request() {
        let line = PiRawTraceEvent::Start {
            at: EmulatedInstant::new(42),
            register: PiLengthRegister::Write,
            request: request(),
        }
        .to_string();
        assert_eq!(
            line,
            "[fn64-runtime/pi-raw] at=42 start PI_WR_LEN dir=ToRdram \
             device=rom+0x1e899b0 dram=0x00191330 len=0x20000"
        );
    }

    #[test]
    fn a_status_reset_names_the_transfer_it_discarded() {
        let aborted = PiRawTraceEvent::StatusCommand {
            at: EmulatedInstant::new(7),
            value: 0b11,
            aborted: Some(request()),
        }
        .to_string();
        assert!(aborted.starts_with("[fn64-runtime/pi-raw] at=7 status-write value=0x3 aborted "));
        assert!(aborted.ends_with("dram=0x00191330 len=0x20000"));

        let clear_only = PiRawTraceEvent::StatusCommand {
            at: EmulatedInstant::new(7),
            value: 0b10,
            aborted: None,
        }
        .to_string();
        assert_eq!(
            clear_only,
            "[fn64-runtime/pi-raw] at=7 status-write value=0x2"
        );
    }

    #[test]
    fn a_completion_carries_the_request_it_finished() {
        let line = PiRawTraceEvent::Complete {
            at: EmulatedInstant::new(9),
            request: request(),
        }
        .to_string();
        assert!(line.starts_with("[fn64-runtime/pi-raw] at=9 complete dir=ToRdram"));
    }
}
