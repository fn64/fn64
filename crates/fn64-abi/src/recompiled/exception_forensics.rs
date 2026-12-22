//! Diagnostic view of guest exceptions: the faulting instruction with its
//! operands, who wrote the exception vectors, and a no-progress cutoff.
//!
//! The operand sample is part of the opt-in census ([`fn64_diag::armed`]).
//! The other two have their own switches, off unless set:
//!
//! - `FN64_EXC_VECTOR_WATCH`: `1` keeps the first [`DEFAULT_VECTOR_WRITES`]
//!   writes into the vector region, a larger number keeps that many.
//! - `FN64_EXC_STORM_CUTOFF`: `1` flags a storm after
//!   [`DEFAULT_STORM_LIMIT`] repeats, a larger number after that many.
//!
//! Everything here reads guest state and never writes it.

use super::RsContext;
use fn64_cpu_runtime::{
    CpuException, CpuFault, CpuFaultKind, GuestPc, Rdram, StoreSite, VectorRegionWrite,
    VectorWatchHooks, WriterChannel, EXCEPTION_VECTOR_REGION_BYTES,
};
use fn64_diag::exception::{ExceptionStorm, StorePc, VectorWrite, VectorWriter, VECTOR_WORDS};
use fn64_runtime::{RdramAddr, RdramPtr};
use std::cell::{Cell, RefCell};
use std::fmt::Write as _;

const DEFAULT_VECTOR_WRITES: usize = 16;
const MAX_VECTOR_WRITES: usize = 4096;
const DEFAULT_STORM_LIMIT: u64 = 100_000;
const REGION: usize = EXCEPTION_VECTOR_REGION_BYTES as usize;

const STATUS_EXL: u32 = 1 << 1;
const K0: usize = 26;
const K1: usize = 27;

// ---------------------------------------------------------------- arming

/// A diagnostic count: unset, empty and `0` are off, `1` takes the default.
/// Anything else that is not a number panics, so a typo cannot pass for a
/// clean run.
fn parse_count(name: &str, value: Option<String>, default: u64) -> Option<u64> {
    match value.as_deref().map(str::trim) {
        None | Some("" | "0") => None,
        Some("1") => Some(default),
        Some(value) => Some(
            value
                .parse()
                .unwrap_or_else(|_| panic!("{name}={value:?} is not a decimal count")),
        ),
    }
}

/// Arm what the environment asks for. The process RDRAM owner calls this once
/// the allocation is registered, before any guest instruction runs.
///
/// # Safety
/// `rdram` must address `rdram_len` live bytes until [`reset_for_session`].
pub(crate) unsafe fn arm_from_env(rdram: *mut u8, rdram_len: usize) {
    let vector_writes = parse_count(
        "FN64_EXC_VECTOR_WATCH",
        crate::diag_env::diag_env("FN64_EXC_VECTOR_WATCH"),
        DEFAULT_VECTOR_WRITES as u64,
    );
    let storm_limit = parse_count(
        "FN64_EXC_STORM_CUTOFF",
        crate::diag_env::diag_env("FN64_EXC_STORM_CUTOFF"),
        DEFAULT_STORM_LIMIT,
    );
    if vector_writes.is_none() && storm_limit.is_none() {
        return;
    }
    let armed_already = vector_watch_active()
        || STORM.with(|storm| storm.borrow().is_some());
    if armed_already {
        return;
    }
    if let Some(cap) = vector_writes {
        let cap = usize::try_from(cap).map_or(MAX_VECTOR_WRITES, |cap| cap.min(MAX_VECTOR_WRITES));
        // SAFETY: forwarded from this function's contract.
        unsafe { arm_vector_watch(rdram, rdram_len, cap) };
    }
    if let Some(limit) = storm_limit {
        arm_storm_cutoff(limit);
    }
    eprintln!(
        "[exception-forensics] vector_writes={vector_writes:?} storm_limit={storm_limit:?} census_armed={}{}",
        fn64_diag::armed(),
        if fn64_diag::armed() { "" } else { " (no --diag-census: nothing will be written)" },
    );
}

