//! The typed Rust emitter: a decoded MIPS function -> one Rust `fn` body that
//! operates on the typed [`crate::runtime::RecompContext`] + [`crate::runtime::Rdram`].
//!
//! # Structure (mirrors N64Recomp, emits Rust not C)
//!
//! N64Recomp emits one C function per MIPS function, with `goto L_XXXX` labels
//! at every branch target and the delay-slot instruction duplicated into the
//! taken path (see `recompilation.cpp::process_instruction`). C `goto` has no
//! safe Rust equivalent, so we emit the same control-flow graph as a
//! **labelled dispatch loop**:
//!
//! ```text
//! let mut pc = <entry>;
//! 'run: loop { match pc {
//!     0x…00 => { <ops> ; pc = 0x…04; }          // straight-line fall-through
//!     0x…10 => { <ops> ;                          // a branch site:
//!         <delay-slot ops>                         //   delay slot runs first
//!         if <cond> { pc = 0x…40; } else { pc = 0x…18; }
//!     }
//!     0x…44 => { <ops> ; return; }               // jr $ra
//!     _ => unreachable!(),
//! } }
//! ```
//!
//! Every basic-block boundary (a branch target, or the instruction after a
//! branch) starts a new `match` arm keyed by the instruction's vram. This is
//! the delay-slot rule made explicit: the branch arm executes the delay slot,
//! then assigns `pc`, so the delay slot always runs exactly once regardless of
//! whether the branch is taken. Branch-likely ops put the delay slot only in
//! the taken assignment.
//!
//! The emitted code contains **no `unsafe`, no pointer casts** — only typed
//! `RecompContext`/`Rdram` method calls. That is the property `-rs` exists
//! to guarantee.

use fn64_cpu_runtime::decoder::{decode, Instruction, Reg};
use fn64_cpu_runtime::execution::{BankId, BankWordKind, UnbackedFetchRegion};
use fn64_cpu_runtime::runtime::Cop0ReadSource;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// One MIPS function to recompile: its name, its start vram, and its words
/// (big-endian instruction words already read into `u32`s).
pub struct FuncInput<'a> {
    pub name: &'a str,
    pub vram: u32,
    pub words: &'a [u32],
}

/// One immutable executable interval for the arbitrary-PC block lane.
pub struct BankInput<'a> {
    pub name: &'a str,
    pub bank: BankId,
    pub vram: u32,
    pub words: &'a [u32],
}

/// One compile-sized slice of a contiguous immutable bank.
///
/// `words` contains every owned entry word followed by at most one lookahead
/// word. The lookahead is never admitted as an entry in this runner; it exists
/// only so a control transfer in the final owned word can execute its
/// architectural delay slot. The adjacent shard owns that word as an ordinary
/// direct entry, preserving the distinction between "executed as a delay
/// instruction" and "fetched as a control instruction".
pub struct DenseBankShardInput<'a> {
    pub name: &'a str,
    pub bank: BankId,
    pub image_vram_start: u32,
    pub image_vram_end: u32,
    /// The complete native artifact interval. Transfers inside it retain this
    /// shard's `BankId`; transfers elsewhere in the logical image must return
    /// through the active-generation resolver because another artifact owns
    /// that PC.
    pub artifact_vram_start: u32,
    pub artifact_vram_end: u32,
    pub shard_vram_start: u32,
    pub words: &'a [u32],
    pub delay_lookahead: Option<u32>,
    /// Fail before executing a word whose live RDRAM bytes no longer match
    /// this immutable artifact. Production whole-image shards enable this;
    /// compile-only generic emitter probes may leave code out of guest memory.
    pub verify_live_words: bool,
}

/// How a bank runner lowers a link call (`JAL`, `BLTZAL` family) whose
/// destination is known when the runner is emitted.
///
/// Every bank emitter takes this explicitly. An emit-time default once turned
/// in-bank calls to host-bound libultra routines into direct guest transfers
/// in the field image, while the dynamic lane called the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkCallLowering<'a> {
    /// Except for unbacked fetch targets, link calls exit through
    /// [`crate::BlockExit::ResolveCall`], so the runtime
    /// chooses host or guest from the bindings it holds at that moment. Any
    /// image that runs beside a runtime host catalog must use this: the
    /// runtime, not the emitter, owns those bindings.
    RuntimeResolved,
    /// The image runs with these host destinations fixed for its whole life
    /// (empty when it runs with no host catalog at all). A listed destination
    /// exits [`crate::BlockExit::HostCall`]; any other destination inside the
    /// image transfers directly.
    Pinned(&'a [u32]),
}

impl LinkCallLowering<'_> {
    fn pinned_host(self, target: u32) -> bool {
        matches!(self, Self::Pinned(hosts) if hosts.contains(&target))
    }

    /// Whether this link call must leave the runner as a call rather than as
    /// a plain (possibly direct) transfer.
    fn exits_as_call(self, target: u32) -> bool {
        self == Self::RuntimeResolved || self.pinned_host(target)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenseEmitError {
    EmptyShard,
    UnalignedGeometry,
    ShardOutsideImage,
    AddressOverflow,
    MissingArchitecturalDelayWord { pc: u32 },
}

/// Compact, bank-local classification table for every aligned word. The
/// table is intentionally independent of function boundaries and can be
/// queried by an arbitrary guest PC without a generated match expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BankWordCatalog {
    base: u32,
    words: Vec<BankWordKind>,
}

/// Run-length encoded view of a bank classification.  The decoder still
/// classifies every word, but the dispatcher stores only transitions between
/// classes rather than one host-language arm per PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BankWordRun {
    pub first_word: u32,
    pub len: u32,
    pub kind: BankWordKind,
}

impl BankWordCatalog {
    /// Build the compact transition list used by table-backed dispatch.
    pub fn runs(&self) -> Vec<BankWordRun> {
        let mut runs: Vec<BankWordRun> = Vec::new();
        for (index, &kind) in self.words.iter().enumerate() {
            let index = index as u32;
            if let Some(last) = runs.last_mut() {
                if last.kind == kind && last.first_word + last.len == index {
                    last.len += 1;
                    continue;
                }
            }
            runs.push(BankWordRun {
                first_word: index,
                len: 1,
                kind,
            });
        }
        runs
    }

    /// Resolve a PC through the compact run list.  `None` means unaligned or
    /// outside the admitted bank; it never turns a bounding-range hole into
    /// executable code.
    pub fn kind_at_compact(&self, pc: u32) -> Option<BankWordKind> {
        let offset = pc.checked_sub(self.base)?;
        if !offset.is_multiple_of(4) {
            return None;
        }
        let word = offset / 4;
        self.runs()
            .into_iter()
            .find(|run| word >= run.first_word && word < run.first_word + run.len)
            .map(|run| run.kind)
    }
}

impl BankWordCatalog {
    pub fn new(base: u32, words: &[u32]) -> Self {
        assert!(base.is_multiple_of(4), "catalog base must be aligned");
        Self {
            base,
            words: classify_bank_words(words),
        }
    }

    pub const fn base(&self) -> u32 {
        self.base
    }

    pub fn len(&self) -> usize {
        self.words.len()
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    pub fn kind_at(&self, pc: u32) -> Option<BankWordKind> {
        let offset = pc.checked_sub(self.base)?;
        if !offset.is_multiple_of(4) {
            return None;
        }
        self.words.get((offset / 4) as usize).copied()
    }
}

/// Classify every aligned word without generating one host-language arm per
/// address. The resulting compact catalog is the input to the universal
/// table-backed dispatcher and keeps code/data/decoder gaps explicit.
pub fn classify_bank_words(words: &[u32]) -> Vec<BankWordKind> {
    words
        .iter()
        .copied()
        .map(decode)
        .map(|instruction| {
            if instruction.is_unassigned_encoding() {
                BankWordKind::Unknown
            } else if instruction.has_delay_slot() {
                BankWordKind::ControlTransfer
            } else {
                BankWordKind::Straight
            }
        })
        .collect()
}

/// One disjoint proven-code span in a sparse executable bank.
pub struct BankBlockInput<'a> {
    pub vram: u32,
    pub words: &'a [u32],
}

/// Function-boundary-independent bank input containing only admitted code
/// spans. Addresses in holes are never decoded or emitted.
pub struct SparseBankInput<'a> {
    pub name: &'a str,
    pub bank: BankId,
    pub blocks: &'a [BankBlockInput<'a>],
    /// As [`DenseBankShardInput::verify_live_words`]. A bank that a host runs
    /// sets it, a probe may leave its code out of guest memory.
    pub verify_live_words: bool,
}

/// How an inter-function control transfer (a `JAL`/`J` whose target lands
/// *outside* the current function) is emitted.
///
/// This is the ELF/symbol-table front-end's decision, mirroring N64Recomp's
/// `resolve_jal` (`recompilation.cpp`): a `JAL 0xNNN` whose target vram is a
/// known function symbol becomes a **direct Rust call** to that named `fn`,
/// which is what makes the output a whole-*program* recompile with real
/// cross-function calls rather than a bag of per-function `lookup()` stubs.
///
/// - [`CallTarget::Direct`] — the target is a uniquely-known function; emit a
///   direct `name(ctx, mem)` call (N64Recomp's `JalResolutionResult::Match`).
/// - [`CallTarget::Indirect`] — the target is unknown, ambiguous, or the call
///   is register-indirect; emit a runtime `lookup(addr)(ctx, mem)` dispatch
///   (N64Recomp's `Ambiguous`/`NoMatch`/`LOOKUP_FUNC`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallTarget {
    /// A direct call to the named recompiled function.
    Direct(String),
    /// A runtime-dispatched call (address resolved at run time).
    Indirect,
}

/// Resolves a jump/call target vram to how it should be emitted. Implemented by
/// the symbol-table front-end ([`crate::module::SymbolTable`]); the default
/// [`NullResolver`] resolves nothing (everything indirect), which reproduces
/// the per-function foundation behaviour exactly.
pub trait CallResolver {
    /// Resolve an absolute (already-computed) call target vram. `Some(name)`
    /// yields a direct call; `None` (the default) yields an indirect lookup.
    fn resolve(&self, target_vram: u32) -> CallTarget {
        let _ = target_vram;
        CallTarget::Indirect
    }
}

/// The trivial resolver: never resolves a name, so every `JAL`/`J` target is an
/// indirect `lookup()`. This is what [`emit_function`] uses, preserving the
/// per-function foundation output byte-for-byte.
pub struct NullResolver;
impl CallResolver for NullResolver {}

/// Emit a complete Rust module: the `fn <name>` plus a doc header. The emitted
/// function has signature `fn <name>(ctx: &mut RecompContext, mem: &mut Rdram)`.
///
/// Indirect calls (`jal`/`jalr`/`jr $t` tail calls) are emitted as a call
/// through a supplied dispatch closure; for this foundation slice we emit them
/// as a `lookup(target)(ctx, mem)` call so the shape is proven, matching
/// N64Recomp's `LOOKUP_FUNC`. Straight-line leaf functions (the oracle target)
/// need none of that.
///
/// This is the per-function entry point: every `JAL`/`J` inter-function target
/// is emitted as an indirect `lookup()`. To resolve targets to direct named
/// calls (the whole-program front-end), use [`emit_function_resolved`].
pub fn emit_function(func: &FuncInput) -> String {
    emit_function_resolved(func, &NullResolver)
}

/// Emit one function, resolving inter-function `JAL`/`J` targets through
/// `resolver`. A [`CallTarget::Direct`] target becomes a direct
/// `name(ctx, mem)` call (or, for `J`, a direct tail call `name(ctx, mem);
/// return;`); a [`CallTarget::Indirect`] target keeps the `lookup(addr)`
/// runtime dispatch. This is the codegen half of the symbol-table front-end.
pub fn emit_function_resolved(func: &FuncInput, resolver: &dyn CallResolver) -> String {
    let base = func.vram;
    let words = func.words;

    // 1. Decode every word.
    let instrs: Vec<Instruction> = words.iter().map(|&w| decode(w)).collect();

    // 2. Find all basic-block leaders: the entry, every branch/jump target
    //    that lands inside this function, and every instruction that follows a
    //    branch (fall-through target). This is the CFG-leader set that decides
    //    which vrams get their own `match` arm.
    let mut leaders: BTreeSet<u32> = BTreeSet::new();
    leaders.insert(base);
    let func_end = base + (words.len() as u32) * 4;
    for (i, instr) in instrs.iter().enumerate() {
        let vram = base + (i as u32) * 4;
        if let Some(target) = branch_target(instr, vram) {
            if target >= base && target < func_end {
                leaders.insert(target);
            }
        }
        if instr.has_delay_slot() {
            // The instruction two words down (after the delay slot) is a
            // fall-through leader.
            let after = vram + 8;
            if after >= base && after < func_end {
                leaders.insert(after);
            }
        }
    }

    // A register-indirect `jr` may be a compiler-generated local jump table.
    // Its targets are data, not immediates in the instruction stream, so the
    // static pass above cannot discover them. The dispatcher below accepts any
    // in-function target; give every aligned instruction address an arm when
    // such a transfer exists so that promise is true. OoT's
    // AudioSeq_SequenceChannelProcessScript jumps to 0x800C0898, which is a
    // straight-line instruction and therefore was not otherwise a leader.
    if instrs
        .iter()
        .any(|instr| matches!(instr, Instruction::Jr { rs } if *rs != 31))
    {
        leaders.extend((0..words.len()).map(|i| base + (i as u32) * 4));
    }

    // 3. Emit.
    let mut out = String::new();
    let _ = writeln!(
        out,
        "// Recompiled from MIPS function `{}` @ {:#010X} ({} instructions).",
        func.name,
        base,
        words.len()
    );
    let _ = writeln!(
        out,
        "// Emitted by fn64-cpu-runtime (typed Rust, no unsafe)."
    );
    // A leaf function may not touch memory (or, degenerately, registers); the
    // fixed ABI signature keeps both params, so allow the unused-var lint per
    // function rather than second-guessing which params a body references.
    let _ = writeln!(out, "#[allow(unused_variables)]");
    let _ = writeln!(
        out,
        "pub fn {}(ctx: &mut RecompContext, mem: &mut Rdram) {{",
        func.name
    );
    let _ = writeln!(
        out,
        "    fn64_cpu_runtime::notify_function_entry(fn64_cpu_runtime::TranslatedFunctionIdentity::new({base:#010X}, {:?}));",
        func.name
    );
    let _ = writeln!(out, "    let mut pc: u32 = {:#010X};", base);
    let _ = writeln!(out, "    'run: loop {{ match pc {{");

    let mut arm = FunctionArm::default();
    let mut i = 0;
    while i < instrs.len() {
        let vram = base + (i as u32) * 4;
        if leaders.contains(&vram) {
            arm = FunctionArm::default();
            let _ = writeln!(out, "        {:#010X} => {{", vram);
        }

        let instr = instrs[i];
        // Emit the original instruction as a comment (N64Recomp does this too).
        let _ = writeln!(out, "            // {:#010X}: {:?}", vram, instr);

        if instr.has_delay_slot() {
            // The next word is the delay slot. Emit the control transfer,
            // which consumes the delay slot.
            let delay = instrs.get(i + 1).copied();
            let delay_vram = vram + 4;
            emit_control_transfer(
                &mut out, instr, vram, delay, delay_vram, base, func_end, resolver,
            );
            let _ = writeln!(out, "        }}");

            // A branch may target another branch's delay-slot address. The
            // delay instruction is duplicated in N64Recomp's emitted C at the
            // target label (the ordinary execution path also executes it as
            // the parent's delay slot). Give that address its own arm too;
            // the parent's post-delay address is always a leader.
            if leaders.contains(&delay_vram) {
                let _ = writeln!(out, "        {delay_vram:#010X} => {{");
                if let Some(delay_instr) = delay {
                    let _ = writeln!(out, "            // {delay_vram:#010X}: {delay_instr:?}");
                    FunctionArm::default().emit_word(&mut out, delay_instr, delay_vram, false);
                }
                let _ = writeln!(out, "            pc = {:#010X};", delay_vram + 4);
                let _ = writeln!(out, "        }}");
            }

            // Skip the delay-slot word; its normal execution was handled by
            // the transfer, and any independently reachable copy is above.
            i += 2;
            continue;
        } else {
            arm.emit_word(&mut out, instr, vram, false);
        }

        // Fall-through: if the NEXT instruction starts a new block, close this
        // arm with an explicit `pc =` assignment to it. Otherwise let the arm
        // continue straight-lining into the next instruction.
        let next_vram = vram + 4;
        let next_is_leader = leaders.contains(&next_vram) && next_vram < func_end;
        if next_is_leader {
            let _ = writeln!(out, "            pc = {:#010X};", next_vram);
            let _ = writeln!(out, "        }}");
        } else if next_vram >= func_end {
            // This straight-line instruction is the LAST word of the function.
            // Usually that is padding after a `jr $ra` and the arm is genuinely
            // unreachable — but not always: a function can END mid-flow and run
            // straight on into its successor, which is what a fallthrough split
            // in the symbol map looks like. WM2000's `func_80120B28` (size
            // 0x5C) ends on a plain `sw` and continues into `func_80120B84`.
            //
            // Assigning `pc = next_vram` sends both cases into the `_ =>`
            // catch-all, which aborts the reachable one with "jumped to
            // unmapped vram". Emit the resolved successor as a tail call
            // instead; an unknown successor still goes to `lookup`, which traps
            // with the exact vram rather than guessing.
            match resolver.resolve(next_vram) {
                CallTarget::Direct(name) => {
                    let _ = writeln!(
                        out,
                        "            call_host_or_recompiled({next_vram:#010X}, {name}, ctx, mem); return;"
                    );
                }
                CallTarget::Indirect => {
                    // Unknown OR bank-ambiguous. `lookup` is the right seam for
                    // both: it consults residency for a banked vram and traps
                    // by name for a genuinely unknown one. WM2000's
                    // `func_80120B84` is claimed by two overlay banks, so it is
                    // absent from the flat table and only `lookup` can pick the
                    // resident body. Falling back to `pc =` here would abort in
                    // the `_ =>` arm even though the successor exists.
                    let _ = writeln!(
                        out,
                        "            lookup({next_vram:#010X})(ctx, mem); return;"
                    );
                }
            }
            let _ = writeln!(out, "        }}");
        }
        i += 1;
    }

    let _ = writeln!(
        out,
        "        _ => unreachable!(\"jumped to unmapped vram {{:#X}}\", pc),"
    );
    let _ = writeln!(out, "    }} }}");
    let _ = writeln!(out, "}}");
    out
}

