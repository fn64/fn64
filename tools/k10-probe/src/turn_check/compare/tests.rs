//! The comparison finds each kind of wrong turn by name (#1122).

use super::*;

const DATA: u32 = 0x8000_6000;
const DEVICE_AT: u64 = 0xffff_ffff_a460_0010;
/// `addiu v0, a0, 5; lw t0, 0(a1); sw v0, 4(a1); jr ra; sb v0, 0(a2)`
const WORDS: &[u32] = &[
    0x2482_0005,
    0x8ca8_0000,
    0xaca2_0004,
    0x03e0_0008,
    0xa0c2_0000,
];
const COUNT: u32 = WORDS.len() as u32;
const RESIDENT: ExecutionKey = ExecutionKey::new(BankId::new(7), GuestPc::new(0x8000_1000));
const FIXED: ExecutionKey = ExecutionKey::new(BankId::new(8), GuestPc::new(0x8000_2000));

#[derive(Clone, Copy, Debug, PartialEq)]
enum Wrong {
    Nothing,
    Register,
    /// Another device word is read.
    Device,
    /// Another value is written to the device.
    DeviceStore,
    /// The device answers one thing to the game, and the log says another.
    Log,
    Undeclared,
    /// Not wrong: a device writes memory in the turn and says so.
    ByDevice,
    Beside,
    Time,
    Exit,
    /// Refuses the entry, because its word in memory is another one.
    Refuses,
    RefusesAndWrites,
    /// Refuses the entry for no reason.
    Stays,
}

fn tables() -> &'static [BankTable] {
    let table = |key: ExecutionKey, fixed| {
        let start = key.pc.get();
        BankTable {
            id: key.bank.get(),
            words: WORDS,
            spans: vec![(start, 0, COUNT)].leak(),
            shards: vec![(start, start + 4 * COUNT)],
            fixed,
        }
    };
    let all = std::iter::once(0..u32::MAX).collect();
    vec![table(RESIDENT, Vec::new()), table(FIXED, all)].leak()
}

