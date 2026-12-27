//! Opt-in exception forensics: who wrote the exception vectors or a chosen
//! RDRAM range, and whether the guest stopped making progress in one
//! exception.
//!
//! No part is armed by [`crate::arm`]; the runtime configures them from
//! `FN64_EXC_VECTOR_WATCH`, `FN64_EXC_RAM_WATCH` and `FN64_EXC_STORM_CUTOFF`.
//! Unconfigured, the census record has no `exception_forensics` section.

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

/// The most RDRAM the RAM watch may cover and still list the last writer of
/// every word. A larger watch answers [`last_write`] only.
pub const MAX_LISTED_RAM_BYTES: u32 = 0x1000;

/// Who wrote watched bytes. `Undeclared` is a change found by comparing the
/// range with its last known bytes: no declared writer covered it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RdramWriter {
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

impl RdramWriter {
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

/// The instruction behind a [`RdramWriter::CpuStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorePc {
    Exact(u32),
    /// In the delay slot of the control transfer that continued at this PC.
    DelaySlotBefore(u32),
    Unattributed,
    HostHelper,
}

impl std::fmt::Display for StorePc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact(pc) => write!(f, "{pc:08x}"),
            Self::DelaySlotBefore(next) => write!(f, "slot_before_{next:08x}"),
            Self::Unattributed => f.write_str("unknown"),
            Self::HostHelper => f.write_str("host"),
        }
    }
}

/// Which switch a write is recorded for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchLog {
    /// `FN64_EXC_VECTOR_WATCH`.
    Vectors,
    /// `FN64_EXC_RAM_WATCH`.
    Ram,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchedWrite {
    pub writer: RdramWriter,
    pub store_pc: Option<StorePc>,
    pub thread: Option<u32>,
    /// VI interrupts since the watch was armed. For `Undeclared`, the field
    /// the change was found in.
    pub field: u64,
    /// The writer's own range, which may extend past the watched one.
    pub physical: u32,
    pub len: u32,
    /// The first `first_len` (at most 4) watched bytes it wrote, in guest
    /// order.
    pub first_bytes: [u8; 4],
    pub first_len: u8,
}

/// What a watch knows about the last write to one word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastWrite {
    /// No watch covers the word.
    Unwatched,
    /// Watched, and unchanged since the watch was armed.
    Never,
    By(WatchedWrite),
}

impl std::fmt::Display for LastWrite {
    /// `<writer>[@<pc>]/field=<n>/thread=<n>`, or `unwatched` or `never`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let write = match self {
            Self::Unwatched => return f.write_str("unwatched"),
            Self::Never => return f.write_str("never"),
            Self::By(write) => write,
        };
        f.write_str(write.writer.as_str())?;
        if let Some(pc) = write.store_pc {
            write!(f, "@{pc}")?;
        }
        write!(f, "/field={}", write.field)?;
        match write.thread {
            Some(thread) => write!(f, "/thread={thread}"),
            None => f.write_str("/thread=none"),
        }
    }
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
    write: WatchedWrite,
}

/// The last writer of each word of one word-aligned range, with the word it
/// left there.
struct RangeWriters {
    start: u32,
    words: Vec<Option<(Recorded, u32)>>,
}

impl RangeWriters {
    fn new((start, end): (u32, u32)) -> Self {
        Self {
            start,
            words: vec![None; (end - start) as usize / 4],
        }
    }

    fn end(&self) -> u32 {
        self.start + self.words.len() as u32 * 4
    }

    fn at(&self, physical: u32) -> Option<&Option<(Recorded, u32)>> {
        let offset = physical.checked_sub(self.start)?;
        self.words.get(offset as usize / 4)
    }
}

struct WriteLog {
    cap: usize,
    total: u64,
    first: Vec<Recorded>,
    last: Vec<RangeWriters>,
}

impl WriteLog {
    fn new(cap: usize, ranges: &[(u32, u32)]) -> Self {
        Self {
            cap,
            total: 0,
            first: Vec::with_capacity(cap),
            last: ranges.iter().copied().map(RangeWriters::new).collect(),
        }
    }

    fn record(&mut self, recorded: Recorded, word_at: impl Fn(u32) -> u32) {
        if self.first.len() < self.cap {
            self.first.push(recorded);
        }
        let write = &recorded.write;
        let write_end = write.physical.saturating_add(write.len);
        for range in &mut self.last {
            let from = write.physical.max(range.start);
            let to = write_end.min(range.end());
            if from >= to {
                continue;
            }
            let (first, last) = ((from - range.start) / 4, (to - 1 - range.start) / 4);
            for index in first..=last {
                range.words[index as usize] = Some((recorded, word_at(range.start + index * 4)));
            }
        }
    }