/// Emit a bank-qualified runner that accepts every aligned instruction as an
/// entry and executes until the next control transfer.
///
/// Unlike [`emit_function`], this mode does not need or trust function
/// boundaries. Every instruction has a dispatch arm. Straight-line execution
/// stays in the local loop; a branch/jump executes its delay slot and returns a
/// typed [`crate::BlockExit`] to the outer dispatcher. Targets inside this
/// immutable interval are already proven bank-qualified; computed or outside
/// targets remain [`crate::BlockExit::ResolveTransfer`] until the active
/// mapping layer resolves them.
///
/// A pinned host destination's JAL executes its delay slot, records `$ra`, and
/// returns [`crate::BlockExit::HostCall`] with the exact bank-qualified resume
/// PC instead of asking the executable mapping to pretend host code is a guest
/// bank.
pub fn emit_bank_runner(bank: &BankInput<'_>, calls: LinkCallLowering<'_>) -> String {
    let image_end = bank
        .vram
        .checked_add(
            u32::try_from(bank.words.len())
                .expect("bank instruction count exceeds u32")
                .checked_mul(4)
                .expect("bank byte length exceeds u32"),
        )
        .expect("bank virtual interval exceeds u32");
    emit_dense_bank_runner_inner(
        bank.name, bank.bank, bank.vram, image_end, bank.vram, image_end, bank.vram, bank.words,
        None, false, calls, true, false, None, TurnClock::PLAY, &[],
    )
    .unwrap_or_else(|error| match error {
        DenseEmitError::MissingArchitecturalDelayWord { pc } => panic!(
            "bank {} ends with control transfer at {pc:#010X} and omits its delay slot",
            bank.bank
        ),
        _ => panic!("invalid dense bank {}: {error:?}", bank.bank),
    })
}

/// Emit one compile-sized dense shard without a registration helper.
/// Every owned aligned word is a valid direct entry. A single non-owned
/// lookahead word may supply the delay instruction for the final owned word.
pub fn emit_dense_bank_shard_runner_function(
    shard: &DenseBankShardInput<'_>,
    calls: LinkCallLowering<'_>,
) -> Result<String, DenseEmitError> {
    TurnClock::PLAY.dense(shard, calls)
}

impl TurnClock {
    pub fn dense(
        self,
        shard: &DenseBankShardInput<'_>,
        calls: LinkCallLowering<'_>,
    ) -> Result<String, DenseEmitError> {
        emit_dense_bank_runner_inner(
            shard.name,
            shard.bank,
            shard.image_vram_start,
            shard.image_vram_end,
            shard.artifact_vram_start,
            shard.artifact_vram_end,
            shard.shard_vram_start,
            shard.words,
            shard.delay_lookahead,
            false,
            calls,
            false,
            shard.verify_live_words,
            None,
            self,
            &[],
        )
    }
}

/// Variant of [`emit_dense_bank_shard_runner_function`] that preserves whether
/// the word immediately preceding `shard.shard_vram_start` within the same
/// block had an architectural delay slot. That keeps arbitrary within-block
/// shard splits invariant to whether a back-to-back control-in-delay-slot word
/// lands at `index == 0` of a follow-on shard or inside an unsplit shard.
pub fn emit_dense_bank_shard_runner_function_with_delay_predecessor(
    shard: &DenseBankShardInput<'_>,
    preceding_word_has_delay_slot: bool,
    calls: LinkCallLowering<'_>,
) -> Result<String, DenseEmitError> {
    emit_dense_bank_shard_runner_function_with_guarded_exits(
        shard,
        preceding_word_has_delay_slot,
        calls,
        &[],
    )
}

/// Variant of [`emit_dense_bank_shard_runner_function_with_delay_predecessor`]
/// that lowers every static direct transfer targeting an address in
/// `guarded_unmapped_targets` to a fail-closed
/// [`fn64_cpu_runtime::CpuFaultKind::GuardedUnmappedTransfer`] exit at the
/// post-delay architectural boundary, while keeping the real guest guard load,
/// branch, and delay slot executing natively.
pub fn emit_dense_bank_shard_runner_function_with_guarded_exits(
    shard: &DenseBankShardInput<'_>,
    preceding_word_has_delay_slot: bool,
    calls: LinkCallLowering<'_>,
    guarded_unmapped_targets: &[u32],
) -> Result<String, DenseEmitError> {
    emit_dense_bank_runner_inner(
        shard.name,
        shard.bank,
        shard.image_vram_start,
        shard.image_vram_end,
        shard.artifact_vram_start,
        shard.artifact_vram_end,
        shard.shard_vram_start,
        shard.words,
        shard.delay_lookahead,
        preceding_word_has_delay_slot,
        calls,
        false,
        shard.verify_live_words,
        None,
        TurnClock::PLAY,
        guarded_unmapped_targets,
    )
}

/// The turn entered at one word of a shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FixedTurn {
    /// How many words it retires. Zero refuses the entry.
    pub words: u8,
    /// Refuse the entry while Status.CU1 is clear.
    pub needs_cop1: bool,
    /// Refuse the entry unless the word behind the turn is the compiled one.
    pub checks_next: bool,
}

impl FixedTurn {
    /// Set in the emitted table for `needs_cop1`. A turn is at most 64 words.
    const COP1: u8 = 0x80;

    fn encode(self) -> u8 {
        debug_assert!(self.words < Self::COP1);
        self.words | if self.needs_cop1 { Self::COP1 } else { 0 }
    }
}

/// Variant of [`emit_dense_bank_shard_runner_function`] for a shard whose turn
/// lengths are fixed: the turn entered at word `k` retires `turns[k].words`, a
/// delay slot in `delay_lookahead` included, unless the host interrupts it.
///
/// The runner checks all words before the turn starts, with the word behind
/// them for a turn that `checks_next`. After each load or store it checks
/// whether a write could have changed the remaining words and compares them
/// again if needed, as the dynamic lane does. It refuses an entry without a
/// turn and every entry outside kernel mode, where the dynamic lane takes an
/// address error on the fetch.
pub(crate) fn emit_dense_bank_shard_runner_function_with_turns(
    shard: &DenseBankShardInput<'_>,
    turns: &[FixedTurn],
    clock: TurnClock,
    calls: LinkCallLowering<'_>,
) -> Result<String, DenseEmitError> {
    assert_eq!(turns.len(), shard.words.len(), "one turn length per word");
    assert!(shard.verify_live_words, "fixed turns verify live words");
    emit_dense_bank_runner_inner(
        shard.name,
        shard.bank,
        shard.image_vram_start,
        shard.image_vram_end,
        shard.artifact_vram_start,
        shard.artifact_vram_end,
        shard.shard_vram_start,
        shard.words,
        shard.delay_lookahead,
        false,
        calls,
        false,
        true,
        Some(turns),
        clock,
        &[],
    )
}

const VERIFY_WORD_FN: &str = r#"    #[inline]
    fn verify_word(bank: BankId, mem: &Rdram, pc: u32, expected: u32, fault_at: u32) -> Result<(), BlockExit> {
        fn64_cpu_runtime::verify_precompiled_instruction_word(bank, GuestPc::new(pc), expected, mem)
            .map_err(|miss| BlockExit::ImageChanged { at: ExecutionKey::new(bank, GuestPc::new(fault_at)), miss })
    }
"#;

/// Verify the slot of the branch at `vram` before the branch does anything. A
/// likely branch that is not taken never runs it.
fn emit_slot_word_check(out: &mut String, branch: Instruction, vram: u32, slot_word: u32) {
    let check = format!(
        "if let Err(exit) = verify_word(expected_bank, mem, {:#010X}, {slot_word:#010X}, {vram:#010X}) {{ break 'turn exit; }}",
        vram + 4
    );
    if branch.is_branch_likely() {
        let condition = branch_condition(&branch).expect("likely branch has condition");
        let _ = writeln!(out, "            if {condition} {{");
        let _ = writeln!(out, "                {check}");
        let _ = writeln!(out, "            }}");
    } else {
        let _ = writeln!(out, "            {check}");
    }
}

/// How the arm of one straight instruction can go on in a fixed-turn runner.
#[derive(Clone, Copy, Default)]
struct TurnArm {
    /// A turn enters or falls through to it. A delay slot runs in its
    /// branch's arm.
    reached: bool,
    ends: bool,
    continues: bool,
}

fn turn_arms(instrs: &[Instruction], turns: &[FixedTurn]) -> Vec<TurnArm> {
    let mut arms = vec![TurnArm::default(); instrs.len()];
    for (entry, turn) in turns.iter().map(|turn| turn.words).enumerate() {
        for step in 0..usize::from(turn) {
            let arm = &mut arms[entry + step];
            arm.reached = true;
            if instrs[entry + step].has_delay_slot() {
                break;
            }
            let last = step + 1 == usize::from(turn);
            arm.ends |= last;
            arm.continues |= !last;
        }
    }
    arms
}

/// Straight-line instructions whose bank-runner emission unconditionally exits
/// via `finish!` (no fallthrough to `vram + 4` is reachable).
fn is_unconditional_straight_exit(instr: Instruction) -> bool {
    matches!(
        instr,
        Instruction::Eret
            | Instruction::Syscall { .. }
            | Instruction::Break { .. }
            | Instruction::Unknown { .. }
            | Instruction::Cop2Op { .. }
    )
}

/// Emit a contiguous fallthrough segment of aligned instruction addresses as an
/// acyclic binary-split tree (`if pc <= mid { left } right`).
///
/// Precondition: `pc` is 4-byte aligned and `pc <= *vrams.last().unwrap()`.
/// Every word in `vrams` is emitted exactly once with zero loop back-edges,
/// isolated lexical scope per word, and `O(log len)` entry skip depth.
fn emit_segment_tree(
    out: &mut String,
    vrams: &[u32],
    indent: usize,
    emit_word: &mut impl FnMut(&mut String, u32, usize) -> Result<(), DenseEmitError>,
) -> Result<(), DenseEmitError> {
    debug_assert!(!vrams.is_empty());
    if vrams.len() == 1 {
        return emit_word(out, vrams[0], indent);
    }
    let mid = (vrams.len() - 1) / 2;
    let mid_vram = vrams[mid];
    let pad = " ".repeat(indent);
    let _ = writeln!(out, "{pad}if pc <= {mid_vram:#010X} {{");
    emit_segment_tree(out, &vrams[..=mid], indent + 4, emit_word)?;
    let _ = writeln!(out, "{pad}}}");
    emit_segment_tree(out, &vrams[mid + 1..], indent, emit_word)
}

