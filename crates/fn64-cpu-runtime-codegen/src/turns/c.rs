//! Opt-in C99 operations for live resident and fixed turns on the Block clock.
use super::{TurnBank, TurnBlock};
use crate::{branch_target, DenseBankShardInput, LinkCallLowering};
use fn64_cpu_runtime::{
    c_turn::{Kind, CHECK_NEXT, NEEDS_COP1},
    cpi, decode, Instruction,
};
use std::{fmt::Write, ops::Range};

pub struct CShard {
    pub words: Range<usize>,
    pub source: String,
    pub wrapper: String,
    pub descriptor: String,
}

pub const C_FLAGS: &[&str] = &[
    "-std=c99",
    "-O2",
    "-ffreestanding",
    "-funwind-tables",
    "--no-default-config",
    "-c",
];

const HEADER: &str = r#"
#ifndef C_FIXED_TURN_INCLUDED
#define C_FIXED_TURN_INCLUDED
#include <stdint.h>
typedef struct { uint32_t through; uint8_t own, writes, prohibited, checked; } fn64_cost;
typedef struct { uint64_t value; uint32_t dest, kind; } fn64_effect;
static inline uint64_t sx(uint32_t x) {
    return (uint64_t)(x ^ 0x80000000u) - UINT64_C(0x80000000);
}
static inline uint64_t ordered(uint64_t x) { return x ^ (UINT64_C(1) << 63); }
static inline uint64_t asr(uint64_t t, unsigned n) {
    uint64_t mask = 0 - (t >> 63);
    return ((t ^ mask) >> n) ^ mask;
}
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
            output.push(emit(&name, bank, base, words, &code, Some(&table)));
        }
        Ok(output)
    }
}

/// Live dense code reaches every word and checks it at execution time.
pub fn resident(
    input: &DenseBankShardInput<'_>,
    after_transfer: bool,
    calls: LinkCallLowering<'_>,
) -> Result<CShard, String> {
    if !input.verify_live_words
        || calls != LinkCallLowering::RuntimeResolved
        || fn64_runtime::TimingRevision::PLAY != fn64_runtime::TimingRevision::Block
    {
        return Err("C residents require live Block-clock code and runtime-resolved calls".into());
    }
    let base = input.shard_vram_start;
    let words = input.words;
    let extent = input.artifact_vram_start..input.artifact_vram_end;
    if words.is_empty()
        || [
            input.image_vram_start,
            input.image_vram_end,
            extent.start,
            extent.end,
            base,
        ]
        .iter()
        .any(|x| x % 4 != 0)
        || extent.start < input.image_vram_start
        || extent.end > input.image_vram_end
        || base < extent.start
        || words.len() > extent.end.saturating_sub(base) as usize / 4
    {
        return Err("invalid resident C shard geometry".into());
    }
    let last = words.len() - 1;
    if decode(words[last]).has_delay_slot()
        && input.delay_lookahead.is_none()
        && !(if last == 0 {
            after_transfer
        } else {
            decode(words[last - 1]).has_delay_slot()
        })
    {
        return Err(format!(
            "missing architectural delay word at {:#010X}",
            base + last as u32 * 4
        ));
    }
    let bank = TurnBank {
        bank: input.bank,
        extent,
        calls,
    };
    let mut code = words.to_vec();
    code.extend(input.delay_lookahead);
    Ok(emit(input.name, &bank, base, 0..words.len(), &code, None))
}

