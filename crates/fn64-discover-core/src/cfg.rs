//! Phase 4 (docs/DISCOVER-DESIGN.md "construct the CFG"): a delay-slot-aware
//! control-flow graph builder over fn64's shared MIPS-III decoder.
//! Every word in a bank is
//! classified into one of the six states the doc names:
//!
//! ```text
//! proven_code | candidate_code | proven_data | candidate_data | conflict | unknown
//! ```
//!
//! # Shared ISA authority
//!
//! Discovery must not have a weaker decoder than recompilation: treating a
//! reserved word as ordinary fallthrough would let data become `ProvenCode`
//! and could unsafely satisfy exact-owner admission. [`classify_control`]
//! therefore consumes [`fn64_cpu_runtime::decode`]. Unknown instructions and
//! malformed delay slots terminate the CFG as typed blockers.
//!
//! # Determinism and monotonicity
//!
//! [`build_cfg`] is a pure function of `(bank_bytes, va_start)`: same input,
//! same `Cfg` output, every time -- no I/O, no randomness. Classification
//! only ever strengthens: a word reached by a proven path is `ProvenCode`
//! even if an earlier speculative decode called it `CandidateCode` or
//! `Unknown` (see [`WordClass::merge`]).

use fn64_cpu_runtime::{decode, Instruction};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// One decoded MIPS-III instruction's control-flow-relevant shape. Never a
/// full semantic decode -- only what CFG construction needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlOp {
    /// Not a control-transfer instruction (ordinary fallthrough).
    Plain,
    /// Unconditional PC-region jump (`j target`): tail transfer, not a call.
    J { target: u32 },
    /// `jal target`: direct call, return address in $ra.
    Jal { target: u32 },
    /// `jr $rs`: computed jump. `$rs == $ra` (register 31) is treated as an
    /// ordinary return; any other register is an indirect/computed jump
    /// (Phase 6 territory -- this module only records the site).
    Jr { rs: u8 },
    /// `jalr $rd, $rs`: computed call.
    Jalr { rd: u8, rs: u8 },
    /// Unconditional PC-relative branch (`beq $r, $r`, `beql $r, $r`,
    /// `blez $zero`, `blezl $zero`, `bgez $zero`, `bgezl $zero`): delay slot
    /// always executes and fallthrough is architecturally unreachable.
    ///
    /// Distinct from [`Self::J`]: PC-relative branches are intra-function
    /// transfers (loop back-edges, `else` joins), not cross-function tail
    /// calls. Linking variants (`bgezal $zero`, `bgezall $zero`) stay in
    /// `Branch`/`BranchLikely` because `$ra` returns to the fallthrough site.
    UnconditionalBranch { target: u32 },
    /// Architecturally always-false conditional branch (`bne $r, $r`,
    /// `bnel $r, $r`, `bgtz $zero`, `bgtzl $zero`, `bltz $zero`, `bltzl $zero`,
    /// `bltzal $zero`, `bltzall $zero`): the branch target is architecturally
    /// unreachable. When `likely` is true, the delay slot is also annulled on
    /// MIPS III; when `link` is true (`bltzal`/`bltzall`), `$ra` is still
    /// written with `pc + 8`.
    UntakenBranch { likely: bool, link: bool },
    /// Ordinary (non-likely) conditional branch to a PC-relative target.
    Branch { target: u32, link: bool },
    /// Branch-likely: the delay slot is annulled (not executed) when the
    /// branch is not taken, per MIPS-III semantics. This changes whether
    /// the delay-slot word is itself always-reached code.
    BranchLikely { target: u32, link: bool },
    /// `break`/`syscall`: exception-producing, terminates the block but is
    /// not a transfer to a decodable target.
    Trap,
    /// Exception return to COP0 EPC or ErrorEPC. No delay slot or static successor.
    Eret,
    /// Reserved or unsupported instruction. It is never ordinary code.
    Invalid { word: u32 },
}

/// Classify one MIPS-III word using the runtime's shared decoder.
pub fn classify_control(word: u32) -> ControlOp {
    use Instruction::*;

    match decode(word) {
        J { target } => ControlOp::J { target },
        Jal { target } => ControlOp::Jal { target },
        Jr { rs } => ControlOp::Jr { rs },
        Jalr { rd, rs } => ControlOp::Jalr { rd, rs },
        Beq { rs, rt, off } | Beql { rs, rt, off } if rs == rt => {
            ControlOp::UnconditionalBranch {
                target: off as i32 as u32,
            }
        }
        Blez { rs: 0, off }
        | Blezl { rs: 0, off }
        | Bgez { rs: 0, off }
        | Bgezl { rs: 0, off } => ControlOp::UnconditionalBranch {
            target: off as i32 as u32,
        },
        Bne { rs, rt, .. } if rs == rt => ControlOp::UntakenBranch {
            likely: false,
            link: false,
        },
        Bgtz { rs: 0, .. } | Bltz { rs: 0, .. } => ControlOp::UntakenBranch {
            likely: false,
            link: false,
        },
        Bltzal { rs: 0, .. } => ControlOp::UntakenBranch {
            likely: false,
            link: true,
        },
        Bnel { rs, rt, .. } if rs == rt => ControlOp::UntakenBranch {
            likely: true,
            link: false,
        },
        Bgtzl { rs: 0, .. } | Bltzl { rs: 0, .. } => ControlOp::UntakenBranch {
            likely: true,
            link: false,
        },
        Bltzall { rs: 0, .. } => ControlOp::UntakenBranch {
            likely: true,
            link: true,
        },
        Beq { off, .. }
        | Bne { off, .. }
        | Blez { off, .. }
        | Bgtz { off, .. }
        | Bltz { off, .. }
        | Bgez { off, .. }
        | Bc0f { off }
        | Bc0t { off }
        | Bc1f { off }
        | Bc1t { off } => ControlOp::Branch {
            target: off as i32 as u32,
            link: false,
        },
        Bltzal { off, .. } | Bgezal { off, .. } => ControlOp::Branch {
            target: off as i32 as u32,
            link: true,
        },
        Beql { off, .. }
        | Bnel { off, .. }
        | Blezl { off, .. }
        | Bgtzl { off, .. }
        | Bltzl { off, .. }
        | Bgezl { off, .. }
        | Bc0fl { off }
        | Bc0tl { off }
        | Bc1fl { off }
        | Bc1tl { off } => ControlOp::BranchLikely {
            target: off as i32 as u32,
            link: false,
        },
        Bltzall { off, .. } | Bgezall { off, .. } => ControlOp::BranchLikely {
            target: off as i32 as u32,
            link: true,
        },
        Syscall { .. } | Break { .. } => ControlOp::Trap,
        Eret => ControlOp::Eret,
        Unknown { word }
        | ReservedCop0 { word }
        | ReservedCop1 { word }
        | Cop2Op { word } => ControlOp::Invalid { word },
        Lwc2 { .. } | Ldc2 { .. } | Swc2 { .. } | Sdc2 { .. } => ControlOp::Invalid { word },
        _ => ControlOp::Plain,
    }
}

/// Resolve a branch's PC-relative target: `pc + 4 + (imm16 << 2)`, per
/// MIPS-III's delay-slot-relative branch addressing.
fn branch_target(pc: u32, imm: u32) -> u32 {
    pc.wrapping_add(4).wrapping_add(imm.wrapping_shl(2))
}

/// Resolve a `j`/`jal`'s 26-bit pseudo-region target: high 4 bits of
/// `(pc + 4)` combined with `target26 << 2`.
pub fn region_target(pc: u32, target26: u32) -> u32 {
    ((pc.wrapping_add(4)) & 0xf000_0000) | (target26 << 2)
}

/// One classified word. `merge` implements the monotonic "strongest result
/// wins" rule the design doc requires at the word level, mirroring
/// `ProofState::supersedes` in spirit but scoped to this module's own
/// six-state lattice (kept separate from `facts::ProofState` because a
/// word's code/data classification and a bank's proof state answer
/// different questions, even though both are monotonic).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum WordClass {
    Unknown,
    CandidateData,
    CandidateCode,
    ProvenData,
    ProvenCode,
    /// Reached by both a proven-code path and a proven-data path (or two
    /// incompatible proven claims) -- an honest disagreement, never
    /// silently resolved.
    Conflict,
}

impl WordClass {
    /// Combine two classifications for the same word. `Conflict` only
    /// arises from two incompatible *proven* claims; a `Proven` claim
    /// always beats a mere `Candidate` one without creating a conflict, per
    /// the design doc's "a heuristic cannot overwrite contradictory proven
    /// evidence" (read here as: candidates cannot promote themselves to
    /// override proven facts, but they also don't count as contradicting
    /// them).
    pub fn merge(self, other: WordClass) -> WordClass {
        use WordClass::*;
        if self == other {
            return self;
        }
        match (self, other) {
            (ProvenCode, ProvenData) | (ProvenData, ProvenCode) => Conflict,
            (Conflict, _) | (_, Conflict) => Conflict,
            (ProvenCode, _) | (_, ProvenCode) => ProvenCode,
            (ProvenData, _) | (_, ProvenData) => ProvenData,
            (CandidateCode, CandidateData) | (CandidateData, CandidateCode) => {
                // Two heuristics disagree without proof on either side --
                // stays open rather than being called a conflict (conflict
                // is reserved for proven-vs-proven).
                Unknown
            }
            (CandidateCode, _) | (_, CandidateCode) => CandidateCode,
            (CandidateData, _) | (_, CandidateData) => CandidateData,
            (Unknown, Unknown) => Unknown,
        }
    }
}

/// A basic block: a maximal straight-line run ending at a control transfer
/// (inclusive of its delay slot, when the instruction has one).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BasicBlock {
    pub start_va: u32,
    /// Exclusive end, i.e. one past the last word (delay slot included).
    pub end_va: u32,
    pub terminator: BlockTerminator,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockTerminator {
    /// Falls through to the next instruction (word wasn't a control
    /// transfer at all -- only produced at bank end or before a
    /// discontinuous root).
    Fallthrough { next: u32 },
    /// Unconditional tail transfer (`j`): control leaves this owner but the
    /// target is a proven code address.
    Tail { target: u32 },
    /// Direct call (`jal`): falls through to `next` after the call
    /// returns, and separately proves `target` as a callable root.
    Call { target: u32, next: u32 },
    /// Unconditional intra-function PC-relative branch (`b target` =
    /// `beq $zero, $zero`, `beq $r, $r`, `beql $r, $r`, `blez $zero`,
    /// `blezl $zero`, `bgez $zero`, `bgezl $zero`). The delay slot always
    /// executes and the word after the delay slot is never reached by
    /// fallthrough, preventing CFG descent from walking past a function end
    /// into padding, data, or embedded RSP microcode.
    UnconditionalBranch { target: u32 },
    /// Architecturally always-false conditional branch (`bne $r, $r`,
    /// `bgtz $zero`, `bltz $zero`, `bltzal $zero`, and their `-l` variants):
    /// only `fallthrough` (`pc + 8`) is reachable; the encoded target is never
    /// taken. `likely` records MIPS-III delay-slot annulment so dataflow
    /// consumers do not execute an annulled delay slot; `link` records that
    /// `$ra` is written with `fallthrough`.
    UntakenBranch {
        fallthrough: u32,
        likely: bool,
        link: bool,
    },
    /// Conditional branch: two successors, taken and fallthrough.
    Branch {
        target: u32,
        fallthrough: u32,
        link: bool,
    },
    /// Branch-likely: same two successors, but the fallthrough edge does
    /// NOT execute the delay slot (annulment) -- recorded so callers don't
    /// treat the delay-slot word as unconditionally reached.
    BranchLikely {
        target: u32,
        fallthrough: u32,
        link: bool,
    },
    /// `jr $ra`: an ordinary return, terminates this path with no known
    /// successor.
    Return,
    /// `jr $rs` (rs != $ra) or `jalr`: computed transfer, target(s)
    /// unresolved by this phase -- Phase 6's job. Recorded as an open
    /// indirect site here, not silently dropped.
    Indirect { via_call: bool },
    /// Phase 6 proved an exhaustive finite target set for this computed
    /// transfer. Computed jumps keep their targets inside the current owner;
    /// computed calls prove callable roots while their return edge remains in
    /// the caller. Keeping this distinct from `Tail`/`Call` prevents switch
    /// cases from becoming function-entry candidates.
    ResolvedIndirect { targets: Vec<u32>, via_call: bool },
    /// `break`/`syscall`: terminates the block, no successor.
    Trap,
    /// Exception return to COP0 EPC or ErrorEPC. No delay slot or static successor.
    Eret,
    /// The shared decoder rejected this word. The word is included in the
    /// block extent for diagnostics but is deliberately not `ProvenCode`.
    InvalidInstruction { pc: u32, word: u32 },
    /// A control transfer was the final word in the materialized bank, so
    /// its architecturally required delay slot could not be decoded.
    MissingDelaySlot { control_pc: u32 },
    /// A control transfer's architectural delay slot holds another control
    /// transfer (`is_prohibited_in_delay_slot`, VR4300 Manual 16.3 p. 369).
    /// No compiler emits this; descent stops here as a typed blocker instead
    /// of marking the delay word `ProvenCode` or enqueuing bogus successors.
    ProhibitedDelaySlot {
        control_pc: u32,
        delay_pc: u32,
        word: u32,
    },
    /// Ran off the end of the decodable/bank region without a terminator.
    RanOffEnd,
    /// Straight-line descent reached a caller-supplied data-fence VA
    /// (machine-checked embedded read-only data). The block ends here
    /// with no successor; the fenced words are never decoded.
    DataFence { at: u32 },
    /// A branch/branch-likely decoded mid-descent whose own computed target
    /// is its own architectural delay slot. No compiler emits this -- a
    /// branch into its own delay slot is UNPREDICTABLE on real MIPS
    /// hardware -- so it is conclusive proof this word is data, not code
    /// (observed: Rayman 2's `bltzal $fp, +0` inside a KSEG0-pointer/float
    /// island). The block ends here undecoded rather than manufacturing the
    /// self-referential edge.
    SelfReferentialBranch { at: u32 },
}