#[allow(clippy::too_many_arguments)]
fn emit_dense_bank_runner_inner(
    name: &str,
    bank: BankId,
    image_start: u32,
    image_end: u32,
    artifact_start: u32,
    artifact_end: u32,
    base: u32,
    words: &[u32],
    delay_lookahead: Option<u32>,
    preceding_word_has_delay_slot: bool,
    calls: LinkCallLowering<'_>,
    emit_registration: bool,
    verify_live_words: bool,
    turns: Option<&[FixedTurn]>,
    clock: TurnClock,
    guarded_unmapped_targets: &[u32],
) -> Result<String, DenseEmitError> {
    if words.is_empty() {
        return Err(DenseEmitError::EmptyShard);
    }
    if !base.is_multiple_of(4)
        || !image_start.is_multiple_of(4)
        || !image_end.is_multiple_of(4)
        || !artifact_start.is_multiple_of(4)
        || !artifact_end.is_multiple_of(4)
        || image_start >= image_end
        || artifact_start >= artifact_end
    {
        return Err(DenseEmitError::UnalignedGeometry);
    }
    let byte_len = u32::try_from(words.len())
        .map_err(|_| DenseEmitError::AddressOverflow)?
        .checked_mul(4)
        .ok_or(DenseEmitError::AddressOverflow)?;
    let bank_end = base
        .checked_add(byte_len)
        .ok_or(DenseEmitError::AddressOverflow)?;
    if artifact_start < image_start
        || artifact_end > image_end
        || base < artifact_start
        || bank_end > artifact_end
    {
        return Err(DenseEmitError::ShardOutsideImage);
    }
    let instrs: Vec<Instruction> = words.iter().copied().map(decode).collect();
    let ranges = [(artifact_start, artifact_end)];
    let domain = ExecutionDomain {
        ranges: &ranges,
        runtime_predicate: None,
        calls,
        dynamic_turns: turns.is_some(),
        clock,
        guarded_unmapped_targets,
    };

    let mut out = String::new();
    let _ = writeln!(
        out,
        "// Bank-qualified MIPS runner `{}`: {} @ {base:#010X} ({} instructions).",
        name,
        bank,
        words.len()
    );
    let _ = writeln!(out, "#[inline(never)]");
    out.push_str(clock.allowed_lints());
    let _ = writeln!(
        out,
        "pub fn {}(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {{",
        name
    );
    let _ = writeln!(out, "    let mut executed = 0u32;");
    clock.emit_locals(&mut out);
    clock.emit_imports(&mut out);
    let verify_each_word = verify_live_words && turns.is_none();
    if verify_each_word {
        out.push_str(VERIFY_WORD_FN);
    }
    let _ = writeln!(
        out,
        "    let expected_bank = BankId::new({:#018X});",
        bank.get()
    );

    let mut body = String::new();
    let dst = if clock.0.is_none() { &mut body } else { &mut out };
    let _ = writeln!(dst, "    if entry.bank != expected_bank {{");
    clock.emit_pre_turn_exit(
        dst,
        "BlockExit::Fault(CpuFault { at: entry, kind: CpuFaultKind::UnknownBank })",
        8,
    );
    let _ = writeln!(dst, "    }}");
    let _ = writeln!(dst, "    if !entry.pc.is_instruction_aligned() {{");
    clock.emit_misaligned_entry(dst);
    let _ = writeln!(dst, "    }}");
    if turns.is_some() || clock.0.is_some() {
        let _ = write!(dst, "    const EXPECTED_WORDS: &[u32] = &[");
        let with_slot = turns.is_some() || clock.0.is_some();
        for word in words
            .iter()
            .chain(delay_lookahead.iter().filter(|_| with_slot))
        {
            let _ = write!(dst, "{word:#010X},");
        }
        let _ = writeln!(dst, "];");
    }
    if let Some(turns) = turns {
        let table: Vec<u8> = turns.iter().map(|turn| turn.encode()).collect();
        let _ = writeln!(dst, "    const TURN_WORDS: &[u8] = &{table:?};");
        let _ = writeln!(
            dst,
            "    let first_word = (entry.pc.get().wrapping_sub({base:#010X}) / 4) as usize;"
        );
        let _ = writeln!(
            dst,
            "    let turn_entry = TURN_WORDS.get(first_word).copied().unwrap_or(0);"
        );
        let _ = writeln!(
            dst,
            "    let turn_words = usize::from(turn_entry & {:#04x});",
            !FixedTurn::COP1
        );
        let refused = if turns.iter().any(|turn| turn.needs_cop1) {
            format!(
                "turn_words == 0 || !ctx.in_kernel_mode() || turn_entry & {:#04x} != 0 && ctx.cop0_status & (1 << 29) == 0",
                FixedTurn::COP1
            )
        } else {
            "turn_words == 0 || !ctx.in_kernel_mode()".to_owned()
        };
        let _ = writeln!(dst, "    if {refused} {{");
        clock.emit_pre_turn_exit(
            dst,
            "BlockExit::Fault(CpuFault { at: entry, kind: CpuFaultKind::MissingAotEntry })",
            8,
        );
        let _ = writeln!(dst, "    }}");
        let _ = writeln!(
            dst,
            "    let turn = &EXPECTED_WORDS[first_word..first_word + turn_words];"
        );
        let _ = writeln!(
            dst,
            "    let turn_end = entry.pc.get() + 4 * turn_words as u32;"
        );
        let before_branch: Vec<usize> = (turns.iter().enumerate())
            .filter(|(_, turn)| turn.checks_next)
            .map(|(index, _)| index)
            .collect();
        let checked = if before_branch.is_empty() {
            "turn"
        } else {
            let _ = writeln!(dst, "    const CHECKS_NEXT: &[usize] = &{before_branch:?};");
            let _ = writeln!(
                dst,
                "    let checked_words = turn_words + usize::from(turn_words == {} && CHECKS_NEXT.contains(&first_word));",
                fn64_cpu_runtime::MAX_DYNAMIC_BLOCK_INSTRUCTIONS - 1
            );
            "&EXPECTED_WORDS[first_word..first_word + checked_words]"
        };
        let _ = writeln!(
            dst,
            "    let mut code = match fn64_cpu_runtime::VerifiedTurn::begin(entry, {checked}, mem) {{"
        );
        let _ = writeln!(dst, "        Ok(code) => code,");
        let _ = writeln!(dst, "        Err(refusal) => {{");
        clock.emit_pre_turn_exit(dst, "refusal", 12);
        let _ = writeln!(dst, "        }}");
        let _ = writeln!(dst, "    }};");
    }
    if clock.0.is_some() {
        let turn: Vec<u32> = words.iter().copied().chain(delay_lookahead).collect();
        let _ = writeln!(
            out,
            "    const WORD_COSTS: &[u64] = &{:?};",
            fn64_cpu_runtime::span::word_costs(base, &turn)
        );
        let _ = writeln!(
            out,
            "    let first = (pc.wrapping_sub({base:#010X}) / 4) as usize;"
        );
        let words = if turns.is_some() {
            "turn"
        } else {
            "EXPECTED_WORDS.get(first..).unwrap_or(&[])"
        };
        let _ = writeln!(out, "    let words = {words};");
        let _ = writeln!(
            out,
            "    let costs = WORD_COSTS.get(first..).unwrap_or(&[]);"
        );
        emit_turn_start(&mut out);
    } else {
        let _ = writeln!(body, "    let pc = entry.pc.get();");
    }
    let body_out = if clock.0.is_none() { &mut body } else { &mut out };
    let _ = writeln!(body_out, "    match pc {{");

    let arms = turns.map(|turns| turn_arms(&instrs, turns));
    let mut segments: Vec<std::ops::RangeInclusive<usize>> = Vec::new();
    let mut seg_start: Option<usize> = None;
    for (index, instr) in instrs.iter().copied().enumerate() {
        let arm = arms.as_ref().map(|arms| arms[index]);
        if arm.is_some_and(|arm| !arm.reached) {
            debug_assert!(seg_start.is_none());
            continue;
        }
        let start = seg_start.get_or_insert(index);
        let span_refused = domain.is_issue()
            && !instr.has_delay_slot()
            && fn64_cpu_runtime::span::never_runs(instr);
        let continues = !instr.has_delay_slot()
            && !span_refused
            && !is_unconditional_straight_exit(instr)
            && arm.map_or(index + 1 < instrs.len(), |arm| arm.continues);
        if !continues {
            segments.push(*start..=index);
            seg_start = None;
        }
    }
    debug_assert!(seg_start.is_none());

    for segment in segments {
        let seg_first = *segment.start();
        let seg_last = *segment.end();
        let first_vram = base + seg_first as u32 * 4;
        let last_vram = base + seg_last as u32 * 4;
        if seg_first == seg_last {
            let _ = writeln!(body_out, "        {first_vram:#010X} => {{");
        } else {
            let _ = writeln!(body_out, "        {first_vram:#010X}..={last_vram:#010X} => {{");
        }
        let seg_vrams: Vec<u32> = segment.map(|i| base + i as u32 * 4).collect();
        emit_segment_tree(body_out, &seg_vrams, 12, &mut |out, vram, _indent| {
            let index = ((vram - base) / 4) as usize;
            let instr = instrs[index];
            let instr_word = words[index];
            let dense_prev = index.checked_sub(1).map(|previous| words[previous]);
            let arm = arms.as_ref().map(|arms| arms[index]);
            let _ = writeln!(out, "            // {vram:#010X}: {instr:?}");
            if verify_each_word {
                let _ = writeln!(
                    out,
                    "            if let Err(exit) = verify_word(expected_bank, mem, {vram:#010X}, {instr_word:#010X}, {vram:#010X}) {{ break 'turn exit; }}"
                );
            }
            let slot = words.get(index + 1).copied().or(delay_lookahead);
            if domain.is_issue()
                && emit_span_checks(out, vram, instr_word, slot) == SpanWord::Refused
            {
                let known = !instr.has_delay_slot() || slot.is_some();
                if known {
                    return Ok(());
                }
            }
            if !instr.has_delay_slot() {
                emit_straight_start(out, &domain, dense_prev, instr_word);
            }
            emit_bank_optional_coprocessor_guard(out, instr, vram, vram, false, false, clock);
            if instr.has_delay_slot() {
                let Some(delay_word) = words.get(index + 1).copied().or(delay_lookahead) else {
                    // When the preceding word (either inside this shard or at the
                    // tail of the immediately preceding shard of the same block)
                    // is itself a control transfer, this final word is its
                    // architectural delay slot rather than a severed transfer
                    // missing its own delay slot. Entered directly, it traps as in
                    // `emit_sparse_bank_runner`.
                    let in_predecessor_delay_slot = if index > 0 {
                        instrs[index - 1].has_delay_slot()
                    } else {
                        preceding_word_has_delay_slot
                    };
                    if in_predecessor_delay_slot {
                        emit_bank_privilege_guard(
                            out,
                            instr,
                            vram,
                            vram,
                            false,
                            false,
                            domain.dynamic_turns,
                            clock,
                        );
                        emit_data_control_word(out, vram);
                        return Ok(());
                    }
                    return Err(DenseEmitError::MissingArchitecturalDelayWord { pc: vram });
                };
                let delay = decode(delay_word);
                if verify_each_word {
                    emit_slot_word_check(out, instr, vram, delay_word);
                }
                let _ = writeln!(
                    out,
                    "            if !budget.can_fit(executed, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS) {{"
                );
                let _ = writeln!(
                    out,
                    "                break 'turn BlockExit::Checkpoint(ExecutionKey::new(expected_bank, GuestPc::new({vram:#010X})));"
                );
                let _ = writeln!(out, "            }}");
                emit_pair_start(
                    out,
                    &domain,
                    instr,
                    vram,
                    dense_prev,
                    [instr_word, delay_word],
                );
                let _ = writeln!(out, "            executed += 2;");
                emit_bank_control_transfer(
                    out,
                    instr,
                    vram,
                    Some(delay),
                    [instr_word, delay_word],
                    bank,
                    &domain,
                );
            } else {
                if !domain.is_issue() {
                    emit_bank_privilege_guard(
                        out,
                        instr,
                        vram,
                        vram,
                        false,
                        false,
                        domain.dynamic_turns,
                        clock,
                    );
                }
                let fault = MemFault::Fault {
                    pc: vram,
                    epc: vram,
                    branch_delay: false,
                    retired: "executed",
                    clock,
                };
                if !emit_cache(out, instr, "executed + 1", fault)
                    && !emit_bank_eret(out, instr)
                    && !emit_bank_overflow(out, instr, vram, vram, false, false, clock)
                    && !emit_bank_fpu_trap(out, instr, vram, vram, false, false, clock)
                    && !emit_bank_exception(out, instr, vram, vram, false, false, clock)
                    && (domain.is_issue()
                        || !emit_bank_address_exception(
                            out, instr, vram, vram, false, bank, false,
                        ))
                {
                    emit_straight(out, instr, &fault);
                }
                if is_unconditional_straight_exit(instr) {
                    return Ok(());
                }
                clock.emit_straight_step(out);
                let next = vram + 4;
                let may_continue_locally = match arm {
                    None => (next < bank_end).to_string(),
                    Some(TurnArm {
                        ends: true,
                        continues: true,
                        ..
                    }) => format!("{next:#010X} != turn_end"),
                    Some(TurnArm { continues, .. }) => continues.to_string(),
                };
                emit_straight_end(out, &domain, instr, next, &may_continue_locally);
                if let Some(TurnArm {
                    ends,
                    continues: true,
                    ..
                }) = arm
                {
                    if ends {
                        let _ = writeln!(out, "            if {next:#010X} == turn_end {{");
                        emit_proven_or_resolved_transfer(out, next, &domain, 16);
                        let _ = writeln!(out, "            }}");
                    }
                    if domain.may_change_code(instr_word) {
                        let _ = writeln!(
                            out,
                            "            if !code.rest_unchanged(GuestPc::new({next:#010X}), turn, executed, mem) {{"
                        );
                        emit_resolve_transfer(out, next, 16);
                        let _ = writeln!(out, "            }}");
                    }
                }
                if !arm.map_or(next < bank_end, |arm| arm.continues) {
                    emit_proven_or_resolved_transfer(out, next, &domain, 12);
                }
            }
            Ok(())
        })?;
        let _ = writeln!(body_out, "        }}");
    }

    let _ = writeln!(body_out, "        _ => break 'turn BlockExit::Fault(CpuFault {{");
    let _ = writeln!(
        body_out,
        "            at: ExecutionKey::new(expected_bank, GuestPc::new(pc)),"
    );
    let _ = writeln!(
        body_out,
        "            kind: CpuFaultKind::UnmappedPc {{ bank_start: {base:#010X}, bank_end: {bank_end:#010X} }},"
    );
    let _ = writeln!(body_out, "        }}),");
    let _ = writeln!(body_out, "    }}");
    if clock.0.is_none() {
        emit_block_turn_epilogue(&mut out, &body);
    } else {
        clock.emit_turn_end(&mut out);
    }
    let _ = writeln!(out, "}}");
    if emit_registration {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "pub fn register_{}(program: &mut BlockProgram, code: CodeBank) -> Result<(), ProgramError> {{",
            name
        );
        let _ = writeln!(
            out,
            "    program.register(code, GeneratedBankRunner::new(BankId::new({:#018X}), {}))",
            bank.get(),
            name
        );
        let _ = writeln!(out, "}}");
    }
    Ok(out)
}

/// Emit a bank-qualified arbitrary-PC runner from disjoint proven-code spans.
///
/// Only supplied words receive dispatch arms. A transfer into an interval
/// between spans is unresolved even when that address lies between the bank's
/// lowest and highest admitted addresses. This is the code/data boundary the
/// contiguous [`emit_bank_runner`] input cannot express.
pub fn emit_sparse_bank_runner(bank: &SparseBankInput<'_>, calls: LinkCallLowering<'_>) -> String {
    emit_sparse_bank_runner_inner(bank, calls, true, TurnClock::PLAY)
}

/// Emit only the sparse runner function, omitting the compatibility
/// registration helper. Whole-program generators use this form so they can
/// require an artifact identity when constructing every runner.
pub fn emit_sparse_bank_runner_function(
    bank: &SparseBankInput<'_>,
    calls: LinkCallLowering<'_>,
) -> String {
    TurnClock::PLAY.sparse(bank, calls)
}

impl TurnClock {
    pub fn sparse(self, bank: &SparseBankInput<'_>, calls: LinkCallLowering<'_>) -> String {
        emit_sparse_bank_runner_inner(bank, calls, false, self)
    }
}

