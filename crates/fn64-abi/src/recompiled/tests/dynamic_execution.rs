use super::*;
use fn64_cpu_runtime::{DynamicMappedRunV1, DynamicMappedUnitCatalogV1};

fn collector() -> CanonicalLiveBlockProgramV1 {
    let live = set_catalog_block_program(
        CatalogResolverInstallV1::new(
            install_test_program(INSTALL_BANK, 0x79),
            HostFunctionCatalogV1::new(Vec::new()).unwrap(),
            ProgramArtifactIdentity::new([0xd9; 32]),
        ),
        0x8000,
    );
    live.enable_dynamic_mapped_execution();
    live
}

fn synthetic_runs(count: usize) -> Vec<DynamicMappedRunV1> {
    let mut catalog = DynamicMappedUnitCatalogV1::new([1; 32]).unwrap();
    let mut storage = vec![0; count * 4];
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();
    (0..count)
        .map(|i| {
            let pc = GuestPc::new(0x8000_0000 + 4 * i as u32);
            catalog
                .activate_and_run(
                    ExecutionKey::new(INSTALL_BANK, pc),
                    InstructionBudget::new(1).unwrap(),
                    &mut ctx,
                    &mut mem,
                    |_| false,
                )
                .unwrap()
        })
        .collect()
}

fn record_mutation(live: &CanonicalLiveBlockProgramV1, byte: u8) {
    let mut state = live.mutation_state.as_ref().unwrap().borrow_mut();
    let snapshot = state.read_snapshot(|address| if address == 0x7000 { byte } else { 0 });
    state.commit_snapshot(
        snapshot,
        vec![GuestWriteEvent::Range {
            channel: WriterChannel::HostAbi,
            physical_offset: 0x7000,
            len: 1,
        }],
        Vec::new(),
    );
}

#[test]
fn borrowed_block_preserves_physical_evidence_across_virtual_aliases() {
    let live = collector();
    let mut catalog = DynamicMappedUnitCatalogV1::new([1; 32]).unwrap();
    let mut storage = vec![0; 0x8000];
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();
    for pc in [0x8000_2000, 0xa000_2000] {
        let attempted = ExecutionKey::new(INSTALL_BANK, GuestPc::new(pc));
        let view = catalog
            .activate_and_run_basic_block_view(
                attempted,
                InstructionBudget::new(16).unwrap(),
                &mut ctx,
                &mut mem,
                |va| va.get() == pc + 8,
                |_| false,
            )
            .unwrap();
        live.record_dynamic_block_execution_fast(attempted, &view);
    }
    let evidence = copy_dynamic_mapped_execution_telemetry_v1();
    let [block] = evidence.aggregates.as_slice() else {
        panic!("expected one shared physical block");
    };
    assert_eq!(block.attempted_entries.len(), 2);
    assert_eq!(block.activations, 2);
    assert_eq!(block.charged_instructions, 4);
    assert_eq!(
        block.instructions,
        [0x2000, 0x2004].map(|pa| {
            fn64_cpu_runtime::InstructionWordIdentity::new(block.admitted_entry.bank, pa)
        })
    );
}

#[test]
#[should_panic(expected = "dynamic identity changed its physical instruction set")]
fn repeated_dynamic_identity_rejects_different_physical_words() {
    let live = collector();
    let mut run = synthetic_runs(1).pop().unwrap();
    let attempted = ExecutionKey::new(INSTALL_BANK, run.entry.pc);
    live.record_dynamic_execution(attempted, &run);
    run.instructions[0].physical_address += 4;
    live.record_dynamic_execution(attempted, &run);
}

