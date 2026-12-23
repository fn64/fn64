//! The live-word check of a generated runner whose turns have a fixed length.
//!
//! The dynamic lane reads all the words of a basic block before it retires the
//! first, and reads the rest again after a guest write. A native turn does the
//! same, so a changed word sends the whole turn to the dynamic lane. Checking
//! word by word would retire a prefix first, and the pipeline interlock
//! between the prefix and the changed word would be lost.

use crate::execution::{AotMiss, ExecutionKey, GuestPc, verify_precompiled_instruction_word};
use crate::runtime::{GuestWriteMark, Rdram};

/// A turn whose words matched live memory when it began.
pub struct VerifiedTurn {
    writes: GuestWriteMark,
}

impl VerifiedTurn {
    /// Compare `words`, compiled for the direct-mapped code at `entry`, with
    /// live memory.
    #[inline]
    pub fn begin(entry: ExecutionKey, words: &[u32], mem: &Rdram<'_>) -> Result<Self, AotMiss> {
        let writes = GuestWriteMark::now();
        if mem.holds_words(physical(entry.pc), words) {
            Ok(Self { writes })
        } else {
            Err(first_miss(entry, words, mem))
        }
    }

    /// Whether the turn may go on at `next`, after an instruction that may have
    /// written memory. It has retired the first `retired` of its `words`.
    #[inline]
    pub fn rest_unchanged(
        &mut self,
        next: GuestPc,
        words: &[u32],
        retired: u32,
        mem: &Rdram<'_>,
    ) -> bool {
        let rest = &words[retired as usize..];
        let start = physical(next);
        let previous = self.writes;
        if self.writes.renew(start..start + 4 * rest.len() as u32) {
            return Self::recheck(start, rest, mem);
        }
        debug_assert!(
            self.writes == previous || mem.holds_words(start, rest),
            "code at {next} changed without a write epoch"
        );
        true
    }

    #[cold]
    #[inline(never)]
    fn recheck(start: u32, rest: &[u32], mem: &Rdram<'_>) -> bool {
        mem.holds_words(start, rest)
    }
}

fn physical(pc: GuestPc) -> u32 {
    pc.get() & 0x1fff_ffff
}

#[cold]
#[inline(never)]
fn first_miss(entry: ExecutionKey, words: &[u32], mem: &Rdram<'_>) -> AotMiss {
    (0u32..)
        .zip(words)
        .find_map(|(index, &word)| {
            let pc = GuestPc::new(entry.pc.get() + 4 * index);
            verify_precompiled_instruction_word(entry.bank, pc, word, mem).err()
        })
        .expect("a turn that failed its check has a differing word")
}