fn emit_sparse_bank_runner_inner(
    bank: &SparseBankInput<'_>,
    calls: LinkCallLowering<'_>,
    emit_registration: bool,
    clock: TurnClock,
) -> String {
    assert!(
        !bank.blocks.is_empty(),
        "sparse bank {} contains no proven code spans",
        bank.bank
    );

    let mut blocks: Vec<&BankBlockInput<'_>> = bank.blocks.iter().collect();
    blocks.sort_by_key(|block| block.vram);
    let mut ranges = Vec::with_capacity(blocks.len());
    let mut instrs = BTreeMap::new();
    let mut raw = BTreeMap::new();
    let mut previous_end = None;
    for block in blocks {
        assert!(
            block.vram.is_multiple_of(4),
            "sparse bank {} has unaligned span at {:#010X}",
            bank.bank,
            block.vram
        );
        assert!(
            !block.words.is_empty(),
            "sparse bank {} has empty span at {:#010X}",
            bank.bank,
            block.vram
        );
        let byte_len = u32::try_from(block.words.len())
            .expect("sparse bank instruction count exceeds u32")
            .checked_mul(4)
            .expect("sparse bank byte length exceeds u32");
        let end = block
            .vram
            .checked_add(byte_len)
            .expect("sparse bank virtual span exceeds u32");
        if let Some(previous_end) = previous_end {
            assert!(
                block.vram >= previous_end,
                "sparse bank {} has overlapping spans at {previous_end:#010X} and {:#010X}",
                bank.bank,
                block.vram
            );
        }
        for (index, word) in block.words.iter().copied().enumerate() {
            let pc = block.vram + index as u32 * 4;
            raw.insert(pc, word);
            assert!(
                instrs.insert(pc, decode(word)).is_none(),
                "sparse bank {} contains duplicate instruction at {pc:#010X}",
                bank.bank
            );
        }
        if let Some((_, previous_end)) = ranges.last_mut() {
            if *previous_end == block.vram {
                *previous_end = end;
            } else {
                ranges.push((block.vram, end));
            }
        } else {
            ranges.push((block.vram, end));
        }
        previous_end = Some(end);
    }

    let domain = ExecutionDomain {
        ranges: &ranges,
        runtime_predicate: Some("admitted"),
        calls,
        dynamic_turns: false,
        clock,
        guarded_unmapped_targets: &[],
    };
    let (bank_start, bank_end) = domain.bounds();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "// Sparse bank-qualified MIPS runner `{}`: {} ({} spans, {} instructions).",
        bank.name,
        bank.bank,
        ranges.len(),
        instrs.len()
    );
    out.push_str(clock.allowed_lints());
    let _ = writeln!(
        out,
        "pub fn {}(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {{",
        bank.name
    );
    let _ = writeln!(out, "    let mut executed = 0u32;");
    clock.emit_locals(&mut out);
    clock.emit_imports(&mut out);
    if bank.verify_live_words {
        out.push_str(VERIFY_WORD_FN);
    }
    let _ = writeln!(
        out,
        "    let expected_bank = BankId::new({:#018X});",
        bank.bank.get()
    );

    let mut body = String::new();
    let dst = if clock.0.is_none() { &mut body } else { &mut out };
    let _ = writeln!(dst, "    if entry.bank != expected_bank {{");
    clock.emit_pre_turn_exit(
        dst,
        "BlockExit::Fault(CpuFault { at: entry, kind: CpuFaultKind::UnknownBank })",
        8,
    );
    let _ = writeln!(dst, "    }}");
    let _ = writeln!(dst, "    if !entry.pc.is_instruction_aligned() {{");
    clock.emit_misaligned_entry(dst);
    let _ = writeln!(dst, "    }}");
    if clock.0.is_none() {
        let _ = writeln!(dst, "    let pc = entry.pc.get();");
    }
    let admitted_patterns = ranges
        .iter()
        .map(|(start, end)| {
            let inclusive_end = end - 1;
            format!("{start:#010X}..={inclusive_end:#010X}")
        })
        .collect::<Vec<_>>()
        .join(" | ");
    let _ = writeln!(
        dst,
        "    let admitted = |target: u32| matches!(target, {admitted_patterns});"
    );
    if clock.0.is_some() {
        let _ = writeln!(
            out,
            "    let (words, costs): (&[u32], &[u64]) = match pc {{"
        );
        for &(start, end) in &ranges {
            let words: Vec<u32> = raw.range(start..end).map(|(_, &word)| word).collect();
            let _ = write!(out, "        {start:#010X}..{end:#010X} => {{ const WORDS: &[u32] = &[");
            for word in &words {
                let _ = write!(out, "{word:#010X},");
            }
            let costs = fn64_cpu_runtime::span::word_costs(start, &words);
            let _ = write!(out, "]; const WORD_COSTS: &[u64] = &{costs:?}; ");
            let _ = writeln!(out, "let first = ((pc - {start:#010X}) / 4) as usize; (&WORDS[first..], &WORD_COSTS[first..]) }},");
        }
        let _ = writeln!(out, "        _ => (&[], &[]),");
        let _ = writeln!(out, "    }};");
        emit_turn_start(&mut out);
    }
    let body_out = if clock.0.is_none() { &mut body } else { &mut out };
    let _ = writeln!(body_out, "    match pc {{");

    let mut sparse_segments: Vec<Vec<u32>> = Vec::new();
    let mut cur_seg: Vec<u32> = Vec::new();
    for (&vram, &instr) in &instrs {
        if cur_seg.last().is_some_and(|&prev| prev.checked_add(4) != Some(vram)) {
            sparse_segments.push(std::mem::take(&mut cur_seg));
        }
        cur_seg.push(vram);
        let span_refused = domain.is_issue()
            && !instr.has_delay_slot()
            && fn64_cpu_runtime::span::never_runs(instr);
        let next = vram
            .checked_add(4)
            .expect("sparse bank fallthrough address exceeds u32");
        let continues = !instr.has_delay_slot()
            && !span_refused
            && !is_unconditional_straight_exit(instr)
            && domain.contains(next);
        if !continues {
            sparse_segments.push(std::mem::take(&mut cur_seg));
        }
    }
    if !cur_seg.is_empty() {
        sparse_segments.push(cur_seg);
    }

    for seg_vrams in sparse_segments {
        let first_vram = *seg_vrams.first().unwrap();
        let last_vram = *seg_vrams.last().unwrap();
        if first_vram == last_vram {
            let _ = writeln!(body_out, "        {first_vram:#010X} => {{");
        } else {
            let _ = writeln!(body_out, "        {first_vram:#010X}..={last_vram:#010X} => {{");
        }
        emit_segment_tree(body_out, &seg_vrams, 12, &mut |out, vram, _indent| {
            let instr = instrs[&vram];
            let sparse_prev = vram.checked_sub(4).and_then(|previous| raw.get(&previous).copied());
            let _ = writeln!(out, "            // {vram:#010X}: {instr:?}");
            if bank.verify_live_words {
                let _ = writeln!(
                    out,
                    "            if let Err(exit) = verify_word(expected_bank, mem, {vram:#010X}, {:#010X}, {vram:#010X}) {{ break 'turn exit; }}",
                    raw[&vram]
                );
            }
            let slot = vram.checked_add(4).and_then(|slot| raw.get(&slot).copied());
            if domain.is_issue()
                && emit_span_checks(out, vram, raw[&vram], slot) == SpanWord::Refused
            {
                return Ok(());
            }
            if !instr.has_delay_slot() {
                emit_straight_start(out, &domain, sparse_prev, raw[&vram]);
            }
            emit_bank_optional_coprocessor_guard(out, instr, vram, vram, false, false, clock);
            let delay_vram = vram.checked_add(4);
            let delay = delay_vram.and_then(|address| instrs.get(&address).copied());
            if instr.has_delay_slot() && delay.is_none() {
                emit_bank_privilege_guard(
                    out,
                    instr,
                    vram,
                    vram,
                    false,
                    false,
                    domain.dynamic_turns,
                    clock,
                );
                emit_data_control_word(out, vram);
            } else if instr.has_delay_slot() {
                let delay_vram = delay_vram.expect("sparse bank delay-slot address exceeds u32");
                if bank.verify_live_words {
                    emit_slot_word_check(out, instr, vram, raw[&delay_vram]);
                }
                let _ = writeln!(
                    out,
                    "            if !budget.can_fit(executed, InstructionBudget::CONTROL_TRANSFER_INSTRUCTIONS) {{"
                );
                let _ = writeln!(
                    out,
                    "                break 'turn BlockExit::Checkpoint(ExecutionKey::new(expected_bank, GuestPc::new({vram:#010X})));"
                );
                let _ = writeln!(out, "            }}");
                emit_pair_start(
                    out,
                    &domain,
                    instr,
                    vram,
                    sparse_prev,
                    [raw[&vram], raw[&delay_vram]],
                );
                let _ = writeln!(out, "            executed += 2;");
                emit_bank_control_transfer(
                    out,
                    instr,
                    vram,
                    delay,
                    [raw[&vram], raw[&delay_vram]],
                    bank.bank,
                    &domain,
                );
            } else {
                if !domain.is_issue() {
                    emit_bank_privilege_guard(
                        out,
                        instr,
                        vram,
                        vram,
                        false,
                        false,
                        domain.dynamic_turns,
                        clock,
                    );
                }
                let fault = MemFault::Fault {
                    pc: vram,
                    epc: vram,
                    branch_delay: false,
                    retired: "executed",
                    clock,
                };
                if !emit_cache(out, instr, "executed + 1", fault)
                    && !emit_bank_eret(out, instr)
                    && !emit_bank_overflow(out, instr, vram, vram, false, false, clock)
                    && !emit_bank_fpu_trap(out, instr, vram, vram, false, false, clock)
                    && !emit_bank_exception(out, instr, vram, vram, false, false, clock)
                    && (domain.is_issue()
                        || !emit_bank_address_exception(
                            out, instr, vram, vram, false, bank.bank, false,
                        ))
                {
                    emit_straight(out, instr, &fault);
                }
                if is_unconditional_straight_exit(instr) {
                    return Ok(());
                }
                clock.emit_straight_step(out);
                let next = vram
                    .checked_add(4)
                    .expect("sparse bank fallthrough address exceeds u32");
                let may_continue_locally = domain.contains(next);
                emit_straight_end(
                    out,
                    &domain,
                    instr,
                    next,
                    &may_continue_locally.to_string(),
                );
                if !may_continue_locally {
                    emit_resolve_transfer(out, next, 12);
                }
            }
            Ok(())
        })
        .expect("sparse bank segment emission cannot fail");
        let _ = writeln!(body_out, "        }}");
    }

    let _ = writeln!(body_out, "        _ => break 'turn BlockExit::Fault(CpuFault {{");
    let _ = writeln!(
        body_out,
        "            at: ExecutionKey::new(expected_bank, GuestPc::new(pc)),"
    );
    let _ = writeln!(
        body_out,
        "            kind: CpuFaultKind::UnmappedPc {{ bank_start: {bank_start:#010X}, bank_end: {bank_end:#010X} }},"
    );
    let _ = writeln!(body_out, "        }}),");
    let _ = writeln!(body_out, "    }}");
    if clock.0.is_none() {
        emit_block_turn_epilogue(&mut out, &body);
    } else {
        clock.emit_turn_end(&mut out);
    }
    let _ = writeln!(out, "}}");
    let _ = writeln!(out);
    if emit_registration {
        let _ = writeln!(
            out,
            "pub fn register_{}(program: &mut BlockProgram, code: CodeBank) -> Result<(), ProgramError> {{",
            bank.name
        );
        let _ = writeln!(
            out,
            "    program.register(code, GeneratedBankRunner::new(BankId::new({:#018X}), {}))",
            bank.bank.get(),
            bank.name
        );
        let _ = writeln!(out, "}}");
    }
    out
}

/// A runner's clock is part of its artifact identity. Only synthetic fixtures
/// select a different clock inside one build.
#[derive(Clone, Copy)]
pub struct TurnClock(Option<fn64_cpu_runtime::cpi::TransferPolicy>);

impl TurnClock {
    pub const PLAY: Self = match fn64_runtime::TimingRevision::PLAY {
        fn64_runtime::TimingRevision::Block => Self(None),
        fn64_runtime::TimingRevision::Issue => Self(Some(fn64_cpu_runtime::cpi::TransferPolicy::Carry)),
    };

    #[cfg(feature = "clock-fixtures")]
    pub fn fixture(policy: Option<fn64_cpu_runtime::cpi::TransferPolicy>) -> Self {
        Self(policy)
    }

    /// Every lint the generated function may trip, as an attribute.
    fn allowed_lints(self) -> &'static str {
        match self.0 {
            None => "#[allow(unused_variables, unused_mut, unused_labels)]\n",
            Some(_) => "#[allow(unused_variables, unused_mut, unused_labels, unused_assignments, unreachable_code)]\n",
        }
    }

    fn emit_locals(self, out: &mut String) {
        out.push_str(match self.0 {
            None => "    let mut stall = 0u32;\n    let mut unfetched = 0u32;\n",
            Some(_) => "    let pc = entry.pc.get();\n",
        });
    }

    fn emit_imports(self, out: &mut String) {
        out.push_str(match self.0 {
            None => "    use fn64_cpu_runtime::{generated_support::{address_error, finish_data_access_error, ArchitecturalFaultSite as FaultSite}, DataAccessKind};\n",
            // No data access of a span fails.
            Some(_) => "    use fn64_cpu_runtime::DataAccessKind;\n",
        });
    }

    /// Exit before the turn opens. On the block clock every exit goes through
    /// `'turn`, which charges the turn once; on the issue clock no turn has
    /// started, so there is nothing to pay.
    fn emit_pre_turn_exit(self, out: &mut String, exit_expr: &str, indent: usize) {
        let pad = " ".repeat(indent);
        match self.0 {
            None => {
                let _ = writeln!(out, "{pad}break 'turn {exit_expr};");
            }
            Some(_) => {
                let _ = writeln!(
                    out,
                    "{pad}return BlockRun::new(fn64_cpu_runtime::finalize_executable_write_exit(expected_bank, {exit_expr}), executed);"
                );
            }
        }
    }

    fn emit_misaligned_entry(self, out: &mut String) {
        match self.0 {
            None => {
                out.push_str("        executed += 1;\n        unfetched = 1;\n");
                self.emit_pre_turn_exit(
                    out,
                    "BlockExit::Fault(CpuFault::instruction_address_error(entry))",
                    8,
                );
            }
            // The stepper raises it.
            Some(_) => self.emit_pre_turn_exit(out, "BlockExit::Checkpoint(entry)", 8),
        }
    }

    fn emit_straight_step(self, out: &mut String) {
        match self.0 {
            None => {
                out.push_str("            ctx.advance_cop0_random(1);\n");
                out.push_str("            executed += 1;\n");
            }
            Some(_) => {
                out.push_str("            executed += 1;\n");
            }
        }
    }

    fn emit_turn_end(self, out: &mut String) {
        if let Some(policy) = self.0 {
            let _ = writeln!(out, "    }};");
            let _ = writeln!(out, "    account.close(exit, executed, annulled, fn64_cpu_runtime::cpi::TransferPolicy::{policy:?}, ctx)");
        }
    }
}

/// Converge every normal block-clock exit (`'turn`) and data/jump-chain fault
/// (`'fault`) to a single epilogue so `charge_turn` and
/// `finalize_executable_write_exit` are emitted once per runner instead of
/// duplicated at every instruction exit.
fn emit_block_turn_epilogue(out: &mut String, body: &str) {
    if body.contains("break 'fault ") {
        let _ = writeln!(out, "    let run = 'fault: {{");
        let _ = writeln!(out, "        let exit = 'turn: {{");
        out.push_str(body);
        let _ = writeln!(out, "        }};");
        let _ = writeln!(
            out,
            "        fn64_cpu_runtime::cpi::charge_turn(entry.pc.get(), executed - unfetched, stall);"
        );
        let _ = writeln!(
            out,
            "        return BlockRun::new(fn64_cpu_runtime::finalize_executable_write_exit(expected_bank, exit), executed);"
        );
        let _ = writeln!(out, "    }};");
        let _ = writeln!(
            out,
            "    fn64_cpu_runtime::cpi::charge_turn(entry.pc.get(), run.instructions, stall);"
        );
        let _ = writeln!(out, "    run");
    } else {
        let _ = writeln!(out, "    let exit = 'turn: {{");
        out.push_str(body);
        let _ = writeln!(out, "    }};");
        let _ = writeln!(
            out,
            "    fn64_cpu_runtime::cpi::charge_turn(entry.pc.get(), executed - unfetched, stall);"
        );
        let _ = writeln!(
            out,
            "    BlockRun::new(fn64_cpu_runtime::finalize_executable_write_exit(expected_bank, exit), executed)"
        );
    }
}

/// Open the turn's account. From here every way out leaves the block, which is
/// where the account is closed. A word that raises is undone instead, because
/// the stepper has to raise it.
fn emit_turn_start(out: &mut String) {
    let _ = writeln!(
        out,
        r#"    let Some((mut account, budget)) = fn64_cpu_runtime::span::TurnAccount::open(entry, budget, words, costs) else {{
        return BlockRun::new(fn64_cpu_runtime::finalize_executable_write_exit(expected_bank, BlockExit::Checkpoint(entry)), executed);
    }};
    let (mut fcsr, mut link, mut annulled) = (0u32, 0u64, 0u32);
    let exit = 'turn: {{"#
    );
}

#[derive(PartialEq, Eq)]
enum SpanWord {
    /// The checks can let the word run.
    Checked,
    /// The span always ends before it, so its arm ends here too.
    Refused,
}

/// Before anything of the word at `pc` happens: leave a span that may not run
/// it, and note what the word changes before it can raise. `slot` is the word
/// behind it, which a branch takes along.
fn emit_span_checks(out: &mut String, vram: u32, word: u32, slot: Option<u32>) -> SpanWord {
    use fn64_cpu_runtime::span::{
        encoded_base, link_register, never_runs, never_runs_in_slot, written_to_status, Traces,
    };
    let instr = decode(word);
    let mut refusal = None;
    let mut access = None;
    let refused;
    if instr.has_delay_slot() {
        if let Instruction::Jr { rs } | Instruction::Jalr { rs, .. } = instr {
            refusal = Some(format!(
                "ctx.r_u32({rs}) & 3 != 0 || fn64_cpu_runtime::WidePc::new(ctx.r({rs})).is_some()"
            ));
        }
        match slot.map(|slot| (slot, decode(slot))) {
            Some((slot_word, slot)) if !slot.is_prohibited_in_delay_slot() => {
                access = span_address(slot_word);
                // The slot sees the new link, so its address is not known yet.
                let on_link = link_register(instr) == Some(encoded_base(slot_word));
                refused = never_runs_in_slot(slot) || on_link && access.is_some();
            }
            _ => refused = true,
        }
    } else {
        refused = never_runs(instr);
        refusal = written_to_status(instr)
            .map(|rt| format!("!fn64_cpu_runtime::span::may_write_status(ctx, ctx.r_u32({rt}))"));
        access = span_address(word);
    }
    let stop = format!(
        "break 'turn BlockExit::Checkpoint(ExecutionKey::new(expected_bank, GuestPc::new({vram:#010X})));"
    );
    if refused {
        let _ = writeln!(out, "            {stop}");
        return SpanWord::Refused;
    }
    if let Some(refusal) = refusal {
        let _ = writeln!(out, "            if {refusal} {{ {stop} }}");
    }
    if let Some(access) = access {
        let _ = writeln!(
            out,
            "            let Some(at) = {access} else {{ {stop} }};"
        );
    }
    let traces = Traces::of(instr, slot.map(decode));
    if traces.is_some_and(|traces| traces.fcsr) {
        out.push_str("            fcsr = ctx.held_fcsr();\n");
    }
    if let Some(register) = traces.and_then(|traces| traces.link) {
        let _ = writeln!(out, "            link = ctx.r({register});");
    }
    SpanWord::Checked
}

/// The place of the data access of `word`, if a span may make it.
fn span_address(word: u32) -> Option<String> {
    let (access, width) = fn64_cpu_runtime::span::data_access(decode(word))?;
    let any_alignment = fn64_cpu_runtime::span::takes_any_alignment(decode(word));
    let (base, offset) = (
        fn64_cpu_runtime::span::encoded_base(word),
        word as u16 as i16,
    );
    Some(format!(
        "mem.timed_span_address(ctx, Rdram::eff_addr(ctx.r({base}), {offset}), DataAccessKind::{access:?}, {width}, {any_alignment})"
    ))
}

/// Whether a word of a span reads what the turn's account still holds back:
/// Count, or Random.
fn reads_the_account(word: u32) -> bool {
    matches!(
        decode(word),
        Instruction::Mfc0 { cop0d, .. } | Instruction::Dmfc0 { cop0d, .. }
            if matches!(Cop0ReadSource::of(cop0d), Cop0ReadSource::Count | Cop0ReadSource::Random)
    )
}

