//! Lane-neutral MIPS-III execution semantics shared by static and dynamic runners.
//!
//! The `dynamic_mips` fallback lane uses these semantics through the thin
//! `interp` module, while the compact static-micro-op lane calls the same
//! straight-instruction step without gaining dynamic fetch authority.
//!
//! The dynamic lane is an instrumented MIPS-III interpreter that
//! executes one admitted [`CodeBank`] behind the **same** [`BlockExit`] contract
//! the emitted AOT bank runner satisfies.
//!
//! # Why this exists
//!
//! Execution closure (`docs/UNIVERSAL-RUNTIME-PLAN.md`) requires that *every*
//! bank-qualified CPU destination runs. Where a static AOT admission cannot be
//! proven (bytes or targets produced only at runtime), the interpreter runs the
//! same words instrumented instead of faulting. For that fallback to be sound it
//! must be *architecturally indistinguishable* from the AOT lane: given the same
//! bank, entry, budget, [`RecompContext`], and [`Rdram`], it must leave
//! byte-identical `RecompContext` + `Rdram` state and return an identical
//! [`BlockRun`]. That equivalence is the correctness proof, exercised by the
//! differential integration test.
//!
//! # Shared ISA authority
//!
//! Instructions are decoded through [`crate::decoder::decode`] — the *same*
//! decoder the AOT emitter uses. The interpreter therefore never decodes more
//! weakly than the AOT lane: an encoding the decoder does not recognize becomes
//! the architectural reserved-instruction exception here, never a code-generation
//! failure, panic, or silent nop.
//!
//! # Scope (first slice)
//!
//! Covered: the ordinary integer/logical/shift ALU (32- and 64-bit), HI/LO
//! mult/div, every load/store width (including the `^2`/`^3` sub-word swizzle
//! and the LWL/LWR/LDL/LDR/SWL/… unaligned merges via the *same* [`Rdram`]
//! accessors), LL/SC reservations, all conditional branches (taken/not-taken and
//! the branch-likely annulment), J/JAL/JR/JALR with correct delay-slot semantics
//! (delay instruction executes before the transfer commits; a `jr`/`jalr` target
//! is snapshotted before a delay slot that overwrites the source register), the
//! `j self`/`b self` cooperative [`BlockExit::Yield`], deterministic
//! instruction-budget [`BlockExit::Checkpoint`]s that never split a branch/delay
//! pair, canonical 32-bit data translation through recorded TLB entries,
//! precise aligned-memory AdEL/AdES plus TLB refill/invalid/modified faults,
//! an access outside owned backing as a typed [`CpuFaultKind::MemoryFault`]
//! reusing the U4 checked `Rdram` accessors, and `ERET` (a privileged,
//! delay-slot-free transfer, handled the same as `emit_bank_eret` in
//! emit.rs: `RecompContext::exception_return_pc`'s ErrorEPC/ERL-over-EPC/EXL
//! precedence and LLbit clear, resolved as an unconditional
//! [`BlockExit::ResolveTransfer`]).
//!
//! COP1 transfers, memory operations, branches, arithmetic, conditional moves,
//! comparisons, and conversions share the AOT lane's softfloat/FCSR helpers;
//! disabled COP1 or COP2 use becomes a typed Coprocessor Unusable fault.
//! COP1 accesses use the physical-FGR model: FR=0 reaches only the even FGRs (an
//! odd single moves through the high word of its even partner, a double requires
//! an even register, and arithmetic operands follow the `fs_bits` rule) and FR=1 exposes each full 64-bit FGR. Signed arithmetic overflow
//! (`ADDI`/`ADD`/`SUB`/`DADDI`/`DADD`/`DSUB`) raises a typed
//! [`CpuException::IntegerOverflow`] without modifying the destination
//! register. COP2 has its moves; its loads and stores remain unsupported.
//! Unsupported decoded instructions remain loud [`StepFault::Unsupported`]s.
//! Canonical 32-bit instruction translation is supplied by the one-unit
//! [`crate::fetch::run_mapped_bank`] wrapper, which fetches by physical identity
//! before constructing this interpreter's execution-local virtual view.
//! Modeled 32-bit COP0 moves, the inclusive Random/Wired instruction countdown,
//! and `TLBWI`/`TLBWR`/`TLBR`/`TLBP` share the typed context with the arbitrary-PC
//! AOT lane. The outer `BlockProgram` dispatcher applies the same typed CPU
//! faults to CP0 and selects the guest exception vector in either lane.
//!
//! On an interpreter `MemoryFault`, stderr also names the executing bank,
//! access, translation and branch owner before the unified runner reports
//! the stop (see `docs/PERF-BASELINE.md`, cold-boot dynamic lane). Unbacked
//! includes rejected device accesses. Width is the checked operand size,
//! including the aligned container for unaligned merges.

#![cfg_attr(
    not(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime")),
    allow(dead_code)
)]

use crate::cpi::TurnStart;
use crate::data_bus::DataBus;
use crate::primary_cache::CachedBus;
use crate::decoder::{decode, Instruction};
use crate::execution::{
    BankId, BlockExit, BlockRun, CodeCatalog, CpuException, CpuFault, CpuFaultKind, ExecutionKey,
    GuestPc, InstructionBudget, WidePc,
};
use crate::runtime::{
    Cop0ReadSource, DataAccessError, DataAccessKind, FpuException, Rdram, RecompContext,
    TranslatedDataAddress,
};
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use crate::span::link_register;
use crate::span::{aligned_memory_access, data_access, encoded_base, takes_any_alignment};
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
use crate::step::{CodeAddress, PendingSlot};

/// A hardware-register (KSEG1 MMIO) access the interpreter recognizes as
/// *not* backed RDRAM and routes to a modeled device instead of faulting.
///
/// # Why this is a trait, and why it lives here
///
/// The interpreter (`fn64-cpu-runtime`) must reach the runtime's modeled device
/// state (`fn64-runtime`'s `DeviceFabric`/`MmioSpace`) to give a guest MMIO
/// load a modeled register value and a guest MMIO store a modeled effect. But
/// `fn64-cpu-runtime` must not depend on `fn64-runtime` (the dependency edge runs
/// the other way — `docs/DESIGN.md` §1, and `fn64-runtime/Cargo.toml`'s note on
/// the one-way direction). So the seam is a *port trait* owned here and
/// *implemented* on the runtime side over the SAME peripheral state the AOT/
/// shim lanes use: there is no second device authority, only a typed door
/// through which the interpreter reaches the one that already exists.
///
/// # The load-bearing safety property lives in `None`
///
/// A port is the sole authority on which addresses are its MMIO window. A
/// `read_w`/`write_w` returning [`MmioOutcome::NotMmio`] means "this effective
/// address is not a register I model" — the interpreter then falls through to
/// the ordinary [`Rdram::try_load_w`]/[`Rdram::try_store_w`] accessor, which
/// faults typed if the address is also outside backed RDRAM. An MMIO window
/// therefore never makes an arbitrary out-of-RDRAM address "succeed": only the
/// exact register offsets the port claims are diverted; everything else stays a
/// [`CpuFaultKind::MemoryFault`], exactly as before this seam existed.
pub trait MmioPort {
    /// Word read of the KSEG1 effective address `vaddr` (full 64-bit,
    /// sign-extended, as the guest computed it).
    fn read_w(&mut self, vaddr: u64) -> MmioOutcome<u32>;
    /// Word store of `value` to the KSEG1 effective address `vaddr`.
    fn write_w(&mut self, vaddr: u64, value: u32) -> MmioOutcome<()>;
}

/// One architecturally aligned word address reached through a canonical direct
/// KSEG0/KSEG1 data translation.
///
/// The interpreter constructs this token only after its ordinary alignment and
/// address-translation checks succeed. A cartridge adapter can therefore
/// classify direct CPU cartridge accesses without accepting mapped/TLB or
/// noncanonical aliases. The adapter remains the sole authority for the actual
/// cartridge window; this crate deliberately contains no PI-domain constants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlignedDirectWordAddress(u64);

impl AlignedDirectWordAddress {
    /// The canonical zero- or sign-extended effective address selected by
    /// translation.
    pub const fn get(self) -> u64 {
        self.0
    }

    fn from_translated(address: u64) -> Option<Self> {
        let upper = address >> 32;
        let low = address as u32;
        ((address & 3 == 0)
            && (upper == 0 || upper == u32::MAX as u64)
            && (0x8000_0000..0xc000_0000).contains(&low))
        .then_some(Self(address))
    }
}

/// Result of offering a proven direct word load to cartridge storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CartridgeReadOutcome {
    /// The address is outside this cartridge adapter's window.
    NotCartridge,
    /// The immutable cartridge supplied the architectural big-endian word.
    Handled(u32),
    /// The address is cartridge-domain but cannot be read (for example, no ROM
    /// is installed or the complete word lies outside its bounded image).
    Fault,
}

/// Result of classifying a proven direct word store against cartridge storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CartridgeStoreOutcome {
    /// The address is outside this cartridge adapter's window.
    NotCartridge,
    /// The address names immutable cartridge storage; the interpreter must
    /// fault without changing ordinary backing or exposing a write capability.
    ReadOnlyFault,
}

/// Read-only direct CPU access to installed cartridge storage.
///
/// There is intentionally no write method. [`Self::classify_store_w`] only
/// identifies a store that must fault, keeping immutable ROM mutation
/// unrepresentable at this seam.
pub trait CartridgeWordPort {
    fn read_w(&mut self, address: AlignedDirectWordAddress) -> CartridgeReadOutcome;
    fn classify_store_w(&mut self, address: AlignedDirectWordAddress) -> CartridgeStoreOutcome;
}

/// Distinct CPU memory authorities composed for one interpreted execution.
///
/// MMIO remains a register-only port. Cartridge storage is optional so the
/// existing no-cartridge and MMIO-only entrypoints retain their exact ordinary
/// RDRAM/fault fallback behavior.
pub struct MemoryPort<'a> {
    mmio: &'a mut dyn MmioPort,
    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    injected: bool,
    cartridge: Option<&'a mut dyn CartridgeWordPort>,
}

impl<'a> MemoryPort<'a> {
    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    pub(crate) fn backing(mmio: &'a mut NoMmio) -> Self {
        Self {
            mmio,
            injected: false,
            cartridge: None,
        }
    }

    pub fn new(mmio: &'a mut dyn MmioPort, cartridge: &'a mut dyn CartridgeWordPort) -> Self {
        Self {
            mmio,
            #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
            injected: true,
            cartridge: Some(cartridge),
        }
    }

    pub fn mmio_only(mmio: &'a mut dyn MmioPort) -> Self {
        Self {
            mmio,
            #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
            injected: true,
            cartridge: None,
        }
    }
}

/// The result of offering a word access to an [`MmioPort`].
///
/// Deliberately three-valued so the "in the window but the device rejected it"
/// case (an unmodeled register, a misaligned MMIO address, a device fault)
/// stays a *loud typed* outcome rather than collapsing into either a silent nop
/// or a spurious RDRAM fault. The interpreter surfaces [`MmioOutcome::Fault`] as
/// a [`CpuFaultKind::MemoryFault`] naming the faulting address — never a panic
/// or a nop.
#[cfg_attr(not(feature = "dev-interpreter"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmioOutcome<T> {
    /// The address is not in this port's modeled MMIO window; the interpreter
    /// must handle it as ordinary memory (backed RDRAM, or a typed fault).
    NotMmio,
    /// A modeled register access; `T` is the read value (`u32`) or `()` for a
    /// store whose modeled effect has been applied.
    Handled(T),
    /// The address is in the port's window but the device could not service it
    /// (unmodeled register, misaligned, or a device-level fault). Carries the
    /// faulting effective address for a typed [`CpuFaultKind::MemoryFault`].
    Fault { addr: u64 },
}

/// The no-device port: every access is [`MmioOutcome::NotMmio`], so the
/// interpreter behaves *exactly* as it did before the MMIO seam existed (word
/// loads/stores go straight to backed RDRAM, and an out-of-RDRAM address is a
/// typed [`CpuFaultKind::MemoryFault`]). [`run_bank`] uses this, which is why
/// adding the seam is byte-identical for every caller that does not opt in.
pub struct NoMmio;

impl MmioPort for NoMmio {
    fn read_w(&mut self, _vaddr: u64) -> MmioOutcome<u32> {
        MmioOutcome::NotMmio
    }
    fn write_w(&mut self, _vaddr: u64, _value: u32) -> MmioOutcome<()> {
        MmioOutcome::NotMmio
    }
}

/// Why one interpreter step could not execute an instruction whose *encoding*
/// the shared decoder recognizes but whose *architecture* this slice does not
/// yet model. Distinct from a guest [`CpuFault`]: this is a translator/runtime
/// coverage boundary (the AOT lane emits a host `panic!` for the same words),
/// surfaced as a typed value so the interpreter never panics or silently nops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnsupportedOp {
    /// The bank-qualified PC of the unsupported instruction.
    pub at: ExecutionKey,
    /// The decoded instruction (its `Debug` names the opcode in diagnostics).
    pub instruction: Instruction,
    /// The raw 32-bit encoding of the unsupported instruction. Kept alongside
    /// the decoded form so a dispatcher lane can surface a typed
    /// [`CpuFaultKind::UnsupportedInstruction`] naming the exact opcode without
    /// re-resolving the word from the catalog.
    pub word: u32,
}

impl UnsupportedOp {
    /// Surface this translator/runtime coverage boundary as the typed guest
    /// [`CpuFault`] the block dispatcher understands. The two are deliberately
    /// distinct types — an [`UnsupportedOp`] is a *lane* limitation, a
    /// [`CpuFault`] is the dispatcher's uniform `BlockExit::Fault` currency — so
    /// the conversion is explicit rather than a `From` that blurs the boundary.
    pub fn into_cpu_fault(self) -> CpuFault {
        CpuFault {
            at: self.at,
            kind: CpuFaultKind::UnsupportedInstruction { word: self.word },
        }
    }
}

/// Outcome of executing exactly one instruction (and, for a control transfer,
/// its delay slot) at a given PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Ordinary instruction retired; continue at the next sequential PC.
    Fallthrough { next: u32, retired: u32 },
    /// A control transfer resolved to a typed [`BlockExit`]. `retired` is the
    /// instruction count that fully retired *in this step* (2 for a committed
    /// branch/delay pair, 0 when a delay-slot fault annuls the branch).
    Exit { exit: BlockExit, retired: u32 },
}

/// A fault raised mid-step: either a guest CPU fault ([`CpuFault`]) or an
/// unsupported-opcode coverage boundary. Both are typed; neither panics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepFault {
    Cpu { fault: CpuFault, attempted: u32 },
    Unsupported(UnsupportedOp),
}

/// Precise architectural location of one straight instruction. Keeping the
/// branch owner with the delay-slot PC prevents a memory helper from
/// accidentally reporting the delay PC as EPC or clearing Cause.BD.
#[derive(Clone, Copy)]
pub(crate) struct FaultSite {
    pc: u32,
    epc: u32,
    branch_delay: bool,
}

impl FaultSite {
    pub(crate) const fn straight(pc: u32) -> Self {
        Self {
            pc,
            epc: pc,
            branch_delay: false,
        }
    }

    /// The slot of `branch`, which another branch may have moved.
    pub(crate) const fn in_slot(pc: u32, branch: u32) -> Self {
        Self {
            pc,
            epc: branch,
            branch_delay: true,
        }
    }
}

