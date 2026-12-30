//! Shared turn-boundary authority for dynamic execution, AOT emitters, and
//! future block-clock native tiers.
//!
//! Both dynamic blocks and fixed native turns book pipeline stalls when a turn
//! ends, so an interlock between two instructions is charged only if one turn
//! retires both. Any native tier that shares execution with the dynamic lane
//! therefore has to end its turns where `resolve_or_admit_basic_block_slow` ends
//! its blocks, and decline an entry completely whenever the dynamic block
//! contains an unsupported form or depends on uncompiled words.
//!
//! This module has no dependency on `fn64-cpu-runtime-codegen` or any code
//! emitter.

use std::collections::BTreeSet;
use std::ops::Range;

use thiserror::Error;

use crate::cpi::{self, TransferPolicy};
use crate::decoder::{decode, Instruction};
use crate::execution::{
    AotMiss, BlockExit, BlockRun, CpuFault, CpuFaultKind, ExecutionKey, GuestPc, InstructionBudget,
    UnbackedFetchRegion, MAX_DYNAMIC_BLOCK_INSTRUCTIONS,
};
use crate::primary_cache;
use crate::semantic;
use crate::span;

/// Virtual page size in bytes; dynamic blocks never cross a page boundary on a
/// straight-line instruction (only a branch delay slot may cross into the next page).
pub const PAGE_BYTES: u32 = 4096;

/// A branch and its delay slot, which retire together.
const PAIR: usize = 2;

/// Static target VA of a direct branch or jump instruction, or `None` for
/// register-indirect transfers (`jr`/`jalr`) and non-transfer instructions.
#[inline]
pub fn branch_target(instr: &Instruction, va: u32) -> Option<u32> {
    semantic::branch_target(instr, va)
}

/// Where an instruction may stand in a native turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NativeForm {
    /// On its own or in a delay slot.
    Straight,
    /// On its own only.
    OutsideDelaySlot,
    Transfer,
    /// A transfer that needs Status.CU1. The lanes differ without it.
    Cop1Transfer,
}

/// The instructions a native turn may hold. Any other leaves the whole block to
/// the dynamic lane.
///
/// Add a form only with a differential test that runs it in both lanes. The test
/// `every_native_form_runs_natively_and_matches` in `fn64-cpu-runtime` covers
/// what is listed here, and fails for a listed form that it never saw run.
pub fn native_form(instr: &Instruction, va: u32) -> Option<NativeForm> {
    use Instruction::*;
    // AOT/native emitters turn a static transfer to no device into a fault of their own.
    if branch_target(instr, va).is_some_and(|to| UnbackedFetchRegion::classify(to).is_some()) {
        return None;
    }
    Some(match instr {
        Nop | Lui { .. }
        // Memory.
        | Lb { .. } | Lbu { .. } | Lh { .. } | Lhu { .. } | Lw { .. } | Lwu { .. }
        | Lwl { .. } | Lwr { .. } | Ld { .. } | Ldl { .. } | Ldr { .. }
        | Sb { .. } | Sh { .. } | Sw { .. } | Swl { .. } | Swr { .. }
        | Sd { .. } | Sdl { .. } | Sdr { .. }
        | Lwc1 { .. } | Swc1 { .. } | Ldc1 { .. } | Sdc1 { .. }
        // Integer arithmetic.
        | Addi { .. } | Addiu { .. } | Slti { .. } | Sltiu { .. }
        | Andi { .. } | Ori { .. } | Xori { .. }
        | Add { .. } | Addu { .. } | Sub { .. } | Subu { .. }
        | And { .. } | Or { .. } | Xor { .. } | Nor { .. } | Slt { .. } | Sltu { .. }
        | Sll { .. } | Srl { .. } | Sra { .. } | Sllv { .. } | Srlv { .. } | Srav { .. }
        | Daddi { .. } | Daddiu { .. } | Dadd { .. } | Daddu { .. } | Dsub { .. } | Dsubu { .. }
        | Dsll { .. } | Dsrl { .. } | Dsra { .. } | Dsll32 { .. } | Dsrl32 { .. } | Dsra32 { .. }
        | Dsllv { .. } | Dsrlv { .. } | Dsrav { .. }
        | Mult { .. } | Multu { .. } | Div { .. } | Divu { .. }
        | Dmult { .. } | Dmultu { .. } | Ddiv { .. } | Ddivu { .. }
        | Mfhi { .. } | Mflo { .. } | Mthi { .. } | Mtlo { .. }
        // COP1.
        | Mfc1 { .. } | Mtc1 { .. } | Dmfc1 { .. } | Dmtc1 { .. } | Cfc1 { .. } | Ctc1 { .. }
        | AddS { .. } | SubS { .. } | MulS { .. } | DivS { .. }
        | AbsS { .. } | NegS { .. } | SqrtS { .. } | MovS { .. }
        | AddD { .. } | SubD { .. } | MulD { .. } | DivD { .. }
        | AbsD { .. } | NegD { .. } | SqrtD { .. } | MovD { .. }
        | CvtSW { .. } | CvtDW { .. } | CvtSD { .. } | CvtDS { .. } | CvtSL { .. } | CvtDL { .. }
        | CvtWS { .. } | CvtWD { .. } | CvtLS { .. } | CvtLD { .. }
        | TruncWS { .. } | TruncWD { .. } | TruncLS { .. } | TruncLD { .. }
        | RoundWS { .. } | RoundWD { .. } | RoundLS { .. } | RoundLD { .. }
        | CeilWS { .. } | CeilWD { .. } | CeilLS { .. } | CeilLD { .. }
        | FloorWS { .. } | FloorWD { .. } | FloorLS { .. } | FloorLD { .. }
        | CEqS { .. } | CLtS { .. } | CLeS { .. } | CCondS { .. }
        | CEqD { .. } | CLtD { .. } | CLeD { .. } | CCondD { .. } => NativeForm::Straight,

        Mfc0 { .. } | Dmfc0 { .. } | Mtc0 { .. } | Dmtc0 { .. } | Cache { .. } => {
            NativeForm::OutsideDelaySlot
        }

        Beq { .. } | Bne { .. } | Blez { .. } | Bgtz { .. } | Bltz { .. } | Bgez { .. }
        | Bltzal { .. } | Bgezal { .. } | Bltzall { .. } | Bgezall { .. }
        | Beql { .. } | Bnel { .. } | Blezl { .. } | Bgtzl { .. } | Bltzl { .. } | Bgezl { .. }
        | J { .. } | Jal { .. } | Jr { .. } | Jalr { .. } => NativeForm::Transfer,

        Bc1t { .. } | Bc1f { .. } | Bc1tl { .. } | Bc1fl { .. } => NativeForm::Cop1Transfer,

        _ => return None,
    })
}

