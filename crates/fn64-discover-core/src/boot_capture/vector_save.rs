//! Resident exception chains. A cold slot is never a source of static
//! instructions. Only a replayed copy from the vector can explain an alias.
use super::*;
use fn64_cpu_runtime::Instruction::{Addiu, Lw, Sw};
use std::ops::Range;

const VECTOR: u32 = 0x8000_0180;
const SAVE_BYTES: u32 = 20;
const JR_K0: u32 = 0x0340_0008;

/// Five blank words after a hook, followed by a jump back past the hook.
/// Also used to keep gap staging from reintroducing the cold nops.
pub fn vector_save_slots(boot: &[u8], start: u32) -> Vec<Range<u32>> {
    let mut slots = Vec::new();
    for (i, chunk) in boot.chunks_exact(4).enumerate() {
        if chunk != JR_K0.to_be_bytes() {
            continue;
        }
        let offset = i * 4 + 8;
        let Some(tail) = boot.get(offset - 4..offset + 36) else {
            continue;
        };
        let resume = VECTOR + SAVE_BYTES;
        if tail[..24] == [0; 24]
            && tail[24..28] == (0x3c1a_0000 | (resume >> 16)).to_be_bytes()
            && tail[28..32] == (0x375a_0000 | (resume & 0xffff)).to_be_bytes()
            && tail[32..36] == JR_K0.to_be_bytes()
            && tail[36..40] == [0; 4]
        {
            let Some(va) = u32::try_from(offset)
                .ok()
                .and_then(|off| start.checked_add(off))
            else {
                break;
            };
            let Some(end) = va.checked_add(SAVE_BYTES) else {
                break;
            };
            slots.push(va..end);
        }
    }
    slots
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub(super) struct VectorSave {
    slot: Range<u32>,
    words: Vec<u32>,
    rejected: bool,
}

impl VectorSave {
    pub(super) fn new(slot: Range<u32>) -> Self {
        Self {
            slot,
            words: Vec::new(),
            rejected: false,
        }
    }

    pub(super) fn observe(
        &mut self,
        written: &[u32],
        pc: u32,
        straight: u32,
        ctx: &RecompContext,
        mem: &Rdram<'_>,
        ledger: &GenerationLedger,
    ) {
        if self.rejected || written.is_empty() {
            return;
        }
        let touched = written
            .iter()
            .any(|pa| self.slot.contains(&(0x8000_0000 | pa)));
        if !touched {
            return;
        }
        let offset = self.words.len() as u32 * 4;
        let dest = self.slot.start + offset;
        let source = VECTOR + offset;
        let pa = dest & 0x1fff_ffff;
        let valid = offset < SAVE_BYTES
            && written == [pa]
            && straight >= 4
            && (0x8000_000c..0x8080_0000).contains(&pc)
            && copied_vector_word(
                [12, 8, 4, 0].map(|back| ledger.settled_word((pc & 0x1fff_ffff) - back)),
                ctx,
                source,
                dest,
            )
            && mem.physical_rdram_word(pa) == mem.physical_rdram_word(source & 0x1fff_ffff);
        if valid {
            self.words
                .push(mem.physical_rdram_word(pa).expect("in-boot slot"));
        } else {
            self.rejected = true;
        }
    }

    pub(super) fn covers(&self, bank: &BootCaptureBankV1) -> bool {
        let [hi, lo, jump, delay, _] = self.words.as_slice() else {
            return false;
        };
        !self.rejected
            && hi >> 16 == 0x3c1a
            && matches!(lo >> 16, 0x275a | 0x375a)
            && *jump == JR_K0
            && *delay == 0
            && bank.generation == 0
            && bank.va_end == bank.va_start + 4
            && bank.physical_start == bank.va_start & 0x1fff_ffff
            && self.slot.contains(&bank.va_start)
            && bank.bytes
                == self.words[((bank.va_start - self.slot.start) / 4) as usize].to_be_bytes()
    }
}

// Verify the retired load/store dataflow, including the two intervening
// instructions. Neither may redefine the saved word or its source pointer.
fn copied_vector_word(words: [u32; 4], ctx: &RecompContext, src: u32, dst: u32) -> bool {
    let [Lw { rt, base, off: 0 }, Lw { rt: hook, .. }, Addiu { rt: next, .. }, Sw {
        rt: saved,
        base: output,
        off: 0,
    }] = words.map(decode)
    else {
        return false;
    };
    rt != 0
        && rt == saved
        && ![rt, hook, next].contains(&base)
        && rt != hook
        && rt != next
        && ctx.r(base) == src as i32 as i64 as u64
        && ctx.r(output) == dst as i32 as i64 as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_save_requires_retired_copy_and_dispatches_live_delay_pair() {
        let dest = 0x8000_0800u32;
        let mut ctx = RecompContext::new();
        ctx.set_r32(10, VECTOR as i32);
        ctx.set_r32(9, dest as i32);
        let copy = [0x8d4c_0000, 0x8d0d_0000, 0x2508_0004, 0xad2c_0000];
        assert!(copied_vector_word(copy, &ctx, VECTOR, dest));
        let mut corrupt = copy;
        corrupt[2] = 0x240c_0000;
        assert!(!copied_vector_word(corrupt, &ctx, VECTOR, dest));
        assert!(!copied_vector_word(copy, &ctx, VECTOR + 4, dest));

        let mut catalog = DynamicMappedUnitCatalogV1::new_linked();
        let mut storage = vec![0; RDRAM_LEN];
        let mut mem = Rdram::new(&mut storage);
        for low in [0x1200, 0x1800] {
            for (i, word) in [0x3c1a_8000, 0x375a_0000 | low, JR_K0, 0x2442_0001]
                .into_iter()
                .enumerate()
            {
                mem.store_w((dest + i as u32 * 4) as i32 as i64 as u64, word);
            }
            for offset in [0, 4, 8] {
                let run = catalog
                    .activate_and_run(
                        ExecutionKey::new(RuntimeBankId::new(1), GuestPc::new(dest + offset)),
                        InstructionBudget::new(2).unwrap(),
                        &mut ctx,
                        &mut mem,
                        |_| false,
                    )
                    .unwrap();
                if offset == 8 {
                    assert_eq!(run.run.instructions, 2);
                    assert!(
                        matches!(run.run.exit, BlockExit::ResolveTransfer {target_pc,..}
                        if target_pc.get() == 0x8000_0000 | low),
                        "{:?}",
                        run.run.exit
                    );
                }
            }
        }
        assert_eq!(ctx.r(2), 2);
    }
}