/// Execute one ordinary instruction through the shared architectural semantic
/// kernel. This entry point owns no instruction-fetch or executable-image
/// authority; callers must perform admission and live-word verification before
/// invoking it. Decoding the admitted word here prevents a caller from pairing
/// one raw encoding with another instruction's decoded semantics.
pub(crate) fn execute_straight_word(
    bank: BankId,
    pc: u32,
    word: u32,
    retired_before: u32,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> Result<Step, StepFault> {
    execute_word_at(
        bank,
        FaultSite::straight(pc),
        word,
        retired_before,
        ctx,
        mem,
    )
}

/// [`execute_straight_word`] for a word that may sit in a delay slot.
pub(crate) fn execute_word_at(
    bank: BankId,
    site: FaultSite,
    word: u32,
    retired_before: u32,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> Result<Step, StepFault> {
    execute_word_with_fetch(bank, site, word, retired_before, ctx, mem, None)
}

pub(crate) fn execute_word_with_fetch(
    bank: BankId,
    site: FaultSite,
    word: u32,
    retired_before: u32,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    turn: Option<TurnStart<'_>>,
) -> Result<Step, StepFault> {
    with_one_word(bank, site, word, turn, |interp, instr| {
        let mut mmio = NoMmio;
        let port = &mut MemoryPort::mmio_only(&mut mmio);
        interp.straight(site, word, instr, ctx, mem, port, retired_before)
    })
}

/// [`execute_word_at`] through the exact caches.
pub(crate) fn execute_cached_word_at(
    bank: BankId,
    site: FaultSite,
    word: u32,
    ctx: &mut RecompContext,
    mem: &mut CachedBus<'_, '_, '_>,
) -> Result<Step, StepFault> {
    with_one_word(bank, site, word, None, |interp, instr| {
        let mut mmio = NoMmio;
        let port = &mut MemoryPort::mmio_only(&mut mmio);
        interp.straight_on(site, word, instr, ctx, mem, port, 0, exec_cached_straight)
    })
}

#[inline(always)]
fn with_one_word(
    bank: BankId,
    site: FaultSite,
    word: u32,
    turn: Option<TurnStart<'_>>,
    run: impl FnOnce(&Interp<'_>, Instruction) -> Result<Step, StepFault>,
) -> Result<Step, StepFault> {
    let pc = site.pc;
    let instruction = decode(word);
    assert!(
        !instruction.has_delay_slot(),
        "execute_straight_word requires an ordinary instruction: bank={bank:?} pc={pc:#010x} word={word:#010x} decoded={instruction:?}"
    );
    let words = [word];
    let source = InstructionUnit {
        bank,
        entry: GuestPc::new(pc),
        words: &words,
    };
    let interp = Interp {
        instructions: &source,
        bank,
        turn,
    };
    run(&interp, instruction)
}

/// Run one admitted immutable bank (identified by `bank` within `catalog`) as
/// the interpreter lane.
///
/// This is the interpreter counterpart of a single [`emit_bank_runner`]-emitted
/// callable: it starts at `entry`, executes decoded instructions against `ctx`
/// and `mem`, and returns the same typed [`BlockRun`] the AOT runner would for
/// the same inputs. Words are fetched through [`CodeCatalog::resolve`], the same
/// admission the AOT program uses, so a hole never becomes executable and a
/// malformed PC faults identically. `entry.bank` must equal `bank`; a mismatch
/// is an [`CpuFaultKind::UnknownBank`] fault, exactly as the AOT runner reports.
///
#[cfg(feature = "dev-interpreter")]
pub fn run_bank(
    catalog: &CodeCatalog,
    bank: BankId,
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> Result<BlockRun, UnsupportedOp> {
    run_bank_with_mmio(catalog, bank, entry, budget, ctx, mem, &mut NoMmio)
}

/// [`run_bank`] with a hardware-register ([`MmioPort`]) door installed.
///
/// Identical to [`run_bank`] except that a word load/store whose effective
/// address the `port` claims as a modeled register is routed to the port
/// instead of backed RDRAM: an interpreted `lw` of a device register gets the
/// port's modeled value, and an interpreted `sw` updates the port's modeled
/// state, through the SAME peripheral authority the AOT/shim lanes use. Every
/// other access — including any address the port does not claim — is handled
/// exactly as [`run_bank`] handles it, so hole-stays-a-fault is untouched:
/// [`run_bank`] itself is just this function with a [`NoMmio`] port.
#[cfg(feature = "dev-interpreter")]
pub fn run_bank_with_mmio(
    catalog: &CodeCatalog,
    bank: BankId,
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    port: &mut dyn MmioPort,
) -> Result<BlockRun, UnsupportedOp> {
    run_bank_with_memory_port(
        catalog,
        bank,
        entry,
        budget,
        ctx,
        mem,
        &mut MemoryPort::mmio_only(port),
    )
}

/// [`run_bank`] with distinct register and cartridge-memory authorities.
#[cfg(feature = "dev-interpreter")]
pub fn run_bank_with_memory_port(
    catalog: &CodeCatalog,
    bank: BankId,
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    port: &mut MemoryPort<'_>,
) -> Result<BlockRun, UnsupportedOp> {
    ctx.provenance = Default::default();
    crate::run_evidence::observe(|state| {
        if entry.bank == bank && catalog.resolve(entry).is_ok() {
            state.counts.dev_interpreter_entries += 1;
        } else if entry.pc.is_instruction_aligned() {
            state.counts.unsupported_destinations += 1;
        }
    });
    let interp = Interp {
        instructions: catalog,
        bank,
        turn: None,
    };
    interp.run(entry, budget, ctx, mem, port)
}

/// How many jumps may stand in each other's delay slots. A longer chain stops
/// loudly: on a console, only an interrupt would end one that repeats.
const LONGEST_JUMP_CHAIN: u32 = 8;

/// Run a jump and the jump in its delay slot for compiled code, which has
/// verified both `words`. One interpreter routine has the rules for all lanes.
/// The instructions of the run include the `executed` ones in front of the pair.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
pub fn run_jump_chain(
    entry: ExecutionKey,
    words: [u32; 2],
    executed: u32,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    let instructions = InstructionUnit {
        bank: entry.bank,
        entry: entry.pc,
        words: &words,
    };
    let interp = Interp {
        instructions: &instructions,
        bank: entry.bank,
        turn: (!crate::cpi::issue_timing()).then(|| {
            TurnStart::generated(entry.pc.get().wrapping_sub(4 * executed))
        }),
    };
    let [instr, slot] = words.map(decode);
    let pc = entry.pc.get();
    match interp.control_transfer(
        pc,
        instr,
        pc.wrapping_add(4),
        words[1],
        slot,
        executed + 2 < budget.get(),
        ctx,
        mem,
        &mut MemoryPort::mmio_only(&mut NoMmio),
        executed,
    ) {
        Ok(Step::Exit { exit, retired }) => BlockRun::new(exit, executed + retired),
        Ok(Step::Fallthrough { .. }) => unreachable!("a control transfer never falls through"),
        Err(StepFault::Cpu { fault, attempted }) => {
            BlockRun::new(BlockExit::Fault(fault), executed + attempted)
        }
        Err(StepFault::Unsupported(op)) => {
            BlockRun::new(BlockExit::Fault(op.into_cpu_fault()), executed)
        }
    }
}

/// Run the instruction at [`RecompContext::wide_pc`], with its slot if it is a
/// jump, for the block clock. Its words come from RDRAM. It retires as many as
/// in the other lanes and books their stalls.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
pub fn run_wide_unit(bank: BankId, ctx: &mut RecompContext, mem: &mut Rdram<'_>) -> BlockRun {
    use crate::fetch::InstructionFetchSite;
    ctx.provenance = Default::default();
    let wide = ctx.wide_pc.expect("a wide transfer names its target");
    let pc = CodeAddress::new(wide.get());
    let mut stalls = 0;
    let mut previous = None;
    let mut fetch = |site, at: CodeAddress, ctx: &RecompContext, mem: &Rdram<'_>| {
        let live = match crate::fetch::snapshot_live_word(ctx, mem, bank, site, at) {
            Ok(live) => live,
            Err(crate::DynamicMappedErrorV1::Fetch {
                fault,
                attempted_instructions,
            }) => return Err((fault, attempted_instructions)),
            Err(error) => unreachable!("reading a live word admits nothing: {error}"),
        };
        stalls += at.fetch_cost(live.physical_address)
            + crate::cpi::instruction_stall(previous.replace(live.word), live.word);
        Ok((live.word, live.physical_address))
    };
    let no_words = InstructionUnit {
        bank,
        entry: wide.low(),
        words: &[],
    };
    let interp = Interp {
        instructions: &no_words,
        bank,
        turn: None,
    };
    let site = FaultSite::straight(wide.low().get());
    let run = fetch(InstructionFetchSite::primary(wide.low()), pc, ctx, mem).and_then(
        |(word, primary_pa)| {
            let instr = decode(word);
            let mut mmio = NoMmio;
            let port = &mut MemoryPort::mmio_only(&mut mmio);
            let ran = if instr.has_delay_slot() {
                let slot = pc.plus(4);
                let site = InstructionFetchSite::DelaySlot {
                    branch_pc: pc.low(),
                    pc: slot.low(),
                };
                match fetch(site, slot, ctx, mem) {
                    Ok((second, slot_pa)) => interp.jump_chain(
                        pc,
                        instr,
                        (second, decode(second)),
                        [Some(primary_pa), Some(slot_pa)],
                        true,
                        ctx,
                        mem,
                        port,
                        0,
                    ),
                    Err((missing, 2)) => {
                        let result =
                            crate::step::branch_with_missing_slot(bank, pc, word, missing, ctx);
                        if !matches!(result, Err((_, 1))) {
                            note_executed_chain_or_wide_physical(primary_pa);
                        }
                        result
                            .map(|exit| Step::Exit { exit, retired: 2 })
                            .map_err(|(fault, attempted)| StepFault::Cpu { fault, attempted })
                    }
                    Err(stop) => return Err(stop),
                }
            } else {
                let straight = interp.straight(site, word, instr, ctx, mem, port, 0);
                if straight.is_ok() {
                    note_executed_chain_or_wide_physical(primary_pa);
                }
                straight
            };
            Ok(match ran {
                Ok(Step::Fallthrough { retired, .. }) => (pc.plus(4).enter(bank, ctx), retired),
                Ok(Step::Exit { exit, retired }) => (exit, retired),
                Err(StepFault::Cpu { fault, attempted }) => {
                    report_memory_fault(ctx, fault, instr, None);
                    (BlockExit::Fault(fault), attempted)
                }
                Err(StepFault::Unsupported(op)) => (BlockExit::Fault(op.into_cpu_fault()), 0),
            })
        },
    );
    let (exit, retired) = run.unwrap_or_else(|(fault, attempted)| {
        (BlockExit::Fault(fault), attempted)
    });
    if retired != 0 {
        crate::charge_cpu_stall_cycles(stalls);
    }
    let at = ExecutionKey::new(bank, wide.low());
    BlockRun::new(crate::execution::finish_stepped_word(at, exit), retired)
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
thread_local! {
    /// Physical RDRAM addresses of instructions executed via `run_wide_unit`
    /// or `jump_chain` nested delay-slot fetches (`step >= 2`), drained by
    /// `fn64-abi` into its dynamic executed-word bitmap.
    static EXECUTED_CHAIN_AND_WIDE_PHYSICAL_WORDS: std::cell::RefCell<Vec<u32>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
fn note_executed_chain_or_wide_physical(pa: u32) {
    if pa < crate::RDRAM_LEN as u32 {
        EXECUTED_CHAIN_AND_WIDE_PHYSICAL_WORDS.with(|cell| {
            let mut words = cell.borrow_mut();
            if !words.contains(&pa) {
                words.push(pa);
            }
        });
    }
}

/// Drain every physical RDRAM instruction word executed via [`run_wide_unit`]
/// or a nested delay-slot fetch in [`run_jump_chain`] since the last drain.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
pub fn drain_executed_chain_or_wide_physical_words(mut visit: impl FnMut(u32)) {
    EXECUTED_CHAIN_AND_WIDE_PHYSICAL_WORDS.with(|cell| {
        if cell.borrow().is_empty() {
            return;
        }
        for pa in cell.borrow_mut().drain(..) {
            visit(pa);
        }
    });
}

/// A production build runs only code that it has admitted, and the instruction
/// at the target of such a jump is not known before the jump runs.
#[cfg(not(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime")))]
pub fn run_jump_chain(
    entry: ExecutionKey,
    _words: [u32; 2],
    _executed: u32,
    _budget: InstructionBudget,
    _ctx: &mut RecompContext,
    _mem: &mut Rdram<'_>,
) -> BlockRun {
    panic!(
        "control transfer at {:#010X} has another in its delay slot, which only the interpreter runs",
        entry.pc.get()
    )
}

trait InstructionSource {
    fn resolve(&self, key: ExecutionKey) -> Result<u32, CpuFault>;
}

impl InstructionSource for CodeCatalog {
    fn resolve(&self, key: ExecutionKey) -> Result<u32, CpuFault> {
        CodeCatalog::resolve(self, key).map(|resolved| resolved.word)
    }
}

struct InstructionUnit<'a> {
    bank: BankId,
    entry: GuestPc,
    words: &'a [u32],
}

impl InstructionSource for InstructionUnit<'_> {
    fn resolve(&self, key: ExecutionKey) -> Result<u32, CpuFault> {
        if key.bank != self.bank {
            return Err(CpuFault {
                at: key,
                kind: CpuFaultKind::UnknownBank,
            });
        }
        if !key.pc.is_instruction_aligned() {
            return Err(CpuFault::instruction_address_error(key));
        }
        let pc = key.pc.get();
        let entry = self.entry.get();
        if pc == entry {
            return Ok(self.words[0]);
        }
        if self.words.len() == 2 && pc == entry.wrapping_add(4) {
            return Ok(self.words[1]);
        }
        Err(CpuFault {
            at: key,
            kind: CpuFaultKind::UnmappedPc {
                bank_start: entry,
                bank_end: entry.wrapping_add(self.words.len() as u32 * 4),
            },
        })
    }
}

/// Run one already-admitted mapped instruction unit without imposing a
/// non-wrapping virtual-span geometry on the architectural 32-bit PC.
#[cfg(any(test, feature = "dev-interpreter"))]
#[allow(dead_code)]
pub(crate) fn run_instruction_unit_with_memory_port(
    bank: BankId,
    entry: GuestPc,
    words: &[u32],
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    port: &mut MemoryPort<'_>,
) -> Result<BlockRun, UnsupportedOp> {
    assert!(
        matches!(words.len(), 1 | 2),
        "mapped instruction unit must contain one straight word or one branch/delay pair"
    );
    let instructions = InstructionUnit { bank, entry, words };
    let interp = Interp {
        instructions: &instructions,
        bank,
        turn: None,
    };
    interp.run(ExecutionKey::new(bank, entry), budget, ctx, mem, port)
}

/// Run one already-admitted, pre-decoded mapped instruction unit (1 straight
/// word or 1 branch+delay pair) directly, avoiding redundant `decode()` and
/// loop-resolve overhead on cached dynamic units.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_predecoded_instruction_unit_with_memory_port(
    bank: BankId,
    entry: GuestPc,
    word0: u32,
    instr0: Instruction,
    delay: Option<(u32, Instruction)>,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    port: &mut MemoryPort<'_>,
) -> Result<BlockRun, UnsupportedOp> {
    if !entry.is_instruction_aligned() {
        return Ok(BlockRun::new(
            BlockExit::Fault(CpuFault {
                at: ExecutionKey::new(bank, entry),
                kind: CpuFaultKind::UnalignedPc,
            }),
            0,
        ));
    }
    let word_buf = [word0, delay.map_or(0, |(w, _)| w)];
    let words = if delay.is_some() {
        &word_buf[..2]
    } else {
        &word_buf[..1]
    };
    let instructions = InstructionUnit { bank, entry, words };
    let interp = Interp {
        instructions: &instructions,
        bank,
        turn: None,
    };
    let pc = entry.get();
    if instr0.has_delay_slot() {
        let (delay_word, delay_instr) =
            delay.expect("pre-decoded branch unit must supply its delay slot");
        if !budget.can_fit(0, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS) {
            return Ok(BlockRun::new(BlockExit::Checkpoint(interp.key(pc)), 0));
        }
        let delay_pc = pc.wrapping_add(4);
        let attempt_runtime_fetch = 2 < budget.get();
        return match interp.control_transfer(
            pc,
            instr0,
            delay_pc,
            delay_word,
            delay_instr,
            attempt_runtime_fetch,
            ctx,
            mem,
            port,
            0,
        ) {
            Ok(Step::Exit { exit, retired }) => Ok(BlockRun::new(
                crate::execution::finalize_executable_write_exit_after(
                    bank,
                    exit,
                    || crate::StoreSite::Exact(GuestPc::new(delay_pc)),
                ),
                retired,
            )),
            Ok(Step::Fallthrough { .. }) => {
                unreachable!("a control transfer never falls through")
            }
            Err(StepFault::Cpu { fault, attempted }) => {
                report_memory_fault(ctx, fault, delay_instr, Some(pc));
                Ok(BlockRun::new(
                    crate::execution::finalize_executable_write_exit(
                        bank,
                        BlockExit::Fault(fault),
                    ),
                    attempted,
                ))
            }
            Err(StepFault::Unsupported(op)) => Err(op),
        };
    }

    match interp.straight(
        FaultSite {
            pc,
            epc: pc,
            branch_delay: false,
        },
        word0,
        instr0,
        ctx,
        mem,
        port,
        0,
    ) {
        Ok(Step::Fallthrough { next, retired }) => {
            let pending = crate::runtime::take_post_instruction_boundaries_after(
                || crate::execution::retired_before(GuestPc::new(next)),
            );
            if pending.executable_write() {
                pending.interrupt_window_only().restore();
                return Ok(BlockRun::new(
                    BlockExit::ExecutableWrite {
                        source_bank: bank,
                        resume: interp.key(next),
                    },
                    retired,
                ));
            }
            // The continuation is unproven here; the dispatcher serves an
            // interrupt-window request once it has resolved it.
            pending.restore();
            Ok(BlockRun::new(
                BlockExit::ResolveTransfer {
                    source_bank: bank,
                    target_pc: GuestPc::new(next),
                },
                retired,
            ))
        }
        Ok(Step::Exit { exit, retired }) => Ok(BlockRun::new(
            crate::execution::finalize_executable_write_exit(bank, exit),
            retired,
        )),
        Err(StepFault::Cpu { fault, attempted }) => {
            report_memory_fault(ctx, fault, instr0, None);
            Ok(BlockRun::new(BlockExit::Fault(fault), attempted))
        }
        Err(StepFault::Unsupported(op)) => Err(op),
    }
}

/// The decoded prefix already includes each instruction's own latency.
/// Fetch stalls and the incoming dependency are specific to this execution.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
pub(crate) struct IssuePrefix<'a> {
    pub static_stalls: &'a [u32],
    pub extra: u32,
    /// Stop before a word that is not plain or that raises an exception, and
    /// leave everything as that word would find it.
    pub span: bool,
}

/// Whether a span may try `item`: nothing outside the CPU and RDRAM sees it,
/// and it changes nothing that a span is checked against when it starts. It
/// may still raise an exception.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[inline]
fn is_plain(
    item: &crate::dynamic_store::DecodedDynamicInstr,
    ctx: &RecompContext,
    mem: &Rdram<'_>,
) -> bool {
    if item.register_only {
        return true;
    }
    if let Some((access, width)) = data_access(item.instr) {
        let address = encoded_address(item.word, ctx);
        // A misaligned one still raises, but that is up to the word.
        let place = mem.timed_span_address(ctx, address, access, width, true);
        return place.is_some();
    }
    if let Some(rt) = crate::span::written_to_status(item.instr) {
        return crate::span::may_write_status(ctx, ctx.r_u32(rt));
    }
    !crate::span::never_runs(item.instr)
}

/// Whether a span may try `branch` with its slot. The two complete together or
/// neither starts.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
fn is_plain_pair(
    branch: Instruction,
    slot: &crate::dynamic_store::DecodedDynamicInstr,
    ctx: &RecompContext,
    mem: &Rdram<'_>,
) -> bool {
    // A target that cannot be fetched faults as a word of its own, and no span
    // goes on in wide code.
    if let Instruction::Jr { rs } | Instruction::Jalr { rs, .. } = branch {
        if ctx.r_u32(rs) & 3 != 0 || WidePc::new(ctx.r(rs)).is_some() {
            return false;
        }
    }
    // The slot sees the new link, so no address based on it is known yet.
    let on_link =
        data_access(slot.instr).is_some() && link_register(branch) == Some(encoded_base(slot.word));
    !on_link && !crate::span::never_runs_in_slot(slot.instr) && is_plain(slot, ctx, mem)
}

/// Direct, aligned RAM with no injected port. Uses single-TLS-lookup direct
/// KSEG0/KSEG1 accessors that publish cache costs and observers at the same
/// offset as the general path.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[inline]
fn direct_word(
    execution: &crate::runtime::ExecutionState,
    instr: Instruction,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    elapsed: u32,
) -> bool {
    const STATUS_CU1: u32 = 1 << 29;
    if !ctx.in_kernel_mode() {
        return false;
    }
    match instr {
        Instruction::Lw { rt, base, off } => {
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 3) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            let Some(word) = mem.direct_kseg_load_w_with(execution, ctx, va, pa, elapsed) else {
                return false;
            };
            crate::fetch::histogram(|h| h.loads[2] += 1);
            ctx.set_r32(rt, word);
            true
        }
        Instruction::Lwu { rt, base, off } => {
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 3) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            let Some(word) = mem.direct_kseg_load_w_with(execution, ctx, va, pa, elapsed) else {
                return false;
            };
            crate::fetch::histogram(|h| h.loads[2] += 1);
            ctx.set_r(rt, word as u32 as u64);
            true
        }
        Instruction::Ld { rt, base, off } => {
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 7) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            let Some(dword) = mem.direct_kseg_load_d_with(execution, ctx, va, pa, elapsed) else {
                return false;
            };
            crate::fetch::histogram(|h| h.loads[3] += 1);
            ctx.set_r(rt, dword);
            true
        }
        Instruction::Lbu { rt, base, off } => {
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            let Some(byte) = mem.direct_kseg_load_b_with(execution, ctx, va, pa, elapsed) else {
                return false;
            };
            crate::fetch::histogram(|h| h.loads[0] += 1);
            ctx.set_r(rt, byte as u8 as u64);
            true
        }
        Instruction::Lb { rt, base, off } => {
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            let Some(byte) = mem.direct_kseg_load_b_with(execution, ctx, va, pa, elapsed) else {
                return false;
            };
            crate::fetch::histogram(|h| h.loads[0] += 1);
            ctx.set_r32(rt, byte as i32);
            true
        }
        Instruction::Lhu { rt, base, off } => {
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 1) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            let Some(half) = mem.direct_kseg_load_h_with(execution, ctx, va, pa, elapsed) else {
                return false;
            };
            crate::fetch::histogram(|h| h.loads[1] += 1);
            ctx.set_r(rt, half as u16 as u64);
            true
        }
        Instruction::Lh { rt, base, off } => {
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 1) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            let Some(half) = mem.direct_kseg_load_h_with(execution, ctx, va, pa, elapsed) else {
                return false;
            };
            crate::fetch::histogram(|h| h.loads[1] += 1);
            ctx.set_r32(rt, half as i32);
            true
        }
        Instruction::Lwc1 { ft, base, off } => {
            if ctx.cop0_status & STATUS_CU1 == 0 {
                return false;
            }
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 3) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            let Some(word) = mem.direct_kseg_load_w_with(execution, ctx, va, pa, elapsed) else {
                return false;
            };
            crate::fetch::histogram(|h| h.loads[2] += 1);
            ctx.set_f_bits(ft, word as u32);
            true
        }
        Instruction::Ldc1 { ft, base, off } => {
            if ctx.cop0_status & STATUS_CU1 == 0 {
                return false;
            }
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 7) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            let Some(dword) = mem.direct_kseg_load_d_with(execution, ctx, va, pa, elapsed) else {
                return false;
            };
            crate::fetch::histogram(|h| h.loads[3] += 1);
            ctx.set_d_transfer_bits(ft, dword);
            true
        }
        Instruction::Sw { rt, base, off } => {
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 3) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            if !mem.direct_kseg_store_w_with(execution, ctx, va, pa, ctx.r_u32(rt), elapsed) {
                return false;
            }
            crate::fetch::histogram(|h| h.stores[2] += 1);
            true
        }
        Instruction::Sd { rt, base, off } => {
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 7) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            if !mem.direct_kseg_store_d_with(execution, ctx, va, pa, ctx.r(rt), elapsed) {
                return false;
            }
            crate::fetch::histogram(|h| h.stores[3] += 1);
            true
        }
        Instruction::Sb { rt, base, off } => {
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            if !mem.direct_kseg_store_b_with(execution, ctx, va, pa, ctx.r_u32(rt), elapsed) {
                return false;
            }
            crate::fetch::histogram(|h| h.stores[0] += 1);
            true
        }
        Instruction::Sh { rt, base, off } => {
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 1) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            if !mem.direct_kseg_store_h_with(execution, ctx, va, pa, ctx.r_u32(rt), elapsed) {
                return false;
            }
            crate::fetch::histogram(|h| h.stores[1] += 1);
            true
        }
        Instruction::Swc1 { ft, base, off } => {
            if ctx.cop0_status & STATUS_CU1 == 0 {
                return false;
            }
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 3) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            if !mem.direct_kseg_store_w_with(execution, ctx, va, pa, ctx.f_bits(ft), elapsed) {
                return false;
            }
            crate::fetch::histogram(|h| h.stores[2] += 1);
            true
        }
        Instruction::Sdc1 { ft, base, off } => {
            if ctx.cop0_status & STATUS_CU1 == 0 {
                return false;
            }
            let va = Rdram::eff_addr(ctx.r(base), off);
            let pa = va as u32 & 0x1fff_ffff;
            if (va & 7) != 0
                || va.wrapping_sub(crate::RDRAM_VBASE) >= 0x4000_0000
                || pa >= crate::RDRAM_LEN as u32
            {
                return false;
            }
            if !mem.direct_kseg_store_d_with(
                execution,
                ctx,
                va,
                pa,
                ctx.d_transfer_bits(ft),
                elapsed,
            ) {
                return false;
            }
            crate::fetch::histogram(|h| h.stores[3] += 1);
            true
        }
        Instruction::Mfc0 { rt, cop0d } => {
            execution.set_retired_in_turn(elapsed);
            ctx.set_r32(rt, read_cop0(ctx, cop0d, elapsed) as i32);
            true
        }
        Instruction::Mtc0 { rt, cop0d } => {
            execution.set_retired_in_turn(elapsed);
            ctx.write_cop0_64_interior(cop0d, ctx.r(rt), elapsed);
            true
        }
        // 64-bit non-trapping ALU/shift/mult/div: safe only in kernel mode
        // (guaranteed by `in_kernel_mode()` above, which implies
        // `!ctx.reserves_64_bit_operations()`). User/supervisor modes fall
        // through to `Interp::straight` for `ReservedInstruction` checks.
        Instruction::Daddiu { rt, rs, imm } => {
            ctx.set_r(rt, ctx.r_u64(rs).wrapping_add(imm as i64 as u64));
            true
        }
        Instruction::Daddu { rd, rs, rt } => {
            ctx.set_r(rd, ctx.r_u64(rs).wrapping_add(ctx.r_u64(rt)));
            true
        }
        Instruction::Dsubu { rd, rs, rt } => {
            ctx.set_r(rd, ctx.r_u64(rs).wrapping_sub(ctx.r_u64(rt)));
            true
        }
        Instruction::Dsll { rd, rt, sa } => {
            ctx.set_r(rd, ctx.r_u64(rt) << sa);
            true
        }
        Instruction::Dsrl { rd, rt, sa } => {
            ctx.set_r(rd, ctx.r_u64(rt) >> sa);
            true
        }
        Instruction::Dsra { rd, rt, sa } => {
            ctx.set_r(rd, (ctx.r_s64(rt) >> sa) as u64);
            true
        }
        Instruction::Dsll32 { rd, rt, sa } => {
            ctx.set_r(rd, ctx.r_u64(rt) << (sa as u32 + 32));
            true
        }
        Instruction::Dsrl32 { rd, rt, sa } => {
            ctx.set_r(rd, ctx.r_u64(rt) >> (sa as u32 + 32));
            true
        }
        Instruction::Dsra32 { rd, rt, sa } => {
            ctx.set_r(rd, (ctx.r_s64(rt) >> (sa as u32 + 32)) as u64);
            true
        }
        Instruction::Dsllv { rd, rt, rs } => {
            ctx.set_r(rd, ctx.r_u64(rt) << (ctx.r_u64(rs) & 63));
            true
        }
        Instruction::Dsrlv { rd, rt, rs } => {
            ctx.set_r(rd, ctx.r_u64(rt) >> (ctx.r_u64(rs) & 63));
            true
        }
        Instruction::Dsrav { rd, rt, rs } => {
            ctx.set_r(rd, (ctx.r_s64(rt) >> (ctx.r_u64(rs) & 63)) as u64);
            true
        }
        Instruction::Dmult { rs, rt } => {
            let p = (ctx.r_s64(rs) as i128) * (ctx.r_s64(rt) as i128);
            ctx.lo = p as u64;
            ctx.hi = (p >> 64) as u64;
            true
        }
        Instruction::Dmultu { rs, rt } => {
            let p = (ctx.r_u64(rs) as u128) * (ctx.r_u64(rt) as u128);
            ctx.lo = p as u64;
            ctx.hi = (p >> 64) as u64;
            true
        }
        Instruction::Ddiv { rs, rt } => {
            ctx.div_s64(ctx.r_s64(rs), ctx.r_s64(rt));
            true
        }
        Instruction::Ddivu { rs, rt } => {
            ctx.div_u64(ctx.r_u64(rs), ctx.r_u64(rt));
            true
        }
        _ => false,
    }
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[inline(always)]
fn exec_fast_delay(
    execution: &crate::runtime::ExecutionState,
    delay: &crate::dynamic_store::DecodedDynamicInstr,
    injected_port: bool,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    slot_offset: u32,
) -> bool {
    if delay.register_only {
        execution.set_retired_in_turn(slot_offset);
        exec_register_only(delay.instr, ctx);
        true
    } else if !injected_port
        && !matches!(
            delay.instr,
            Instruction::Mfc0 { .. } | Instruction::Mtc0 { .. }
        )
    {
        // `Mfc0`/`Mtc0` in a delay slot must stay on `interp.control_transfer`
        // so `advance_cop0_random(1)` runs between the branch and delay slot
        // (observable by `mfc0 $rt, Random` and `mtc0 $rt, Wired`).
        direct_word(execution, delay.instr, ctx, mem, slot_offset)
    } else {
        false
    }
}