/// One indirect control-transfer site the CFG could not resolve -- carried
/// forward as Phase 6's explicit open frontier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndirectSite {
    pub pc: u32,
    pub via_call: bool,
}

/// An independently reached ordinary instruction which is also the delay word
/// of another control transfer. The predecessor block keeps the architectural
/// control+delay pair; direct entry executes `entry_va` and then continues at
/// `continuation_va`. Callability is separate authority established by exact
/// call facts, not by this structural alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlainDelayEntryAlias {
    pub entry_va: u32,
    pub control_pc: u32,
    pub continuation_va: u32,
}

/// An exact entry whose word is itself control-shaped. Executing it as the
/// predecessor's delay word is architecturally unsupported. Authority
/// consumers reject this metadata instead of deleting either overlapping
/// interpretation; a broad candidate-only CFG may retain it diagnostically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsupportedDelayEntry {
    pub entry_va: u32,
    pub control_pc: u32,
}

/// A `j`/branch/branch-likely target descent refused to enqueue because the
/// target's own word is not plausibly code (its architectural delay slot
/// would immediately be control-shaped, e.g. Donald Duck's `j` into a run of
/// `bgtzl`-decoding data). Recorded rather than silently dropped -- the same
/// frontier discipline as [`IndirectSite`] and [`BlockTerminator::DataFence`]:
/// a transfer into data is a real finding, not a no-op. `source_pc` is the
/// control instruction that computed the rejected target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedTransferTarget {
    pub source_pc: u32,
    pub target: u32,
}

/// The full CFG for one bank: word classifications, basic blocks, and the
/// open indirect-site frontier. Built by [`build_cfg`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cfg {
    pub bank: String,
    /// VA -> classification, one entry per word address actually visited.
    /// Addresses never visited by any root's traversal are simply absent
    /// (equivalent to `Unknown`) rather than stored explicitly -- keeps the
    /// map's size proportional to work done, not bank size.
    pub word_class: BTreeMap<u32, WordClass>,
    pub blocks: Vec<BasicBlock>,
    pub direct_calls: Vec<(u32, u32)>,   // (source pc, target)
    pub tail_transfers: Vec<(u32, u32)>, // (source pc, target)
    pub indirect_sites: Vec<IndirectSite>,
    #[serde(default)]
    pub plain_delay_entry_aliases: Vec<PlainDelayEntryAlias>,
    #[serde(default)]
    pub unsupported_delay_entries: Vec<UnsupportedDelayEntry>,
    /// `j`/branch/branch-likely targets descent refused to enter because the
    /// target word is not plausibly code. See [`RejectedTransferTarget`].
    #[serde(default)]
    pub rejected_transfer_targets: Vec<RejectedTransferTarget>,
    /// Addresses that are proven callable roots because something reached
    /// them via `jal` or supplied them as an explicit seed root, in
    /// first-seen order. A plain `j` proves its target is code, but not that
    /// it is a function boundary: it may be an intra-function label.
    pub proven_roots: Vec<u32>,
}

/// Read one big-endian MIPS word from `bank_bytes` at bank-relative byte
/// offset `off`. Returns `None` for an out-of-range offset (end of bank).
fn read_word(bank_bytes: &[u8], off: usize) -> Option<u32> {
    let b = bank_bytes.get(off..off + 4)?;
    Some(u32::from_be_bytes(b.try_into().unwrap()))
}

/// Whether a `j`/branch/branch-likely target is plausibly the start of real
/// code, checked BEFORE descent enqueues it.
///
/// Two independent, machine-checkable signals of "this is data, not code":
///
/// 1. Reserved VR4300 primary opcodes via
///    [`is_reserved_vr4300_opcode`](crate::sig_scan::is_reserved_vr4300_opcode).
///    For direct `j` jumps (`reject_kseg_pointer_shape = true`), we consult
///    [`admissible_entry_word`](crate::sig_scan::admissible_entry_word), which
///    adds stored-KSEG0/KSEG1 pointer rejection. PC-relative branches from
///    proven code pass `reject_kseg_pointer_shape = false` because opcodes
///    `0x20` (`lb`) and `0x28` (`sb`) with base register
///    `$zero`/`$at`/`$v0`/`$v1` (such as IDO's `sb $rt, %lo(sym)($at)` =
///    `0xa026_cbd0`) share the exact same `0x8000_0000..0x807f_ffff` /
///    `0xa000_0000..0xa07f_ffff` bit range and must never be rejected when
///    targeted by a proven branch.
/// 2. The target word decodes as a control transfer AND its own
///    architecturally required delay slot (target + 4) ALSO decodes as a
///    control transfer. Real compiled code never places a branch/jump in
///    another instruction's delay slot -- it is UNPREDICTABLE on real MIPS
///    hardware, so no toolchain emits it. High-density data (Donald Duck's
///    `bgtzl`-decoding clamp table) decodes exactly this way: every word is
///    branch-shaped, so each one's "delay slot" is next door's branch too.
///    This is the same shape [`extract_plain_delay_entry_aliases`] catches
///    reactively after a block is built; checking it here stops descent
///    from ever manufacturing the block in the first place.
///
/// Deliberately conservative: an unreadable word (out of range) or a `Plain`
/// target word admits by default. A false rejection silently drops reachable
/// code, which is worse than the current loud composer failure this guard
/// exists to prevent.
fn transfer_target_is_plausible_code(
    bank_bytes: &[u8],
    va_start: u32,
    target: u32,
    reject_kseg_pointer_shape: bool,
) -> bool {
    let Some(off) = target.checked_sub(va_start).map(|off| off as usize) else {
        return true;
    };
    let Some(word) = read_word(bank_bytes, off) else {
        return true;
    };
    if reject_kseg_pointer_shape {
        if !crate::sig_scan::admissible_entry_word(word) {
            return false;
        }
    } else if crate::sig_scan::is_reserved_vr4300_opcode(word) {
        return false;
    }
    let op = classify_control(word);
    if matches!(op, ControlOp::Invalid { .. }) {
        return false;
    }
    let has_delay_slot = !matches!(op, ControlOp::Plain | ControlOp::Trap | ControlOp::Eret);
    if !has_delay_slot {
        return true;
    }
    let Some(delay_word) = read_word(bank_bytes, off + 4) else {
        return true;
    };
    matches!(classify_control(delay_word), ControlOp::Plain)
}

/// Whether the architectural delay slot of the control instruction at `pc`
/// decodes as an ordinary (non-control) instruction.
///
/// Used only to qualify the self-referential-branch check: a branch
/// targeting its own delay slot is a real MIPS idiom (a spin loop, or a
/// linking branch used as a get-PC-into-`$ra` trick) exactly when that delay
/// word is ordinary code. An unreadable word admits by default, matching
/// this module's general conservative-admission rule.
fn delay_word_is_plain(bank_bytes: &[u8], va_start: u32, pc: u32) -> bool {
    let delay_pc = pc.wrapping_add(4);
    let Some(off) = delay_pc.checked_sub(va_start).map(|off| off as usize) else {
        return true;
    };
    let Some(word) = read_word(bank_bytes, off) else {
        return true;
    };
    matches!(classify_control(word), ControlOp::Plain)
}

/// Validate the architecturally required word after a control transfer.
/// The returned end address includes an invalid delay word when present so
/// diagnostics retain its location, but callers must only mark `Ok` slots as
/// code.
fn validate_delay_slot(
    bank_bytes: &[u8],
    va_start: u32,
    control_pc: u32,
) -> Result<u32, (u32, BlockTerminator)> {
    let delay_pc = control_pc.wrapping_add(4);
    let Some(off) = delay_pc.checked_sub(va_start).map(|off| off as usize) else {
        return Err((
            control_pc.wrapping_add(4),
            BlockTerminator::MissingDelaySlot { control_pc },
        ));
    };
    let Some(word) = read_word(bank_bytes, off) else {
        return Err((
            control_pc.wrapping_add(4),
            BlockTerminator::MissingDelaySlot { control_pc },
        ));
    };
    if matches!(classify_control(word), ControlOp::Invalid { .. }) {
        return Err((
            delay_pc.wrapping_add(4),
            BlockTerminator::InvalidInstruction { pc: delay_pc, word },
        ));
    }
    let decoded = decode(word);
    if decoded.is_prohibited_in_delay_slot() {
        return Err((
            delay_pc.wrapping_add(4),
            BlockTerminator::ProhibitedDelaySlot {
                control_pc,
                delay_pc,
                word,
            },
        ));
    }
    Ok(delay_pc)
}

/// Build the CFG for one bank by recursive-descent traversal from `roots`
/// (VAs, e.g. the entrypoint plus any already-proven `jal` targets). This
/// function does not itself decide *which* roots are legitimate -- that is
/// Phase 5's ownership question -- it only computes reachability and
/// per-word/per-block classification from whatever roots the caller
/// supplies, so calling it twice with a growing root set (as Phase 6's
/// fixed-point loop does) is exactly the intended usage.
///
/// `bank_bytes` must be the bank's own ROM-mapped bytes (already sliced to
/// `[rom_start, rom_end)`); `va_start` is that slice's first byte's runtime
/// VA (`RomMapping::va_start`). Every produced VA falls inside
/// `[va_start, va_start + bank_bytes.len())` by construction -- an
/// out-of-range branch/jump target is recorded as a `RanOffEnd` block
/// rather than panicking, since a wrong-target guess or a tail-call to
/// another bank is exactly the kind of thing this phase must survive
/// without crashing.
pub fn build_cfg(bank: &str, bank_bytes: &[u8], va_start: u32, roots: &[u32]) -> Cfg {
    build_cfg_with_indirect(bank, bank_bytes, va_start, roots, &BTreeMap::new())
}

/// Detect embedded in-`.text` pointer tables and return the VA of each
/// table's first word, suitable as a [`build_cfg_fenced`] fence set.
///
/// The machine-checked signal is a run of `min_run` or more consecutive
/// 4-aligned words that are each a valid VA into this bank's own code
/// window `[va_start, code_end)`. A jump/handler/vtable stored inline in
/// `.text` is exactly this: a dense run of self-references. Ordinary code
/// does not contain long runs of words that are all bank-internal
/// aligned addresses (an instruction stream mixes opcodes, immediates,
/// and offsets), so this fences data tables, not code. Descent that would
/// otherwise fall through a leaf function into the following pointer table
/// -- decoding those addresses as instructions and manufacturing a
/// computed branch into a neighbor (the MM audio/camera contamination) --
/// stops at the table instead. A shorter run stays unfenced; the caller
/// still grades wrong==0 as the final judge.
pub fn detect_embedded_data(
    bank_bytes: &[u8],
    va_start: u32,
    code_end: u32,
    min_run: usize,
) -> BTreeSet<u32> {
    let words: Vec<u32> = bank_bytes
        .chunks_exact(4)
        .map(|chunk| u32::from_be_bytes(chunk.try_into().unwrap()))
        .collect();
    let is_internal_ptr = |word: u32| word.is_multiple_of(4) && word > va_start && word < code_end;
    let mut fences = BTreeSet::new();
    let mut run_start: Option<usize> = None;
    for index in 0..=words.len() {
        let in_run = index < words.len() && is_internal_ptr(words[index]);
        match (run_start, in_run) {
            (None, true) => run_start = Some(index),
            (Some(start), false) => {
                if index - start >= min_run {
                    fences.insert(va_start + (start as u32) * 4);
                }
                run_start = None;
            }
            _ => {}
        }
    }
    fences
}

