use super::*;
use fn64_cpu_runtime::{cpi, take_mmio_stall_cycles, DispatchRun, DynamicMappedUnitCatalogV1};

const A: u32 = 0x8000_2000;
const B: u32 = 0x8001_2000;
const LW: u32 = 0x8fa8_0000;
const ADDU: u32 = 0x0108_4821;
const WRITER: [u32; 3] = [0xac83_00fc, 0x0800_0800, 0]; // sw v1,252(a0); j A; nop
const SIZE: usize = 0x14000;

thread_local! {
    static NATIVE_CALLS: Cell<u32> = const { Cell::new(0) };
}

fn native_writer(
    entry: ExecutionKey,
    budget: InstructionBudget,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    assert!(budget.get() >= 3);
    let mut turn = fn64_cpu_runtime::VerifiedTurn::begin(entry, &WRITER, mem).unwrap();
    NATIVE_CALLS.set(NATIVE_CALLS.get() + 1);
    mem.store_w(ctx.r(4) + 0xfc, ctx.r_u32(3));
    assert!(turn.rest_unchanged(GuestPc::new(entry.pc.get() + 4), &WRITER, 1, mem));
    ctx.advance_cop0_random(3);
    cpi::charge_turn(entry.pc.get(), 3, 0);
    BlockRun::new(
        BlockExit::ResolveTransfer {
            source_bank: entry.bank,
            target_pc: GuestPc::new(A),
        },
        3,
    )
}

fn setup(native: Option<u32>) -> CanonicalLiveBlockProgramV1 {
    with_host(|host| *host = crate::HostState::default());
    NATIVE_CALLS.set(0);
    let program = if let Some(pc) = native {
        let mut p = BlockProgram::new();
        let entry = ExecutionKey::new(INSTALL_BANK, GuestPc::new(pc));
        p.register(
            CodeBank::new(INSTALL_BANK, entry.pc, WRITER.to_vec()).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                INSTALL_BANK,
                native_writer,
                ProgramArtifactIdentity::new([0x79; 32]),
            ),
        )
        .unwrap();
        CatalogBlockProgramV1::new(p, entry, InstructionBudget::new(64).unwrap()).unwrap()
    } else {
        install_test_program(INSTALL_BANK, 0x79)
    };
    let live = set_catalog_block_program(
        CatalogResolverInstallV1::new(
            program,
            HostFunctionCatalogV1::new(Vec::new()).unwrap(),
            ProgramArtifactIdentity::new([0xd9; 32]),
        ),
        SIZE,
    );
    live.enable_dynamic_mapped_execution();
    live
}

fn dispatch(
    live: &CanonicalLiveBlockProgramV1,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
    pc: u32,
    budget: u32,
) -> DispatchRun {
    let target =
        resolve_unified_catalog_target(live, INSTALL_BANK, GuestPc::new(pc), ctx, mem).unwrap();
    dispatch_unified_catalog_slice(
        live,
        target,
        InstructionBudget::new(budget).unwrap(),
        ctx,
        mem,
    )
    .unwrap()
}

// A cold first line spends the rest of the slice. Compare both the first
// turn and the cycles to reach the same retirement horizon if it fell short.
fn measure(
    live: &CanonicalLiveBlockProgramV1,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
    pc: u32,
    count: u32,
) -> (u32, u32) {
    cpi::reset_icache();
    take_mmio_stall_cycles();
    let run = dispatch(live, ctx, mem, pc, count);
    assert_eq!(run.blocks, 1);
    if run.instructions < count {
        let remaining = count - run.instructions;
        let rest = dispatch(live, ctx, mem, pc + 4 * run.instructions, remaining);
        assert_eq!(rest.instructions, remaining);
    }
    (run.instructions, count + take_mmio_stall_cycles())
}