/// Compact 16-byte register-passed outcome of one pre-decoded dynamic basic
/// block. Avoids constructing and unpacking a 112-byte `Result<BlockRun,
/// UnsupportedOp>` on the stack for the common `ResolveTransfer` /
/// `ResolveCall` exits.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
pub(crate) enum DirectChainStep {
    ResolveTransfer {
        target_pc: u32,
        retired: u32,
    },
    ResolveCall {
        target_pc: u32,
        fallthrough: u32,
        retired: u32,
    },
    Other(Box<BlockRun>),
    Unsupported(Box<UnsupportedOp>),
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
const _: () = assert!(core::mem::size_of::<DirectChainStep>() <= 16);

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
impl DirectChainStep {
    #[cold]
    #[inline(never)]
    fn box_other(run: BlockRun) -> Self {
        Self::Other(Box::new(run))
    }

    #[cold]
    #[inline(never)]
    fn box_unsupported(op: UnsupportedOp) -> Self {
        Self::Unsupported(Box::new(op))
    }

    #[inline(always)]
    fn from_block_run(bank: BankId, run: BlockRun) -> Self {
        match run.exit {
            BlockExit::ResolveTransfer {
                source_bank,
                target_pc,
            } if source_bank == bank => Self::ResolveTransfer {
                target_pc: target_pc.get(),
                retired: run.instructions,
            },
            BlockExit::ResolveCall {
                source_bank,
                target_pc,
                resume,
            } if source_bank == bank && resume.bank == bank => Self::ResolveCall {
                target_pc: target_pc.get(),
                fallthrough: resume.pc.get(),
                retired: run.instructions,
            },
            _ => Self::box_other(run),
        }
    }