/// Guest CPU clock model observed or targeted by a turn planner or executor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnClockModel {
    /// Block-granularity stall and fetch accounting (`TimingRevision::Block`).
    Block,
    /// Per-instruction issue timing with a transfer predecessor policy (`TimingRevision::Issue`).
    Issue(TransferPolicy),
}

impl TurnClockModel {
    #[inline]
    pub const fn from_transfer_policy(policy: Option<TransferPolicy>) -> Self {
        match policy {
            None => Self::Block,
            Some(policy) => Self::Issue(policy),
        }
    }

    #[inline]
    pub const fn transfer_policy(self) -> Option<TransferPolicy> {
        match self {
            Self::Block => None,
            Self::Issue(policy) => Some(policy),
        }
    }

    #[inline]
    pub fn current() -> Self {
        Self::from_transfer_policy(cpi::transfer_policy())
    }

    #[inline]
    pub const fn is_block(self) -> bool {
        matches!(self, Self::Block)
    }
}

/// Guest primary cache model observed or targeted by a turn planner or executor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TurnCacheModel {
    /// RDRAM holds coherent bytes; only I/D cache tags and stall timings are tracked.
    Coherent,
    /// Separate primary cache byte arrays; every word must step through `primary_cache`.
    Exact,
}

impl TurnCacheModel {
    #[inline]
    pub fn current() -> Self {
        if primary_cache::exact() {
            Self::Exact
        } else {
            Self::Coherent
        }
    }

    #[inline]
    pub const fn is_coherent(self) -> bool {
        matches!(self, Self::Coherent)
    }
}

/// Combined clock and primary-cache configuration for turn eligibility checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnExecutionModel {
    pub clock: TurnClockModel,
    pub cache: TurnCacheModel,
}

impl TurnExecutionModel {
    pub const BLOCK_COHERENT: Self = Self {
        clock: TurnClockModel::Block,
        cache: TurnCacheModel::Coherent,
    };

    #[inline]
    pub const fn new(clock: TurnClockModel, cache: TurnCacheModel) -> Self {
        Self { clock, cache }
    }

    #[inline]
    pub fn current() -> Self {
        Self {
            clock: TurnClockModel::current(),
            cache: TurnCacheModel::current(),
        }
    }
}

/// Which clock/cache combinations a turn backend accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnModelSupport {
    /// Accepts only the Block clock with coherent caches (C fixed turns and Block-clock JIT).
    BlockCoherentOnly,
    /// Accepts one exact clock model with coherent caches (e.g. clock-parameterized Rust AOT).
    ExactClockCoherent(TurnClockModel),
}

/// Why a clock/cache combination cannot execute planned fixed turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum TurnModelError {
    #[error("exact primary caches require stepped execution and cannot run planned turns")]
    ExactCacheUnsupported,
    #[error("planned turns require {required:?} clock, found {actual:?}")]
    ClockMismatch {
        required: TurnClockModel,
        actual: TurnClockModel,
    },
    #[error("clock/cache combination ({clock:?}, {cache:?}) is incompatible")]
    IncompatibleClockAndCache {
        clock: TurnClockModel,
        cache: TurnCacheModel,
    },
    #[error("block-clock planned turns cannot run while an issue-clock span window is active")]
    SpanWindowActive,
}

impl TurnModelSupport {
    /// Check whether `model` is eligible for this backend.
    pub const fn check(self, model: TurnExecutionModel) -> Result<(), TurnModelError> {
        match (model.clock, model.cache) {
            (TurnClockModel::Block, TurnCacheModel::Exact) => {
                return Err(TurnModelError::IncompatibleClockAndCache {
                    clock: model.clock,
                    cache: model.cache,
                });
            }
            (TurnClockModel::Issue(_), TurnCacheModel::Exact) => {
                return Err(TurnModelError::ExactCacheUnsupported);
            }
            (_, TurnCacheModel::Coherent) => {}
        }

        let required = match self {
            Self::BlockCoherentOnly => TurnClockModel::Block,
            Self::ExactClockCoherent(clock) => clock,
        };

        if clocks_equal(model.clock, required) {
            Ok(())
        } else {
            Err(TurnModelError::ClockMismatch {
                required,
                actual: model.clock,
            })
        }
    }

    /// Check the active thread-local clock, primary-cache, and span state.
    pub fn check_current(self) -> Result<(), TurnModelError> {
        self.check(TurnExecutionModel::current())?;
        if matches!(self, Self::BlockCoherentOnly) && span::room().is_some() {
            return Err(TurnModelError::SpanWindowActive);
        }
        Ok(())
    }
}

const fn clocks_equal(a: TurnClockModel, b: TurnClockModel) -> bool {
    match (a, b) {
        (TurnClockModel::Block, TurnClockModel::Block) => true,
        (TurnClockModel::Issue(TransferPolicy::Carry), TurnClockModel::Issue(TransferPolicy::Carry))
        | (
            TurnClockModel::Issue(TransferPolicy::Clear),
            TurnClockModel::Issue(TransferPolicy::Clear),
        ) => true,
        _ => false,
    }
}

/// Contiguous code to plan with dynamic turn ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TurnBlock<'a> {
    pub start_va: u32,
    pub words: &'a [u32],
    /// The word behind the block, for a control transfer in the last word.
    /// Give it only when the runtime can leave the bank after it changes.
    pub next_word: Option<u32>,
    /// Whether the dynamic lane ends a block before the word behind this one
    /// because proven code starts there.
    pub code_follows: bool,
}

/// The planned fixed-length turn entered at one word of a [`TurnBlock`] or shard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PlannedTurn {
    /// How many words it retires (including a trailing delay slot). Zero refuses the entry.
    pub words: u8,
    /// Refuse the entry while Status.CU1 is clear.
    pub needs_cop1: bool,
    /// Refuse the entry unless the word behind the turn is the planned one.
    pub checks_next: bool,
}

impl PlannedTurn {
    pub const fn decline() -> Self {
        Self {
            words: 0,
            needs_cop1: false,
            checks_next: false,
        }
    }

    #[inline]
    pub const fn is_native(self) -> bool {
        self.words != 0
    }