/// # Safety
/// `rdram` must address `rdram_len` live bytes until [`reset_for_session`].
pub(super) unsafe fn arm_vector_watch(rdram: *mut u8, rdram_len: usize, cap: usize) {
    assert!(rdram_len >= REGION, "exception-vector watch needs the vector region");
    // SAFETY: forwarded from this function's contract, plus the length above.
    let (rdram, known) = unsafe {
        let rdram = RdramPtr::from_storage_ptr(rdram);
        (rdram, read_region(rdram))
    };
    VECTORS.with(|vectors| {
        *vectors.borrow_mut() = Some(VectorState {
            rdram,
            known,
            declared: Vec::new(),
        });
    });
    fn64_diag::exception::watch_vectors(cap);
    fn64_cpu_runtime::set_vector_watch(Some(VectorWatchHooks {
        in_translated_code: super::execution::in_translated_dispatch,
        observe: observe_vector_write,
    }));
}

pub(super) fn arm_storm_cutoff(limit: u64) {
    fn64_diag::exception::watch_storms(limit);
    STORM.with(|storm| *storm.borrow_mut() = Some(StormDetector::new(limit)));
    ACTIVE.with(|active| active.set(true));
}

pub(crate) fn reset_for_session() {
    fn64_cpu_runtime::set_vector_watch(None);
    VECTORS.with(|vectors| *vectors.borrow_mut() = None);
    STORM.with(|storm| *storm.borrow_mut() = None);
    ACTIVE.with(|active| active.set(false));
}

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static VECTORS: RefCell<Option<VectorState>> = const { RefCell::new(None) };
    static STORM: RefCell<Option<StormDetector>> = const { RefCell::new(None) };
}

fn active_thread() -> Option<u32> {
    crate::ACTIVE_THREAD_ID.with(|cell| cell.get())
}

// -------------------------------------------------------- vector writes

/// The live vector region in guest byte order.
///
/// # Safety
/// `rdram` must address at least `REGION` live bytes.
unsafe fn read_region(rdram: RdramPtr) -> [u8; REGION] {
    std::array::from_fn(|at| {
        // SAFETY: `at < REGION`, which the caller's contract covers.
        unsafe { rdram.read_u8(RdramAddr::from_offset(at as u32)) }
    })
}

struct VectorState {
    /// Covers `REGION` live bytes until the session resets (`arm_vector_watch`).
    rdram: RdramPtr,
    /// The region as of the last declared write or undeclared-change check.
    known: [u8; REGION],
    /// Ranges of the batch [`publish_batch`] is notifying: committed already,
    /// though some of their notifications are still to come.
    declared: Vec<(u32, u32)>,
}

