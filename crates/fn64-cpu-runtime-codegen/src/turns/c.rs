//! Opt-in C99 operations for live fixed turns on the Block clock.
use super::{TurnBank, TurnBlock};
use crate::{branch_target, LinkCallLowering};
use fn64_cpu_runtime::{
    c_turn::{Kind, CHECK_NEXT, NEEDS_COP1},
    decode, Instruction,
};
use std::{fmt::Write, ops::Range};

pub struct CShard {
    pub words: Range<usize>,
    pub source: String,
    pub wrapper: String,
}

pub const C_FLAGS: &[&str] = &["-std=c99", "-O2", "-c"];

const HEADER: &str = r#"
#ifndef C_FIXED_TURN_INCLUDED
#define C_FIXED_TURN_INCLUDED
#include <stdint.h>
#include <stdlib.h>
typedef struct { uint64_t value; uint32_t dest, kind; } fn64_effect;
static inline uint64_t sx(uint32_t x) {
    return (uint64_t)(x ^ 0x80000000u) - UINT64_C(0x80000000);
}
static inline uint64_t ordered(uint64_t x) { return x ^ (UINT64_C(1) << 63); }
#endif
"#;

impl TurnBlock<'_> {
    pub fn emit_c(
        &self,
        bank: &TurnBank<'_>,
        target_words: usize,
        mut name: impl FnMut(usize) -> String,
    ) -> Result<Vec<CShard>, String> {
        if fn64_runtime::TimingRevision::PLAY != fn64_runtime::TimingRevision::Block
            || bank.calls != LinkCallLowering::RuntimeResolved
        {
            return Err("C turns require the Block clock and runtime-resolved calls".into());
        }
        let end = u32::try_from(self.words.len())
            .ok()
            .and_then(|n| n.checked_mul(4))
            .and_then(|n| self.start_va.checked_add(n));
        if self.start_va % 4 != 0
            || bank.extent.start % 4 != 0
            || bank.extent.end % 4 != 0
            || self.start_va < bank.extent.start
            || end.is_none_or(|end| end > bank.extent.end)
        {
            return Err("invalid C shard geometry".into());
        }
        let layout = self.layout();
        let mut output = Vec::new();
        for words in layout.shards(target_words) {
            let name = name(output.len());
            let base = self.start_va + 4 * words.start as u32;
            let turns = layout.turns_within(&words);
            let table: Vec<_> = turns
                .iter()
                .map(|t| {
                    u16::from(t.words)
                        | u16::from(t.needs_cop1) * NEEDS_COP1
                        | u16::from(t.checks_next) * CHECK_NEXT
                })
                .collect();
            let mut code = self.words[words.clone()].to_vec();
            if words.end == self.words.len() {
                code.extend(self.next_word);
            }
            let mut source = HEADER.to_owned();
            writeln!(
                source,
                "const uint16_t c_{name}_turns[] = {{ {} }};",
                numbers(&table)
            )
            .unwrap();
            writeln!(
                source,
                "const uint32_t c_{name}_words[] = {{ {} }};",
                numbers(&code)
            )
            .unwrap();
            writeln!(source, "fn64_effect c_{name}(uint32_t i, uint64_t s, uint64_t t, uint32_t fp) {{ switch(i) {{").unwrap();
            for (index, &word) in code.iter().enumerate() {
                let op = operation(decode(word), base + 4 * index as u32);
                writeln!(source, "case {index}: return {op};").unwrap();
            }
            source.push_str("default: abort(); } }\n");
            let wrapper = format!(
                r#"
pub fn {name}(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {{
    use fn64_cpu_runtime::c_turn::{{Effect, Shard}};
    unsafe extern "C" {{
        static c_{name}_words: [u32; {n}];
        static c_{name}_turns: [u16; {m}];
        fn c_{name}(i: u32, s: u64, t: u64, fp: u32) -> Effect;
    }}
    // SAFETY: the paired C unit defines these immutable arrays at the exact
    // lengths above and returns a repr(C) effect by value without pointers.
    unsafe {{ Shard {{
        bank: BankId::new({id}), extent: {lo}..{hi}, base: {base},
        words: &c_{name}_words, turns: &c_{name}_turns,
        operation: |i,s,t,fp| c_{name}(i,s,t,fp),
    }} }}.run(entry, budget, ctx, mem)
}}
"#,
                n = code.len(),
                m = table.len(),
                id = bank.bank.get(),
                lo = bank.extent.start,
                hi = bank.extent.end
            );
            output.push(CShard {
                words,
                source,
                wrapper,
            });
        }
        Ok(output)
    }
}

