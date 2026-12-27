//! Exact bounded MIPS call following for boot TLB alias proofs.
//!
//! [`follow_exact_call`] interprets one call from a concrete entry PC, stack
//! pointer and return continuation until a canonical `jr $ra` holding that
//! continuation completes its delay slot; reaching the continuation any other
//! way is refused. Precondition: the caller's registers hold sign-extended
//! 32-bit o32 values. Only those 32-bit images are modeled and doubleword
//! instructions are refused; nothing is claimed about upper halves. Branch and
//! jump operands are read before the delay slot executes, and a link register
//! is written before it (MIPS IV ISA, JAL/JALR operation sections). Memory
//! effects are canonical physical RDRAM byte ranges reached through KSEG0 or
//! KSEG1 (VR4300 User's Manual, chapter 5); instruction fetch uses the same
//! canonicalization.
//!
//! The follower proves only what it executes exactly. It refuses unknown
//! branch, address and jump operands; loads of bytes it holds no value for;
//! stores into the code image or caller-protected bytes through any alias;
//! TLB-mapped and non-RDRAM accesses; instructions outside its subset (COP0,
//! HI/LO, branch-likely, unaligned and doubleword accesses, traps) or with a
//! nonzero reserved field; an SP that after any step is not concrete, 8-byte
//! aligned, in RDRAM and in its entry KSEG segment; budget exhaustion; and a
//! return that does not restore SP and every o32 callee-saved register's
//! 32-bit image to its entry value.

use crate::hardware_address::direct_mapped_physical_address;
use fn64_cpu_runtime::decoder::{decode, Instruction, Reg};
use serde::Serialize;
use std::collections::BTreeMap;

const RDRAM_BYTES: u32 = 0x0080_0000;
const SP: Reg = 29;
const RA: Reg = 31;
const JR_RA: u32 = 0x03e0_0008;
/// o32 callee-saved registers: `s0..s7`, `gp`, `sp`, `s8`.
const CALLEE_SAVED: [Reg; 11] = [16, 17, 18, 19, 20, 21, 22, 23, 28, 29, 30];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum FlowValue {
    Known(u32),
    /// The caller's entry value of this register, carried without arithmetic.
    Entry(Reg),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum FlowByte {
    Known(u8),
    /// Big-endian byte `index` of a full word holding `Entry(reg)`.
    EntryPart {
        reg: Reg,
        index: u8,
    },
    Unknown,
}

/// Non-empty half-open physical RDRAM byte range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct PhysRange {
    start: u32,
    end: u32,
}

impl PhysRange {
    pub fn new(start: u32, end: u32) -> Option<Self> {
        (start < end && end <= RDRAM_BYTES).then_some(Self { start, end })
    }

    pub fn start(self) -> u32 {
        self.start
    }

    pub fn end(self) -> u32 {
        self.end
    }

    fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }

    fn contains(self, other: Self) -> bool {
        self.start <= other.start && other.end <= self.end
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum InputDefect {
    ImageEmpty,
    ImageUnaligned,
    ImageNotDirectMapped,
    ImageOutsideRdram,
    StackPointer,
    ReturnAddress,
    RegisterIndex { reg: Reg },
}

/// Instruction bytes loaded at a KSEG0/KSEG1 address. The whole image is
/// implicitly protected from stores.
#[derive(Debug, Clone, Copy)]
pub struct FlowImage<'a> {
    physical: PhysRange,
    bytes: &'a [u8],
}

impl<'a> FlowImage<'a> {
    pub fn new(va_start: u32, bytes: &'a [u8]) -> Result<Self, InputDefect> {
        if bytes.is_empty() {
            return Err(InputDefect::ImageEmpty);
        }
        if !va_start.is_multiple_of(4) || !bytes.len().is_multiple_of(4) {
            return Err(InputDefect::ImageUnaligned);
        }
        let start =
            direct_mapped_physical_address(va_start).ok_or(InputDefect::ImageNotDirectMapped)?;
        let physical = u32::try_from(bytes.len())
            .ok()
            .and_then(|len| start.checked_add(len))
            .and_then(|end| PhysRange::new(start, end))
            .ok_or(InputDefect::ImageOutsideRdram)?;
        Ok(Self { physical, bytes })
    }

    pub fn physical(&self) -> PhysRange {
        self.physical
    }

    fn byte(&self, physical: u32) -> Option<u8> {
        let offset = physical.checked_sub(self.physical.start)?;
        self.bytes.get(usize::try_from(offset).ok()?).copied()
    }
}

/// Entry register state. Registers not given a value enter as
/// [`FlowValue::Entry`].
#[derive(Debug, Clone)]
pub struct FlowEntry {
    pc: u32,
    gprs: [Option<u32>; 32],
}