#[test]
fn identity_capacity_rejects_only_new_units_and_keeps_full_hit_evidence() {
    let live = collector();
    live.mutation_state
        .as_ref()
        .unwrap()
        .borrow_mut()
        .seal_with(|_| 0);
    record_mutation(&live, 1);
    let capacity = DYNAMIC_EXECUTION_AGGREGATE_CAPACITY;
    let runs = synthetic_runs(capacity + 1);
    let mut expected = copy_dynamic_mapped_execution_telemetry_v1();
    for (i, run) in runs[..capacity].iter().enumerate() {
        let attempted = ExecutionKey::new(INSTALL_BANK, run.entry.pc);
        live.record_dynamic_execution(attempted, run);
        expected.aggregates.push(DynamicMappedExecutionAggregateV1 {
            identity: run.identity,
            admitted_entry: run.entry,
            instructions: run.instructions.clone(),
            attempted_entries: vec![DynamicMappedEntryCountV1 {
                attempted_entry: attempted,
                activations: 1,
                charged_instructions: 1,
                unsupported_exits: 0,
            }],
            activations: 1,
            charged_instructions: 1,
            unsupported_exits: 0,
            first_mutation_sequence: Some(0),
            last_mutation_sequence: Some(0),
            last_exit: run.run.exit,
        });
        if i + 1 >= capacity - 1 {
            expected.aggregates.sort_unstable_by_key(|a| a.identity);
            assert!(
                copy_dynamic_mapped_execution_telemetry_v1() == expected,
                "after {} inserts",
                i + 1
            );
        }
    }

    record_mutation(&live, 2);
    expected.mutation_journal_entry_count = 2;
    expected.mutation_journal_root_sha256 = Some(
        live.mutation_state
            .as_ref()
            .unwrap()
            .borrow()
            .journal_root_sha256,
    );
    let fault = |run: &DynamicMappedRunV1| {
        let mut run = run.clone();
        run.run = BlockRun::new(
            BlockExit::Fault(CpuFault {
                at: run.entry,
                kind: CpuFaultKind::UnsupportedInstruction { word: u32::MAX },
            }),
            2,
        );
        run
    };
    let rejected = fault(&runs[capacity]);
    live.record_dynamic_execution(
        ExecutionKey::new(INSTALL_BANK, rejected.entry.pc),
        &rejected,
    );
    expected.dropped_identity_activations = 1;
    expected.dropped_identity_charged_instructions = 2;
    expected.dropped_identity_unsupported_exits = 1;
    assert!(
        copy_dynamic_mapped_execution_telemetry_v1() == expected,
        "after rejection"
    );

    let hit = fault(&runs[0]);
    live.record_dynamic_execution(ExecutionKey::new(INSTALL_BANK, hit.entry.pc), &hit);
    let aggregate = expected
        .aggregates
        .iter_mut()
        .find(|a| a.identity == hit.identity)
        .unwrap();
    aggregate.activations = 2;
    aggregate.charged_instructions = 3;
    aggregate.unsupported_exits = 1;
    aggregate.last_mutation_sequence = Some(1);
    aggregate.last_exit = hit.run.exit;
    let entry = &mut aggregate.attempted_entries[0];
    entry.activations = 2;
    entry.charged_instructions = 3;
    entry.unsupported_exits = 1;
    assert!(
        copy_dynamic_mapped_execution_telemetry_v1() == expected,
        "after saturated hit"
    );
}

#[test]
fn fast_unit_id_path_enforces_capacity_and_handles_sparse_skipped_unit_ids() {
    let live = collector();
    live.mutation_state
        .as_ref()
        .unwrap()
        .borrow_mut()
        .seal_with(|_| 0);
    let capacity = DYNAMIC_EXECUTION_AGGREGATE_CAPACITY;
    let runs = synthetic_runs(capacity + 2);
    let to_fast = |unit_id: u32, run: &DynamicMappedRunV1| fn64_cpu_runtime::DynamicMappedFastRunV1 {
        unit_id,
        entry: run.entry,
        identity: run.identity,
        instructions: [run.instructions[0], run.instructions[0]],
        instruction_len: 1,
        newly_admitted: run.newly_admitted,
        run: run.run,
    };

    // Skip unit_id 0 (models an admitted unit whose 1-instruction branch budget
    // returned Checkpoint(0) before `record_dynamic_execution_fast` ran).
    for (idx, run) in runs[..capacity].iter().enumerate() {
        let fast = to_fast((idx + 1) as u32, run);
        live.record_dynamic_execution_fast(ExecutionKey::new(INSTALL_BANK, run.entry.pc), &fast);
    }
    let before = copy_dynamic_mapped_execution_telemetry_v1();
    assert_eq!(before.aggregates.len(), capacity);
    assert_eq!(before.dropped_identity_activations, 0);

    // An extra unit_id beyond capacity must be dropped cleanly.
    let overflow = to_fast((capacity + 2) as u32, &runs[capacity]);
    live.record_dynamic_execution_fast(
        ExecutionKey::new(INSTALL_BANK, runs[capacity].entry.pc),
        &overflow,
    );
    // An existing unit_id (e.g., slot 1) must still hit in O(1) after saturation.
    let hit = to_fast(1, &runs[0]);
    live.record_dynamic_execution_fast(ExecutionKey::new(INSTALL_BANK, runs[0].entry.pc), &hit);

    let after = copy_dynamic_mapped_execution_telemetry_v1();
    assert_eq!(after.aggregates.len(), capacity);
    assert_eq!(after.dropped_identity_activations, 1);
    assert_eq!(after.dropped_identity_charged_instructions, 1);
    let updated = after
        .aggregates
        .iter()
        .find(|agg| agg.identity == runs[0].identity)
        .unwrap();
    assert_eq!(updated.activations, 2);
    assert_eq!(updated.charged_instructions, 2);
}