/// Build a CFG while consuming Phase 6's exhaustive indirect successors.
/// The map is keyed by transfer-site PC. A missing or empty target set leaves
/// the site open; callers must never put partially-resolved sets here.
pub fn build_cfg_with_indirect(
    bank: &str,
    bank_bytes: &[u8],
    va_start: u32,
    roots: &[u32],
    exhaustive_indirect: &BTreeMap<u32, Vec<u32>>,
) -> Cfg {
    build_cfg_fenced(
        bank,
        bank_bytes,
        va_start,
        roots,
        exhaustive_indirect,
        &BTreeSet::new(),
    )
}

/// [`build_cfg_with_indirect`] plus a caller-supplied set of DATA FENCE
/// addresses: VAs the caller has machine-checked to begin embedded
/// read-only data (e.g. a function's inline float-constant block, located
/// by a typed relocation). Straight-line descent that reaches a fenced VA
/// ends the current block as [`BlockTerminator::DataFence`] instead of
/// decoding the data as instructions -- the fence never adds a successor.
/// The set is evidence, not a guess: this module never derives fences
/// from raw bytes. An empty set reproduces the unfenced CFG exactly.
pub fn build_cfg_fenced(
    bank: &str,
    bank_bytes: &[u8],
    va_start: u32,
    roots: &[u32],
    exhaustive_indirect: &BTreeMap<u32, Vec<u32>>,
    data_fence: &BTreeSet<u32>,
) -> Cfg {
    let va_end = va_start.wrapping_add(bank_bytes.len() as u32);
    let in_range = |va: u32| va >= va_start && va < va_end && (va - va_start).is_multiple_of(4);

    let mut word_class: BTreeMap<u32, WordClass> = BTreeMap::new();
    let mut blocks = Vec::new();
    let mut direct_calls = Vec::new();
    let mut tail_transfers = Vec::new();
    let mut indirect_sites = Vec::new();
    let mut rejected_transfer_targets: Vec<RejectedTransferTarget> = Vec::new();
    let mut proven_roots: Vec<u32> = Vec::new();
    let mut proven_roots_seen: BTreeSet<u32> = BTreeSet::new();
    let mut block_starts_visited: BTreeSet<u32> = BTreeSet::new();

    let mark = |word_class: &mut BTreeMap<u32, WordClass>, va: u32, class: WordClass| {
        let entry = word_class.entry(va).or_insert(WordClass::Unknown);
        *entry = entry.merge(class);
    };

    let mut worklist: VecDeque<u32> = VecDeque::new();
    // Every root address is also a mandatory block boundary: straight-line
    // scanning must stop and hand off to `Fallthrough` the instant it
    // reaches another root, even mid-run. Without this, a root seeded at
    // an address inside another root's already-decoding straight-line span
    // would be silently swallowed into the first root's block instead of
    // becoming its own block start -- exactly the "interior callable
    // entries remain explicit" requirement from Phase 5's hard
    // constraints, and the reason two competing roots can ever be
    // detected as ambiguous by `partition` at all.
    let root_set: BTreeSet<u32> = roots.iter().copied().filter(|&r| in_range(r)).collect();
    for &r in roots {
        if in_range(r) && proven_roots_seen.insert(r) {
            proven_roots.push(r);
            worklist.push_back(r);
        }
    }

    while let Some(block_start) = worklist.pop_front() {
        if !block_starts_visited.insert(block_start) {
            continue;
        }
        if !in_range(block_start) {
            continue;
        }

        let mut pc = block_start;
        loop {
            // A data fence stops straight-line descent before the fenced
            // word is decoded. When the block's own start is fenced it
            // becomes a zero-instruction fence block (a root that lands in
            // data); mid-run it ends the block with the code decoded so
            // far. Either way the fenced words are never read as code, so
            // an embedded float block cannot manufacture a computed branch
            // into a neighboring function.
            if data_fence.contains(&pc) {
                blocks.push(BasicBlock {
                    start_va: block_start,
                    end_va: pc,
                    terminator: BlockTerminator::DataFence { at: pc },
                });
                break;
            }
            let off = (pc - va_start) as usize;
            let Some(word) = read_word(bank_bytes, off) else {
                blocks.push(BasicBlock {
                    start_va: block_start,
                    end_va: pc,
                    terminator: BlockTerminator::RanOffEnd,
                });
                break;
            };
            let op = classify_control(word);
            // A decoded control transfer is only proof of its own word. Its
            // delay slot becomes code after the shared decoder accepts it;
            // otherwise this path stops at a typed blocker. This closes the
            // interleaving where a valid branch plus adjacent data used to
            // promote that data to `ProvenCode` without decoding it.
            macro_rules! valid_delay {
                () => {{
                    match validate_delay_slot(bank_bytes, va_start, pc) {
                        Ok(delay_pc) => {
                            mark(&mut word_class, delay_pc, WordClass::ProvenCode);
                            delay_pc
                        }
                        Err((end_va, terminator)) => {
                            blocks.push(BasicBlock {
                                start_va: block_start,
                                end_va,
                                terminator,
                            });
                            break;
                        }
                    }
                }};
            }

            match op {
                ControlOp::Plain => {
                    mark(&mut word_class, pc, WordClass::ProvenCode);
                    let next = pc.wrapping_add(4);
                    if next != block_start && root_set.contains(&next) {
                        // Another root's entry lands mid-run: end this
                        // block here as an ordinary fallthrough rather
                        // than absorbing the root's code into this owner.
                        blocks.push(BasicBlock {
                            start_va: block_start,
                            end_va: next,
                            terminator: BlockTerminator::Fallthrough { next },
                        });
                        if in_range(next) {
                            worklist.push_back(next);
                        }
                        break;
                    }
                    pc = next;
                    // Keep scanning straight-line code until a transfer,
                    // another root's boundary, or bank end; this loop IS
                    // the block, so no other early block boundary here.
                    continue;
                }
                ControlOp::Trap | ControlOp::Eret => {
                    mark(&mut word_class, pc, WordClass::ProvenCode);
                    blocks.push(BasicBlock {
                        start_va: block_start,
                        end_va: pc.wrapping_add(4),
                        terminator: if op == ControlOp::Eret {
                            BlockTerminator::Eret
                        } else {
                            BlockTerminator::Trap
                        },
                    });
                    break;
                }
                ControlOp::Invalid { word } => {
                    blocks.push(BasicBlock {
                        start_va: block_start,
                        end_va: pc.wrapping_add(4),
                        terminator: BlockTerminator::InvalidInstruction { pc, word },
                    });
                    break;
                }
                ControlOp::J { target } => {
                    let target = region_target(pc, target);
                    mark(&mut word_class, pc, WordClass::ProvenCode);
                    let delay_pc = valid_delay!();
                    tail_transfers.push((pc, target));
                    // An unconditional `j` proves code reachability, not a
                    // callable function boundary. NWXE contains ordinary
                    // intra-function `j` targets that spimdisasm correctly
                    // represents as `alabel`s. Promoting every such target
                    // to an owner root over-splits those functions. Traverse
                    // the target now; partitioning will keep it with the
                    // caller unless independent evidence (`jal` or an
                    // explicit seed) proves the target is a real root.
                    //
                    // Unless the target word itself is not plausibly code --
                    // a `j` landing in an embedded data island (Donald
                    // Duck's clamp table) decodes as dense branch-shaped
                    // garbage that manufactures an `UnsupportedDelayEntry`
                    // downstream. The terminator still records `target` (the
                    // transfer is a real, visible fact); only descent into
                    // it is refused.
                    if in_range(target) {
                        if transfer_target_is_plausible_code(bank_bytes, va_start, target, true) {
                            worklist.push_back(target);
                        } else {
                            rejected_transfer_targets.push(RejectedTransferTarget {
                                source_pc: pc,
                                target,
                            });
                        }
                    }
                    blocks.push(BasicBlock {
                        start_va: block_start,
                        end_va: delay_pc.wrapping_add(4),
                        terminator: BlockTerminator::Tail { target },
                    });
                    break;
                }
                ControlOp::Jal { target } => {
                    let target = region_target(pc, target);
                    mark(&mut word_class, pc, WordClass::ProvenCode);
                    let delay_pc = valid_delay!();
                    let next = delay_pc.wrapping_add(4);
                    direct_calls.push((pc, target));
                    if in_range(target) && proven_roots_seen.insert(target) {
                        proven_roots.push(target);
                        worklist.push_back(target);
                    }
                    // Fallthrough after the call is itself a block start
                    // (the call may not return, but "may return" is the
                    // conservative default -- an unreachable fallthrough is
                    // simply never visited and stays Unknown, not wrongly
                    // marked code).
                    if in_range(next) {
                        worklist.push_back(next);
                    }
                    blocks.push(BasicBlock {
                        start_va: block_start,
                        end_va: next,
                        terminator: BlockTerminator::Call { target, next },
                    });
                    break;
                }
                ControlOp::Jr { rs } => {
                    mark(&mut word_class, pc, WordClass::ProvenCode);
                    let delay_pc = valid_delay!();
                    let end = delay_pc.wrapping_add(4);
                    let is_return = rs == 31; // $ra
                    let terminator = if is_return {
                        BlockTerminator::Return
                    } else if let Some(targets) = exhaustive_indirect
                        .get(&pc)
                        .filter(|targets| !targets.is_empty())
                    {
                        for &target in targets {
                            if in_range(target) {
                                worklist.push_back(target);
                            }
                        }
                        BlockTerminator::ResolvedIndirect {
                            targets: targets.clone(),
                            via_call: false,
                        }
                    } else {
                        indirect_sites.push(IndirectSite {
                            pc,
                            via_call: false,
                        });
                        BlockTerminator::Indirect { via_call: false }
                    };
                    blocks.push(BasicBlock {
                        start_va: block_start,
                        end_va: end,
                        terminator,
                    });
                    break;
                }
                ControlOp::Jalr { rd, rs: _ } => {
                    mark(&mut word_class, pc, WordClass::ProvenCode);
                    let delay_pc = valid_delay!();
                    let next = delay_pc.wrapping_add(4);
                    // `jalr $zero, $rs` discards the link and is therefore a
                    // computed jump, not a call. Treating it as a call would
                    // invent both a return edge and callable owner roots.
                    let via_call = rd != 0;
                    let terminator = if let Some(targets) = exhaustive_indirect
                        .get(&pc)
                        .filter(|targets| !targets.is_empty())
                    {
                        for &target in targets {
                            if in_range(target) {
                                worklist.push_back(target);
                                if via_call && proven_roots_seen.insert(target) {
                                    proven_roots.push(target);
                                }
                            }
                        }
                        BlockTerminator::ResolvedIndirect {
                            targets: targets.clone(),
                            via_call,
                        }
                    } else {
                        indirect_sites.push(IndirectSite { pc, via_call });
                        BlockTerminator::Indirect { via_call }
                    };
                    if via_call && in_range(next) {
                        worklist.push_back(next);
                    }
                    blocks.push(BasicBlock {
                        start_va: block_start,
                        end_va: next,
                        terminator,
                    });
                    break;
                }
                ControlOp::UnconditionalBranch { target } => {
                    let target = branch_target(pc, target);
                    if target == pc.wrapping_add(4) && !delay_word_is_plain(bank_bytes, va_start, pc)
                    {
                        blocks.push(BasicBlock {
                            start_va: block_start,
                            end_va: pc,
                            terminator: BlockTerminator::SelfReferentialBranch { at: pc },
                        });
                        break;
                    }
                    mark(&mut word_class, pc, WordClass::ProvenCode);
                    let delay_pc = valid_delay!();
                    let end = delay_pc.wrapping_add(4);
                    if in_range(target) {
                        if transfer_target_is_plausible_code(bank_bytes, va_start, target, false) {
                            worklist.push_back(target);
                        } else {
                            rejected_transfer_targets.push(RejectedTransferTarget {
                                source_pc: pc,
                                target,
                            });
                        }
                    }
                    blocks.push(BasicBlock {
                        start_va: block_start,
                        end_va: end,
                        terminator: BlockTerminator::UnconditionalBranch { target },
                    });
                    break;
                }
                ControlOp::UntakenBranch { likely, link } => {
                    mark(&mut word_class, pc, WordClass::ProvenCode);
                    let delay_pc = valid_delay!();
                    let fallthrough = delay_pc.wrapping_add(4);
                    if in_range(fallthrough) {
                        worklist.push_back(fallthrough);
                    }
                    blocks.push(BasicBlock {
                        start_va: block_start,
                        end_va: fallthrough,
                        terminator: BlockTerminator::UntakenBranch {
                            fallthrough,
                            likely,
                            link,
                        },
                    });
                    break;
                }
                ControlOp::Branch { target, link } => {
                    let target = branch_target(pc, target);
                    // A branch whose own computed target is its own
                    // architectural delay slot is a real, if unusual, MIPS
                    // idiom -- `beq $zero, $zero, +0` is a documented spin
                    // loop, and a linking self-target (`bltzal $x, +0`) is a
                    // classic get-PC-into-$ra trick. Both are fine PROVIDED
                    // the delay word is an ordinary instruction: descent
                    // resolves that shape as a `PlainDelayEntryAlias`. What
                    // is never legitimate is the delay word ALSO being
                    // control-shaped -- no compiler emits a branch or jump
                    // in another instruction's delay slot, so that shape is
                    // conclusive proof this is data (Rayman 2's `bltzal
                    // $fp, +0` inside a KSEG0-pointer/float island, whose
                    // "delay slot" decodes as `jr $t9`). Peek at the delay
                    // word before deciding, so the island can never reach
                    // `extract_plain_delay_entry_aliases`'s `UnsupportedDelayEntry`
                    // by manufacturing that same edge.
                    if target == pc.wrapping_add(4) && !delay_word_is_plain(bank_bytes, va_start, pc)
                    {
                        blocks.push(BasicBlock {
                            start_va: block_start,
                            end_va: pc,
                            terminator: BlockTerminator::SelfReferentialBranch { at: pc },
                        });
                        break;
                    }
                    mark(&mut word_class, pc, WordClass::ProvenCode);
                    let delay_pc = valid_delay!();
                    // Ordinary branch: delay slot always executes (both
                    // taken and not-taken paths run it), so it's
                    // unconditionally proven code.
                    let fallthrough = delay_pc.wrapping_add(4);
                    if in_range(target) {
                        if transfer_target_is_plausible_code(bank_bytes, va_start, target, false) {
                            worklist.push_back(target);
                            if link {
                                direct_calls.push((pc, target));
                                if proven_roots_seen.insert(target) {
                                    proven_roots.push(target);
                                }
                            }
                        } else {
                            rejected_transfer_targets.push(RejectedTransferTarget {
                                source_pc: pc,
                                target,
                            });
                        }
                    } else if link {
                        // Out-of-range link target: not this guard's
                        // concern, keep the historical behavior of
                        // recording the call fact regardless of range.
                        direct_calls.push((pc, target));
                    }
                    if in_range(fallthrough) {
                        worklist.push_back(fallthrough);
                    }
                    blocks.push(BasicBlock {
                        start_va: block_start,
                        end_va: fallthrough,
                        terminator: BlockTerminator::Branch {
                            target,
                            fallthrough,
                            link,
                        },
                    });
                    break;
                }
                ControlOp::BranchLikely { target, link } => {
                    let target = branch_target(pc, target);
                    // Same self-referential-target guard as `Branch`: a
                    // self-targeting branch is fine when its delay word is
                    // ordinary code, and only conclusive proof of data when
                    // that word is ALSO control-shaped.
                    if target == pc.wrapping_add(4) && !delay_word_is_plain(bank_bytes, va_start, pc)
                    {
                        blocks.push(BasicBlock {
                            start_va: block_start,
                            end_va: pc,
                            terminator: BlockTerminator::SelfReferentialBranch { at: pc },
                        });
                        break;
                    }
                    mark(&mut word_class, pc, WordClass::ProvenCode);
                    let delay_pc = valid_delay!();
                    // Branch-likely annulment: the delay slot only executes
                    // on the TAKEN path. It is still proven code (reached
                    // via the taken edge) but must not be treated as
                    // unconditionally-executed fallthrough code -- callers
                    // needing that distinction should consult the
                    // `BranchLikely` terminator, not assume `ProvenCode`
                    // implies "always executes".
                    let fallthrough = delay_pc.wrapping_add(4);
                    if in_range(target) {
                        if transfer_target_is_plausible_code(bank_bytes, va_start, target, false) {
                            worklist.push_back(target);
                            if link {
                                direct_calls.push((pc, target));
                                if proven_roots_seen.insert(target) {
                                    proven_roots.push(target);
                                }
                            }
                        } else {
                            rejected_transfer_targets.push(RejectedTransferTarget {
                                source_pc: pc,
                                target,
                            });
                        }
                    } else if link {
                        direct_calls.push((pc, target));
                    }
                    if in_range(fallthrough) {
                        worklist.push_back(fallthrough);
                    }
                    blocks.push(BasicBlock {
                        start_va: block_start,
                        end_va: fallthrough,
                        terminator: BlockTerminator::BranchLikely {
                            target,
                            fallthrough,
                            link,
                        },
                    });
                    break;
                }
            }
        }
    }

    let (plain_delay_entry_aliases, unsupported_delay_entries) =
        extract_plain_delay_entry_aliases(&mut blocks, bank_bytes, va_start);
    canonicalize_blocks(
        &mut blocks,
        &unsupported_delay_entries
            .iter()
            .map(|entry| entry.entry_va)
            .collect(),
    );
    direct_calls.clear();
    tail_transfers.clear();
    indirect_sites.clear();
    for block in &blocks {
        let control_pc = block.end_va.checked_sub(8);
        match &block.terminator {
            BlockTerminator::Call { target, .. } => {
                direct_calls.push((control_pc.expect("call block contains delay pair"), *target));
            }
            BlockTerminator::Tail { target } => {
                tail_transfers.push((control_pc.expect("tail block contains delay pair"), *target));
            }
            BlockTerminator::Branch {
                target, link: true, ..
            }
            | BlockTerminator::BranchLikely {
                target, link: true, ..
            } => {
                direct_calls.push((
                    control_pc.expect("link-branch block contains delay pair"),
                    *target,
                ));
            }
            BlockTerminator::Indirect { via_call } => {
                indirect_sites.push(IndirectSite {
                    pc: control_pc.expect("indirect block contains delay pair"),
                    via_call: *via_call,
                });
            }
            _ => {}
        }
    }
    direct_calls.sort_unstable();
    direct_calls.dedup();
    tail_transfers.sort_unstable();
    tail_transfers.dedup();
    indirect_sites.sort_by_key(|site| (site.pc, site.via_call));
    indirect_sites.dedup_by_key(|site| (site.pc, site.via_call));
    rejected_transfer_targets.sort_by_key(|rejection| (rejection.source_pc, rejection.target));
    rejected_transfer_targets.dedup();

    Cfg {
        bank: bank.to_string(),
        word_class,
        blocks,
        direct_calls,
        tail_transfers,
        indirect_sites,
        plain_delay_entry_aliases,
        unsupported_delay_entries,
        rejected_transfer_targets,
        proven_roots,
    }
}