    /// Total words verified on entry, including any trailing `checks_next` word.
    #[inline]
    pub const fn checked_words(self) -> usize {
        self.words as usize + self.checks_next as usize
    }
}

/// How many words the turn entered at each word of a [`TurnBlock`] retires.
/// Zero leaves that entry to the dynamic lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnLayout {
    turns: Vec<u8>,
    /// Turns that only stand in for the dynamic block while Status.CU1 is set.
    needs_cop1: Vec<bool>,
    /// Turns that end before a branch for which the dynamic block has no room.
    /// They check that word too: any other would belong to the block.
    checks_next: Vec<bool>,
    /// Words another word of the block branches to.
    targets: BTreeSet<usize>,
    delay_slots: Vec<bool>,
}

/// The block that the dynamic lane forms at one entry.
#[derive(Clone, Copy, Debug, Default)]
struct DynamicBlock {
    len: usize,
    needs_cop1: bool,
    checks_next: bool,
}

impl DynamicBlock {
    fn into_planned(self) -> PlannedTurn {
        PlannedTurn {
            words: self.len as u8,
            needs_cop1: self.needs_cop1,
            checks_next: self.checks_next,
        }
    }
}

impl TurnBlock<'_> {
    /// Plan turns for every entry using the full [`native_form`] allowlist.
    pub fn layout(&self) -> TurnLayout {
        self.layout_for_subset(|_, _, _| true)
    }

    /// Plan turns after verifying that `model` satisfies `support`.
    pub fn layout_for_model(
        &self,
        support: TurnModelSupport,
        model: TurnExecutionModel,
    ) -> Result<TurnLayout, TurnModelError> {
        support.check(model)?;
        Ok(self.layout())
    }

    /// Plan turns for a backend whose supported instructions are a subset of
    /// [`native_form`].
    ///
    /// Dynamic block boundaries are determined identically to [`Self::layout`].
    /// If `allow` rejects any instruction in a dynamic block (including its
    /// delay slot), that entire entry is declined (`words == 0`) rather than
    /// shortened into a prefix that would change a turn boundary.
    pub fn layout_for_subset(
        &self,
        mut allow: impl FnMut(&Instruction, u32, NativeForm) -> bool,
    ) -> TurnLayout {
        let instrs: Vec<_> = self.words.iter().copied().map(decode).collect();
        let index_of = |va: u32| {
            let offset = va.checked_sub(self.start_va)?;
            (offset % 4 == 0)
                .then_some(offset as usize / 4)
                .filter(|&index| index < instrs.len())
        };
        let blocks: Vec<_> = (0..instrs.len())
            .map(|entry| {
                self.dynamic_block_with(entry, instrs.len(), |idx| instrs.get(idx).copied(), &mut allow)
                    .unwrap_or_default()
            })
            .collect();
        TurnLayout {
            turns: blocks.iter().map(|block| block.len as u8).collect(),
            needs_cop1: blocks.iter().map(|block| block.needs_cop1).collect(),
            checks_next: blocks.iter().map(|block| block.checks_next).collect(),
            targets: instrs
                .iter()
                .enumerate()
                .filter_map(|(index, instr)| {
                    let va = self.start_va.wrapping_add((index as u32).wrapping_mul(4));
                    index_of(branch_target(instr, va)?)
                })
                .collect(),
            delay_slots: (0..instrs.len())
                .map(|index| index > 0 && instrs[index - 1].has_delay_slot())
                .collect(),
        }
    }

    /// Plan turns for a backend subset after verifying that `model` satisfies `support`.
    pub fn layout_for_subset_and_model(
        &self,
        support: TurnModelSupport,
        model: TurnExecutionModel,
        allow: impl FnMut(&Instruction, u32, NativeForm) -> bool,
    ) -> Result<TurnLayout, TurnModelError> {
        support.check(model)?;
        Ok(self.layout_for_subset(allow))
    }

    /// Plan a single entry without allocating a full [`TurnLayout`].
    /// Returns `None` only when `entry >= self.words.len()`.
    pub fn plan_entry(&self, entry: usize) -> Option<PlannedTurn> {
        self.plan_entry_for_subset(entry, |_, _, _| true)
    }

    /// Plan a single entry for a backend subset without allocating a full [`TurnLayout`].
    /// Returns `None` only when `entry >= self.words.len()`.
    pub fn plan_entry_for_subset(
        &self,
        entry: usize,
        mut allow: impl FnMut(&Instruction, u32, NativeForm) -> bool,
    ) -> Option<PlannedTurn> {
        if entry >= self.words.len() {
            return None;
        }
        Some(
            self.dynamic_block_with(
                entry,
                self.words.len(),
                |idx| self.words.get(idx).copied().map(decode),
                &mut allow,
            )
            .unwrap_or_default()
            .into_planned(),
        )
    }

    /// Plan a single entry after verifying that `model` satisfies `support`.
    pub fn plan_entry_for_model(
        &self,
        entry: usize,
        support: TurnModelSupport,
        model: TurnExecutionModel,
    ) -> Result<Option<PlannedTurn>, TurnModelError> {
        support.check(model)?;
        Ok(self.plan_entry(entry))
    }

    /// The block that `resolve_or_admit_basic_block_slow` forms at `entry`.
    /// `None` leaves it to the dynamic lane.
    fn dynamic_block_with(
        &self,
        entry: usize,
        total_words: usize,
        mut instr_at: impl FnMut(usize) -> Option<Instruction>,
        allow: &mut impl FnMut(&Instruction, u32, NativeForm) -> bool,
    ) -> Option<DynamicBlock> {
        let next = self.next_word.map(decode);
        let straight = |len| DynamicBlock {
            len,
            ..DynamicBlock::default()
        };
        let mut len = 0;
        loop {
            let at = entry + len;
            let va = self.start_va.wrapping_add((at as u32).wrapping_mul(4));
            if len > 0
                && (va.is_multiple_of(PAGE_BYTES) || (at == total_words && self.code_follows))
            {
                return Some(straight(len));
            }
            let instr = instr_at(at)?;
            if instr.has_delay_slot() && len + PAIR > MAX_DYNAMIC_BLOCK_INSTRUCTIONS {
                return Some(DynamicBlock {
                    checks_next: true,
                    ..straight(len)
                });
            }
            let form = native_form(&instr, va)?;
            if !allow(&instr, va, form) {
                return None;
            }
            if instr.has_delay_slot() {
                let delay = instr_at(at + 1).or(next)?;
                let delay_va = va.wrapping_add(4);
                let delay_form = native_form(&delay, delay_va)?;
                return (delay_form == NativeForm::Straight
                    && allow(&delay, delay_va, delay_form))
                .then_some(DynamicBlock {
                    needs_cop1: form == NativeForm::Cop1Transfer,
                    ..straight(len + PAIR)
                });
            }
            len += 1;
            if instr.terminates_dynamic_basic_block() || len == MAX_DYNAMIC_BLOCK_INSTRUCTIONS {
                return Some(straight(len));
            }
        }
    }
}

