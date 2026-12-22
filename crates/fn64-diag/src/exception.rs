//! Opt-in exception forensics: who wrote the exception vectors, and whether
//! the guest stopped making progress in one exception.
//!
//! Neither part is armed by [`crate::arm`]; the runtime configures them from
//! `FN64_EXC_VECTOR_WATCH` and `FN64_EXC_STORM_CUTOFF`. Unconfigured, the
//! census record has no `exception_forensics` section.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

/// Physical offsets of the four instruction words at each BEV=0 vector
/// (TLB refill, XTLB refill, cache error, general), which hold the jump
/// libultra installs.
pub const VECTOR_WORDS: [u32; 16] = [
    0x000, 0x004, 0x008, 0x00c, 0x080, 0x084, 0x088, 0x08c, 0x100, 0x104, 0x108, 0x10c, 0x180,
    0x184, 0x188, 0x18c,
];

/// Who wrote vector bytes. `Undeclared` is a change found by comparing the
/// region with its last known bytes: no declared writer covered it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorWriter {
    CpuStore,
    PiDma,
    SiDma,
    SpDma,
    RspWriteback,
    RdpWrite,
    HostAbi,
    Bootstrap,
    Undeclared,
}

impl VectorWriter {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CpuStore => "cpu_store",
            Self::PiDma => "pi_dma",
            Self::SiDma => "si_dma",
            Self::SpDma => "sp_dma",
            Self::RspWriteback => "rsp_writeback",
            Self::RdpWrite => "rdp_write",
            Self::HostAbi => "host_abi",
            Self::Bootstrap => "bootstrap",
            Self::Undeclared => "undeclared",
        }
    }
}

/// The instruction behind a [`VectorWriter::CpuStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorePc {
    Exact(u32),
    /// In the delay slot of the control transfer that continued at this PC.
    DelaySlotBefore(u32),
    Unattributed,
    HostHelper,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VectorWrite {
    pub writer: VectorWriter,
    pub store_pc: Option<StorePc>,
    pub thread: Option<u32>,
    pub physical: u32,
    pub len: u32,
    /// The first bytes written, in guest order; `len` may cover fewer than 4.
    pub first_bytes: [u8; 4],
}

/// One guest exception that repeated without guest progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExceptionStorm {
    pub code: u32,
    pub epc: u32,
    pub vector: u32,
    pub nested: bool,
    pub thread: Option<u32>,
    pub consecutive: u64,
}

impl ExceptionStorm {
    pub const TAG: &'static str = "exception_storm";
}

#[derive(Clone, Copy)]
struct Recorded {
    seq: u64,
    guest_exceptions_before: u64,
    write: VectorWrite,
}

struct VectorLog {
    cap: usize,
    total: u64,
    first: Vec<Recorded>,
    last: [Option<(Recorded, u32)>; VECTOR_WORDS.len()],
}

struct State {
    vectors: Option<VectorLog>,
    guest_exceptions: u64,
    storm_limit: Option<u64>,
    storm: Option<ExceptionStorm>,
}

impl State {
    const EMPTY: State = State {
        vectors: None,
        guest_exceptions: 0,
        storm_limit: None,
        storm: None,
    };
}

static STATE: Mutex<State> = Mutex::new(State::EMPTY);
static STORM_TRIPPED: AtomicBool = AtomicBool::new(false);

// Nothing that can panic runs while this is held, so the panic hook's
// snapshot never finds it held by its own thread.
fn state() -> MutexGuard<'static, State> {
    STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Keep the first `cap` writes into the vector region, and the last writer
/// of each of [`VECTOR_WORDS`].
pub fn watch_vectors(cap: usize) {
    let first = Vec::with_capacity(cap);
    state().vectors = Some(VectorLog {
        cap,
        total: 0,
        first,
        last: [None; VECTOR_WORDS.len()],
    });
}

/// Report that the storm cutoff is on, so a record without a storm says so.
pub fn watch_storms(limit: u64) {
    state().storm_limit = Some(limit);
}

pub fn reset() {
    *state() = State::EMPTY;
    STORM_TRIPPED.store(false, Ordering::Relaxed);
}