fn is_delay_slot_control_terminator(terminator: &BlockTerminator) -> bool {
    matches!(
        terminator,
        BlockTerminator::Tail { .. }
            | BlockTerminator::Call { .. }
            | BlockTerminator::Return
            | BlockTerminator::Indirect { .. }
            | BlockTerminator::ResolvedIndirect { .. }
            | BlockTerminator::UnconditionalBranch { .. }
            | BlockTerminator::UntakenBranch { .. }
            | BlockTerminator::Branch { .. }
            | BlockTerminator::BranchLikely { .. }
    )
}

fn extract_plain_delay_entry_aliases(
    blocks: &mut Vec<BasicBlock>,
    bank_bytes: &[u8],
    va_start: u32,
) -> (Vec<PlainDelayEntryAlias>, Vec<UnsupportedDelayEntry>) {
    let mut aliases = Vec::new();
    let mut unsupported = Vec::new();
    let mut by_start: BTreeMap<u32, BasicBlock> = BTreeMap::new();
    let mut control_by_end: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    for block in blocks.drain(..) {
        if is_delay_slot_control_terminator(&block.terminator)
            || matches!(block.terminator, BlockTerminator::ProhibitedDelaySlot { .. })
        {
            control_by_end
                .entry(block.end_va)
                .or_default()
                .insert(block.start_va);
        }
        let replaced = by_start.insert(block.start_va, block);
        debug_assert!(
            replaced.is_none(),
            "CFG worklist must emit at most one block per start_va"
        );
    }
    let entry_candidates: Vec<u32> = by_start.keys().copied().collect();
    for entry_va in entry_candidates {
        let Some(control_pc) = entry_va.checked_sub(4) else {
            continue;
        };
        let Some(continuation_va) = entry_va.checked_add(4) else {
            continue;
        };
        let plain = entry_va
            .checked_sub(va_start)
            .and_then(|off| read_word(bank_bytes, off as usize))
            .is_some_and(|word| matches!(classify_control(word), ControlOp::Plain));
        // bounded-n: blocks sharing one exact `end_va` (typically 1-2).
        let predecessor_reached = control_by_end
            .get(&continuation_va)
            .is_some_and(|starts| starts.iter().any(|&start| start <= control_pc));
        if !by_start.contains_key(&entry_va) || !predecessor_reached {
            continue;
        }

        if !plain {
            unsupported.push(UnsupportedDelayEntry {
                entry_va,
                control_pc,
            });
            continue;
        }
        let mut block = by_start
            .remove(&entry_va)
            .expect("verified present by contains_key above");
        let was_control = is_delay_slot_control_terminator(&block.terminator);
        if was_control {
            if let Some(starts) = control_by_end.get_mut(&block.end_va) {
                starts.remove(&entry_va);
            }
        }
        if !by_start.contains_key(&continuation_va) && block.end_va > continuation_va {
            block.start_va = continuation_va;
            if was_control {
                control_by_end
                    .entry(block.end_va)
                    .or_default()
                    .insert(continuation_va);
            }
            by_start.insert(continuation_va, block);
        }
        aliases.push(PlainDelayEntryAlias {
            entry_va,
            control_pc,
            continuation_va,
        });
    }
    blocks.extend(by_start.into_values());
    aliases.sort_by_key(|alias| alias.entry_va);
    aliases.dedup_by_key(|alias| alias.entry_va);
    unsupported.sort_by_key(|entry| entry.entry_va);
    unsupported.dedup_by_key(|entry| entry.entry_va);
    (aliases, unsupported)
}