fn emit_straight_start(
    out: &mut String,
    domain: &ExecutionDomain<'_>,
    previous: Option<u32>,
    word: u32,
) {
    if domain.is_issue() {
        if reads_the_account(word) {
            out.push_str("            account.pay_for_a_read(ctx, executed + 1, executed);\n");
        }
        return;
    }
    emit_arm_stall(out, fn64_cpu_runtime::cpi::own_stall(word), previous, word);
}

fn emit_pair_start(
    out: &mut String,
    domain: &ExecutionDomain<'_>,
    branch: Instruction,
    vram: u32,
    previous: Option<u32>,
    [branch_word, slot_word]: [u32; 2],
) {
    if domain.is_issue() {
        return;
    }
    emit_bank_privilege_guard(
        out,
        branch,
        vram,
        vram,
        false,
        false,
        domain.dynamic_turns,
        domain.clock,
    );
    emit_arm_stall(
        out,
        pair_stall(branch_word, slot_word),
        previous,
        branch_word,
    );
}

/// Behind a retired straight instruction: leave if the dispatcher wants the
/// turn, or if the budget is spent.
fn emit_straight_end(
    out: &mut String,
    domain: &ExecutionDomain<'_>,
    instr: Instruction,
    next: u32,
    may_continue_locally: &str,
) {
    use fn64_cpu_runtime::span::data_access;
    let stores = matches!(
        data_access(instr),
        Some((fn64_cpu_runtime::DataAccessKind::Store, _))
    );
    let check = if domain.is_issue() && !stores {
        "span::exit_after_plain_word"
    } else {
        "post_straight_instruction_exit"
    };
    let _ = writeln!(
        out,
        "            if let Some(exit) = fn64_cpu_runtime::{check}(expected_bank, GuestPc::new({next:#010X}), executed, budget, {may_continue_locally}) {{ break 'turn exit; }}"
    );
}

/// Charge an arm's own static stall, and the interlock with the instruction
/// before it when the turn arrived from there. A turn reaches an arm other
/// than its entry only by falling through from `vram - 4`, so `executed != 0`
/// means it did. The dynamic lane counts both for every attempted
/// instruction, including one that faults.
fn emit_arm_stall(out: &mut String, own: u32, previous: Option<u32>, word: u32) {
    let interlock = previous.map_or(0, |previous| fn64_cpu_runtime::cpi::interlock_stall(previous, word));
    if interlock != 0 {
        let _ = writeln!(out, "            if executed != 0 {{ stall += {interlock}; }}");
    }
    if own != 0 {
        let _ = writeln!(out, "            stall += {own};");
    }
}

/// A branch and its delay slot: their own latencies and the interlock
/// between them. The pair retires together, as in the dynamic lane.
fn pair_stall(branch: u32, delay: u32) -> u32 {
    use fn64_cpu_runtime::cpi::{interlock_stall, own_stall};
    own_stall(branch) + interlock_stall(branch, delay) + own_stall(delay)
}

struct ExecutionDomain<'a> {
    ranges: &'a [(u32, u32)],
    runtime_predicate: Option<&'a str>,
    calls: LinkCallLowering<'a>,
    /// Every turn stands in for one dynamic basic block.
    dynamic_turns: bool,
    /// The clock of the enclosing bank runner. On `Issue`, words run inside a
    /// span and a static target is fetched as a turn of its own.
    clock: TurnClock,
    /// Unmapped targets admitted only as guarded fail-closed exits. Every
    /// static direct transfer targeting one emits `GuardedUnmappedTransfer`
    /// after retiring its link write (if any) and architectural delay slot.
    guarded_unmapped_targets: &'a [u32],
}

impl ExecutionDomain<'_> {
    fn is_issue(&self) -> bool {
        self.clock.0.is_some()
    }

    /// Whether the code behind `word` can be another one after it ran. On the
    /// block clock a load can also reach a device that writes RDRAM.
    fn may_change_code(&self, word: u32) -> bool {
        if self.is_issue() {
            let access = fn64_cpu_runtime::span::data_access(decode(word));
            return matches!(access, Some((fn64_cpu_runtime::DataAccessKind::Store, _)));
        }
        fn64_cpu_runtime::cpi::is_memory_op(word)
    }

    fn contains(&self, target: u32) -> bool {
        self.ranges
            .iter()
            .any(|&(start, end)| target >= start && target < end)
    }

    fn bounds(&self) -> (u32, u32) {
        (
            self.ranges.first().expect("nonempty execution domain").0,
            self.ranges.last().expect("nonempty execution domain").1,
        )
    }

    fn runtime_condition(&self, target: &str) -> String {
        if let Some(predicate) = self.runtime_predicate {
            return format!("{predicate}({target})");
        }
        self.ranges
            .iter()
            .map(|(start, end)| format!("({target} >= {start:#010X} && {target} < {end:#010X})"))
            .collect::<Vec<_>>()
            .join(" || ")
    }
}

/// The fault exit for a static transfer into memory that holds no code; the
/// gate counts these targets instead of refusing the ROM.
fn unbacked_transfer_fault(
    target: u32,
    domain: &ExecutionDomain<'_>,
) -> Option<String> {
    let region = UnbackedFetchRegion::classify(target).filter(|_| !domain.is_issue())?;
    Some(format!(
        "BlockExit::Fault(CpuFault {{ at: ExecutionKey::new(expected_bank, GuestPc::new({target:#010X})), kind: CpuFaultKind::UnbackedTransferTarget {{ region: fn64_cpu_runtime::execution::UnbackedFetchRegion::{region:?} }} }})"
    ))
}

/// The fail-closed fault exit for a static transfer to an admitted guarded
/// unmapped destination. Every static transfer to that target (including any
/// alternate direct entry that bypassed the guard branch) emits this exact
/// post-delay trap instead of executing unmapped memory or routing to
/// `ResolveCall`/`ResolveTransfer`.
fn guarded_unmapped_transfer_fault(
    target: u32,
    transfer_pc: u32,
    link_register: Option<u8>,
    domain: &ExecutionDomain<'_>,
) -> Option<String> {
    if domain.is_issue()
        || domain.contains(target)
        || !domain.guarded_unmapped_targets.contains(&target)
    {
        return None;
    }
    let link = match link_register {
        Some(reg) => format!("Some({reg})"),
        None => "None".to_owned(),
    };
    Some(format!(
        "BlockExit::Fault(CpuFault {{ at: ExecutionKey::new(expected_bank, GuestPc::new({target:#010X})), kind: CpuFaultKind::GuardedUnmappedTransfer {{ transfer_pc: GuestPc::new({transfer_pc:#010X}), link_register: {link}, delay_slot_executed: true }} }})"
    ))
}

fn emit_proven_or_resolved_transfer(
    out: &mut String,
    target: u32,
    domain: &ExecutionDomain<'_>,
    indent: usize,
) {
    let pad = " ".repeat(indent);
    if domain.contains(target) {
        let _ = writeln!(
            out,
            "{pad}break 'turn BlockExit::Transfer(ExecutionKey::new(expected_bank, GuestPc::new({target:#010X})));"
        );
    } else {
        emit_resolve_transfer(out, target, indent);
    }
}

fn emit_call_transfer(
    out: &mut String,
    target: u32,
    transfer_pc: u32,
    resume: u32,
    domain: &ExecutionDomain<'_>,
    indent: usize,
) {
    if let Some(fault) = unbacked_transfer_fault(target, domain)
        .or_else(|| guarded_unmapped_transfer_fault(target, transfer_pc, Some(31), domain))
    {
        let pad = " ".repeat(indent);
        let _ = writeln!(out, "{pad}break 'turn {fault};");
    } else if domain.calls.pinned_host(target) {
        let pad = " ".repeat(indent);
        let _ = writeln!(
            out,
            "{pad}break 'turn BlockExit::HostCall {{ vram: GuestPc::new({target:#010X}), resume: ExecutionKey::new(expected_bank, GuestPc::new({resume:#010X})) }};"
        );
    } else if domain.calls == LinkCallLowering::RuntimeResolved || !domain.contains(target) {
        emit_resolve_call(out, target, resume, indent);
    } else {
        emit_proven_or_resolved_transfer(out, target, domain, indent);
    }
}

fn emit_resolve_call(out: &mut String, target: u32, resume: u32, indent: usize) {
    let pad = " ".repeat(indent);
    let _ = writeln!(
        out,
        "{pad}break 'turn BlockExit::ResolveCall {{ source_bank: expected_bank, target_pc: GuestPc::new({target:#010X}), resume: ExecutionKey::new(expected_bank, GuestPc::new({resume:#010X})) }};"
    );
}

fn emit_resolve_transfer(out: &mut String, target: u32, indent: usize) {
    let pad = " ".repeat(indent);
    let _ = writeln!(
        out,
        "{pad}break 'turn BlockExit::ResolveTransfer {{ source_bank: expected_bank, target_pc: GuestPc::new({target:#010X}) }};"
    );
}

/// `CACHE`, which reads and writes the tags of the instruction cache. `words` is
/// how many words of the turn it is the last of. A span never runs one, so there
/// is no such arm on the issue clock.
fn emit_cache(out: &mut String, instr: Instruction, words: &str, fault: MemFault) -> bool {
    let Instruction::Cache { op, base, off } = instr else {
        return false;
    };
    debug_assert!(!fault.in_span(), "a span never runs CACHE");
    let _ = writeln!(
        out,
        "            if let Err(__fa) = fn64_cpu_runtime::cpi::cache_instruction(ctx, {op}, {}, Some(fn64_cpu_runtime::cpi::TurnFetch::generated(entry.pc.get(), {words}))) {{ {} }}",
        fault.address(base, off),
        fault.finish()
    );
    true
}

fn emit_annul(out: &mut String, domain: &ExecutionDomain<'_>) {
    if domain.is_issue() {
        out.push_str("            annulled = 1;\n");
        return;
    }
    let _ = writeln!(out, "            ctx.advance_cop0_random(1);");
}

#[allow(clippy::too_many_arguments)]
fn emit_bank_control_transfer(
    out: &mut String,
    instr: Instruction,
    vram: u32,
    delay: Option<Instruction>,
    [branch_word, slot_word]: [u32; 2],
    bank: BankId,
    domain: &ExecutionDomain<'_>,
) {
    use Instruction::*;
    let delay_vram = vram + 4;
    if delay.is_some_and(|delay| delay.is_prohibited_in_delay_slot()) {
        let _ = writeln!(out, "            // delay: {delay_vram:#010X}: {delay:?}");
        let _ = writeln!(
            out,
            "            let chain = fn64_cpu_runtime::run_jump_chain(ExecutionKey::new(expected_bank, GuestPc::new({vram:#010X})), [{branch_word:#010X}, {slot_word:#010X}], executed - 2, budget, ctx, mem);"
        );
        // Nothing retired: the interpreter stopped at a word that it cannot run.
        out.push_str("            if chain.instructions == executed - 2 { break 'fault chain; }\n");
        // The address of an unaligned target counts, but is not fetched.
        out.push_str("            unfetched = chain.instructions.saturating_sub(executed);\n");
        out.push_str("            executed = chain.instructions;\n");
        out.push_str("            break 'turn chain.exit;\n");
        return;
    }
    let target = branch_target(&instr, vram);
    let fallthrough = delay_vram + 4;
    if !domain.is_issue() {
        let _ = writeln!(out, "            ctx.advance_cop0_random(1);");
    }
    let emit_delay = |out: &mut String| {
        if let Some(delay) = delay {
            let _ = writeln!(out, "            // delay: {delay_vram:#010X}: {delay:?}");
            if domain.is_issue() && reads_the_account(slot_word) {
                out.push_str("            account.pay_for_a_read(ctx, executed, executed - 1);\n");
            }
            emit_bank_optional_coprocessor_guard(
                out,
                delay,
                delay_vram,
                vram,
                true,
                true,
                domain.clock,
            );
            if !domain.is_issue() {
                emit_bank_privilege_guard(
                    out,
                    delay,
                    delay_vram,
                    vram,
                    true,
                    true,
                    domain.dynamic_turns,
                    domain.clock,
                );
            }
            let fault = MemFault::Fault {
                pc: delay_vram,
                epc: vram,
                branch_delay: true,
                retired: "(executed - 2)",
                clock: domain.clock,
            };
            if !emit_cache(out, delay, "executed", fault)
                && !emit_bank_overflow(out, delay, delay_vram, vram, true, true, domain.clock)
                && !emit_bank_fpu_trap(out, delay, delay_vram, vram, true, true, domain.clock)
                && !emit_bank_exception(out, delay, delay_vram, vram, true, true, domain.clock)
                && (domain.is_issue()
                    || !emit_bank_address_exception(out, delay, delay_vram, vram, true, bank, true))
            {
                emit_straight(out, delay, &fault);
            }
            if !domain.is_issue() {
                let _ = writeln!(out, "            ctx.advance_cop0_random(1);");
            }
        }
    };

    let self_pause = target == Some(vram)
        && (matches!(instr, J { .. }) || matches!(instr, Beq { rs: 0, rt: 0, .. }));
    if self_pause {
        emit_delay(out);
        let _ = writeln!(
            out,
            "            break 'turn BlockExit::Yield(ExecutionKey::new(expected_bank, GuestPc::new({vram:#010X})));"
        );
        return;
    }

    match instr {
        Jr { rs } => {
            // The target is read before the delay slot. A delay instruction
            // that writes `rs` must not redirect the already-issued jump.
            let _ = writeln!(out, "            let target = ctx.r_u32({rs});");
            emit_wide_target(out, domain, rs);
            emit_delay(out);
            emit_runtime_transfer(out, bank, domain, vram, rs, None, 12);
        }
        Jalr { rd, rs } => {
            let _ = writeln!(out, "            let target = ctx.r_u32({rs});");
            emit_wide_target(out, domain, rs);
            let _ = writeln!(
                out,
                "            ctx.set_r32({rd}, {fallthrough:#010X}u32 as i32);"
            );
            emit_delay(out);
            emit_runtime_transfer(out, bank, domain, vram, rs, Some(fallthrough), 12);
        }
        J { .. } => {
            emit_delay(out);
            let exit = static_target_expression(target.expect("J has target"), vram, None, domain);
            let _ = writeln!(out, "            break 'turn {exit};");
        }
        Jal { .. } => {
            let _ = writeln!(
                out,
                "            ctx.set_r32(31, {fallthrough:#010X}u32 as i32);"
            );
            emit_delay(out);
            emit_call_transfer(
                out,
                target.expect("JAL has target"),
                vram,
                fallthrough,
                domain,
                12,
            );
        }
        Bltzal { .. } | Bgezal { .. } | Bltzall { .. } | Bgezall { .. } => {
            let condition = branch_condition(&instr).expect("link branch has condition");
            let target = target.expect("link branch has target");
            let _ = writeln!(out, "            let take = {condition};");
            let _ = writeln!(
                out,
                "            ctx.set_r32(31, {fallthrough:#010X}u32 as i32);"
            );
            if instr.is_branch_likely() {
                let _ = writeln!(out, "            if take {{");
                emit_delay(out);
                emit_call_transfer(out, target, vram, fallthrough, domain, 16);
                let _ = writeln!(out, "            }}");
                emit_annul(out, domain);
                emit_proven_or_resolved_transfer(out, fallthrough, domain, 12);
            } else {
                if domain.calls.exits_as_call(target) {
                    let _ = writeln!(out, "            if take {{");
                    emit_delay(out);
                    emit_call_transfer(out, target, vram, fallthrough, domain, 16);
                    let _ = writeln!(out, "            }}");
                    emit_delay(out);
                    emit_proven_or_resolved_transfer(out, fallthrough, domain, 12);
                } else {
                    emit_delay(out);
                    emit_conditional_transfer(out, target, vram, Some(31), fallthrough, domain);
                }
            }
        }
        _ if instr.is_branch_likely() => {
            let condition = branch_condition(&instr).expect("likely branch has condition");
            let target = target.expect("likely branch has target");
            let _ = writeln!(out, "            if {condition} {{");
            emit_delay(out);
            let exit = static_target_expression(target, vram, None, domain);
            let _ = writeln!(out, "                break 'turn {exit};");
            let _ = writeln!(out, "            }}");
            emit_annul(out, domain);
            emit_proven_or_resolved_transfer(out, fallthrough, domain, 12);
        }
        _ => {
            let condition = branch_condition(&instr).expect("branch has condition");
            let target = target.expect("branch has target");
            let _ = writeln!(out, "            let take = {condition};");
            emit_delay(out);
            emit_conditional_transfer(out, target, vram, None, fallthrough, domain);
        }
    }
}