    #[inline]
    pub(crate) fn into_result(self, bank: BankId) -> Result<BlockRun, UnsupportedOp> {
        match self {
            Self::ResolveTransfer { target_pc, retired } => Ok(BlockRun::new(
                BlockExit::ResolveTransfer {
                    source_bank: bank,
                    target_pc: GuestPc::new(target_pc),
                },
                retired,
            )),
            Self::ResolveCall {
                target_pc,
                fallthrough,
                retired,
            } => Ok(BlockRun::new(
                BlockExit::ResolveCall {
                    source_bank: bank,
                    target_pc: GuestPc::new(target_pc),
                    resume: ExecutionKey::new(bank, GuestPc::new(fallthrough)),
                },
                retired,
            )),
            Self::Other(run) => Ok(*run),
            Self::Unsupported(op) => Err(*op),
        }
    }
}

/// Execute one pre-decoded dynamic basic block (straight-line instructions plus
/// an optional terminating branch+delay-slot pair) directly from flat slab
/// storage, with zero heap allocation and full SMC/budget/fault parity with
/// single-unit stepping.
#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[inline]
pub(crate) fn run_predecoded_basic_block_with_memory_port<const ISSUE: bool>(
    block: &crate::dynamic_store::DynamicBasicBlockRef<'_>,
    entry: GuestPc,
    prefix: &mut IssuePrefix<'_>,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    port: &mut MemoryPort<'_>,
) -> Result<BlockRun, UnsupportedOp> {
    let exec_ref = block.as_exec_ref();
    crate::runtime::with_execution(|execution| {
        run_predecoded_basic_block_with_execution::<ISSUE>(
            execution, &exec_ref, entry, prefix, budget, ctx, mem, port,
        )
    })
    .into_result(block.bank)
}

#[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_predecoded_basic_block_with_execution<const ISSUE: bool>(
    execution: &crate::runtime::ExecutionState,
    block: &crate::dynamic_store::DynamicExecBlockRef<'_>,
    entry: GuestPc,
    prefix: &mut IssuePrefix<'_>,
    budget: InstructionBudget,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    port: &mut MemoryPort<'_>,
) -> DirectChainStep {
    let bank = block.bank;
    let instrs = block.instrs;
    let terminator = block.terminator;
    let mut timing = ISSUE.then_some(prefix);
    if !entry.is_instruction_aligned() {
        return DirectChainStep::box_other(BlockRun::new(
            BlockExit::Fault(CpuFault {
                at: ExecutionKey::new(bank, entry),
                kind: CpuFaultKind::UnalignedPc,
            }),
            0,
        ));
    }
    struct DynamicBlockInstructionSource;
    impl InstructionSource for DynamicBlockInstructionSource {
        fn resolve(&self, key: ExecutionKey) -> Result<u32, CpuFault> {
            Err(CpuFault {
                at: key,
                kind: CpuFaultKind::UnmappedPc {
                    bank_start: key.pc.get(),
                    bank_end: key.pc.get(),
                },
            })
        }
    }
    let instructions = DynamicBlockInstructionSource;
    let interp = Interp {
        instructions: &instructions,
        bank,
        turn: (!ISSUE).then(|| block.turn(entry)),
    };
    let straight_count = match terminator {
        crate::dynamic_store::BlockTerminatorKind::StraightOnly => instrs.len(),
        crate::dynamic_store::BlockTerminatorKind::BranchWithDelaySlot => {
            assert!(
                instrs.len() >= 2,
                "BranchWithDelaySlot dynamic block must contain at least 2 instructions"
            );
            instrs.len() - 2
        }
    };

    let mut fetch = crate::cpi::FetchUnit::default();
    let offset = |clock: &IssuePrefix<'_>, retired: u32, i: usize| {
        let prior = clock.static_stalls[i] - crate::cpi::own_stall(instrs[i].word);
        retired + clock.extra + prior
    };
    let mut pc = entry.get();
    let mut retired: u32 = 0;
    let span = timing.as_deref().is_some_and(|clock| clock.span);
    let stop_before = |pc, retired| {
        DirectChainStep::box_other(BlockRun::new(
            BlockExit::Checkpoint(interp.key(pc)),
            retired,
        ))
    };

    let mut pending_random: u32 = 0;
    for i in 0..straight_count {
        if retired >= budget.get() {
            if pending_random != 0 {
                ctx.advance_cop0_random(pending_random);
                execution.set_retired_in_turn(retired);
            }
            return stop_before(pc, retired);
        }
        let item = &instrs[i];
        if span && !is_plain(item, ctx, mem) {
            if pending_random != 0 {
                ctx.advance_cop0_random(pending_random);
                execution.set_retired_in_turn(retired);
            }
            return stop_before(pc, retired);
        }
        if let Some(clock) = timing.as_deref_mut() {
            fetch.begin(&mut clock.extra, pc, item.pa.get());
        }
        if item.register_only {
            exec_register_only(item.instr, ctx);
            retired += 1;
            pc = pc.wrapping_add(4);
            if !ISSUE && !execution.post_instruction_boundaries_pending() {
                pending_random += 1;
                continue;
            }
            ctx.advance_cop0_random(pending_random + 1);
            pending_random = 0;
            // A request that predates the block is still owed here.
            if execution.retire_straight_instruction(retired) {
                continue;
            }
            // This instruction stores nothing: a held store is an older one.
            if let Some(run) = serve_block_boundary_with(
                execution,
                &interp,
                pc,
                retired,
                i + 1 < instrs.len(),
                || crate::StoreSite::Unattributed,
            ) {
                return DirectChainStep::box_other(run);
            }
            continue;
        }
        if pending_random != 0 {
            ctx.advance_cop0_random(pending_random);
            pending_random = 0;
            execution.set_retired_in_turn(retired);
        }
        let writes = crate::runtime::GuestWriteMark::capture_with(execution);
        let before = span.then(|| ctx.before_attempt(0));
        let elapsed = timing
            .as_deref()
            .map_or(retired, |clock| offset(clock, retired, i));
        let step = if !ISSUE
            && !port.injected
            && direct_word(execution, item.instr, ctx, mem, elapsed)
        {
            ctx.advance_cop0_random(1);
            Ok(Step::Fallthrough {
                next: pc.wrapping_add(4),
                retired: 1,
            })
        } else {
            interp.straight(
                FaultSite::straight(pc),
                item.word,
                item.instr,
                ctx,
                mem,
                port,
                elapsed,
            )
        };
        match step {
            Ok(Step::Fallthrough {
                next,
                retired: step_retired,
            }) => {
                retired = retired.saturating_add(step_retired);
                pc = next;
                if let Some(run) = serve_block_boundary_with(
                    execution,
                    &interp,
                    pc,
                    retired,
                    i + 1 < instrs.len(),
                    || crate::execution::retired_before(GuestPc::new(pc)),
                ) {
                    return DirectChainStep::box_other(run);
                }
                // SMC guard: a device callback can also replace code during a load.
                // Revalidate the ENTIRE remaining suffix of this block (including
                // PC+8 and any trailing delay slot) against live RDRAM before
                // continuing.
                if i + 1 < instrs.len()
                    && crate::runtime::GuestWriteMark::capture_with(execution) != writes
                {
                    let suffix_intact = instrs[i + 1..]
                        .iter()
                        .all(|rem| mem.try_load_physical_w(rem.pa.get()) == Some(rem.word));
                    if !suffix_intact {
                        return DirectChainStep::ResolveTransfer {
                            target_pc: pc,
                            retired,
                        };
                    }
                }
            }
            Ok(Step::Exit {
                exit,
                retired: step_retired,
            }) => {
                return DirectChainStep::from_block_run(
                    bank,
                    BlockRun::new(
                        crate::execution::finalize_executable_write_exit(bank, exit),
                        retired.saturating_add(step_retired),
                    ),
                );
            }
            Err(_) if span => {
                if let (Some(clock), Some(before)) = (timing, before) {
                    clock.extra = fetch.rollback();
                    ctx.undo_attempt(before);
                }
                return stop_before(pc, retired);
            }
            Err(StepFault::Cpu { fault, attempted }) => {
                if let Some(clock) = timing.filter(|_| attempted == 0) {
                    clock.extra = fetch.rollback();
                }
                report_memory_fault(ctx, fault, item.instr, None);
                return DirectChainStep::box_other(BlockRun::new(
                    BlockExit::Fault(fault),
                    retired.saturating_add(attempted),
                ));
            }
            Err(StepFault::Unsupported(op)) => {
                if let Some(clock) = timing {
                    clock.extra = fetch.rollback();
                }
                return if retired > 0 {
                    DirectChainStep::box_other(BlockRun::new(
                        BlockExit::Fault(op.into_cpu_fault()),
                        retired,
                    ))
                } else {
                    DirectChainStep::box_unsupported(op)
                };
            }
        }
    }

    if pending_random != 0 {
        ctx.advance_cop0_random(pending_random);
        execution.set_retired_in_turn(retired);
    }

    if terminator == crate::dynamic_store::BlockTerminatorKind::BranchWithDelaySlot {
        if !budget.can_fit(retired, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS) {
            return stop_before(pc, retired);
        }
        let branch = instrs[straight_count];
        let delay = instrs[straight_count + 1];
        if span && !is_plain_pair(branch.instr, &delay, ctx, mem) {
            return stop_before(pc, retired);
        }
        let before = span.then(|| ctx.before_attempt(link_register(branch.instr).unwrap_or(0)));
        let delay_pc = pc.wrapping_add(4);
        let attempt_runtime_fetch = retired.saturating_add(2) < budget.get();
        // Resolve a likely condition before a link write or the slot can
        // overwrite either operand. The target can equal the fallthrough.
        let slot_offset = if let Some(clock) = timing.as_deref_mut() {
            fetch.begin(&mut clock.extra, pc, branch.pa.get());
            if unusable_coprocessor(branch.instr, ctx).is_none() {
                fetch.slot(&mut clock.extra, delay_pc, delay.pa.get());
            }
            offset(clock, retired + 1, straight_count + 1)
        } else {
            retired
        };
        let annulled = timing.is_some()
            && branch.instr.is_branch_likely()
            && branch_condition(&branch.instr, ctx) == Some(false);
        // Fast path for common non-trapping control transfers with register-only
        // or direct-RDRAM delay slots on the block clock. Resolves conditions
        // and targets BEFORE the slot mutates operands, keeping self-pause and
        // prohibited delay slots on the general path.
        if !ISSUE && !delay.instr.is_prohibited_in_delay_slot() {
            #[derive(Clone, Copy)]
            enum FastExit {
                Transfer(u32),
                Call { target: u32, fallthrough: u32 },
            }
            const STATUS_CU1: u32 = 1 << 29;
            let fallthrough = delay_pc.wrapping_add(4);
            let injected = port.injected;
            let fast_exit: Option<FastExit> = match branch.instr {
                Instruction::Beq { .. }
                | Instruction::Bne { .. }
                | Instruction::Blez { .. }
                | Instruction::Bgtz { .. }
                | Instruction::Bltz { .. }
                | Instruction::Bgez { .. }
                    if !crate::idle_spin::is_self_pause(&branch.instr, pc) =>
                {
                    let taken = branch_condition(&branch.instr, ctx).expect("integer condition");
                    let target = if taken {
                        branch_target(&branch.instr, pc).expect("relative target")
                    } else {
                        fallthrough
                    };
                    exec_fast_delay(execution, &delay, injected, ctx, mem, slot_offset)
                        .then_some(FastExit::Transfer(target))
                }
                Instruction::Beql { .. }
                | Instruction::Bnel { .. }
                | Instruction::Blezl { .. }
                | Instruction::Bgtzl { .. }
                | Instruction::Bltzl { .. }
                | Instruction::Bgezl { .. }
                    if !crate::idle_spin::is_self_pause(&branch.instr, pc) =>
                {
                    let taken = branch_condition(&branch.instr, ctx).expect("likely condition");
                    if !taken {
                        Some(FastExit::Transfer(fallthrough))
                    } else {
                        let target = branch_target(&branch.instr, pc).expect("relative target");
                        exec_fast_delay(execution, &delay, injected, ctx, mem, slot_offset)
                            .then_some(FastExit::Transfer(target))
                    }
                }
                Instruction::Bc1t { .. } | Instruction::Bc1f { .. }
                    if ctx.cop0_status & STATUS_CU1 != 0
                        && !crate::idle_spin::is_self_pause(&branch.instr, pc) =>
                {
                    let taken = branch_condition(&branch.instr, ctx).expect("fpu condition");
                    let target = if taken {
                        branch_target(&branch.instr, pc).expect("relative target")
                    } else {
                        fallthrough
                    };
                    exec_fast_delay(execution, &delay, injected, ctx, mem, slot_offset)
                        .then_some(FastExit::Transfer(target))
                }
                Instruction::Bc1tl { .. } | Instruction::Bc1fl { .. }
                    if ctx.cop0_status & STATUS_CU1 != 0
                        && !crate::idle_spin::is_self_pause(&branch.instr, pc) =>
                {
                    let taken = branch_condition(&branch.instr, ctx).expect("fpu condition");
                    if !taken {
                        Some(FastExit::Transfer(fallthrough))
                    } else {
                        let target = branch_target(&branch.instr, pc).expect("relative target");
                        exec_fast_delay(execution, &delay, injected, ctx, mem, slot_offset)
                            .then_some(FastExit::Transfer(target))
                    }
                }
                Instruction::J { target }
                    if !crate::idle_spin::is_self_pause(&branch.instr, pc) =>
                {
                    let dest = (delay_pc & 0xF000_0000) | (target << 2);
                    exec_fast_delay(execution, &delay, injected, ctx, mem, slot_offset)
                        .then_some(FastExit::Transfer(dest))
                }
                Instruction::Jal { target } => {
                    let dest = (delay_pc & 0xF000_0000) | (target << 2);
                    let old_ra = ctx.r(31);
                    ctx.set_r32(31, fallthrough as i32);
                    if exec_fast_delay(execution, &delay, injected, ctx, mem, slot_offset) {
                        Some(FastExit::Call {
                            target: dest,
                            fallthrough,
                        })
                    } else {
                        ctx.set_r(31, old_ra);
                        None
                    }
                }
                Instruction::Jr { rs } => {
                    let dest = ctx.r_u32(rs);
                    if WidePc::new(ctx.r(rs)).is_none()
                        && (dest & 3) == 0
                        && !ctx.is_thread_return(dest)
                        && exec_fast_delay(execution, &delay, injected, ctx, mem, slot_offset)
                    {
                        ctx.record_indirect_transfer(bank.get(), pc, rs, dest, None);
                        Some(FastExit::Transfer(dest))
                    } else {
                        None
                    }
                }
                Instruction::Jalr { rd, rs } => {
                    let dest = ctx.r_u32(rs);
                    if WidePc::new(ctx.r(rs)).is_none() && (dest & 3) == 0 {
                        let old_rd = ctx.r(rd);
                        ctx.set_r32(rd, fallthrough as i32);
                        if exec_fast_delay(execution, &delay, injected, ctx, mem, slot_offset) {
                            ctx.record_indirect_transfer(
                                bank.get(),
                                pc,
                                rs,
                                dest,
                                Some(fallthrough),
                            );
                            Some(FastExit::Call {
                                target: dest,
                                fallthrough,
                            })
                        } else {
                            ctx.set_r(rd, old_rd);
                            None
                        }
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(exit) = fast_exit {
                ctx.advance_cop0_random(2);
                let total_retired = retired + 2;
                if !execution.block_exit_request_pending() {
                    return match exit {
                        FastExit::Transfer(target_pc) => DirectChainStep::ResolveTransfer {
                            target_pc,
                            retired: total_retired,
                        },
                        FastExit::Call {
                            target,
                            fallthrough,
                        } => DirectChainStep::ResolveCall {
                            target_pc: target,
                            fallthrough,
                            retired: total_retired,
                        },
                    };
                }
                let block_exit = match exit {
                    FastExit::Transfer(target_pc) => BlockExit::ResolveTransfer {
                        source_bank: bank,
                        target_pc: GuestPc::new(target_pc),
                    },
                    FastExit::Call {
                        target,
                        fallthrough,
                    } => BlockExit::ResolveCall {
                        source_bank: bank,
                        target_pc: GuestPc::new(target),
                        resume: ExecutionKey::new(bank, GuestPc::new(fallthrough)),
                    },
                };
                return DirectChainStep::from_block_run(
                    bank,
                    BlockRun::new(
                        crate::execution::finalize_executable_write_exit_after(
                            bank,
                            block_exit,
                            || crate::StoreSite::Exact(GuestPc::new(delay_pc)),
                        ),
                        total_retired,
                    ),
                );
            }
        }
        return match interp.control_transfer(
            pc,
            branch.instr,
            delay_pc,
            delay.word,
            delay.instr,
            attempt_runtime_fetch,
            ctx,
            mem,
            port,
            slot_offset,
        ) {
            Ok(Step::Exit {
                exit,
                retired: step_retired,
            }) => {
                if let Some(clock) = timing {
                    if annulled {
                        clock.static_stalls = &clock.static_stalls[..straight_count + 1];
                    }
                    crate::cpi::retire_transfer(if annulled { branch.word } else { delay.word });
                }
                DirectChainStep::from_block_run(
                    bank,
                    BlockRun::new(
                        crate::execution::finalize_executable_write_exit_after(
                            bank,
                            exit,
                            || crate::StoreSite::Exact(GuestPc::new(delay_pc)),
                        ),
                        retired.saturating_add(step_retired),
                    ),
                )
            }
            Ok(Step::Fallthrough { .. }) => {
                unreachable!("a control transfer never falls through")
            }
            Err(_) if span => {
                if let (Some(clock), Some(before)) = (timing, before) {
                    clock.extra = fetch.rollback();
                    ctx.undo_attempt(before);
                }
                stop_before(pc, retired)
            }
            Err(StepFault::Cpu { fault, attempted }) => {
                if let Some(clock) = timing.filter(|_| attempted == 0) {
                    clock.extra = fetch.rollback();
                }
                report_memory_fault(ctx, fault, delay.instr, Some(pc));
                DirectChainStep::box_other(BlockRun::new(
                    crate::execution::finalize_executable_write_exit(
                        bank,
                        BlockExit::Fault(fault),
                    ),
                    retired.saturating_add(attempted),
                ))
            }
            Err(StepFault::Unsupported(op)) => {
                if let Some(clock) = timing {
                    clock.extra = fetch.rollback();
                }
                if retired > 0 {
                    DirectChainStep::box_other(BlockRun::new(
                        BlockExit::Fault(op.into_cpu_fault()),
                        retired,
                    ))
                } else {
                    DirectChainStep::box_unsupported(op)
                }
            }
        };
    }

    DirectChainStep::ResolveTransfer {
        target_pc: pc,
        retired,
    }
}

/// Serve a boundary request after one straight instruction of a block retired,
/// or `None` to run on to `pc`.
#[inline(always)]
fn serve_block_boundary_with(
    execution: &crate::runtime::ExecutionState,
    interp: &Interp<'_>,
    pc: u32,
    retired: u32,
    more_in_block: bool,
    site: impl FnOnce() -> crate::StoreSite,
) -> Option<BlockRun> {
    if !execution.post_instruction_boundaries_pending() {
        return None;
    }
    serve_pending_block_boundary(interp, pc, retired, more_in_block, site())
}

/// Out of line: inlined at each call, it costs the block loop registers.
#[cold]
#[inline(never)]
fn serve_pending_block_boundary(
    interp: &Interp<'_>,
    pc: u32,
    retired: u32,
    more_in_block: bool,
    site: crate::StoreSite,
) -> Option<BlockRun> {
    let pending = crate::runtime::take_post_instruction_boundaries_after(|| site);
    if pending.executable_write() {
        pending.interrupt_window_only().restore();
        return Some(BlockRun::new(
            BlockExit::ExecutableWrite {
                source_bank: interp.bank,
                resume: interp.key(pc),
            },
            retired,
        ));
    }
    if pending.interrupt_window() && more_in_block {
        return Some(BlockRun::new(BlockExit::Checkpoint(interp.key(pc)), retired));
    }
    // Past the block's last word the continuation is unproven; the dispatcher
    // serves the request once it has resolved it.
    pending.interrupt_window_only().restore();
    None
}

/// The interpreter bound to one immutable instruction source.
#[derive(Clone, Copy)]
struct Interp<'a> {
    instructions: &'a dyn InstructionSource,
    bank: BankId,
    /// The turn these words are part of, if its lines are fetched when it ends.
    turn: Option<TurnStart<'a>>,
}

#[cold]
pub(crate) fn report_memory_fault(
    ctx: &RecompContext,
    fault: CpuFault,
    instr: Instruction,
    branch: Option<u32>,
) {
    use std::io::Write;

    let CpuFaultKind::MemoryFault { addr } = fault.kind else {
        return;
    };
    let Some((access, width)) = data_access(instr) else {
        let _ = writeln!(
            std::io::stderr(),
            "MemoryFault {} access=unknown addr={addr:#018X}",
            fault.at
        );
        return;
    };
    // The fault still owns this CP0 state. Inspect its route without replaying
    // the access or reading guest code after the runner reconciles writes.
    let (mapping, physical) = match ctx.translate_data_address(addr, access) {
        Ok(TranslatedDataAddress::Direct(va)) => ("direct", va as u32 & 0x1fff_ffff),
        Ok(TranslatedDataAddress::DirectPhysical(pa)) => ("direct-physical", pa),
        Ok(TranslatedDataAddress::Mapped(pa)) => ("tlb", pa),
        Err(_) => {
            let _ = writeln!(
                std::io::stderr(),
                "MemoryFault {} mapping=unknown addr={addr:#018X}",
                fault.at
            );
            return;
        }
    };
    let epc = branch.unwrap_or(fault.at.pc.get());
    let _ = writeln!(
        std::io::stderr(),
        "MemoryFault {} access={access:?} width_bytes={width} addr={addr:#018X} mapping={mapping} physical={physical:#010X} backing=unbacked epc={epc:#010X} bd={}",
        fault.at, branch.is_some(),
    );
}

/// The address of a load or store.
fn encoded_address(word: u32, ctx: &RecompContext) -> u64 {
    Rdram::eff_addr(ctx.r(encoded_base(word)), word as u16 as i16)
}

/// Whether the word raises its exception in the EX stage, ahead of the
/// load-use and multicycle stalls (UM 4.7.7).
pub(crate) fn raises_before_stalls(instr: Instruction, ctx: &RecompContext) -> bool {
    use Instruction::*;
    matches!(
        instr,
        Syscall { .. } | Break { .. } | Unknown { .. } | Cop2Op { .. }
    ) || unusable_coprocessor(instr, ctx).is_some()
        || instr.is_64_bit_operation() && ctx.reserves_64_bit_operations()
}

/// Whether the word would raise an exception of its own now, on the issue clock.
/// Changes nothing.
pub(crate) fn raises(word: u32, ctx: &RecompContext, mem: &mut Rdram<'_>) -> bool {
    use Instruction::*;
    let instr = decode(word);
    if raises_before_stalls(instr, ctx) {
        return true;
    }
    if let Some((taken, ..)) = classify_trap(instr, ctx) {
        return taken;
    }
    if let Some((access, width)) = data_access(instr) {
        let addr = encoded_address(word, ctx);
        return (!takes_any_alignment(instr) && addr & (width - 1) != 0)
            || ctx
                .translate_data_address(addr, access)
                .is_err_and(DataAccessError::is_architectural_exception);
    }
    if let Cache { base, off, .. } = instr {
        return crate::cpi::cache_operand(ctx, Rdram::eff_addr(ctx.r(base), off)).is_err();
    }
    let by_its_result = matches!(
        instr,
        Add { .. } | Addi { .. } | Sub { .. } | Dadd { .. } | Daddi { .. } | Dsub { .. }
    ) || (instr.requires_cop1() && !instr.has_delay_slot());
    if !by_its_result {
        return false;
    }
    // Only registers can change, and those are a copy.
    let site = FaultSite::straight(0);
    let run = execute_word_at(BankId::new(0), site, word, 0, &mut ctx.clone(), mem);
    matches!(run, Err(StepFault::Cpu { .. }))
}

impl Interp<'_> {
    #[cfg(any(test, feature = "dev-interpreter"))]
    fn run(
        &self,
        entry: ExecutionKey,
        budget: InstructionBudget,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        port: &mut MemoryPort<'_>,
    ) -> Result<BlockRun, UnsupportedOp> {
        // Bank/alignment admission mirrors the AOT runner prologue exactly: an
        // unknown bank or unaligned entry PC faults with zero instructions.
        if entry.bank != self.bank {
            return Ok(BlockRun::new(
                BlockExit::Fault(CpuFault {
                    at: entry,
                    kind: CpuFaultKind::UnknownBank,
                }),
                0,
            ));
        }
        if !entry.pc.is_instruction_aligned() {
            return Ok(BlockRun::new(
                BlockExit::Fault(CpuFault {
                    at: entry,
                    kind: CpuFaultKind::UnalignedPc,
                }),
                0,
            ));
        }

        let mut pc = entry.pc.get();
        let mut executed = 0u32;

        loop {
            let word = match self.resolve(pc) {
                Ok(word) => word,
                Err(fault) => {
                    return Ok(BlockRun::new(BlockExit::Fault(fault), executed));
                }
            };
            let instr = decode(word);

            if instr.has_delay_slot() {
                // A control transfer and its delay slot are one indivisible
                // dispatch unit. Charge/checkpoint identically to the AOT runner:
                // if the pair would not fit, checkpoint at the transfer's own PC
                // with no work from the pair committed.
                if !budget.can_fit(executed, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS) {
                    return Ok(BlockRun::new(BlockExit::Checkpoint(self.key(pc)), executed));
                }
                // The delay slot must be admitted; the AOT emitter panics at
                // build time when a bank ends inside a delay slot, so a decoded
                // bank never reaches the interpreter with a missing slot. Read it
                // through the same catalog resolution so a delay slot in a hole
                // faults typed rather than reading out of the bank.
                let delay_pc = pc.wrapping_add(4);
                let (delay_word, delay) = match self.resolve(delay_pc) {
                    Ok(dword) => (dword, decode(dword)),
                    Err(fault) => {
                        // The transfer/delay pair is indivisible: a missing delay
                        // slot annuls the branch; nothing in this pair retires.
                        return Ok(BlockRun::new(BlockExit::Fault(fault), executed));
                    }
                };

                let attempt_runtime_fetch = executed + 2 < budget.get();
                match self.control_transfer(
                    pc,
                    instr,
                    delay_pc,
                    delay_word,
                    delay,
                    attempt_runtime_fetch,
                    ctx,
                    mem,
                    port,
                    executed,
                ) {
                    Ok(Step::Exit { exit, retired }) => {
                        let executed = executed + retired;
                        return Ok(BlockRun::new(
                            crate::execution::finalize_executable_write_exit_after(
                                self.bank,
                                exit,
                                || crate::StoreSite::Exact(GuestPc::new(delay_pc)),
                            ),
                            executed,
                        ));
                    }
                    Ok(Step::Fallthrough { .. }) => {
                        unreachable!("a control transfer never falls through")
                    }
                    Err(StepFault::Cpu { fault, attempted }) => {
                        report_memory_fault(ctx, fault, delay, Some(pc));
                        // Delay-slot fault annuls the branch: neither the branch
                        // nor the slot retire, matching MemFault::Fault's
                        // `(executed - 2)` accounting in the AOT lane.
                        return Ok(BlockRun::new(
                            crate::execution::finalize_executable_write_exit(
                                self.bank,
                                BlockExit::Fault(fault),
                            ),
                            executed + attempted,
                        ));
                    }
                    Err(StepFault::Unsupported(op)) => return Err(op),
                }
            }

            // Ordinary straight-line instruction.
            match self.straight(
                FaultSite {
                    pc,
                    epc: pc,
                    branch_delay: false,
                },
                word,
                instr,
                ctx,
                mem,
                port,
                executed,
            ) {
                Ok(Step::Fallthrough { next, retired }) => {
                    executed += retired;
                    let pending = crate::runtime::take_post_instruction_boundaries_after(
                        || crate::execution::retired_before(GuestPc::new(next)),
                    );
                    if pending.executable_write() {
                        pending.interrupt_window_only().restore();
                        return Ok(BlockRun::new(
                            BlockExit::ExecutableWrite {
                                source_bank: self.bank,
                                resume: self.key(next),
                            },
                            executed,
                        ));
                    }
                    if self.contains(next) {
                        if pending.interrupt_window() || executed >= budget.get() {
                            return Ok(BlockRun::new(
                                BlockExit::Checkpoint(self.key(next)),
                                executed,
                            ));
                        }
                        pc = next;
                    } else {
                        // Fell out of the admitted interval: hand the virtual PC
                        // to the active mapping layer (never guess a bank). The
                        // dispatcher serves any interrupt window after resolving.
                        pending.restore();
                        return Ok(BlockRun::new(
                            BlockExit::ResolveTransfer {
                                source_bank: self.bank,
                                target_pc: GuestPc::new(next),
                            },
                            executed,
                        ));
                    }
                }
                Ok(Step::Exit { exit, retired }) => {
                    executed += retired;
                    return Ok(BlockRun::new(
                        crate::execution::finalize_executable_write_exit(self.bank, exit),
                        executed,
                    ));
                }
                Err(StepFault::Cpu { fault, attempted }) => {
                    report_memory_fault(ctx, fault, instr, None);
                    return Ok(BlockRun::new(BlockExit::Fault(fault), executed + attempted));
                }
                Err(StepFault::Unsupported(op)) => return Err(op),
            }
        }
    }

    /// Resolve an aligned in-bank PC to its instruction word, or the typed
    /// fault the AOT runner's `_ =>` arm would raise (an unmapped hole).
    #[cfg(any(test, feature = "dev-interpreter"))]
    fn resolve(&self, pc: u32) -> Result<u32, CpuFault> {
        self.instructions.resolve(self.key(pc))
    }

    fn key(&self, pc: u32) -> ExecutionKey {
        ExecutionKey::new(self.bank, GuestPc::new(pc))
    }

    /// Whether `target` lands inside this bank's admitted (executable) words.
    /// A bounding-range hole is NOT admitted, mirroring the sparse AOT domain.
    fn contains(&self, target: u32) -> bool {
        self.instructions.resolve(self.key(target)).is_ok()
    }

    /// A statically-known in-bank target is a proven [`BlockExit::Transfer`];
    /// anything else hands the virtual PC to the mapping layer as a
    /// [`BlockExit::ResolveTransfer`]. Never guesses a bank from geometry.
    fn proven_or_resolved(&self, target: u32) -> BlockExit {
        if self.contains(target) {
            BlockExit::Transfer(self.key(target))
        } else {
            BlockExit::ResolveTransfer {
                source_bank: self.bank,
                target_pc: GuestPc::new(target),
            }
        }
    }

    /// Calls always cross the resolver boundary, even when the guest target is
    /// already admitted by this instruction source. The resolver owns the
    /// host-function precedence decision; treating an in-bank call as an
    /// ordinary transfer would let overlapping guest code bypass that policy.
    fn resolved_call(&self, target: u32, resume: u32) -> BlockExit {
        BlockExit::ResolveCall {
            source_bank: self.bank,
            target_pc: GuestPc::new(target),
            resume: self.key(resume),
        }
    }

    /// The runtime (`jr`/`jalr`) transfer resolution. An unaligned computed
    /// target is a separate instruction-fetch attempt after the branch/delay
    /// pair: it checkpoints when the pair exhausts the budget, otherwise it
    /// contributes one retired unit and raises AdEL. An aligned in-bank target
    /// is a proven transfer; any other aligned target is resolved by the owner.
    fn runtime_transfer(
        &self,
        target: u32,
        attempt_fetch: bool,
        resume: Option<u32>,
    ) -> (BlockExit, u32) {
        if target & 3 != 0 {
            let at = self.key(target);
            return if attempt_fetch {
                (BlockExit::Fault(CpuFault::instruction_address_error(at)), 1)
            } else {
                (BlockExit::Checkpoint(at), 0)
            };
        }
        (
            resume.map_or_else(
                || self.proven_or_resolved(target),
                |resume| self.resolved_call(target, resume),
            ),
            0,
        )
    }

    fn wide_transfer(&self, target: WidePc, ctx: &mut RecompContext) -> Step {
        ctx.wide_pc = Some(target);
        Step::Exit {
            exit: BlockExit::WideTransfer {
                source_bank: self.bank,
            },
            retired: 2,
        }
    }

    /// Execute a control-transfer instruction and its delay slot, producing the
    /// typed [`BlockExit`]. `retired` is 2 on a committed branch/delay pair; a
    /// delay-slot [`CpuFault`] surfaces as `Err(StepFault::Cpu)` and the caller
    /// charges 0 (the branch is annulled).
    ///
    /// Under the issue clock the caller supplies the slot’s elapsed-cycle offset.
    /// Otherwise `retired_before` is this turn’s retired-instruction count immediately
    /// before `instr` (the caller's `executed`) — forwarded to the delay
    /// slot's `straight` call for `MFC0 $9` interior Count visibility (see
    /// `exec_straight_on`'s doc comment). The branch/delay pair's own charge is
    /// still applied only as the lump `retired: 2` this function returns —
    /// exactly the AOT lane's `executed += 2` timing — so a delay-slot MFC0
    /// never sees itself or its owning branch as already retired.
    #[allow(clippy::too_many_arguments)]
    fn control_transfer(
        &self,
        pc: u32,
        instr: Instruction,
        delay_pc: u32,
        delay_word: u32,
        delay: Instruction,
        attempt_runtime_fetch: bool,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        port: &mut MemoryPort<'_>,
        retired_before: u32,
    ) -> Result<Step, StepFault> {
        use Instruction::*;

        self.usable(FaultSite::straight(pc), instr, ctx)?;

        #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
        if delay.is_prohibited_in_delay_slot() {
            return self.jump_chain(
                CodeAddress::new(GuestPc::new(pc).sign_extended()),
                instr,
                (delay_word, delay),
                [None, None],
                attempt_runtime_fetch,
                ctx,
                mem,
                port,
                retired_before,
            );
        }

        let fallthrough = delay_pc.wrapping_add(4);
        let target = branch_target(&instr, pc);

        // Random is coupled to explicit arbitrary-PC instruction boundaries.
        // The branch executes before its delay instruction; a taken delay
        // observes the decremented value, while an annulled likely slot still
        // consumes the block lane's second deterministic instruction unit.
        ctx.advance_cop0_random(1);

        // Run the delay slot as an ordinary instruction. It may fault (memory)
        // or be unsupported; either annuls the branch and propagates typed. The
        // delay slot is itself an ordinary instruction, so it too may be an MMIO
        // load/store: it is routed through the same `port`.
        let run_delay = |ctx: &mut RecompContext,
                         mem: &mut Rdram<'_>,
                         port: &mut MemoryPort<'_>|
         -> Result<(), StepFault> {
            match self.straight(
                FaultSite {
                    pc: delay_pc,
                    epc: pc,
                    branch_delay: true,
                },
                delay_word,
                delay,
                ctx,
                mem,
                port,
                retired_before,
            )? {
                Step::Fallthrough { .. } => Ok(()),
                Step::Exit { .. } => {
                    unreachable!("a delay-slot instruction is never itself a control transfer")
                }
            }
        };

        // `j self` / `b self` is the cooperative idle boundary: run the delay
        // slot, then yield at this PC. Mirrors the AOT self-pause arm (which
        // yields rather than looping the host CPU).
        let self_pause = crate::idle_spin::is_self_pause(&instr, pc);
        if self_pause {
            run_delay(ctx, mem, port)?;
            return Ok(Step::Exit {
                exit: BlockExit::Yield(self.key(pc)),
                retired: 2,
            });
        }

        let exit = match instr {
            Jr { rs } => {
                // Snapshot the target BEFORE the delay slot: a delay instruction
                // that writes `rs` must not redirect the already-issued jump.
                let target = ctx.r_u32(rs);
                let wide = WidePc::new(ctx.r(rs));
                run_delay(ctx, mem, port)?;
                if let Some(wide) = wide {
                    return Ok(self.wide_transfer(wide, ctx));
                }
                ctx.record_indirect_transfer(self.bank.get(), pc, rs, target, None);
                if ctx.is_thread_return(target) {
                    return Ok(Step::Exit {
                        exit: BlockExit::ThreadReturn,
                        retired: 2,
                    });
                }
                let (exit, target_fetch) =
                    self.runtime_transfer(target, attempt_runtime_fetch, None);
                return Ok(Step::Exit {
                    exit,
                    retired: 2 + target_fetch,
                });
            }
            Jalr { rd, rs } => {
                let target = ctx.r_u32(rs);
                let wide = WidePc::new(ctx.r(rs));
                ctx.set_r32(rd, fallthrough as i32);
                run_delay(ctx, mem, port)?;
                if let Some(wide) = wide {
                    return Ok(self.wide_transfer(wide, ctx));
                }
                ctx.record_indirect_transfer(self.bank.get(), pc, rs, target, Some(fallthrough));
                let (exit, target_fetch) =
                    self.runtime_transfer(target, attempt_runtime_fetch, Some(fallthrough));
                return Ok(Step::Exit {
                    exit,
                    retired: 2 + target_fetch,
                });
            }
            J { .. } => {
                run_delay(ctx, mem, port)?;
                self.proven_or_resolved(target.expect("J has a static target"))
            }
            Jal { .. } => {
                ctx.set_r32(31, fallthrough as i32);
                run_delay(ctx, mem, port)?;
                self.resolved_call(target.expect("JAL has a static target"), fallthrough)
            }
            Bltzal { .. } | Bgezal { .. } | Bltzall { .. } | Bgezall { .. } => {
                // Conditional branch-and-link: the link register is written
                // unconditionally, before the (possibly annulled) delay slot.
                let take = branch_condition(&instr, ctx).expect("link branch has a condition");
                let target = target.expect("link branch has a static target");
                ctx.set_r32(31, fallthrough as i32);
                if instr.is_branch_likely() {
                    // Branch-likely: the delay slot runs ONLY when taken.
                    if take {
                        run_delay(ctx, mem, port)?;
                        self.resolved_call(target, fallthrough)
                    } else {
                        ctx.advance_cop0_random(1);
                        self.proven_or_resolved(fallthrough)
                    }
                } else {
                    run_delay(ctx, mem, port)?;
                    if take {
                        self.resolved_call(target, fallthrough)
                    } else {
                        self.proven_or_resolved(fallthrough)
                    }
                }
            }
            _ if instr.is_branch_likely() => {
                let take = branch_condition(&instr, ctx).expect("likely branch has a condition");
                let target = target.expect("likely branch has a static target");
                if take {
                    run_delay(ctx, mem, port)?;
                    self.proven_or_resolved(target)
                } else {
                    ctx.advance_cop0_random(1);
                    self.proven_or_resolved(fallthrough)
                }
            }
            _ => {
                // Ordinary conditional branch: `take` is evaluated BEFORE the
                // delay slot (a delay instruction may overwrite an operand).
                let take = branch_condition(&instr, ctx).expect("branch has a condition");
                let target = target.expect("branch has a static target");
                run_delay(ctx, mem, port)?;
                self.proven_or_resolved(if take { target } else { fallthrough })
            }
        };

        Ok(Step::Exit { exit, retired: 2 })
    }

    /// Execute a jump whose delay slot holds another jump, or an `ERET`, and any
    /// jump of wide code.
    ///
    /// The VR4300 manual leaves this undefined. `docs/HARDWARE-AMBIGUITY.md`,
    /// entry 41, says where the rule is from: a jump replaces the address behind
    /// its delay slot, wherever that slot is, and counts from the slot.
    ///
    /// The unit retires two instructions, so that it fits where any branch does.
    /// Each instruction past them is charged as one stalled cycle and its fetch.
    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    #[allow(clippy::too_many_arguments)]
    fn jump_chain(
        &self,
        first_pc: CodeAddress,
        first: Instruction,
        second: (u32, Instruction),
        initial_physicals: [Option<u32>; 2],
        attempt_runtime_fetch: bool,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        port: &mut MemoryPort<'_>,
        retired_before: u32,
    ) -> Result<Step, StepFault> {
        let mut pending: Option<PendingSlot> = None;
        for step in 0..LONGEST_JUMP_CHAIN + 2 {
            let site = pending.map_or(FaultSite::straight(first_pc.low().get()), |jump| {
                jump.fault_site()
            });
            let pc = pending.map_or(first_pc, |jump| jump.slot());
            // Where an exception in this instruction returns to.
            ctx.wide_pc = pending.map_or(first_pc, |jump| jump.branch()).wide();
            let (word, instr, fetched_pa) = match step {
                // Only the issue clock looks at the word of a branch.
                0 => (0, first, initial_physicals[0]),
                1 => (second.0, second.1, initial_physicals[1]),
                _ => {
                    let (word, stall, physical_address) =
                        self.jump_target_word(site, pc, ctx, mem)?;
                    crate::charge_cpu_stall_cycles(1 + stall);
                    (word, decode(word), Some(physical_address))
                }
            };
            if instr.has_delay_slot() {
                let jump = crate::step::branch(self.bank, pc, pending, word, instr, ctx).map_err(
                    |fault| StepFault::Cpu {
                        fault,
                        attempted: if site.branch_delay { 2 } else { 1 },
                    },
                )?;
                if let Some(pa) = fetched_pa {
                    note_executed_chain_or_wide_physical(pa);
                }
                if jump.annulled() {
                    ctx.advance_cop0_random(1);
                    crate::charge_cpu_stall_cycles(step.min(1));
                    let exit = match jump.target().enter(self.bank, ctx) {
                        BlockExit::Checkpoint(next) => self.proven_or_resolved(next.pc.get()),
                        wide => wide,
                    };
                    return Ok(Step::Exit { exit, retired: 2 });
                }
                pending = Some(jump);
                continue;
            }
            // Only the first two words are the turn's own. The last one has been
            // fetched above, unless it is the second.
            let last = if step > 1 {
                if let (Instruction::Cache { .. }, Some(turn)) = (instr, self.turn) {
                    turn.up_to(first_pc.low().get().wrapping_add(4)).fetch_ahead();
                }
                Interp { turn: None, ..*self }
            } else {
                *self
            };
            let straight = last.straight(site, word, instr, ctx, mem, port, retired_before)?;
            if let Some(pa) = fetched_pa {
                note_executed_chain_or_wide_physical(pa);
            }
            if let Step::Exit { exit, .. } = straight {
                return Ok(Step::Exit { exit, retired: 2 });
            }
            let jump = pending.expect("the first instruction is a jump");
            let (exit, fetched) = match jump.leave(ctx) {
                BlockExit::Checkpoint(target) => {
                    self.runtime_transfer(target.pc.get(), attempt_runtime_fetch, None)
                }
                exit => (exit, 0),
            };
            return Ok(Step::Exit {
                exit: crate::execution::finalize_executable_write_exit_after(self.bank, exit, || {
                    crate::StoreSite::Exact(GuestPc::new(site.pc))
                }),
                retired: 2 + fetched,
            });
        }
        let (word, instr) = second;
        Err(self.unsupported(first_pc.low().get().wrapping_add(4), instr, word))
    }

    fn unsupported(&self, pc: u32, instruction: Instruction, word: u32) -> StepFault {
        StepFault::Unsupported(UnsupportedOp {
            at: self.key(pc),
            instruction,
            word,
        })
    }

    /// Coprocessor Unusable, where the unit that `instr` needs is off.
    fn usable(
        &self,
        site: FaultSite,
        instr: Instruction,
        ctx: &RecompContext,
    ) -> Result<(), StepFault> {
        match unusable_coprocessor(instr, ctx) {
            None => Ok(()),
            Some(unit) => Err(StepFault::Cpu {
                fault: coprocessor_unusable(self.bank, site, unit),
                attempted: if site.branch_delay { 2 } else { 1 },
            }),
        }
    }

    /// The word at a jump's target, fetched as the delay slot `site`, and the
    /// cycles that the fetch stalls. The bank answers for its own words, and
    /// RDRAM for all others.
    #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
    fn jump_target_word(
        &self,
        site: FaultSite,
        pc: CodeAddress,
        ctx: &RecompContext,
        mem: &Rdram<'_>,
    ) -> Result<(u32, u32, u32), StepFault> {
        let fetch = crate::fetch::InstructionFetchSite::DelaySlot {
            branch_pc: GuestPc::new(site.epc),
            pc: pc.low(),
        };
        let (_, physical_address) =
            crate::fetch::translate_instruction_at(ctx, self.bank, fetch, pc.get()).map_err(
                |fault| StepFault::Cpu {
                    fault,
                    attempted: 2,
                },
            )?;
        let in_bank = match pc.wide() {
            None => self.instructions.resolve(self.key(site.pc)).ok(),
            Some(_) => None,
        };
        let fetch_pa = physical_address ^ (ctx.re_xor(4) as u32);
        in_bank
            .or_else(|| mem.try_load_physical_w(fetch_pa))
            .map(|word| (word, pc.fetch_cost(physical_address), physical_address))
            .ok_or(StepFault::Cpu {
                fault: CpuFault {
                    at: self.key(site.pc),
                    kind: CpuFaultKind::UnmappedPhysicalInstruction { physical_address },
                },
                attempted: 0,
            })
    }

    /// [`Self::straight_on`] RDRAM, which is what play runs.
    ///
    /// This and [`exec_straight`] are neither generic nor in a trait, and the code
    /// they share with the exact caches is always inlined. So the compiler finds
    /// them as private, and with as few callers, as without that second copy.
    /// Otherwise it inlines less, which cost play 2% more instructions.
    #[allow(clippy::too_many_arguments)]
    fn straight(
        &self,
        site: FaultSite,
        word: u32,
        instr: Instruction,
        ctx: &mut RecompContext,
        mem: &mut Rdram<'_>,
        port: &mut MemoryPort<'_>,
        retired_before: u32,
    ) -> Result<Step, StepFault> {
        self.straight_on(site, word, instr, ctx, mem, port, retired_before, exec_straight)
    }

    /// Execute one ordinary (non-control-transfer) instruction against `ctx` and
    /// `mem`. Returns [`Step::Fallthrough`] with `retired == 1` on success.
    /// Semantics mirror `emit_straight` exactly (the AOT lane is the oracle).
    ///
    /// `retired_before` is the bank-runner turn's retired-instruction count
    /// immediately before `instr` — see `exec_straight_on`'s doc comment; it
    /// exists only to give an in-block `MFC0 $9` interior Count visibility.
    ///
    /// `exec` is [`exec_straight_on`] the same `mem`.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn straight_on<M: DataBus>(
        &self,
        site: FaultSite,
        word: u32,
        instr: Instruction,
        ctx: &mut RecompContext,
        mem: &mut M,
        port: &mut MemoryPort<'_>,
        retired_before: u32,
        exec: impl FnOnce(
            Instruction,
            &mut RecompContext,
            &mut M,
            &dyn Fn(DataAccessError) -> StepFault,
            &dyn Fn() -> StepFault,
            &dyn Fn() -> StepFault,
            &dyn Fn() -> StepFault,
            u32,
        ) -> Result<(), StepFault>,
    ) -> Result<Step, StepFault> {
        let next = site.pc.wrapping_add(4);
        let ok = Ok(Step::Fallthrough { next, retired: 1 });
        let mem_fault = |error: DataAccessError| {
            let attempted = u32::from(error.is_architectural_exception())
                * if site.branch_delay { 2 } else { 1 };
            StepFault::Cpu {
                fault: CpuFault {
                    at: self.key(site.pc),
                    kind: error.into_cpu_fault_kind(GuestPc::new(site.epc), site.branch_delay),
                },
                attempted,
            }
        };
        let unsupported = || self.unsupported(site.pc, instr, word);
        // SYSCALL/BREAK and a taken conditional trap. `instruction_code` carries
        // the architectural code field so a handler can read it back, matching
        // the AOT lane's trap emission.
        let trap_exception = |exception, code: u32| StepFault::Cpu {
            fault: CpuFault {
                at: self.key(site.pc),
                kind: CpuFaultKind::Exception {
                    exception,
                    epc: GuestPc::new(site.epc),
                    branch_delay: site.branch_delay,
                    instruction_code: code,
                    bad_vaddr: None,
                    // Only a reserved COP2 encoding has one here.
                    coprocessor: matches!(instr, Instruction::Cop2Op { .. }).then_some(2),
                },
            },
            attempted: if site.branch_delay { 2 } else { 1 },
        };
        // An enabled/unmaskable FP exception vectors to ExcCode 15, identical to
        // the AOT bank lane's `emit_bank_fpu_trap`: the destination register and
        // sticky Flags are left unwritten (the `ctx.fpu_*` helper already did
        // that), and the fault carries the precise EPC/BD for this site.
        let fpu_trap = || StepFault::Cpu {
            fault: CpuFault {
                at: self.key(site.pc),
                kind: CpuFaultKind::Exception {
                    exception: CpuException::FloatingPoint,
                    epc: GuestPc::new(site.epc),
                    branch_delay: site.branch_delay,
                    instruction_code: 0,
                    bad_vaddr: None,
                    coprocessor: None,
                },
            },
            attempted: if site.branch_delay { 2 } else { 1 },
        };
        // Signed arithmetic overflow (ADDI/ADD/SUB/DADDI/DADD/DSUB) raises
        // ExcCode 12 (VR4300 User's Manual Chapter 16), leaving the destination
        // register untouched, matching the AOT bank lane.
        let overflow_trap = || StepFault::Cpu {
            fault: CpuFault {
                at: self.key(site.pc),
                kind: CpuFaultKind::Exception {
                    exception: CpuException::IntegerOverflow,
                    epc: GuestPc::new(site.epc),
                    branch_delay: site.branch_delay,
                    instruction_code: 0,
                    bad_vaddr: None,
                    coprocessor: None,
                },
            },
            attempted: if site.branch_delay { 2 } else { 1 },
        };

        // VR4300 §6, Coprocessor Unusable precedes memory access and
        // unsupported-operation handling, including in a delay slot.
        self.usable(site, instr, ctx)?;
        if instr.is_64_bit_operation() && ctx.reserves_64_bit_operations() {
            return Err(trap_exception(CpuException::ReservedInstruction, 0));
        }

        // ERET has no delay slot, but it is a transfer rather than ordinary
        // fallthrough. Its COP0 authority guard above must precede the status
        // transition and LLbit clear performed by `exception_return_pc`.
        if matches!(instr, Instruction::Eret) {
            let target = ctx.exception_return_pc();
            ctx.advance_cop0_random(1);
            let source_bank = self.bank;
            let exit = if ctx.wide_pc.is_some() {
                BlockExit::WideTransfer { source_bank }
            } else {
                BlockExit::ResolveTransfer {
                    source_bank,
                    target_pc: GuestPc::new(target),
                }
            };
            return Ok(Step::Exit { exit, retired: 1 });
        }

        // Synchronous trapping instructions: SYSCALL, BREAK, and the twelve
        // conditional traps. These mirror the AOT lane's trap emission exactly
        // (same ExcCode, same signed/unsigned comparison width, same code
        // field), so an interpreted bank and a generated bank raise the
        // identical architectural exception for the same word. A conditional
        // trap whose condition is false retires as an ordinary no-op.
        if let Some((taken, exception, code)) = classify_trap(instr, ctx) {
            if taken {
                return Err(trap_exception(exception, code));
            }
            // The block clock's recordings depend on the missing step.
            if crate::cpi::issue_timing() {
                ctx.advance_cop0_random(1);
            }
            return ok;
        }

        crate::runtime::set_mmio_turn_retired(retired_before);
        #[cfg(any(feature = "dev-interpreter", feature = "dynamic-mapped-runtime"))]
        crate::fetch::histogram(|h| {
            if let Some((kind, width)) = data_access(instr) {
                let bins = match kind {
                    DataAccessKind::Load => &mut h.loads,
                    DataAccessKind::Store => &mut h.stores,
                };
                bins[width.ilog2() as usize] += 1;
            }
        });
        'aligned: {
            let Some((base, off, alignment, access)) = aligned_memory_access(instr) else {
                break 'aligned;
            };
            let vaddr = Rdram::eff_addr(ctx.r(base), off);
            if vaddr & (alignment - 1) != 0 {
                return Err(mem_fault(DataAccessError::AddressError { vaddr, access }));
            }
            // Use the checked address directly, before the general instruction dispatch.
            match instr {
                Instruction::Lwc1 { ft, .. } => {
                    let value = mem.try_load_w_translated(ctx, vaddr).map_err(mem_fault)?;
                    ctx.set_f_bits(ft, value as u32);
                }
                Instruction::Swc1 { ft, .. } => {
                    mem.try_store_w_translated(ctx, vaddr, ctx.f_bits(ft))
                        .map_err(mem_fault)?;
                }
                Instruction::Ldc1 { ft, .. } => {
                    let value = mem.try_load_d_translated(ctx, vaddr).map_err(mem_fault)?;
                    ctx.set_d_transfer_bits(ft, value);
                }
                Instruction::Sdc1 { ft, .. } => {
                    mem.try_store_d_translated(ctx, vaddr, ctx.d_transfer_bits(ft))
                        .map_err(mem_fault)?;
                }
                _ => break 'aligned,
            }
            ctx.advance_cop0_random(1);
            return ok;
        }

        // After architectural alignment/TLB checks, precedence is structural:
        // modeled MMIO, then ordinary checked backing (including the legacy raw
        // hook), then immutable cartridge storage for a still-unbacked canonical
        // direct KSEG0/KSEG1 word. A broad cartridge classifier therefore cannot
        // shadow either RDRAM or a register. Cartridge stores expose only a
        // read-only classification outcome, so a claimed external store faults
        // without mutation. Only `Lw`/`Sw` use this deliberately narrow seam.
        match instr {
            Instruction::Unknown { .. } | Instruction::Cop2Op { .. } => {
                return Err(trap_exception(CpuException::ReservedInstruction, 0));
            }
            Instruction::Lw { rt, base, off } => {
                let addr = Rdram::eff_addr(ctx.r(base), off);
                let translated = ctx
                    .translate_data_address(addr, DataAccessKind::Load)
                    .map_err(mem_fault)?;
                let direct_word = match translated {
                    TranslatedDataAddress::Direct(address) => {
                        AlignedDirectWordAddress::from_translated(address)
                    }
                    TranslatedDataAddress::DirectPhysical(_) | TranslatedDataAddress::Mapped(_) => {
                        None
                    }
                };
                let mmio_addr = match translated {
                    TranslatedDataAddress::Direct(address) => Some(address),
                    TranslatedDataAddress::DirectPhysical(physical)
                    | TranslatedDataAddress::Mapped(physical)
                        if physical < 0x2000_0000 =>
                    {
                        Some((0xffff_ffff_a000_0000 | u64::from(physical)) ^ ctx.re_xor(4))
                    }
                    TranslatedDataAddress::DirectPhysical(_) | TranslatedDataAddress::Mapped(_) => {
                        None
                    }
                };
                match mmio_addr.map_or(MmioOutcome::NotMmio, |address| port.mmio.read_w(address)) {
                    MmioOutcome::Handled(v) => {
                        ctx.set_r32(rt, v as i32);
                        ctx.advance_cop0_random(1);
                        return ok;
                    }
                    MmioOutcome::Fault { .. } => {
                        return Err(mem_fault(DataAccessError::Unbacked { vaddr: addr }));
                    }
                    MmioOutcome::NotMmio => {}
                }
                match mem.try_load_w_translated(ctx, addr) {
                    Ok(value) => {
                        ctx.set_r32(rt, value);
                        ctx.advance_cop0_random(1);
                        return ok;
                    }
                    Err(DataAccessError::Unbacked { .. }) => {}
                    Err(error) => return Err(mem_fault(error)),
                }
                if let (Some(address), Some(cartridge)) =
                    (direct_word, port.cartridge.as_deref_mut())
                {
                    match cartridge.read_w(address) {
                        CartridgeReadOutcome::Handled(value) => {
                            ctx.set_r32(rt, value as i32);
                            ctx.advance_cop0_random(1);
                            return ok;
                        }
                        CartridgeReadOutcome::Fault => {
                            return Err(mem_fault(DataAccessError::Unbacked { vaddr: addr }));
                        }
                        CartridgeReadOutcome::NotCartridge => {}
                    }
                }
                return Err(mem_fault(DataAccessError::Unbacked { vaddr: addr }));
            }
            Instruction::Sw { rt, base, off } => {
                let addr = Rdram::eff_addr(ctx.r(base), off);
                let translated = ctx
                    .translate_data_address(addr, DataAccessKind::Store)
                    .map_err(mem_fault)?;
                let direct_word = match translated {
                    TranslatedDataAddress::Direct(address) => {
                        AlignedDirectWordAddress::from_translated(address)
                    }
                    TranslatedDataAddress::DirectPhysical(_) | TranslatedDataAddress::Mapped(_) => {
                        None
                    }
                };
                let mmio_addr = match translated {
                    TranslatedDataAddress::Direct(address) => Some(address),
                    TranslatedDataAddress::DirectPhysical(physical)
                    | TranslatedDataAddress::Mapped(physical)
                        if physical < 0x2000_0000 =>
                    {
                        Some((0xffff_ffff_a000_0000 | u64::from(physical)) ^ ctx.re_xor(4))
                    }
                    TranslatedDataAddress::DirectPhysical(_) | TranslatedDataAddress::Mapped(_) => {
                        None
                    }
                };
                match mmio_addr.map_or(MmioOutcome::NotMmio, |address| {
                    crate::runtime::mmio_store_with_rcp_edge(address, || {
                        port.mmio.write_w(address, ctx.r_u32(rt))
                    })
                }) {
                    MmioOutcome::Handled(()) => {
                        ctx.advance_cop0_random(1);
                        return ok;
                    }
                    MmioOutcome::Fault { .. } => {
                        return Err(mem_fault(DataAccessError::Unbacked { vaddr: addr }));
                    }
                    MmioOutcome::NotMmio => {}
                }
                match mem.try_store_w_translated(ctx, addr, ctx.r_u32(rt)) {
                    Ok(()) => {
                        ctx.advance_cop0_random(1);
                        return ok;
                    }
                    Err(DataAccessError::Unbacked { .. }) => {}
                    Err(error) => return Err(mem_fault(error)),
                }
                if let (Some(address), Some(cartridge)) =
                    (direct_word, port.cartridge.as_deref_mut())
                {
                    match cartridge.classify_store_w(address) {
                        CartridgeStoreOutcome::ReadOnlyFault => {
                            return Err(mem_fault(DataAccessError::Unbacked { vaddr: addr }));
                        }
                        CartridgeStoreOutcome::NotCartridge => {}
                    }
                }
                return Err(mem_fault(DataAccessError::Unbacked { vaddr: addr }));
            }
            Instruction::Cache { op, base, off } => {
                let last = if site.branch_delay {
                    site.epc.wrapping_add(4)
                } else {
                    site.pc
                };
                let turn = self.turn.map(|turn| turn.up_to(last));
                mem.cache_instruction(ctx, op, Rdram::eff_addr(ctx.r(base), off), turn)
                    .map_err(mem_fault)?;
                ctx.advance_cop0_random(1);
                return ok;
            }
            _ => {}
        }

        exec(
            instr,
            ctx,
            mem,
            &mem_fault,
            &unsupported,
            &fpu_trap,
            &overflow_trap,
            retired_before,
        )?;
        ctx.advance_cop0_random(1);
        ok
    }
}

