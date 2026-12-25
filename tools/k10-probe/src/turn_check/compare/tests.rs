//! The comparison finds each kind of wrong turn by name (#1122).

use super::super::{DynamicTurnEnd, DynamicTurnStart};
use super::*;
use std::cell::Cell;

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
/// Unproven code of the bank, beyond the proven one. All turns return to it.
const GAP: u32 = 0x8000_4000;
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
    /// Names a changed word that did not change.
    OtherMiss,
    /// Has no code for the entry, as fixed code says it.
    Declines,
    DeclinesAndWrites,
    /// The return address is that of the thread.
    ThreadReturn,
    /// Stops behind the device store, as if that raised the interrupt line.
    Interrupted,
}

thread_local! {
    /// Whether a device store of the game raises the interrupt line.
    static STORES_RAISE: Cell<bool> = const { Cell::new(false) };
    static LINE: Cell<bool> = const { Cell::new(false) };
}

fn tables() -> &'static [BankTable] {
    let table = |key: ExecutionKey, fixed| {
        let start = key.pc.get();
        BankTable {
            id: key.bank.get(),
            words: WORDS,
            spans: vec![(start, 0, COUNT), (GAP, 0, COUNT)].leak(),
            shards: vec![(start, start + 4 * COUNT), (GAP, GAP + 4 * COUNT)],
            proven: start..start + 4 * COUNT,
            fixed,
        }
    };
    let only = |range| std::iter::once(range).collect();
    let resident = table(RESIDENT, only(GAP..GAP + 4 * COUNT));
    vec![resident, table(FIXED, only(0..u32::MAX))].leak()
}

/// What generated code for `WORDS` does, or something wrong.
fn turn(wrong: Wrong, entry: ExecutionKey, ctx: &mut RecompContext, mem: &mut Rdram) -> BlockRun {
    if wrong == Wrong::Stays {
        return BlockRun::new(BlockExit::Checkpoint(entry), 0);
    }
    if matches!(wrong, Wrong::Declines | Wrong::DeclinesAndWrites) {
        if wrong == Wrong::DeclinesAndWrites {
            mem.store_b(direct(DATA), 1);
        }
        return fault(entry, CpuFaultKind::MissingAotEntry);
    }
    // Code of fixed length compares all its words first, resident code the next one.
    let words = &WORDS[..if entry == FIXED { WORDS.len() } else { 1 }];
    if let Err(refusal) = fn64_cpu_runtime::VerifiedTurn::begin(entry, words, mem) {
        if wrong == Wrong::RefusesAndWrites {
            mem.store_b(direct(DATA), 1);
        }
        return BlockRun::new(refusal, 0);
    }
    if wrong == Wrong::OtherMiss {
        let other = [WORDS[0] ^ 1];
        let refusal = fn64_cpu_runtime::VerifiedTurn::begin(entry, &other, mem);
        return BlockRun::new(refusal.err().unwrap(), 0);
    }
    let sum = ctx.r(4) + 5 + u64::from(wrong == Wrong::Register);
    ctx.set_r(2, sum);
    let device = ctx.r(5) + 4 * u64::from(wrong == Wrong::Device);
    let mut value = mem.load_w(device) as i64 as u64;
    value ^= u64::from(wrong == Wrong::Log);
    ctx.set_r(8, value);
    let stored = sum as u32 ^ u32::from(wrong == Wrong::DeviceStore);
    mem.store_w(ctx.r(5) + 4, stored);
    if wrong == Wrong::Interrupted {
        const BEHIND: u32 = 3;
        fn64_cpu_runtime::take_interrupt_window_boundary();
        ctx.advance_cop0_random(BEHIND);
        cpi::charge_turn(entry.pc.get(), BEHIND, 0);
        let next = GuestPc::new(entry.pc.get() + 4 * BEHIND);
        let stay = BlockExit::Checkpoint(ExecutionKey::new(entry.bank, next));
        return BlockRun::new(stay, BEHIND);
    }
    mem.store_b(ctx.r(6), sum as u32);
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
    if ctx.is_thread_return(target) {
        return BlockRun::new(BlockExit::ThreadReturn, COUNT);
    }
    BlockRun::new(exit, COUNT)
}