/// Recursive descent can discover a branch target after an earlier scan has
/// already crossed that address. Every discovered block start is nonetheless
/// a mandatory leader: truncate any earlier overlapping span into an ordinary
/// fallthrough prefix. The later block retains the real terminator, producing
/// a disjoint canonical graph without re-decoding or inventing an edge.
fn canonicalize_blocks(blocks: &mut [BasicBlock], retained_overlaps: &BTreeSet<u32>) {
    blocks.sort_by_key(|block| block.start_va);
    let starts: Vec<u32> = blocks.iter().map(|block| block.start_va).collect();
    for block in blocks.iter_mut() {
        let first_after = starts.partition_point(|&start| start <= block.start_va);
        for &leader in &starts[first_after..] {
            if leader >= block.end_va {
                break;
            }
            if !retained_overlaps.contains(&leader) {
                block.end_va = leader;
                block.terminator = BlockTerminator::Fallthrough { next: leader };
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asm(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_be_bytes()).collect()
    }

    const NOP: u32 = 0x0000_0000; // sll $zero, $zero, 0

    fn jal(target: u32) -> u32 {
        0x0c00_0000 | (target >> 2 & 0x03ff_ffff)
    }

    #[test]
    fn a_float_that_the_cpu_would_skip_is_still_data() {
        let hundred = 100.0f32.to_bits();
        assert_eq!(
            fn64_cpu_runtime::decode(hundred),
            fn64_cpu_runtime::Instruction::ReservedCop0 { word: hundred }
        );
        assert_eq!(
            classify_control(hundred),
            ControlOp::Invalid { word: hundred }
        );
    }

    #[test]
    fn exact_call_to_plain_delay_word_preserves_predecessor_pair() {
        let base = 0x8000_0000;
        let predecessor = base + 16;
        let delay_entry = predecessor + 4;
        let bytes = asm(&[
            jal(delay_entry),
            NOP,
            0x03e0_0008,
            NOP,
            0x1100_0001, // beq $t0, $zero, +1
            NOP,
            0x03e0_0008,
            NOP,
        ]);

        let cfg = build_cfg("bank", &bytes, base, &[base, predecessor]);

        assert_eq!(
            cfg.plain_delay_entry_aliases,
            vec![PlainDelayEntryAlias {
                entry_va: delay_entry,
                control_pc: predecessor,
                continuation_va: delay_entry + 4,
            }]
        );
        assert!(cfg.proven_roots.contains(&delay_entry));
        assert!(!cfg.blocks.iter().any(|block| block.start_va == delay_entry));
        assert!(cfg.blocks.iter().any(|block| {
            block.start_va == predecessor
                && block.end_va == delay_entry + 4
                && matches!(block.terminator, BlockTerminator::Branch { .. })
        }));
    }

    #[test]
    fn exhaustive_jalr_to_plain_delay_word_uses_same_alias() {
        let base = 0x8000_0000;
        let predecessor = base + 16;
        let delay_entry = predecessor + 4;
        let jalr_ra_t9 = (25u32 << 21) | (31u32 << 11) | 0x09;
        let bytes = asm(&[
            jalr_ra_t9,
            NOP,
            0x03e0_0008,
            NOP,
            0x1100_0001, // beq $t0, $zero, +1
            NOP,
            0x03e0_0008,
            NOP,
        ]);
        let exhaustive = BTreeMap::from([(base, vec![delay_entry])]);

        let cfg = build_cfg_with_indirect("bank", &bytes, base, &[base, predecessor], &exhaustive);

        assert!(cfg.proven_roots.contains(&delay_entry));
        assert_eq!(cfg.plain_delay_entry_aliases[0].entry_va, delay_entry);
        assert!(!cfg.blocks.iter().any(|block| block.start_va == delay_entry));
    }

    #[test]
    fn exact_noncall_transfers_to_plain_delay_word_are_transfer_only_aliases() {
        let base = 0x8000_0000;
        let predecessor = base + 16;
        let delay_entry = predecessor + 4;
        let jump = 0x0800_0000 | (delay_entry >> 2 & 0x03ff_ffff);
        let jr_t9 = (25u32 << 21) | 0x08;
        for (transfer, exhaustive) in [
            (jump, BTreeMap::new()),
            (jr_t9, BTreeMap::from([(base, vec![delay_entry])])),
        ] {
            let bytes = asm(&[
                transfer,
                NOP,
                0x03e0_0008,
                NOP,
                0x1100_0001, // beq $t0, $zero, +1
                NOP,
                0x03e0_0008,
                NOP,
            ]);
            let cfg =
                build_cfg_with_indirect("bank", &bytes, base, &[base, predecessor], &exhaustive);
            assert!(cfg
                .plain_delay_entry_aliases
                .iter()
                .any(|alias| { alias.entry_va == delay_entry && alias.control_pc == predecessor }));
            assert!(!cfg.proven_roots.contains(&delay_entry));
            assert!(!cfg.blocks.iter().any(|block| block.start_va == delay_entry));
            assert!(cfg
                .blocks
                .iter()
                .any(|block| { block.start_va == predecessor && block.end_va == delay_entry + 4 }));
        }
    }

    #[test]
    fn control_shaped_delay_entry_is_retained_as_an_explicit_blocker() {
        let base = 0x8000_0000;
        let bytes = asm(&[0x03e0_0008, 0x03e0_0008, NOP]);
        let cfg = build_cfg("bank", &bytes, base, &[base, base + 4]);

        assert!(cfg.plain_delay_entry_aliases.is_empty());
        assert_eq!(
            cfg.unsupported_delay_entries,
            vec![UnsupportedDelayEntry {
                entry_va: base + 4,
                control_pc: base,
            }]
        );
        assert!(cfg.blocks.iter().any(|block| {
            block.start_va == base
                && block.end_va == base + 8
                && matches!(
                    block.terminator,
                    BlockTerminator::ProhibitedDelaySlot {
                        control_pc,
                        delay_pc,
                        word: 0x03e0_0008,
                    } if control_pc == base && delay_pc == base + 4
                )
        }));
        assert!(cfg.blocks.iter().any(|block| block.start_va == base + 4));
    }

    #[test]
    fn cfg_old_json_defaults_delay_entry_metadata() {
        let cfg = build_cfg(
            "bank",
            &asm(&[0x03e0_0008, NOP]),
            0x8000_0000,
            &[0x8000_0000],
        );
        let mut value = serde_json::to_value(cfg).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("plain_delay_entry_aliases");
        object.remove("unsupported_delay_entries");

        let decoded: Cfg = serde_json::from_value(value).unwrap();
        assert!(decoded.plain_delay_entry_aliases.is_empty());
        assert!(decoded.unsupported_delay_entries.is_empty());
    }

    #[test]
    fn detect_embedded_data_finds_pointer_table_not_code() {
        // Two ordinary instructions, then a 4-entry inline pointer table
        // of bank-internal aligned addresses.
        let code = [0x27bd_ffe8u32, 0x03e0_0008]; // addiu sp; jr ra
        let table = [0x8000_0100u32, 0x8000_0140, 0x8000_0180, 0x8000_01c0];
        let mut words = Vec::new();
        words.extend_from_slice(&code);
        words.extend_from_slice(&table);
        let bytes = asm(&words);
        let fences = detect_embedded_data(&bytes, 0x8000_0000, 0x8000_1000, 4);
        // Only the table (starting at index 2 = VA 0x...08) is fenced.
        assert_eq!(fences.into_iter().collect::<Vec<_>>(), vec![0x8000_0008]);
        // A run of 3 is below threshold: nothing fenced.
        let short = asm(&[0x27bd_ffe8, 0x8000_0100, 0x8000_0140, 0x8000_0180]);
        assert!(detect_embedded_data(&short, 0x8000_0000, 0x8000_1000, 4).is_empty());
    }

    #[test]
    fn data_fence_stops_descent_before_the_fenced_word() {
        // A leaf function (addiu $sp; jr $ra; nop) immediately followed by
        // an embedded float-constant block that decodes as a valid COP1
        // store with an in-window computed target. Without a fence,
        // descent past the leaf would decode the float and could branch
        // anywhere. With the block's start fenced, descent stops clean.
        let float_word = 0xe032_ada2; // sdc1-shaped; must never be decoded
        let bytes = asm(&[0x27bd_ffe8, 0x03e0_0008, NOP, float_word, float_word]);
        let fence: BTreeSet<u32> = [0x8000_000c].into_iter().collect();
        let cfg = build_cfg_fenced(
            "boot",
            &bytes,
            0x8000_0000,
            &[0x8000_0000, 0x8000_000c],
            &BTreeMap::new(),
            &fence,
        );
        // The fenced root at 0x...0c is a zero-instruction DataFence block;
        // the float word is never classified as code.
        let fenced = cfg
            .blocks
            .iter()
            .find(|b| b.start_va == 0x8000_000c)
            .expect("fenced block present");
        assert!(matches!(
            fenced.terminator,
            BlockTerminator::DataFence { at: 0x8000_000c }
        ));
        assert_eq!(fenced.start_va, fenced.end_va);
        assert!(!cfg.word_class.contains_key(&0x8000_000c));
        // The same input WITHOUT the fence does decode the float word.
        let unfenced = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000, 0x8000_000c]);
        assert_eq!(
            unfenced.word_class.get(&0x8000_000c),
            Some(&WordClass::ProvenCode)
        );
    }

    #[test]
    fn j_into_repeated_data_word_is_not_descended_into() {
        // Donald Duck (Goin' Quackers): real code at 0x800b03cc is `j
        // 0x800b9f74`, landing in a clamp/ramp table of repeated
        // 0x5c5c5c5c words. That word decodes as `bgtzl` (opcode 0x17), and
        // so does the next word -- a control instruction whose delay slot
        // is itself control-shaped, the exact shape that manufactures an
        // `UnsupportedDelayEntry` if descended into. The target word is not
        // plausibly code, so the `j` must not enqueue it.
        const DATA_WORD: u32 = 0x5c5c_5c5c;
        let base = 0x8000_0000u32;
        let target = base + 0x20;
        let j_word = 0x0800_0000 | ((target >> 2) & 0x03ff_ffff);
        let mut words = vec![j_word, NOP]; // j target ; delay slot
        words.resize(8, NOP);
        words.extend(std::iter::repeat_n(DATA_WORD, 8));
        let bytes = asm(&words);

        let cfg = build_cfg("boot", &bytes, base, &[base]);

        assert_eq!(cfg.tail_transfers, vec![(base, target)]);
        assert_eq!(
            cfg.rejected_transfer_targets,
            vec![RejectedTransferTarget {
                source_pc: base,
                target,
            }]
        );
        // Descent never entered the data island: none of its words were
        // classified as code, and no block starts there.
        assert!(!cfg.word_class.contains_key(&target));
        assert!(!cfg.blocks.iter().any(|block| block.start_va == target));
    }

    #[test]
    fn j_into_genuine_code_is_still_descended_into() {
        // Same shape as `j_into_repeated_data_word_is_not_descended_into`,
        // but the target is an ordinary leaf function (addiu sp; jr ra;
        // nop). Descent must still enter it: the guard is conservative and
        // must not cost real reachable code.
        let base = 0x8000_0000u32;
        let target = base + 0x20;
        let j_word = 0x0800_0000 | ((target >> 2) & 0x03ff_ffff);
        let mut words = vec![j_word, NOP];
        words.resize(8, NOP);
        words.extend([0x27bd_ffe8, 0x03e0_0008, NOP]); // addiu sp; jr ra; nop

        let bytes = asm(&words);
        let cfg = build_cfg("boot", &bytes, base, &[base]);

        assert_eq!(cfg.tail_transfers, vec![(base, target)]);
        assert!(cfg.rejected_transfer_targets.is_empty());
        assert_eq!(cfg.word_class[&target], WordClass::ProvenCode);
        assert!(cfg.blocks.iter().any(|block| {
            block.start_va == target && matches!(block.terminator, BlockTerminator::Return)
        }));
    }

    #[test]
    fn branch_targeting_its_own_delay_slot_is_rejected_as_data() {
        // Rayman 2: a `j` lands on a `nop` inside a KSEG0-pointer/float
        // data island -- ambiguous on its own (a leading nop also opens
        // real functions) -- but straight-line descent from that nop hits
        // `bltzal $fp, +0`, whose computed branch target is its own
        // architectural delay slot, which in turn decodes as `jr $t9`
        // (control-shaped, not an ordinary instruction). No compiler places
        // a branch in another instruction's delay slot; that combination is
        // conclusive proof of data. Descent must stop there rather than
        // manufacturing the self-referential edge (the exact geometry that
        // crashed the composer before this fix: 0x800be420/0x800be424).
        let jr_t9 = (25u32 << 21) | 0x08; // jr $t9
        let base = 0x8000_0000u32;
        let target = base + 0x20;
        let j_word = 0x0800_0000 | ((target >> 2) & 0x03ff_ffff);
        let mut words = vec![j_word, NOP];
        words.resize(8, NOP);
        words.push(NOP); // the `j` target: a nop, ambiguous on its own
        words.push(0x07d0_0000); // bltzal $fp, +0 -- targets its own delay slot
        words.push(jr_t9); // that delay slot: control-shaped, not ordinary

        let bytes = asm(&words);
        let cfg = build_cfg("boot", &bytes, base, &[base]);

        // Straight-line descent from the `j` target (the leading nop) walks
        // into the branch within the SAME block -- it ends that block right
        // before the bogus branch, one word long (just the nop), the same
        // shape as a `DataFence` reached mid-run.
        let branch_pc = target + 4;
        let block = cfg
            .blocks
            .iter()
            .find(|block| block.start_va == target)
            .expect("descent enters the nop-opened block");
        assert_eq!(block.end_va, branch_pc);
        assert_eq!(
            block.terminator,
            BlockTerminator::SelfReferentialBranch { at: branch_pc }
        );
        // Neither the branch word nor its would-be delay slot is ever
        // classified as code.
        assert!(!cfg.word_class.contains_key(&branch_pc));
        assert!(!cfg.word_class.contains_key(&(branch_pc + 4)));
    }

    #[test]
    fn branch_targeting_its_own_plain_delay_slot_is_a_legitimate_idiom() {
        // `beq $zero, $zero, +0` is a documented MIPS spin-loop idiom: its
        // computed target IS its own delay slot, same as the data shape
        // above, but the delay word is ordinary code (a nop here). This
        // must NOT be rejected -- the self-reference alone is not proof of
        // data, only a self-reference onto a control-shaped word is. The
        // existing `plain_delay_entry_aliases` machinery is what actually
        // resolves this shape.
        let beq_self = 0x1000_0000u32; // beq $zero, $zero, +0
        let base = 0x8000_0000u32;
        let bytes = asm(&[beq_self, NOP, NOP]);

        let cfg = build_cfg("boot", &bytes, base, &[base]);

        assert!(!cfg
            .blocks
            .iter()
            .any(|block| matches!(block.terminator, BlockTerminator::SelfReferentialBranch { .. })));
        assert_eq!(cfg.plain_delay_entry_aliases.len(), 1);
        assert_eq!(cfg.plain_delay_entry_aliases[0].entry_va, base + 4);
    }

    #[test]
    fn eret_has_no_delay_slot_or_static_successor() {
        let base = 0x8000_0000;
        let next = base + 8;
        let bytes = asm(&[NOP, 0x4200_0018, jal(base + 0x100), NOP]);
        let cfg = build_cfg("boot", &bytes, base, &[base]);
        assert_eq!(cfg.blocks.len(), 1);
        assert_eq!(cfg.blocks[0].end_va, next);
        assert_eq!(cfg.blocks[0].terminator, BlockTerminator::Eret);
        assert!(crate::closure::concrete_successors(&cfg.blocks[0]).is_empty());
        assert!(cfg.direct_calls.is_empty());
        assert_eq!(cfg.word_class[&(base + 4)], WordClass::ProvenCode);
        assert_ne!(cfg.word_class.get(&next), Some(&WordClass::ProvenCode));

        let cfg = build_cfg("boot", &bytes, base, &[base, next]);
        assert!(crate::closure::concrete_successors(&cfg.blocks[0]).is_empty());
        assert_eq!(cfg.direct_calls, [(next, base + 0x100)]);
    }

    #[test]
    fn eret_target_does_not_require_a_plain_word_after_it() {
        let base = 0x8000_0000;
        let bytes = asm(&[0x1000_0001, NOP, 0x4200_0018, jal(base)]);
        let cfg = build_cfg("boot", &bytes, base, &[base]);
        assert!(cfg.rejected_transfer_targets.is_empty());
        assert!(cfg.blocks.iter().any(|block| {
            block.start_va == base + 8 && block.terminator == BlockTerminator::Eret
        }));
        assert!(cfg.direct_calls.is_empty());
    }

    #[test]
    fn straight_line_falls_off_end_as_ran_off_end() {
        let bytes = asm(&[NOP, NOP, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert_eq!(cfg.blocks.len(), 1);
        assert!(matches!(
            cfg.blocks[0].terminator,
            BlockTerminator::RanOffEnd
        ));
        for va in [0x8000_0000u32, 0x8000_0004, 0x8000_0008] {
            assert_eq!(cfg.word_class[&va], WordClass::ProvenCode);
        }
    }

    #[test]
    fn jal_records_direct_call_and_proves_target_as_root() {
        // jal 0x80000100 ; nop (delay slot) ; [instr at return addr]
        let jal_target: u32 = 0x8000_0100;
        let jal_word = 0x0c00_0000 | ((jal_target >> 2) & 0x03ff_ffff);
        let bytes = asm(&[jal_word, NOP, NOP]);
        // Bank spans far enough to include the jal target too, as a second
        // region of straight-line code.
        let mut full = bytes;
        full.resize(0x200, 0);
        full[0x100..0x104].copy_from_slice(&NOP.to_be_bytes());
        let cfg = build_cfg("boot", &full, 0x8000_0000, &[0x8000_0000]);

        assert_eq!(cfg.direct_calls, vec![(0x8000_0000, jal_target)]);
        assert!(cfg.proven_roots.contains(&jal_target));
        assert_eq!(cfg.word_class[&0x8000_0000], WordClass::ProvenCode);
        assert_eq!(cfg.word_class[&0x8000_0004], WordClass::ProvenCode); // delay slot
        assert_eq!(cfg.word_class[&jal_target], WordClass::ProvenCode);
    }

    #[test]
    fn jr_ra_terminates_as_return() {
        // jr $ra ; nop
        let jr_ra = 0x03e0_0008u32;
        let bytes = asm(&[jr_ra, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert_eq!(cfg.blocks.len(), 1);
        assert!(matches!(cfg.blocks[0].terminator, BlockTerminator::Return));
        assert!(cfg.indirect_sites.is_empty());
    }

    #[test]
    fn jr_other_register_is_recorded_as_indirect_site() {
        // jr $t9 (register 25)
        let jr_t9 = (25u32 << 21) | 0x08;
        let bytes = asm(&[jr_t9, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert_eq!(cfg.indirect_sites.len(), 1);
        assert_eq!(cfg.indirect_sites[0].pc, 0x8000_0000);
        assert!(!cfg.indirect_sites[0].via_call);
    }

    #[test]
    fn jalr_is_recorded_as_indirect_call_site() {
        // jalr $t9 -> rd defaults to $ra(31) in the field, rs=25 ($t9)
        let jalr = (25u32 << 21) | (31u32 << 11) | 0x09;
        let bytes = asm(&[jalr, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert_eq!(cfg.indirect_sites.len(), 1);
        assert!(cfg.indirect_sites[0].via_call);
    }

    #[test]
    fn jalr_zero_is_a_computed_jump_without_fallthrough() {
        // jalr $zero, $t9; nop; invalid. The invalid word would be visited if
        // discovery invented a call-return edge after a link-discarding jalr.
        let jalr_zero = (25u32 << 21) | 0x09;
        let unknown = 0x7801_2345;
        let bytes = asm(&[jalr_zero, NOP, unknown]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert_eq!(cfg.indirect_sites.len(), 1);
        assert!(!cfg.indirect_sites[0].via_call);
        assert!(matches!(
            cfg.blocks[0].terminator,
            BlockTerminator::Indirect { via_call: false }
        ));
        assert!(!cfg.word_class.contains_key(&0x8000_0008));
    }

    #[test]
    fn regimm_link_branch_proves_its_direct_callable_target() {
        // bltzal $at, +3; nop. The conditional link branch has both ordinary
        // branch successors and a direct callable edge to 0x80000010.
        let bltzal = (1u32 << 26) | (1u32 << 21) | (0x10u32 << 16) | 3;
        let bytes = asm(&[bltzal, NOP, NOP, NOP, NOP, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert_eq!(cfg.direct_calls, vec![(0x8000_0000, 0x8000_0010)]);
        assert!(cfg.proven_roots.contains(&0x8000_0010));
        assert!(matches!(
            cfg.blocks[0].terminator,
            BlockTerminator::Branch {
                target: 0x8000_0010,
                fallthrough: 0x8000_0008,
                link: true,
            }
        ));
    }

    #[test]
    fn canonical_leader_rebuilds_transfer_denominators_from_final_blocks() {
        let jal = 0x0c00_0005u32; // jal 0x80000014
        let bytes = asm(&[NOP, NOP, jal, NOP, NOP, 0x03e0_0008, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000, 0x8000_0008]);
        assert_eq!(cfg.direct_calls, vec![(0x8000_0008, 0x8000_0014)]);
        assert!(matches!(
            cfg.blocks[0].terminator,
            BlockTerminator::Fallthrough { next: 0x8000_0008 }
        ));
        assert!(matches!(
            cfg.blocks[1].terminator,
            BlockTerminator::Call {
                target: 0x8000_0014,
                next: 0x8000_0010
            }
        ));
    }

    #[test]
    fn unknown_root_word_is_not_proven_code() {
        let unknown = 0x7801_2345;
        let cfg = build_cfg("boot", &asm(&[unknown]), 0x8000_0000, &[0x8000_0000]);
        assert!(!cfg.word_class.contains_key(&0x8000_0000));
        assert!(matches!(
            cfg.blocks[0].terminator,
            BlockTerminator::InvalidInstruction {
                pc: 0x8000_0000,
                word: 0x7801_2345
            }
        ));
    }

    #[test]
    fn unknown_delay_word_is_not_proven_code() {
        let jr_ra = 0x03e0_0008u32;
        let unknown = 0x7801_2345;
        let cfg = build_cfg("boot", &asm(&[jr_ra, unknown]), 0x8000_0000, &[0x8000_0000]);
        assert_eq!(
            cfg.word_class.get(&0x8000_0000),
            Some(&WordClass::ProvenCode)
        );
        assert!(!cfg.word_class.contains_key(&0x8000_0004));
        assert!(matches!(
            cfg.blocks[0].terminator,
            BlockTerminator::InvalidInstruction {
                pc: 0x8000_0004,
                word: 0x7801_2345
            }
        ));
    }

    #[test]
    fn final_control_word_reports_missing_delay_slot() {
        let jr_ra = 0x03e0_0008u32;
        let cfg = build_cfg("boot", &asm(&[jr_ra]), 0x8000_0000, &[0x8000_0000]);
        assert!(matches!(
            cfg.blocks[0].terminator,
            BlockTerminator::MissingDelaySlot {
                control_pc: 0x8000_0000
            }
        ));
    }

    #[test]
    fn branch_delay_slot_is_always_proven_code_and_both_edges_enqueued() {
        // beq $t0, $zero, +2 (skip one word) ; nop (delay slot, always
        // executes) ; nop (fallthrough target if not taken) ; nop (branch target)
        let beq = 0x1100_0002u32; // opcode 0x04 (beq), rs=$t0, rt=$zero, imm=2
        let bytes = asm(&[beq, NOP, NOP, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        let block0 = &cfg.blocks[0];
        match &block0.terminator {
            BlockTerminator::Branch {
                target,
                fallthrough,
                link,
            } => {
                assert_eq!(*fallthrough, 0x8000_0008);
                assert_eq!(*target, 0x8000_000c); // pc+4 + (2<<2) = 0+4+8 = 0xc
                assert!(!link);
            }
            other => panic!("expected Branch, got {other:?}"),
        }
        // delay slot (pc+4) is proven code regardless of branch outcome
        assert_eq!(cfg.word_class[&0x8000_0004], WordClass::ProvenCode);
    }

    #[test]
    fn unconditional_branch_does_not_fall_through_into_trailing_rsp_microcode() {
        // Regression for Sin and Punishment (`NGUE`): `beq $zero, $zero` (`b`)
        // followed by alignment padding and the embedded RSP boot microcode
        // (`j 0x84001064`). The fallthrough word after the delay slot is
        // architecturally unreachable and must never enter CFG closure.
        let b_back = 0x1000_fffeu32; // beq $zero, $zero, -2 (loop to 0x8000_0000)
        let rsp_j_imem = 0x0900_0419u32; // j 0x8400_1064 (RSP IMEM boot jump)
        let bytes = asm(&[
            NOP,        // 0x8000_0000: loop body
            b_back,     // 0x8000_0004: b 0x8000_0000
            NOP,        // 0x8000_0008: delay slot (always executes)
            NOP,        // 0x8000_000c: alignment padding (unreachable)
            rsp_j_imem, // 0x8000_0010: embedded RSP boot microcode (unreachable)
            NOP,        // 0x8000_0014
        ]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert_eq!(cfg.blocks.len(), 1);
        assert_eq!(
            cfg.blocks[0].terminator,
            BlockTerminator::UnconditionalBranch {
                target: 0x8000_0000
            }
        );
        assert_eq!(cfg.word_class[&0x8000_0008], WordClass::ProvenCode);
        assert!(!cfg.word_class.contains_key(&0x8000_000c));
        assert!(!cfg.word_class.contains_key(&0x8000_0010));
        assert!(cfg.tail_transfers.is_empty());
    }

    #[test]
    fn pc_relative_branch_into_sb_or_lb_after_unconditional_branch_is_proven() {
        // Regression for B2 (NDYE 0x80102304 -> 0x80102318): `sb $a2, -0x3430($at)`
        // (`0xa026_cbd0`) and `lb $a2, 0x10($zero)` (`0x8006_0010`) have bits
        // matching the KSEG0/KSEG1 RDRAM pointer window (`word >> 28` in {8, a},
        // low 28 bits < 0x0080_0000). When reached via a conditional or
        // unconditional PC-relative branch right after an unconditional `b`,
        // they must still be proven code.
        let bne_else = 0x1719_0003u32; // bne $t8, $t9, +3 -> 0x8000_0010
        let b_merge = 0x1000_0002u32; // b +2 -> 0x8000_0014 (skips else_arm at 0x10)
        let b_direct = 0x1000_0001u32; // b +1 -> 0x8000_0008 (targets sb/lb directly)
        let jr_ra = 0x03e0_0008u32;
        for target_word in [
            0xa026_cbd0u32, // sb $a2, -0x3430($at)
            0xa040_0003u32, // sb $zero, 3($v0)
            0x8006_0010u32, // lb $a2, 0x10($zero)
        ] {
            // Conditional branch (`Branch`) arm: `else_arm` at 0x8000_0010 is
            // reached ONLY via `bne`, never via `b_merge` (which jumps to 0x14).
            let bytes = asm(&[
                bne_else,    // 0x8000_0000: bne -> 0x8000_0010
                NOP,         // 0x8000_0004: delay slot
                b_merge,     // 0x8000_0008: b -> 0x8000_0014
                NOP,         // 0x8000_000c: delay slot
                target_word, // 0x8000_0010: else_arm (only reached via bne)
                jr_ra,       // 0x8000_0014: merge
                NOP,         // 0x8000_0018: delay slot
            ]);
            let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
            assert!(
                cfg.rejected_transfer_targets.is_empty(),
                "word {target_word:#010x} must not be rejected as a KSEG pointer"
            );
            assert_eq!(
                cfg.word_class.get(&0x8000_0010),
                Some(&WordClass::ProvenCode),
                "word {target_word:#010x} at else_arm must be ProvenCode"
            );
            assert!(
                cfg.blocks.iter().any(|b| b.start_va == 0x8000_0010),
                "else_arm at 0x8000_0010 must open a proven block for {target_word:#010x}"
            );

            // Unconditional branch (`UnconditionalBranch`) arm directly
            // targeting `sb`/`lb`.
            let uncond_bytes = asm(&[
                b_direct,    // 0x8000_0000: b -> 0x8000_0008
                NOP,         // 0x8000_0004: delay slot
                target_word, // 0x8000_0008: target reached only via `b`
                jr_ra,       // 0x8000_000c: return
                NOP,         // 0x8000_0010: delay slot
            ]);
            let uncond_cfg = build_cfg("boot", &uncond_bytes, 0x8000_0000, &[0x8000_0000]);
            assert!(
                uncond_cfg.rejected_transfer_targets.is_empty(),
                "unconditional b into {target_word:#010x} must not be rejected"
            );
            assert_eq!(
                uncond_cfg.word_class.get(&0x8000_0008),
                Some(&WordClass::ProvenCode)
            );
            assert!(uncond_cfg.blocks.iter().any(|b| b.start_va == 0x8000_0008));
        }
    }

    #[test]
    fn unconditional_non_linking_branch_variants_classify_without_fallthrough() {
        let unconditional = [
            0x1000_0002u32, // beq $zero, $zero, +2
            0x1108_0002u32, // beq $t0, $t0, +2
            0x5000_0002u32, // beql $zero, $zero, +2
            0x5108_0002u32, // beql $t0, $t0, +2
            0x1800_0002u32, // blez $zero, +2
            0x5800_0002u32, // blezl $zero, +2
            0x0401_0002u32, // bgez $zero, +2
            0x0403_0002u32, // bgezl $zero, +2
        ];
        let invalid_trailing = 0x7801_2345u32;
        for word in unconditional {
            assert_eq!(
                classify_control(word),
                ControlOp::UnconditionalBranch { target: 2 },
                "word {word:#010x} must classify as UnconditionalBranch"
            );
            let bytes = asm(&[word, NOP, invalid_trailing, 0x03e0_0008, NOP]);
            let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
            assert_eq!(
                cfg.blocks[0].terminator,
                BlockTerminator::UnconditionalBranch {
                    target: 0x8000_000c
                },
                "word {word:#010x}"
            );
            assert!(
                !cfg.word_class.contains_key(&0x8000_0008),
                "word {word:#010x} must not enqueue unreachable fallthrough"
            );
        }

        // Linking variants (`bal` = `bgezal $zero`, `bgezall $zero`) still
        // return to the fallthrough site and must keep both edges.
        let bal = 0x0411_0002u32; // bgezal $zero, +2
        let ball = 0x0413_0002u32; // bgezall $zero, +2
        assert_eq!(
            classify_control(bal),
            ControlOp::Branch {
                target: 2,
                link: true
            }
        );
        assert_eq!(
            classify_control(ball),
            ControlOp::BranchLikely {
                target: 2,
                link: true
            }
        );
        let bytes = asm(&[bal, NOP, 0x03e0_0008, NOP, 0x03e0_0008, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert!(cfg.blocks.iter().any(|b| b.start_va == 0x8000_0008));
        assert!(cfg.direct_calls.contains(&(0x8000_0000, 0x8000_000c)));
    }

    #[test]
    fn branch_likely_uses_branch_likely_terminator() {
        // beql $t0, $zero, +1
        let beql = 0x5100_0001u32; // opcode 0x14 (beql), rs=$t0, rt=$zero
        let bytes = asm(&[beql, NOP, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert!(matches!(
            cfg.blocks[0].terminator,
            BlockTerminator::BranchLikely { .. }
        ));
    }

    #[test]
    fn later_discovered_leader_splits_an_earlier_overlapping_scan() {
        // The taken block at 0x10 is queued before fallthrough 0x08. Without
        // canonicalization, scanning from 0x08 crosses 0x10 and overlaps the
        // already-built taken block through the return.
        let beq_to_10 = 0x1100_0003u32; // beq $t0, $zero, +3
        let jr_ra = 0x03e0_0008u32;
        let bytes = asm(&[beq_to_10, NOP, NOP, NOP, NOP, jr_ra, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        let starts_and_ends: Vec<_> = cfg
            .blocks
            .iter()
            .map(|block| (block.start_va, block.end_va))
            .collect();
        assert!(starts_and_ends
            .windows(2)
            .all(|pair| pair[0].1 <= pair[1].0));
        let prefix = cfg
            .blocks
            .iter()
            .find(|block| block.start_va == 0x8000_0008)
            .unwrap();
        assert_eq!(prefix.end_va, 0x8000_0010);
        assert!(matches!(
            prefix.terminator,
            BlockTerminator::Fallthrough { next: 0x8000_0010 }
        ));
    }

    #[test]
    fn indirect_target_on_a_delay_slot_does_not_sever_the_branch_delay_pair() {
        // Regression for the boot:0x800f8e90 whole-ROM-recompile blocker. A
        // computed-jump (jr) target set includes a delay-slot VA. Making that
        // VA an ordinary leader severs the branch from its delay slot, which
        // the sparse emitter correctly rejects. The target instead becomes a
        // transfer-only alias while the predecessor pair stays in one block.
        //
        // Layout: 0x08 is a branch whose delay slot is 0x0C. A jr at 0x14 has an
        // exhaustive-indirect target set that includes 0x0C.
        let beq_fwd = 0x1000_0001u32; // beq $0,$0,+1
        let jr_t9 = 0x0320_0008u32; // jr $t9 (computed jump, not $ra)
        let bytes = asm(&[
            beq_fwd, // 0x00 beq -> 0x08
            NOP,     // 0x04 (ds of 0x00)
            beq_fwd, // 0x08 beq -> 0x10  (its delay slot is 0x0C)
            NOP,     // 0x0C (ds of 0x08) -- the contested VA an indirect set names
            NOP,     // 0x10
            jr_t9,   // 0x14 computed jump
            NOP,     // 0x18 (ds of 0x14)
            NOP,     // 0x1C
        ]);
        // The jr at 0x14 resolves to {0x10, 0x0C}. 0x0C is the delay slot of
        // the branch at 0x08 and must NOT become a block start.
        let indirect = BTreeMap::from([(0x8000_0014u32, vec![0x8000_0010u32, 0x8000_000Cu32])]);
        let cfg = build_cfg_with_indirect("boot", &bytes, 0x8000_0000, &[0x8000_0000], &indirect);
        assert!(
            cfg.blocks.iter().all(|b| b.start_va != 0x8000_000C),
            "an indirect target landing on a delay slot (0x0C) was admitted as a block start, \
             severing the branch/delay pair at 0x08"
        );
        assert!(cfg
            .plain_delay_entry_aliases
            .iter()
            .any(|alias| { alias.entry_va == 0x8000_000C && alias.control_pc == 0x8000_0008 }));
        for block in &cfg.blocks {
            assert_ne!(
                block.end_va, 0x8000_000C,
                "canonicalization severed a branch/delay pair at the delay-slot VA 0x0C"
            );
        }
    }

    #[test]
    fn j_is_a_tail_transfer_not_a_call() {
        let j_target: u32 = 0x8000_0080;
        let j_word = 0x0800_0000 | ((j_target >> 2) & 0x03ff_ffff);
        let mut bytes = asm(&[j_word, NOP]);
        bytes.resize(0x100, 0);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert_eq!(cfg.tail_transfers, vec![(0x8000_0000, j_target)]);
        assert!(cfg.direct_calls.is_empty());
        assert!(!cfg.proven_roots.contains(&j_target));
        assert_eq!(cfg.word_class[&j_target], WordClass::ProvenCode);
    }

    #[test]
    fn out_of_range_target_does_not_panic_and_is_not_traversed() {
        // jal to an address far outside the bank -- must not be added as
        // a traversed root, and must not panic on the out-of-bank word
        // read.
        let far_target: u32 = 0x8fff_0000;
        let jal_word = 0x0c00_0000 | ((far_target >> 2) & 0x03ff_ffff);
        let bytes = asm(&[jal_word, NOP]);
        let cfg = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        assert!(!cfg.proven_roots.contains(&far_target));
        assert_eq!(cfg.direct_calls, vec![(0x8000_0000, far_target)]);
    }

    #[test]
    fn word_class_merge_is_commutative_and_proven_beats_candidate() {
        use WordClass::*;
        assert_eq!(ProvenCode.merge(CandidateData), ProvenCode);
        assert_eq!(CandidateData.merge(ProvenCode), ProvenCode);
        assert_eq!(ProvenCode.merge(ProvenData), Conflict);
        assert_eq!(ProvenData.merge(ProvenCode), Conflict);
        assert_eq!(Unknown.merge(CandidateCode), CandidateCode);
        assert_eq!(CandidateCode.merge(CandidateData), Unknown);
    }

    #[test]
    fn build_cfg_is_deterministic_across_repeated_calls() {
        let jal_target: u32 = 0x8000_0100;
        let jal_word = 0x0c00_0000 | ((jal_target >> 2) & 0x03ff_ffff);
        let mut bytes = asm(&[jal_word, NOP, NOP]);
        bytes.resize(0x200, 0);
        let cfg_a = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        let cfg_b = build_cfg("boot", &bytes, 0x8000_0000, &[0x8000_0000]);
        let json_a = serde_json::to_string(&cfg_a).unwrap();
        let json_b = serde_json::to_string(&cfg_b).unwrap();
        assert_eq!(json_a, json_b);
    }

    #[test]
    fn canonicalize_blocks_truncates_large_table_without_quadratic_scan() {
        const COUNT: u32 = 8192;
        let base = 0x8000_0000u32;
        let mut blocks: Vec<BasicBlock> = (0..COUNT)
            .rev()
            .map(|i| {
                let start = base + i * 8;
                // Intentionally overshoot by 8 bytes so every block except the
                // last overlaps the next leader and must be truncated.
                BasicBlock {
                    start_va: start,
                    end_va: start + 16,
                    terminator: BlockTerminator::Return,
                }
            })
            .collect();
        let retained = BTreeSet::new();
        canonicalize_blocks(&mut blocks, &retained);
        assert_eq!(blocks.len(), COUNT as usize);
        for i in 0..(COUNT - 1) as usize {
            let expected_start = base + (i as u32) * 8;
            let expected_end = expected_start + 8;
            assert_eq!(blocks[i].start_va, expected_start);
            assert_eq!(blocks[i].end_va, expected_end);
            assert_eq!(
                blocks[i].terminator,
                BlockTerminator::Fallthrough { next: expected_end }
            );
        }
        let last = blocks.last().unwrap();
        assert_eq!(last.end_va, last.start_va + 16);
        assert_eq!(last.terminator, BlockTerminator::Return);
    }

    #[test]
    fn always_false_branches_prune_target_and_preserve_fallthrough_and_flags() {
        let cases = [
            (0x1c00_0004u32, false, false), // bgtz $zero, +4
            (0x0400_0004u32, false, false), // bltz $zero, +4
            (0x1508_0004u32, false, false), // bne $t0, $t0, +4
            (0x1400_0004u32, false, false), // bne $zero, $zero, +4
            (0x0410_0004u32, false, true),  // bltzal $zero, +4
            (0x5c00_0004u32, true, false),  // bgtzl $zero, +4
            (0x0402_0004u32, true, false),  // bltzl $zero, +4
            (0x5508_0004u32, true, false),  // bnel $t0, $t0, +4
            (0x0412_0004u32, true, true),   // bltzall $zero, +4
        ];
        let base = 0x8000_0000u32;
        let jr_ra = 0x03e0_0008u32;
        let invalid_target_word = 0x7801_2345u32;

        for (word, likely, link) in cases {
            assert_eq!(
                classify_control(word),
                ControlOp::UntakenBranch { likely, link },
                "word {word:#010x}"
            );
            // Branch at +0, nop delay slot at +4, jr $ra; nop at +8..+12,
            // invalid word at +0x14 (the encoded +4 target).
            let bytes = asm(&[
                word,
                NOP,
                jr_ra,
                NOP,
                NOP,
                invalid_target_word,
            ]);
            let cfg = build_cfg("boot", &bytes, base, &[base]);
            assert_eq!(
                cfg.blocks[0].terminator,
                BlockTerminator::UntakenBranch {
                    fallthrough: base + 8,
                    likely,
                    link,
                },
                "word {word:#010x}"
            );
            assert!(
                cfg.direct_calls.is_empty(),
                "untaken branch {word:#010x} must not emit direct call"
            );
            assert!(
                !cfg.word_class.contains_key(&(base + 0x14)),
                "untaken branch {word:#010x} must not visit unreachable target"
            );
            assert!(
                cfg.blocks
                    .iter()
                    .any(|b| b.start_va == base + 8 && b.terminator == BlockTerminator::Return),
                "untaken branch {word:#010x} must continue at fallthrough"
            );
            let succs = crate::closure::concrete_successors(&cfg.blocks[0]);
            assert_eq!(succs.len(), 1, "untaken branch has only fallthrough successor");
            assert_eq!(succs[0].destination_va, base + 8);
            assert_eq!(
                succs[0].kind,
                if likely {
                    crate::closure::ConcreteTransferKind::BranchLikelyFallthrough { link }
                } else {
                    crate::closure::ConcreteTransferKind::BranchFallthrough { link }
                }
            );
        }

        // Negative controls: non-zero register / distinct registers remain real branches.
        let taken_possible = [
            (0x1c40_0003u32, false, false), // bgtz $v0, +3
            (0x0440_0003u32, false, false), // bltz $v0, +3
            (0x1509_0003u32, false, false), // bne $t0, $t1, +3
            (0x0450_0003u32, false, true),  // bltzal $v0, +3
            (0x5c40_0003u32, true, false),  // bgtzl $v0, +3
            (0x0442_0003u32, true, false),  // bltzl $v0, +3
            (0x5509_0003u32, true, false),  // bnel $t0, $t1, +3
            (0x0452_0003u32, true, true),   // bltzall $v0, +3
        ];
        for (word, likely, link) in taken_possible {
            let bytes = asm(&[word, NOP, jr_ra, NOP, jr_ra, NOP]);
            let cfg = build_cfg("boot", &bytes, base, &[base]);
            assert_eq!(
                cfg.blocks[0].terminator,
                if likely {
                    BlockTerminator::BranchLikely {
                        target: base + 0x10,
                        fallthrough: base + 8,
                        link,
                    }
                } else {
                    BlockTerminator::Branch {
                        target: base + 0x10,
                        fallthrough: base + 8,
                        link,
                    }
                },
                "non-trivial branch {word:#010x} must retain both edges"
            );
            assert!(cfg.blocks.iter().any(|b| b.start_va == base + 0x10));
            assert!(cfg.blocks.iter().any(|b| b.start_va == base + 8));
        }
    }

    #[test]
    fn prohibited_delay_slot_terminates_without_enqueuing_successors() {
        let base = 0x8000_0400u32;
        let jr_ra = 0x03e0_0008u32;
        let eret = 0x4200_0018u32;
        let bnel_data = 0x544f_5441u32; // bnel $v0, $t7, +0x5441 (external target)
        let bltz_zero = 0x0400_0004u32; // bltz $zero, +4
        let jr_zero = 0x0004_0808u32;   // jr $zero
        let jal_bogus = 0x0c0c_0c0cu32; // jal 0x8030_3030
        let b_fwd = 0x1000_0002u32;     // beq $zero, $zero, +2

        for (control, delay) in [
            (bnel_data, jr_ra),
            (bltz_zero, jal_bogus),
            (jr_zero, jal_bogus),
            (b_fwd, eret),
        ] {
            let bytes = asm(&[control, delay, NOP, jr_ra, NOP]);
            let cfg = build_cfg("boot", &bytes, base, &[base]);
            assert_eq!(cfg.blocks.len(), 1, "control={control:#010x} delay={delay:#010x}");
            assert_eq!(
                cfg.blocks[0].terminator,
                BlockTerminator::ProhibitedDelaySlot {
                    control_pc: base,
                    delay_pc: base + 4,
                    word: delay,
                }
            );
            assert_eq!(cfg.word_class.get(&base), Some(&WordClass::ProvenCode));
            assert!(!cfg.word_class.contains_key(&(base + 4)));
            assert!(!cfg.word_class.contains_key(&(base + 8)));
            assert!(cfg.direct_calls.is_empty());
            assert!(cfg.indirect_sites.is_empty());
            assert!(crate::closure::concrete_successors(&cfg.blocks[0]).is_empty());
        }

        // Negative control: valid ordinary instruction in bnel delay slot retains both edges.
        let addiu_t0 = 0x2508_0001u32; // addiu $t0, $t0, 1
        let bnel_valid = 0x544f_0003u32; // bnel $v0, $t7, +3 -> base + 0x10
        let bytes = asm(&[bnel_valid, addiu_t0, jr_ra, NOP, jr_ra, NOP]);
        let cfg = build_cfg("boot", &bytes, base, &[base]);
        assert_eq!(
            cfg.blocks[0].terminator,
            BlockTerminator::BranchLikely {
                target: base + 0x10,
                fallthrough: base + 8,
                link: false,
            }
        );
        assert_eq!(cfg.word_class.get(&(base + 4)), Some(&WordClass::ProvenCode));
        assert!(cfg.blocks.iter().any(|b| b.start_va == base + 8));
        assert!(cfg.blocks.iter().any(|b| b.start_va == base + 0x10));
    }

    #[test]
    fn zero_compare_branches_with_nonzero_rt_classify_as_invalid() {
        let base = 0x8000_0000u32;
        let jr_ra = 0x03e0_0008u32;

        // Valid rt == 0 encodings remain branches.
        assert_eq!(
            classify_control(0x1880_0002),
            ControlOp::Branch {
                target: 2,
                link: false,
            }
        ); // blez $a0, +2
        assert_eq!(
            classify_control(0x1c80_0002),
            ControlOp::Branch {
                target: 2,
                link: false,
            }
        ); // bgtz $a0, +2
        assert_eq!(
            classify_control(0x5880_0002),
            ControlOp::BranchLikely {
                target: 2,
                link: false,
            }
        ); // blezl $a0, +2
        assert_eq!(
            classify_control(0x5c80_0002),
            ControlOp::BranchLikely {
                target: 2,
                link: false,
            }
        ); // bgtzl $a0, +2

        // Non-zero rt encodings (including 0x1a30_2925, 0x1c1c_1c1c, 0x5c5c_5c5c)
        // must classify as Invalid and terminate CFG descent without becoming ProvenCode.
        let invalid_words = [
            0x1a30_2925u32, // blez with rt=16
            0x1881_0002u32, // blez $a0, rt=1
            0x1c81_0002u32, // bgtz $a0, rt=1
            0x1c1c_1c1cu32, // bgtz $zero, rt=28
            0x5881_0002u32, // blezl $a0, rt=1
            0x5c81_0002u32, // bgtzl $a0, rt=1
            0x5c5c_5c5cu32, // bgtzl with rt=28
        ];
        for word in invalid_words {
            assert_eq!(classify_control(word), ControlOp::Invalid { word });
            let cfg = build_cfg("boot", &asm(&[word, NOP]), base, &[base]);
            assert!(!cfg.word_class.contains_key(&base));
            assert_eq!(
                cfg.blocks[0].terminator,
                BlockTerminator::InvalidInstruction { pc: base, word }
            );
            let delay_cfg = build_cfg("boot", &asm(&[jr_ra, word]), base, &[base]);
            assert!(!delay_cfg.word_class.contains_key(&(base + 4)));
            assert_eq!(
                delay_cfg.blocks[0].terminator,
                BlockTerminator::InvalidInstruction {
                    pc: base + 4,
                    word,
                }
            );
        }
    }

    #[test]
    fn cop2_reserved_and_memory_ops_classify_as_invalid_while_valid_moves_stay_plain() {
        let base = 0x8000_0000u32;
        let jr_ra = 0x03e0_0008u32;

        // Valid COP2 latch moves with (w & 0x7ff) == 0 stay ControlOp::Plain.
        let valid_moves = [
            0x4802_1800u32, // mfc2 $v0, $3
            0x4822_1800u32, // dmfc2 $v0, $3
            0x4842_1800u32, // cfc2 $v0, $3
            0x4882_1800u32, // mtc2 $v0, $3
            0x48a2_1800u32, // dmtc2 $v0, $3
            0x48c2_1800u32, // ctc2 $v0, $3
        ];
        for word in valid_moves {
            assert_eq!(
                classify_control(word),
                ControlOp::Plain,
                "valid COP2 move {word:#010x} must stay Plain"
            );
            let cfg = build_cfg("boot", &asm(&[word, jr_ra, NOP]), base, &[base]);
            assert_eq!(cfg.word_class.get(&base), Some(&WordClass::ProvenCode));
            assert_eq!(cfg.blocks[0].terminator, BlockTerminator::Return);
        }

        // Non-zero low-bit COP2 moves, other Cop2Op encodings, and Lwc2/Ldc2/Swc2/Sdc2
        // must classify as ControlOp::Invalid and terminate CFG descent.
        let invalid_cop2 = [
            0x4843_4843u32, // cfc2-shaped data word with low bits 0x043 != 0
            0x4802_1801u32, // mfc2 with bit 0 set
            0x4822_1802u32, // dmfc2 with bit 1 set
            0x4882_1c00u32, // mtc2 with bit 10 set
            0x48a2_1804u32, // dmtc2 with bit 2 set
            0x48c2_1fffu32, // ctc2 with all low 11 bits set
            0x4900_0000u32, // Cop2Op (bc2)
            0xc888_0010u32, // lwc2
            0xd888_0010u32, // ldc2
            0xe888_0010u32, // swc2
            0xf888_0010u32, // sdc2
        ];
        for word in invalid_cop2 {
            assert_eq!(
                classify_control(word),
                ControlOp::Invalid { word },
                "word {word:#010x} must classify as Invalid"
            );
            let cfg = build_cfg("boot", &asm(&[word, NOP]), base, &[base]);
            assert!(!cfg.word_class.contains_key(&base));
            assert_eq!(
                cfg.blocks[0].terminator,
                BlockTerminator::InvalidInstruction { pc: base, word }
            );
            let delay_cfg = build_cfg("boot", &asm(&[jr_ra, word]), base, &[base]);
            assert!(!delay_cfg.word_class.contains_key(&(base + 4)));
            assert_eq!(
                delay_cfg.blocks[0].terminator,
                BlockTerminator::InvalidInstruction {
                    pc: base + 4,
                    word,
                }
            );
        }
    }
}
