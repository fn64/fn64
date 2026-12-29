// Shared by the test process and the compiled runners. The transfer uses
// -8(a0), so BadVAddr must name the effective address, including its low bits.
fn check_cop1_faults(
    words: &[u32],
    mut execute: impl FnMut(ExecutionKey, InstructionBudget, &mut RecompContext, &mut Rdram),
) {
    const CU1: u32 = 1 << 29;
    const EXL: u32 = 2;
    let slot = words[0] == 0x03e0_0008;
    let op = words[usize::from(slot)] >> 26;
    let width = if op == 0x31 || op == 0x39 { 4 } else { 8 };
    let address_code = if op == 0x31 || op == 0x35 { 4 } else { 5 };
    for base in [0xffff_ffff_8000_2000, MAPPED, 0x0000_0001_0040_0000] {
        for status in [CU1, 0, CU1 | EXL, EXL] {
            let usable = status & CU1 != 0;
            let nested = status & EXL != 0;
            for offset in u64::from(usable)..width {
                let addr = base + offset;
                let mut ctx = context(status, [addr + 8, 0, 0, 0]);
                ctx.cop0_epc = 0xffff_ffff_8000_8000;
                if slot {
                    ctx.cop0_cause &= !(1 << 31);
                }
                ctx.set_d_bits(2, 0x1234_5678_9abc_def0);
                let before = ctx.evidence_snapshot_v1();
                let mut storage = vec![0x5a; 0x4000];
                for (i, &word) in words.iter().enumerate() {
                    Rdram::new(&mut storage).store_w(0xffff_ffff_8000_1000 + 4 * i as u64, word);
                }
                let original = storage.clone();
                fn64_cpu_runtime::cpi::reset_icache();
                fn64_cpu_runtime::cpi::block_fetch_cost(VRAM, VRAM & 0x1fff_ffff, 16);
                execute(
                    ExecutionKey::new(BankId::new(BANK), GuestPc::new(VRAM)),
                    InstructionBudget::new(128).unwrap(),
                    &mut ctx,
                    &mut Rdram::new(&mut storage),
                );
                let case = format!("op {op:#x} at {addr:#x}, status {status:#x}, slot {slot}");
                let (cause, bad, page) = if !usable {
                    (
                        1 << 28 | 11 << 2,
                        before.cop0_badvaddr,
                        before.cop0_entry_hi,
                    )
                } else {
                    (address_code << 2, addr, addr & 0xc000_00ff_ffff_e000)
                };
                let bd = if nested { !slot } else { slot };
                assert_eq!(
                    ctx.cop0_cause,
                    u32::from(bd) << 31 | 0xfc00 | cause,
                    "{case}"
                );
                assert_eq!(ctx.cop0_status, status | EXL, "{case}");
                assert_eq!(
                    ctx.cop0_epc,
                    if nested {
                        before.cop0_epc
                    } else {
                        0xffff_ffff_8000_1000
                    },
                    "{case}"
                );
                assert_eq!(ctx.cop0_badvaddr, bad, "{case}");
                assert_eq!(ctx.cop0_entry_hi, page, "{case}");
                let (context, xcontext) = if !usable {
                    (before.cop0_context, before.cop0_xcontext)
                } else {
                    (
                        (addr >> 9) & 0x007f_fff0,
                        (addr >> 62 << 31) | ((addr >> 9) & 0x7fff_fff0),
                    )
                };
                assert_eq!(ctx.cop0_context, context, "{case}");
                assert_eq!(ctx.cop0_xcontext, xcontext, "{case}");
                assert_eq!(
                    ctx.evidence_snapshot_v1().physical_fgrs,
                    before.physical_fgrs,
                    "{case}"
                );
                assert!(storage == original, "memory changed: {case}");
            }
        }
    }
}

fn enter_cop1_fault(run: BlockRun, ctx: &mut RecompContext) {
    let BlockExit::Fault(fault) = run.exit else {
        panic!("expected fault, got {:?}", run.exit);
    };
    assert_eq!(fault.enter_exception(ctx), Some(GuestPc::new(0x8000_0180)));
}