fn excluded_pair(b: u32, native: bool, tiny: bool, clear: bool) -> (u32, u32) {
    let live = setup(native.then_some(b));
    if tiny {
        *live.dynamic_units.borrow_mut() = Some(
            DynamicMappedUnitCatalogV1::new_with_capacity([1; 32], 2.try_into().unwrap()).unwrap(),
        );
    }
    let mut bytes = vec![0; SIZE];
    put_physical_word(&mut bytes, 0x20f8, LW);
    put_physical_word(&mut bytes, 0x20fc, 0x0800_0000 | ((b >> 2) & 0x03ff_ffff));
    for (i, word) in WRITER.into_iter().enumerate() {
        put_physical_word(&mut bytes, (b & 0x1fff_ffff) + i as u32 * 4, word);
    }
    put_physical_word(&mut bytes, 0x4000, 7);
    let mut mem = Rdram::new(&mut bytes);
    let mut ctx = RsContext::new();
    ctx.set_r(29, 0xffff_ffff_8000_4000);
    ctx.set_r(3, u64::from(ADDU));
    ctx.set_r(4, 0xffff_ffff_8000_2000);
    cpi::reset_icache();
    assert_eq!(dispatch(&live, &mut ctx, &mut mem, A, 64).instructions, 63);
    assert_eq!(ctx.r(8), 7);
    assert_eq!(
        dispatch(&live, &mut ctx, &mut mem, A + 0xfc, 2).instructions,
        2
    );
    assert_eq!(dispatch(&live, &mut ctx, &mut mem, b, 3).instructions, 3);
    assert_eq!(NATIVE_CALLS.get(), u32::from(native));
    assert_eq!(mem.load_w(0xffff_ffff_8000_20fc) as u32, ADDU);
    if clear {
        *live.dynamic_units.borrow_mut() = Some(DynamicMappedUnitCatalogV1::new_linked());
    }
    let result = measure(&live, &mut ctx, &mut mem, A, 64);
    assert_eq!(ctx.r(9), 14);
    result
}

#[test]
fn excluded_pair_after_native_or_dynamic_writer() {
    let expected = (64, 64 + 8 * cpi::ICACHE_MISS_CYCLES + 1);
    for (b, tiny) in [(B, false), (B + 4, false), (B, true)] {
        let cold = excluded_pair(b, true, tiny, true);
        let dynamic = excluded_pair(b, false, tiny, false);
        let native = excluded_pair(b, true, tiny, false);
        assert_eq!(
            [cold, dynamic, native],
            [expected; 3],
            "b={b:#x}, tiny={tiny}"
        );
    }
}

fn remap(clear: bool, alias: bool) -> (u32, u32) {
    let live = setup(None);
    let mut bytes = vec![0; SIZE];
    put_physical_word(&mut bytes, 0x2ff8, LW);
    put_physical_word(&mut bytes, 0x2ffc, 0x1100_0001); // beq t0,zero,+1
    put_physical_word(&mut bytes, 0x4000, 7);
    let mut mem = Rdram::new(&mut bytes);
    let mut ctx = RsContext::new();
    ctx.set_r(29, 0xffff_ffff_8000_4000);
    ctx.initialize_invalid_tlb_entries();
    ctx.tlb_entries.write(
        0,
        fn64_cpu_runtime::runtime::TlbEntryRaw {
            page_mask: 0,
            entry_hi: 0x2000,
            entry_lo0: (2 << 6) | 3,
            entry_lo1: (5 << 6) | 1,
        },
    );
    assert_eq!(
        dispatch(&live, &mut ctx, &mut mem, 0x2ff8, 1).instructions,
        1
    );
    if clear {
        *live.dynamic_units.borrow_mut() = Some(DynamicMappedUnitCatalogV1::new_linked());
    }
    if !alias {
        let mut entry = ctx.tlb_entries[0];
        entry.entry_lo1 |= 2;
        ctx.tlb_entries.write(0, entry);
    }
    let result = measure(
        &live,
        &mut ctx,
        &mut mem,
        if alias { 0x8000_2ff8 } else { 0x2ff8 },
        3,
    );
    assert_eq!(ctx.r(8), 7);
    result
}