impl TurnLayout {
    pub fn turns(&self) -> &[u8] {
        &self.turns
    }

    pub fn needs_cop1(&self) -> &[bool] {
        &self.needs_cop1
    }

    pub fn checks_next(&self) -> &[bool] {
        &self.checks_next
    }

    pub fn delay_slots(&self) -> &[bool] {
        &self.delay_slots
    }

    pub fn targets(&self) -> &BTreeSet<usize> {
        &self.targets
    }

    pub fn len(&self) -> usize {
        self.turns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }

    pub fn entry(&self, index: usize) -> Option<PlannedTurn> {
        Some(PlannedTurn {
            words: *self.turns.get(index)?,
            needs_cop1: self.needs_cop1[index],
            checks_next: self.checks_next[index],
        })
    }

    pub fn end(&self, entry: usize) -> usize {
        entry + usize::from(self.turns[entry])
    }

    /// The end of the words that the turn checks when it is entered.
    pub fn checked_end(&self, entry: usize) -> usize {
        self.end(entry) + usize::from(self.checks_next[entry])
    }

    /// Words up to the last one that a turn runs or checks.
    pub fn covered_words(&self) -> usize {
        (0..self.turns.len())
            .filter(|&entry| self.turns[entry] != 0)
            .map(|entry| self.checked_end(entry))
            .max()
            .unwrap_or(0)
            .min(self.turns.len())
    }

    /// Words that some turn runs in the shards that [`Self::shards`] cuts for
    /// `target_words`. The others are staged, but only the dynamic lane runs them.
    pub fn native_words(&self, target_words: usize) -> usize {
        let native_in = |shard: Range<usize>| {
            let mut end = shard.start;
            let turns = self.turns_within(&shard);
            shard
                .clone()
                .zip(turns)
                .filter(|&(word, turn)| {
                    if turn.words != 0 {
                        end = end.max(word + usize::from(turn.words));
                    }
                    word < end
                })
                .count()
        };
        self.shards(target_words).into_iter().map(native_in).sum()
    }

    /// Cut into shards of at least `target_words`, where no turn crosses. The
    /// exception is a turn entered at a delay slot nothing here branches to:
    /// that entry goes to the dynamic lane instead.
    pub fn shards(&self, target_words: usize) -> Vec<Range<usize>> {
        let len = self.turns.len();
        let mut shards = Vec::new();
        let mut start = 0;
        for end in 1..=len {
            if end == len || (end - start >= target_words && self.cuts_cleanly(end)) {
                shards.push(start..end);
                start = end;
            }
        }
        shards
    }

    pub fn cuts_cleanly(&self, cut: usize) -> bool {
        (cut.saturating_sub(MAX_DYNAMIC_BLOCK_INSTRUCTIONS)..cut)
            .filter(|&entry| self.checked_end(entry) > cut)
            .all(|entry| self.delay_slots[entry] && !self.targets.contains(&entry))
    }

    /// The turns of one shard, without those that leave it.
    pub fn turns_within(&self, shard: &Range<usize>) -> Vec<PlannedTurn> {
        shard
            .clone()
            .map(|entry| {
                let cut = self.checked_end(entry) > shard.end && shard.end < self.turns.len();
                PlannedTurn {
                    words: if cut { 0 } else { self.turns[entry] },
                    needs_cop1: self.needs_cop1[entry],
                    checks_next: !cut && self.checks_next[entry],
                }
            })
            .collect()
    }
}

/// Architectural delay-slot context carried by a checked turn exit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TurnDelayContext {
    /// Straight-line instruction boundary (not inside a branch delay slot).
    #[default]
    None,
    /// Exited while evaluating or retiring the delay slot of the branch at `branch_pc`.
    InDelaySlot {
        branch_pc: GuestPc,
        taken: bool,
        likely: bool,
    },
}

/// Exact reason a planned turn refused entry, completed, or side-exited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckedExitReason {
    /// Entry was declined (`PlannedTurn::words == 0`) with zero state changes.
    DeclinedEntry,
    /// `PlannedTurn::needs_cop1` was set while `Status.CU1 == 0`.
    Cop1Unusable,
    /// Direct-mapped native entry was attempted outside kernel mode.
    NonKernelMode,
    /// Active clock or primary-cache model is incompatible with this backend.
    UnsupportedModel(TurnModelError),
    /// Live memory words for the turn (or its `checks_next` word) changed before execution.
    ImageChanged { miss: AotMiss },
    /// A word covered by the turn (or `checks_next`) lies outside backed RDRAM.
    UnbackedWord,
    /// Exact instruction budget boundary stopped the turn cleanly.
    BudgetExhausted { next_pc: GuestPc },
    /// Straight-line turn completed or paused at a clean checkpoint.
    Checkpoint { next_pc: GuestPc },
    /// Host observation, executable-write, or interrupt boundary forced an exit.
    HostBoundary { next_pc: GuestPc },
    /// Branch or jump transferred control to `target_pc`.
    Transfer { target_pc: GuestPc },
    /// Call instruction transferred control to `target_pc` with link `resume_pc`.
    Call {
        target_pc: GuestPc,
        resume_pc: GuestPc,
    },
    /// Self-branch idle spin yielded at `at_pc`.
    Yield { at_pc: GuestPc },
    /// Control transferred to a 64-bit `WidePc` stored in `ctx.wide_pc`.
    WideTransfer,
    /// Guest thread returned through its configured sentinel.
    ThreadReturn,
    /// Side exit from compiled fast code to the checked semantic runner at `resume_pc`,
    /// after committing `completed_prefix` instructions so committed stores never replay.
    CheckedStepFallback { resume_pc: GuestPc },
    /// Architectural fault raised at a precise PC and delay context.
    Fault(CpuFault),
}