#[test]
fn telemetry_records_only_when_enabled() {
    let live = collector();
    let runs = synthetic_runs(2);
    set_dynamic_mapped_execution_telemetry_enabled(false);
    live.record_dynamic_execution(runs[0].entry, &runs[0]);
    assert!(std::panic::catch_unwind(copy_dynamic_mapped_execution_telemetry_v1).is_err());

    set_dynamic_mapped_execution_telemetry_enabled(true);
    live.record_dynamic_execution(runs[1].entry, &runs[1]);
    let evidence = copy_dynamic_mapped_execution_telemetry_v1();
    let [recorded] = evidence.aggregates.as_slice() else {
        panic!("expected only the unit run while enabled");
    };
    assert_eq!(recorded.identity, runs[1].identity);
    assert_eq!(recorded.activations, 1);
}

/// A renderer publication outside every watched range declares nothing, and
/// dynamic code can live there.
#[test]
fn renderer_write_outside_watched_ranges_reverifies_dynamic_code() {
    const ADDIU_V0_1: u32 = 0x2402_0001;
    const ADDIU_V0_99: u32 = 0x2402_0063;
    let live = collector();
    let mut catalog = DynamicMappedUnitCatalogV1::new([1; 32]).unwrap();
    let mut storage = vec![0u8; 0x8000];
    let len = storage.len();
    let base = storage.as_mut_ptr();
    // SAFETY: both views below derive from `base`, `storage` outlives them, and
    // their uses alternate without overlapping.
    let mut mem = Rdram::new(unsafe { std::slice::from_raw_parts_mut(base, len) });
    mem.store_w(0xffff_ffff_8000_5004, ADDIU_V0_1);
    live.reconcile_before_dispatch(&mem);
    let mut ctx = RsContext::new();
    let mut run = |mem: &mut Rdram<'_>| {
        catalog
            .activate_and_run_basic_block_view_at_revision(
                ExecutionKey::new(INSTALL_BANK, GuestPc::new(0x8000_5000)),
                InstructionBudget::new(16).unwrap(),
                &mut ctx,
                mem,
                fn64_cpu_runtime::StaticCatalogRevision::new(0),
                |va| va.get() == 0x8000_5008,
                |_| false,
            )
            .unwrap();
        ctx.r_u32(2)
    };
    assert_eq!(run(&mut mem), 1);
    assert_eq!(run(&mut mem), 1);

    let token = fn64_cpu_runtime::guest_write_token(0x5000, 0x1000);
    // SAFETY: as above.
    let raw = unsafe { std::slice::from_raw_parts_mut(base, len) };
    track_rdp_renderer_mutation(raw, |raw| {
        raw[0x5004..0x5008].copy_from_slice(&ADDIU_V0_99.to_ne_bytes());
    });
    assert_eq!(
        fn64_cpu_runtime::guest_write_token(0x5000, 0x1000),
        token,
        "the scenario needs a renderer write no token reports"
    );
    assert_eq!(run(&mut mem), 99);
}