fn fault(at: ExecutionKey, kind: CpuFaultKind) -> BlockRun {
    BlockRun::new(BlockExit::Fault(CpuFault { at, kind }), 0)
}

fn game_read(address: u64) -> Option<u32> {
    (address & !7 == DEVICE_AT & !7).then(|| {
        fn64_cpu_runtime::charge_mmio_stall_cycles(20);
        0x8000_0000 | address as u32 & 0xff
    })
}

fn game(ctx: &mut RecompContext, storage: &mut [u8]) {
    LIVE.set(None);
    let write = |_, _| {
        LINE.set(STORES_RAISE.get());
        true
    };
    fn64_cpu_runtime::set_mmio_hooks(Some(game_read), Some(write));
    fn64_cpu_runtime::set_write_observer(Some(|_| {}));
    // The dynamic lane asks for the line twice on either side of a device store.
    fn64_cpu_runtime::set_rcp_interrupt_line(Some(|| LINE.get()));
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
    ctx.set_r(31, direct(GAP));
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
            LINE.set(false);
            let (mut ctx, mut mem) = (ctx.clone(), Rdram::new(&mut storage));
            if wrong == Wrong::ThreadReturn {
                ctx.set_thread_return_pc(Some(ctx.r(31) as u32));
            }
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
        declined: report.declined,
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
fn fixed_code_may_decline_an_entry_if_it_leaves_everything_alone() {
    // Resident code has an arm for every word, so there it is a difference.
    let (report, _) = compared(Wrong::Declines);
    assert_eq!((report.declined, report.findings.len()), (1, 1));
    assert!(report.findings[0].contains(" resident "));
    let (report, _) = compared(Wrong::DeclinesAndWrites);
    assert_eq!((report.declined, report.findings.len()), (0, 2));
}

#[test]
fn a_refusal_names_the_first_changed_word_of_the_turn() {
    let (report, _) = compared(Wrong::OtherMiss);
    assert_eq!((report.refused, report.findings.len()), (0, 2));
    // Any word of a fixed turn can be the changed one, and only the first counts.
    for changed in 0..COUNT {
        let words = |at: u32| if at >= changed { 0 } else { WORDS[at as usize] };
        assert_eq!(verdict(FIXED, words, |_, _| {}, |run| run).0, "refused");
    }
    // The dynamic lane stops behind the slot, so a word there is no reason.
    let behind = |at: u32| WORDS.get(at as usize).copied().unwrap_or(0xffff);
    let refuses = |_: BlockRun| {
        let wrong = [WORDS, &[0]].concat();
        let mut storage = vec![0; 0x8000];
        let mem = memory_with(&mut storage, FIXED, behind);
        let refusal = fn64_cpu_runtime::VerifiedTurn::begin(FIXED, &wrong, &mem);
        BlockRun::new(refusal.err().unwrap(), 0)
    };
    let name = verdict_with(FIXED, behind, false, |_, _| {}, refuses, false);
    assert_eq!(name.0, "FOUND");
    assert!(name.1.findings[0].contains("no reason to refuse"));
}

#[test]
fn an_entry_that_no_shard_holds_has_to_say_so_and_change_nothing() {
    let outside = ExecutionKey::new(RESIDENT.bank, GuestPc::new(RESIDENT.pc.get() + 0x100));
    let words = |_: u32| 0;
    let kind = CpuFaultKind::UnmappedPc {
        bank_start: 0,
        bank_end: 0,
    };
    let unmapped = |_: BlockRun| fault(outside, kind);
    let name = |ran: fn(&mut RecompContext, &mut Rdram), says: &dyn Fn(BlockRun) -> BlockRun| {
        verdict(outside, words, ran, says).0
    };
    assert_eq!(name(|_, _| {}, &unmapped), "declined");
    assert_eq!(name(|ctx, _| ctx.set_r(9, 1), &unmapped), "FOUND");
    assert_eq!(
        name(|_, mem| mem.store_b(direct(DATA), 1), &unmapped),
        "FOUND"
    );
    assert_eq!(name(|_, mem| mem.as_mut_slice()[9] = 1, &unmapped), "FOUND");
    let ran = |_: BlockRun| BlockRun::new(BlockExit::Checkpoint(outside), 2);
    assert_eq!(name(|_, _| {}, &ran), "FOUND");
    let refused = |_: BlockRun| fault(outside, CpuFaultKind::MissingAotEntry);
    assert_eq!(name(|_, _| {}, &refused), "FOUND");
}

#[test]
fn resident_code_leaves_the_proven_extent_through_the_resolver() {
    let same = |run: BlockRun| run;
    let words = |at: u32| WORDS.get(at as usize).copied().unwrap_or(0);
    // The return address lies behind the proven extent, in the span of a gap.
    let (name, _) = verdict(RESIDENT, words, |_, _| {}, same);
    assert_eq!(name, "same");
    let proven = |run: BlockRun| {
        let BlockExit::ResolveTransfer { target_pc, .. } = run.exit else {
            panic!("{run:?}");
        };
        let to = ExecutionKey::new(RESIDENT.bank, target_pc);
        BlockRun::new(BlockExit::Transfer(to), run.instructions)
    };
    let (name, report) = verdict(RESIDENT, words, |_, _| {}, proven);
    assert_eq!(name, "FOUND");
    assert!(report.findings[0].contains("no reason to stop"));
}

#[test]
fn a_thread_return_is_equal_in_both_kinds_of_code() {
    let (report, ended) = compared(Wrong::ThreadReturn);
    assert_eq!((report.compared, report.findings), ([2, 2], vec![]));
    assert_eq!((ended.error, ended.end), (None, None));
}

/// Two of the four turns run on behind the store and two stop there. Which two are
/// right depends on the line.
#[test]
fn a_turn_stops_behind_a_device_store_exactly_if_that_raises_the_line() {
    for raises in [false, true] {
        STORES_RAISE.set(raises);
        let (report, ended) = compared(Wrong::Interrupted);
        STORES_RAISE.set(false);
        assert_eq!(report.compared, [1, 1], "{raises}: {:?}", report.findings);
        assert_eq!(report.findings.len(), 2, "{raises}");
        let stops = if raises { "retired 5" } else { "retired 3" };
        for finding in &report.findings {
            let native = finding.split("native").nth(1).unwrap();
            assert!(native.contains(stops), "{raises}: {finding}");
        }
        assert_eq!(ended.end, Some(super::super::End::Found));
    }
}

#[test]
fn memory_that_changes_during_a_case_voids_it_whatever_the_verdict_is() {
    let words = |at: u32| WORDS.get(at as usize).copied().unwrap_or(0);
    let other = |_: u32| 0;
    let same = |run: BlockRun| run;
    let wrong = |mut run: BlockRun| {
        run.instructions += 1;
        run
    };
    let declines = |_: BlockRun| fault(FIXED, CpuFaultKind::MissingAotEntry);
    let cases: [(&str, &dyn Fn(u32) -> u32, &dyn Fn(BlockRun) -> BlockRun); 4] = [
        ("same", &words, &same),
        ("refused", &other, &same),
        ("declined", &words, &declines),
        ("FOUND", &words, &wrong),
    ];
    for (name, words, says) in cases {
        for disturbed in [false, true] {
            // A turn that says it declined must not have run.
            let runs = name != "declined";
            let (verdict, report) = verdict_with(FIXED, words, runs, |_, _| {}, says, disturbed);
            assert_eq!(verdict, name);
            assert_eq!(report.disturbed, u32::from(disturbed), "{name}");
        }
    }
}

/// The verdict on one turn at `entry` with `words` in memory. `ran` does something
/// behind it, and `says` changes what it reports.
fn verdict(
    entry: ExecutionKey,
    words: impl Fn(u32) -> u32,
    ran: impl Fn(&mut RecompContext, &mut Rdram),
    says: impl Fn(BlockRun) -> BlockRun,
) -> (String, Report) {
    let runs = tables()
        .iter()
        .any(|table| table.shard(entry.pc.get()).is_some());
    verdict_with(entry, words, runs, ran, says, false)
}

fn memory_with<'a>(
    storage: &'a mut [u8],
    entry: ExecutionKey,
    words: impl Fn(u32) -> u32,
) -> Rdram<'a> {
    let mut mem = Rdram::new(storage);
    for at in 0..COUNT + 2 {
        mem.store_w(direct(entry.pc.get() + 4 * at), words(at));
    }
    mem
}