fn emit(
    name: &str,
    bank: &TurnBank<'_>,
    base: u32,
    words: Range<usize>,
    code: &[u32],
    table: Option<&[u16]>,
) -> CShard {
    let mut source = HEADER.to_owned();
    writeln!(
        source,
        "#define C_TURN_MISS_CYCLES {}",
        cpi::ICACHE_MISS_CYCLES
    )
    .unwrap();
    source.push_str(include_str!("hot.h"));
    source.push_str("#endif\n");
    let (decl, entries) = if let Some(table) = table {
        writeln!(
            source,
            "const uint16_t c_{name}_turns[] = {{ {} }};",
            numbers(table)
        )
        .unwrap();
        (
            format!("static c_{name}_turns: [u16; {}];", table.len()),
            format!("Entries::Fixed(&c_{name}_turns)"),
        )
    } else {
        (String::new(), format!("Entries::Resident({})", words.len()))
    };
    let stalls = cpi::cumulative_static_stalls(code.iter().copied());

    writeln!(
        source,
        "const uint32_t c_{name}_words[] = {{ {} }};",
        numbers(code)
    )
    .unwrap();

    let ops: Vec<_> = code
        .iter()
        .enumerate()
        .map(|(i, &word)| operation(decode(word), base + 4 * i as u32))
        .collect();
    writeln!(source, "const fn64_cost c_{name}_costs[] = {{").unwrap();
    let mut runs = vec![0u8; ops.len()];
    for i in (0..words.len()).rev() {
        if matches!(ops[i], Operation::Write(..)) {
            runs[i] = runs.get(i + 1).copied().unwrap_or(0).saturating_add(1);
        }
    }
    for (i, &word) in code.iter().enumerate() {
        let own = u8::try_from(cpi::own_stall(word)).unwrap();
        let prohibited = u8::from(decode(word).is_prohibited_in_delay_slot());
        let checked = u8::from(matches!(ops[i], Operation::Checked));
        writeln!(
            source,
            "{{{},{own},{},{prohibited},{checked}}},",
            stalls[i], runs[i]
        )
        .unwrap();
    }
    source.push_str("};\n");
    writeln!(source, "fn64_effect c_{name}(uint32_t i, uint64_t *regs, uint32_t cond, uint32_t limit) {{ switch(i) {{").unwrap();
    let reg = |r: u32| {
        if r == 0 {
            "UINT64_C(0)".to_owned()
        } else {
            format!("regs[{}]", r - 1)
        }
    };
    for (index, op) in ops.iter().enumerate() {
        let word = code[index];
        let s = reg(word >> 21 & 31);
        let t = reg(word >> 16 & 31);
        writeln!(source, "case {index}: {{ uint64_t s={s}, t={t};").unwrap();
        match op {
            Operation::Checked => source.push_str("__builtin_trap();\n"),
            Operation::Stop(effect) => writeln!(source, "return {effect};").unwrap(),
            Operation::Write(rd, value) => {
                if table.is_none() && decode(word).is_64_bit_operation() {
                    writeln!(
                        source,
                        "if (!limit) return {};",
                        effect("0", 0, Kind::Checked)
                    )
                    .unwrap();
                }
                if *rd != 0 {
                    writeln!(source, "regs[{}]={value};", rd - 1).unwrap();
                }
                let count = format!("{}u-i", index + 1);
                let result = effect(&count, 0, Kind::Write);
                if matches!(ops.get(index + 1), Some(Operation::Write(..))) {
                    writeln!(source, "if ({count} >= limit) return {result};").unwrap();
                } else {
                    writeln!(source, "return {result};").unwrap();
                }
            }
        }
        source.push_str("}\n");
    }
    source.push_str("default: __builtin_trap(); } }\n");
    let fixed = if table.is_some() {
        format!("c_{name}_turns")
    } else {
        "0".to_owned()
    };
    let fast = if table.is_none() {
        short_entry(name, base, &code[..words.len()], &ops)
    } else {
        String::new()
    };
    writeln!(source, "void c_{name}_hot(fn64_hot *h) {{ {fast} run_hot(h, {base}u, {}, c_{name}_words, c_{name}_costs, {fixed}, c_{name}, {}); }}", words.len(), code.len()).unwrap();
    let descriptor = format!(
        r#"
#[allow(non_upper_case_globals)]
pub static {name}: fn64_cpu_runtime::c_turn::Shard<'static> = {{
    use fn64_cpu_runtime::c_turn::{{Cost, Effect, Entries, Hot, Shard}};
    unsafe extern "C-unwind" {{ fn c_{name}_hot(state: *mut Hot); }}
    unsafe extern "C" {{
        static c_{name}_words: [u32; {n}];
        static c_{name}_costs: [Cost; {n}];
        {decl}
        safe fn c_{name}(i: u32, regs: &mut [u64;31], cond: u32, limit:u32) -> Effect;
    }}
    // SAFETY: the paired C unit defines these immutable arrays at the exact
    // lengths above. Hot is built by the runtime for a synchronous call.
    // C uses only the 31 GPRs, bounded RAM and clock/journal cells during it.
    unsafe {{ Shard {{
        bank: BankId::new({id}), extent: {lo}..{hi}, base: {base},
        hot: |h| c_{name}_hot(h), words: &c_{name}_words, costs: &c_{name}_costs, entries: {entries},
        operation: c_{name},
    }} }}
}};
"#,
        n = code.len(),
        id = bank.bank.get(),
        lo = bank.extent.start,
        hi = bank.extent.end
    );
    let wrapper = format!(
        r#"
pub fn {name}(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {{
    {descriptor}
    {name}.run(entry, budget, ctx, mem)
}}
"#
    );
    CShard {
        words,
        source,
        wrapper,
        descriptor,
    }
}