/// The coprocessor `instr` needs and Status has disabled (UM 6.4.12).
pub(crate) fn unusable_coprocessor(instr: Instruction, ctx: &RecompContext) -> Option<u8> {
    if instr.requires_cop0() {
        return (!ctx.cop0_usable()).then_some(0);
    }
    instr
        .optional_coprocessor()
        .filter(|unit| ctx.cop0_status & (1 << (28 + unit)) == 0)
}

/// The fault of an instruction that needs a disabled coprocessor.
pub(crate) fn coprocessor_unusable(bank: BankId, site: FaultSite, unit: u8) -> CpuFault {
    CpuFault {
        at: ExecutionKey::new(bank, GuestPc::new(site.pc)),
        kind: CpuFaultKind::Exception {
            exception: CpuException::CoprocessorUnusable,
            epc: GuestPc::new(site.epc),
            branch_delay: site.branch_delay,
            instruction_code: 0,
            bad_vaddr: None,
            coprocessor: Some(unit),
        },
    }
}

/// The static (in-bank) branch/jump target, if one exists. Byte-identical to
/// the AOT emitter's `branch_target`: `jr`/`jalr` return `None` (computed).
#[inline(always)]
pub(crate) fn branch_target(instr: &Instruction, vram: u32) -> Option<u32> {
    use Instruction::*;
    let rel = |off: i16| vram.wrapping_add(4).wrapping_add((off as i32 as u32) << 2);
    match *instr {
        Beq { off, .. } | Bne { off, .. } | Beql { off, .. } | Bnel { off, .. } => Some(rel(off)),
        Blez { off, .. } | Bgtz { off, .. } | Blezl { off, .. } | Bgtzl { off, .. } => {
            Some(rel(off))
        }
        Bltz { off, .. } | Bgez { off, .. } | Bltzl { off, .. } | Bgezl { off, .. } => {
            Some(rel(off))
        }
        Bltzal { off, .. } | Bgezal { off, .. } | Bltzall { off, .. } | Bgezall { off, .. } => {
            Some(rel(off))
        }
        Bc1t { off } | Bc1f { off } | Bc1tl { off } | Bc1fl { off } => Some(rel(off)),
        Bc0t { off } | Bc0f { off } | Bc0tl { off } | Bc0fl { off } => Some(rel(off)),
        J { target } | Jal { target } => Some((vram.wrapping_add(4) & 0xF000_0000) | (target << 2)),
        _ => None,
    }
}

