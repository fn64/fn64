//! Boot functions that compiled boot code calls directly.
//!
//! Discovery proves little of some boot images, and the page rule of
//! [`super::overlay_banks`] refuses a page for one word of data, or never looks
//! at it because no proven block lies behind it. This follows the direct calls
//! and jumps out of what those two compile, and out of each function it finds.
//!
//! Nothing here is a proof. A function found this way is compiled as a resident
//! gap, whose every turn is checked against live memory before it runs.

use fn64_cpu_runtime::{Instruction, decode};
use fn64_cpu_runtime_codegen::emit::branch_target;
use serde::Serialize;
use std::collections::BTreeSet;
use std::ops::Range;

/// Return address register.
const RA: u8 = 31;
/// A walk this long has left the function it started in.
const MAX_FUNCTION_WORDS: usize = 4096;

/// What following the calls found, for the build record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct CallTally {
    /// Targets whose function was added.
    pub(super) functions: usize,
    pub(super) words: usize,
    /// Targets whose function has no end, holds an undecodable word or enters
    /// closed memory.
    pub(super) refused: usize,
    /// Targets met and left out because their function no longer fitted. What
    /// only such a function leads to is not looked at, and not counted.
    pub(super) over_limit: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct CalledFunctions {
    /// Word indices, ascending and disjoint. Functions that touch are one run.
    pub(super) runs: Vec<Range<usize>>,
    pub(super) tally: CallTally,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Word {
    Open,
    /// Already compiled. A function may run into it.
    Compiled,
    /// An overlay loads over it.
    Closed,
    Called,
}

/// Follow the direct calls and jumps out of the `compiled` words of the image
/// at `start_va`. The result depends on the image and the two sets alone: the
/// lowest pending target goes first, whatever order it was found in.
pub(super) fn follow_calls(
    start_va: u32,
    words: &[u32],
    compiled: &[Range<usize>],
    closed: &[Range<usize>],
    word_limit: usize,
) -> CalledFunctions {
    let instrs: Vec<Instruction> = words.iter().copied().map(decode).collect();
    let mut kinds = vec![Word::Open; words.len()];
    for (ranges, kind) in [(compiled, Word::Compiled), (closed, Word::Closed)] {
        for range in ranges {
            kinds[range.clone()].fill(kind);
        }
    }
    // The word behind a function decides whether its last branch has its delay
    // slot, so no function may own the last word of the image.
    if let Some(last) = kinds.last_mut() {
        *last = Word::Closed;
    }
    let targets = |range: Range<usize>| {
        range.filter_map(|at| {
            if !matches!(instrs[at], Instruction::J { .. }) && !is_direct_call(&instrs[at]) {
                return None;
            }
            let target = branch_target(&instrs[at], start_va + at as u32 * 4)?;
            let index = target.checked_sub(start_va)? as usize / 4;
            (index < words.len()).then_some(index)
        })
    };
    let mut pending: BTreeSet<usize> = compiled.iter().cloned().flat_map(&targets).collect();
    let mut seen = pending.clone();
    let mut tally = CallTally::default();
    while let Some(entry) = pending.pop_first() {
        match kinds[entry] {
            Word::Compiled | Word::Called => continue,
            Word::Open | Word::Closed => {}
        }
        let Some(function) = function_at(&instrs, &kinds, entry) else {
            tally.refused += 1;
            continue;
        };
        let added = (kinds[function.clone()].iter())
            .filter(|&&kind| kind == Word::Open)
            .count();
        if tally.words + added > word_limit {
            tally.over_limit += 1;
            continue;
        }
        tally.functions += 1;
        tally.words += added;
        for kind in &mut kinds[function.clone()] {
            if *kind == Word::Open {
                *kind = Word::Called;
            }
        }
        pending.extend(targets(function).filter(|&target| seen.insert(target)));
    }
    CalledFunctions {
        runs: runs_of(&kinds, Word::Called),
        tally,
    }
}

/// `jal`, or a branch that links, such as `bal`.
fn is_direct_call(instr: &Instruction) -> bool {
    use Instruction::*;
    matches!(
        instr,
        Jal { .. } | Bltzal { .. } | Bgezal { .. } | Bltzall { .. } | Bgezall { .. }
    )
}

/// The words from `entry` to the first return or jump that no earlier branch
/// passes. The cases of a jump table follow its `jr`, so that one ends nothing.
fn function_at(instrs: &[Instruction], kinds: &[Word], entry: usize) -> Option<Range<usize>> {
    let instr_at = |at: usize| {
        let instr = instrs.get(at)?;
        let usable = kinds[at] != Word::Closed && !matches!(instr, Instruction::Unknown { .. });
        usable.then_some(instr)
    };
    let mut reached = entry;
    let mut at = entry;
    while at - entry < MAX_FUNCTION_WORDS {
        let instr = instr_at(at)?;
        if !instr.has_delay_slot() {
            at += 1;
            if matches!(instr, Instruction::Eret) && reached < at {
                return Some(entry..at);
            }
            continue;
        }
        instr_at(at + 1)?;
        // As if the image started at address zero: only the distance counts.
        let local_target = |instr| Some(branch_target(instr, at as u32 * 4)? as usize / 4);
        let next = at + 2;
        let ends = match instr {
            Instruction::Jalr { .. } => false,
            call if is_direct_call(call) => false,
            Instruction::J { .. } => true,
            Instruction::Jr { rs } if *rs == RA => true,
            Instruction::Jr { .. } => {
                reached = reached.max(next);
                false
            }
            branch => {
                let target = local_target(branch)?;
                if target < instrs.len() {
                    reached = reached.max(target);
                }
                matches!(branch, Instruction::Beq { rs, rt, .. } if rs == rt)
            }
        };
        at = next;
        if ends && reached < at {
            return Some(entry..at);
        }
    }
    None
}

fn runs_of(kinds: &[Word], wanted: Word) -> Vec<Range<usize>> {
    let mut runs = Vec::new();
    let mut at = 0;
    for run in kinds.chunk_by(|a, b| a == b) {
        if run[0] == wanted {
            runs.push(at..at + run.len());
        }
        at += run.len();
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u32 = 0x8000_0400;
    const ADDIU: u32 = 0x2402_0001;
    const JR_RA: u32 = 0x03e0_0008;
    const JR_V0: u32 = 0x0040_0008;

    fn jump(op: u32, index: usize) -> u32 {
        op << 26 | ((START as usize / 4 + index) & 0x03ff_ffff) as u32
    }
    fn jal(index: usize) -> u32 {
        jump(3, index)
    }
    fn j(index: usize) -> u32 {
        jump(2, index)
    }

    fn image(parts: &[(usize, &[u32])]) -> Vec<u32> {
        let mut words = vec![ADDIU; 200];
        for (at, part) in parts {
            words[*at..at + part.len()].copy_from_slice(part);
        }
        words
    }

    #[test]
    fn a_function_ends_at_the_first_return_that_no_branch_passes() {
        const BNE_OVER_FOUR: u32 = 0x1440_0004;
        for (function, len) in [
            (&[ADDIU, JR_RA, 0, JR_RA, 0][..], 3),
            // A branch over the first return.
            (&[BNE_OVER_FOUR, 0, JR_RA, 0, ADDIU, JR_RA, 0], 7),
            // The cases of a jump table.
            (&[JR_V0, 0, ADDIU, JR_RA, 0], 5),
            // `b` to itself, and `eret`, which has no delay slot.
            (&[ADDIU, 0x1000_ffff, 0], 3),
            (&[ADDIU, 0x4200_0018, ADDIU], 2),
        ] {
            let words = image(&[(0, &[jal(100), 0]), (100, function)]);
            let found = follow_calls(START, &words, &[0..2], &[], usize::MAX);
            assert_eq!(found.runs, [100..100 + len], "{function:x?}");
        }
    }

    #[test]
    fn a_jump_leads_on_like_a_call() {
        let words = image(&[(0, &[jal(100), 0]), (100, &[j(150), 0]), (150, &[JR_RA, 0])]);
        let found = follow_calls(START, &words, &[0..2], &[], usize::MAX);
        assert_eq!(found.runs, [100..102, 150..152]);
    }

    #[test]
    fn a_branch_that_links_is_a_call() {
        const BAL_NEXT_100: u32 = 0x0411_0063;
        const UNDECODABLE: u32 = 0x4c00_0000;
        // The only call there is.
        let words = image(&[(0, &[BAL_NEXT_100, 0]), (100, &[JR_RA, 0])]);
        let found = follow_calls(START, &words, &[0..2], &[], usize::MAX);
        assert_eq!(found.runs, [100..102]);
        // In a function found by one, which still ends at its return.
        for link in [0x0410_0000, 0x0411_0000, 0x0412_0000, 0x0413_0000] {
            let caller: &[u32] = &[link | 49, 0, JR_RA, 0, UNDECODABLE];
            let words = image(&[(0, &[jal(100), 0]), (100, caller), (150, &[JR_RA, 0])]);
            let found = follow_calls(START, &words, &[0..2], &[], usize::MAX);
            assert_eq!(found.runs, [100..104, 150..152], "{link:#x}");
        }
    }

    /// Functions that call one another, some of them more than fit.
    fn chain() -> Vec<u32> {
        image(&[
            (0, &[jal(100), 0, jal(20), 0, jal(60), 0]),
            (20, &[jal(40), 0, JR_RA, 0]),
            (40, &[ADDIU, JR_RA, 0]),
            (60, &[jal(80), 0, JR_RA, 0]),
            (80, &[JR_RA, 0]),
            (100, &[jal(20), 0, JR_RA, 0]),
        ])
    }

    #[test]
    fn the_word_limit_is_kept_and_reported() {
        let follow = |limit| follow_calls(START, &chain(), &[0..6], &[], limit);
        let all = follow(usize::MAX);
        assert_eq!(all.runs, [20..24, 40..43, 60..64, 80..82, 100..104]);
        assert_eq!((all.tally.functions, all.tally.words), (5, 17));
        assert_eq!(all.tally.over_limit, 0);
        assert_eq!(follow(17), all);
        // The first two fit. The third and the last do not, and nothing else
        // leads to the fourth, which would.
        let found = follow(9);
        assert_eq!(found.runs, [20..24, 40..43]);
        assert_eq!(
            found.tally,
            CallTally {
                functions: 2,
                words: 7,
                refused: 0,
                over_limit: 2,
            }
        );
        for limit in 0..17 {
            let found = follow(limit);
            assert!(found.tally.words <= limit);
            assert!(found.tally.over_limit > 0, "{limit}");
            let words: usize = found.runs.iter().map(ExactSizeIterator::len).sum();
            assert_eq!(words, found.tally.words);
        }
    }

    #[test]
    fn the_order_of_the_compiled_code_changes_nothing() {
        for limit in [usize::MAX, 9] {
            let follow =
                |compiled: &[Range<usize>]| follow_calls(START, &chain(), compiled, &[], limit);
            let sorted = follow(&[0..2, 2..4, 4..6]);
            for compiled in [[4..6, 2..4, 0..2], [2..4, 4..6, 0..2], [4..6, 0..2, 2..4]] {
                assert_eq!(follow(&compiled), sorted);
            }
        }
    }

    #[test]
    fn a_target_that_is_data_is_refused_or_ends() {
        // A walk through words that all decode and never return.
        let words = image(&[(0, &[jal(100), 0])]);
        let found = follow_calls(START, &words, &[0..2], &[], usize::MAX);
        assert_eq!((found.runs.len(), found.tally.refused), (0, 1));
        // A function whose delay slot would be the last word of the image.
        let words = image(&[(0, &[jal(198), 0]), (198, &[JR_RA, 0])]);
        let found = follow_calls(START, &words, &[0..2], &[], usize::MAX);
        assert_eq!((found.runs.len(), found.tally.refused), (0, 1));
    }
}