#[test]
fn formerly_unmapped_delay_slot() {
    let expected = (3, 3 + 2 * cpi::ICACHE_MISS_CYCLES + 1);
    for alias in [false, true] {
        assert_eq!(
            [remap(true, alias), remap(false, alias)],
            [expected; 2],
            "alias={alias}"
        );
    }
}

#[test]
fn fixed_endings_match_cold_dispatch() {
    for (pc, code, count, lines, interlock) in [
        (A, &[LW, 0x1100_0001, 0][..], 3, 1, 1), // included branch pair
        (A, &[0, 0x0000_000c][..], 2, 1, 0),     // syscall
        (A, &[0; 64][..], 64, 8, 0),             // hard limit
        (A + 0xff8, &[0, LW, ADDU][..], 2, 1, 0), // page boundary
        (A + 0xffc, &[0x1000_0001, 0][..], 2, 2, 0), // primary branch crossing pages
    ] {
        let live = setup(None);
        let mut bytes = vec![0; SIZE];
        for (i, &word) in code.iter().enumerate() {
            put_physical_word(&mut bytes, (pc & 0x1fff_ffff) + i as u32 * 4, word);
        }
        let mut mem = Rdram::new(&mut bytes);
        for _ in 0..2 {
            let mut ctx = RsContext::new();
            ctx.set_r(29, 0xffff_ffff_8000_4000);
            cpi::reset_caches();
            take_mmio_stall_cycles();
            let run = dispatch(&live, &mut ctx, &mut mem, pc, count + 1);
            assert_eq!(
                (run.instructions, run.blocks),
                (count, 1),
                "{pc:#x} {code:x?}"
            );
            assert_eq!(
                take_mmio_stall_cycles(),
                lines * cpi::ICACHE_MISS_CYCLES + interlock
                    + u32::from(code.contains(&LW)) * cpi::DCACHE_MISS_CYCLES
            );
        }
    }
}

#[test]
fn a_static_stop_does_not_follow_a_physical_alias() {
    for clear in [false, true] {
        let live = setup(Some(A + 4));
        let mut bytes = vec![0; SIZE];
        put_physical_word(&mut bytes, 0x2000, LW);
        put_physical_word(&mut bytes, 0x2004, ADDU);
        put_physical_word(&mut bytes, 0x4000, 7);
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RsContext::new();
        ctx.set_r(29, 0xffff_ffff_8000_4000);
        cpi::reset_icache();
        assert_eq!(dispatch(&live, &mut ctx, &mut mem, A, 2).instructions, 1);
        if clear {
            *live.dynamic_units.borrow_mut() = Some(DynamicMappedUnitCatalogV1::new_linked());
        }
        let result = measure(&live, &mut ctx, &mut mem, 0xa000_2000, 2);
        assert_eq!(result, (2, 2 + 2 * cpi::UNCACHED_FETCH_EXTRA_CYCLES + 1));
        assert_eq!(ctx.r(9), 14);
        assert_eq!(NATIVE_CALLS.get(), 0);
    }
}

#[test]
fn newly_backed_lookahead_grows_a_short_block() {
    for clear in [false, true] {
        let live = setup(None);
        let mut bytes = vec![0; SIZE];
        put_physical_word(&mut bytes, 0x9000, LW);
        put_physical_word(&mut bytes, 0x9004, ADDU);
        put_physical_word(&mut bytes, 0x4000, 7);
        let mut ctx = RsContext::new();
        ctx.set_r(29, 0xffff_ffff_8000_4000);
        assert_eq!(
            dispatch(
                &live,
                &mut ctx,
                &mut Rdram::new(&mut bytes[..0x9004]),
                0x8000_9000,
                1
            )
            .instructions,
            1
        );
        if clear {
            *live.dynamic_units.borrow_mut() = Some(DynamicMappedUnitCatalogV1::new_linked());
        }
        let result = measure(&live, &mut ctx, &mut Rdram::new(&mut bytes), 0x8000_9000, 2);
        assert_eq!(result, (2, 2 + cpi::ICACHE_MISS_CYCLES + 1));
        assert_eq!(ctx.r(9), 14);
    }
}