fn numbers<T: ToString>(values: &[T]) -> String {
    values
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn effect(value: &str, dest: u8, kind: Kind) -> String {
    format!("(fn64_effect){{{value},{dest},{}}}", kind as u32)
}

fn operation(instr: Instruction, pc: u32) -> String {
    use Instruction::*;
    let (dest, value) = match instr {
        Nop => (0, "0".into()),
        Addiu { rt, imm, .. } => (rt, format!("sx(s + {}u)", imm as u32)),
        Daddiu { rt, imm, .. } => (rt, format!("s + UINT64_C({})", imm as u64)),
        Lui { rt, imm } => (rt, format!("sx({}u)", (imm as u32) << 16)),
        Andi { rt, imm, .. } => (rt, format!("s & {imm}u")),
        Ori { rt, imm, .. } => (rt, format!("s | {imm}u")),
        Xori { rt, imm, .. } => (rt, format!("s ^ {imm}u")),
        Slti { rt, imm, .. } => (
            rt,
            format!("ordered(s) < ordered(UINT64_C({}))", imm as u64),
        ),
        Sltiu { rt, imm, .. } => (rt, format!("s < UINT64_C({})", imm as u64)),
        Addu { rd, .. } => (rd, "sx(s + t)".into()),
        Subu { rd, .. } => (rd, "sx(s - t)".into()),
        Daddu { rd, .. } => (rd, "s + t".into()),
        Dsubu { rd, .. } => (rd, "s - t".into()),
        And { rd, .. } => (rd, "s & t".into()),
        Or { rd, .. } => (rd, "s | t".into()),
        Xor { rd, .. } => (rd, "s ^ t".into()),
        Nor { rd, .. } => (rd, "~(s | t)".into()),
        Slt { rd, .. } => (rd, "ordered(s) < ordered(t)".into()),
        Sltu { rd, .. } => (rd, "s < t".into()),
        Sll { rd, sa, .. } => (rd, format!("sx(t << {sa})")),
        Srl { rd, sa, .. } => (rd, format!("sx((uint32_t)t >> {sa})")),
        Sllv { rd, .. } => (rd, "sx(t << (s & 31))".into()),
        Srlv { rd, .. } => (rd, "sx((uint32_t)t >> (s & 31))".into()),
        Dsll { rd, sa, .. } => (rd, format!("t << {sa}")),
        Dsrl { rd, sa, .. } => (rd, format!("t >> {sa}")),
        Dsll32 { rd, sa, .. } => (rd, format!("t << {}", sa + 32)),
        Dsrl32 { rd, sa, .. } => (rd, format!("t >> {}", sa + 32)),
        Dsllv { rd, .. } => (rd, "t << (s & 63)".into()),
        Dsrlv { rd, .. } => (rd, "t >> (s & 63)".into()),
        Jr { .. } => return effect("s", 0, Kind::Jump),
        Jalr { rd, .. } => return effect("s", rd, Kind::JumpLink),
        _ if branch_target(&instr, pc).is_some() => return branch(instr, pc),
        _ => return effect("0", 0, Kind::Checked),
    };
    effect(&value, dest, Kind::Write)
}

fn branch(instr: Instruction, pc: u32) -> String {
    use Instruction::*;
    let target = branch_target(&instr, pc).unwrap();
    let condition = match instr {
        J { .. } | Jal { .. } => "1",
        Beq { .. } | Beql { .. } => "s == t",
        Bne { .. } | Bnel { .. } => "s != t",
        Blez { .. } | Blezl { .. } => "!s || (s >> 63)",
        Bgtz { .. } | Bgtzl { .. } => "s && !(s >> 63)",
        Bltz { .. } | Bltzl { .. } | Bltzal { .. } | Bltzall { .. } => "s >> 63",
        Bgez { .. } | Bgezl { .. } | Bgezal { .. } | Bgezall { .. } => "!(s >> 63)",
        Bc1t { .. } | Bc1tl { .. } => "fp",
        Bc1f { .. } | Bc1fl { .. } => "!fp",
        // Unadmitted words can occur in a shard's table.
        _ => return effect("0", 0, Kind::Checked),
    };
    let link = matches!(
        instr,
        Jal { .. } | Bltzal { .. } | Bgezal { .. } | Bltzall { .. } | Bgezall { .. }
    );
    let dest = if link { 31 } else { 0 };
    let taken = if link {
        Kind::Call
    } else if target == pc && matches!(instr, J { .. } | Beq { rs: 0, rt: 0, .. }) {
        Kind::Yield
    } else {
        Kind::Transfer
    };
    let missed = if instr.is_branch_likely() {
        Kind::Annul
    } else {
        Kind::Transfer
    };
    format!(
        "({condition}) ? {} : {}",
        effect(&target.to_string(), dest, taken),
        effect(&pc.wrapping_add(8).to_string(), dest, missed)
    )
}