/// Evaluate a conditional branch's predicate. Mirrors the AOT `branch_condition`
/// expression: `$zero` reads as 0, the single-operand branches compare the full
/// 64-bit register (`r_s64`), and the equality branches compare full registers.
/// Returns `None` for instructions that carry no condition (the unconditional
/// jumps handled separately by the caller).
#[inline(always)]
pub(crate) fn branch_condition(instr: &Instruction, ctx: &RecompContext) -> Option<bool> {
    use Instruction::*;
    Some(match *instr {
        Beq { rs, rt, .. } | Beql { rs, rt, .. } => ctx.r(rs) == ctx.r(rt),
        Bne { rs, rt, .. } | Bnel { rs, rt, .. } => ctx.r(rs) != ctx.r(rt),
        Blez { rs, .. } | Blezl { rs, .. } => ctx.r_s64(rs) <= 0,
        Bgtz { rs, .. } | Bgtzl { rs, .. } => ctx.r_s64(rs) > 0,
        Bltz { rs, .. } | Bltzl { rs, .. } | Bltzal { rs, .. } | Bltzall { rs, .. } => {
            ctx.r_s64(rs) < 0
        }
        Bgez { rs, .. } | Bgezl { rs, .. } | Bgezal { rs, .. } | Bgezall { rs, .. } => {
            ctx.r_s64(rs) >= 0
        }
        Bc1t { .. } | Bc1tl { .. } => ctx.fpu_cond,
        Bc1f { .. } | Bc1fl { .. } => !ctx.fpu_cond,
        Bc0t { .. } | Bc0tl { .. } => ctx.cop0_cond,
        Bc0f { .. } | Bc0fl { .. } => !ctx.cop0_cond,
        _ => return None,
    })
}