impl CheckedExitReason {
    #[inline]
    pub const fn is_refusal(&self) -> bool {
        matches!(
            self,
            Self::DeclinedEntry
                | Self::Cop1Unusable
                | Self::NonKernelMode
                | Self::UnsupportedModel(_)
                | Self::ImageChanged { .. }
                | Self::UnbackedWord
        )
    }
}

/// Structural invariant violation in a [`CheckedTurnExit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum CheckedExitInvariantError {
    #[error("refusal exit must carry zero retired instructions, prefix, writes, and stalls")]
    RefusalHasSideEffects,
    #[error("refusal exit cannot carry a delay-slot context")]
    DelayContextOnRefusal,
    #[error("declined entry must have planned_words == 0, found {planned_words}")]
    DeclinedEntryHasNonZeroPlan { planned_words: u8 },
    #[error("expected a pre-execution refusal reason")]
    NotARefusalReason,
    #[error("completed prefix ({completed_prefix}) exceeds planned turn length ({planned_words})")]
    PrefixExceedsPlan {
        completed_prefix: u8,
        planned_words: u8,
    },
    #[error("retired instructions ({retired}) exceed planned turn length ({planned_words})")]
    RetiredExceedsPlan { retired: u32, planned_words: u8 },
    #[error(
        "side exit with {visible_writes} committed write(s) must advance past {entry_pc} (got {resume_pc})"
    )]
    CommittedWritesWouldReplay {
        entry_pc: GuestPc,
        resume_pc: GuestPc,
        visible_writes: u32,
    },
}

/// Typed, checked exit descriptor shared by AOT fixed turns, live dynamic
/// turn observers, and future in-process JIT side exits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckedTurnExit {
    pub entry: ExecutionKey,
    pub delay: TurnDelayContext,
    pub planned_words: u8,
    pub completed_prefix: u8,
    pub retired: u32,
    pub static_stalls: u32,
    pub fetch_stalls: u32,
    pub visible_writes: u32,
    pub reason: CheckedExitReason,
}

impl CheckedTurnExit {
    /// Construct a zero-side-effect pre-execution refusal descriptor.
    pub fn refusal(
        entry: ExecutionKey,
        planned_words: u8,
        reason: CheckedExitReason,
    ) -> Result<Self, CheckedExitInvariantError> {
        if !reason.is_refusal() {
            return Err(CheckedExitInvariantError::NotARefusalReason);
        }
        let exit = Self {
            entry,
            delay: TurnDelayContext::None,
            planned_words,
            completed_prefix: 0,
            retired: 0,
            static_stalls: 0,
            fetch_stalls: 0,
            visible_writes: 0,
            reason,
        };
        exit.validate()?;
        Ok(exit)
    }

    /// Classify a [`BlockRun`] returned by a single planned turn into a [`CheckedTurnExit`].
    #[allow(clippy::too_many_arguments)]
    pub fn from_block_run(
        entry: ExecutionKey,
        planned_words: u8,
        budget: InstructionBudget,
        run: BlockRun,
        delay: TurnDelayContext,
        static_stalls: u32,
        fetch_stalls: u32,
        visible_writes: u32,
    ) -> Self {
        let spent = run.instructions >= budget.get();
        let reason = match run.exit {
            BlockExit::ImageChanged { miss, .. } if run.instructions == 0 => {
                CheckedExitReason::ImageChanged { miss }
            }
            BlockExit::Fault(CpuFault {
                kind: CpuFaultKind::MissingAotEntry,
                ..
            }) if run.instructions == 0 => {
                if planned_words == 0 {
                    CheckedExitReason::DeclinedEntry
                } else {
                    CheckedExitReason::UnbackedWord
                }
            }
            BlockExit::Transfer(key) if spent => {
                CheckedExitReason::BudgetExhausted { next_pc: key.pc }
            }
            BlockExit::ResolveTransfer { target_pc, .. } if spent => {
                CheckedExitReason::BudgetExhausted { next_pc: target_pc }
            }
            BlockExit::Transfer(key) => CheckedExitReason::Transfer { target_pc: key.pc },
            BlockExit::ResolveTransfer { target_pc, .. } => {
                CheckedExitReason::Transfer { target_pc }
            }
            BlockExit::ResolveCall {
                target_pc, resume, ..
            } => CheckedExitReason::Call {
                target_pc,
                resume_pc: resume.pc,
            },
            BlockExit::HostCall { vram, resume } => CheckedExitReason::Call {
                target_pc: vram,
                resume_pc: resume.pc,
            },
            BlockExit::Checkpoint(key) if spent || run.instructions == 0 => {
                CheckedExitReason::BudgetExhausted { next_pc: key.pc }
            }
            BlockExit::Checkpoint(key) => CheckedExitReason::Checkpoint { next_pc: key.pc },
            BlockExit::Yield(key) => CheckedExitReason::Yield { at_pc: key.pc },
            BlockExit::ExecutableWrite { resume, .. }
            | BlockExit::ExecutableWriteResolveCall { resume, .. } => {
                CheckedExitReason::HostBoundary { next_pc: resume.pc }
            }
            BlockExit::ExecutableWriteFault(fault) | BlockExit::Fault(fault) => {
                CheckedExitReason::Fault(fault)
            }
            BlockExit::ImageChanged { at, .. } => {
                CheckedExitReason::HostBoundary { next_pc: at.pc }
            }
            BlockExit::WideTransfer { .. } => CheckedExitReason::WideTransfer,
            BlockExit::ThreadReturn => CheckedExitReason::ThreadReturn,
        };
        let completed_prefix = if reason.is_refusal() {
            0
        } else if matches!(reason, CheckedExitReason::Fault(_)) {
            u8::try_from(run.instructions.saturating_sub(1)).unwrap_or(u8::MAX)
        } else {
            u8::try_from(run.instructions).unwrap_or(u8::MAX)
        };
        Self {
            entry,
            delay: if reason.is_refusal() {
                TurnDelayContext::None
            } else {
                delay
            },
            planned_words,
            completed_prefix,
            retired: run.instructions,
            static_stalls,
            fetch_stalls,
            visible_writes,
            reason,
        }
    }

    #[inline]
    pub const fn is_refusal(&self) -> bool {
        self.reason.is_refusal()
    }

    #[inline]
    pub const fn total_stalls(&self) -> u32 {
        self.static_stalls.saturating_add(self.fetch_stalls)
    }