/// What generated code for `WORDS` does, or something wrong.
fn turn(wrong: Wrong, entry: ExecutionKey, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {
    if wrong == Wrong::Stays {
        return BlockRun::new(BlockExit::Checkpoint(entry), 0);
    }
    let (bank, at) = (entry.bank, entry.pc);
    let changed = fn64_cpu_runtime::verify_precompiled_instruction_word(bank, at, WORDS[0], mem);
    if let Err(miss) = changed {
        if wrong == Wrong::RefusesAndWrites {
            mem.store_b(direct(DATA), 1);
        }
        return BlockRun::new(BlockExit::ImageChanged { at: entry, miss }, 0);
    }
    let sum = ctx.r(4) + 5 + u64::from(wrong == Wrong::Register);
    ctx.set_r(2, sum);
    let device = ctx.r(5) + 4 * u64::from(wrong == Wrong::Device);
    let mut value = mem.load_w(device) as i64 as u64;
    value ^= u64::from(wrong == Wrong::Log);
    ctx.set_r(8, value);
    let stored = sum as u32 ^ u32::from(wrong == Wrong::DeviceStore);
    mem.store_w(ctx.r(5) + 4, stored);
    mem.store_b(ctx.r(6), sum as u8);
    match wrong {
        Wrong::Undeclared => mem.as_mut_slice()[0x7000] ^= 1,
        Wrong::ByDevice => {
            mem.as_mut_slice()[0x7000] ^= 1;
            fn64_cpu_runtime::notify_pi_dma_write(0x7000, 1);
        }
        Wrong::Beside => mem.store_b(ctx.r(6) ^ 1, 1),
        _ => {}
    }
    ctx.advance_cop0_random(COUNT);
    cpi::charge_turn(entry.pc.get(), COUNT, u32::from(wrong == Wrong::Time));
    let target = ctx.r(31) as u32 + 4 * u32::from(wrong == Wrong::Exit);
    let exit = BlockExit::ResolveTransfer {
        source_bank: entry.bank,
        target_pc: GuestPc::new(target),
    };
    BlockRun::new(exit, COUNT)
}

fn game_read(address: u64) -> Option<u32> {
    (address & !7 == DEVICE_AT & !7).then(|| {
        fn64_cpu_runtime::charge_mmio_stall_cycles(20);
        0x8000_0000 | address as u32 & 0xff
    })
}

fn game(ctx: &mut RecompContext, storage: &mut [u8]) {
    LIVE.set(None);
    fn64_cpu_runtime::set_mmio_hooks(Some(game_read), Some(|_, _| true));
    fn64_cpu_runtime::set_write_observer(Some(|_| {}));
    // The dynamic lane asks for the line twice on either side of a device store.
    fn64_cpu_runtime::set_rcp_interrupt_line(Some(|| false));
    for start in [RESIDENT, FIXED] {
        for (at, &word) in WORDS.iter().enumerate() {
            let pc = start.pc.get() + 4 * at as u32;
            Rdram::new(storage).store_w(direct(pc), word);
        }
    }
    ctx.cop0_status = 0;
    ctx.set_r(4, 7);
    ctx.set_r(5, DEVICE_AT);
    ctx.set_r(6, direct(DATA));
    ctx.set_r(31, direct(0x8000_4000));
}

/// Two turns of each kind of code, the second one as `wrong` says.
fn compared(wrong: Wrong) -> (Report, Ended) {
    let (mut ctx, mut storage) = (RecompContext::new(), vec![0; 0x8000]);
    game(&mut ctx, &mut storage);
    let choice = "100".parse().unwrap();
    start_with(tables(), choice, Options::default(), || 1);
    let budget = InstructionBudget::new(100).unwrap();
    for wrong in [Wrong::Nothing, wrong] {
        for entry in [RESIDENT, FIXED] {
            before_first_turn();
            let (mut ctx, mut mem) = (ctx.clone(), Rdram::new(&mut storage));
            if matches!(wrong, Wrong::Refuses | Wrong::RefusesAndWrites) {
                mem.store_w(direct(entry.pc.get()), 0);
            }
            let mut ran = None;
            let run = native(entry, budget, &mut ctx, &mut mem, |ctx, mem| {
                *ran.insert(turn(wrong, entry, ctx, mem))
            });
            assert_eq!(Some(run), ran, "the check changes nothing");
            take_mmio_stall_cycles();
        }
    }
    let report = GAME.with_borrow_mut(|game| std::mem::take(&mut game.as_mut().unwrap().report));
    let kept = Report {
        compared: report.compared,
        refused: report.refused,
        skipped: report.skipped.clone(),
        findings: report.findings.clone(),
        ..Report::default()
    };
    GAME.with_borrow_mut(|game| game.as_mut().unwrap().report = report);
    (kept, finish())
}

#[test]
fn a_right_turn_is_equal_and_a_wrong_one_is_found_by_name() {
    let (report, ended) = compared(Wrong::Nothing);
    assert_eq!((report.compared, &report.findings), ([2, 2], &vec![]));
    assert_eq!((ended.error, ended.end), (None, None));
    let expected = [
        (Wrong::Register, "\"r2\""),
        (Wrong::Device, "\"devices\""),
        (Wrong::DeviceStore, "\"devices\""),
        (Wrong::Log, "\"r8\""),
        (Wrong::Undeclared, "\"undeclared write\""),
        (Wrong::Beside, "\"writes\""),
        (Wrong::Time, "\"stall\""),
        (Wrong::Exit, "\"exit\""),
    ];
    for (wrong, name) in expected {
        let (report, ended) = compared(wrong);
        assert_eq!(report.compared, [1, 1], "{wrong:?}");
        assert_eq!(report.findings.len(), 2, "{wrong:?}");
        for finding in &report.findings {
            assert!(finding.contains(name), "{wrong:?}: {finding}");
        }
        assert_eq!(ended.end, Some(super::super::End::Found));
    }
}

#[test]
fn a_turn_in_which_a_device_writes_memory_is_skipped_and_counted() {
    let (report, ended) = compared(Wrong::ByDevice);
    assert_eq!((report.compared, report.findings.len()), ([1, 1], 0));
    let skipped = BTreeMap::from([("another writer in the turn", 2)]);
    assert_eq!(report.skipped, skipped);
    assert_eq!(ended.end, Some(super::super::End::Skipped));
}

#[test]
fn a_refused_turn_must_leave_everything_alone() {
    let (report, _) = compared(Wrong::Refuses);
    assert_eq!((report.refused, report.findings.len()), (2, 0));
    let (report, _) = compared(Wrong::RefusesAndWrites);
    assert_eq!((report.refused, report.findings.len()), (0, 2));
    let (report, _) = compared(Wrong::Stays);
    assert_eq!((report.refused, report.findings.len()), (0, 2));
    assert!(report
        .findings
        .iter()
        .all(|text| text.contains("no reason")));
}

#[test]
fn dynamic_turns_are_the_cases_without_generated_banks() {
    let (mut ctx, mut storage) = (RecompContext::new(), vec![0; 0x8000]);
    game(&mut ctx, &mut storage);
    let tables = vec![BankTable::of_memory()].leak();
    start_with(tables, "100".parse().unwrap(), Options::default(), || 1);
    let mut catalog = DynamicMappedUnitCatalogV1::new([0x5A; 32]).unwrap();
    let budget = InstructionBudget::new(100).unwrap();
    let mut mem = Rdram::new(&mut storage);
    for entry in [RESIDENT, FIXED, RESIDENT] {
        before_first_turn();
        let mut ctx = ctx.clone();
        dynamic_enter(entry, budget, &ctx, &mem);
        let block = catalog.activate_and_run_basic_block_view(
            entry,
            budget,
            &mut ctx,
            &mut mem,
            |_| false,
            |_| false,
        );
        let run = block.unwrap().run;
        dynamic_leave(entry, Some(run), &ctx, &mem);
        assert_eq!(run.instructions, COUNT);
        take_mmio_stall_cycles();
    }
    let compared = GAME.with_borrow(|game| game.as_ref().unwrap().report.compared);
    assert_eq!(compared, [0, 3]);
    let ended = finish();
    assert_eq!((ended.error, ended.end), (None, None));
}

#[test]
fn the_choice_is_read_from_text() {
    let choice = |limit, calls, later| Choice {
        limit,
        calls,
        later,
    };
    let parsed = |text: &str| text.parse::<Choice>().ok();
    assert_eq!(parsed("9"), Some(choice(9, 4, true)));
    assert_eq!(parsed("9,2"), Some(choice(9, 2, true)));
    assert_eq!(parsed("9,1,nolater"), Some(choice(9, 1, false)));
    for wrong in ["", "x", "9,3", "9,4,later", "9,4,nolater,1"] {
        assert_eq!(parsed(wrong), None, "{wrong:?}");
    }
}