#[cfg(feature = "turn-check")]
mod successor {
    use super::*;
    use fn64_cpu_runtime::{self as cpu, cpi};
    use std::cell::RefCell;

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Enter(ExecutionKey, u32, u32),
        Leave(
            ExecutionKey,
            BlockRun,
            bool,
            u32,
            Box<cpu::RecompContextEvidenceSnapshotV1>,
            Vec<u8>,
        ),
        Write(GuestWriteEvent, u64),
        Read(cpu::GuestReadEvent, u64),
    }

    thread_local! {
        static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
        static INTERRUPT_ON_STORE: Cell<bool> = const { Cell::new(false) };
    }

    fn record(event: Event) {
        EVENTS.with_borrow_mut(|events| events.push(event));
    }

    #[derive(Clone, Copy, Debug)]
    enum Barrier {
        Budget,
        StoreSlot,
        StoreEntry,
        Interrupt,
        Dma,
        Remap,
    }

    const A: u32 = 0x8000_2000;
    const B: u32 = 0x8000_2080;
    const INC: u32 = 0x2442_0001;
    const REPLACE: u32 = 0x2442_0010;

    #[derive(Debug, PartialEq, Eq)]
    struct Trace {
        events: Vec<Event>,
        slices: Vec<cpu::DispatchRun>,
        tags: (Vec<u32>, Vec<u32>),
        pending: bool,
    }

    fn trace(barrier: Barrier, budget: u32, cold: bool) -> Trace {
        with_host(|host| *host = crate::HostState::default());
        let live = collector();
        if cold {
            // Alternating entries evict each other before every successor.
            *live.dynamic_units.borrow_mut() = Some(
                DynamicMappedUnitCatalogV1::new_with_capacity(
                    cpu::dynamic_mapped_execution_build_receipt_v1().source_sha256(),
                    1.try_into().unwrap(),
                )
                .unwrap(),
            );
        }
        runners::REFERENCE_TURNS.set(cold);
        runners::CHAINED_TURNS.set(0);
        let mut bytes = vec![0; 0x8000];
        let mut ctx = RsContext::new();
        // KX selects 64-bit addressing. Sign-extended kernel segments remain direct.
        ctx.cop0_status |= 1 << 7;
        let remap = matches!(barrier, Barrier::Remap);
        let dest = if remap { 0x4080 } else { B };
        ctx.set_r(9, GuestPc::new(dest).sign_extended());
        ctx.set_r(10, GuestPc::new(A).sign_extended());
        ctx.set_r(3, u64::from(REPLACE));
        ctx.set_r(
            4,
            0xffff_ffff_8000_2080 + u64::from(matches!(barrier, Barrier::StoreSlot)) * 8,
        );
        // The second trip writes the already admitted successor or its slot.
        let writer = matches!(barrier, Barrier::StoreEntry | Barrier::StoreSlot);
        let first = if writer { 0x3884_3000 } else { 0x8c88_0000 };
        let slot = if writer || matches!(barrier, Barrier::Interrupt) {
            0xac83_0000
        } else {
            INC
        };
        for (i, word) in [first, 0x0120_0008, slot].into_iter().enumerate() {
            put_physical_word(&mut bytes, 0x2000 + i as u32 * 4, word);
        }
        for (i, word) in [INC, 0x0140_0008, INC].into_iter().enumerate() {
            put_physical_word(&mut bytes, 0x2080 + i as u32 * 4, word);
            put_physical_word(
                &mut bytes,
                0x3080 + i as u32 * 4,
                if i == 2 { REPLACE } else { word },
            );
        }
        if remap {
            ctx.initialize_invalid_tlb_entries();
            ctx.cop0_entry_hi = 0x4000;
            ctx.cop0_entry_lo0 = (2 << 6) | 7;
            ctx.cop0_entry_lo1 = (5 << 6) | 7;
            ctx.tlbwi_record();
        }
        let mut mem = Rdram::new(&mut bytes);
        live.reconcile_before_dispatch(&mem);
        cpi::reset_caches();
        cpu::take_mmio_stall_cycles();
        cpu::discard_interrupt_window_boundary();
        EVENTS.with_borrow_mut(Vec::clear);
        INTERRUPT_ON_STORE.set(matches!(barrier, Barrier::Interrupt));
        let write = cpu::set_write_observer(Some(|event| {
            record(Event::Write(event, cpu::mmio_elapsed_cycles()));
            if INTERRUPT_ON_STORE.get() {
                cpu::request_interrupt_window_boundary();
            }
        }));
        let read = cpu::set_read_observer(Some(|event| {
            record(Event::Read(event, cpu::mmio_elapsed_cycles()));
        }));
        turn_tap::set_dynamic_turn_observer(Some(turn_tap::DynamicTurnObserver {
            enter: |start, _, _| {
                record(Event::Enter(
                    start.attempted,
                    start.budget.get(),
                    start.retired,
                ))
            },
            leave: |result, ctx, mem| {
                let end = result.unwrap();
                record(Event::Leave(
                    end.entry,
                    end.run,
                    end.admitted,
                    cpu::mmio_stall_cycles(),
                    Box::new(ctx.evidence_snapshot_v1()),
                    mem.as_slice().to_vec(),
                ));
            },
        }));
        let dispatch = |ctx: &mut RsContext, mem: &mut Rdram<'_>, budget| {
            let start =
                resolve_unified_catalog_target(&live, INSTALL_BANK, GuestPc::new(A), ctx, mem)
                    .unwrap();
            dispatch_unified_catalog_slice(
                &live,
                start,
                InstructionBudget::new(budget).unwrap(),
                ctx,
                mem,
            )
            .unwrap()
        };
        let mut slices = Vec::new();
        if matches!(barrier, Barrier::Dma | Barrier::Remap) {
            slices.push(dispatch(&mut ctx, &mut mem, 150));
            cpu::take_mmio_stall_cycles();
            if remap {
                ctx.cop0_entry_lo0 = (3 << 6) | 7;
                ctx.tlbwi_record();
            } else {
                put_physical_word(mem.as_mut_slice(), 0x2088, REPLACE);
                cpu::notify_pi_dma_write(0x2088, 4);
            }
        }
        slices.push(dispatch(&mut ctx, &mut mem, budget));
        turn_tap::set_dynamic_turn_observer(None);
        runners::REFERENCE_TURNS.set(false);
        let chains = runners::CHAINED_TURNS.take();
        if cold {
            assert_eq!(chains, 0);
        } else if matches!(barrier, Barrier::Budget) && budget == 200 {
            assert!(chains > 7);
        }
        cpu::set_read_observer(read);
        cpu::set_write_observer(write);
        INTERRUPT_ON_STORE.set(false);
        cpu::take_mmio_stall_cycles();
        Trace {
            events: EVENTS.take(),
            slices,
            tags: (cpi::icache_tags().to_vec(), cpi::dcache_tags().to_vec()),
            pending: cpu::take_interrupt_window_boundary(),
        }
    }

    fn compare(barrier: Barrier, budget: u32) -> Trace {
        let expected = trace(barrier, budget, true);
        let got = trace(barrier, budget, false);
        assert_eq!(
            got.events.len(),
            expected.events.len(),
            "{barrier:?} budget {budget}"
        );
        for (i, (a, b)) in got.events.iter().zip(&expected.events).enumerate() {
            assert!(a == b, "{barrier:?} budget {budget} event {i}");
        }
        assert_eq!(got.slices, expected.slices);
        assert_eq!(got.tags, expected.tags);
        assert_eq!(got.pending, expected.pending);
        got
    }

    #[test]
    fn every_budget_cut_preserves_the_turn_and_observer_sequence() {
        for budget in (1..=6).chain(88..=165) {
            compare(Barrier::Budget, budget);
        }
        let full = compare(Barrier::Budget, 200);
        assert!(full.slices[0].blocks > 8);
        assert!(full.events.iter().any(|e| matches!(e, Event::Read(..))));
    }

    #[test]
    fn revalidate_successor_words_and_delay_slots_after_writes_and_remaps() {
        for barrier in [
            Barrier::StoreEntry,
            Barrier::StoreSlot,
            Barrier::Dma,
            Barrier::Remap,
        ] {
            let trace = compare(barrier, 320);
            let mut before = 0;
            assert!(
                trace.events.iter().any(|event| {
                    let Event::Leave(_, _, _, _, ctx, _) = event else {
                        return false;
                    };
                    let delta = ctx.gprs[2].wrapping_sub(before);
                    before = ctx.gprs[2];
                    delta == 17
                }),
                "successor never executed the replacement in {barrier:?}"
            );
            if matches!(
                barrier,
                Barrier::StoreEntry | Barrier::StoreSlot | Barrier::Dma
            ) {
                assert!(trace.events.iter().any(|e| matches!(e, Event::Write(..))));
            }
        }
    }

    #[test]
    fn interrupt_requested_by_a_slot_store_precedes_the_next_entry() {
        let trace = compare(Barrier::Interrupt, 320);
        assert_eq!(trace.slices[0].blocks, 1);
        assert!(matches!(trace.slices[0].exit, BlockExit::Checkpoint(at) if at.pc.get() == B));
        assert!(!trace.pending);
    }
}