// A short dense shard often consists of one basic block. Give clang the
// constant indices for that entry. Budget tails, local edges and interior
// entries use the shared loop, with the same operation and memory helpers.
fn short_entry(name: &str, base: u32, code: &[u32], ops: &[Operation]) -> String {
    let n = code.len();
    let Some(branch) = n.checked_sub(2) else {
        return String::new();
    };
    let pc = base + branch as u32 * 4;
    let instr = decode(code[branch]);
    let memory = |i: usize| {
        matches!(
            code[i] >> 26,
            32 | 33 | 35 | 36 | 37 | 39 | 40 | 41 | 43 | 55 | 63
        )
    };
    let plain = |i| matches!(ops[i], Operation::Write(..)) || memory(i);
    if base < 0x8000_0000
        || n > 16
        || !matches!(ops[branch], Operation::Stop(_))
        || matches!(code[branch] >> 26, 16 | 17)
        || branch_target(&instr, pc).is_some_and(|to| (base..pc + 8).contains(&to))
        || !(0..branch).all(plain)
        || !plain(branch + 1)
        || code[..branch]
            .iter()
            .any(|w| matches!(w >> 26, 40 | 41 | 43 | 63))
    {
        return String::new();
    }
    let mut body = format!(
        "if (h->pc == {base}u && h->budget >= {n} && h->len >= {end}u && unchanged(h->ram, {}u, c_{name}_words, {n})) {{\n",
        base.wrapping_sub(0x8000_0000), end = (pc+8).wrapping_sub(0x8000_0000)
    );
    let mut i = 0;
    while i < branch {
        if memory(i) {
            let word = code[i];
            writeln!(
                body,
                "{{ int a = access_kseg0(h, {word}u, {i}); if (!a) return;"
            )
            .unwrap();
            i += 1;
            writeln!(body, "h->prefix = {i};").unwrap();
            body.push_str("}\n");
        } else {
            let start = i;
            while i < branch && !memory(i) {
                i += 1;
            }
            writeln!(
                body,
                "c_{name}({start}, h->regs, h->cond, {}); h->prefix = {i};",
                i - start
            )
            .unwrap();
        }
    }
    writeln!(
        body,
        "fn64_effect edge = c_{name}({branch}, h->regs, h->cond, 1);"
    )
    .unwrap();
    body.push_str("if (edge.kind != ANNUL) {\n");
    if memory(branch + 1) {
        body.push_str("uint64_t old = reg(h->regs, edge.dest);\n");
    }
    writeln!(
        body,
        "if (edge.dest) h->regs[edge.dest - 1] = sx({}u);",
        pc + 8
    )
    .unwrap();
    if memory(branch + 1) {
        writeln!(body, "if (!access_kseg0(h, {}u, {branch})) {{ if (edge.dest) h->regs[edge.dest - 1] = old; return; }}", code[branch+1]).unwrap();
    } else {
        writeln!(body, "c_{name}({}, h->regs, h->cond, 1);", branch + 1).unwrap();
    }
    writeln!(
        body,
        "}} else if (edge.dest) h->regs[edge.dest - 1] = sx({}u);",
        pc + 8
    )
    .unwrap();
    writeln!(body, "h->prefix = {n}; h->exit = edge; return; }}").unwrap();
    body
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

enum Operation {
    Checked,
    Write(u8, String),
    Stop(String),
}

fn operation(instr: Instruction, pc: u32) -> Operation {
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
        Sra { rd, sa, .. } => (rd, format!("sx(asr(t, {sa}))")),
        Srav { rd, .. } => (rd, "sx(asr(t, s & 31))".into()),
        Dsra { rd, sa, .. } => (rd, format!("asr(t, {sa})")),
        Dsra32 { rd, sa, .. } => (rd, format!("asr(t, {})", sa + 32)),
        Dsrav { rd, .. } => (rd, "asr(t, s & 63)".into()),
        Srl { rd, sa, .. } => (rd, format!("sx((uint32_t)t >> {sa})")),
        Sllv { rd, .. } => (rd, "sx(t << (s & 31))".into()),
        Srlv { rd, .. } => (rd, "sx((uint32_t)t >> (s & 31))".into()),
        Dsll { rd, sa, .. } => (rd, format!("t << {sa}")),
        Dsrl { rd, sa, .. } => (rd, format!("t >> {sa}")),
        Dsll32 { rd, sa, .. } => (rd, format!("t << {}", sa + 32)),
        Dsrl32 { rd, sa, .. } => (rd, format!("t >> {}", sa + 32)),
        Dsllv { rd, .. } => (rd, "t << (s & 63)".into()),
        Dsrlv { rd, .. } => (rd, "t >> (s & 63)".into()),
        Jr { .. } => return Operation::Stop(effect("s", 0, Kind::Jump)),
        Jalr { rd, .. } => return Operation::Stop(effect("s", rd, Kind::JumpLink)),
        _ if branch_target(&instr, pc).is_some() => return Operation::Stop(branch(instr, pc)),
        _ => return Operation::Checked,
    };
    Operation::Write(dest, value)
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
        Bc1t { .. } | Bc1tl { .. } => "cond & 1",
        Bc1f { .. } | Bc1fl { .. } => "!(cond & 1)",
        Bc0t { .. } | Bc0tl { .. } => "cond & 2",
        Bc0f { .. } | Bc0fl { .. } => "!(cond & 2)",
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
        Kind::Fallthrough
    };
    format!(
        "({condition}) ? {} : {}",
        effect(&target.to_string(), dest, taken),
        effect(&pc.wrapping_add(8).to_string(), dest, missed)
    )
}
