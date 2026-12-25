//! Native code whose every turn is exactly one dynamic basic block.
//!
//! Both lanes book pipeline stalls when a turn ends, so an interlock between
//! two instructions is charged only if one turn retires both. Code that may
//! run in either lane therefore has to end its turns where the dynamic lane
//! ends its blocks. An entry stays with the dynamic lane where that end depends
//! on words that are not compiled, or where the block holds an instruction
//! that is not on the list in [`native_form`].

pub mod c;

use crate::emit::{
    DenseBankShardInput, DenseEmitError, FixedTurn, LinkCallLowering, TurnClock, branch_target,
    emit_dense_bank_shard_runner_function_with_turns,
};
use fn64_cpu_runtime::execution::UnbackedFetchRegion;
use fn64_cpu_runtime::{BankId, Instruction, MAX_DYNAMIC_BLOCK_INSTRUCTIONS, decode};
use std::collections::BTreeSet;
use std::ops::Range;

const PAGE_BYTES: u32 = 4096;
/// A branch and its delay slot, which retire together.
const PAIR: usize = 2;

/// Where an instruction may stand in a native turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeForm {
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
fn native_form(instr: &Instruction, va: u32) -> Option<NativeForm> {
    use Instruction::*;
    // The emitter turns a static transfer to no device into a fault of its own.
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

/// Contiguous code to compile with dynamic turn ends.
#[derive(Clone, Copy, Debug)]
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

/// One generated runner function and the words of its block that it owns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnShard {
    pub words: Range<usize>,
    pub source: String,
}

/// What every shard of one bank shares.
#[derive(Clone, Debug)]
pub struct TurnBank<'a> {
    pub bank: BankId,
    /// Admitted extent of the bank.
    pub extent: Range<u32>,
    pub calls: LinkCallLowering<'a>,
}

impl TurnBlock<'_> {
    pub fn layout(&self) -> TurnLayout {
        let instrs: Vec<_> = self.words.iter().copied().map(decode).collect();
        let index_of = |va: u32| {
            let offset = va.checked_sub(self.start_va)?;
            Some(offset as usize / 4).filter(|&index| index < instrs.len())
        };
        let blocks: Vec<_> = (0..instrs.len())
            .map(|entry| self.dynamic_block(&instrs, entry).unwrap_or_default())
            .collect();
        TurnLayout {
            turns: blocks.iter().map(|block| block.len as u8).collect(),
            needs_cop1: blocks.iter().map(|block| block.needs_cop1).collect(),
            checks_next: blocks.iter().map(|block| block.checks_next).collect(),
            targets: instrs
                .iter()
                .enumerate()
                .filter_map(|(index, instr)| {
                    index_of(branch_target(instr, self.start_va + index as u32 * 4)?)
                })
                .collect(),
            delay_slots: (0..instrs.len())
                .map(|index| index > 0 && instrs[index - 1].has_delay_slot())
                .collect(),
        }
    }

    /// The block that `resolve_or_admit_basic_block_slow` forms at `entry`.
    /// `None` leaves it to the dynamic lane.
    fn dynamic_block(&self, instrs: &[Instruction], entry: usize) -> Option<DynamicBlock> {
        let next = self.next_word.map(decode);
        let straight = |len| DynamicBlock {
            len,
            ..DynamicBlock::default()
        };
        let mut len = 0;
        loop {
            let at = entry + len;
            let va = self.start_va + at as u32 * 4;
            if len > 0
                && (va.is_multiple_of(PAGE_BYTES) || (at == instrs.len() && self.code_follows))
            {
                return Some(straight(len));
            }
            let instr = instrs.get(at)?;
            if instr.has_delay_slot() && len + PAIR > MAX_DYNAMIC_BLOCK_INSTRUCTIONS {
                return Some(DynamicBlock {
                    checks_next: true,
                    ..straight(len)
                });
            }
            let form = native_form(instr, va)?;
            if instr.has_delay_slot() {
                let delay = instrs.get(at + 1).or(next.as_ref())?;
                return (native_form(delay, va + 4) == Some(NativeForm::Straight)).then_some(
                    DynamicBlock {
                        needs_cop1: form == NativeForm::Cop1Transfer,
                        ..straight(len + PAIR)
                    },
                );
            }
            len += 1;
            if instr.terminates_dynamic_basic_block() || len == MAX_DYNAMIC_BLOCK_INSTRUCTIONS {
                return Some(straight(len));
            }
        }
    }

    /// Compile the block in shards of about `target_words`.
    pub fn emit(
        &self,
        bank: &TurnBank<'_>,
        target_words: usize,
        name: impl FnMut(usize) -> String,
    ) -> Result<Vec<TurnShard>, DenseEmitError> {
        self.emit_for_clock(TurnClock::PLAY, bank, target_words, name)
    }

    pub fn emit_for_clock(
        &self,
        clock: TurnClock,
        bank: &TurnBank<'_>,
        target_words: usize,
        mut name: impl FnMut(usize) -> String,
    ) -> Result<Vec<TurnShard>, DenseEmitError> {
        let layout = self.layout();
        let mut shards = Vec::new();
        for words in layout.shards(target_words) {
            let source = emit_dense_bank_shard_runner_function_with_turns(
                &DenseBankShardInput {
                    name: &name(shards.len()),
                    bank: bank.bank,
                    image_vram_start: bank.extent.start,
                    image_vram_end: bank.extent.end,
                    artifact_vram_start: bank.extent.start,
                    artifact_vram_end: bank.extent.end,
                    shard_vram_start: self.start_va + words.start as u32 * 4,
                    words: &self.words[words.clone()],
                    delay_lookahead: self.next_word.filter(|_| words.end == self.words.len()),
                    verify_live_words: true,
                },
                &layout.turns_within(&words),
                clock,
                bank.calls,
            )?;
            shards.push(TurnShard { words, source });
        }
        Ok(shards)
    }
}

