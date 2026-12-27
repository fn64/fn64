//! Bounded o32 evaluation. A path owns its register file, spills and delayed
//! control flow. A call yields exactly one argument tuple after its slot.
use super::*;
use fn64_cpu_runtime::decoder::Instruction::{self, *};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum Value {
    #[default]
    Unknown,
    Word(u32),
    Frame(i32),
    SavedByte(u32),
    Link,
}
use Value::*;

impl Value {
    pub(super) fn word(self) -> Option<u32> {
        if let Word(x) = self {
            Some(x)
        } else {
            None
        }
    }

    fn offset(self, n: i16) -> Option<Self> {
        match self {
            Frame(i) => Some(Frame(i.checked_add(i32::from(n))?)),
            Word(x) => Some(Word(x.checked_add_signed(i32::from(n))?)),
            Unknown => Some(Unknown),
            _ => None,
        }
    }
}

pub(super) struct Path<'a> {
    pub image: &'a Image<'a>,
    pub pc: u32,
    regs: [Value; 32],
    stack: BTreeMap<i32, Value>,
    pub reads: Vec<u32>,
    pub writes: BTreeMap<u32, Value>,
    pub saved_byte: Option<u32>,
    pub restored_byte: Option<u32>,
    remaining: usize,
    poll_entries: BTreeMap<u32, [Value; 32]>,
}