/// Record one write. `words` holds the committed values of [`VECTOR_WORDS`].
pub fn vector_write(write: VectorWrite, words: &[u32; VECTOR_WORDS.len()]) {
    let mut state = state();
    let guest_exceptions_before = state.guest_exceptions;
    let Some(log) = state.vectors.as_mut() else {
        return;
    };
    log.total = log.total.saturating_add(1);
    let recorded = Recorded {
        seq: log.total,
        guest_exceptions_before,
        write,
    };
    if log.first.len() < log.cap {
        log.first.push(recorded);
    }
    let end = write.physical.saturating_add(write.len);
    for ((slot, &at), &word) in log.last.iter_mut().zip(&VECTOR_WORDS).zip(words) {
        if write.physical < at + 4 && at < end {
            *slot = Some((recorded, word));
        }
    }
}

/// Advance the exception ordinal that vector writes are stamped with.
pub fn guest_exception_entered() {
    let mut state = state();
    state.guest_exceptions = state.guest_exceptions.saturating_add(1);
}

/// Keep the first storm and let the probe's pump loop see it.
pub fn storm_tripped(storm: ExceptionStorm) {
    state().storm.get_or_insert(storm);
    STORM_TRIPPED.store(true, Ordering::Relaxed);
}

/// The storm that ended this run, if any. One relaxed load until one trips.
#[inline]
pub fn storm() -> Option<ExceptionStorm> {
    if !STORM_TRIPPED.load(Ordering::Relaxed) {
        return None;
    }
    state().storm
}

fn push_thread(out: &mut String, thread: Option<u32>) {
    match thread {
        Some(thread) => {
            let _ = write!(out, ",\"thread\":{thread}");
        }
        None => out.push_str(",\"thread\":null"),
    }
}

fn push_recorded(out: &mut String, recorded: &Recorded) {
    let write = &recorded.write;
    let _ = write!(
        out,
        "\"seq\":{},\"guest_exceptions_before\":{},\"writer\":\"{}\",\"physical\":\"{:08x}\",\"len\":{},\"first_bytes\":\"",
        recorded.seq,
        recorded.guest_exceptions_before,
        write.writer.as_str(),
        write.physical,
        write.len,
    );
    for byte in write.first_bytes.iter().take(write.len.min(4) as usize) {
        let _ = write!(out, "{byte:02x}");
    }
    out.push('"');
    let _ = match write.store_pc {
        None => Ok(()),
        Some(StorePc::Exact(pc)) => write!(out, ",\"pc\":\"{pc:08x}\""),
        Some(StorePc::DelaySlotBefore(next)) => {
            write!(out, ",\"pc\":null,\"delay_slot_before\":\"{next:08x}\"")
        }
        Some(StorePc::Unattributed) => write!(out, ",\"pc\":null"),
        Some(StorePc::HostHelper) => write!(out, ",\"pc\":null,\"host_helper\":true"),
    };
    push_thread(out, write.thread);
}

/// The `exception_forensics` section, or `None` when nothing is configured.
pub(crate) fn section_json() -> Option<String> {
    let state = state();
    if state.vectors.is_none() && state.storm_limit.is_none() {
        return None;
    }
    let mut out = String::from("{");
    if let Some(log) = &state.vectors {
        let _ = write!(
            out,
            "\"vector_writes\":{{\"cap\":{},\"total\":{},\"first\":[",
            log.cap, log.total
        );
        for (index, recorded) in log.first.iter().enumerate() {
            out.push_str(if index > 0 { ",{" } else { "{" });
            push_recorded(&mut out, recorded);
            out.push('}');
        }
        out.push_str("],\"last_by_word\":[");
        let mut separator = "";
        for (at, last) in VECTOR_WORDS.iter().zip(&log.last) {
            if let Some((recorded, word)) = last {
                let _ = write!(out, "{separator}{{\"at\":\"{at:08x}\",\"word\":\"{word:08x}\",");
                push_recorded(&mut out, recorded);
                out.push('}');
                separator = ",";
            }
        }
        out.push_str("]}");
    }
    if let Some(limit) = state.storm_limit {
        if state.vectors.is_some() {
            out.push(',');
        }
        let _ = write!(out, "\"storm_limit\":{limit},\"storm\":");
        match &state.storm {
            None => out.push_str("null"),
            Some(storm) => {
                let _ = write!(
                    out,
                    "{{\"tag\":\"{}\",\"code\":\"{:08x}\",\"epc\":\"{:08x}\",\"vector\":\"{:08x}\",\"nested\":{},\"consecutive\":{}",
                    ExceptionStorm::TAG,
                    storm.code,
                    storm.epc,
                    storm.vector,
                    storm.nested,
                    storm.consecutive
                );
                push_thread(&mut out, storm.thread);
                out.push('}');
            }
        }
    }
    out.push('}');
    Some(out)
}