    /// Enforce structural invariants on prefix, retirement, delay context, and
    /// store non-replay.
    pub fn validate(&self) -> Result<(), CheckedExitInvariantError> {
        if self.reason.is_refusal() {
            if self.completed_prefix != 0
                || self.retired != 0
                || self.static_stalls != 0
                || self.fetch_stalls != 0
                || self.visible_writes != 0
            {
                return Err(CheckedExitInvariantError::RefusalHasSideEffects);
            }
            if self.delay != TurnDelayContext::None {
                return Err(CheckedExitInvariantError::DelayContextOnRefusal);
            }
            if matches!(self.reason, CheckedExitReason::DeclinedEntry) && self.planned_words != 0 {
                return Err(CheckedExitInvariantError::DeclinedEntryHasNonZeroPlan {
                    planned_words: self.planned_words,
                });
            }
            return Ok(());
        }

        if self.planned_words != 0 {
            if self.completed_prefix > self.planned_words {
                return Err(CheckedExitInvariantError::PrefixExceedsPlan {
                    completed_prefix: self.completed_prefix,
                    planned_words: self.planned_words,
                });
            }
            if self.retired > u32::from(self.planned_words) {
                return Err(CheckedExitInvariantError::RetiredExceedsPlan {
                    retired: self.retired,
                    planned_words: self.planned_words,
                });
            }
        }

        if let CheckedExitReason::CheckedStepFallback { resume_pc } = self.reason {
            if self.visible_writes > 0
                && (self.completed_prefix == 0 || resume_pc == self.entry.pc)
            {
                return Err(CheckedExitInvariantError::CommittedWritesWouldReplay {
                    entry_pc: self.entry.pc,
                    resume_pc,
                    visible_writes: self.visible_writes,
                });
            }
        }

        Ok(())
    }