/// Keep a jump target that is no 32-bit address, for [`emit_runtime_transfer`].
/// A span ends before such a jump.
fn emit_wide_target(out: &mut String, domain: &ExecutionDomain<'_>, rs: u8) {
    if !domain.is_issue() {
        let _ = writeln!(
            out,
            "            let wide = fn64_cpu_runtime::WidePc::new(ctx.r({rs}));"
        );
    }
}

fn emit_runtime_transfer(
    out: &mut String,
    bank: BankId,
    domain: &ExecutionDomain<'_>,
    source_pc: u32,
    source_register: u8,
    resume: Option<u32>,
    indent: usize,
) {
    let pad = " ".repeat(indent);
    let link_pc = resume.map_or_else(|| "None".to_string(), |pc| format!("Some({pc:#010X})"));
    if !domain.is_issue() {
        let _ = writeln!(
            out,
            "{pad}if wide.is_some() {{ ctx.wide_pc = wide; break 'turn BlockExit::WideTransfer {{ source_bank: expected_bank }}; }}"
        );
    }
    let _ = writeln!(
        out,
        "{pad}ctx.record_indirect_transfer({:#018X}, {source_pc:#010X}, {source_register}, target, {link_pc});",
        bank.get()
    );
    if resume.is_none() {
        let _ = writeln!(out, "{pad}if ctx.is_thread_return(target) {{");
        let _ = writeln!(out, "{pad}    break 'turn BlockExit::ThreadReturn;");
        let _ = writeln!(out, "{pad}}}");
    }
    // A span ends before a jump to a misaligned target.
    if !domain.is_issue() {
        let _ = writeln!(out, "{pad}if target & 3 != 0 {{");
        let _ = writeln!(
            out,
            "{pad}    let at = ExecutionKey::new(expected_bank, GuestPc::new(target));"
        );
        let _ = writeln!(out, "{pad}    if executed >= budget.get() {{");
        let _ = writeln!(out, "{pad}        break 'turn BlockExit::Checkpoint(at);");
        let _ = writeln!(out, "{pad}    }}");
        let _ = writeln!(out, "{pad}    executed += 1;");
        let _ = writeln!(out, "{pad}    unfetched = 1;");
        let _ = writeln!(
            out,
            "{pad}    break 'turn BlockExit::Fault(CpuFault::instruction_address_error(at));"
        );
        let _ = writeln!(out, "{pad}}}");
    }
    if let Some(resume) = resume {
        let _ = writeln!(
            out,
            "{pad}break 'turn BlockExit::ResolveCall {{ source_bank: expected_bank, target_pc: GuestPc::new(target), resume: ExecutionKey::new(expected_bank, GuestPc::new({resume:#010X})) }};"
        );
    } else {
        let condition = domain.runtime_condition("target");
        let _ = writeln!(out, "{pad}if {condition} {{");
        let _ = writeln!(
            out,
            "{pad}    break 'turn BlockExit::Transfer(ExecutionKey::new(expected_bank, GuestPc::new(target)));"
        );
        let _ = writeln!(out, "{pad}}}");
        let _ = writeln!(
            out,
            "{pad}break 'turn BlockExit::ResolveTransfer {{ source_bank: expected_bank, target_pc: GuestPc::new(target) }};"
        );
    }
}

fn emit_conditional_transfer(
    out: &mut String,
    target: u32,
    transfer_pc: u32,
    link_register: Option<u8>,
    fallthrough: u32,
    domain: &ExecutionDomain<'_>,
) {
    let target_expr = static_target_expression(target, transfer_pc, link_register, domain);
    let fallthrough_expr = transfer_expression(fallthrough, domain);
    let _ = writeln!(
        out,
        "            break 'turn if take {{ {target_expr} }} else {{ {fallthrough_expr} }};"
    );
}

fn static_target_expression(
    target: u32,
    transfer_pc: u32,
    link_register: Option<u8>,
    domain: &ExecutionDomain<'_>,
) -> String {
    unbacked_transfer_fault(target, domain)
        .or_else(|| guarded_unmapped_transfer_fault(target, transfer_pc, link_register, domain))
        .unwrap_or_else(|| transfer_expression(target, domain))
}

fn transfer_expression(target: u32, domain: &ExecutionDomain<'_>) -> String {
    if domain.contains(target) {
        format!(
            "BlockExit::Transfer(ExecutionKey::new(expected_bank, GuestPc::new({target:#010X})))"
        )
    } else {
        format!(
            "BlockExit::ResolveTransfer {{ source_bank: expected_bank, target_pc: GuestPc::new({target:#010X}) }}"
        )
    }
}

/// The (in-function) target vram of a branch/jump instruction, if it has a
/// statically known one. `jr`/`jalr` (register-indirect) return `None`.
pub fn branch_target(instr: &Instruction, vram: u32) -> Option<u32> {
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
        // Absolute jumps: target = (delay_slot_pc & 0xF0000000) | (target << 2).
        J { target } | Jal { target } => Some((vram.wrapping_add(4) & 0xF000_0000) | (target << 2)),
        _ => None,
    }
}

/// Rust condition expression for a conditional branch.
fn branch_condition(instr: &Instruction) -> Option<String> {
    use Instruction::*;
    Some(match *instr {
        Beq { rs, rt, .. } | Beql { rs, rt, .. } => format!("{} == {}", r(rs), r(rt)),
        Bne { rs, rt, .. } | Bnel { rs, rt, .. } => format!("{} != {}", r(rs), r(rt)),
        Blez { rs, .. } | Blezl { rs, .. } => format!("{} <= 0", rs64(rs)),
        Bgtz { rs, .. } | Bgtzl { rs, .. } => format!("{} > 0", rs64(rs)),
        Bltz { rs, .. } | Bltzl { rs, .. } | Bltzal { rs, .. } | Bltzall { rs, .. } => {
            format!("{} < 0", rs64(rs))
        }
        Bgez { rs, .. } | Bgezl { rs, .. } | Bgezal { rs, .. } | Bgezall { rs, .. } => {
            format!("{} >= 0", rs64(rs))
        }
        Bc1t { .. } | Bc1tl { .. } => "ctx.fpu_cond".to_string(),
        Bc1f { .. } | Bc1fl { .. } => "!ctx.fpu_cond".to_string(),
        Bc0t { .. } | Bc0tl { .. } => "ctx.cop0_cond".to_string(),
        Bc0f { .. } | Bc0fl { .. } => "!ctx.cop0_cond".to_string(),
        _ => return None,
    })
}

/// Register read expression as typed Rust. `$zero` folds to a literal `0`.
// Straight-line instruction emission lives in a child module; the glob
// pair below keeps every existing unqualified call site on both sides
// working without touching them.
mod ops;
use ops::*;