fn word_at(bytes: &[u8; REGION], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn record(
    now: &[u8; REGION],
    writer: VectorWriter,
    store_pc: Option<StorePc>,
    physical: u32,
    len: u32,
) {
    let start = physical as usize;
    fn64_diag::exception::vector_write(
        VectorWrite {
            writer,
            store_pc,
            thread: active_thread(),
            physical,
            len,
            first_bytes: std::array::from_fn(|at| now.get(start + at).copied().unwrap_or(0)),
        },
        &VECTOR_WORDS.map(|at| word_at(now, at as usize)),
    );
}

pub(super) fn vector_watch_active() -> bool {
    VECTORS.with(|vectors| vectors.borrow().is_some())
}

/// Notify each `(start, end)` physical range of one commit, in order. A writer
/// that commits several ranges before notifying any must publish them here:
/// the first notification already sees the bytes of every later one.
pub(crate) fn publish_batch(
    ranges: impl Iterator<Item = (u32, u32)> + Clone,
    notify: impl Fn(u32, u32),
) {
    VECTORS.with(|vectors| {
        if let Some(state) = vectors.borrow_mut().as_mut() {
            state.declared = ranges
                .clone()
                .filter(|&(start, _)| start < EXCEPTION_VECTOR_REGION_BYTES)
                .collect();
        }
    });
    for (start, end) in ranges {
        notify(start, end - start);
    }
    VECTORS.with(|vectors| {
        if let Some(state) = vectors.borrow_mut().as_mut() {
            state.declared.clear();
        }
    });
}

/// Report bytes that changed since they were last known, outside every
/// `declared` `(start, end)` range.
fn record_undeclared(known: &[u8; REGION], now: &[u8; REGION], declared: &[(u32, u32)]) {
    let changed = |at: usize| {
        known[at] != now[at]
            && !declared
                .iter()
                .any(|&(start, end)| (start..end).contains(&(at as u32)))
    };
    let mut at = 0;
    while at < REGION {
        if !changed(at) {
            at += 1;
            continue;
        }
        let start = at;
        while at < REGION && changed(at) {
            at += 1;
        }
        record(
            now,
            VectorWriter::Undeclared,
            None,
            start as u32,
            (at - start) as u32,
        );
    }
}

fn observe_vector_write(write: VectorRegionWrite) {
    VECTORS.with(|vectors| {
        let mut vectors = vectors.borrow_mut();
        let Some(state) = vectors.as_mut() else {
            return;
        };
        // SAFETY: `VectorState::rdram`'s invariant.
        let now = unsafe { read_region(state.rdram) };
        let start = write.physical_offset;
        state.declared.push((start, start.saturating_add(write.len)));
        record_undeclared(&state.known, &now, &state.declared);
        state.declared.pop();
        let writer = match write.channel {
            WriterChannel::CpuInstructionStore => VectorWriter::CpuStore,
            WriterChannel::PiDma => VectorWriter::PiDma,
            WriterChannel::SiDma => VectorWriter::SiDma,
            WriterChannel::SpDma => VectorWriter::SpDma,
            WriterChannel::RspExecutionOrHleWriteback => VectorWriter::RspWriteback,
            WriterChannel::RdpRenderer => VectorWriter::RdpWrite,
            WriterChannel::HostAbi => VectorWriter::HostAbi,
            WriterChannel::BootstrapOrImport => VectorWriter::Bootstrap,
        };
        let store_pc = write.store_site.map(|site| match site {
            StoreSite::Exact(pc) => StorePc::Exact(pc.get()),
            StoreSite::DelaySlotBefore(next) => StorePc::DelaySlotBefore(next.get()),
            StoreSite::Unattributed => StorePc::Unattributed,
            StoreSite::HostHelper => StorePc::HostHelper,
        });
        record(&now, writer, store_pc, write.physical_offset, write.len);
        state.known = now;
    });
}

fn check_undeclared_vector_writes() {
    VECTORS.with(|vectors| {
        if let Some(state) = vectors.borrow_mut().as_mut() {
            // SAFETY: `VectorState::rdram`'s invariant.
            let now = unsafe { read_region(state.rdram) };
            record_undeclared(&state.known, &now, &[]);
            state.known = now;
        }
    });
}

// ---------------------------------------------------------------- storm

struct Entry {
    code: u32,
    epc: u32,
    vector: u32,
    nested: bool,
    gprs: [u64; 32],
    at: u64,
}

/// Counts consecutive entries of one exception that show no guest progress.
///
/// Two entries at the same site show none when both faulted with EXL set
/// within a millisecond of each other (the vector itself faults), or when the
/// general registers match apart from the kernel's `$k0`/`$k1` (the handler
/// keeps returning to the same instruction in the same state). System calls,
/// breaks, traps and coprocessor-unusable faults are deliberate outside a
/// handler, so there only the first rule applies to them. Interrupts are not
/// seen here and do not break a run.
struct StormDetector {
    limit: u64,
    last: Option<Entry>,
    consecutive: u64,
}

impl StormDetector {
    const NESTED_GAP_CYCLES: u64 = fn64_runtime::CPU_CLOCK_HZ / 1_000;

    const fn new(limit: u64) -> Self {
        Self {
            limit,
            last: None,
            consecutive: 0,
        }
    }

    /// The run length, once it exceeds the limit.
    fn enter(&mut self, entry: Entry, deliberate: bool) -> Option<u64> {
        let repeats = self.last.as_ref().is_some_and(|last| {
            let same_site =
                (last.code, last.epc, last.vector) == (entry.code, entry.epc, entry.vector);
            let vector_faults = last.nested
                && entry.nested
                && entry.at.saturating_sub(last.at) <= Self::NESTED_GAP_CYCLES;
            let same_state = !deliberate
                && (1..32)
                    .filter(|&index| index != K0 && index != K1)
                    .all(|index| last.gprs[index] == entry.gprs[index]);
            same_site && (vector_faults || same_state)
        });
        self.consecutive = if repeats { self.consecutive + 1 } else { 1 };
        self.last = Some(entry);
        (self.consecutive > self.limit).then_some(self.consecutive)
    }
}

fn check_storm(entry: Entry, exception: CpuException) {
    let (code, epc, vector, nested) = (entry.code, entry.epc, entry.vector, entry.nested);
    let deliberate = matches!(
        exception,
        CpuException::Syscall
            | CpuException::Breakpoint
            | CpuException::Trap
            | CpuException::CoprocessorUnusable
    );
    let tripped = STORM.with(|storm| {
        storm
            .borrow_mut()
            .as_mut()
            .and_then(|storm| storm.enter(entry, deliberate))
    });
    let Some(consecutive) = tripped else { return };
    if fn64_diag::exception::storm().is_none() {
        eprintln!(
            "[exception-forensics] {}: ExcCode={code} epc={epc:#010x} vector={vector:#010x} nested={nested} consecutive={consecutive}",
            ExceptionStorm::TAG
        );
        fn64_diag::exception::storm_tripped(ExceptionStorm {
            code,
            epc,
            vector,
            nested,
            thread: active_thread(),
            consecutive,
        });
    }
}

// ---------------------------------------------------------------- entry

/// Observe one architectural exception after `ctx` entered it. `status` is
/// CP0 Status as the faulting instruction saw it.
pub(super) fn observe_entry(
    fault: CpuFault,
    status: u32,
    vector: GuestPc,
    ctx: &RsContext,
    mem: &Rdram<'_>,
) {
    let CpuFaultKind::Exception {
        exception,
        epc,
        bad_vaddr,
        branch_delay,
        ..
    } = fault.kind
    else {
        return;
    };
    let code = exception.cause_code();
    let first_at_site = fn64_diag::guest_exception(code, epc.get(), bad_vaddr, active_thread);
    if first_at_site && exception != CpuException::CoprocessorUnusable {
        fn64_diag::hit_with(fn64_diag::Kind::GuestException, "exc.sample", || {
            sample(
                Sampled {
                    exception,
                    pc: fault.at.pc,
                    epc,
                    branch_delay,
                    bad_vaddr,
                    status,
                },
                ctx,
                mem,
            )
        });
    }
    if vector_watch_active() {
        check_undeclared_vector_writes();
        fn64_diag::exception::guest_exception_entered();
    }
    if ACTIVE.with(Cell::get) {
        check_storm(
            Entry {
                code,
                epc: epc.get(),
                vector: vector.get(),
                nested: status & STATUS_EXL != 0,
                gprs: ctx.gprs(),
                at: crate::sim_time(),
            },
            exception,
        );
    }
}

struct Sampled {
    exception: CpuException,
    /// The faulting instruction: `epc`, or `epc + 4` in a delay slot.
    pc: GuestPc,
    epc: GuestPc,
    branch_delay: bool,
    bad_vaddr: Option<u64>,
    status: u32,
}

const fn mnemonic(exception: CpuException) -> &'static str {
    match exception {
        CpuException::TlbModified => "Mod",
        CpuException::TlbRefillLoad
        | CpuException::XTlbRefillLoad
        | CpuException::TlbInvalidLoad => "TLBL",
        CpuException::TlbRefillStore
        | CpuException::XTlbRefillStore
        | CpuException::TlbInvalidStore => "TLBS",
        CpuException::AddressErrorLoad => "AdEL",
        CpuException::AddressErrorStore => "AdES",
        CpuException::Syscall => "Sys",
        CpuException::Breakpoint => "Bp",
        CpuException::ReservedInstruction => "RI",
        CpuException::CoprocessorUnusable => "CpU",
        CpuException::IntegerOverflow => "Ov",
        CpuException::Trap => "Tr",
        CpuException::FloatingPoint => "FPE",
    }
}