    /// Convert a pre-execution refusal descriptor into the exact zero-retired
    /// [`BlockRun`] contract expected by the native/dynamic dispatcher.
    pub fn into_refusal_block_run(&self) -> Option<BlockRun> {
        match self.reason {
            CheckedExitReason::ImageChanged { miss } => Some(BlockRun::new(
                BlockExit::ImageChanged {
                    at: self.entry,
                    miss,
                },
                0,
            )),
            CheckedExitReason::DeclinedEntry
            | CheckedExitReason::Cop1Unusable
            | CheckedExitReason::NonKernelMode
            | CheckedExitReason::UnsupportedModel(_)
            | CheckedExitReason::UnbackedWord => Some(BlockRun::new(
                BlockExit::Fault(CpuFault {
                    at: self.entry,
                    kind: CpuFaultKind::MissingAotEntry,
                }),
                0,
            )),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BankId;

    const START: u32 = 0x8010_0100;
    const ADDIU: u32 = 0x2402_0001;
    const JR_RA: u32 = 0x03e0_0008;
    const MTC0_COMPARE: u32 = 0x4080_5800;
    /// `beq zero, zero` to the word three before it.
    const BACK_THREE: u32 = 0x1000_fffc;

    fn layout(words: &[u32]) -> TurnLayout {
        TurnBlock {
            start_va: START,
            words,
            next_word: None,
            code_follows: false,
        }
        .layout()
    }

    #[test]
    fn a_turn_that_would_leave_the_block_stays_dynamic() {
        assert_eq!(layout(&[ADDIU, JR_RA, 0]).turns(), [3, 2, 0]);
        assert_eq!(layout(&[ADDIU, JR_RA, 0]).covered_words(), 3);
        assert_eq!(layout(&[ADDIU, JR_RA, 0]).native_words(128), 3);
        assert_eq!(layout(&[JR_RA, 0, ADDIU, ADDIU]).turns(), [2, 0, 0, 0]);
        assert_eq!(layout(&[JR_RA, 0, ADDIU, ADDIU]).covered_words(), 2);
        assert_eq!(
            layout(&[ADDIU, MTC0_COMPARE, ADDIU, JR_RA]).turns(),
            [2, 1, 0, 0]
        );
        assert_eq!(layout(&[ADDIU, ADDIU, JR_RA]).covered_words(), 0);
        assert_eq!(layout(&[ADDIU, JR_RA, JR_RA, 0]).turns(), [0, 0, 2, 0]);
        assert_eq!(layout(&[ADDIU, JR_RA, JR_RA, 0]).covered_words(), 4);
        assert_eq!(layout(&[ADDIU, JR_RA, JR_RA, 0]).native_words(128), 2);
        assert!(layout(&[]).turns().is_empty());
    }

    #[test]
    fn a_word_whose_only_turn_is_cut_off_is_not_native() {
        let mut words = [JR_RA, 0].repeat(63);
        words.extend([JR_RA, JR_RA, 0, JR_RA, 0]);
        let layout = layout(&words);
        assert_eq!(layout.shards(128), [0..128, 128..131]);
        assert_eq!(layout.turns()[126..], [0, 2, 3, 2, 0]);
        assert_eq!(layout.native_words(128), 129);
        assert_eq!(layout.native_words(131), 130);
    }

    #[test]
    fn what_follows_the_block_can_end_a_turn_or_complete_a_pair() {
        let words = &[ADDIU, ADDIU, JR_RA];
        let block = TurnBlock {
            start_va: START,
            words,
            next_word: Some(0),
            code_follows: false,
        };
        assert_eq!(block.layout().turns(), [4, 3, 2]);
        assert_eq!(block.layout().covered_words(), 3);
        let words = &[ADDIU, ADDIU];
        let block = TurnBlock {
            words,
            next_word: None,
            code_follows: true,
            ..block
        };
        assert_eq!(block.layout().turns(), [2, 1]);
        let block = TurnBlock {
            next_word: Some(ADDIU),
            code_follows: false,
            ..block
        };
        assert_eq!(block.layout().turns(), [0, 0]);
    }

    #[test]
    fn turns_end_at_pages_and_at_the_dynamic_block_limit() {
        let mut words = vec![ADDIU; 70];
        words.extend([JR_RA, 0]);
        let block = TurnBlock {
            start_va: 0x8010_0000,
            words: &words,
            next_word: None,
            code_follows: false,
        };
        let layout = block.layout();
        let turns = layout.turns();
        assert_eq!((turns[0], turns[6], turns[7], turns[8]), (64, 64, 63, 64));
        assert_eq!((turns[9], turns[70], turns[71]), (63, 2, 0));
        let checked: Vec<_> = (0..72)
            .filter(|&at| layout.checks_next()[at])
            .collect();
        assert_eq!(checked, [7]);
        let block = TurnBlock {
            start_va: 0x8010_1000 - 160,
            ..block
        };
        let layout = block.layout();
        let turns = layout.turns();
        assert_eq!((turns[0], turns[39], turns[40]), (40, 1, 32));
    }

    #[test]
    fn a_long_run_needs_its_64th_word() {
        const SYNC: u32 = 0x0000_000f;
        const J_NOWHERE: u32 = 0x0820_0000;
        let first = |behind: &[u32]| {
            let layout = layout(&[&[ADDIU; 63], behind].concat());
            (layout.turns()[0], layout.checks_next()[0])
        };
        assert_eq!(first(&[ADDIU]), (64, false));
        assert_eq!(first(&[MTC0_COMPARE]), (64, false));
        assert_eq!(first(&[JR_RA]), (63, true));
        assert_eq!(first(&[JR_RA, SYNC]), (63, true));
        assert_eq!(first(&[J_NOWHERE]), (63, true));
        assert_eq!(first(&[SYNC]), (0, false));
        assert_eq!(first(&[]), (0, false));

        let words = [ADDIU; 63];
        let block = TurnBlock {
            start_va: START,
            words: &words,
            next_word: Some(JR_RA),
            code_follows: false,
        };
        assert_eq!(block.layout().turns()[0], 0, "the word is not compiled");
        let block = TurnBlock {
            code_follows: true,
            ..block
        };
        let layout = block.layout();
        assert_eq!((layout.turns()[0], layout.checks_next()[0]), (63, false));
        let words = [&words[..], &[JR_RA, 0]].concat();
        let block = TurnBlock {
            start_va: 0x8010_1000 - 4 * 63,
            words: &words,
            ..block
        };
        let layout = block.layout();
        assert_eq!((layout.turns()[0], layout.checks_next()[0]), (63, false));
    }

    #[test]
    fn a_checked_word_stays_with_its_turn() {
        const SYNC: u32 = 0x0000_000f;
        let mut words = vec![ADDIU; 63];
        words.extend([JR_RA, SYNC, JR_RA, 0]);
        let block = TurnBlock {
            start_va: START,
            words: &words,
            next_word: None,
            code_follows: false,
        };
        let layout = block.layout();
        assert_eq!(layout.turns()[..3], [63, 0, 0]);
        assert_eq!(layout.shards(63), [0..64, 64..67]);
        assert_eq!(layout.native_words(63), 65);
        assert_eq!(layout.turns_within(&(0..64))[0].words, 63);
        assert!(layout.turns_within(&(0..64))[0].checks_next);
        assert_eq!(layout.turns_within(&(0..63))[0].words, 0);
        let kept = &words[..65];
        assert_eq!(self::layout(kept).covered_words(), 64);
        assert_eq!(self::layout(&kept[..64]).turns()[0], 63);
    }

    #[test]
    fn a_block_with_any_other_form_stays_dynamic() {
        const SYNC: u32 = 0x0000_000f;
        const MFC0_COUNT: u32 = 0x4008_4800;
        const J_NOWHERE: u32 = 0x0820_0000;
        const BC1T: u32 = 0x4501_0001;
        assert_eq!(layout(&[ADDIU, SYNC, JR_RA, 0]).turns(), [0, 0, 2, 0]);
        assert_eq!(layout(&[MFC0_COUNT, JR_RA, 0]).turns(), [3, 2, 0]);
        assert_eq!(layout(&[ADDIU, JR_RA, MFC0_COUNT]).turns(), [0, 0, 0]);
        assert_eq!(layout(&[ADDIU, J_NOWHERE, 0]).turns(), [0, 0, 0]);
        let branch = layout(&[ADDIU, BC1T, 0, JR_RA, 0]);
        assert_eq!(branch.turns(), [3, 2, 3, 2, 0]);
        assert_eq!(branch.needs_cop1(), [true, true, false, false, false]);
    }

    #[test]
    fn shards_cut_only_where_no_turn_crosses() {
        let mut words = vec![ADDIU; 300];
        words[149] = JR_RA;
        words[298] = JR_RA;
        let start = |shards: Vec<Range<usize>>| shards.iter().map(|s| s.start).collect::<Vec<_>>();
        let block = TurnBlock {
            start_va: 0x8010_0000,
            words: &words,
            next_word: None,
            code_follows: false,
        };
        assert_eq!(start(block.layout().shards(128)), [0, 151]);
        let layout = block.layout();
        let turns = layout.turns_within(&(0..151));
        assert_eq!((layout.turns()[150], turns[150].words), (64, 0));
        assert_eq!(turns[149].words, 2);

        words[153] = BACK_THREE;
        let block = TurnBlock {
            start_va: 0x8010_0000,
            words: &words,
            next_word: None,
            code_follows: false,
        };
        assert_eq!(start(block.layout().shards(128)), [0, 155]);
        assert_eq!(block.layout().turns_within(&(0..155))[150].words, 5);
    }

    #[test]
    fn subset_planning_declines_whole_block_instead_of_shortening_prefix() {
        const ADD_S: u32 = 0x4602_0800; // add.s f0, f1, f2
        let words = [ADDIU, ADDIU, ADD_S, ADDIU, JR_RA, 0];
        let block = TurnBlock {
            start_va: START,
            words: &words,
            next_word: None,
            code_follows: false,
        };
        let full = block.layout();
        assert_eq!(full.turns(), [6, 5, 4, 3, 2, 0]);

        let int_only =
            block.layout_for_subset(|instr, _, _| !matches!(instr, Instruction::AddS { .. }));
        // Entries 0..=2 include ADD_S in their dynamic block, so all three must
        // decline completely rather than emitting a shortened prefix.
        assert_eq!(int_only.turns(), [0, 0, 0, 3, 2, 0]);
        for i in 0..words.len() {
            assert_eq!(
                block.plan_entry(i),
                full.entry(i),
                "plan_entry matches full layout at {i}"
            );
            assert_eq!(
                block.plan_entry_for_subset(i, |instr, _, _| {
                    !matches!(instr, Instruction::AddS { .. })
                }),
                int_only.entry(i),
                "plan_entry_for_subset matches subset layout at {i}"
            );
        }

        // Rejecting the delay slot declines the branch and its straight prefix too.
        let delay_words = [ADDIU, JR_RA, ADD_S];
        let delay_block = TurnBlock {
            start_va: START,
            words: &delay_words,
            next_word: None,
            code_follows: false,
        };
        assert_eq!(delay_block.layout().turns(), [3, 2, 0]);
        assert_eq!(
            delay_block
                .layout_for_subset(|instr, _, _| !matches!(instr, Instruction::AddS { .. }))
                .turns(),
            [0, 0, 0]
        );
    }

    #[test]
    fn clock_and_cache_model_guards_reject_unsupported_combinations() {
        let block_coherent = TurnExecutionModel::BLOCK_COHERENT;
        let block_exact = TurnExecutionModel::new(TurnClockModel::Block, TurnCacheModel::Exact);
        let issue_carry_coherent = TurnExecutionModel::new(
            TurnClockModel::Issue(TransferPolicy::Carry),
            TurnCacheModel::Coherent,
        );
        let issue_clear_coherent = TurnExecutionModel::new(
            TurnClockModel::Issue(TransferPolicy::Clear),
            TurnCacheModel::Coherent,
        );
        let issue_carry_exact = TurnExecutionModel::new(
            TurnClockModel::Issue(TransferPolicy::Carry),
            TurnCacheModel::Exact,
        );
        let issue_clear_exact = TurnExecutionModel::new(
            TurnClockModel::Issue(TransferPolicy::Clear),
            TurnCacheModel::Exact,
        );

        assert_eq!(TurnModelSupport::BlockCoherentOnly.check(block_coherent), Ok(()));
        assert_eq!(
            TurnModelSupport::BlockCoherentOnly.check(block_exact),
            Err(TurnModelError::IncompatibleClockAndCache {
                clock: TurnClockModel::Block,
                cache: TurnCacheModel::Exact,
            })
        );
        assert_eq!(
            TurnModelSupport::BlockCoherentOnly.check(issue_carry_coherent),
            Err(TurnModelError::ClockMismatch {
                required: TurnClockModel::Block,
                actual: TurnClockModel::Issue(TransferPolicy::Carry),
            })
        );
        assert_eq!(
            TurnModelSupport::BlockCoherentOnly.check(issue_clear_coherent),
            Err(TurnModelError::ClockMismatch {
                required: TurnClockModel::Block,
                actual: TurnClockModel::Issue(TransferPolicy::Clear),
            })
        );
        assert_eq!(
            TurnModelSupport::BlockCoherentOnly.check(issue_carry_exact),
            Err(TurnModelError::ExactCacheUnsupported)
        );
        assert_eq!(
            TurnModelSupport::BlockCoherentOnly.check(issue_clear_exact),
            Err(TurnModelError::ExactCacheUnsupported)
        );

        let issue_support =
            TurnModelSupport::ExactClockCoherent(TurnClockModel::Issue(TransferPolicy::Carry));
        assert_eq!(issue_support.check(issue_carry_coherent), Ok(()));
        assert_eq!(
            issue_support.check(block_coherent),
            Err(TurnModelError::ClockMismatch {
                required: TurnClockModel::Issue(TransferPolicy::Carry),
                actual: TurnClockModel::Block,
            })
        );
        assert_eq!(
            issue_support.check(issue_clear_coherent),
            Err(TurnModelError::ClockMismatch {
                required: TurnClockModel::Issue(TransferPolicy::Carry),
                actual: TurnClockModel::Issue(TransferPolicy::Clear),
            })
        );
        assert_eq!(
            issue_support.check(issue_carry_exact),
            Err(TurnModelError::ExactCacheUnsupported)
        );

        let block = TurnBlock {
            start_va: START,
            words: &[ADDIU, JR_RA, 0],
            next_word: None,
            code_follows: false,
        };
        assert!(block
            .layout_for_model(TurnModelSupport::BlockCoherentOnly, block_coherent)
            .is_ok());
        assert_eq!(
            block.layout_for_model(TurnModelSupport::BlockCoherentOnly, issue_carry_coherent),
            Err(TurnModelError::ClockMismatch {
                required: TurnClockModel::Block,
                actual: TurnClockModel::Issue(TransferPolicy::Carry),
            })
        );
        assert_eq!(
            block.plan_entry_for_model(0, TurnModelSupport::BlockCoherentOnly, issue_carry_exact),
            Err(TurnModelError::ExactCacheUnsupported)
        );
    }

    #[test]
    fn checked_exit_descriptors_enforce_refusal_and_non_replay_invariants() {
        let entry = ExecutionKey::new(BankId::new(1), GuestPc::new(START));
        let declined =
            CheckedTurnExit::refusal(entry, 0, CheckedExitReason::DeclinedEntry).unwrap();
        assert!(declined.is_refusal());
        assert_eq!(declined.total_stalls(), 0);
        assert_eq!(
            declined.into_refusal_block_run(),
            Some(BlockRun::new(
                BlockExit::Fault(CpuFault {
                    at: entry,
                    kind: CpuFaultKind::MissingAotEntry,
                }),
                0,
            ))
        );

        assert_eq!(
            CheckedTurnExit::refusal(entry, 3, CheckedExitReason::DeclinedEntry),
            Err(CheckedExitInvariantError::DeclinedEntryHasNonZeroPlan { planned_words: 3 })
        );
        assert_eq!(
            CheckedTurnExit::refusal(
                entry,
                3,
                CheckedExitReason::Checkpoint {
                    next_pc: GuestPc::new(START + 12),
                },
            ),
            Err(CheckedExitInvariantError::NotARefusalReason)
        );

        let cop1 = CheckedTurnExit::refusal(entry, 2, CheckedExitReason::Cop1Unusable).unwrap();
        assert!(cop1.into_refusal_block_run().is_some());

        let replay = CheckedTurnExit {
            entry,
            delay: TurnDelayContext::None,
            planned_words: 4,
            completed_prefix: 1,
            retired: 1,
            static_stalls: 0,
            fetch_stalls: 49,
            visible_writes: 1,
            reason: CheckedExitReason::CheckedStepFallback {
                resume_pc: entry.pc,
            },
        };
        assert_eq!(
            replay.validate(),
            Err(CheckedExitInvariantError::CommittedWritesWouldReplay {
                entry_pc: entry.pc,
                resume_pc: entry.pc,
                visible_writes: 1,
            })
        );

        let valid_side_exit = CheckedTurnExit {
            reason: CheckedExitReason::CheckedStepFallback {
                resume_pc: GuestPc::new(START + 4),
            },
            ..replay
        };
        assert_eq!(valid_side_exit.validate(), Ok(()));
        assert_eq!(valid_side_exit.into_refusal_block_run(), None);
        assert_eq!(valid_side_exit.total_stalls(), 49);
    }
}