/// Classify SYSCALL/BREAK and the twelve conditional traps, mirroring the AOT
/// lane's trap emission. Returns `None` when `instr` is not a trapping op, or
/// `Some((taken, exception, code))` where `taken` is false for a conditional
/// trap whose condition does not hold (it then retires as a no-op). The
/// comparison widths are the architectural ones: signed 64-bit for `TGE`/`TLT`
/// and their immediate forms, unsigned 64-bit for `TGEU`/`TLTU`, and a raw
/// 64-bit equality for `TEQ`/`TNE`; immediates are sign-extended first.
pub(crate) fn classify_trap(
    instr: Instruction,
    ctx: &RecompContext,
) -> Option<(bool, CpuException, u32)> {
    use Instruction::*;
    let s = |reg| ctx.r(reg) as i64;
    let u = |reg| ctx.r(reg);
    let (taken, exception, code) = match instr {
        Syscall { code } => (true, CpuException::Syscall, code),
        Break { code } => (true, CpuException::Breakpoint, code),
        Tge { rs, rt, code } => (s(rs) >= s(rt), CpuException::Trap, u32::from(code)),
        Tgeu { rs, rt, code } => (u(rs) >= u(rt), CpuException::Trap, u32::from(code)),
        Tlt { rs, rt, code } => (s(rs) < s(rt), CpuException::Trap, u32::from(code)),
        Tltu { rs, rt, code } => (u(rs) < u(rt), CpuException::Trap, u32::from(code)),
        Teq { rs, rt, code } => (u(rs) == u(rt), CpuException::Trap, u32::from(code)),
        Tne { rs, rt, code } => (u(rs) != u(rt), CpuException::Trap, u32::from(code)),
        Tgei { rs, imm } => (s(rs) >= i64::from(imm), CpuException::Trap, 0),
        Tgeiu { rs, imm } => (u(rs) >= i64::from(imm) as u64, CpuException::Trap, 0),
        Tlti { rs, imm } => (s(rs) < i64::from(imm), CpuException::Trap, 0),
        Tltiu { rs, imm } => ((u(rs) < i64::from(imm) as u64), CpuException::Trap, 0),
        Teqi { rs, imm } => (s(rs) == i64::from(imm), CpuException::Trap, 0),
        Tnei { rs, imm } => (s(rs) != i64::from(imm), CpuException::Trap, 0),
        _ => return None,
    };
    Some((taken, exception, code))
}

fn convert_fpu_i32(
    ctx: &mut RecompContext,
    fd: u8,
    fs: u8,
    single: bool,
    mode: Option<u8>,
) -> Result<(), FpuException> {
    let value = if single {
        ctx.try_fpu_to_i32_s(fs, mode)?
    } else {
        ctx.try_fpu_to_i32_d(fs, mode)?
    };
    ctx.set_fd_bits(fd, value as u32);
    Ok(())
}

fn convert_fpu_i64(
    ctx: &mut RecompContext,
    fd: u8,
    fs: u8,
    single: bool,
    mode: Option<u8>,
) -> Result<(), FpuException> {
    let value = if single {
        ctx.try_fpu_to_i64_s(fs, mode)?
    } else {
        ctx.try_fpu_to_i64_d(fs, mode)?
    };
    ctx.set_d_bits(fd, value as u64);
    Ok(())
}

/// Whether `instr` only moves values between GPRs, HI and LO: no trap, memory,
/// coprocessor or control effect, so it can neither fault nor raise a boundary
/// request. [`exec_register_only`] executes exactly these.
#[inline(always)]
pub(crate) const fn is_register_only(instr: Instruction) -> bool {
    use Instruction::*;
    matches!(
        instr,
        Nop
            | Addiu { .. }
            | Slti { .. }
            | Sltiu { .. }
            | Andi { .. }
            | Ori { .. }
            | Xori { .. }
            | Lui { .. }
            | Addu { .. }
            | Subu { .. }
            | And { .. }
            | Or { .. }
            | Xor { .. }
            | Nor { .. }
            | Slt { .. }
            | Sltu { .. }
            | Sll { .. }
            | Srl { .. }
            | Sra { .. }
            | Sllv { .. }
            | Srlv { .. }
            | Srav { .. }
            | Mult { .. }
            | Multu { .. }
            | Div { .. }
            | Divu { .. }
            | Mfhi { .. }
            | Mflo { .. }
            | Mthi { .. }
            | Mtlo { .. }
    )
}

#[inline(always)]
fn exec_register_only(instr: Instruction, ctx: &mut RecompContext) {
    use Instruction::*;

    match instr {
        Nop => {}

        // --- ALU immediate (32-bit result, sign-extended into the GPR) ---
        Addiu { rt, rs, imm } => ctx.set_r32(rt, ctx.r_s32(rs).wrapping_add(imm as i32)),
        Slti { rt, rs, imm } => ctx.set_r(rt, u64::from(ctx.r_s64(rs) < imm as i64)),
        Sltiu { rt, rs, imm } => ctx.set_r(rt, u64::from(ctx.r_u64(rs) < imm as i64 as u64)),
        Andi { rt, rs, imm } => ctx.set_r(rt, ctx.r(rs) & imm as u64),
        Ori { rt, rs, imm } => ctx.set_r(rt, ctx.r(rs) | imm as u64),
        Xori { rt, rs, imm } => ctx.set_r(rt, ctx.r(rs) ^ imm as u64),
        Lui { rt, imm } => ctx.set_r32(rt, ((imm as u32) << 16) as i32),

        // --- ALU register ---
        Addu { rd, rs, rt } => ctx.set_r32(rd, ctx.r_s32(rs).wrapping_add(ctx.r_s32(rt))),
        Subu { rd, rs, rt } => ctx.set_r32(rd, ctx.r_s32(rs).wrapping_sub(ctx.r_s32(rt))),
        And { rd, rs, rt } => ctx.set_r(rd, ctx.r(rs) & ctx.r(rt)),
        Or { rd, rs, rt } => ctx.set_r(rd, ctx.r(rs) | ctx.r(rt)),
        Xor { rd, rs, rt } => ctx.set_r(rd, ctx.r(rs) ^ ctx.r(rt)),
        Nor { rd, rs, rt } => ctx.set_r(rd, !(ctx.r(rs) | ctx.r(rt))),
        Slt { rd, rs, rt } => ctx.set_r(rd, u64::from(ctx.r_s64(rs) < ctx.r_s64(rt))),
        Sltu { rd, rs, rt } => ctx.set_r(rd, u64::from(ctx.r_u64(rs) < ctx.r_u64(rt))),

        // --- Shifts (32-bit, sign-extended) ---
        Sll { rd, rt, sa } => ctx.set_r32(rd, (ctx.r_u32(rt) << sa) as i32),
        Srl { rd, rt, sa } => ctx.set_r32(rd, (ctx.r_u32(rt) >> sa) as i32),
        // Full 64-bit signed source, truncated to 32 (see the note on
        // the codegen lane's Sra: the C oracle applies ToS64 to Rt).
        Sra { rd, rt, sa } => ctx.set_r32(rd, (ctx.r_s64(rt) >> sa) as i32),
        Sllv { rd, rt, rs } => ctx.set_r32(rd, (ctx.r_u32(rt) << (ctx.r_u32(rs) & 31)) as i32),
        Srlv { rd, rt, rs } => ctx.set_r32(rd, (ctx.r_u32(rt) >> (ctx.r_u32(rs) & 31)) as i32),
        Srav { rd, rt, rs } => ctx.set_r32(rd, (ctx.r_s64(rt) >> (ctx.r_u32(rs) & 31)) as i32),

        // --- Mult/Div (write HI/LO; 32x32 -> 64 sign-extended halves) ---
        Mult { rs, rt } => ctx.mult_s32(ctx.r(rs), ctx.r(rt)),
        Multu { rs, rt } => {
            let p = (ctx.r_u32(rs) as u64) * (ctx.r_u32(rt) as u64);
            ctx.lo = (p as i32) as i64 as u64;
            ctx.hi = ((p >> 32) as i32) as i64 as u64;
        }
        Div { rs, rt } => ctx.div_s32(ctx.r(rs), ctx.r(rt)),
        Divu { rs, rt } => ctx.div_u32(ctx.r_u32(rs), ctx.r_u32(rt)),
        Mfhi { rd } => ctx.set_r(rd, ctx.hi),
        Mflo { rd } => ctx.set_r(rd, ctx.lo),
        Mthi { rs } => ctx.hi = ctx.r(rs),
        Mtlo { rs } => ctx.lo = ctx.r(rs),

        _ => unreachable!("not a register-only instruction: {instr:?}"),
    }
}

/// DMFC0 samples Count and the timer line at the same instruction offset.
fn read_cop0(ctx: &RecompContext, reg: u8, retired_before: u32) -> u64 {
    match Cop0ReadSource::of(reg) {
        Cop0ReadSource::Count => ctx.read_cop0_count_interior(retired_before).into(),
        Cop0ReadSource::Cause => ctx.read_cop0_cause_interior(retired_before).into(),
        Cop0ReadSource::Random | Cop0ReadSource::Register => ctx.read_cop0_64(reg),
    }
}

/// [`exec_straight_on`] RDRAM. See [`Interp::straight`].
#[allow(clippy::too_many_arguments)]
fn exec_straight(
    instr: Instruction,
    ctx: &mut RecompContext,
    mem: &mut Rdram<'_>,
    mem_fault: &dyn Fn(DataAccessError) -> StepFault,
    unsupported: &dyn Fn() -> StepFault,
    fpu_trap: &dyn Fn() -> StepFault,
    overflow_trap: &dyn Fn() -> StepFault,
    retired_before: u32,
) -> Result<(), StepFault> {
    exec_straight_on(
        instr,
        ctx,
        mem,
        mem_fault,
        unsupported,
        fpu_trap,
        overflow_trap,
        retired_before,
    )
}

/// [`exec_straight_on`] the exact caches.
#[allow(clippy::too_many_arguments)]
fn exec_cached_straight(
    instr: Instruction,
    ctx: &mut RecompContext,
    mem: &mut CachedBus<'_, '_, '_>,
    mem_fault: &dyn Fn(DataAccessError) -> StepFault,
    unsupported: &dyn Fn() -> StepFault,
    fpu_trap: &dyn Fn() -> StepFault,
    overflow_trap: &dyn Fn() -> StepFault,
    retired_before: u32,
) -> Result<(), StepFault> {
    exec_straight_on(
        instr,
        ctx,
        mem,
        mem_fault,
        unsupported,
        fpu_trap,
        overflow_trap,
        retired_before,
    )
}