fn verdict_with(
    entry: ExecutionKey,
    words: impl Fn(u32) -> u32,
    runs: bool,
    ran: impl Fn(&mut RecompContext, &mut Rdram),
    says: impl Fn(BlockRun) -> BlockRun,
    disturbed: bool,
) -> (String, Report) {
    let (mut ctx, mut storage) = (RecompContext::new(), vec![0; 0x8000]);
    game(&mut ctx, &mut storage);
    let path = std::env::temp_dir().join(format!(
        "fn64-turn-list-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let options = Options {
        list: Some(path.clone()),
        ..Options::default()
    };
    start_with(tables(), "100".parse().unwrap(), options, || 1);
    before_first_turn();
    let mut mem = memory_with(&mut storage, entry, words);
    let budget = InstructionBudget::new(100).unwrap();
    let open = begin(entry, budget, &ctx, &mem).expect("the first turn is chosen");
    let run = if runs {
        turn(Wrong::Nothing, entry, &mut ctx, &mut mem)
    } else {
        BlockRun::new(BlockExit::Checkpoint(entry), 0)
    };
    ran(&mut ctx, &mut mem);
    let live = live_turn(open, says(run), &ctx, &mem);
    if disturbed {
        mem.as_mut_slice()[0x7ff0] ^= 1;
    }
    let report = GAME.with_borrow_mut(|game| {
        let game = game.as_mut().unwrap();
        game.compare(live, &mem);
        std::mem::take(&mut game.report)
    });
    finish();
    let list = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    let name = list.lines().next().unwrap().split(' ').next_back().unwrap();
    (name.to_owned(), report)
}

/// A turn must not drop out before anything counts it.
#[test]
fn dynamic_turns_outside_the_first_segment_are_compared_or_counted_as_skipped() {
    let (mut ctx, mut storage) = (RecompContext::new(), vec![0; 0x8000]);
    game(&mut ctx, &mut storage);
    let tables = vec![BankTable::of_memory()].leak();
    start_with(tables, "100".parse().unwrap(), Options::default(), || 1);
    before_first_turn();
    let mem = Rdram::new(&mut storage);
    let budget = InstructionBudget::new(100).unwrap();
    let chosen = |pc: u32| {
        let entry = ExecutionKey::new(BankId::new(3), GuestPc::new(pc));
        let open = begin(entry, budget, &ctx, &mem);
        LOG.take();
        open.is_some()
    };
    assert!(chosen(0x8000_1000), "KSEG0");
    assert!(chosen(0xa000_1000), "KSEG1");
    assert!(!chosen(0x0000_1000) && !chosen(0xc000_1000), "mapped");
    assert!(!chosen(0xa400_0040), "not in RDRAM");
    let skipped = GAME.with_borrow(|game| game.as_ref().unwrap().report.skipped.clone());
    let expected = BTreeMap::from([("mapped code", 2), ("code outside RDRAM", 1)]);
    assert_eq!(skipped, expected);
    assert_eq!(finish().end, Some(super::super::End::Skipped));
}

#[test]
fn a_native_turn_in_an_unknown_bank_is_counted_as_skipped() {
    let (mut ctx, mut storage) = (RecompContext::new(), vec![0; 0x8000]);
    game(&mut ctx, &mut storage);
    start_with(tables(), "100".parse().unwrap(), Options::default(), || 1);
    before_first_turn();
    let mem = Rdram::new(&mut storage);
    let entry = ExecutionKey::new(BankId::new(99), RESIDENT.pc);
    assert!(begin(entry, InstructionBudget::new(9).unwrap(), &ctx, &mem).is_none());
    let skipped = GAME.with_borrow(|game| game.as_ref().unwrap().report.skipped.clone());
    assert_eq!(skipped, BTreeMap::from([("a bank that no table has", 1)]));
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
        dynamic_leave(entry, Some((entry, run)), &ctx, &mem);
        assert_eq!(run.instructions, COUNT);
        take_mmio_stall_cycles();
    }
    let compared = GAME.with_borrow(|game| game.as_ref().unwrap().report.compared);
    assert_eq!(compared, [0, 3]);
    let ended = finish();
    assert_eq!((ended.error, ended.end), (None, None));
}