/// The RDRAM word at `pc`, through the TLB but with no MMIO hook, observer or
/// trap. `None` when the fetch does not translate or is not RDRAM.
fn instruction_word(pc: GuestPc, ctx: &RsContext, mem: &Rdram<'_>) -> Option<u32> {
    let physical = ctx
        .translate_instruction_address_diagnostic_v1(pc.get())
        .ok()?;
    mem.physical_rdram_word(physical.get())
}

fn sample(sampled: Sampled, ctx: &RsContext, mem: &Rdram<'_>) -> String {
    let status = sampled.status;
    let mut out = format!(
        "code={:08x} exc={} epc={:08x} bd={} exl={} cp0_epc={:08x} status={status:08x} fr={} fcsr={:08x}",
        sampled.exception.cause_code(),
        mnemonic(sampled.exception),
        sampled.epc.get(),
        u8::from(sampled.branch_delay),
        u8::from(status & STATUS_EXL != 0),
        ctx.cop0_epc,
        u8::from(status & super::STATUS_FR != 0),
        ctx.read_fcr(31),
    );
    match sampled.bad_vaddr {
        Some(address) => {
            let _ = write!(out, " badvaddr={address:016x}");
        }
        None => out.push_str(" badvaddr=none"),
    }
    let Some(word) = instruction_word(sampled.pc, ctx, mem) else {
        out.push_str(" word=unavailable");
        return out;
    };
    let _ = write!(out, " word={word:08x}");
    for operand in source_operands(word) {
        match operand {
            None => {}
            Some((name, Register::Gpr(index))) => {
                let _ = write!(out, " {name}=r{index}:{:016x}", ctx.r_u64(index));
            }
            Some((name, Register::Fpr(index))) => {
                // An odd FR=0 index names its even pair, as a COP1 transfer
                // does (`d_transfer_bits`).
                let double = ctx.d_transfer_bits(index);
                let _ = write!(
                    out,
                    " {name}=f{index}:slot={:016x}:s={:08x}({:?}):d={double:016x}({:?})",
                    ctx.fpr_slots()[usize::from(index)],
                    ctx.f_bits(index),
                    ctx.f_s(index),
                    f64::from_bits(double),
                );
            }
        }
    }
    out
}

