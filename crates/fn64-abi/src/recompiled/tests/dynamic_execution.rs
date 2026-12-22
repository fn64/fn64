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