impl TurnLayout {
    pub fn turns(&self) -> &[u8] {
        &self.turns
    }

    fn end(&self, entry: usize) -> usize {
        entry + usize::from(self.turns[entry])
    }

    /// The end of the words that the turn checks when it is entered.
    fn checked_end(&self, entry: usize) -> usize {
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

    /// Words that some turn runs in the shards that [`TurnBlock::emit`] cuts for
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
    fn shards(&self, target_words: usize) -> Vec<Range<usize>> {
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

    fn cuts_cleanly(&self, cut: usize) -> bool {
        (cut.saturating_sub(MAX_DYNAMIC_BLOCK_INSTRUCTIONS)..cut)
            .filter(|&entry| self.checked_end(entry) > cut)
            .all(|entry| self.delay_slots[entry] && !self.targets.contains(&entry))
    }

    /// The turns of one shard, without those that leave it.
    fn turns_within(&self, shard: &Range<usize>) -> Vec<FixedTurn> {
        shard
            .clone()
            .map(|entry| {
                let cut = self.checked_end(entry) > shard.end && shard.end < self.turns.len();
                FixedTurn {
                    words: if cut { 0 } else { self.turns[entry] },
                    needs_cop1: self.needs_cop1[entry],
                    checks_next: !cut && self.checks_next[entry],
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // Straight code runs into whatever lies behind the block.
        assert_eq!(layout(&[JR_RA, 0, ADDIU, ADDIU]).turns(), [2, 0, 0, 0]);
        assert_eq!(layout(&[JR_RA, 0, ADDIU, ADDIU]).covered_words(), 2);
        // A branch whose delay slot lies outside, and the run before it.
        assert_eq!(
            layout(&[ADDIU, MTC0_COMPARE, ADDIU, JR_RA]).turns(),
            [2, 1, 0, 0]
        );
        assert_eq!(layout(&[ADDIU, ADDIU, JR_RA]).covered_words(), 0);
        // A transfer in a delay slot, entered from it or from the one before.
        assert_eq!(layout(&[ADDIU, JR_RA, JR_RA, 0]).turns(), [0, 0, 2, 0]);
        // Two words stay in front of the turn, staged but never native.
        assert_eq!(layout(&[ADDIU, JR_RA, JR_RA, 0]).covered_words(), 4);
        assert_eq!(layout(&[ADDIU, JR_RA, JR_RA, 0]).native_words(128), 2);
        assert!(layout(&[]).turns().is_empty());
    }

    /// The turn at the second return would cross into the next shard, so that
    /// entry is dynamic and no turn runs its word.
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
        // The next word alone does not say where the dynamic block ends.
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
        let turns = block.layout().turns;
        // From word 8 the pair at 70 is instructions 63 and 64. From word 7 it
        // would be 64 and 65, and does not fit.
        assert_eq!((turns[0], turns[6], turns[7], turns[8]), (64, 64, 63, 64));
        assert_eq!((turns[9], turns[70], turns[71]), (63, 2, 0));
        let checked: Vec<_> = (0..72)
            .filter(|&at| block.layout().checks_next[at])
            .collect();
        assert_eq!(checked, [7]);
        // The page ends 40 words in.
        let block = TurnBlock {
            start_va: 0x8010_1000 - 160,
            ..block
        };
        let turns = block.layout().turns;
        assert_eq!((turns[0], turns[39], turns[40]), (40, 1, 32));
    }

    /// Instruction 64 decides whether the block has 63 or 64, whatever it is.
    #[test]
    fn a_long_run_needs_its_64th_word() {
        const SYNC: u32 = 0x0000_000f;
        const J_NOWHERE: u32 = 0x0820_0000;
        let first = |behind: &[u32]| {
            let layout = layout(&[&[ADDIU; 63], behind].concat());
            (layout.turns[0], layout.checks_next[0])
        };
        assert_eq!(first(&[ADDIU]), (64, false));
        assert_eq!(first(&[MTC0_COMPARE]), (64, false));
        assert_eq!(first(&[JR_RA]), (63, true));
        assert_eq!(first(&[JR_RA, SYNC]), (63, true));
        // The block ends before a transfer that no turn may run.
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
        assert_eq!(block.layout().turns[0], 0, "the word is not compiled");
        // Proven code or a page behind the run ends it before that word.
        let block = TurnBlock {
            code_follows: true,
            ..block
        };
        let layout = block.layout();
        assert_eq!((layout.turns[0], layout.checks_next[0]), (63, false));
        let words = [&words[..], &[JR_RA, 0]].concat();
        let block = TurnBlock {
            start_va: 0x8010_1000 - 4 * 63,
            words: &words,
            ..block
        };
        let layout = block.layout();
        assert_eq!((layout.turns[0], layout.checks_next[0]), (63, false));
    }

    /// Only the turn at word 0 reaches word 63, and only to check it.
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
        assert_eq!(layout.turns[..3], [63, 0, 0]);
        assert_eq!(layout.shards(63), [0..64, 64..67]);
        assert_eq!(layout.native_words(63), 65);
        assert_eq!(layout.turns_within(&(0..64))[0].words, 63);
        assert!(layout.turns_within(&(0..64))[0].checks_next);
        assert_eq!(layout.turns_within(&(0..63))[0].words, 0);
        // An image cut behind its last turn keeps the word.
        let kept = &words[..65];
        assert_eq!(self::layout(kept).covered_words(), 64);
        assert_eq!(self::layout(&kept[..64]).turns[0], 63);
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
        assert_eq!(branch.needs_cop1, [true, true, false, false, false]);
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
        assert_eq!((layout.turns[150], turns[150].words), (64, 0));
        assert_eq!(turns[149].words, 2);

        // A branch into the delay slot makes it an ordinary entry.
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
}
