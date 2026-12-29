//! Raw RSP code can branch on a live CPU signal to skip BREAK and fetch
//! another buffer (N64brew SP_STATUS, libdragon rspq_flush_internal). Running
//! through that read at kick loses even a CPU signal issued long before it.

use fn64_audio::rsp::{
    decode::{decode, Instr},
    interpreter::{InterpreterResult, IMEM_BYTES, IMEM_WORDS},
    run_cached_imem,
    runtime::RspMachine,
    CachedImemProgram, RspExitReason,
};

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Weak},
};

struct Entry {
    program: Weak<CachedImemProgram>,
    points: Option<Rc<Checkpoints>>,
}

thread_local! {
    // Reuse the interpreter's exact-image identity. Evicted overlays own no entries.
    static CACHE: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
}

pub(super) struct Checkpoints {
    blocks: Box<[u16; IMEM_WORDS]>,
    sample: Box<[bool; IMEM_WORDS]>,
}

fn index(pc: u32) -> usize {
    (pc as usize & 0xfff) >> 2
}

impl Checkpoints {
    pub(super) fn cached(
        program: &Arc<CachedImemProgram>,
        bytes: &[u8; IMEM_BYTES],
    ) -> Option<Rc<Self>> {
        CACHE.with_borrow_mut(|entries| {
            if let Some(hit) = entries
                .iter()
                .find(|entry| entry.program.as_ptr() == Arc::as_ptr(program))
            {
                return hit.points.clone();
            }
            entries.retain(|entry| entry.program.strong_count() != 0);
            let points = Self::for_imem(bytes).map(Rc::new);
            entries.push(Entry {
                program: Arc::downgrade(program),
                points: points.clone(),
            });
            points
        })
    }

    fn for_imem(bytes: &[u8; IMEM_BYTES]) -> Option<Self> {
        let (words, _) = bytes.as_chunks::<4>();
        let instruction = |i: usize| {
            let pos = i % IMEM_WORDS;
            decode(u32::from_be_bytes(words[pos]), 0x1000 + 4 * pos as u32)
        };
        let mut sample = [false; IMEM_WORDS];
        let mut found = false;
        // Follow SP_STATUS through the scalar test to a conditional exit.
        // A branch back to the read is a poll, handled by the interpreter.
        for (i, point) in sample.iter_mut().enumerate() {
            let Instr::Mfc0 { rt, cop0: 4 } = instruction(i) else {
                continue;
            };
            let mut status = [false; 32];
            status[usize::from(rt)] = true;
            for j in i + 1..i + IMEM_WORDS {
                status[0] = false;
                let uses = |r: u8| status[usize::from(r)];
                let target = match instruction(j) {
                    Instr::Nop => continue,
                    Instr::AluImm {
                        rt: dst, rs: src, ..
                    }
                    | Instr::Shift {
                        rd: dst, rt: src, ..
                    } => {
                        status[usize::from(dst)] = uses(src);
                        continue;
                    }
                    Instr::AluReg { rd, rs, rt, .. } | Instr::ShiftVar { rd, rs, rt, .. } => {
                        status[usize::from(rd)] = uses(rs) || uses(rt);
                        continue;
                    }
                    Instr::Branch { target, rs, rt, .. } if rs != rt && (uses(rs) || uses(rt)) => {
                        target
                    }
                    Instr::BranchZ { target, rs, .. } if uses(rs) => target,
                    _ => break,
                };
                let dest = index(target.into());
                if dest != i
                    && (instruction(j + 2) == Instr::Break || instruction(dest) == Instr::Break)
                {
                    *point = true;
                    found = true;
                }
                break;
            }
        }
        if !found {
            return None;
        }
        // An interpreter step includes a branch's delay slot. Stop each
        // straight-line run at a transfer or just before a status sample.
        let mut blocks = Box::new([1; IMEM_WORDS]);
        for i in (0..IMEM_WORDS - 1).rev() {
            if !sample[i + 1]
                && !matches!(
                    instruction(i),
                    Instr::Branch { .. }
                        | Instr::BranchZ { .. }
                        | Instr::Jump { .. }
                        | Instr::Jal { .. }
                        | Instr::Jr { .. }
                        | Instr::Jalr { .. }
                )
            {
                blocks[i] = 1 + blocks[i + 1];
            }
        }
        Some(Self {
            blocks,
            sample: Box::new(sample),
        })
    }

    pub(super) fn run(
        &self,
        program: &CachedImemProgram,
        mut pc: u32,
        machine: &mut RspMachine<'_>,
        budget: u64,
        ran: u64,
    ) -> InterpreterResult {
        if machine.ctx.resume_address != 0 {
            pc = machine.ctx.resume_address;
        }
        let mut steps = 0;
        let mut cycles = 0;
        loop {
            let pos = index(pc);
            if (ran + steps != 0 && self.sample[pos] && !machine.ctx.resume_delay)
                || steps == budget
            {
                return InterpreterResult {
                    reason: RspExitReason::StepLimit,
                    pc,
                    steps,
                    rsp_cycles: cycles,
                };
            }
            let n = (budget - steps).min(u64::from(self.blocks[pos]));
            let mut result = run_cached_imem(program, pc, machine, n);
            steps += result.steps;
            cycles += result.rsp_cycles;
            if result.reason != RspExitReason::StepLimit {
                result.steps = steps;
                result.rsp_cycles = cycles;
                return result;
            }
            pc = result.pc;
        }
    }
}