// ------------------------------------------------------------- operands

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Register {
    Gpr(u8),
    Fpr(u8),
}

type Operands = [Option<(&'static str, Register)>; 2];

/// The registers `word` reads, by field (MIPS III opcode maps, VR4300 User's
/// Manual chapter 16). An encoding with no operation there reads none.
fn source_operands(word: u32) -> Operands {
    let field = |shift: u32| ((word >> shift) & 31) as u8;
    let rs = Some(("rs", Register::Gpr(field(21))));
    let rt = Some(("rt", Register::Gpr(field(16))));
    let ft = Some(("ft", Register::Fpr(field(16))));
    let fs = Some(("fs", Register::Fpr(field(11))));
    let function = word & 0x3f;
    match word >> 26 {
        0x00 => match function {
            // SLL SRL SRA, DSLL DSRL DSRA and their +32 forms.
            0x00 | 0x02 | 0x03 | 0x38 | 0x3a | 0x3b | 0x3c | 0x3e | 0x3f => [rt, None],
            // JR JALR MTHI MTLO.
            0x08 | 0x09 | 0x11 | 0x13 => [rs, None],
            // Variable shifts, multiply/divide, three-register ALU, traps.
            0x04 | 0x06 | 0x07 | 0x14 | 0x16..=0x1f | 0x20..=0x27 | 0x2a..=0x34 | 0x36 => {
                [rs, rt]
            }
            _ => [None, None],
        },
        // REGIMM, BLEZ(L) BGTZ(L), immediate ALU except LUI, DADDI(U).
        0x01 | 0x06..=0x0e | 0x16..=0x19 => [rs, None],
        // BEQ(L) BNE(L).
        0x04 | 0x05 | 0x14 | 0x15 => [rs, rt],
        // MTC0 DMTC0.
        0x10 if matches!(field(21), 0x04 | 0x05) => [rt, None],
        0x11 => match field(21) {
            // MFC1 DMFC1.
            0x00 | 0x01 => [fs, None],
            // MTC1 DMTC1 CTC1.
            0x04..=0x06 => [rt, None],
            // S and D: ADD SUB MUL DIV and C.cond read both.
            0x10 | 0x11 if !(0x04..0x30).contains(&function) => [fs, ft],
            0x10 | 0x11 | 0x14 | 0x15 => [fs, None],
            _ => [None, None],
        },
        // LDL LDR LWL LWR merge into rt; integer stores, SC, SCD, SD.
        0x1a | 0x1b | 0x22 | 0x26 | 0x28..=0x2e | 0x38 | 0x3c | 0x3f => [rs, rt],
        // Loads, CACHE, LL, LWC1, LLD, LDC1, LD.
        0x20 | 0x21 | 0x23..=0x25 | 0x27 | 0x2f | 0x30 | 0x31 | 0x34 | 0x35 | 0x37 => {
            [rs, None]
        }
        // SWC1 SDC1.
        0x39 | 0x3d => [rs, ft],
        _ => [None, None],
    }
}