impl FlowEntry {
    /// `ra` is the continuation the call must return to.
    pub fn new(pc: u32, sp: u32, ra: u32) -> Result<Self, InputDefect> {
        if !valid_stack(sp) {
            return Err(InputDefect::StackPointer);
        }
        let in_rdram = direct_mapped_physical_address(ra).is_some_and(|p| p < RDRAM_BYTES);
        if !ra.is_multiple_of(4) || !in_rdram || ra == pc {
            return Err(InputDefect::ReturnAddress);
        }
        let mut gprs = [None; 32];
        gprs[0] = Some(0);
        gprs[usize::from(SP)] = Some(sp);
        gprs[usize::from(RA)] = Some(ra);
        Ok(Self { pc, gprs })
    }

    pub fn with_gpr(mut self, reg: Reg, value: u32) -> Result<Self, InputDefect> {
        if reg == 0 || reg == SP || reg >= RA {
            return Err(InputDefect::RegisterIndex { reg });
        }
        self.gprs[usize::from(reg)] = Some(value);
        Ok(self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlowBudget {
    /// Executed instructions, delay slots included.
    pub max_steps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum FlowRefusal {
    FetchOutsideImage {
        pc: u32,
    },
    UnmodeledInstruction {
        pc: u32,
        word: u32,
    },
    ControlInDelaySlot {
        pc: u32,
    },
    /// Control reached the continuation other than by the return.
    StrayContinuation {
        pc: u32,
    },
    StackPointer {
        pc: u32,
        value: FlowValue,
    },
    UnknownOperand {
        pc: u32,
        reg: Reg,
    },
    UnalignedAccess {
        pc: u32,
        vaddr: u32,
    },
    UnmappedAccess {
        pc: u32,
        vaddr: u32,
    },
    UnknownLoad {
        pc: u32,
        physical: u32,
    },
    ProtectedStore {
        pc: u32,
        store: PhysRange,
        protected: PhysRange,
    },
    BudgetExhausted {
        steps: u32,
    },
    CalleeSavedClobbered {
        reg: Reg,
        value: FlowValue,
    },
}

/// Final contents of one maximal run of bytes stored during the call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryEffect {
    pub range: PhysRange,
    pub bytes: Vec<FlowByte>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FlowProof {
    pub steps: u32,
    /// Lowest SP observed after any step. An observation only: no ownership
    /// of the bytes below the entry SP is inferred.
    pub lowest_sp: u32,
    pub gprs: [FlowValue; 32],
    pub effects: Vec<MemoryEffect>,
}

/// Follow one call exactly to its continuation or refuse.
pub fn follow_exact_call(
    image: FlowImage<'_>,
    entry: &FlowEntry,
    protected: &[PhysRange],
    budget: FlowBudget,
) -> Result<FlowProof, FlowRefusal> {
    let entry_values: [FlowValue; 32] = std::array::from_fn(|reg| {
        entry.gprs[reg].map_or(FlowValue::Entry(reg as Reg), FlowValue::Known)
    });
    let mut machine = Machine {
        image,
        protected,
        entry: entry_values,
        gprs: entry_values,
        memory: BTreeMap::new(),
    };
    let continuation = entry.gprs[usize::from(RA)].expect("FlowEntry::new sets ra");
    let entry_sp = entry.gprs[usize::from(SP)].expect("FlowEntry::new sets sp");
    let (mut pc, mut lowest_sp, mut steps) = (entry.pc, entry_sp, 0);
    // Pending transfer target, and whether it is the return to `continuation`.
    let mut delayed: Option<(u32, bool)> = None;
    loop {
        if steps == budget.max_steps {
            return Err(FlowRefusal::BudgetExhausted { steps });
        }
        steps += 1;
        let word = machine.fetch(pc)?;
        let transfer = machine.execute(pc, word)?;
        match machine.get(SP) {
            FlowValue::Known(sp) if valid_stack(sp) && sp >> 29 == entry_sp >> 29 => {
                lowest_sp = lowest_sp.min(sp);
            }
            value => return Err(FlowRefusal::StackPointer { pc, value }),
        }
        pc = match (delayed.take(), transfer) {
            (Some(_), Some(_)) => return Err(FlowRefusal::ControlInDelaySlot { pc }),
            (Some((_, true)), None) => return machine.finish(steps, lowest_sp),
            (Some((target, false)), None) => target,
            (None, transfer) => {
                delayed = transfer.map(|to| (to, word == JR_RA && to == continuation));
                pc.wrapping_add(4)
            }
        };
        if pc == continuation {
            return Err(FlowRefusal::StrayContinuation { pc });
        }
    }
}

fn valid_stack(sp: u32) -> bool {
    sp.is_multiple_of(8)
        && direct_mapped_physical_address(sp).is_some_and(|p| (8..=RDRAM_BYTES).contains(&p))
}

/// Fields the modeled encodings fix at zero (MIPS IV ISA, instruction
/// descriptions); `decode` ignores them.
pub(crate) fn reserved_fields(word: u32) -> u32 {
    let (rs, rt, rd, sa) = (0x1f << 21, 0x1f << 16, 0x1f << 11, 0x1f << 6);
    match (word >> 26, word & 0x3f) {
        (0x00, 0x00 | 0x02 | 0x03) => rs,
        (0x00, 0x08) => rt | rd | sa,
        (0x00, 0x09) => rt | sa,
        (0x00, 0x04 | 0x06 | 0x07 | 0x21 | 0x23..=0x27 | 0x2a | 0x2b) => sa,
        (0x06 | 0x07, _) => rt,
        (0x0f, _) => rs,
        _ => 0,
    }
}

struct Machine<'a> {
    image: FlowImage<'a>,
    protected: &'a [PhysRange],
    entry: [FlowValue; 32],
    gprs: [FlowValue; 32],
    memory: BTreeMap<u32, FlowByte>,
}

#[derive(Clone, Copy)]
enum Op {
    Move,
    Add,
    Sub,
    Or,
    Xor,
    And,
    Nor,
    Slt,
    Sltu,
    Sll,
    Srl,
    Sra,
}

impl Op {
    /// Only identities with zero carry non-constant values; `or` is never
    /// treated as addition.
    fn eval(self, a: FlowValue, b: FlowValue) -> FlowValue {
        use FlowValue::{Known, Unknown};
        match (self, a, b) {
            (Op::Move, x, _) => x,
            (Op::Add | Op::Or | Op::Xor, x, Known(0))
            | (Op::Add | Op::Or | Op::Xor, Known(0), x) => x,
            (Op::Sub | Op::Sll, x, Known(0)) => x,
            (Op::And, _, Known(0)) | (Op::And, Known(0), _) => Known(0),
            (_, Known(a), Known(b)) => Known(match self {
                Op::Move => a,
                Op::Add => a.wrapping_add(b),
                Op::Sub => a.wrapping_sub(b),
                Op::Or => a | b,
                Op::Xor => a ^ b,
                Op::And => a & b,
                Op::Nor => !(a | b),
                Op::Slt => u32::from((a as i32) < (b as i32)),
                Op::Sltu => u32::from(a < b),
                Op::Sll => a << (b & 31),
                Op::Srl => a >> (b & 31),
                Op::Sra => ((a as i32) >> (b & 31)) as u32,
            }),
            _ => Unknown,
        }
    }
}

/// The only byte pattern that reloads as `Entry(reg)`: a full-word spill.
fn entry_word(reg: Reg) -> [FlowByte; 4] {
    [0, 1, 2, 3].map(|index| FlowByte::EntryPart { reg, index })
}

fn sext(imm: i16) -> FlowValue {
    FlowValue::Known(i32::from(imm) as u32)
}

impl Machine<'_> {
    fn get(&self, reg: Reg) -> FlowValue {
        self.gprs[usize::from(reg)]
    }

    fn set(&mut self, reg: Reg, value: FlowValue) {
        if reg != 0 {
            self.gprs[usize::from(reg)] = value;
        }
    }

    fn operand(&self, pc: u32, reg: Reg) -> Result<u32, FlowRefusal> {
        match self.get(reg) {
            FlowValue::Known(value) => Ok(value),
            _ => Err(FlowRefusal::UnknownOperand { pc, reg }),
        }
    }

    fn fetch(&self, pc: u32) -> Result<u32, FlowRefusal> {
        if !pc.is_multiple_of(4) {
            return Err(FlowRefusal::UnalignedAccess { pc, vaddr: pc });
        }
        let physical = direct_mapped_physical_address(pc)
            .and_then(|p| PhysRange::new(p, p + 4))
            .filter(|range| self.image.physical.contains(*range))
            .ok_or(FlowRefusal::FetchOutsideImage { pc })?;
        let offset = (physical.start - self.image.physical.start) as usize;
        let word = &self.image.bytes[offset..offset + 4];
        Ok(u32::from_be_bytes(word.try_into().expect("four bytes")))
    }

    fn execute(&mut self, pc: u32, word: u32) -> Result<Option<u32>, FlowRefusal> {
        use FlowValue::Known;
        use Instruction as I;
        if word & reserved_fields(word) != 0 {
            return Err(FlowRefusal::UnmodeledInstruction { pc, word });
        }
        let jump = |target: u32| (pc.wrapping_add(4) & 0xf000_0000) | (target << 2);
        let (rd, op, a, b) = match decode(word) {
            I::Nop => return Ok(None),
            I::Lui { rt, imm } => (rt, Op::Move, Known(u32::from(imm) << 16), Known(0)),
            I::Addiu { rt, rs, imm } => (rt, Op::Add, self.get(rs), sext(imm)),
            I::Slti { rt, rs, imm } => (rt, Op::Slt, self.get(rs), sext(imm)),
            I::Sltiu { rt, rs, imm } => (rt, Op::Sltu, self.get(rs), sext(imm)),
            I::Andi { rt, rs, imm } => (rt, Op::And, self.get(rs), Known(imm.into())),
            I::Ori { rt, rs, imm } => (rt, Op::Or, self.get(rs), Known(imm.into())),
            I::Xori { rt, rs, imm } => (rt, Op::Xor, self.get(rs), Known(imm.into())),
            I::Addu { rd, rs, rt } => (rd, Op::Add, self.get(rs), self.get(rt)),
            I::Subu { rd, rs, rt } => (rd, Op::Sub, self.get(rs), self.get(rt)),
            I::And { rd, rs, rt } => (rd, Op::And, self.get(rs), self.get(rt)),
            I::Or { rd, rs, rt } => (rd, Op::Or, self.get(rs), self.get(rt)),
            I::Xor { rd, rs, rt } => (rd, Op::Xor, self.get(rs), self.get(rt)),
            I::Nor { rd, rs, rt } => (rd, Op::Nor, self.get(rs), self.get(rt)),
            I::Slt { rd, rs, rt } => (rd, Op::Slt, self.get(rs), self.get(rt)),
            I::Sltu { rd, rs, rt } => (rd, Op::Sltu, self.get(rs), self.get(rt)),
            I::Sll { rd, rt, sa } => (rd, Op::Sll, self.get(rt), Known(sa.into())),
            I::Srl { rd, rt, sa } => (rd, Op::Srl, self.get(rt), Known(sa.into())),
            I::Sra { rd, rt, sa } => (rd, Op::Sra, self.get(rt), Known(sa.into())),
            I::Sllv { rd, rt, rs } => (rd, Op::Sll, self.get(rt), self.get(rs)),
            I::Srlv { rd, rt, rs } => (rd, Op::Srl, self.get(rt), self.get(rs)),
            I::Srav { rd, rt, rs } => (rd, Op::Sra, self.get(rt), self.get(rs)),
            I::Lb { rt, base, off } => (rt, Op::Move, self.load(pc, base, off, 1, true)?, Known(0)),
            I::Lbu { rt, base, off } => {
                (rt, Op::Move, self.load(pc, base, off, 1, false)?, Known(0))
            }
            I::Lh { rt, base, off } => (rt, Op::Move, self.load(pc, base, off, 2, true)?, Known(0)),
            I::Lhu { rt, base, off } => {
                (rt, Op::Move, self.load(pc, base, off, 2, false)?, Known(0))
            }
            I::Lw { rt, base, off } => (rt, Op::Move, self.load(pc, base, off, 4, true)?, Known(0)),
            I::Sb { rt, base, off } => return self.store(pc, rt, base, off, 1),
            I::Sh { rt, base, off } => return self.store(pc, rt, base, off, 2),
            I::Sw { rt, base, off } => return self.store(pc, rt, base, off, 4),
            I::Beq { rs, rt, off } => return self.branch(pc, off, rs, rt, |a, b| a == b),
            I::Bne { rs, rt, off } => return self.branch(pc, off, rs, rt, |a, b| a != b),
            I::Blez { rs, off } => return self.branch(pc, off, rs, 0, |a, _| a <= 0),
            I::Bgtz { rs, off } => return self.branch(pc, off, rs, 0, |a, _| a > 0),
            I::Bltz { rs, off } => return self.branch(pc, off, rs, 0, |a, _| a < 0),
            I::Bgez { rs, off } => return self.branch(pc, off, rs, 0, |a, _| a >= 0),
            I::J { target } => return Ok(Some(jump(target))),
            I::Jal { target } => {
                self.set(RA, Known(pc.wrapping_add(8)));
                return Ok(Some(jump(target)));
            }
            I::Jr { rs } => return self.operand(pc, rs).map(Some),
            // JALR with rs == rd is UNPREDICTABLE (MIPS IV ISA, JALR).
            I::Jalr { rd, rs } if rd != rs => {
                let target = self.operand(pc, rs)?;
                self.set(rd, Known(pc.wrapping_add(8)));
                return Ok(Some(target));
            }
            _ => return Err(FlowRefusal::UnmodeledInstruction { pc, word }),
        };
        self.set(rd, op.eval(a, b));
        Ok(None)
    }

    fn branch(
        &self,
        pc: u32,
        off: i16,
        rs: Reg,
        rt: Reg,
        taken: fn(i32, i32) -> bool,
    ) -> Result<Option<u32>, FlowRefusal> {
        // Equal registers compare equal whatever they hold.
        let take = if rs == rt {
            taken(0, 0)
        } else {
            taken(self.operand(pc, rs)? as i32, self.operand(pc, rt)? as i32)
        };
        let target = pc
            .wrapping_add(4)
            .wrapping_add((i32::from(off) << 2) as u32);
        Ok(Some(if take { target } else { pc.wrapping_add(8) }))
    }

    fn access(&self, pc: u32, base: Reg, off: i16, width: u32) -> Result<PhysRange, FlowRefusal> {
        let vaddr = self.operand(pc, base)?.wrapping_add(i32::from(off) as u32);
        if !vaddr.is_multiple_of(width) {
            return Err(FlowRefusal::UnalignedAccess { pc, vaddr });
        }
        direct_mapped_physical_address(vaddr)
            .and_then(|p| PhysRange::new(p, p + width))
            .ok_or(FlowRefusal::UnmappedAccess { pc, vaddr })
    }

    fn load(
        &self,
        pc: u32,
        base: Reg,
        off: i16,
        width: u32,
        signed: bool,
    ) -> Result<FlowValue, FlowRefusal> {
        let range = self.access(pc, base, off, width)?;
        let mut bytes = Vec::with_capacity(4);
        for physical in range.start..range.end {
            let byte = self.memory.get(&physical).copied();
            let byte = byte.or_else(|| self.image.byte(physical).map(FlowByte::Known));
            bytes.push(byte.ok_or(FlowRefusal::UnknownLoad { pc, physical })?);
        }
        let concrete = bytes.iter().try_fold(0u32, |acc, byte| match byte {
            FlowByte::Known(b) => Some(acc << 8 | u32::from(*b)),
            _ => None,
        });
        let unused = 32 - 8 * width;
        Ok(match (concrete, bytes[0]) {
            (Some(raw), _) if signed => FlowValue::Known(((raw << unused) as i32 >> unused) as u32),
            (Some(raw), _) => FlowValue::Known(raw),
            (None, FlowByte::EntryPart { reg, .. }) if bytes == entry_word(reg) => {
                FlowValue::Entry(reg)
            }
            (None, _) => FlowValue::Unknown,
        })
    }

    fn store(
        &mut self,
        pc: u32,
        rt: Reg,
        base: Reg,
        off: i16,
        width: u32,
    ) -> Result<Option<u32>, FlowRefusal> {
        let store = self.access(pc, base, off, width)?;
        if let Some(&protected) = std::iter::once(&self.image.physical)
            .chain(self.protected)
            .find(|protected| protected.overlaps(store))
        {
            return Err(FlowRefusal::ProtectedStore {
                pc,
                store,
                protected,
            });
        }
        let value = self.get(rt);
        for index in 0..width {
            let byte = match value {
                FlowValue::Known(v) => FlowByte::Known((v >> (8 * (width - 1 - index))) as u8),
                FlowValue::Entry(reg) if width == 4 => entry_word(reg)[index as usize],
                _ => FlowByte::Unknown,
            };
            self.memory.insert(store.start + index, byte);
        }
        Ok(None)
    }

    fn finish(self, steps: u32, lowest_sp: u32) -> Result<FlowProof, FlowRefusal> {
        for reg in CALLEE_SAVED {
            let value = self.get(reg);
            if value != self.entry[usize::from(reg)] {
                return Err(FlowRefusal::CalleeSavedClobbered { reg, value });
            }
        }
        let mut effects: Vec<MemoryEffect> = Vec::new();
        for (physical, byte) in self.memory {
            match effects.last_mut() {
                Some(last) if last.range.end == physical => {
                    last.range.end += 1;
                    last.bytes.push(byte);
                }
                _ => effects.push(MemoryEffect {
                    range: PhysRange {
                        start: physical,
                        end: physical + 1,
                    },
                    bytes: vec![byte],
                }),
            }
        }
        Ok(FlowProof {
            steps,
            lowest_sp,
            gprs: self.gprs,
            effects,
        })
    }
}

#[cfg(test)]
mod tests;