#[test]
fn load_and_undo_do_not_inherit_the_previous_block_end() {
    for clear in [false, true] {
        let live = setup(None);
        let mut saved = vec![0; SIZE];
        put_physical_word(&mut saved, 0x20f8, LW);
        put_physical_word(&mut saved, 0x20fc, ADDU);
        put_physical_word(&mut saved, 0x4000, 7);
        let mut undo = saved.clone();
        put_physical_word(&mut undo, 0x20fc, 0x0800_0800);
        let mut bytes = undo.clone();
        let mut mem = Rdram::new(&mut bytes);
        live.reconcile_before_dispatch(&mem);
        let mut ctx = RsContext::new();
        ctx.set_r(29, 0xffff_ffff_8000_4000);
        cpi::reset_icache();
        let tags = cpi::icache_tags();
        assert_eq!(dispatch(&live, &mut ctx, &mut mem, A, 64).instructions, 63);
        // Both load and undo restore through save_state::apply. Exercise its
        // code and I-cache publication without a renderer or a session file.
        for (image, count, stall, value) in [(&saved, 64, 1, 14), (&undo, 63, 0, 0)] {
            track_save_state_load(mem.as_mut_slice(), image);
            cpi::restore_icache_tags(&tags);
            ctx.set_r(9, 0);
            if clear {
                *live.dynamic_units.borrow_mut() = Some(DynamicMappedUnitCatalogV1::new_linked());
            }
            take_mmio_stall_cycles();
            let run = dispatch(&live, &mut ctx, &mut mem, A, 64);
            assert_eq!(run.instructions, count);
            assert_eq!(
                take_mmio_stall_cycles(),
                8 * cpi::ICACHE_MISS_CYCLES + stall
            );
            assert_eq!(ctx.r(9), value);
        }
    }
}

#[test]
fn excluded_pair_replaced_by_count_uses_the_fresh_block_offset() {
    const MFC0_COUNT: u32 = 0x4008_4800; // mfc0 t0, Count
    for hot in [false, true] {
        for clear in [false, true] {
            let live = setup(None);
            let mut bytes = vec![0; SIZE];
            put_physical_word(&mut bytes, 0x20fc, 0x0800_0800);
            let mut mem = Rdram::new(&mut bytes);
            let mut ctx = RsContext::new();
            cpi::reset_icache();
            take_mmio_stall_cycles();
            assert_eq!(dispatch(&live, &mut ctx, &mut mem, A, 64).instructions, 63);
            assert_eq!(take_mmio_stall_cycles(), 8 * cpi::ICACHE_MISS_CYCLES);
            mem.store_w(0xffff_ffff_8000_20fc, MFC0_COUNT);
            if !hot {
                cpi::reset_icache();
            }
            if clear {
                *live.dynamic_units.borrow_mut() = Some(DynamicMappedUnitCatalogV1::new_linked());
            }
            let run = dispatch(&live, &mut ctx, &mut mem, A, 64);
            assert_eq!(
                (ctx.r(8), run.instructions, run.blocks),
                (31, 64, 1),
                "hot={hot} clear={clear}"
            );
            let cycles = run.instructions + take_mmio_stall_cycles();
            assert_eq!(cycles, if hot { 64 } else { 456 });
        }
    }
}