/// Execute one straight-line instruction, driving `ctx`/`mem` through the SAME
/// typed accessors the AOT emitter open-codes. `mem_fault(addr)` builds the
/// typed fault for an out-of-bounds effective address; `unsupported()` builds
/// the typed coverage boundary for an op this slice does not model. Both are
/// returned as `Err` so no path panics or silently nops.
///
/// Every arithmetic/logical/shift/memory arm here is the executable twin of an
/// `emit_straight` arm; the differential test is the proof they agree.
///
/// `retired_before` is this bank-runner turn's retired-instruction count
/// immediately BEFORE `instr` (never including `instr` itself, and never
/// including an in-flight, not-yet-committed branch/delay pair — see
/// `Interp::run`'s `executed` accumulator, which is exactly this value at
/// every call site). It places Count and Cause reads and clock writes on
/// the same timeline as the generated code.
#[inline(always)]
fn exec_straight_on<M: DataBus>(
    instr: Instruction,
    ctx: &mut RecompContext,
    mem: &mut M,
    mem_fault: &dyn Fn(DataAccessError) -> StepFault,
    unsupported: &dyn Fn() -> StepFault,
    fpu_trap: &dyn Fn() -> StepFault,
    overflow_trap: &dyn Fn() -> StepFault,
    retired_before: u32,
) -> Result<(), StepFault> {
    use Instruction::*;

    // Effective-address helper, identical to `Rdram::eff_addr(r(base), off)`.
    let eff = |ctx: &RecompContext, base: u8, off: i16| Rdram::eff_addr(ctx.r(base), off);

    match instr {
        _ if is_register_only(instr) => exec_register_only(instr, ctx),

        // --- Trapping 32-bit add/subtract ---
        Addi { rt, rs, imm } => {
            let v = ctx
                .r_s32(rs)
                .checked_add(imm as i32)
                .ok_or_else(overflow_trap)?;
            ctx.set_r32(rt, v);
        }
        Add { rd, rs, rt } => {
            let v = ctx
                .r_s32(rs)
                .checked_add(ctx.r_s32(rt))
                .ok_or_else(overflow_trap)?;
            ctx.set_r32(rd, v);
        }
        Sub { rd, rs, rt } => {
            let v = ctx
                .r_s32(rs)
                .checked_sub(ctx.r_s32(rt))
                .ok_or_else(overflow_trap)?;
            ctx.set_r32(rd, v);
        }

        // --- Loads ---
        Lw { rt, base, off } => {
            let v = mem
                .try_load_w_translated(ctx, eff(ctx, base, off))
                .map_err(mem_fault)?;
            ctx.set_r32(rt, v);
        }
        Lwu { rt, base, off } => {
            let v = mem
                .try_load_w_translated(ctx, eff(ctx, base, off))
                .map_err(mem_fault)?;
            ctx.set_r(rt, v as u32 as u64);
        }
        Ll { rt, base, off } => {
            let a = eff(ctx, base, off);
            let v = mem.try_load_w_translated(ctx, a).map_err(mem_fault)?;
            ctx.set_r32(rt, v);
            ctx.load_linked(a);
        }
        Lh { rt, base, off } => {
            let v = mem
                .try_load_h_translated(ctx, eff(ctx, base, off))
                .map_err(mem_fault)?;
            ctx.set_r32(rt, v as i32);
        }
        Lhu { rt, base, off } => {
            let v = mem
                .try_load_hu_translated(ctx, eff(ctx, base, off))
                .map_err(mem_fault)?;
            ctx.set_r(rt, v as u64);
        }
        Lb { rt, base, off } => {
            let v = mem
                .try_load_b_translated(ctx, eff(ctx, base, off))
                .map_err(mem_fault)?;
            ctx.set_r32(rt, v as i32);
        }
        Lbu { rt, base, off } => {
            let v = mem
                .try_load_bu_translated(ctx, eff(ctx, base, off))
                .map_err(mem_fault)?;
            ctx.set_r(rt, v as u64);
        }
        Lwl { rt, base, off } => {
            let v = mem
                .try_load_wl_translated(ctx, ctx.r(rt), eff(ctx, base, off))
                .map_err(mem_fault)?;
            ctx.set_r32(rt, v);
        }
        Lwr { rt, base, off } => {
            let v = mem
                .try_load_wr_translated(ctx, ctx.r(rt), eff(ctx, base, off))
                .map_err(mem_fault)?;
            ctx.set_r(rt, v);
        }

        // --- Stores ---
        Sw { rt, base, off } => {
            mem.try_store_w_translated(ctx, eff(ctx, base, off), ctx.r_u32(rt))
                .map_err(mem_fault)?;
        }
        Sh { rt, base, off } => {
            mem.try_store_h_translated(ctx, eff(ctx, base, off), ctx.r_u32(rt))
                .map_err(mem_fault)?;
        }
        Sb { rt, base, off } => {
            mem.try_store_b_translated(ctx, eff(ctx, base, off), ctx.r_u32(rt))
                .map_err(mem_fault)?;
        }
        Swl { rt, base, off } => {
            mem.try_store_wl_translated(ctx, eff(ctx, base, off), ctx.r_u64(rt))
                .map_err(mem_fault)?;
        }
        Swr { rt, base, off } => {
            mem.try_store_wr_translated(ctx, eff(ctx, base, off), ctx.r_u32(rt))
                .map_err(mem_fault)?;
        }
        Sc { rt, base, off } => {
            let a = eff(ctx, base, off);
            let v = ctx.r_u32(rt);
            Rdram::check_store_translation(ctx, a).map_err(mem_fault)?;
            if ctx.ll_bit() {
                mem.try_store_w_translated(ctx, a, v).map_err(mem_fault)?;
                ctx.set_r(rt, 1);
            } else {
                ctx.set_r(rt, 0);
            }
        }

        // --- 64-bit doubleword ALU immediate ---
        Daddi { rt, rs, imm } => {
            let v = (ctx.r_u64(rs) as i64)
                .checked_add(imm as i64)
                .ok_or_else(overflow_trap)? as u64;
            ctx.set_r(rt, v);
        }
        Daddiu { rt, rs, imm } => ctx.set_r(rt, ctx.r_u64(rs).wrapping_add(imm as i64 as u64)),

        // --- 64-bit doubleword ALU register ---
        Dadd { rd, rs, rt } => {
            let v = ctx
                .r_s64(rs)
                .checked_add(ctx.r_s64(rt))
                .ok_or_else(overflow_trap)? as u64;
            ctx.set_r(rd, v);
        }
        Daddu { rd, rs, rt } => ctx.set_r(rd, ctx.r_u64(rs).wrapping_add(ctx.r_u64(rt))),
        Dsub { rd, rs, rt } => {
            let v = ctx
                .r_s64(rs)
                .checked_sub(ctx.r_s64(rt))
                .ok_or_else(overflow_trap)? as u64;
            ctx.set_r(rd, v);
        }
        Dsubu { rd, rs, rt } => ctx.set_r(rd, ctx.r_u64(rs).wrapping_sub(ctx.r_u64(rt))),

        // --- 64-bit doubleword shifts ---
        Dsll { rd, rt, sa } => ctx.set_r(rd, ctx.r_u64(rt) << sa),
        Dsrl { rd, rt, sa } => ctx.set_r(rd, ctx.r_u64(rt) >> sa),
        Dsra { rd, rt, sa } => ctx.set_r(rd, (ctx.r_s64(rt) >> sa) as u64),
        Dsll32 { rd, rt, sa } => ctx.set_r(rd, ctx.r_u64(rt) << (sa as u32 + 32)),
        Dsrl32 { rd, rt, sa } => ctx.set_r(rd, ctx.r_u64(rt) >> (sa as u32 + 32)),
        Dsra32 { rd, rt, sa } => ctx.set_r(rd, (ctx.r_s64(rt) >> (sa as u32 + 32)) as u64),
        Dsllv { rd, rt, rs } => ctx.set_r(rd, ctx.r_u64(rt) << (ctx.r_u64(rs) & 63)),
        Dsrlv { rd, rt, rs } => ctx.set_r(rd, ctx.r_u64(rt) >> (ctx.r_u64(rs) & 63)),
        Dsrav { rd, rt, rs } => ctx.set_r(rd, (ctx.r_s64(rt) >> (ctx.r_u64(rs) & 63)) as u64),

        // --- 64-bit doubleword mult/div ---
        Dmult { rs, rt } => {
            let p = (ctx.r_s64(rs) as i128) * (ctx.r_s64(rt) as i128);
            ctx.lo = p as u64;
            ctx.hi = (p >> 64) as u64;
        }
        Dmultu { rs, rt } => {
            let p = (ctx.r_u64(rs) as u128) * (ctx.r_u64(rt) as u128);
            ctx.lo = p as u64;
            ctx.hi = (p >> 64) as u64;
        }
        Ddiv { rs, rt } => ctx.div_s64(ctx.r_s64(rs), ctx.r_s64(rt)),
        Ddivu { rs, rt } => ctx.div_u64(ctx.r_u64(rs), ctx.r_u64(rt)),

        // --- Doubleword loads ---
        Ld { rt, base, off } => {
            let v = mem
                .try_load_d_translated(ctx, eff(ctx, base, off))
                .map_err(mem_fault)?;
            ctx.set_r(rt, v);
        }
        Lld { rt, base, off } => {
            let a = eff(ctx, base, off);
            let v = mem.try_load_d_translated(ctx, a).map_err(mem_fault)?;
            ctx.set_r(rt, v);
            ctx.load_linked(a);
        }
        Ldl { rt, base, off } => {
            let v = mem
                .try_load_dl_translated(ctx, ctx.r(rt), eff(ctx, base, off))
                .map_err(mem_fault)?;
            ctx.set_r(rt, v);
        }
        Ldr { rt, base, off } => {
            let v = mem
                .try_load_dr_translated(ctx, ctx.r(rt), eff(ctx, base, off))
                .map_err(mem_fault)?;
            ctx.set_r(rt, v);
        }

        // --- Doubleword stores ---
        Sd { rt, base, off } => {
            mem.try_store_d_translated(ctx, eff(ctx, base, off), ctx.r_u64(rt))
                .map_err(mem_fault)?;
        }
        Sdl { rt, base, off } => {
            mem.try_store_dl_translated(ctx, eff(ctx, base, off), ctx.r_u64(rt))
                .map_err(mem_fault)?;
        }
        Sdr { rt, base, off } => {
            mem.try_store_dr_translated(ctx, eff(ctx, base, off), ctx.r_u64(rt))
                .map_err(mem_fault)?;
        }
        Scd { rt, base, off } => {
            let a = eff(ctx, base, off);
            let v = ctx.r_u64(rt);
            Rdram::check_store_translation(ctx, a).map_err(mem_fault)?;
            if ctx.ll_bit() {
                mem.try_store_d_translated(ctx, a, v).map_err(mem_fault)?;
                ctx.set_r(rt, 1);
            } else {
                ctx.set_r(rt, 0);
            }
        }

        // --- Modeled COP0/TLB management ---
        Mfc0 { rt, cop0d } => {
            ctx.set_r32(rt, read_cop0(ctx, cop0d, retired_before) as i32);
        }
        Dmfc0 { rt, cop0d } => ctx.set_r(rt, read_cop0(ctx, cop0d, retired_before)),
        Mtc0 { rt, cop0d } | Dmtc0 { rt, cop0d } => {
            ctx.write_cop0_64_interior(cop0d, ctx.r(rt), retired_before);
        }
        Tlbwi => ctx.tlbwi_record(),
        Tlbwr => ctx.tlbwr_record(),
        Tlbr => ctx.tlbr_read(),
        Tlbp => ctx.tlbp_probe(),
        ReservedCop0 { .. } => {}

        Cache { .. } => unreachable!("`Interp::straight` runs CACHE"),
        Sync => {}

        // ================================================================
        // COP1 / FPU. Routed through the SAME typed `RecompContext` accessors
        // and the SAME `crate::fpu` soft-float shim the AOT bank lane emits, so
        // the two lanes produce bit-identical FPU results (FCSR.RM, IEEE flags,
        // canonical NaN, FR-mode register addressing, and the ExcCode-15
        // enabled/unmaskable-exception trap are all shared). Every `ctx.fpu_*`
        // arithmetic helper returns `true` when an enabled/unmaskable FP
        // exception trapped (destination left unwritten); that maps to the
        // `fpu_trap()` ExcCode-15 fault, exactly as `emit_bank_fpu_trap` does.
        // ================================================================

        // GPR <-> FPR moves.
        Mfc1 { rt, fs } => ctx.set_r32(rt, ctx.f_bits(fs) as i32),
        Mtc1 { rt, fs } => ctx.set_f_bits(fs, ctx.r_u32(rt)),
        Dmfc1 { rt, fs } => ctx.set_r(rt, ctx.d_transfer_bits(fs)),
        Dmtc1 { rt, fs } => ctx.set_d_transfer_bits(fs, ctx.r_u64(rt)),
        Cfc1 { rt, fs } => {
            let v = ctx.read_fcr(fs);
            ctx.set_r32(rt, v as i32);
        }
        Ctc1 { rt, fs } => {
            ctx.write_fcr(fs, ctx.r_u32(rt));
            if fs == 31 && ctx.fcsr_exception_pending() {
                return Err(fpu_trap());
            }
        }
        Mfc2 { rt, .. } | Cfc2 { rt, .. } => ctx.set_r32(rt, ctx.cop2_latch as i32),
        Dmfc2 { rt, .. } => ctx.set_r(rt, ctx.cop2_latch),
        Mtc2 { rt, .. } | Dmtc2 { rt, .. } | Ctc2 { rt, .. } => ctx.cop2_latch = ctx.r(rt),
        CEqS { fs, ft } => ctx.try_fpu_compare_s(fs, ft, 2).map_err(|_| fpu_trap())?,
        CLtS { fs, ft } => ctx.try_fpu_compare_s(fs, ft, 12).map_err(|_| fpu_trap())?,
        CLeS { fs, ft } => ctx.try_fpu_compare_s(fs, ft, 14).map_err(|_| fpu_trap())?,
        CEqD { fs, ft } => ctx.try_fpu_compare_d(fs, ft, 2).map_err(|_| fpu_trap())?,
        CLtD { fs, ft } => ctx.try_fpu_compare_d(fs, ft, 12).map_err(|_| fpu_trap())?,
        CLeD { fs, ft } => ctx.try_fpu_compare_d(fs, ft, 14).map_err(|_| fpu_trap())?,
        CCondS { fs, ft, cond } => ctx
            .try_fpu_compare_s(fs, ft, cond)
            .map_err(|_| fpu_trap())?,
        CCondD { fs, ft, cond } => ctx
            .try_fpu_compare_d(fs, ft, cond)
            .map_err(|_| fpu_trap())?,
        CvtSW { fd, fs } => {
            let value = ctx.try_cvt_s_w_bits(fs).map_err(|_| fpu_trap())?;
            ctx.set_fd_bits(fd, value);
        }
        CvtDW { fd, fs } => {
            let value = ctx.try_cvt_d_w_bits(fs).map_err(|_| fpu_trap())?;
            ctx.set_d_bits(fd, value);
        }
        CvtSL { fd, fs } => {
            let value = ctx.try_cvt_s_l_bits(fs).map_err(|_| fpu_trap())?;
            ctx.set_fd_bits(fd, value);
        }
        CvtDL { fd, fs } => {
            let value = ctx.try_cvt_d_l_bits(fs).map_err(|_| fpu_trap())?;
            ctx.set_d_bits(fd, value);
        }
        CvtDS { fd, fs } => {
            let value = ctx.try_cvt_d_s_bits(fs).map_err(|_| fpu_trap())?;
            ctx.set_d_bits(fd, value);
        }
        CvtSD { fd, fs } => {
            let value = ctx.try_cvt_s_d_bits(fs).map_err(|_| fpu_trap())?;
            ctx.set_fd_bits(fd, value);
        }
        CvtWS { fd, fs } => convert_fpu_i32(ctx, fd, fs, true, None).map_err(|_| fpu_trap())?,
        CvtWD { fd, fs } => convert_fpu_i32(ctx, fd, fs, false, None).map_err(|_| fpu_trap())?,
        CvtLS { fd, fs } => convert_fpu_i64(ctx, fd, fs, true, None).map_err(|_| fpu_trap())?,
        CvtLD { fd, fs } => convert_fpu_i64(ctx, fd, fs, false, None).map_err(|_| fpu_trap())?,
        RoundWS { fd, fs } => {
            convert_fpu_i32(ctx, fd, fs, true, Some(0)).map_err(|_| fpu_trap())?
        }
        RoundWD { fd, fs } => {
            convert_fpu_i32(ctx, fd, fs, false, Some(0)).map_err(|_| fpu_trap())?
        }
        RoundLS { fd, fs } => {
            convert_fpu_i64(ctx, fd, fs, true, Some(0)).map_err(|_| fpu_trap())?
        }
        RoundLD { fd, fs } => {
            convert_fpu_i64(ctx, fd, fs, false, Some(0)).map_err(|_| fpu_trap())?
        }
        TruncWS { fd, fs } => {
            convert_fpu_i32(ctx, fd, fs, true, Some(1)).map_err(|_| fpu_trap())?
        }
        TruncWD { fd, fs } => {
            convert_fpu_i32(ctx, fd, fs, false, Some(1)).map_err(|_| fpu_trap())?
        }
        TruncLS { fd, fs } => {
            convert_fpu_i64(ctx, fd, fs, true, Some(1)).map_err(|_| fpu_trap())?
        }
        TruncLD { fd, fs } => {
            convert_fpu_i64(ctx, fd, fs, false, Some(1)).map_err(|_| fpu_trap())?
        }
        CeilWS { fd, fs } => convert_fpu_i32(ctx, fd, fs, true, Some(2)).map_err(|_| fpu_trap())?,
        CeilWD { fd, fs } => {
            convert_fpu_i32(ctx, fd, fs, false, Some(2)).map_err(|_| fpu_trap())?
        }
        CeilLS { fd, fs } => convert_fpu_i64(ctx, fd, fs, true, Some(2)).map_err(|_| fpu_trap())?,
        CeilLD { fd, fs } => {
            convert_fpu_i64(ctx, fd, fs, false, Some(2)).map_err(|_| fpu_trap())?
        }
        FloorWS { fd, fs } => {
            convert_fpu_i32(ctx, fd, fs, true, Some(3)).map_err(|_| fpu_trap())?
        }
        FloorWD { fd, fs } => {
            convert_fpu_i32(ctx, fd, fs, false, Some(3)).map_err(|_| fpu_trap())?
        }
        FloorLS { fd, fs } => {
            convert_fpu_i64(ctx, fd, fs, true, Some(3)).map_err(|_| fpu_trap())?
        }
        FloorLD { fd, fs } => {
            convert_fpu_i64(ctx, fd, fs, false, Some(3)).map_err(|_| fpu_trap())?
        }

        Lwc1 { .. } | Swc1 { .. } | Ldc1 { .. } | Sdc1 { .. } => {
            unreachable!("COP1 transfers execute at the alignment guard")
        }

        // Single-precision arithmetic (shim; may trap ExcCode 15).
        AddS { fd, fs, ft } if ctx.fpu_add_s(fd, fs, ft) => return Err(fpu_trap()),
        AddS { .. } => {}
        SubS { fd, fs, ft } if ctx.fpu_sub_s(fd, fs, ft) => return Err(fpu_trap()),
        SubS { .. } => {}
        MulS { fd, fs, ft } if ctx.fpu_mul_s(fd, fs, ft) => return Err(fpu_trap()),
        MulS { .. } => {}
        DivS { fd, fs, ft } if ctx.fpu_div_s(fd, fs, ft) => return Err(fpu_trap()),
        DivS { .. } => {}
        AbsS { fd, fs } if ctx.fpu_abs_s(fd, fs) => return Err(fpu_trap()),
        AbsS { .. } => {}
        NegS { fd, fs } if ctx.fpu_neg_s(fd, fs) => return Err(fpu_trap()),
        NegS { .. } => {}
        SqrtS { fd, fs } if ctx.fpu_sqrt_s(fd, fs) => return Err(fpu_trap()),
        SqrtS { .. } => {}

        // Double-precision arithmetic (shim; may trap ExcCode 15).
        AddD { fd, fs, ft } if ctx.fpu_add_d(fd, fs, ft) => return Err(fpu_trap()),
        AddD { .. } => {}
        SubD { fd, fs, ft } if ctx.fpu_sub_d(fd, fs, ft) => return Err(fpu_trap()),
        SubD { .. } => {}
        MulD { fd, fs, ft } if ctx.fpu_mul_d(fd, fs, ft) => return Err(fpu_trap()),
        MulD { .. } => {}
        DivD { fd, fs, ft } if ctx.fpu_div_d(fd, fs, ft) => return Err(fpu_trap()),
        DivD { .. } => {}
        AbsD { fd, fs } if ctx.fpu_abs_d(fd, fs) => return Err(fpu_trap()),
        AbsD { .. } => {}
        NegD { fd, fs } if ctx.fpu_neg_d(fd, fs) => return Err(fpu_trap()),
        NegD { .. } => {}
        SqrtD { fd, fs } if ctx.fpu_sqrt_d(fd, fs) => return Err(fpu_trap()),
        SqrtD { .. } => {}
        // MOV.S copies the high word too (nemu64-test
        // `UpperBitsOf32BitOperationFull`).
        MovS { fd, fs } | MovD { fd, fs } => ctx.set_d_bits(fd, ctx.fs_d_bits(fs)),

        ReservedCop1 { .. } => {
            ctx.fpu_reserved();
            return Err(fpu_trap());
        }

        // Conversions — mirror the AOT emit arms exactly (same casts, same
        // `fpu_to_i32`/`i64` rounding through FCSR.RM or the fixed mode).
        // ================================================================
        // Out of scope for this slice — a loud typed unsupported fault naming
        // the opcode, mirroring the AOT lane's host `panic!` for the same
        // words. COP2/TLB/exceptions are the named next frontier
        // (docs/UNIVERSAL-RUNTIME-PLAN.md, U4). Nothing here is a silent nop.
        // ================================================================
        _ => return Err(unsupported()),
    }
    Ok(())
}

#[cfg(all(test, feature = "dev-interpreter"))]
mod tests;