impl<'a> Path<'a> {
    pub fn new(image: &'a Image<'a>, pc: u32, args: &[u32], remaining: usize) -> Self {
        let mut regs = [Unknown; 32];
        regs[0] = Word(0);
        regs[29] = Frame(0);
        regs[31] = Link;
        for (slot, &arg) in regs[4..8].iter_mut().zip(args) {
            *slot = Word(arg);
        }
        Self {
            image,
            pc,
            regs,
            stack: BTreeMap::new(),
            reads: vec![],
            writes: BTreeMap::new(),
            saved_byte: None,
            restored_byte: None,
            poll_entries: BTreeMap::new(),
            remaining,
        }
    }
    pub fn reg(&self, r: u8) -> Value {
        self.regs[r as usize]
    }
    pub fn arg(&self, n: u8) -> Option<Value> {
        if n < 4 {
            return Some(self.reg(n + 4));
        }
        let Frame(index) = self.reg(29).offset(i16::from(n) * 4)? else {
            return None;
        };
        self.stack.get(&index).copied()
    }
    pub fn clobber(&mut self) {
        self.regs[1..16].fill(Unknown);
        self.regs[24..28].fill(Unknown);
        self.regs[31] = Unknown;
        self.stack.retain(|_, value| *value == Link);
    }
    fn plain(&mut self, ins: Instruction) -> Option<()> {
        let reg = |r| self.reg(r);
        let word = |r| reg(r).word();
        let binary = |a, b, op: fn(u32, u32) -> u32| {
            word(a)
                .zip(word(b))
                .map_or(Unknown, |(a, b)| Word(op(a, b)))
        };
        let (dest, value) = match ins {
            Nop | Mult { .. } => return Some(()),
            Mfhi { rd } => (rd, Unknown),
            Lui { rt, imm } => (rt, Word(u32::from(imm) << 16)),
            Addiu { rt, rs: 0, imm } => (rt, Word(imm as u32)),
            Addiu { rt, rs, imm } => (rt, reg(rs).offset(imm)?),
            Ori { rt, rs, imm } => (rt, Word(word(rs)? | u32::from(imm))),
            Andi { rt, rs, imm } => (rt, Word(word(rs)? & u32::from(imm))),
            Sltiu { rt, rs, imm } => (rt, Word(u32::from(word(rs)? < imm as u32))),
            Addu { rd, rs, rt: 0 } | Or { rd, rs, rt: 0 } => (rd, reg(rs)),
            Addu { rd, rs, rt } => (
                rd,
                match word(rs).zip(word(rt)) {
                    Some((a, b)) => Word(a.checked_add(b)?),
                    None => Unknown,
                },
            ),
            Subu { rd, rs, rt } => (rd, binary(rs, rt, u32::wrapping_sub)),
            Or { rd, rs, rt } => (rd, binary(rs, rt, |a, b| a | b)),
            Slt { rd, rs, rt } => (
                rd,
                binary(rs, rt, |a, b| u32::from((a as i32) < (b as i32))),
            ),
            Sltu { rd, rs, rt } => (rd, binary(rs, rt, |a, b| u32::from(a < b))),
            Sll { rd, rt, sa } => (
                rd,
                match word(rt) {
                    Some(x) => Word(x.checked_mul(1 << sa)?),
                    None => Unknown,
                },
            ),
            Srl { rd, rt, sa } => (rd, word(rt).map_or(Unknown, |x| Word(x >> sa))),
            Sra { rd, rt, sa } => (
                rd,
                word(rt).map_or(Unknown, |x| Word(((x as i32) >> sa) as u32)),
            ),
            Sw { rt, base, off } => {
                let value = reg(rt);
                match reg(base).offset(off)? {
                    Frame(k) if k < 0 && k % 4 == 0 => {
                        self.stack.insert(k, value);
                    }
                    Word(a) if a % 4 == 0 => {
                        self.writes.insert(a, value);
                    }
                    _ => return None,
                }
                return Some(());
            }
            Lw { rt, base, off } => {
                let val = match reg(base).offset(off)? {
                    Frame(k) => self.stack.get(&k).copied().unwrap_or_default(),
                    Word(a) => {
                        self.reads.push(a);
                        self.writes
                            .get(&a)
                            .copied()
                            .unwrap_or_else(|| self.image.word(a).map_or(Unknown, Word))
                    }
                    _ => return None,
                };
                (rt, val)
            }
            Lbu { rt, base, off } => {
                let addr = reg(base).offset(off)?.word()?;
                if self.saved_byte.replace(addr).is_some() {
                    return None;
                }
                (rt, SavedByte(addr))
            }
            Sb { rt, base, off } => {
                let addr = reg(base).offset(off)?.word()?;
                if reg(rt) != SavedByte(addr) || self.restored_byte.replace(addr).is_some() {
                    return None;
                }
                return Some(());
            }
            _ => return None,
        };
        if dest != 0 {
            self.regs[dest as usize] = value;
        }
        Some(())
    }
    /// At a polling backedge only the o32 preserved registers can carry
    /// selector data across the call at the loop head. Require a fixed point
    /// for those registers and discard volatile values on the exit edge.
    pub fn next(&mut self, polling: bool) -> Option<Event> {
        loop {
            self.remaining = self.remaining.checked_sub(1)?;
            let pc = self.pc;
            let w = self.image.code(pc)?;
            let ins = decode(w);
            let target = ((pc + 4) & 0xf000_0000) | ((w & 0x03ff_ffff) << 2);
            let mut poll_exit = false;
            let mut branch = |off: i16, take: Option<bool>| -> Option<u32> {
                let dest = (pc + 4).checked_add_signed(4 * i32::from(off))?;
                match take {
                    Some(true) => Some(dest),
                    Some(false) => Some(pc + 8),
                    None if polling && off < 0 && self.image.word(pc + 4) == Some(0) => {
                        let prior = self.poll_entries.get(&dest)?;
                        if prior[16..24] != self.regs[16..24] || prior[28..31] != self.regs[28..31]
                        {
                            return None;
                        }
                        poll_exit = true;
                        Some(pc + 8)
                    }
                    _ => None,
                }
            };
            let mut event = None;
            self.pc = match ins {
                J { .. } => target,
                Jal { .. } => {
                    if !self.image.call(pc, target) {
                        return None;
                    }
                    if polling {
                        self.poll_entries.insert(pc, self.regs);
                    }
                    event = Some(Event::Call(pc, target));
                    self.regs[31] = Word(pc + 8);
                    pc + 8
                }
                Jalr { rd: 31, rs } => {
                    event = Some(Event::Callback(self.reg(rs).word()?));
                    self.regs[31] = Word(pc + 8);
                    pc + 8
                }
                Jr { rs: 31 } if self.reg(31) == Link => {
                    event = Some(Event::Return);
                    pc + 8
                }
                Beq { rs, rt, off } | Bne { rs, rt, off } => {
                    let take = self
                        .reg(rs)
                        .word()
                        .zip(self.reg(rt).word())
                        .map(|(x, y)| (x == y) == matches!(ins, Beq { .. }));
                    branch(off, take)?
                }
                Blez { rs, off } => branch(off, Some(self.reg(rs).word()? as i32 <= 0))?,
                _ => {
                    self.plain(ins)?;
                    self.pc += 4;
                    continue;
                }
            };
            self.plain(decode(self.image.code(pc + 4)?))?;
            if poll_exit {
                self.clobber()
            }
            if matches!(event, Some(Event::Return)) && self.reg(29) != Frame(0) {
                return None;
            }
            if let Some(e) = event {
                return Some(e);
            }
        }
    }
}
#[derive(Debug)]
pub(super) enum Event {
    Call(u32, u32),
    Callback(u32),
    Return,
}