#[test]
fn replacing_the_branch_before_a_missing_slot_removes_the_cut() {
    for clear in [false, true] {
        let live = setup(None);
        let mut bytes = vec![0; SIZE];
        put_physical_word(&mut bytes, 0x2ff8, LW);
        put_physical_word(&mut bytes, 0x2ffc, 0x1100_0001);
        put_physical_word(&mut bytes, 0x4000, 7);
        let mut mem = Rdram::new(&mut bytes);
        let mut ctx = RsContext::new();
        ctx.set_r(29, 0xffff_ffff_8000_4000);
        ctx.initialize_invalid_tlb_entries();
        ctx.tlb_entries.write(
            0,
            fn64_cpu_runtime::runtime::TlbEntryRaw {
                page_mask: 0,
                entry_hi: 0x2000,
                entry_lo0: (2 << 6) | 3,
                entry_lo1: 1,
            },
        );
        assert_eq!(
            dispatch(&live, &mut ctx, &mut mem, 0x2ff8, 1).instructions,
            1
        );
        mem.store_w(0xffff_ffff_8000_2ffc, ADDU);
        if clear {
            *live.dynamic_units.borrow_mut() = Some(DynamicMappedUnitCatalogV1::new_linked());
        }
        assert_eq!(measure(&live, &mut ctx, &mut mem, 0x2ff8, 2), (2, 52));
        assert_eq!(ctx.r(9), 14);
    }
}

#[test]
fn clock_oracle_cross_page_fetch_fault_and_remap_charge_only_attempted_words() {
    let _clock = super::clock_oracle::ClockGuard::capture();
    let live = setup(None);
    super::super::execution::select_clock(fn64_runtime::TimingRevision::Issue);
    let mut bytes = vec![0; SIZE];
    put_physical_word(&mut bytes, 0x2ffc, 0x1000_0001);
    put_physical_word(&mut bytes, 0x5000, 0x4008_4800);
    put_physical_word(&mut bytes, 0x6000, 0x4008_4800);
    let mut mem = Rdram::new(&mut bytes);
    let mut ctx = RsContext::new();
    ctx.initialize_invalid_tlb_entries();
    let mut mapping = fn64_cpu_runtime::runtime::TlbEntryRaw {
        page_mask: 0,
        entry_hi: 0x2000,
        entry_lo0: (2 << 6) | 3,
        entry_lo1: (5 << 6) | 1,
    };
    ctx.tlb_entries.write(0, mapping);
    cpi::reset_icache();
    take_mmio_stall_cycles();
    let cold = cpi::icache_tags();
    let mut catalog = DynamicMappedUnitCatalogV1::new_linked();
    let pc = GuestPc::new(0x2ffc);
    let entry = ExecutionKey::new(INSTALL_BANK, pc);
    let refused = catalog
        .activate_and_run_basic_block_view(
            entry,
            InstructionBudget::new(1).unwrap(),
            &mut ctx,
            &mut mem,
            |_| false,
            |_| false,
        )
        .unwrap();
    assert_eq!(refused.run.instructions, 0);
    assert_eq!(cpi::icache_tags(), cold);
    assert_eq!(take_mmio_stall_cycles(), 0);
    let run = dispatch(&live, &mut ctx, &mut mem, pc.get(), 2);
    assert_eq!(run.instructions, 2);
    let BlockExit::Fault(fault) = run.exit else {
        panic!("{run:?}")
    };
    assert!(
        matches!(fault.kind, CpuFaultKind::Exception { epc, branch_delay: true, bad_vaddr: Some(0x3000), .. } if epc == pc)
    );
    assert_eq!(take_mmio_stall_cycles(), 49);
    assert_eq!(cpi::block_fetch_cost(0x2ffc, 0x2ffc, 1), 0);
    for (page, stalls) in [(5, 49), (5, 0), (6, 49), (6, 0)] {
        mapping.entry_lo1 = (page << 6) | 3;
        ctx.tlb_entries.write(0, mapping);
        let run = dispatch(&live, &mut ctx, &mut mem, pc.get(), 2);
        assert_eq!(run.instructions, 2);
        assert_eq!(ctx.r_u32(8), (1 + stalls) / 2);
        assert_eq!(take_mmio_stall_cycles(), stalls);
    }
}