/// The verdict on one dynamic turn `at` words behind the entry of `RESIDENT`, taken
/// through the taps. `says` changes what the lane reports.
fn dynamic_verdict(at: u32, budget: u32, says: impl Fn(&mut DynamicTurnEnd)) -> Report {
    let (mut ctx, mut storage) = (RecompContext::new(), vec![0; 0x8000]);
    game(&mut ctx, &mut storage);
    let tables = vec![BankTable::of_memory()].leak();
    start_with(tables, "100".parse().unwrap(), Options::default(), || 1);
    let mut catalog = DynamicMappedUnitCatalogV1::new([0x5A; 32]).unwrap();
    let mut mem = memory_with(&mut storage, RESIDENT, |at| {
        WORDS.get(at as usize).copied().unwrap_or(0)
    });
    let pc = GuestPc::new(RESIDENT.pc.get() + 4 * at);
    let attempted = ExecutionKey::new(RESIDENT.bank, pc);
    let budget = InstructionBudget::new(budget).unwrap();
    let start = DynamicTurnStart {
        attempted,
        budget,
        retired: 0,
    };
    super::super::dynamic_enter(start, &ctx, &mem);
    let block = catalog.activate_and_run_basic_block_view(
        attempted,
        budget,
        &mut ctx,
        &mut mem,
        |_| false,
        |_| false,
    );
    let block = block.unwrap();
    let mut end = DynamicTurnEnd {
        entry: block.entry,
        run: block.run,
        admitted: block.unit_index.is_some(),
    };
    assert_ne!(end.entry.bank, attempted.bank, "a block has its own bank");
    says(&mut end);
    super::super::dynamic_leave(Ok(end), &ctx, &mem);
    take_mmio_stall_cycles();
    let report = GAME.with_borrow_mut(|game| std::mem::take(&mut game.as_mut().unwrap().report));
    finish();
    report
}