/// Emit a control transfer (branch/jump) plus its delay slot. The delay slot
/// runs first (unconditionally for normal branches; only when taken for
/// branch-likely). Then `pc` is assigned to the successor block.
#[allow(clippy::too_many_arguments)]
fn emit_control_transfer(
    out: &mut String,
    instr: Instruction,
    vram: u32,
    delay: Option<Instruction>,
    delay_vram: u32,
    base: u32,
    func_end: u32,
    resolver: &dyn CallResolver,
) {
    use Instruction::*;
    let target = branch_target(&instr, vram);
    let fallthrough = delay_vram + 4;
    // Whether an absolute target lands inside THIS function (so it is a local
    // block, resolved via `pc = ...`), or outside it (an inter-function call
    // the resolver decides how to emit).
    let in_func = |t: u32| t >= base && t < func_end;

    // A conditional branch whose target leaves this function is a *tail call*,
    // exactly like the inter-function `J` arm below: the target's own `jr $ra`
    // returns to OUR caller. Assigning such a target to the local `pc`
    // dispatcher instead would land in the `match`'s `_ =>` catch-all, because
    // the leader set (see `emit_function_resolved`) deliberately only admits
    // in-function targets.
    //
    // WM2000 makes this reachable: `func_80038480`'s true body ends at
    // `0x800385F0` (`disasm/symbol_addrs.txt`: `func_800385F0 ... size:0x60`),
    // and `beqz $v1, 0x800385F0` at `0x800384D8` branches to it.
    //
    // Returns the emitted taken-arm source, or `None` when the target is local.
    let escaping_taken_arm = |t: u32| -> Option<String> {
        if in_func(t) {
            return None;
        }
        Some(match resolver.resolve(t) {
            CallTarget::Direct(name) => {
                format!("call_host_or_recompiled({t:#010X}, {name}, ctx, mem); return;")
            }
            CallTarget::Indirect => format!("lookup({t:#010X})(ctx, mem); return;"),
        })
    };

    // A function whose LAST instruction is a call (`JAL`/`JALR`) or a
    // conditional branch has a *fallthrough* address one past its end. Writing
    // `pc = <func_end>` sends the local dispatcher into its `_ =>` catch-all
    // and aborts with "jumped to unmapped vram", even though the guest is
    // simply running on into the next function.
    //
    // WM2000's `func_8011F67C` (size 0x7FC) ends with `jal func_800E7B64` at
    // 0x8011FE70 plus its delay slot; 0x8011FE78 is the next real function.
    // Four functions ROM-wide have this shape.
    //
    // Emitting the fallthrough as a resolved tail call is the same treatment
    // the inter-function `J` arm already gives an escaping jump, and it keeps
    // the "never guess a target" rule: an unresolved fallthrough goes to
    // `lookup`, which traps with the exact vram.
    let fallthrough_tail = |t: u32| -> Option<String> {
        if in_func(t) {
            return None;
        }
        Some(match resolver.resolve(t) {
            CallTarget::Direct(name) => {
                format!("call_host_or_recompiled({t:#010X}, {name}, ctx, mem); return;")
            }
            CallTarget::Indirect => format!("lookup({t:#010X})(ctx, mem); return;"),
        })
    };
    // Emits the post-call fallthrough: a local `pc =` when it stays inside the
    // body, a resolved tail call when the function ends here.
    let emit_fallthrough = |out: &mut String| match fallthrough_tail(fallthrough) {
        Some(tail) => {
            let _ = writeln!(out, "            {tail}");
        }
        None => {
            let _ = writeln!(out, "            pc = {fallthrough:#010X}; continue 'run;");
        }
    };

    let emit_delay = |out: &mut String| {
        if let Some(d) = delay {
            let _ = writeln!(out, "            // delay: {:#010X}: {:?}", delay_vram, d);
            FunctionArm::default().emit_word(out, d, vram, true);
        }
    };

    // N64Recomp's MIT `recompilation.cpp:489-496` treats an unconditional
    // `j`/pseudo-`b` to its own address as the cooperative idle-loop boundary
    // `pause_self`, rather than burning the host CPU forever. Preserve the
    // delay slot and branch back after each resume so the typed coroutine path
    // has the same repeated-yield semantics.
    let self_pause = target == Some(vram)
        && (matches!(instr, J { .. }) || matches!(instr, Beq { rs: 0, rt: 0, .. }));
    if self_pause {
        let _ = writeln!(out, "            pause_self();");
        emit_delay(out);
        let _ = writeln!(out, "            pc = {vram:#010X}; continue 'run;");
        return;
    }

    match instr {
        Jr { rs } => {
            // `jr $ra` is a return; any other register is an indirect tail call.
            if rs == 31 {
                emit_delay(out);
                let _ = writeln!(out, "            return;");
            } else {
                // N64Recomp lowers a recognized local jump table to `goto`
                // labels inside this function (`recompilation.cpp:462-483`).
                // Preserve the general machine-level form: a computed target
                // in this function resumes our local pc dispatcher; only an
                // address outside the body is an indirect function tail-call.
                let _ = writeln!(out, "            let _target = ctx.r_u32({});", rs);
                // The jump target is captured before the delay slot. This
                // ordering matters when the delay instruction writes `rs`.
                emit_delay(out);
                let _ = writeln!(
                    out,
                    "            if _target >= {base:#010X} && _target < {func_end:#010X} {{ pc = _target; continue 'run; }}"
                );
                let _ = writeln!(out, "            lookup(_target)(ctx, mem); return;");
            }
        }
        J { .. } => {
            emit_delay(out);
            let t = target.unwrap();
            if in_func(t) {
                // Local jump: transfer control to the block at `t`.
                let _ = writeln!(out, "            pc = {:#010X}; continue 'run;", t);
            } else {
                // Inter-function `J` is a tail call: invoke the target, then
                // return (the target's `jr $ra` returns to OUR caller).
                match resolver.resolve(t) {
                    CallTarget::Direct(name) => {
                        let _ = writeln!(
                            out,
                            "            call_host_or_recompiled({:#010X}, {}, ctx, mem); return;",
                            t, name
                        );
                    }
                    CallTarget::Indirect => {
                        let _ = writeln!(out, "            lookup({:#010X})(ctx, mem); return;", t);
                    }
                }
            }
        }
        Jal { .. } => {
            // Link: $ra = address after the delay slot. Emit the address as a
            // `u32` literal + `as i32` so a high (bit-31-set) return address
            // like 0x80002008 is not an out-of-range `i32` literal.
            let _ = writeln!(
                out,
                "            ctx.set_r32(31, {:#010X}u32 as i32);",
                fallthrough
            );
            emit_delay(out);
            let t = target.unwrap();
            match resolver.resolve(t) {
                CallTarget::Direct(name) => {
                    let _ = writeln!(
                        out,
                        "            call_host_or_recompiled({:#010X}, {}, ctx, mem);",
                        t, name
                    );
                }
                CallTarget::Indirect => {
                    let _ = writeln!(out, "            lookup({:#010X})(ctx, mem);", t);
                }
            }
            let _ = writeln!(
                out,
                "            if ctx.function_exception_pending() {{ return; }}"
            );
            emit_fallthrough(out);
        }
        Jalr { rd, rs } => {
            // JALR reads the target before writing the link; this matters when
            // rd == rs. Register zero remains zero (rd=0 discards the link).
            let _ = writeln!(out, "            let _target = ctx.r_u32({});", rs);
            let _ = writeln!(
                out,
                "            ctx.set_r32({}, {:#010X}u32 as i32);",
                rd, fallthrough
            );
            emit_delay(out);
            let _ = writeln!(out, "            lookup(_target)(ctx, mem);");
            let _ = writeln!(
                out,
                "            if ctx.function_exception_pending() {{ return; }}"
            );
            emit_fallthrough(out);
        }
        Bltzal { .. } | Bgezal { .. } => {
            // Conditional branch-and-link.
            let c = branch_condition(&instr).unwrap();
            let t = target.unwrap();
            let _ = writeln!(out, "            let _take = {};", c);
            let _ = writeln!(
                out,
                "            ctx.set_r32(31, {:#010X}u32 as i32);",
                fallthrough
            );
            emit_delay(out);
            let _ = writeln!(
                out,
                "            pc = if _take {{ {:#010X} }} else {{ {:#010X} }}; continue 'run;",
                t, fallthrough
            );
        }
        Bltzall { .. } | Bgezall { .. } => {
            let c = branch_condition(&instr).unwrap();
            let t = target.unwrap();
            let _ = writeln!(
                out,
                "            ctx.set_r32(31, {:#010X}u32 as i32);",
                fallthrough
            );
            let _ = writeln!(out, "            if {} {{", c);
            emit_delay(out);
            let _ = writeln!(out, "                pc = {:#010X};", t);
            let _ = writeln!(out, "            }} else {{");
            let _ = writeln!(out, "                pc = {:#010X};", fallthrough);
            let _ = writeln!(out, "            }} continue 'run;");
        }
        _ if instr.is_branch_likely() => {
            // Branch-likely: delay slot is executed ONLY when the branch is
            // taken. Evaluate condition, then run delay slot inside the taken
            // arm.
            let c = branch_condition(&instr).unwrap();
            let t = target.unwrap();
            let _ = writeln!(out, "            if {} {{", c);
            emit_delay(out);
            match escaping_taken_arm(t) {
                Some(tail) => {
                    let _ = writeln!(out, "                {tail}");
                    let _ = writeln!(out, "            }}");
                    let _ = writeln!(
                        out,
                        "            pc = {:#010X}; continue 'run;",
                        fallthrough
                    );
                }
                None => {
                    let _ = writeln!(out, "                pc = {:#010X};", t);
                    let _ = writeln!(out, "            }} else {{");
                    let _ = writeln!(out, "                pc = {:#010X};", fallthrough);
                    let _ = writeln!(out, "            }} continue 'run;");
                }
            }
        }
        _ => {
            // Normal conditional branch: delay slot runs unconditionally.
            let c = branch_condition(&instr).unwrap();
            let t = target.unwrap();
            let _ = writeln!(out, "            let _take = {};", c);
            emit_delay(out);
            match escaping_taken_arm(t) {
                Some(tail) => {
                    let _ = writeln!(out, "            if _take {{ {tail} }}");
                    emit_fallthrough(out);
                }
                None => match fallthrough_tail(fallthrough) {
                    // Taken target is local but the function ENDS here, so the
                    // not-taken path runs on into the next function.
                    Some(tail) => {
                        let _ = writeln!(
                            out,
                            "            if _take {{ pc = {t:#010X}; continue 'run; }}"
                        );
                        let _ = writeln!(out, "            {tail}");
                    }
                    None => {
                        let _ = writeln!(
                            out,
                            "            pc = if _take {{ {:#010X} }} else {{ {:#010X} }}; continue 'run;",
                            t, fallthrough
                        );
                    }
                },
            }
        }
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    #[test]
    fn cop1_guards_only_cover_congruent_transfers_in_one_arm() {
        const WORD: u32 = 0xc482_0000;
        const DOUBLE: u32 = 0xf482_0000;
        const JR: u32 = 0x03e0_0008;
        let guards = |words: &[u32]| {
            emit_function(&FuncInput {
                name: "transfer",
                vram: 0x8000_1000,
                words,
            })
            .matches("enter_cop1_transfer_fault")
            .count()
        };
        assert_eq!(guards(&[DOUBLE, WORD | 4, DOUBLE | 8, JR, 0]), 1);
        assert_eq!(guards(&[WORD, DOUBLE, JR, 0]), 2);
        assert_eq!(guards(&[WORD, WORD | 1, JR, 0]), 2);
        assert_eq!(guards(&[WORD, WORD | 1 << 21, JR, 0]), 2);
        assert_eq!(guards(&[WORD, 0x2484_0001, WORD, JR, 0]), 2);
        assert_eq!(guards(&[WORD, 0x4080_6000, WORD, JR, 0]), 2);
        // The branch can bypass the first load and enter at the second one.
        assert_eq!(guards(&[0x1000_0002, 0, WORD, WORD, JR, WORD]), 3);
    }

    #[test]
    fn play_clock_is_resolved_before_emitting_a_runner() {
        let words = [0x8fa8_0000, 0x1000_0001, 0x8fa9_0000];
        let bank = BankId::new(1);
        let vram = 0x8000_2000;
        let end = vram + words.len() as u32 * 4;
        let calls = LinkCallLowering::RuntimeResolved;
        let name = "clock";
        let dense = DenseBankShardInput {
            name,
            bank,
            words: &words,
            image_vram_start: vram,
            image_vram_end: end,
            artifact_vram_start: vram,
            artifact_vram_end: end,
            shard_vram_start: vram,
            delay_lookahead: None,
            verify_live_words: true,
        };
        let sparse = SparseBankInput {
            name,
            bank,
            blocks: &[BankBlockInput {
                vram,
                words: &words,
            }],
            verify_live_words: true,
        };
        let fixed = crate::TurnBlock {
            start_va: vram,
            words: &words,
            next_word: None,
            code_follows: false,
        }
        .emit(
            &crate::TurnBank {
                bank,
                extent: vram..end,
                calls,
            },
            128,
            |_| name.into(),
        )
        .unwrap();
        assert_eq!(fixed.len(), 1);
        for src in [
            emit_bank_runner(
                &BankInput {
                    name,
                    bank,
                    vram,
                    words: &words,
                },
                calls,
            ),
            emit_dense_bank_shard_runner_function(&dense, calls).unwrap(),
            emit_dense_bank_shard_runner_function_with_delay_predecessor(&dense, false, calls)
                .unwrap(),
            emit_sparse_bank_runner(&sparse, calls),
            emit_sparse_bank_runner_function(&sparse, calls),
            fixed.into_iter().next().unwrap().source,
        ] {
            for dynamic in ["transfer_policy()", "policy.is_some()", "issue_timing()"] {
                assert!(!src.contains(dynamic), "runtime clock decision: {dynamic}");
            }
            if fn64_runtime::TimingRevision::PLAY == fn64_runtime::TimingRevision::Issue {
                assert!(src.contains("TransferPolicy::Carry"));
                assert!(src.contains("TurnAccount::open("));
                continue;
            }
            assert_eq!(src.matches("cpi::charge_turn(").count(), 2);
            for dormant in ["TurnAccount", "WORD_COSTS", "span::"] {
                assert!(!src.contains(dormant), "dormant block work: {dormant}");
            }
            assert!(!src.contains("'run: loop"), "bank runner must be acyclic");
            assert!(!src.contains("continue 'run"), "bank runner must not loop back");
            assert!(!src.contains("macro_rules!"), "bank runner must not emit per-function macros");
            assert!(!src.contains("clock!("), "bank runner must not emit clock! macro calls");
            assert!(!src.contains("finish!("), "bank runner must not emit finish! macro calls");
        }
    }

    #[test]
    fn flattened_fixed_turn_preserves_holes_and_overlapping_segments() {
        // Two valid turns separated by an unreached hole (SYNC = 0x0000_000F),
        // followed by a 65-word straight run ending in a return so word 63 has
        // overlapping `ends = true, continues = true`.
        const ADDIU: u32 = 0x2402_0001;
        const JR_RA: u32 = 0x03E0_0008;
        const SYNC: u32 = 0x0000_000F;
        let mut words = vec![ADDIU, JR_RA, 0, SYNC];
        let run_start = words.len();
        words.extend(std::iter::repeat_n(ADDIU, 65));
        words.extend([JR_RA, 0]);
        let start_va = 0x8010_0000;
        let end_va = start_va + words.len() as u32 * 4;
        let shards = crate::TurnBlock {
            start_va,
            words: &words,
            next_word: None,
            code_follows: false,
        }
        .emit(
            &crate::TurnBank {
                bank: BankId::new(9),
                extent: start_va..end_va,
                calls: LinkCallLowering::RuntimeResolved,
            },
            256,
            |i| format!("flat_{i}"),
        )
        .unwrap();
        assert_eq!(shards.len(), 1);
        let src = &shards[0].source;
        assert!(!src.contains("'run: loop"));
        assert!(!src.contains("continue 'run"));
        // Hole at word 3 (0x8010_000C) must not be inside any range or arm.
        assert!(!src.contains("0x8010000C"), "unreached hole leaked into arms:\n{src}");
        // Overlapping segment starts at word 4 (0x8010_0010) and runs continuously
        // past word 67 (0x8010_010C, where turn from word 4 ends while turn from
        // word 5 continues) all the way through the trailing JR_RA at word 69.
        let seg_first = start_va + run_start as u32 * 4;
        let seg_last = start_va + (run_start + 65) as u32 * 4;
        assert!(
            src.contains(&format!("{seg_first:#010X}..={seg_last:#010X} => {{")),
            "overlapping fixed-turn run must stay one contiguous segment:\n{src}"
        );
        assert!(src.contains("== turn_end"), "interior turn_end exit must be preserved");
    }

    #[test]
    fn flattened_cache_emits_fault_epilogue_on_block_and_refuses_on_issue() {
        // Pure-ALU + CACHE (straight and in delay slot) with zero loads/stores
        // so the `'fault` epilogue presence depends solely on `emit_cache`.
        const ADDIU: u32 = 0x2408_0001;
        const CACHE_INV: u32 = 0xBD40_0002;
        const BEQ_NEXT: u32 = 0x1000_0001;
        const JR_RA: u32 = 0x03E0_0008;
        let straight = [ADDIU, CACHE_INV, ADDIU, JR_RA, 0];
        let delay_slot = [ADDIU, BEQ_NEXT, CACHE_INV, JR_RA, 0];
        let bank = BankId::new(11);
        let vram = 0x8010_0000;
        let calls = LinkCallLowering::RuntimeResolved;

        for (label, words) in [("straight", &straight[..]), ("delay_slot", &delay_slot[..])] {
            let end = vram + words.len() as u32 * 4;
            let dense = TurnClock(None)
                .dense(
                    &DenseBankShardInput {
                        name: "cache_dense",
                        bank,
                        image_vram_start: vram,
                        image_vram_end: end,
                        artifact_vram_start: vram,
                        artifact_vram_end: end,
                        shard_vram_start: vram,
                        words,
                        delay_lookahead: None,
                        verify_live_words: true,
                    },
                    calls,
                )
                .unwrap();
            let sparse = TurnClock(None).sparse(
                &SparseBankInput {
                    name: "cache_sparse",
                    bank,
                    blocks: &[BankBlockInput { vram, words }],
                    verify_live_words: true,
                },
                calls,
            );
            let fixed = crate::TurnBlock {
                start_va: vram,
                words,
                next_word: None,
                code_follows: false,
            }
            .emit_for_clock(
                TurnClock(None),
                &crate::TurnBank {
                    bank,
                    extent: vram..end,
                    calls,
                },
                128,
                |_| "cache_fixed".into(),
            )
            .unwrap()
            .remove(0)
            .source;

            for (kind, src) in [("dense", &dense), ("sparse", &sparse), ("fixed", &fixed)] {
                assert!(!src.contains("'run: loop"), "{label} {kind}");
                assert!(!src.contains("macro_rules!"), "{label} {kind}");
                if kind == "fixed" && label == "delay_slot" {
                    // Fixed-turn shards refuse entries whose branch has CACHE
                    // in its delay slot (`TURN_WORDS[0..2] == [0, 0]`), while
                    // direct entry at word 2 still runs CACHE natively.
                    assert!(src.contains("const TURN_WORDS: &[u8] = &[0, 0, 1, 2, 0];"), "{src}");
                }
                assert!(src.contains("cpi::cache_instruction("), "{label} {kind}:\n{src}");
                assert!(
                    src.contains("break 'fault finish_data_access_error("),
                    "{label} {kind}:\n{src}"
                );
                assert!(src.contains("let run = 'fault: {"), "{label} {kind}:\n{src}");
                assert_eq!(src.matches("cpi::charge_turn(").count(), 2, "{label} {kind}");
            }

            #[cfg(feature = "clock-fixtures")]
            {
                let issue = TurnClock::fixture(Some(fn64_cpu_runtime::cpi::TransferPolicy::Carry));
                let dense_i = issue
                    .dense(
                        &DenseBankShardInput {
                            name: "cache_dense_i",
                            bank,
                            image_vram_start: vram,
                            image_vram_end: end,
                            artifact_vram_start: vram,
                            artifact_vram_end: end,
                            shard_vram_start: vram,
                            words,
                            delay_lookahead: None,
                            verify_live_words: true,
                        },
                        calls,
                    )
                    .unwrap();
                let sparse_i = issue.sparse(
                    &SparseBankInput {
                        name: "cache_sparse_i",
                        bank,
                        blocks: &[BankBlockInput { vram, words }],
                        verify_live_words: true,
                    },
                    calls,
                );
                let fixed_i = crate::TurnBlock {
                    start_va: vram,
                    words,
                    next_word: None,
                    code_follows: false,
                }
                .emit_for_clock(
                    issue,
                    &crate::TurnBank {
                        bank,
                        extent: vram..end,
                        calls,
                    },
                    128,
                    |_| "cache_fixed_i".into(),
                )
                .unwrap()
                .remove(0)
                .source;
                for (kind, src) in [
                    ("dense_issue", &dense_i),
                    ("sparse_issue", &sparse_i),
                    ("fixed_issue", &fixed_i),
                ] {
                    assert!(!src.contains("'run: loop"), "{label} {kind}");
                    assert!(!src.contains("cpi::cache_instruction("), "{label} {kind}:\n{src}");
                    assert!(!src.contains("break 'fault "), "{label} {kind}:\n{src}");
                    if !(kind == "fixed_issue" && label == "delay_slot") {
                        assert!(
                            src.contains("break 'turn BlockExit::Checkpoint("),
                            "{label} {kind}:\n{src}"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod escaping_branch_tests {
    use super::*;
    use crate::module::SymbolTable;

    /// WM2000 `func_80038480` at its true size `0x170` ends with
    /// `beqz $v1, 0x800385F0` at `0x800384D8` — a *conditional* branch whose
    /// target is the NEXT function. Until the conditional arm learned to route
    /// an escaping target through the resolver, it emitted a bare
    /// `pc = 0x800385F0; continue 'run;` into a `match` that has no such arm,
    /// which the `_ =>` catch-all turns into `unreachable!`.
    #[test]
    fn conditional_branch_out_of_the_function_is_a_resolved_tail_call() {
        // beqz $v1, +0x114 (0x800384D8 -> 0x800385F0), nop, jr $ra, nop
        let words = [0x1060_0045u32, 0x0000_0000, 0x03E0_0008, 0x0000_0000];
        let symbols = SymbolTable::from_entries([("func_800385F0", 0x8003_85F0u32)]);
        let src = emit_function_resolved(
            &FuncInput {
                name: "func_80038480",
                vram: 0x8003_84D8,
                words: &words,
            },
            &symbols,
        );
        assert!(
            src.contains("call_host_or_recompiled(0x800385F0, func_800385F0, ctx, mem); return;"),
            "escaping conditional branch must tail-call the resolved target:\n{src}"
        );
        assert!(
            !src.contains("pc = 0x800385F0"),
            "must never assign an out-of-function pc into the local dispatcher:\n{src}"
        );
        // The not-taken path must still fall through locally, not tail-call.
        assert!(
            src.contains("pc = 0x800384E0; continue 'run;"),
            "the not-taken arm must fall through to the next local block:\n{src}"
        );
    }

    /// Positive control for the mechanism above: an IN-function conditional
    /// branch must keep the plain two-way `pc =` form. Without this the test
    /// above would also pass if every conditional branch became a tail call.
    #[test]
    fn conditional_branch_inside_the_function_stays_a_local_pc_assignment() {
        // beqz $v1, +2 (0x80038480 -> 0x8003848C), nop, nop, jr $ra, nop
        let words = [
            0x1060_0002u32,
            0x0000_0000,
            0x0000_0000,
            0x03E0_0008,
            0x0000_0000,
        ];
        let src = emit_function_resolved(
            &FuncInput {
                name: "func_80038480",
                vram: 0x8003_8480,
                words: &words,
            },
            &SymbolTable::from_entries([("elsewhere", 0x8003_848Cu32)]),
        );
        assert!(
            src.contains("pc = if _take { 0x8003848C } else { 0x80038488 }; continue 'run;"),
            "an in-function branch must not be rerouted through the resolver:\n{src}"
        );
        assert!(
            !src.contains("call_host_or_recompiled(0x8003848C"),
            "a symbol that merely shares an in-function vram must not hijack \
             a local branch:\n{src}"
        );
    }

    /// An escaping conditional branch to an UNKNOWN vram must go through
    /// `lookup`, which traps by name — never a silent fall-through and never
    /// a nearest-match.
    #[test]
    fn escaping_conditional_branch_to_an_unknown_target_is_a_named_lookup() {
        let words = [0x1060_0045u32, 0x0000_0000, 0x03E0_0008, 0x0000_0000];
        let src = emit_function_resolved(
            &FuncInput {
                name: "func_80038480",
                vram: 0x8003_84D8,
                words: &words,
            },
            &SymbolTable::from_entries([] as [(&str, u32); 0]),
        );
        assert!(
            src.contains("lookup(0x800385F0)(ctx, mem); return;"),
            "an unknown escaping target must reach the trapping dispatcher:\n{src}"
        );
    }

    /// WM2000 `func_8011F67C` (size 0x7FC) ends with `jal func_800E7B64` at
    /// `0x8011FE70` plus its delay slot, so its fallthrough `0x8011FE78` is
    /// the NEXT function. Writing `pc = 0x8011FE78` aborts the local
    /// dispatcher with "jumped to unmapped vram". Four functions ROM-wide have
    /// this shape.
    #[test]
    fn a_call_in_the_last_slot_falls_through_to_the_next_function() {
        // jal func_800E7B64 ; addiu $a0, $sp, 0x28   (the whole function)
        let words = [0x0C03_9ED9u32, 0x27A4_0028];
        let src = emit_function_resolved(
            &FuncInput {
                name: "func_8011F67C",
                vram: 0x8011_FE70,
                words: &words,
            },
            &SymbolTable::from_entries([
                ("func_800E7B64", 0x800E_7B64u32),
                ("func_8011FE78", 0x8011_FE78u32),
            ]),
        );
        assert!(
            src.contains("call_host_or_recompiled(0x800E7B64, func_800E7B64, ctx, mem);"),
            "the call itself must still be emitted:\n{src}"
        );
        assert!(
            src.contains("call_host_or_recompiled(0x8011FE78, func_8011FE78, ctx, mem); return;"),
            "the escaping fallthrough must tail-call the next function:\n{src}"
        );
        assert!(
            !src.contains("pc = 0x8011FE78"),
            "must never assign an out-of-function fallthrough to pc:\n{src}"
        );
    }

    /// Positive control: a call that is NOT in the last slot keeps its plain
    /// local `pc =` fallthrough.
    #[test]
    fn a_call_mid_function_keeps_a_local_fallthrough() {
        // jal ; delay ; nop ; jr $ra ; nop
        let words = [
            0x0C03_9ED9u32,
            0x27A4_0028,
            0x0000_0000,
            0x03E0_0008,
            0x0000_0000,
        ];
        let src = emit_function_resolved(
            &FuncInput {
                name: "mid",
                vram: 0x8011_FE70,
                words: &words,
            },
            &SymbolTable::from_entries([("func_800E7B64", 0x800E_7B64u32)]),
        );
        assert!(
            src.contains("pc = 0x8011FE78; continue 'run;"),
            "an in-function fallthrough must stay a local pc assignment:\n{src}"
        );
    }

    /// WM2000 `func_80120B28` (size 0x5C) ends on a plain `sw` — no control
    /// transfer at all — and runs straight on into `func_80120B84`. The
    /// last-word arm assumed that position was always unreachable padding.
    #[test]
    fn a_function_ending_mid_flow_tail_calls_its_successor() {
        // sw $v0, 0x40($sp)   (the whole "function")
        let words = [0xAFA2_0040u32];
        let src = emit_function_resolved(
            &FuncInput {
                name: "func_80120B28",
                vram: 0x8012_0B80,
                words: &words,
            },
            &SymbolTable::from_entries([("func_80120B84", 0x8012_0B84u32)]),
        );
        assert!(
            src.contains("call_host_or_recompiled(0x80120B84, func_80120B84, ctx, mem); return;"),
            "a function ending mid-flow must tail-call its successor:\n{src}"
        );
    }

    /// The real `func_80120B84` is claimed by two overlay banks, so the symbol
    /// table leaves it `Indirect` and it lives only in `BANKED_LOOKUP_TABLE`.
    /// The mid-flow successor must still reach `lookup`, which resolves it
    /// against residency, rather than falling back to a `pc =` that aborts.
    #[test]
    fn a_bank_ambiguous_successor_still_reaches_the_residency_dispatcher() {
        let words = [0xAFA2_0040u32];
        let src = emit_function_resolved(
            &FuncInput {
                name: "func_80120B28",
                vram: 0x8012_0B80,
                words: &words,
            },
            // Two claimants at one vram: `SymbolTable` reports Indirect.
            &SymbolTable::from_section_entries([
                (3usize, "func_80120B84", 0x8012_0B84u32),
                (4usize, "func_80120B84_bank3_text", 0x8012_0B84u32),
            ]),
        );
        assert!(
            src.contains("lookup(0x80120B84)(ctx, mem); return;"),
            "a bank-ambiguous successor must go through lookup:\n{src}"
        );
        assert!(
            !src.contains("pc = 0x80120B84;\n"),
            "must not fall back to a pc assignment the dispatcher cannot serve:\n{src}"
        );
    }

    /// Positive control: a function ending in `jr $ra` plus alignment padding
    /// must NOT gain a tail call, even when a symbol happens to sit at the
    /// next address. That padding really is unreachable.
    #[test]
    fn padding_after_a_return_does_not_become_a_tail_call() {
        // jr $ra ; nop ; nop   -- the trailing nop is unreachable padding
        let words = [0x03E0_0008u32, 0x0000_0000, 0x0000_0000];
        let src = emit_function_resolved(
            &FuncInput {
                name: "padded",
                vram: 0x8012_0B78,
                words: &words,
            },
            &SymbolTable::from_entries([("successor", 0x8012_0B84u32)]),
        );
        assert!(
            src.contains("return;"),
            "the `jr $ra` must still return:\n{src}"
        );
        // The padding arm may name the successor, but control must never reach
        // it: the only executable path out of this body is the `return`.
        assert!(
            !src.contains("pc = if"),
            "no conditional dispatch belongs in a straight return body:\n{src}"
        );
    }

    #[test]
    fn dense_shard_traps_control_in_delay_slot_at_end_but_rejects_severed_transfer() {
        let jr_ra: u32 = 0x03E0_0008;
        let nop: u32 = 0x0000_0000;

        // A shard ending in a severed control transfer after a plain word with
        // no lookahead must still fail loudly with MissingArchitecturalDelayWord.
        let severed = [nop, jr_ra];
        let err = emit_dense_bank_shard_runner_function(
            &DenseBankShardInput {
                name: "shard_severed",
                bank: BankId::new(1),
                image_vram_start: 0x8000_0400,
                image_vram_end: 0x8000_0408,
                artifact_vram_start: 0x8000_0400,
                artifact_vram_end: 0x8000_0408,
                shard_vram_start: 0x8000_0400,
                words: &severed,
                delay_lookahead: None,
                verify_live_words: false,
            },
            LinkCallLowering::Pinned(&[]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            DenseEmitError::MissingArchitecturalDelayWord { pc: 0x8000_0404 }
        );

        // The final control transfer is the delay slot of the one in front of
        // it. The pair runs as a chain. Entered directly, the final one has no
        // slot of its own to run and traps, as in `emit_sparse_bank_runner`.
        let back_to_back = [jr_ra, jr_ra];
        let src = emit_dense_bank_shard_runner_function(
            &DenseBankShardInput {
                name: "shard_delay_control",
                bank: BankId::new(1),
                image_vram_start: 0x8000_0400,
                image_vram_end: 0x8000_0408,
                artifact_vram_start: 0x8000_0400,
                artifact_vram_end: 0x8000_0408,
                shard_vram_start: 0x8000_0400,
                words: &back_to_back,
                delay_lookahead: None,
                verify_live_words: false,
            },
            LinkCallLowering::Pinned(&[]),
        )
        .unwrap();
        assert!(
            src.contains("run_jump_chain(ExecutionKey::new(expected_bank, GuestPc::new(0x80000400)), [0x03E00008, 0x03E00008]")
                && src.contains("control transfer at 0x80000404 has no admitted delay slot"),
            "a transfer in a delay slot runs in the interpreter, and by itself traps:\n{src}"
        );

        // Splitting between the two `jr $ra` words places the second `jr $ra`
        // at `index == 0` of a follow-on shard with `preceding_word_has_delay_slot = true`.
        let split_tail = [jr_ra];
        let split_src = emit_dense_bank_shard_runner_function_with_delay_predecessor(
            &DenseBankShardInput {
                name: "shard_split_delay_control",
                bank: BankId::new(1),
                image_vram_start: 0x8000_0400,
                image_vram_end: 0x8000_0408,
                artifact_vram_start: 0x8000_0400,
                artifact_vram_end: 0x8000_0408,
                shard_vram_start: 0x8000_0404,
                words: &split_tail,
                delay_lookahead: None,
                verify_live_words: false,
            },
            true,
            LinkCallLowering::Pinned(&[]),
        )
        .unwrap();
        assert!(
            split_src.contains("control transfer at 0x80000404 has no admitted delay slot"),
            "split delay-slot control word must emit identical loud trap:\n{split_src}"
        );
        assert_eq!(
            emit_dense_bank_shard_runner_function_with_delay_predecessor(
                &DenseBankShardInput {
                    name: "shard_split_severed",
                    bank: BankId::new(1),
                    image_vram_start: 0x8000_0400,
                    image_vram_end: 0x8000_0408,
                    artifact_vram_start: 0x8000_0400,
                    artifact_vram_end: 0x8000_0408,
                    shard_vram_start: 0x8000_0404,
                    words: &split_tail,
                    delay_lookahead: None,
                    verify_live_words: false,
                },
                false,
                LinkCallLowering::Pinned(&[])
            ),
            Err(DenseEmitError::MissingArchitecturalDelayWord { pc: 0x8000_0404 })
        );

        // `ERET` in a delay slot is a transfer too, but has no slot of its own.
        let eret: u32 = 0x4200_0018;
        let eret_delay = [jr_ra, eret];
        let eret_src = emit_dense_bank_shard_runner_function(
            &DenseBankShardInput {
                name: "shard_eret_delay",
                bank: BankId::new(1),
                image_vram_start: 0x8000_0400,
                image_vram_end: 0x8000_0408,
                artifact_vram_start: 0x8000_0400,
                artifact_vram_end: 0x8000_0408,
                shard_vram_start: 0x8000_0400,
                words: &eret_delay,
                delay_lookahead: None,
                verify_live_words: false,
            },
            LinkCallLowering::Pinned(&[]),
        )
        .unwrap();
        assert!(
            eret_src.contains("[0x03E00008, 0x42000018], executed - 2, budget, ctx, mem)")
                && !eret_src.contains("has no admitted delay slot"),
            "ERET in a delay slot runs in the interpreter:\n{eret_src}"
        );
    }
}

#[cfg(test)]
mod link_call_lowering_tests {
    use super::*;

    const BASE: u32 = 0x8000_1000;
    // A delay-slot word, so no straight-line fallthrough also lands on it.
    const IN_BANK: u32 = 0x8000_101C;
    const OUT_OF_BANK: u32 = 0x8000_2000;
    const WORDS: [u32; 8] = [
        0x0C00_0407, // jal IN_BANK
        0x0000_0000,
        0x0411_0004, // bal IN_BANK
        0x0000_0000,
        0x0411_03FB, // bal OUT_OF_BANK
        0x0000_0000,
        0x03E0_0008, // jr $ra
        0x0000_0000,
    ];

    fn emitted(calls: LinkCallLowering<'_>) -> [String; 2] {
        let dense = emit_bank_runner(
            &BankInput {
                name: "run_dense",
                bank: BankId::new(7),
                vram: BASE,
                words: &WORDS,
            },
            calls,
        );
        let sparse = emit_sparse_bank_runner_function(
            &SparseBankInput {
                name: "run_sparse",
                bank: BankId::new(7),
                blocks: &[BankBlockInput {
                    vram: BASE,
                    words: &WORDS,
                }],
                verify_live_words: false,
            },
            calls,
        );
        [dense, sparse]
    }

    fn call(target: u32) -> String {
        format!("target_pc: GuestPc::new({target:#010X}), resume")
    }

    fn direct(target: u32) -> String {
        format!(
            "BlockExit::Transfer(ExecutionKey::new(expected_bank, GuestPc::new({target:#010X})))"
        )
    }

    fn host(target: u32) -> String {
        format!("HostCall {{ vram: GuestPc::new({target:#010X})")
    }

    fn resolved_transfer(target: u32) -> String {
        format!("target_pc: GuestPc::new({target:#010X}) }}")
    }

    #[test]
    fn static_link_calls_fault_only_for_unbacked_targets() {
        for (target, region) in [
            (0x83F0_23F4u32, Some("NoDevice")),
            (0xA600_1000, Some("AbsentDevice")),
            (0x9000_0000, None),
            (0xA400_0000, None),
            (0xA400_1FFC, None),
            (0x8400_0000, Some("NoDevice")),
            (0x8400_1FFC, Some("NoDevice")),
            (0x8400_2000, Some("NoDevice")),
            (0x8403_FFFC, Some("NoDevice")),
        ] {
            // JAL takes its top four target bits from PC + 4.
            let vram = (target & 0xF000_0000) | 0x1000;
            let jal = 0x0C00_0000 | ((target >> 2) & 0x03FF_FFFF);
            let src = emit_bank_runner(
                &BankInput {
                    name: "run_dense",
                    bank: BankId::new(7),
                    vram,
                    words: &[jal, 0, 0x03E0_0008, 0],
                },
                LinkCallLowering::RuntimeResolved,
            );
            assert_eq!(src.contains(&call(target)), region.is_none(), "{src}");
            assert_eq!(
                src.contains("CpuFaultKind::UnbackedTransferTarget"),
                region.is_some()
            );
            if let Some(region) = region {
                assert!(src.contains(&format!("UnbackedFetchRegion::{region}")));
                assert!(src.contains(&format!("GuestPc::new({target:#010X})")));
            }
        }
    }

    #[test]
    fn only_the_taken_branch_gets_the_unbacked_fault() {
        let src = emit_bank_runner(
            &BankInput {
                name: "run_dense",
                bank: BankId::new(7),
                vram: 0x807F_FFF0,
                words: &[0x1060_0003, 0, 0x03E0_0008, 0],
            },
            LinkCallLowering::Pinned(&[]),
        );
        assert!(src.contains("if take { BlockExit::Fault(CpuFault"));
        assert!(src.contains("GuestPc::new(0x80800000)"));
        assert!(src.contains(&format!("else {{ {}", direct(0x807F_FFF8))));
    }

    #[test]
    fn runtime_resolved_link_calls_never_bypass_the_runtime() {
        for src in emitted(LinkCallLowering::RuntimeResolved) {
            assert_eq!(src.matches(&call(IN_BANK)).count(), 2, "{src}");
            assert_eq!(src.matches(&call(OUT_OF_BANK)).count(), 1, "{src}");
            assert!(!src.contains(&direct(IN_BANK)), "{src}");
            assert!(!src.contains(&resolved_transfer(OUT_OF_BANK)), "{src}");
            assert!(!src.contains("HostCall"), "{src}");
        }
    }

    #[test]
    fn pinned_link_calls_transfer_directly_except_to_pinned_hosts() {
        for src in emitted(LinkCallLowering::Pinned(&[])) {
            assert!(!src.contains(&call(IN_BANK)), "{src}");
            assert_eq!(src.matches(&direct(IN_BANK)).count(), 2, "{src}");
            assert!(src.contains(&resolved_transfer(OUT_OF_BANK)), "{src}");
        }
        for src in emitted(LinkCallLowering::Pinned(&[IN_BANK])) {
            assert_eq!(src.matches(&host(IN_BANK)).count(), 2, "{src}");
            assert!(!src.contains(&direct(IN_BANK)), "{src}");
        }
    }

    #[test]
    fn guarded_unmapped_targets_emit_fail_closed_exit_and_keep_branch_native() {
        let base = 0x8000_1000u32;
        let target = 0x8040_1200u32;
        let jal = 0x0C00_0000 | ((target >> 2) & 0x03FF_FFFF);
        let j = 0x0800_0000 | ((target >> 2) & 0x03FF_FFFF);
        let words = [
            0x3C02_8000, // lui $v0, 0x8000
            0x8C42_1040, // lw  $v0, 0x1040($v0)
            0x1040_0003, // beq $v0, $zero, base + 0x18
            0x0000_0000, // nop
            jal,         // base + 0x10: jal 0x80401200
            0x2408_002A, // base + 0x14: addiu $t0, $zero, 42
            0x03E0_0008, // base + 0x18: jr $ra
            0x0000_0000, // nop
            j,           // base + 0x20: j 0x80401200
            0x0000_0000, // nop
        ];
        let shard = DenseBankShardInput {
            name: "run_guarded",
            bank: BankId::new(7),
            image_vram_start: base,
            image_vram_end: base + (words.len() as u32) * 4,
            artifact_vram_start: base,
            artifact_vram_end: base + (words.len() as u32) * 4,
            shard_vram_start: base,
            words: &words,
            delay_lookahead: None,
            verify_live_words: false,
        };
        let without = emit_dense_bank_shard_runner_function_with_guarded_exits(
            &shard,
            false,
            LinkCallLowering::RuntimeResolved,
            &[],
        )
        .unwrap();
        assert!(!without.contains("GuardedUnmappedTransfer"));
        assert!(without.contains(&call(target)));
        assert!(without.contains(&resolved_transfer(target)));

        let with = emit_dense_bank_shard_runner_function_with_guarded_exits(
            &shard,
            false,
            LinkCallLowering::RuntimeResolved,
            &[target],
        )
        .unwrap();
        // Real load and branch stay native.
        assert!(with.contains("ctx.r(2) == 0"), "{with}");
        assert!(with.contains(&direct(base + 0x18)), "{with}");
        // Both JAL (link_register: Some(31)) and J (link_register: None) trap cleanly
        // and never emit ResolveCall/ResolveTransfer for the guarded unmapped target.
        assert!(!with.contains(&call(target)), "{with}");
        assert!(!with.contains(&resolved_transfer(target)), "{with}");
        assert!(
            with.contains("CpuFaultKind::GuardedUnmappedTransfer { transfer_pc: GuestPc::new(0x80001010), link_register: Some(31), delay_slot_executed: true }"),
            "{with}"
        );
        assert!(
            with.contains("CpuFaultKind::GuardedUnmappedTransfer { transfer_pc: GuestPc::new(0x80001020), link_register: None, delay_slot_executed: true }"),
            "{with}"
        );
    }
}