    fn watched_bytes(&self) -> u32 {
        self.last.iter().map(|range| range.end() - range.start).sum()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandlerOutcome {
    Entered,
    Returned(u32),
    Reentered,
    Panic,
    Cutoff,
    Exit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirstFault {
    pub pc: u32,
    pub word: Option<u32>,
    pub epc: u32,
    pub bd: bool,
    pub code: u32,
    pub fcsr_before: u32,
    pub fcsr_after: u32,
}

pub fn first_fault() -> Option<(FirstFault, HandlerOutcome)> {
    state().first_fault
}

pub fn capture_first_fault(fault: FirstFault) {
    state().first_fault.get_or_insert((fault, HandlerOutcome::Entered));
}

pub fn finish_first_fault(outcome: HandlerOutcome) {
    if let Some((_, current)) = &mut state().first_fault {
        if *current == HandlerOutcome::Entered {
            *current = outcome;
        }
    }
}

struct State {
    first_fault: Option<(FirstFault, HandlerOutcome)>,
    vectors: Option<WriteLog>,
    ram: Option<WriteLog>,
    guest_exceptions: u64,
    storm_limit: Option<u64>,
    storm: Option<ExceptionStorm>,
}

impl State {
    const EMPTY: State = State {
        first_fault: None,
        vectors: None,
        ram: None,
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

/// Physical range of the vector log: every page-zero vector and its install.
const VECTOR_RANGE: (u32, u32) = (0, 0x200);

/// Keep the first `cap` writes into the vector region, and the last writer
/// of each of [`VECTOR_WORDS`].
pub fn watch_vectors(cap: usize) {
    let log = WriteLog::new(cap, &[VECTOR_RANGE]);
    state().vectors = Some(log);
}

/// Keep the first `cap` writes into the word-aligned physical `(start, end)`
/// ranges, and the last writer of each of their words.
pub fn watch_ram(cap: usize, ranges: &[(u32, u32)]) {
    let log = WriteLog::new(cap, ranges);
    state().ram = Some(log);
}

/// Report that the storm cutoff is on, so a record without a storm says so.
pub fn watch_storms(limit: u64) {
    state().storm_limit = Some(limit);
}

pub fn reset() {
    *state() = State::EMPTY;
    STORM_TRIPPED.store(false, Ordering::Relaxed);
}

/// Record one write. `word_at` reads the committed word at a watched physical
/// word address; it runs under this module's lock and must not call back in.
pub fn watched_write(log: WatchLog, write: WatchedWrite, word_at: impl Fn(u32) -> u32) {
    let mut state = state();
    let guest_exceptions_before = state.guest_exceptions;
    let Some(log) = (match log {
        WatchLog::Vectors => state.vectors.as_mut(),
        WatchLog::Ram => state.ram.as_mut(),
    }) else {
        return;
    };
    log.total = log.total.saturating_add(1);
    let recorded = Recorded {
        seq: log.total,
        guest_exceptions_before,
        write,
    };
    log.record(recorded, word_at);
}

/// The last recorded write to the word holding `physical`.
pub fn last_write(physical: u32) -> LastWrite {
    let state = state();
    let slot = [&state.ram, &state.vectors]
        .into_iter()
        .flatten()
        .flat_map(|log| &log.last)
        .find_map(|range| range.at(physical));
    match slot {
        None => LastWrite::Unwatched,
        Some(None) => LastWrite::Never,
        Some(Some((recorded, _))) => LastWrite::By(recorded.write),
    }
}

/// Every watched word's last writer, one tab-separated line for each run of
/// neighbouring words written by the same instruction or device in the same
/// field: `start end writer pc field thread first_seq last_seq`. `seq` orders
/// all writes of the run. Watched words that are not listed were never
/// written. `false` when no RAM watch is configured.
pub fn write_last_writers(out: &mut impl std::io::Write) -> std::io::Result<bool> {
    let state = state();
    let Some(log) = &state.ram else {
        return Ok(false);
    };
    writeln!(out, "start\tend\twriter\tpc\tfield\tthread\tfirst_seq\tlast_seq")?;
    for range in &log.last {
        let mut words = (range.start..).step_by(4).zip(&range.words).peekable();
        while let Some((start, last)) = words.next() {
            let Some((Recorded { seq, write, .. }, _)) = last else {
                continue;
            };
            let same_writer = |other: &WatchedWrite| {
                (other.writer, other.store_pc, other.field, other.thread)
                    == (write.writer, write.store_pc, write.field, write.thread)
            };
            let (mut end, mut first_seq, mut last_seq) = (start + 4, *seq, *seq);
            while let Some((at, Some((next, _)))) =
                words.next_if(|(_, next)| next.is_some_and(|(next, _)| same_writer(&next.write)))
            {
                end = at + 4;
                first_seq = first_seq.min(next.seq);
                last_seq = last_seq.max(next.seq);
            }
            write!(out, "{start:08x}\t{end:08x}\t{}\t", write.writer.as_str())?;
            match write.store_pc {
                Some(pc) => write!(out, "{pc}")?,
                None => write!(out, "-")?,
            }
            write!(out, "\t{}\t", write.field)?;
            match write.thread {
                Some(thread) => write!(out, "{thread}")?,
                None => write!(out, "-")?,
            }
            writeln!(out, "\t{first_seq}\t{last_seq}")?;
        }
    }
    Ok(true)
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
    for byte in write.first_bytes.iter().take(usize::from(write.first_len)) {
        let _ = write!(out, "{byte:02x}");
    }
    let _ = write!(out, "\",\"field\":{}", write.field);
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

/// `"cap"` through `"last_by_word"` of one log. `listed` picks the words
/// whose last writer is written; `None` writes `null` instead of a list.
fn push_log(out: &mut String, log: &WriteLog, listed: Option<fn(u32) -> bool>) {
    let _ = write!(
        out,
        "\"cap\":{},\"total\":{},\"first\":[",
        log.cap, log.total
    );
    for (index, recorded) in log.first.iter().enumerate() {
        out.push_str(if index > 0 { ",{" } else { "{" });
        push_recorded(out, recorded);
        out.push('}');
    }
    out.push_str("],\"last_by_word\":");
    let Some(listed) = listed else {
        out.push_str("null");
        return;
    };
    out.push('[');
    let mut separator = "";
    for range in &log.last {
        for (at, last) in (range.start..).step_by(4).zip(&range.words) {
            let Some((recorded, word)) = last.as_ref().filter(|_| listed(at)) else {
                continue;
            };
            let _ = write!(out, "{separator}{{\"at\":\"{at:08x}\",\"word\":\"{word:08x}\",");
            push_recorded(out, recorded);
            out.push('}');
            separator = ",";
        }
    }
    out.push(']');
}

/// The `exception_forensics` section, or `None` when nothing is configured.
pub(crate) fn section_json() -> Option<String> {
    let state = state();
    if state.first_fault.is_none() && state.vectors.is_none() && state.ram.is_none() && state.storm_limit.is_none() {
        return None;
    }
    let mut out = String::from("{");
    if let Some(log) = &state.vectors {
        out.push_str("\"vector_writes\":{");
        push_log(&mut out, log, Some(|at| VECTOR_WORDS.contains(&at)));
        out.push('}');
    }
    if let Some(log) = &state.ram {
        if out.len() > 1 {
            out.push(',');
        }
        out.push_str("\"ram_writes\":{\"ranges\":[");
        for (index, range) in log.last.iter().enumerate() {
            let separator = if index > 0 { "," } else { "" };
            let _ = write!(
                out,
                "{separator}[\"{:08x}\",\"{:08x}\"]",
                range.start,
                range.end()
            );
        }
        out.push_str("],");
        let every: fn(u32) -> bool = |_| true;
        push_log(
            &mut out,
            log,
            (log.watched_bytes() <= MAX_LISTED_RAM_BYTES).then_some(every),
        );
        out.push('}');
    }
    if let Some((f, outcome)) = state.first_fault {
        if out.len() > 1 {
            out.push(',');
        }
        let word = f.word.map_or_else(|| "null".to_owned(), |word| format!("\"{word:08x}\""));
        let _ = write!(out, r#""first_fault":{{"pc":"{:08x}","word":{},"epc":"{:08x}","bd":{},"code":{},"fcsr_before":"{:08x}","fcsr_after":"{:08x}","outcome":"{:?}"}}"#,
            f.pc, word, f.epc, f.bd, f.code, f.fcsr_before, f.fcsr_after, outcome);
    }
    if let Some(limit) = state.storm_limit {
        if out.len() > 1 {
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
