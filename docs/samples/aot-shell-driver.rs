use fn64_cpu_runtime::{BankId, BlockExit, BlockProgram, BlockRun, CodeBank, CodeSpan, CpuException, CpuFault, CpuFaultKind, ExecutionKey, GeneratedBankRunner, GuestPc, InstructionBudget, ProgramError, Rdram, RecompContext};

type ShardRunner = fn(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram) -> BlockRun;

const WORDS_0: &[u32] = &[
    0x03E00008, 0x00000000,
];

const SPANS_0: &[(u32, u32, u32)] = &[
    (0x80000400, 0, 2),
];

pub fn code_bank_0() -> CodeBank {
    let id = BankId::new(0x0000000000000001);
    let spans = SPANS_0.iter().map(|&(va, word_offset, word_len)| {
        let start = word_offset as usize;
        let end = start + word_len as usize;
        CodeSpan::new(id, GuestPc::new(va), WORDS_0[start..end].to_vec()).unwrap()
    }).collect();
    CodeBank::from_spans(id, spans).unwrap().with_dynamic_turns()
}

const SHARDS_0: &[(u32, u32, ShardRunner)] = &[
];

#[inline(never)]
#[allow(unused_variables, unused_mut)]
pub fn run_rom_bank_0(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {
    let pc = entry.pc.get();
    if let Ok(index) = SHARDS_0.binary_search_by(|&(start, end, _)| {
        if pc < start {
            std::cmp::Ordering::Greater
        } else if pc >= end {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    }) {
        return (SHARDS_0[index].2)(entry, budget, ctx, mem);
    }
    BlockRun::new(BlockExit::Fault(CpuFault { at: entry, kind: CpuFaultKind::UnmappedPc { bank_start: 0x80000400, bank_end: 0x80000408 } }), 0)
}

pub fn register_run_rom_bank_0(program: &mut BlockProgram, code: CodeBank) -> Result<(), ProgramError> {
    program.register(code, GeneratedBankRunner::new(BankId::new(0x0000000000000001), run_rom_bank_0))
}

const WORDS_1: &[u32] = &[
    0x03E00008, 0x00000000,
];

const SPANS_1: &[(u32, u32, u32)] = &[
    (0x80100000, 0, 2),
];

pub fn code_bank_1() -> CodeBank {
    let id = BankId::new(0x0000000000000002);
    let spans = SPANS_1.iter().map(|&(va, word_offset, word_len)| {
        let start = word_offset as usize;
        let end = start + word_len as usize;
        CodeSpan::new(id, GuestPc::new(va), WORDS_1[start..end].to_vec()).unwrap()
    }).collect();
    CodeBank::from_spans(id, spans).unwrap().with_dynamic_turns()
}

const SHARDS_1: &[(u32, u32, ShardRunner)] = &[
];

#[inline(never)]
#[allow(unused_variables, unused_mut)]
pub fn run_rom_bank_1(entry: ExecutionKey, budget: InstructionBudget, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {
    let pc = entry.pc.get();
    if let Ok(index) = SHARDS_1.binary_search_by(|&(start, end, _)| {
        if pc < start {
            std::cmp::Ordering::Greater
        } else if pc >= end {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    }) {
        return (SHARDS_1[index].2)(entry, budget, ctx, mem);
    }
    BlockRun::new(BlockExit::Fault(CpuFault { at: entry, kind: CpuFaultKind::UnmappedPc { bank_start: 0x80100000, bank_end: 0x80100008 } }), 0)
}

pub fn register_run_rom_bank_1(program: &mut BlockProgram, code: CodeBank) -> Result<(), ProgramError> {
    program.register(code, GeneratedBankRunner::new(BankId::new(0x0000000000000002), run_rom_bank_1))
}


fn stage_overlays() {
    const ARTIFACT: fn64_cpu_runtime::ProgramArtifactIdentity = fn64_cpu_runtime::ProgramArtifactIdentity::new([22, 182, 8, 1, 240, 153, 53, 14, 188, 125, 214, 13, 16, 252, 62, 117, 51, 237, 165, 248, 145, 100, 189, 51, 120, 15, 41, 52, 65, 16, 17, 66]);
    fn64_abi::recompiled::stage_generated_overlays_v1(fn64_abi::recompiled::GeneratedOverlaysV1 {
        resident: fn64_abi::recompiled::GeneratedBankV1 { code: code_bank_0(), runner: run_rom_bank_0, artifact: ARTIFACT, origin: fn64_cpu_runtime::CodeOrigin::ProvenResident },
        images: vec![
            fn64_abi::recompiled::GeneratedBankV1 { code: code_bank_1(), runner: run_rom_bank_1, artifact: ARTIFACT, origin: fn64_cpu_runtime::CodeOrigin::ProvenOverlay },
        ],
        resident_gaps: vec![],
    });
}

const _: () = assert!(matches!(fn64_shell_play::ENGINE_REVISION, b"0123abcd"), "generator and shell revisions differ");

fn program() -> fn64_shell_play::GeneratedProgram {
    stage_overlays();
    fn64_shell_play::GeneratedProgram {
        timing_revision: fn64_shell_play::TimingRevision::Block,
        rom_digest: [7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7],
        code: code_bank_0(),
        runner: run_rom_bank_0,
        artifact: fn64_cpu_runtime::ProgramArtifactIdentity::new([22, 182, 8, 1, 240, 153, 53, 14, 188, 125, 214, 13, 16, 252, 62, 117, 51, 237, 165, 248, 145, 100, 189, 51, 120, 15, 41, 52, 65, 16, 17, 66]),
    }
}

fn main() {
    fn64_shell_play::run_native([7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7], fn64_shell_play::NativeCode::ResidentAndOverlays, program);
}