/// The dynamic lane stops at the entry in the bank of its block, and not in the
/// bank that the turn was started in.
#[test]
fn a_dynamic_turn_stops_at_a_branch_that_has_no_room_for_its_slot() {
    const BRANCH: u32 = 3;
    let nothing = |_: &mut DynamicTurnEnd| ();
    let counts = |report: Report| (report.compared[1], report.refused, report.findings.len());
    assert_eq!(counts(dynamic_verdict(BRANCH, 1, nothing)), (0, 1, 0));
    assert_eq!(counts(dynamic_verdict(BRANCH, 2, nothing)), (1, 0, 0));
    assert_eq!(
        counts(dynamic_verdict(0, 1, nothing)),
        (1, 0, 0),
        "no branch"
    );

    let stop = |end: &mut DynamicTurnEnd, at| end.run = BlockRun::new(BlockExit::Checkpoint(at), 0);
    let beside = |key: ExecutionKey| ExecutionKey::new(key.bank, GuestPc::new(key.pc.get() + 4));
    let found = |says: &dyn Fn(&mut DynamicTurnEnd)| {
        let report = dynamic_verdict(BRANCH, 1, says);
        assert_eq!((report.compared[1], report.refused), (0, 0));
        assert!(
            report.findings[0].contains("no reason to refuse"),
            "{report:?}"
        );
    };
    found(&|end| stop(end, ExecutionKey::new(RESIDENT.bank, end.entry.pc)));
    found(&|end| stop(end, beside(end.entry)));
    found(&|end| {
        end.entry = beside(end.entry);
        stop(end, end.entry);
    });
}

/// With room for the first instruction there is no reason to stop.
#[test]
fn a_dynamic_turn_that_has_room_must_not_stop() {
    let report = dynamic_verdict(0, 1, |end| {
        end.run = BlockRun::new(BlockExit::Checkpoint(end.entry), 0);
    });
    assert_eq!((report.compared[1], report.refused), (0, 0));
    assert!(
        report.findings[0].contains("no reason to refuse"),
        "{report:?}"
    );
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
