use super::*;

/// The fast "nothing changed" predicate must agree with the copying path
/// on every byte, at every alignment.
///
/// `matches_view` is what lets the dispatch guard skip building a 1 MiB
/// snapshot, so a disagreement in the `true` direction is exactly a
/// silently accepted executable mutation -- the failure the guard exists
/// to prevent. This drives one byte at a time across an unaligned watched
/// range and asserts the two answers are identical for all of them.
#[test]
fn matches_view_agrees_with_the_snapshot_comparison_at_every_offset() {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    // Unaligned start and end, so the head and tail lanes are both
    // exercised rather than only the word-aligned body.
    for &(start, end) in &[(0x101u32, 0x117u32), (0x100, 0x120), (0x102, 0x106)] {
        let mut storage = vec![0u8; 0x200];
        for (index, byte) in storage.iter_mut().enumerate() {
            *byte = (index as u8).wrapping_mul(31).wrapping_add(11);
        }
        let mut state = CanonicalExecutableMutationStateV1::new(&[(start, end)]);
        {
            let view = fn64_runtime::RdramView::from_storage(&storage);
            state
                .seal_with(|physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical)));
        }
        {
            let view = fn64_runtime::RdramView::from_storage(&storage);
            assert!(
                state.matches_view(&view),
                "a freshly sealed baseline must match its own storage at [{start:#x},{end:#x})"
            );
        }
        // Flip each byte of the watched region in turn, including the
        // unaligned head and tail, and require both paths to see it.
        for physical in start..end {
            let index = (physical ^ 3) as usize;
            let original = storage[index];
            storage[index] = original ^ 0xff;
            let view = fn64_runtime::RdramView::from_storage(&storage);
            let snapshot = state.read_snapshot_from_view(&view);
            let changed = !state.current_changed_ranges(&snapshot).is_empty();
            assert!(
                changed,
                "the copying path must see the change at {physical:#x}"
            );
            assert!(
                !state.matches_view(&view),
                "matches_view must not report a match after {physical:#x} changed"
            );
            storage[index] = original;
        }
        // Bytes OUTSIDE the watched range must not affect either answer.
        for outside in [start.wrapping_sub(1), end] {
            let index = (outside ^ 3) as usize;
            if index >= storage.len() {
                continue;
            }
            let original = storage[index];
            storage[index] = original ^ 0xff;
            let view = fn64_runtime::RdramView::from_storage(&storage);
            let snapshot = state.read_snapshot_from_view(&view);
            assert!(state.current_changed_ranges(&snapshot).is_empty());
            assert!(
                state.matches_view(&view),
                "a change at {outside:#x} is outside [{start:#x},{end:#x}) and must not match"
            );
            storage[index] = original;
        }
    }
}

/// The snapshot-free comparison must name EXACTLY the same bytes.
///
/// `changed_ranges_from_view` is what lets the commit path stop copying and
/// word-reversing the whole watched region, so a disagreement in the
/// "unchanged" direction is a silently accepted executable mutation -- the
/// exact failure mode the mutation journal exists to prevent, and one this
/// project has already paid for once.
///
/// The swizzle is the trap: logical byte `a` lives at storage `a ^ 3`, and
/// getting the lane wrong inside a word produces a comparison that reports
/// "unchanged" for changed memory only for particular lane patterns -- so
/// this drives randomized contents and randomized change patterns across
/// unaligned starts, unaligned ends, sub-word ranges, ranges straddling
/// word boundaries, and multiple watched ranges at once.
///
/// It also asserts the SECOND half of the contract: after a commit, the
/// `expected` baseline (and both derived mirrors, via the digest) must be
/// byte-identical to what the full-copy path would have produced.
#[test]
fn changed_ranges_from_view_matches_the_copying_path() {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    // xorshift64*, so the pattern is reproducible without a dev-dependency.
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    // Unaligned start, unaligned end, both unaligned, sub-word (entirely
    // inside one storage word), a range shorter than the 3-byte head, one
    // spanning many words, and a multi-range watched set.
    let layouts: [&[(u32, u32)]; 9] = [
        &[(0x100, 0x180)],
        &[(0x101, 0x180)],
        &[(0x100, 0x17f)],
        &[(0x101, 0x17f)],
        &[(0x102, 0x105)],
        &[(0x101, 0x103)],
        &[(0x105, 0x106)],
        &[(0x103, 0x104)],
        &[(0x101, 0x117), (0x120, 0x181), (0x1c2, 0x1c7)],
    ];

    for layout in layouts {
        let mut storage = vec![0u8; 0x400];
        for byte in storage.iter_mut() {
            *byte = next() as u8;
        }
        let mut fast = CanonicalExecutableMutationStateV1::new(layout);
        let mut slow = CanonicalExecutableMutationStateV1::new(layout);
        {
            let view = fn64_runtime::RdramView::from_storage(&storage);
            let read = |physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical));
            fast.seal_with(read);
            slow.seal_with(read);
        }

        for round in 0..64 {
            // A random change pattern over the watched bytes: sometimes a
            // single byte, sometimes a dense run, sometimes scattered, and
            // sometimes nothing at all.
            let density = next() % 5;
            let watched = layout
                .iter()
                .flat_map(|&(start, end)| start..end)
                .collect::<Vec<_>>();
            for &physical in &watched {
                let flip = match density {
                    0 => false,
                    1 => next() % 97 == 0,
                    2 => next() % 7 == 0,
                    3 => next() % 2 == 0,
                    _ => true,
                };
                if flip {
                    storage[(physical ^ 3) as usize] ^= (next() as u8) | 1;
                }
            }
            // Bytes outside every watched range must never influence the
            // answer, so churn them on every round.
            for physical in [0x0u32, 0x99, 0x1ff, 0x2ab, 0x3ff] {
                storage[(physical ^ 3) as usize] ^= next() as u8;
            }

            let view = fn64_runtime::RdramView::from_storage(&storage);
            let snapshot = slow.read_snapshot_from_view(&view);
            let expected_changed = slow.current_changed_ranges(&snapshot);
            let actual_changed = fast
                .changed_ranges_from_view(&view)
                .expect("every watched byte is mapped");
            assert_eq!(
                actual_changed, expected_changed,
                "layout {layout:?} round {round}: the snapshot-free comparison \
                     disagreed with the copying path"
            );
            assert_eq!(
                expected_changed.is_empty(),
                fast.matches_view(&view),
                "layout {layout:?} round {round}: matches_view must agree too"
            );

            // Commit through both paths and require the baselines to stay
            // byte-identical. The digest covers `expected`; the direct
            // comparison below covers it byte for byte, including the
            // bytes the incremental path chose NOT to rewrite.
            let events = layout
                .iter()
                .map(|&(start, end)| GuestWriteEvent::Range {
                    channel: WriterChannel::HostAbi,
                    physical_offset: start,
                    len: end - start,
                })
                .collect::<Vec<_>>();
            fast.commit_from_view(&view, actual_changed, events.clone(), Vec::new());
            slow.commit_snapshot(snapshot, events, Vec::new());

            for (fast_range, slow_range) in fast.watched.iter().zip(&slow.watched) {
                assert_eq!(
                    fast_range.expected, slow_range.expected,
                    "layout {layout:?} round {round}: the incremental baseline \
                         diverged from the full-copy baseline"
                );
                assert_eq!(
                    fast_range.expected_storage_order, slow_range.expected_storage_order,
                    "layout {layout:?} round {round}: the storage-order mirror diverged"
                );
                assert_eq!(
                    fast_range.expected_page_tree, slow_range.expected_page_tree,
                    "layout {layout:?} round {round}: the page tree diverged"
                );
            }
            assert_eq!(
                fast.expected_sha256, slow.expected_sha256,
                "layout {layout:?} round {round}: the watched root diverged"
            );
            assert_eq!(
                fast.journal_root_sha256, slow.journal_root_sha256,
                "layout {layout:?} round {round}: the journal root diverged"
            );
            assert_eq!(fast.entries.len(), slow.entries.len());
            assert_eq!(
                fast.entries.last().map(|entry| &entry.changed_ranges),
                slow.entries.last().map(|entry| &entry.changed_ranges)
            );
            // The freshly adopted baseline must now match live storage
            // under BOTH comparisons.
            assert!(fast.matches_view(&view));
            assert!(fast
                .changed_ranges_from_view(&view)
                .expect("mapped")
                .is_empty());
        }
    }
}

/// `adopt_from_view` must land the same baseline as `adopt_snapshot`.
///
/// The no-declaration path. It journals nothing, so the only observable is
/// the baseline itself -- which is exactly the invariant the journal's
/// guarantee rests on.
#[test]
fn adopt_from_view_matches_the_copying_adoption() {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for &layout in &[
        &[(0x101u32, 0x17fu32)][..],
        &[(0x100, 0x180)][..],
        &[(0x102, 0x105)][..],
        &[(0x101, 0x110), (0x131, 0x172)][..],
    ] {
        let mut storage = vec![0u8; 0x200];
        for byte in storage.iter_mut() {
            *byte = next() as u8;
        }
        let mut fast = CanonicalExecutableMutationStateV1::new(layout);
        let mut slow = CanonicalExecutableMutationStateV1::new(layout);
        {
            let view = fn64_runtime::RdramView::from_storage(&storage);
            let read = |physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical));
            fast.seal_with(read);
            slow.seal_with(read);
        }
        for _ in 0..32 {
            for &(start, end) in layout {
                for physical in start..end {
                    if next() % 11 == 0 {
                        storage[(physical ^ 3) as usize] ^= (next() as u8) | 1;
                    }
                }
            }
            let view = fn64_runtime::RdramView::from_storage(&storage);
            let snapshot = slow.read_snapshot_from_view(&view);
            let changed = fast.changed_ranges_from_view(&view).expect("mapped");
            fast.adopt_from_view(&view, changed);
            slow.adopt_snapshot(snapshot);
            for (fast_range, slow_range) in fast.watched.iter().zip(&slow.watched) {
                assert_eq!(fast_range.expected, slow_range.expected);
                assert_eq!(
                    fast_range.expected_storage_order,
                    slow_range.expected_storage_order
                );
                assert_eq!(fast_range.expected_page_tree, slow_range.expected_page_tree);
            }
            assert_eq!(fast.expected_sha256, slow.expected_sha256);
            assert!(fast.entries.is_empty() && slow.entries.is_empty());
        }
    }
}

/// An unsealed state must never report a match.
///
/// Before sealing there is no baseline to compare against, and answering
/// "unchanged" would let the caller skip the seal-and-compare path
/// entirely.
#[test]
fn matches_view_never_matches_before_the_baseline_is_sealed() {
    let storage = vec![0u8; 0x200];
    let state = CanonicalExecutableMutationStateV1::new(&[(0x100, 0x110)]);
    let view = fn64_runtime::RdramView::from_storage(&storage);
    assert!(!state.matches_view(&view));
}

#[test]
fn canonical_mutation_state_traps_unjournaled_executable_bytes_before_dispatch() {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    let mut image = [0u8; 8];
    let mut state = CanonicalExecutableMutationStateV1::new(&[(0x100, 0x108)]);
    state.seal_with(|physical| image[(physical - 0x100) as usize]);
    image[3] = 0x5a;
    let snapshot = state.read_snapshot(|physical| image[(physical - 0x100) as usize]);

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.reconcile_snapshot_before_dispatch(snapshot);
    }))
    .expect_err("unjournaled executable mutation must trap");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(message.contains("unjournaled executable mutation"));
    assert!(message.contains("0x00000103"));
}

#[test]
fn canonical_instruction_limit_clamps_the_final_dispatch_slice_exactly() {
    let _reset = PublicSiRuntimeStateTestReset;
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());

    let bank = BankId::new(0xc11a);
    let entry = GuestPc::new(0x8000_7000);
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(bank, entry, vec![0]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank,
                bootstrap_return_runner,
                ProgramArtifactIdentity::new([0xc1; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(bank, entry),
            InstructionBudget::new(4096).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xc2; 32]),
    );
    let live = set_catalog_block_program(install, 0x8000);
    let resolver_evidence = live.install.evidence().clone();

    assert_eq!(live.next_dispatch_budget().get(), 4096);
    set_canonical_block_instruction_limit_v1(Some(1720));
    assert_eq!(live.next_dispatch_budget().get(), 1720);
    assert_eq!(live.install.evidence(), &resolver_evidence);
    let duplicate = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        set_canonical_block_instruction_limit_v1(Some(2000));
    }))
    .expect_err("an armed exact limit may not be replaced");
    let duplicate = duplicate
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| duplicate.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(duplicate.contains("already armed"));
    live.charge_canonical_instructions(1718);
    assert_eq!(live.next_dispatch_budget().get(), 2);
    live.charge_canonical_instructions(1);
    assert_eq!(live.next_dispatch_budget().get(), 1);

    set_canonical_block_instruction_limit_v1(None);
    assert_eq!(live.next_dispatch_budget().get(), 4096);
    set_canonical_block_instruction_limit_v1(Some(1720));
    assert_eq!(live.next_dispatch_budget().get(), 1);
    live.charge_canonical_instructions(1);
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = live.next_dispatch_budget();
    }))
    .expect_err("dispatch may not continue past the exact limit");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(message.contains("limit 1720 was already reached"));
}

#[test]
fn canonical_mutation_state_hash_chains_exact_channel_and_invalidation() {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    let mut image = [0u8; 8];
    let mut state = CanonicalExecutableMutationStateV1::new(&[(0x200, 0x208)]);
    state.seal_with(|physical| image[(physical - 0x200) as usize]);
    let initial_root = state.journal_root_sha256;
    image[2..4].copy_from_slice(&[0xaa, 0xbb]);
    let snapshot = state.read_snapshot(|physical| image[(physical - 0x200) as usize]);
    state.commit_snapshot(
        snapshot,
        vec![GuestWriteEvent::Range {
            channel: WriterChannel::HostAbi,
            physical_offset: 0x202,
            len: 2,
        }],
        vec![GenerationId::new(7)],
    );

    let evidence = state.evidence_snapshot();
    assert!(evidence.sealed);
    assert_ne!(evidence.journal_root_sha256, initial_root);
    assert_eq!(evidence.entries.len(), 1);
    let entry = &evidence.entries[0];
    assert_eq!(entry.sequence, 0);
    assert_eq!(
        entry.declared_writes,
        [AttributedExecutableWriteEvidenceV1 {
            channel: WriterChannel::HostAbi,
            physical_start: 0x202,
            physical_end: 0x204,
        }]
    );
    assert_eq!(
        entry.changed_ranges,
        [PendingExecutableWriteEvidenceSnapshot {
            physical_start: 0x202,
            physical_end: 0x204,
        }]
    );
    assert_eq!(entry.invalidated_generations, [GenerationId::new(7)]);
    let stable = state.read_snapshot(|physical| image[(physical - 0x200) as usize]);
    state.reconcile_snapshot_before_dispatch(stable);
}

#[test]
fn canonical_mutation_state_rejects_changes_outside_attributed_range() {
    let mut image = [0u8; 8];
    let mut state = CanonicalExecutableMutationStateV1::new(&[(0x300, 0x308)]);
    state.seal_with(|physical| image[(physical - 0x300) as usize]);
    image[6] = 1;
    let snapshot = state.read_snapshot(|physical| image[(physical - 0x300) as usize]);
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.commit_snapshot(
            snapshot,
            vec![GuestWriteEvent::Range {
                channel: WriterChannel::RdpRenderer,
                physical_offset: 0x300,
                len: 2,
            }],
            Vec::new(),
        );
    }))
    .expect_err("out-of-declaration executable change must trap");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(message.contains("outside every attributed writer declaration"));
}

#[test]
fn renderer_transaction_attributes_exact_changed_executable_bytes() {
    let _state = scoped_test_executable_write_preflight_state(vec![(0x40, 0x48)], Vec::new());
    let previous = fn64_cpu_runtime::set_write_observer(Some(record_executable_and_renderer_write));
    let mut storage = [0u8; 0x80];
    track_rdp_renderer_mutation(&mut storage, |storage| {
        storage[0x41 ^ 3] = 0xaa;
        storage[0x42 ^ 3] = 0xbb;
        storage[0x70 ^ 3] = 0xcc;
    });
    fn64_cpu_runtime::set_write_observer(previous);

    assert_eq!(
        PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow().clone()),
        [GuestWriteEvent::Range {
            channel: WriterChannel::RdpRenderer,
            physical_offset: 0x41,
            len: 2,
        }]
    );
}

/// The renderer tracker must watch the ranges the GUARD checks, not just
/// this thread's registered write ranges.
///
/// These two sets normally agree -- the canonical fixture mirrors the
/// watched ranges into EXECUTABLE_WRITE_RANGES -- which is exactly why the
/// divergence went unnoticed. When they differ, a renderer write to
/// executable bytes the guard watches but the thread-local set omits was
/// snapshotted by nobody and notified by nobody, then surfaced at the next
/// commit as an undeclared mutation with events=0 declarations=0. WM2000
/// patching a store immediate at 0x8009b0b0 during a graphics task is that
/// case.
#[test]
fn renderer_tracker_watches_guard_ranges_not_just_thread_local_ranges() {
    // The guard watches [0x40,0x48); the thread-local set deliberately
    // does NOT cover 0x44.
    let _state = scoped_test_executable_write_preflight_state(vec![(0x40, 0x42)], Vec::new());
    let mut state = CanonicalExecutableMutationStateV1::new(&[(0x40, 0x48)]);
    let storage = [0u8; 0x80];
    state.seal_with(|physical| storage[((physical - 0x40) as usize) ^ 3]);

    let watched = state.watched_ranges();

    assert_eq!(
        watched,
        [(0x40, 0x48)],
        "the guard's watched set is what commit_snapshot compares against"
    );
    assert_ne!(
        watched,
        EXECUTABLE_WRITE_RANGES.with(|ranges| ranges.borrow().registered().to_vec()),
        "this test is only meaningful while the two sets differ"
    );
    assert!(
        watched
            .iter()
            .any(|(start, end)| *start <= 0x44 && 0x44 < *end),
        "0x44 must be inside the guard's watched set"
    );
    assert!(
        !EXECUTABLE_WRITE_RANGES
            .with(|ranges| ranges.borrow().registered().to_vec())
            .iter()
            .any(|(start, end)| *start <= 0x44 && 0x44 < *end),
        "0x44 must be outside the thread-local set, or the bug cannot occur"
    );
}

#[test]
fn same_byte_nested_writers_commit_in_execution_order() {
    let mut image = [0u8; 8];
    let mut state = CanonicalExecutableMutationStateV1::new(&[(0x400, 0x408)]);
    state.seal_with(|physical| image[(physical - 0x400) as usize]);
    let transaction = state.begin_host_transaction(
        7,
        GuestPc::new(0x8000_0400),
        ExecutionKey::new(BankId::new(1), GuestPc::new(0x8000_0404)),
    );

    for (value, channel) in [
        (1, WriterChannel::HostAbi),
        (2, WriterChannel::RspExecutionOrHleWriteback),
        (3, WriterChannel::RdpRenderer),
        (4, WriterChannel::HostAbi),
    ] {
        image[1] = value;
        let snapshot = state.read_snapshot(|physical| image[(physical - 0x400) as usize]);
        state.commit_snapshot(
            snapshot,
            vec![GuestWriteEvent::Range {
                channel,
                physical_offset: 0x401,
                len: 1,
            }],
            Vec::new(),
        );
    }
    state.finish_host_transaction(transaction);

    let evidence = state.evidence_snapshot();
    assert!(evidence.open_host_transactions.is_empty());
    assert_eq!(evidence.entries.len(), 4);
    assert_eq!(
        evidence
            .entries
            .iter()
            .map(|entry| entry.declared_writes[0].channel)
            .collect::<Vec<_>>(),
        [
            WriterChannel::HostAbi,
            WriterChannel::RspExecutionOrHleWriteback,
            WriterChannel::RdpRenderer,
            WriterChannel::HostAbi,
        ]
    );
    for entries in evidence.entries.windows(2) {
        assert_eq!(entries[0].after_sha256, entries[1].before_sha256);
    }
}

#[test]
fn catalog_host_orders_real_rsp_and_rdp_wrappers_on_the_same_byte() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let words = [0x2402_0001u32, 0x03e0_0008];
    let rom = words
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
    crate::load_rom_with_fixed_pi_latency(rom.clone(), 1);
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(ORDERED_SYNC_BANK, ORDERED_SYNC_ENTRY, words.to_vec()).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                ORDERED_SYNC_BANK,
                ordered_sync_runner,
                ProgramArtifactIdentity::new([0xaf; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(ORDERED_SYNC_BANK, ORDERED_SYNC_ENTRY),
            InstructionBudget::new(2).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(vec![(ORDERED_SYNC_HOST.get(), ordered_sync_host)]).unwrap(),
        ProgramArtifactIdentity::new([0xb0; 32]),
    );
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), Vec::new())
            .unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let mut bootstrap = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    bootstrap
        .publish_resident_rom_image(0, ORDERED_SYNC_ENTRY.get(), 8)
        .unwrap();
    let validated = bootstrap.commit().unwrap();
    boot_thread0_validated_catalog_generation_program_v1(
        validated,
        install,
        test_boot_context(ORDERED_SYNC_ENTRY),
        0x0adf,
        10,
    )
    .unwrap();

    assert!(crate::run_one_step());
    crate::run_to_idle();
    let evidence = catalog_generation_install_evidence_snapshot()
        .unwrap()
        .mutation_journal
        .unwrap();
    assert!(evidence.open_host_transactions.is_empty());
    assert_eq!(
        evidence
            .entries
            .iter()
            .skip(1)
            .map(|entry| entry.declared_writes[0].channel)
            .collect::<Vec<_>>(),
        [
            WriterChannel::HostAbi,
            WriterChannel::RspExecutionOrHleWriteback,
            WriterChannel::RdpRenderer,
            WriterChannel::HostAbi,
        ]
    );
    for entry in evidence.entries.iter().skip(1) {
        assert_eq!(
            entry.changed_ranges,
            [PendingExecutableWriteEvidenceSnapshot {
                physical_start: 0x7200,
                physical_end: 0x7201,
            }]
        );
    }
    for entries in evidence.entries.windows(2) {
        assert_eq!(entries[0].after_sha256, entries[1].before_sha256);
    }
}

#[test]
fn suspended_host_transaction_orders_same_byte_device_write_before_resume_suffix() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let words = [0x2402_0001u32, 0x03e0_0008];
    let rom = words
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
    crate::load_rom_with_fixed_pi_latency(rom.clone(), 1);

    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(ORDERED_WRITER_BANK, ORDERED_WRITER_ENTRY, words.to_vec()).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                ORDERED_WRITER_BANK,
                ordered_writer_runner,
                ProgramArtifactIdentity::new([0xad; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(ORDERED_WRITER_BANK, ORDERED_WRITER_ENTRY),
            InstructionBudget::new(2).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(vec![(ORDERED_WRITER_HOST.get(), ordered_writer_host)]).unwrap(),
        ProgramArtifactIdentity::new([0xae; 32]),
    );
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), Vec::new())
            .unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let mut bootstrap = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    bootstrap
        .publish_resident_rom_image(0, ORDERED_WRITER_ENTRY.get(), 8)
        .unwrap();
    let validated = bootstrap.commit().unwrap();
    let thread_id = 0x0ade;
    boot_thread0_validated_catalog_generation_program_v1(
        validated,
        install,
        test_boot_context(ORDERED_WRITER_ENTRY),
        thread_id,
        10,
    )
    .unwrap();

    assert!(crate::run_one_step());
    assert!(crate::run_one_step());
    let prefix = catalog_generation_install_evidence_snapshot()
        .unwrap()
        .mutation_journal
        .unwrap();
    assert_eq!(prefix.open_host_transactions.len(), 1);
    assert_eq!(
        prefix.entries.last().unwrap().declared_writes[0].channel,
        WriterChannel::HostAbi
    );

    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    assert!(!rdram.is_null() && rdram_len > 0x7000);
    unsafe {
        fn64_runtime::RdramPtr::from_storage_ptr(rdram)
            .write_u8(fn64_runtime::RdramAddr::from_offset(0x7000), 2);
    }
    fn64_cpu_runtime::notify_pi_dma_write(0x7000, 1);
    process_live_executable_writes_from_host();

    assert!(crate::run_one_step());
    crate::run_to_idle();

    let evidence = catalog_generation_install_evidence_snapshot()
        .unwrap()
        .mutation_journal
        .unwrap();
    assert!(evidence.open_host_transactions.is_empty());
    let channels = evidence
        .entries
        .iter()
        .skip(1)
        .map(|entry| entry.declared_writes[0].channel)
        .collect::<Vec<_>>();
    assert_eq!(
        channels,
        [
            WriterChannel::HostAbi,
            WriterChannel::PiDma,
            WriterChannel::HostAbi
        ]
    );
    for entries in evidence.entries.windows(2) {
        assert_eq!(entries[0].after_sha256, entries[1].before_sha256);
    }

    let storage = unsafe { std::slice::from_raw_parts_mut(rdram, rdram_len) };
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        track_rdp_renderer_mutation(&mut *storage, |_| {
            panic!("synthetic renderer unwind");
        });
    }))
    .expect_err("uncommitted child writer must unwind");
    assert!(unwind
        .downcast_ref::<&str>()
        .is_some_and(|message| *message == "synthetic renderer unwind"));

    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = begin_catalog_nested_writer(&*storage, "post-unwind publication");
    }))
    .expect_err("a later child writer must reject the poisoned owner");
    let message = poisoned
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| poisoned.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(message.contains(
            "canonical executable mutation owner is poisoned: tracked renderer/RSP publication child writer transaction unwound before commit"
        ));
}

/// The v3 root depends only on the watched bytes -- never on the
/// incremental history that produced them.
///
/// This is the load-bearing property of the Merkle-root migration. The
/// incremental root (`digest_expected`, read off the maintained tree's
/// apexes) is read on every commit, while the from-scratch root
/// (`digest_snapshot`, which recomputes every leaf and rebuilds every
/// level) is what validation recomputes and what any independent verifier
/// would compute. If those two could ever disagree, the journal would
/// certify a value no verifier could reproduce.
///
/// v3 makes this test strictly harder than v2 did. Under v2 an unrefreshed
/// leaf was the only way to go stale; under v3 a stale INTERNAL node is a
/// second, independent way, and it is invisible to any check that only
/// inspects leaves. So the geometry below is deliberately deep -- the large
/// range is 22 pages, a 6-level tree with odd widths at three of those
/// levels -- and the edits deliberately hit the promoted-odd-node path, the
/// short final page, and both sides of several internal nodes.
///
/// The test drives a long-lived state through many commits and after every
/// single one requires:
///
///   1. the incremental root equals the from-scratch root of the same bytes;
///   2. a FRESH state, sealed directly on those bytes with no history at
///      all, produces that same root;
///   3. every node of the maintained tree, at every level, equals the node
///      the fresh state computed -- so a stale internal node fails here
///      even in the (astronomically unlikely) event its root still matched.
///
/// (2) is the part that rules out order dependence: the fresh state
/// computes every page exactly once, in page order, having never seen any
/// of the intermediate values. Agreement across hundreds of distinct
/// histories is what makes "the root is a function of the bytes alone"
/// an observation rather than an assertion.
#[test]
fn page_tree_root_is_independent_of_incremental_history() {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    // Two ranges, deliberately awkward: the first is far smaller than one
    // page, the second spans many pages and does NOT end on a page
    // boundary, so the short final page is exercised. This mirrors WM2000's
    // shape (a 16-byte range and a ~1.44 MiB range) at test scale.
    //
    // 21 full pages plus a 777-byte tail is 22 leaves. Its levels are
    // 22, 11, 6, 3, 2, 1 -- ODD at three of them, so the single-child
    // promotion path is exercised at more than one height, which a
    // power-of-two leaf count would never reach.
    const PAGE: u32 = CANONICAL_WATCHED_BYTES_PAGE_BYTES_V2 as u32;
    let ranges = [(0x1000u32, 0x1010u32), (0x2000, 0x2000 + PAGE * 21 + 777)];
    let total = |(start, end): (u32, u32)| (end - start) as usize;

    let mut image0 = vec![0u8; total(ranges[0])];
    let mut image1 = vec![0u8; total(ranges[1])];
    for (index, byte) in image1.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(37).wrapping_add(5);
    }

    let read = |image0: &[u8], image1: &[u8], physical: u32| -> u8 {
        if physical >= ranges[0].0 && physical < ranges[0].1 {
            image0[(physical - ranges[0].0) as usize]
        } else {
            image1[(physical - ranges[1].0) as usize]
        }
    };

    let mut state = CanonicalExecutableMutationStateV1::new(&ranges);
    {
        let (a, b) = (image0.clone(), image1.clone());
        state.seal_with(|physical| read(&a, &b, physical));
    }

    // The SECOND commit path, driven over the same geometry and the same
    // edits.
    //
    // `commit_snapshot` (above) reaches the tree through `set_expected` ->
    // `refresh_page_digests`, which finds its dirty leaves by comparing
    // every page against the old baseline. `adopt_from_view` -- the path
    // the running emulator actually takes on every dispatch boundary --
    // reaches it through `apply_changed_from_view` ->
    // `refresh_page_digests_over`, which derives its dirty leaves from the
    // changed-range list instead. Those are two independent dirty
    // derivations feeding one tree, and a determinism test that exercises
    // only one of them leaves the hot path uncovered. (Measured: skipping
    // every third dirty leaf in `refresh_page_digests_over` did not move
    // this test until this state was added.)
    //
    // Backed by real RDRAM storage, because that path reads through an
    // `RdramView` rather than a byte closure.
    let storage_len = (ranges[1].1 as usize).next_multiple_of(4);
    let mut storage = vec![0u8; storage_len];
    let write_storage = |storage: &mut [u8], image0: &[u8], image1: &[u8]| {
        for &(start, end) in &ranges {
            for physical in start..end {
                storage[(physical ^ 3) as usize] = read(image0, image1, physical);
            }
        }
    };
    write_storage(&mut storage, &image0, &image1);
    let mut live = CanonicalExecutableMutationStateV1::new(&ranges);
    {
        let view = fn64_runtime::RdramView::from_storage(&storage);
        live.seal_with(|physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical)));
    }

    // The large range must really be the deep, odd-width tree the doc
    // comment claims. If the geometry ever silently flattens, the odd-node
    // promotion and the multi-level ancestor walk stop being covered, and
    // this test would keep passing while testing much less.
    let widths: Vec<usize> = state.watched[1]
        .expected_page_tree
        .levels
        .iter()
        .map(Vec::len)
        .collect();
    assert_eq!(
        widths,
        vec![22, 11, 6, 3, 2, 1],
        "the determinism fixture must keep a deep tree with odd levels"
    );
    assert_eq!(
        state.watched[0].expected_page_tree.levels.len(),
        1,
        "the sub-page range must be a single-leaf tree, its own edge case"
    );

    // A fresh state sealed on the same bytes must already agree at seal.
    let fresh = |image0: &[u8], image1: &[u8]| -> CanonicalExecutableMutationStateV1 {
        let mut fresh = CanonicalExecutableMutationStateV1::new(&ranges);
        fresh.seal_with(|physical| read(image0, image1, physical));
        fresh
    };
    let fresh_root = |image0: &[u8], image1: &[u8]| -> [u8; 32] {
        fresh(image0, image1)
            .expected_sha256
            .expect("a sealed state always has an expected digest")
    };
    // Requirement 3: every node of the maintained tree, at every level,
    // equals what a from-scratch build produces. A stale INTERNAL node is
    // a failure mode v2 did not have, and it is invisible to any check
    // that inspects only leaves or only the root.
    let assert_trees_match =
        |state: &CanonicalExecutableMutationStateV1, image0: &[u8], image1: &[u8], what: &str| {
            let reference = fresh(image0, image1);
            for (index, (live, want)) in state.watched.iter().zip(&reference.watched).enumerate() {
                assert_eq!(
                    live.expected_page_tree, want.expected_page_tree,
                    "{what}: range {index}'s maintained Merkle tree diverged from a \
                     from-scratch build of the same bytes"
                );
            }
        };
    assert_eq!(
        state.expected_sha256.expect("sealed"),
        fresh_root(&image0, &image1),
        "a freshly sealed state must agree with the incremental one at seal time"
    );
    assert_trees_match(&state, &image0, &image1, "at seal");

    // Every write shape that could expose a page-boundary bug: the first
    // byte of a page, the last byte of a page, a span straddling a page
    // boundary, a span covering a whole page, a write inside the short
    // final page, and a rewrite of an already-dirtied page.
    let edits: &[(u32, u32)] = &[
        (0x2000, 1),                    // first byte of leaf 0
        (0x2000 + PAGE - 1, 1),         // last byte of leaf 0
        (0x2000 + PAGE, 1),             // first byte of leaf 1
        (0x2000 + PAGE - 2, 4),         // straddles the leaf 0/1 boundary
        (0x2000 + PAGE * 2, PAGE),      // exactly all of leaf 2
        (0x2000 + PAGE * 21, 1),        // first byte of the short final leaf
        (0x2000 + PAGE * 21 + 776, 1),  // last byte of the whole range
        (0x2000 + PAGE - 1, 2),         // re-dirty leaves 0 and 1
        (0x2000 + 5, 3),                // leaf 0 interior, third time
        (0x1000, 16),                   // the entire sub-page first range
        (0x1008, 4),                    // interior of the first range
        (0x2000 + PAGE * 2 + 100, 900), // interior of leaf 2, again
        // Leaf 20 is the LAST child of the last full pair; leaf 21 is the
        // promoted odd node at height 1. Touch each alone, so a bug that
        // only mishandles the promotion shows up isolated.
        (0x2000 + PAGE * 20, 1),
        (0x2000 + PAGE * 21 + 1, 1),
        // Level 2 has width 6 and level 3 width 3 -- odd. Leaf 8 is under
        // node 4 at height 1, node 2 at height 2, node 1 at height 3.
        (0x2000 + PAGE * 8 + 17, 1),
        // A span crossing four leaves at once, so several ancestors are
        // dirty simultaneously and the parent-index dedupe is exercised.
        (0x2000 + PAGE * 12 - 3, PAGE * 3 + 6),
        // Two far-apart single-byte edits in one commit would need two
        // separate declarations; instead alternate them across commits so
        // disjoint subtrees are dirtied in successive rounds.
        (0x2000 + PAGE * 3 + 1, 1),
        (0x2000 + PAGE * 19 + 4095, 1), // last byte of leaf 19
        (0x2000 + PAGE * 10, PAGE * 2), // exactly leaves 10 and 11
        (0x2000 + PAGE * 21 + 776, 1),  // the range's final byte, again
    ];

    let mut nonce = 0u8;
    for (round, &(physical_start, len)) in edits.iter().enumerate() {
        nonce = nonce.wrapping_add(97).wrapping_add(round as u8);
        for offset in 0..len {
            let physical = physical_start + offset;
            let value = nonce.wrapping_add(offset as u8).wrapping_mul(13);
            if physical >= ranges[0].0 && physical < ranges[0].1 {
                image0[(physical - ranges[0].0) as usize] = value;
            } else {
                image1[(physical - ranges[1].0) as usize] = value;
            }
        }

        let snapshot = {
            let (a, b) = (image0.clone(), image1.clone());
            state.read_snapshot(|physical| read(&a, &b, physical))
        };
        // The from-scratch root of these exact bytes, computed before the
        // commit adopts them -- so it cannot be reading the cache.
        let from_scratch = state.digest_snapshot(&snapshot);

        state.commit_snapshot(
            snapshot,
            vec![GuestWriteEvent::Range {
                channel: WriterChannel::HostAbi,
                physical_offset: physical_start,
                len,
            }],
            Vec::new(),
        );

        let incremental = state
            .expected_sha256
            .expect("a sealed state always has an expected digest");
        assert_eq!(
            incremental, from_scratch,
            "round {round}: the incrementally maintained root must equal the \
                 from-scratch root of the same bytes"
        );
        assert_eq!(
            incremental,
            fresh_root(&image0, &image1),
            "round {round}: a state with NO history must reach the same root as one \
                 that has committed {} times",
            round + 1
        );
        assert_trees_match(&state, &image0, &image1, &format!("round {round}"));

        // The same edit through the OTHER commit path. `adopt_from_view`
        // derives its dirty leaves from the changed-range list rather than
        // from a page-by-page comparison, so it is a genuinely different
        // way to reach the same tree -- and it is the one the emulator
        // runs. It must land on the identical root, and on the identical
        // tree node for node.
        write_storage(&mut storage, &image0, &image1);
        {
            let view = fn64_runtime::RdramView::from_storage(&storage);
            let changed = live
                .changed_ranges_from_view(&view)
                .expect("every watched byte is mapped");
            live.adopt_from_view(&view, changed);
        }
        assert_eq!(
            live.expected_sha256
                .expect("a sealed state always has an expected digest"),
            incremental,
            "round {round}: the view-driven commit path must reach the same root as \
                 the snapshot-driven one"
        );
        assert_trees_match(
            &live,
            &image0,
            &image1,
            &format!("round {round} (from view)"),
        );
    }

    // The journal chained across every commit, so the history really was
    // long-lived rather than a sequence of independent seals.
    let evidence = state.evidence_snapshot();
    assert_eq!(evidence.entries.len(), edits.len());
    for entries in evidence.entries.windows(2) {
        assert_eq!(entries[0].after_sha256, entries[1].before_sha256);
    }

    // Returning the bytes to their original values must return the root to
    // its original value: the page cache holds no residue of the path taken.
    let original0 = vec![0u8; total(ranges[0])];
    let mut original1 = vec![0u8; total(ranges[1])];
    for (index, byte) in original1.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(37).wrapping_add(5);
    }
    let snapshot = {
        let (a, b) = (original0.clone(), original1.clone());
        state.read_snapshot(|physical| read(&a, &b, physical))
    };
    state.commit_snapshot(
        snapshot,
        vec![
            GuestWriteEvent::Range {
                channel: WriterChannel::HostAbi,
                physical_offset: ranges[0].0,
                len: ranges[0].1 - ranges[0].0,
            },
            GuestWriteEvent::Range {
                channel: WriterChannel::HostAbi,
                physical_offset: ranges[1].0,
                len: ranges[1].1 - ranges[1].0,
            },
        ],
        Vec::new(),
    );
    assert_eq!(
        state.expected_sha256.expect("sealed"),
        fresh_root(&original0, &original1),
        "restoring the original bytes must restore the original root"
    );
    assert_trees_match(&state, &original0, &original1, "after restore");
}

/// v1, v2 and v3 digests of the SAME memory must all be distinct.
///
/// Requirement 1 of both migrations: the digest is versioned, not silently
/// changed. This pins the v1 and v2 constructions here -- the library no
/// longer computes either on any live path -- and requires the v3 root to
/// differ from both. Three mutually distinct values means no recorded
/// digest from any era can be mistaken for a current one.
#[test]
fn the_v3_merkle_root_differs_from_both_the_v1_flat_and_v2_page_digests() {
    let ranges = [(0x100u32, 0x180u32)];
    let mut image = vec![0u8; 0x80];
    for (index, byte) in image.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(7).wrapping_add(1);
    }
    let mut state = CanonicalExecutableMutationStateV1::new(&ranges);
    state.seal_with(|physical| image[(physical - 0x100) as usize]);

    // The v1 construction, verbatim from before the first migration.
    let v1: [u8; 32] = {
        let mut digest = sha2::Sha256::new();
        digest.update(ranges[0].0.to_be_bytes());
        digest.update(ranges[0].1.to_be_bytes());
        digest.update(&image);
        digest.finalize().into()
    };
    // The v2 construction, verbatim from before this migration: one leaf
    // per page under the v2 schema, absorbed flat into a v2 root.
    let v2: [u8; 32] = {
        let leaves = vec![watched_page_digest_v2(ranges[0].0, ranges[0].1, 0, &image)];
        watched_root_digest_v2(std::iter::once((
            ranges[0].0,
            ranges[0].1,
            leaves.as_slice(),
        )))
    };
    let v3 = state.expected_sha256.expect("sealed");

    assert_ne!(v1, v2, "v1 and v2 must remain distinguishable");
    assert_ne!(
        v1, v3,
        "the versioned v3 root must not coincide with the v1 flat digest"
    );
    assert_ne!(
        v2, v3,
        "the versioned v3 root must not coincide with the v2 flat-root digest"
    );

    // The incremental root is the from-scratch root of the same bytes.
    assert_eq!(v3, state.digest_snapshot(&[image.clone()]));
}

/// Every field the v3 tree claims to bind must actually change the digest.
///
/// The determinism test cannot catch a MISSING binding: it compares the
/// incremental root against the from-scratch root, and both call the same
/// function, so they agree whether or not that function binds enough. (This
/// was measured -- deleting `height` from the node message, or `page_count`
/// from the range root, leaves the determinism test green.) So each bound
/// field is checked here by exhibiting two structures that differ only in
/// that field and requiring different digests.
#[test]
fn the_v3_tree_binds_its_structure() {
    let left = [0x11u8; 32];
    let right = [0x22u8; 32];

    // A node binds its height, so two levels cannot be interchanged.
    let h1 = watched_node_digest_v3(0x1000, 0x9000, 1, 0, &left, Some(&right));
    let h2 = watched_node_digest_v3(0x1000, 0x9000, 2, 0, &left, Some(&right));
    assert_ne!(h1, h2, "an internal node must bind its height");

    // ...its index within the level, so siblings cannot be swapped.
    let i1 = watched_node_digest_v3(0x1000, 0x9000, 1, 1, &left, Some(&right));
    assert_ne!(h1, i1, "an internal node must bind its index");

    // ...its range, so a subtree cannot be replayed under another range.
    let other = watched_node_digest_v3(0x2000, 0x9000, 1, 0, &left, Some(&right));
    assert_ne!(h1, other, "an internal node must bind its range start");
    let other_end = watched_node_digest_v3(0x1000, 0x8000, 1, 0, &left, Some(&right));
    assert_ne!(h1, other_end, "an internal node must bind its range end");

    // ...and its child order.
    let swapped = watched_node_digest_v3(0x1000, 0x9000, 1, 0, &right, Some(&left));
    assert_ne!(h1, swapped, "an internal node must bind child order");

    // The promoted single child is a DIFFERENT message from a pair that
    // repeats it. This is the classic Merkle duplication malleability: with
    // `H(x||x)` a tree whose second half repeats its first can be confused
    // with a smaller tree. Distinct arity tags make that unrepresentable.
    let promoted = watched_node_digest_v3(0x1000, 0x9000, 1, 0, &left, None);
    let doubled = watched_node_digest_v3(0x1000, 0x9000, 1, 0, &left, Some(&left));
    assert_ne!(
        promoted, doubled,
        "a promoted odd child must not hash as a pair of itself"
    );

    // A leaf and an internal node with the same 32 bytes under them must
    // not collide: the tags differ, so no leaf can be read as a node.
    let leaf = watched_page_digest_v3(0x1000, 0x9000, 0, &left);
    assert_ne!(
        leaf, promoted,
        "leaf and node messages must be tagged apart"
    );
    assert_ne!(leaf, h1);

    // The range root binds the page count, so a tree cannot be
    // reinterpreted with a different number of leaves...
    let r4 = watched_range_root_digest_v3(0x1000, 0x9000, 4, Some(&left));
    let r5 = watched_range_root_digest_v3(0x1000, 0x9000, 5, Some(&left));
    assert_ne!(r4, r5, "the range root must bind the page count");

    // ...its bounds...
    let r_other = watched_range_root_digest_v3(0x2000, 0x9000, 4, Some(&left));
    assert_ne!(r4, r_other, "the range root must bind its bounds");

    // ...and the presence of an apex, so an empty range is not confusable
    // with a range whose apex happens to be some value.
    let empty = watched_range_root_digest_v3(0x1000, 0x9000, 0, None);
    assert_ne!(r4, empty);
    assert_ne!(
        empty,
        watched_range_root_digest_v3(0x1000, 0x9000, 0, Some(&left)),
        "an empty range must not hash like one carrying an apex"
    );

    // The range root is itself tagged apart from the node it wraps.
    assert_ne!(r4, h1);
    assert_ne!(r4, promoted);

    // The top root binds the range count and the range order.
    let one = watched_root_digest_v3([&left].into_iter());
    let two = watched_root_digest_v3([&left, &right].into_iter());
    assert_ne!(one, two, "the top root must bind the range count");
    let reordered = watched_root_digest_v3([&right, &left].into_iter());
    assert_ne!(two, reordered, "the top root must bind range order");

    let _ = (
        r5, r_other, i1, other, other_end, swapped, leaf, promoted, h1, r4,
    );
}

/// The exact hashed message of every v3 level, pinned field by field.
///
/// `assert_ne!` between two computed values cannot detect a WEAKENING: drop
/// the range count from the top root and every `assert_ne!` about it still
/// passes, because both sides lost the same field. Measured -- the
/// structure test above stayed green through exactly that deletion.
///
/// The only assertion that catches a dropped or reordered field is equality
/// against an INDEPENDENTLY constructed message. These four references are
/// written out longhand, in the order the spec claims, so deleting any
/// `hasher.update` in `receipts.rs` -- or reordering two of them, or
/// changing a tag byte, or changing the schema string -- fails here.
///
/// They are not hardcoded digest literals: they are the construction
/// restated, so they stay meaningful if SHA-256's output ever needs
/// recomputing, and they cannot be "fixed" by pasting a new constant.
#[test]
fn the_v3_messages_are_exactly_what_the_schema_says() {
    const SCHEMA: &str = CANONICAL_WATCHED_BYTES_DIGEST_SCHEMA_V3;
    const PAGE: u64 = CANONICAL_WATCHED_BYTES_PAGE_BYTES_V2 as u64;
    const FANOUT: u64 = CANONICAL_WATCHED_BYTES_FANOUT_V3 as u64;
    let (left, right) = ([0x11u8; 32], [0x22u8; 32]);
    let bytes: Vec<u8> = (0..200u32).map(|index| (index * 7 + 1) as u8).collect();
    let digest = |parts: &[&[u8]]| -> [u8; 32] {
        let mut hasher = sha2::Sha256::new();
        for part in parts {
            hasher.update(part);
        }
        hasher.finalize().into()
    };

    // Leaf: schema || 0x00 || page_bytes || start || end || index || len || bytes
    assert_eq!(
        watched_page_digest_v3(0x1000, 0x9000, 5, &bytes),
        digest(&[
            SCHEMA.as_bytes(),
            &[0x00],
            &PAGE.to_be_bytes(),
            &0x1000u32.to_be_bytes(),
            &0x9000u32.to_be_bytes(),
            &5u32.to_be_bytes(),
            &(bytes.len() as u64).to_be_bytes(),
            &bytes,
        ]),
        "the v3 leaf message changed shape"
    );

    // Internal pair: schema || 0x02 || fanout || start || end || height || index || l || r
    assert_eq!(
        watched_node_digest_v3(0x1000, 0x9000, 3, 7, &left, Some(&right)),
        digest(&[
            SCHEMA.as_bytes(),
            &[0x02],
            &FANOUT.to_be_bytes(),
            &0x1000u32.to_be_bytes(),
            &0x9000u32.to_be_bytes(),
            &3u32.to_be_bytes(),
            &7u32.to_be_bytes(),
            &left,
            &right,
        ]),
        "the v3 internal-pair message changed shape"
    );

    // Promoted odd child: tag 0x03, and NO right child in the message.
    assert_eq!(
        watched_node_digest_v3(0x1000, 0x9000, 3, 7, &left, None),
        digest(&[
            SCHEMA.as_bytes(),
            &[0x03],
            &FANOUT.to_be_bytes(),
            &0x1000u32.to_be_bytes(),
            &0x9000u32.to_be_bytes(),
            &3u32.to_be_bytes(),
            &7u32.to_be_bytes(),
            &left,
        ]),
        "the v3 promoted-single-child message changed shape"
    );

    // Range root: schema || 0x04 || page_bytes || fanout || start || end
    //             || page_count || 0x01 || apex
    assert_eq!(
        watched_range_root_digest_v3(0x1000, 0x9000, 22, Some(&left)),
        digest(&[
            SCHEMA.as_bytes(),
            &[0x04],
            &PAGE.to_be_bytes(),
            &FANOUT.to_be_bytes(),
            &0x1000u32.to_be_bytes(),
            &0x9000u32.to_be_bytes(),
            &22u64.to_be_bytes(),
            &[0x01],
            &left,
        ]),
        "the v3 range-root message changed shape"
    );
    // ...and the empty form, which hashes 0x00 and no apex.
    assert_eq!(
        watched_range_root_digest_v3(0x1000, 0x9000, 0, None),
        digest(&[
            SCHEMA.as_bytes(),
            &[0x04],
            &PAGE.to_be_bytes(),
            &FANOUT.to_be_bytes(),
            &0x1000u32.to_be_bytes(),
            &0x9000u32.to_be_bytes(),
            &0u64.to_be_bytes(),
            &[0x00],
        ]),
        "the v3 empty-range-root message changed shape"
    );

    // Top root: schema || 0x05 || page_bytes || fanout || range_count || roots
    assert_eq!(
        watched_root_digest_v3([&left, &right].into_iter()),
        digest(&[
            SCHEMA.as_bytes(),
            &[0x05],
            &PAGE.to_be_bytes(),
            &FANOUT.to_be_bytes(),
            &2u64.to_be_bytes(),
            &left,
            &right,
        ]),
        "the v3 top-root message changed shape"
    );

    // The five tag bytes are distinct, which is what keeps one level's
    // message from ever being another's.
    let tags = [0x00u8, 0x02, 0x03, 0x04, 0x05];
    let mut seen = tags.to_vec();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), tags.len(), "v3 level tags must be distinct");
}

/// A v3 message must never be a v2 message, at every level of the tree.
///
/// The version test above compares whole roots, which differ for many
/// reasons at once; if the v3 leaf silently adopted the v2 schema string,
/// the roots would STILL differ (the root levels differ independently) and
/// that test would stay green -- measured. This pins the separation at the
/// leaf, where the two versions' messages are otherwise byte-identical in
/// shape.
#[test]
fn v3_leaves_are_not_v2_leaves() {
    let bytes = vec![0x5au8; 128];
    assert_ne!(
        watched_page_digest_v3(0x1000, 0x2000, 3, &bytes),
        watched_page_digest_v2(0x1000, 0x2000, 3, &bytes),
        "a v3 leaf and a v2 leaf over the same page must be different values"
    );
    // The schema strings are what separates them, so pin that they differ
    // and that neither is a prefix of the other (a prefix would leave the
    // separation resting entirely on the fields that follow).
    assert_ne!(
        CANONICAL_WATCHED_BYTES_DIGEST_SCHEMA_V2,
        CANONICAL_WATCHED_BYTES_DIGEST_SCHEMA_V3
    );
    assert_eq!(
        CANONICAL_WATCHED_BYTES_DIGEST_SCHEMA_V2.len(),
        CANONICAL_WATCHED_BYTES_DIGEST_SCHEMA_V3.len(),
        "equal-length schema strings keep the separation in the tag bytes \
             themselves rather than in a length shift"
    );
}

/// Regrouping the same pages across ranges must not reach the same root.
///
/// The strongest form of the structural claim: identical page CONTENTS,
/// repartitioned, must give a different root. `checkpoint-digest-cost.md`
/// records this as the reason splitting a watched range is a certification
/// change and not bookkeeping -- so it is worth pinning rather than
/// restating.
///
/// Driven at the hash level rather than through `CanonicalExecutableMutation
/// StateV1`, because that constructor rejects adjacent ranges outright
/// (`[0x4000,0x5000) + [0x5000,0x6000)` panics as non-canonical: the
/// canonical form coalesces them). The rejection is a second, independent
/// barrier to the same confusion; this test covers the hash layer beneath
/// it, which is what a third-party verifier would recompute.
#[test]
fn regrouping_pages_between_ranges_changes_the_root() {
    const PAGE: u32 = CANONICAL_WATCHED_BYTES_PAGE_BYTES_V2 as u32;
    let mut image = vec![0u8; (PAGE * 2) as usize];
    for (index, byte) in image.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(29).wrapping_add(3);
    }
    let (lo, mid, hi) = (0x4000u32, 0x4000 + PAGE, 0x4000 + PAGE * 2);

    // One range of two pages: two leaves under one apex.
    let joined = {
        let leaves = [
            watched_page_digest_v3(lo, hi, 0, &image[..PAGE as usize]),
            watched_page_digest_v3(lo, hi, 1, &image[PAGE as usize..]),
        ];
        let apex = watched_node_digest_v3(lo, hi, 1, 0, &leaves[0], Some(&leaves[1]));
        let range = watched_range_root_digest_v3(lo, hi, 2, Some(&apex));
        watched_root_digest_v3(std::iter::once(&range))
    };
    // Two ranges of one page each: the identical bytes, regrouped.
    let split = {
        let first = watched_page_digest_v3(lo, mid, 0, &image[..PAGE as usize]);
        let second = watched_page_digest_v3(mid, hi, 0, &image[PAGE as usize..]);
        let a = watched_range_root_digest_v3(lo, mid, 1, Some(&first));
        let b = watched_range_root_digest_v3(mid, hi, 1, Some(&second));
        watched_root_digest_v3([&a, &b].into_iter())
    };

    assert_ne!(
        joined, split,
        "the same bytes partitioned differently must not reach the same root"
    );
}

/// Bytes alone decide the root: two different watched ranges holding
/// identical bytes must not produce the same page digests.
///
/// The leaf binds the range bounds and the page index, so a page cannot be
/// replayed at another address or another position. Without that, a write
/// that MOVED a block of code within the watched region could leave the
/// root unchanged.
#[test]
fn page_digests_bind_their_range_and_position() {
    let bytes = vec![0xa5u8; 64];
    let at_1000 = watched_page_digest_v2(0x1000, 0x1040, 0, &bytes);
    let at_2000 = watched_page_digest_v2(0x2000, 0x2040, 0, &bytes);
    assert_ne!(at_1000, at_2000, "a page must bind its range start");

    let end_differs = watched_page_digest_v2(0x1000, 0x1080, 0, &bytes);
    assert_ne!(at_1000, end_differs, "a page must bind its range end");

    let index_1 = watched_page_digest_v2(0x1000, 0x1040, 1, &bytes);
    assert_ne!(at_1000, index_1, "a page must bind its index in the range");

    // A short page and a zero-padded full page must differ.
    let short = watched_page_digest_v2(0x1000, 0x1040, 0, &bytes[..32]);
    let mut padded = bytes[..32].to_vec();
    padded.resize(64, 0);
    let padded = watched_page_digest_v2(0x1000, 0x1040, 0, &padded);
    assert_ne!(short, padded, "page length must be bound, not inferred");
}

/// The barrier-restricted comparison must decide EXACTLY what the full scan
/// decides, given a dirty set that covers every changed byte.
///
/// This is the substitution the whole `mprotect` design rests on. The
/// barrier reports pages; the guard then compares only those pages and
/// concludes something about the WHOLE watched region. That conclusion is
/// sound only if bytes outside the dirty set cannot have changed -- which
/// the MMU guarantees at run time but which no test can observe directly.
///
/// So this tests the half that IS testable and that a bug would actually
/// land in: given a dirty set that does cover the changes, does the
/// restricted comparison name the same bytes and reach the same verdict as
/// the full one? A lane-mapping or word-widening error in
/// `changed_ranges_within` shows up here as a disagreement, and the swizzle
/// makes those errors pattern-dependent rather than obvious -- hence
/// randomized contents, randomized change patterns, and every alignment.
#[test]
fn barrier_restricted_changed_ranges_match_the_full_scan() {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    let mut seed = 0x1234_5678_9abc_def1u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };

    // The same alignment matrix the snapshot-free comparison is held to.
    let layouts: [&[(u32, u32)]; 9] = [
        &[(0x100, 0x180)],
        &[(0x101, 0x180)],
        &[(0x100, 0x17f)],
        &[(0x101, 0x17f)],
        &[(0x102, 0x105)],
        &[(0x101, 0x103)],
        &[(0x105, 0x106)],
        &[(0x103, 0x104)],
        &[(0x101, 0x117), (0x120, 0x181), (0x1c2, 0x1c7)],
    ];

    for layout in layouts {
        let mut storage = vec![0u8; 0x400];
        for byte in storage.iter_mut() {
            *byte = next() as u8;
        }
        let mut state = CanonicalExecutableMutationStateV1::new(layout);
        {
            let view = fn64_runtime::RdramView::from_storage(&storage);
            state
                .seal_with(|physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical)));
        }

        for round in 0..96 {
            let density = next() % 5;
            let watched = layout
                .iter()
                .flat_map(|&(start, end)| start..end)
                .collect::<Vec<_>>();
            let mut touched: Vec<u32> = Vec::new();
            for &physical in &watched {
                let flip = match density {
                    0 => false,
                    1 => next() % 97 == 0,
                    2 => next() % 7 == 0,
                    3 => next() % 2 == 0,
                    _ => true,
                };
                if flip {
                    storage[(physical ^ 3) as usize] ^= (next() as u8) | 1;
                    touched.push(physical);
                }
            }
            for physical in [0x0u32, 0x99, 0x1ff, 0x2ab, 0x3ff] {
                storage[(physical ^ 3) as usize] ^= next() as u8;
            }

            let view = fn64_runtime::RdramView::from_storage(&storage);
            let full = state
                .changed_ranges_from_view(&view)
                .expect("every watched byte is mapped");

            // Build a dirty set that COVERS every byte written, the way a
            // real barrier's page granularity does. Three shapes, because
            // the coverage the barrier gives is a superset of varying
            // slack and the restricted comparison must be right for all of
            // them:
            //
            //   - exactly the touched bytes (the tightest legal set);
            //   - each touched byte widened to a small aligned granule
            //     (what a page actually looks like, in miniature);
            //   - the whole region (maximum slack -- must reduce to the
            //     full scan's answer exactly).
            let tight: Vec<(u32, u32)> = crate::write_barrier::guard::normalize(
                touched.iter().map(|&p| (p, p + 1)).collect(),
            );
            let granule = 16u32;
            let widened: Vec<(u32, u32)> = crate::write_barrier::guard::normalize(
                touched
                    .iter()
                    .map(|&p| (p & !(granule - 1), (p & !(granule - 1)) + granule))
                    .collect(),
            );
            let whole: Vec<(u32, u32)> = layout.to_vec();

            for (label, spans) in [
                ("tight", &tight),
                ("page-widened", &widened),
                ("whole-region", &whole),
            ] {
                let mut restricted = Vec::new();
                let mut ok = true;
                let dirty = crate::write_barrier::DirtySpanSet::try_new(spans).unwrap();
                for (range, touching) in state.dirty_candidates(dirty) {
                    let clipped = crate::write_barrier::guard::clip(
                        touching,
                        range.physical_start,
                        range.physical_end,
                    );
                    if !range.changed_ranges_within(&view, &clipped, &mut restricted) {
                        ok = false;
                        break;
                    }
                }
                assert!(ok, "layout {layout:?} round {round} {label}: unmapped byte");
                assert_eq!(
                    restricted, full,
                    "layout {layout:?} round {round} {label}: the barrier-restricted \
                         comparison named different bytes than the full scan"
                );

                // And the boolean form, which is the one the dispatch guard
                // actually calls.
                let matched = state.watched.iter().all(|range| {
                    let clipped = crate::write_barrier::guard::clip(
                        spans,
                        range.physical_start,
                        range.physical_end,
                    );
                    range.matches_storage_within(&view, &clipped)
                });
                assert_eq!(
                    matched,
                    full.is_empty(),
                    "layout {layout:?} round {round} {label}: the restricted predicate \
                         disagreed with the full scan's verdict"
                );
            }

            // Advance the baseline so the next round starts clean, exactly
            // as a real boundary does.
            state.adopt_from_view(&view, full);
        }
    }
}

/// An EMPTY dirty set must mean "nothing changed", and that is only sound
/// because the barrier armed over a clean region.
///
/// Stated as a test because it is the one place the restricted comparison
/// returns `true` without reading a single byte, and therefore the one
/// place a lifecycle bug -- arming when the region was NOT clean -- would
/// convert into a silently accepted mutation. The test cannot catch that
/// lifecycle bug (it is about when `arm` is called, not what the comparison
/// does), so it pins the contract instead: empty means untouched, and the
/// caller owes the precondition.
#[test]
fn an_empty_dirty_set_reports_a_match_without_reading() {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    let mut storage = vec![0u8; 0x200];
    for (index, byte) in storage.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(17);
    }
    let layout = [(0x101u32, 0x17fu32)];
    let mut state = CanonicalExecutableMutationStateV1::new(&layout);
    {
        let view = fn64_runtime::RdramView::from_storage(&storage);
        state.seal_with(|physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical)));
    }
    // Change a byte the dirty set does NOT mention. The restricted
    // comparison must report a match, because it is entitled to assume the
    // MMU would have reported that page. This is the documented contract,
    // not a bug: it is what makes an empty set free.
    storage[(0x110u32 ^ 3) as usize] ^= 0xff;
    let view = fn64_runtime::RdramView::from_storage(&storage);
    assert!(
        state.watched[0].matches_storage_within(&view, &[]),
        "an empty dirty set must short-circuit to a match"
    );
    // And the full scan, which has no such entitlement, must see it -- so
    // the two differ exactly when the precondition is violated, which is
    // what makes the precondition load-bearing rather than decorative.
    assert!(
        !state.matches_view(&view),
        "the full scan must still see a change the dirty set omitted"
    );
}

/// `clip` and `normalize` must produce ascending, disjoint spans confined
/// to the range asked about.
///
/// The restricted comparison `debug_assert`s these properties and its
/// coalescing depends on them, so they are pinned here rather than left to
/// the caller's care.
#[test]
fn dirty_span_normalization_is_ascending_disjoint_and_clipped() {
    use crate::write_barrier::guard::{clip, normalize};

    // Unsorted, overlapping, duplicated -- what the union in
    // `disarm_and_capture` can produce.
    let merged = normalize(vec![
        (0x300, 0x400),
        (0x100, 0x200),
        (0x180, 0x280),
        (0x100, 0x200),
        (0x400, 0x480),
    ]);
    assert_eq!(merged, vec![(0x100, 0x280), (0x300, 0x480)]);
    for pair in merged.windows(2) {
        assert!(
            pair[0].1 < pair[1].0,
            "spans must be disjoint and ascending"
        );
    }

    // Clipping keeps only the overlap, and keeps it ascending.
    assert_eq!(
        clip(&merged, 0x200, 0x340),
        vec![(0x200, 0x280), (0x300, 0x340)]
    );
    // A range disjoint from every span clips to nothing, which is the
    // "this watched range was untouched" answer.
    assert!(clip(&merged, 0x280, 0x300).is_empty());
    // A range inside one span clips to itself.
    assert_eq!(clip(&merged, 0x120, 0x160), vec![(0x120, 0x160)]);
}

/// The mirror census must count a clean boundary as clean and a changed
/// one as dirty, because `dirty` is the number the gating decision rests
/// on.
///
/// The soundness argument for gating the scheduler-mirror reconcile is
/// that the site never catches anything -- so an instrument that could not
/// report "caught something" would make that argument unfalsifiable. This
/// pins that the two outcomes are actually distinguished, using the same
/// predicate the call site uses.
#[test]
fn mirror_census_distinguishes_a_clean_boundary_from_a_changed_one() {
    use crate::recompiled::live_program::mirror_reconcile_census;

    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    let mut storage = vec![0u8; 0x200];
    for (index, byte) in storage.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(17).wrapping_add(3);
    }
    let mut state = CanonicalExecutableMutationStateV1::new(&[(0x100, 0x140)]);
    {
        let view = fn64_runtime::RdramView::from_storage(&storage);
        state.seal_with(|physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical)));
    }

    // Sealed and untouched: the predicate the census records must say clean.
    {
        let view = fn64_runtime::RdramView::from_storage(&storage);
        assert!(
            state.matches_view(&view),
            "an untouched sealed region must read clean"
        );
    }

    // Change one watched byte: the same predicate must say dirty. This is
    // the outcome whose ABSENCE over a whole route is the gating argument.
    storage[0x120] ^= 0xff;
    {
        let view = fn64_runtime::RdramView::from_storage(&storage);
        assert!(
            !state.matches_view(&view),
            "a changed watched byte must read dirty -- otherwise the census \
                 could never falsify the redundancy claim"
        );
    }

    // The counters are addressable and start from a defined state; the
    // census is off by default, so `note` is what moves them, not `enabled`.
    let (clean_before, dirty_before) = mirror_reconcile_census::running_totals();
    mirror_reconcile_census::note(true);
    mirror_reconcile_census::note(false);
    let (clean_after, dirty_after) = mirror_reconcile_census::running_totals();
    assert_eq!(
        (clean_after - clean_before, dirty_after - dirty_before),
        (1, 1),
        "each outcome must land in its own counter"
    );
}

/// `FN64_MIRROR_RECONCILE_CENSUS` must be off unless affirmatively set.
///
/// Pins the bug shape that fabricated a 4.9x result elsewhere in this
/// crate: a gate written as `var_os(..).is_some()` reads `VAR=` -- set but
/// empty, exactly how a shell writes an off lane -- as ON, making both
/// lanes of an A/B the same lane.
#[test]
fn mirror_census_gate_is_off_unless_affirmatively_set() {
    // The parse the gate uses, exercised directly: the gate itself latches
    // in a `OnceLock` and cannot be re-read per case within one process.
    let affirmative = |value: &str| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    };
    for off in ["", " ", "0", "no", "off", "false", "2"] {
        assert!(!affirmative(off), "{off:?} must not arm the census");
    }
    for on in ["1", "true", "yes", "on", "ON", " 1 "] {
        assert!(affirmative(on), "{on:?} must arm the census");
    }
}

/// The declaration protocol has two halves, and a bare notification is only
/// the first.
///
/// `notify_host_abi_write` hands the event to the installed `WRITE_OBSERVER`,
/// which enqueues it onto `PENDING_ATTRIBUTED_EXECUTABLE_WRITES` when it
/// intersects a watched executable range. Something must then DRAIN that
/// queue, and `flush_host_abi_transaction_inner` (`live_program.rs:2427`)
/// asserts it is empty at every ordering boundary:
///
///   catalog host transaction N reached an ordering boundary with
///   1 uncommitted child writer event(s)
///
/// That is the exact panic the No Mercy route hit once the save adapters began
/// declaring their spans with a bare notify. The drain is what
/// `declare_guest_physical_write` supplies, by bracketing the notify in a child
/// transaction and committing it -- the same shape the scheduler mirror uses at
/// `execution.rs:815`.
///
/// This test pins the queue's role directly: an event placed on it is still
/// there until drained, so a declaration path that only enqueues cannot be
/// correct. It drives the queue rather than the notify because the observer
/// that feeds it is installed by a live program, which a unit test has none of
/// -- and that absence is precisely why `save.rs`'s own tests could not catch
/// this defect.
#[test]
fn an_attributed_event_stays_pending_until_something_drains_it() {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|events| events.borrow_mut().clear());
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|events| {
        events.borrow_mut().push(GuestWriteEvent::Range {
            channel: WriterChannel::HostAbi,
            physical_offset: 0x1000,
            len: 0x80,
        });
    });

    let pending = PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|events| events.borrow().len());
    assert_eq!(
        pending, 1,
        "an enqueued attributed event is what the ordering boundary counts"
    );

    // Draining is the second half of the protocol; without it the boundary
    // assertion above fires.
    let drained = PENDING_ATTRIBUTED_EXECUTABLE_WRITES
        .with(|events| std::mem::take(&mut *events.borrow_mut()));
    assert_eq!(drained.len(), 1);
    assert_eq!(
        PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|events| events.borrow().len()),
        0,
        "a committed declaration leaves nothing pending"
    );
}

#[test]
fn start_timed_pi_dma_drains_attributed_executable_writes_immediately() {
    let mut rdram = vec![0u8; 0x200];
    crate::load_rom(vec![0xAB; 0x200]);
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|events| events.borrow_mut().clear());
    let previous = fn64_cpu_runtime::set_write_observer(Some(record_executable_and_renderer_write));
    let dma_result = crate::pi::start_timed_pi_dma(
        rdram.as_mut_ptr(),
        rdram.len(),
        fn64_runtime::PiDmaRequest {
            direction: fn64_runtime::DmaDirection::ToRdram,
            dram_addr: fn64_runtime::RdramAddr::from_offset(0x40),
            device: fn64_runtime::PiDeviceAddress::RomOffset(0),
            len: 0x20,
        },
        crate::PendingPiCompletionOwner::Managed {
            ret_queue: None,
            ret_mesg: 0,
        },
        "timed PI DMA immediate executable write drain test",
    );
    fn64_cpu_runtime::set_write_observer(previous);
    dma_result.expect("timed PI DMA should succeed");
    assert_eq!(
        PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|events| events.borrow().len()),
        0,
        "start_timed_pi_dma must drain attributed executable writes before returning"
    );
}

#[test]
fn disabling_mutation_journal_evidence_keeps_undeclared_write_guard_and_skips_sha256_entries() {
    let mut storage = vec![0u8; 0x200];
    let mut state = CanonicalExecutableMutationStateV1::new(&[(0x100, 0x140)]);
    {
        let view = fn64_runtime::RdramView::from_storage(&storage);
        state.seal_with(|physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical)));
    }
    let tree_before = state.watched[0].expected_page_tree.clone();

    set_executable_mutation_journal_evidence_enabled(false);
    // Declared write advances the baseline mirror without growing `entries` or
    // recomputing SHA-256 page digests.
    for offset in 0x108u32..0x10cu32 {
        storage[(offset ^ 3) as usize] = (offset as u8).wrapping_add(1);
    }
    let view = fn64_runtime::RdramView::from_storage(&storage);
    let changed = state
        .changed_ranges_from_view(&view)
        .expect("watched range is mapped");
    assert_eq!(changed, vec![(0x108, 0x10c)]);
    state.commit_from_view(
        &view,
        changed,
        vec![GuestWriteEvent::Range {
            channel: WriterChannel::CpuInstructionStore,
            physical_offset: 0x108,
            len: 4,
        }],
        vec![],
    );
    assert!(
        state.matches_view(&view),
        "baseline mirror must still advance so subsequent clean boundaries pass"
    );
    assert!(
        state.entries.is_empty(),
        "disabled journal evidence must not accumulate unbounded entries"
    );
    assert!(
        state.evidence_omitted,
        "omitted evidence must be marked so snapshot export refuses to return a partial journal"
    );
    assert_eq!(
        state.watched[0].expected_page_tree, tree_before,
        "disabled journal evidence must skip SHA-256 page-tree rehashing"
    );

    // An undeclared write must STILL trap loudly even with evidence disabled.
    storage[(0x110 ^ 3) as usize] ^= 0xff;
    let undeclared_view = fn64_runtime::RdramView::from_storage(&storage);
    let undeclared_changed = state
        .changed_ranges_from_view(&undeclared_view)
        .expect("watched range is mapped");
    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.commit_from_view(&undeclared_view, undeclared_changed, vec![], vec![]);
    }));
    set_executable_mutation_journal_evidence_enabled(true);
    assert!(
        panic_result.is_err(),
        "undeclared executable write must still panic loudly when journal evidence is disabled"
    );
}

#[test]
fn changed_ranges_within_chunked_scan_matches_full_scan_across_multipage_spans() {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    let mut storage = vec![0u8; 0x1_0000];
    for (i, byte) in storage.iter_mut().enumerate() {
        *byte = (i as u8).wrapping_mul(31).wrapping_add(7);
    }
    // Multi-range layout with unaligned edges and a 40 KiB body crossing
    // dozens of 256-byte chunk boundaries.
    let layout = [(0x180u32, 0x190u32), (0x401u32, 0xa403u32)];
    let mut state = CanonicalExecutableMutationStateV1::new(&layout);
    {
        let view = fn64_runtime::RdramView::from_storage(&storage);
        state.seal_with(|physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical)));
    }

    // Mutate single bytes at chunk edges, across a chunk seam, at head/tail
    // unaligned edges, and inside the small 16-byte range.
    let mutated = [
        0x183u32, 0x401, 0x402, 0x4ff, 0x500, 0x501, 0x43ff, 0x4400, 0x4401, 0xa401, 0xa402,
    ];
    for &physical in &mutated {
        storage[(physical ^ 3) as usize] ^= 0x5a;
    }

    let view = fn64_runtime::RdramView::from_storage(&storage);
    let full = state
        .changed_ranges_from_view(&view)
        .expect("all watched bytes mapped");
    let full_spans = [(0x0000u32, 0x1_0000u32)];
    let restricted = state
        .changed_ranges_in_spans(&view, &full_spans)
        .expect("restricted multi-page scan mapped");
    assert_eq!(restricted, full);

    let sub_spans = [(0x180u32, 0x190u32), (0x400u32, 0x600u32), (0x4300, 0x4500), (0xa400, 0xa404)];
    let sub_restricted = state
        .changed_ranges_in_spans(&view, &sub_spans)
        .expect("restricted sub-spans mapped");
    assert_eq!(sub_restricted, full);
    assert!(
        !state.watched.iter().all(|range| range.matches_storage_within(&view, &sub_spans)),
        "matches_storage_within must detect changes inside sub-spans"
    );
}

#[test]
fn clean_handoff_write_bound_is_fail_closed_by_default_and_after_clear() {
    use crate::recompiled::clean_handoff::{self, HostWriteBound};

    clean_handoff::clear_all();
    assert_eq!(
        clean_handoff::take_host_call_write_bound(),
        HostWriteBound::Unknown,
        "write bound must default to Unknown (fail-closed)"
    );

    // Declaring without an armed clean prefix must remain Unknown.
    clean_handoff::declare_audited_host_call_writes(HostWriteBound::Unchanged);
    assert_eq!(
        clean_handoff::take_host_call_write_bound(),
        HostWriteBound::Unknown,
        "declaring without an armed clean prefix must fail closed to Unknown"
    );

    // Armed host call allows a single audited declaration, cleared on drop.
    {
        let _guard = clean_handoff::arm_for_host_call(true);
        clean_handoff::declare_audited_host_call_writes(HostWriteBound::ExactRange(0x100, 0x104));
        assert_eq!(
            clean_handoff::take_host_call_write_bound(),
            HostWriteBound::ExactRange(0x100, 0x104)
        );
        // Consuming resets to Unknown.
        assert_eq!(
            clean_handoff::take_host_call_write_bound(),
            HostWriteBound::Unknown
        );
        // Clearing host tx hints cancels any subsequent declaration.
        clean_handoff::set_host_tx_prefix_clean(true);
        clean_handoff::clear_host_tx_hints();
        clean_handoff::declare_audited_host_call_writes(HostWriteBound::Unchanged);
        assert_eq!(
            clean_handoff::take_host_call_write_bound(),
            HostWriteBound::Unknown
        );
    }

    // Step guard clears both step flags on drop.
    {
        let _guard = clean_handoff::arm_for_step(true);
        clean_handoff::set_post_yield_executor_clean(true);
        assert!(clean_handoff::is_post_yield_executor_clean());
    }
    assert!(!clean_handoff::take_proven_clean_for_next_reconcile());
    assert!(!clean_handoff::is_post_yield_executor_clean());
}

#[test]
fn clean_handoff_prefix_requires_active_host_call_and_cannot_leak_across_non_host_resumes() {
    use crate::recompiled::clean_handoff::{self, HostWriteBound};

    clean_handoff::clear_all();
    assert!(!clean_handoff::in_host_call());

    // Outside any `HostCallCleanGuard` (e.g. `HostInterruptAccepted` resume),
    // attempting to arm `HOST_TX_PREFIX_CLEAN` must be ignored.
    clean_handoff::set_host_tx_prefix_clean(true);
    assert!(!clean_handoff::take_host_tx_prefix_clean());
    clean_handoff::declare_audited_host_call_writes(HostWriteBound::Unchanged);
    assert_eq!(
        clean_handoff::take_host_call_write_bound(),
        HostWriteBound::Unknown,
        "prefix arming outside a host call must never authorize a write bound"
    );

    // Clearing `PROVEN_CLEAN_FOR_NEXT_RECONCILE` outside a host call also
    // drops any stale host-tx hints.
    clean_handoff::arm_proven_clean_for_next_reconcile();
    clean_handoff::clear_proven_clean_for_next_reconcile();
    assert!(!clean_handoff::take_proven_clean_for_next_reconcile());
    assert!(!clean_handoff::take_host_tx_prefix_clean());

    // Nested host call guards track depth accurately and clear hints on unwind/drop.
    {
        let _outer = clean_handoff::arm_for_host_call(true);
        assert!(clean_handoff::in_host_call());
        {
            let _inner = clean_handoff::arm_for_host_call(false);
            assert!(clean_handoff::in_host_call());
            assert!(!clean_handoff::take_host_tx_prefix_clean());
        }
        assert!(
            clean_handoff::in_host_call(),
            "dropping inner guard must keep outer host call active"
        );
        assert!(
            !clean_handoff::take_host_tx_prefix_clean(),
            "inner host call exit must leave outer prefix fail-closed"
        );
    }
    assert!(!clean_handoff::in_host_call());
}

#[test]
fn public_write_guest_physical_ignores_post_yield_executor_clean_and_clears_it() {
    use crate::recompiled::clean_handoff;

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let words = [0x2402_0001u32, 0x03e0_0008, 0, 0];
    let rom = words
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
    crate::load_rom_with_fixed_pi_latency(rom.clone(), 1);

    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(ORDERED_WRITER_BANK, ORDERED_WRITER_ENTRY, words.to_vec()).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                ORDERED_WRITER_BANK,
                ordered_writer_runner,
                ProgramArtifactIdentity::new([0xb1; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(ORDERED_WRITER_BANK, ORDERED_WRITER_ENTRY),
            InstructionBudget::new(2).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(vec![(ORDERED_WRITER_HOST.get(), ordered_writer_host)]).unwrap(),
        ProgramArtifactIdentity::new([0xb2; 32]),
    );
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), Vec::new())
            .unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let mut bootstrap = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    bootstrap
        .publish_resident_rom_image(0, ORDERED_WRITER_ENTRY.get(), 16)
        .unwrap();
    let validated = bootstrap.commit().unwrap();
    boot_thread0_validated_catalog_generation_program_v1(
        validated,
        install,
        test_boot_context(ORDERED_WRITER_ENTRY),
        0x0ae1,
        10,
    )
    .unwrap();

    // First verify the crate-internal executor queue-mirror entry point commits
    // a clean post-yield write accurately when `POST_YIELD_EXECUTOR_CLEAN` is armed.
    clean_handoff::set_post_yield_executor_clean(true);
    assert!(
        crate::recompiled::write_guest_physical_from_executor_queue_mirror(
            0x7008,
            &[0x11, 0x22, 0x33, 0x44]
        )
    );
    assert_eq!(
        crate::recompiled::read_guest_physical(0x7008, 4).unwrap(),
        vec![0x11, 0x22, 0x33, 0x44]
    );

    // Now arm `POST_YIELD_EXECUTOR_CLEAN`, inject an undeclared raw poke at
    // 0x700c, and call PUBLIC `write_guest_physical` at 0x7000. Because the
    // public API clears and ignores `POST_YIELD_EXECUTOR_CLEAN`, it MUST run a
    // full view commit and panic loudly on the undeclared poke at 0x700c.
    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    assert!(!rdram.is_null() && rdram_len > 0x7010);
    unsafe {
        fn64_runtime::RdramPtr::from_storage_ptr(rdram)
            .write_u8(fn64_runtime::RdramAddr::from_offset(0x700c), 0xee);
    }
    clean_handoff::set_post_yield_executor_clean(true);
    let panic_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = crate::recompiled::write_guest_physical(0x7000, &[0x99]);
    }));
    assert!(
        !clean_handoff::is_post_yield_executor_clean(),
        "public write_guest_physical must clear POST_YIELD_EXECUTOR_CLEAN"
    );
    let panic_payload = panic_result.expect_err(
        "public write_guest_physical must ignore POST_YIELD_EXECUTOR_CLEAN and catch undeclared writes outside its span",
    );
    let panic_msg = panic_payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic_payload.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        panic_msg.contains("outside every attributed writer declaration")
            && panic_msg.contains("0x0000700c"),
        "expected undeclared write panic naming 0x0000700c, got: {panic_msg:?}"
    );
    clean_handoff::clear_all();
}

#[cfg(debug_assertions)]
#[test]
fn clean_handoff_debug_net_catches_injected_write_in_reconcile_and_reused_commit() {
    use crate::recompiled::clean_handoff;

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let words = [0x2402_0001u32, 0x03e0_0008, 0, 0];
    let rom = words
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
    crate::load_rom_with_fixed_pi_latency(rom.clone(), 1);

    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(ORDERED_WRITER_BANK, ORDERED_WRITER_ENTRY, words.to_vec()).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                ORDERED_WRITER_BANK,
                ordered_writer_runner,
                ProgramArtifactIdentity::new([0xb3; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(ORDERED_WRITER_BANK, ORDERED_WRITER_ENTRY),
            InstructionBudget::new(2).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(vec![(ORDERED_WRITER_HOST.get(), ordered_writer_host)]).unwrap(),
        ProgramArtifactIdentity::new([0xb4; 32]),
    );
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), Vec::new())
            .unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let mut bootstrap = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    bootstrap
        .publish_resident_rom_image(0, ORDERED_WRITER_ENTRY.get(), 16)
        .unwrap();
    let validated = bootstrap.commit().unwrap();
    boot_thread0_validated_catalog_generation_program_v1(
        validated,
        install,
        test_boot_context(ORDERED_WRITER_ENTRY),
        0x0ae2,
        10,
    )
    .unwrap();

    let live = with_host(|host| host.canonical_recompiled_program.clone()).unwrap();
    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    assert!(!rdram.is_null() && rdram_len > 0x7010);

    // Inject an undeclared write inside a supposed zero-write gap.
    unsafe {
        fn64_runtime::RdramPtr::from_storage_ptr(rdram)
            .write_u8(fn64_runtime::RdramAddr::from_offset(0x7004), 0x77);
    }

    // Case A: `reconcile_before_dispatch` with `PROVEN_CLEAN_FOR_NEXT_RECONCILE`
    // armed must trip the barrier-free full-scan debug cross-check.
    clean_handoff::arm_proven_clean_for_next_reconcile();
    let reconcile_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let storage = unsafe { std::slice::from_raw_parts_mut(rdram, rdram_len) };
        let mem = Rdram::new(storage);
        live.reconcile_before_dispatch(&mem);
    }));
    let reconcile_payload = reconcile_panic.expect_err(
        "debug cross-check in reconcile_before_dispatch must catch writes injected across a clean handoff",
    );
    let reconcile_msg = reconcile_payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| reconcile_payload.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        reconcile_msg.contains("clean-handoff reconcile disagreed"),
        "expected clean-handoff reconcile mismatch panic, got: {reconcile_msg:?}"
    );

    // Case B: `invalidate_pending_physical_writes_reusing_changed` with a false
    // empty reused-changed list must trip the barrier-free full-scan debug check.
    let reused_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
        let rdram_guard = unsafe { crate::rdram_view::ProcessRdram::new(rdram, rdram_len) };
        let view = rdram_guard.view();
        live.invalidate_pending_physical_writes_reusing_changed(
            &view,
            |physical| unsafe { storage.read_u8(fn64_runtime::RdramAddr::from_offset(physical)) },
            Vec::new(),
        );
    }));
    let reused_payload = reused_panic.expect_err(
        "debug cross-check in invalidate_pending_physical_writes_reusing_changed must catch writes omitted from reused_changed",
    );
    let reused_msg = reused_payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| reused_payload.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        reused_msg.contains("reused changed-range list disagrees"),
        "expected reused changed-range mismatch panic, got: {reused_msg:?}"
    );
    clean_handoff::clear_all();
}

#[test]
fn cross_coroutine_os_recv_mesg_exact_range_interleaved_with_other_host_call_preserves_journal() {
    const INTERLEAVE_BANK: BankId = BankId::new(0x0ae3);
    const RECV_ENTRY: GuestPc = GuestPc::new(0x8000_7000);
    const RECV_AFTER_CREATE_MQ: GuestPc = GuestPc::new(0x8000_7004);
    const RECV_AFTER_SPAWN: GuestPc = GuestPc::new(0x8000_7008);
    const RECV_AFTER_RECV: GuestPc = GuestPc::new(0x8000_700c);
    const SENDER_ENTRY: GuestPc = GuestPc::new(0x8000_7010);
    const SENDER_AFTER_WRITE: GuestPc = GuestPc::new(0x8000_7014);
    const SENDER_AFTER_SEND: GuestPc = GuestPc::new(0x8000_7018);

    const HOST_CREATE_MQ: GuestPc = GuestPc::new(0x8000_8100);
    const HOST_SPAWN_SENDER: GuestPc = GuestPc::new(0x8000_8104);
    const HOST_RECV_MESG: GuestPc = GuestPc::new(0x8000_8108);
    const HOST_UNAUDITED_WRITE: GuestPc = GuestPc::new(0x8000_810c);
    const HOST_SEND_MESG: GuestPc = GuestPc::new(0x8000_8110);

    const MQ_VADDR: u64 = 0xffff_ffff_8000_7000;
    const MQ_BUF_VADDR: u64 = 0xffff_ffff_8000_7018;
    const RECV_OUT_VADDR: u64 = 0xffff_ffff_8000_7020;
    const SENDER_SCRATCH_PHYS: u32 = 0x7024;
    const SENT_MSG: u32 = 0x1234_5678;

    fn spawn_sender_host(_ctx: &mut RsContext, mem: &mut Rdram<'_>) {
        let mut create_ctx = crate::RecompContext::zeroed();
        create_ctx.r4 = 0xffff_ffff_8000_a000; // OSThread*
        create_ctx.r5 = 2; // id
        create_ctx.r6 = u64::from(SENDER_ENTRY.get()); // entry
        create_ctx.r7 = 0; // arg
        // o32 stack args: sp+16 = stack top, sp+20 = priority
        let sp = 0x9800u32;
        create_ctx.r29 = 0xffff_ffff_8000_0000 | u64::from(sp);
        let rdram = mem.as_mut_slice().as_mut_ptr();
        unsafe {
            let ptr = fn64_runtime::RdramPtr::from_storage_ptr(rdram);
            ptr.write_u32(fn64_runtime::RdramAddr::from_offset(sp + 16), 0x8000_9000);
            ptr.write_u32(fn64_runtime::RdramAddr::from_offset(sp + 20), 5);
            crate::osCreateThread_recomp(rdram, &mut create_ctx);
            let mut start_ctx = crate::RecompContext::zeroed();
            start_ctx.r4 = 0xffff_ffff_8000_a000;
            crate::osStartThread_recomp(rdram, &mut start_ctx);
        }
    }

    fn unaudited_writer_host(_ctx: &mut RsContext, mem: &mut Rdram<'_>) {
        // Unaudited host shim writing a watched byte while Thread 1 is parked
        // inside `osRecvMesg_recomp`.
        unsafe {
            fn64_runtime::RdramPtr::from_storage_ptr(mem.as_mut_slice().as_mut_ptr())
                .write_u8(fn64_runtime::RdramAddr::from_offset(SENDER_SCRATCH_PHYS), 0xa5);
        }
    }

    fn interleave_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        ctx: &mut RsContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        match entry.pc {
            RECV_ENTRY => {
                ctx.set_r(4, MQ_VADDR);
                ctx.set_r(5, MQ_BUF_VADDR);
                ctx.set_r(6, 2);
                BlockRun::new(
                    BlockExit::HostCall {
                        vram: HOST_CREATE_MQ,
                        resume: ExecutionKey::new(INTERLEAVE_BANK, RECV_AFTER_CREATE_MQ),
                    },
                    1,
                )
            }
            RECV_AFTER_CREATE_MQ => BlockRun::new(
                BlockExit::HostCall {
                    vram: HOST_SPAWN_SENDER,
                    resume: ExecutionKey::new(INTERLEAVE_BANK, RECV_AFTER_SPAWN),
                },
                1,
            ),
            RECV_AFTER_SPAWN => {
                ctx.set_r(4, MQ_VADDR);
                ctx.set_r(5, RECV_OUT_VADDR);
                ctx.set_r(6, 1); // OS_MESG_BLOCK
                BlockRun::new(
                    BlockExit::HostCall {
                        vram: HOST_RECV_MESG,
                        resume: ExecutionKey::new(INTERLEAVE_BANK, RECV_AFTER_RECV),
                    },
                    1,
                )
            }
            RECV_AFTER_RECV => BlockRun::new(BlockExit::ThreadReturn, 1),
            SENDER_ENTRY => BlockRun::new(
                BlockExit::HostCall {
                    vram: HOST_UNAUDITED_WRITE,
                    resume: ExecutionKey::new(INTERLEAVE_BANK, SENDER_AFTER_WRITE),
                },
                1,
            ),
            SENDER_AFTER_WRITE => {
                ctx.set_r(4, MQ_VADDR);
                ctx.set_r(5, u64::from(SENT_MSG));
                ctx.set_r(6, 1); // OS_MESG_BLOCK
                BlockRun::new(
                    BlockExit::HostCall {
                        vram: HOST_SEND_MESG,
                        resume: ExecutionKey::new(INTERLEAVE_BANK, SENDER_AFTER_SEND),
                    },
                    1,
                )
            }
            SENDER_AFTER_SEND => BlockRun::new(BlockExit::ThreadReturn, 1),
            pc => panic!("unexpected interleave test PC {pc}"),
        }
    }

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let words = [0u32; 16]; // 64 bytes: 0x7000..0x7040 covers MQ, recv output, and sender scratch
    let rom = words
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
    crate::load_rom_with_fixed_pi_latency(rom.clone(), 1);

    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(INTERLEAVE_BANK, RECV_ENTRY, words.to_vec()).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                INTERLEAVE_BANK,
                interleave_runner,
                ProgramArtifactIdentity::new([0xb5; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(INTERLEAVE_BANK, RECV_ENTRY),
            InstructionBudget::new(4).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(vec![
            (HOST_CREATE_MQ.get(), os_create_mesg_queue as RecompFunc),
            (HOST_SPAWN_SENDER.get(), spawn_sender_host as RecompFunc),
            (HOST_RECV_MESG.get(), os_recv_mesg as RecompFunc),
            (HOST_UNAUDITED_WRITE.get(), unaudited_writer_host as RecompFunc),
            (HOST_SEND_MESG.get(), os_send_mesg as RecompFunc),
        ])
        .unwrap(),
        ProgramArtifactIdentity::new([0xb6; 32]),
    );
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), Vec::new())
            .unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let mut bootstrap = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    bootstrap
        .publish_resident_rom_image(0, RECV_ENTRY.get(), 64)
        .unwrap();
    let validated = bootstrap.commit().unwrap();
    boot_thread0_validated_catalog_generation_program_v1(
        validated,
        install,
        test_boot_context(RECV_ENTRY),
        1,
        10,
    )
    .unwrap();

    crate::run_to_idle();

    // Both Thread 2's unaudited write and Thread 1's `osRecvMesg` ExactRange
    // write landed in watched RDRAM and were attributed cleanly in the journal.
    let recv_bytes = crate::recompiled::read_guest_physical(0x7020, 4).unwrap();
    assert_eq!(recv_bytes, SENT_MSG.to_be_bytes());
    let scratch_byte = crate::recompiled::read_guest_physical(SENDER_SCRATCH_PHYS, 1).unwrap();
    assert_eq!(scratch_byte, vec![0xa5]);

    let evidence = catalog_generation_install_evidence_snapshot()
        .unwrap()
        .mutation_journal
        .unwrap();
    assert!(
        evidence.open_host_transactions.is_empty(),
        "both coroutines must close their host transactions cleanly"
    );
    assert!(
        evidence.entries.iter().any(|entry| {
            entry.declared_writes.iter().any(|w| w.channel == WriterChannel::HostAbi)
                && entry
                    .changed_ranges
                    .iter()
                    .any(|r| r.physical_start <= SENDER_SCRATCH_PHYS && r.physical_end > SENDER_SCRATCH_PHYS)
        }),
        "Thread 2's unaudited host write at 0x7024 must be recorded in the journal"
    );
    assert!(
        evidence.entries.iter().any(|entry| {
            entry.declared_writes.iter().any(|w| w.channel == WriterChannel::HostAbi)
                && entry
                    .changed_ranges
                    .iter()
                    .any(|r| r.physical_start <= 0x7020 && r.physical_end >= 0x7024)
        }),
        "Thread 1's osRecvMesg ExactRange write at 0x7020..0x7024 must be recorded in the journal"
    );
    for pair in evidence.entries.windows(2) {
        assert_eq!(
            pair[0].after_sha256, pair[1].before_sha256,
            "mutation journal hash chain must remain contiguous across interleaved coroutines"
        );
    }
}

#[test]
fn poisoned_mutation_owner_still_traps_on_clean_return_with_unwatched_queued_store() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let words = [0x2402_0001u32, 0x03e0_0008, 0, 0];
    let rom = words
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
    crate::load_rom_with_fixed_pi_latency(rom.clone(), 1);

    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(ORDERED_WRITER_BANK, ORDERED_WRITER_ENTRY, words.to_vec()).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                ORDERED_WRITER_BANK,
                ordered_writer_runner,
                ProgramArtifactIdentity::new([0xc3; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(ORDERED_WRITER_BANK, ORDERED_WRITER_ENTRY),
            InstructionBudget::new(2).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(vec![(ORDERED_WRITER_HOST.get(), ordered_writer_host)]).unwrap(),
        ProgramArtifactIdentity::new([0xc4; 32]),
    );
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), Vec::new())
            .unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let mut bootstrap = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    bootstrap
        .publish_resident_rom_image(0, ORDERED_WRITER_ENTRY.get(), 16)
        .unwrap();
    let validated = bootstrap.commit().unwrap();
    boot_thread0_validated_catalog_generation_program_v1(
        validated,
        install,
        test_boot_context(ORDERED_WRITER_ENTRY),
        0x0ae4,
        10,
    )
    .unwrap();

    let live = with_host(|host| host.canonical_recompiled_program.clone()).unwrap();
    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    assert!(!rdram.is_null() && rdram_len > 0x7010);

    // Simulate a prior invariant failure that poisoned the mutation owner
    // (for instance after catching an unwind in a test or harness).
    live.mutation_state
        .as_ref()
        .unwrap()
        .borrow_mut()
        .poison("injected test poison".to_owned());

    // Queue an unwatched stack/heap store while leaving watched RDRAM bytes
    // unchanged: the clean-return fast path must still trap on the poisoned
    // owner rather than returning cleanly or re-arming the barrier.
    PENDING_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().push((0x1000, 4)));
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let storage = unsafe { std::slice::from_raw_parts_mut(rdram, rdram_len) };
        let mem = Rdram::new(storage);
        live.invalidate_pending_physical_writes(&mem);
    }));
    PENDING_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    let payload = panic.expect_err("poisoned mutation owner must panic on clean-return fast path");
    let msg = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        msg.contains("canonical executable mutation owner is poisoned"),
        "expected poison panic, got: {msg:?}"
    );
}

/// Takes this thread's guard barrier down when a test ends, panicking or not,
/// so process-global barrier state never names freed memory.
struct BarrierTeardown;
impl Drop for BarrierTeardown {
    fn drop(&mut self) {
        crate::write_barrier::guard::teardown();
    }
}

/// A sealed state over two pages of a four-page allocation, with the guard
/// barrier bound and armed over it (a no-op unless `FN64_MPROTECT_BARRIER=1`),
/// and one watched byte then written. Returns the changed physical byte.
fn armed_state_with_one_unabsorbed_byte(
    rdram: &mut crate::write_barrier::PageAlignedRdram,
) -> (CanonicalExecutableMutationStateV1, u32) {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    let page = crate::write_barrier::page_size();
    let watched = [(0u32, (page * 2) as u32)];
    let mut state = CanonicalExecutableMutationStateV1::new(&watched);
    {
        let view = fn64_runtime::RdramView::from_storage(rdram);
        state.seal_with(|physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical)));
    }
    crate::write_barrier::guard::bind(rdram.as_ptr(), rdram.len(), &watched);
    assert_eq!(
        crate::write_barrier::guard::active(),
        crate::write_barrier::requested(),
        "FN64_MPROTECT_BARRIER requested the fault path but the guard is unusable"
    );
    crate::write_barrier::guard::arm_after_proven_clean();
    let physical = (page + 0x10) as u32;
    rdram[(physical ^ 3) as usize] ^= 0xff;
    assert_barrier_recorded_the_write();
    (state, physical)
}

/// Under `FN64_MPROTECT_BARRIER=1`, the barrier armed and the write faulted,
/// so the tests exercise the barrier read rather than a full scan.
fn assert_barrier_recorded_the_write() {
    if crate::write_barrier::requested() {
        let (armed, _, _, dirty_len) = crate::write_barrier::guard::state_snapshot_for_test();
        assert!(armed, "the clean arm must arm");
        assert!(dirty_len > 0, "the watched write must fault into the dirty set");
    }
}

/// A caught reconcile mismatch must not let the next reconcile pass (#355).
///
/// `matches_view` consumed the barrier window before the mismatch panicked,
/// and the barrier stayed armed, so without poisoning a second read sees an
/// empty window and accepts the unabsorbed byte.
#[test]
#[cfg_attr(
    not(any(target_os = "macos", all(windows, target_arch = "x86_64"))),
    ignore = "needs a native write barrier"
)]
fn a_caught_reconcile_mismatch_still_traps_at_the_next_reconcile() {
    let page = crate::write_barrier::page_size();
    let mut rdram = crate::write_barrier::PageAlignedRdram::new(page * 4).expect("mmap");
    let _teardown = BarrierTeardown;
    let (mut state, _) = armed_state_with_one_unabsorbed_byte(&mut rdram);
    let view = fn64_runtime::RdramView::from_storage(&rdram);
    let mut reconcile = || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if !state.reconcile_matched_before_dispatch(&view) {
                let snapshot = state.read_snapshot_from_view(&view);
                state.reconcile_snapshot_before_dispatch(snapshot);
            }
        }))
    };
    reconcile().expect_err("the first reconcile must trap the unjournaled byte");
    reconcile().expect_err("a caught mismatch must not let the next reconcile pass");
    assert!(state.poison.is_some(), "a mismatch panic must poison the owner");
    assert!(
        !state.matches_view(&view),
        "the next read must not report the unabsorbed byte as clean"
    );
}

/// A caught undeclared-commit panic must not let the next boundary see an
/// empty change set (#355). `changed_ranges_from_view` consumed the window
/// and `commit_changed` panicked before adopting it.
#[test]
#[cfg_attr(
    not(any(target_os = "macos", all(windows, target_arch = "x86_64"))),
    ignore = "needs a native write barrier"
)]
fn a_caught_undeclared_commit_still_reports_the_byte_at_the_next_boundary() {
    let page = crate::write_barrier::page_size();
    let mut rdram = crate::write_barrier::PageAlignedRdram::new(page * 4).expect("mmap");
    let _teardown = BarrierTeardown;
    let (mut state, physical) = armed_state_with_one_unabsorbed_byte(&mut rdram);
    let view = fn64_runtime::RdramView::from_storage(&rdram);
    let changed = state
        .changed_ranges_from_view(&view)
        .expect("watched range is mapped");
    assert_eq!(changed, [(physical, physical + 1)]);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.commit_from_view(&view, changed, vec![], vec![]);
    }))
    .expect_err("an undeclared executable change must trap");
    assert_eq!(
        state.changed_ranges_from_view(&view),
        Some(vec![(physical, physical + 1)]),
        "the next boundary must still see the byte the panicked commit did not adopt"
    );
    assert!(state.poison.is_some(), "an undeclared-commit panic must poison the owner");
}

/// A host flush whose view cannot answer must not ask that view again (#355).
///
/// The partial view stops short of a changed watched byte, so the first
/// `changed_ranges_from_view` consumes the barrier window and returns `None`.
/// Handing the same view down took a second consuming read, which saw an
/// empty window and left the baseline stale.
#[test]
fn host_flush_with_an_unanswering_view_still_advances_the_baseline() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let words = [0x2402_0001u32, 0x03e0_0008, 0, 0];
    let rom = words
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect::<Vec<_>>();
    crate::load_rom_with_fixed_pi_latency(rom.clone(), 1);

    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(ORDERED_WRITER_BANK, ORDERED_WRITER_ENTRY, words.to_vec()).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                ORDERED_WRITER_BANK,
                ordered_writer_runner,
                ProgramArtifactIdentity::new([0xd3; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(ORDERED_WRITER_BANK, ORDERED_WRITER_ENTRY),
            InstructionBudget::new(2).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(vec![(ORDERED_WRITER_HOST.get(), ordered_writer_host)]).unwrap(),
        ProgramArtifactIdentity::new([0xd4; 32]),
    );
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), Vec::new())
            .unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let mut bootstrap = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    bootstrap
        .publish_resident_rom_image(0, ORDERED_WRITER_ENTRY.get(), 16)
        .unwrap();
    let validated = bootstrap.commit().unwrap();
    let thread = 0x0ae8;
    boot_thread0_validated_catalog_generation_program_v1(
        validated,
        install,
        test_boot_context(ORDERED_WRITER_ENTRY),
        thread,
        10,
    )
    .unwrap();
    let _teardown = BarrierTeardown;

    let live = with_host(|host| host.canonical_recompiled_program.clone()).unwrap();
    let state = live.mutation_state.clone().unwrap();
    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    let read = |physical| unsafe { storage.read_u8(fn64_runtime::RdramAddr::from_offset(physical)) };
    {
        // Seals the baseline and, under `FN64_MPROTECT_BARRIER=1`, binds and
        // arms the barrier over it. The view ends before the raw write below.
        let full = unsafe { std::slice::from_raw_parts(rdram, rdram_len) };
        let full_view = fn64_runtime::RdramView::from_storage(full);
        live.reconcile_before_dispatch_from_view(&full_view, read);
    }
    assert_eq!(
        crate::write_barrier::guard::active(),
        crate::write_barrier::requested(),
        "FN64_MPROTECT_BARRIER requested the fault path but the guard is unusable"
    );
    let watched = state.borrow().watched_ranges_slice().to_vec();
    let physical = watched[0].0 + 4;
    assert!(physical < watched[0].1);

    let token = state.borrow_mut().begin_host_transaction(
        thread,
        ORDERED_WRITER_HOST,
        ExecutionKey::new(ORDERED_WRITER_BANK, ORDERED_WRITER_ENTRY),
    );
    let address = fn64_runtime::RdramAddr::from_offset(physical);
    unsafe { storage.write_u8(address, !storage.read_u8(address)) };
    assert_barrier_recorded_the_write();

    let full = unsafe { std::slice::from_raw_parts(rdram, rdram_len) };
    let full_view = fn64_runtime::RdramView::from_storage(full);
    let partial = &full[..(physical & !3) as usize];
    let partial_view = fn64_runtime::RdramView::from_storage(partial);
    live.flush_active_host_abi_transaction_from_view(
        thread,
        read,
        Some(&partial_view),
        clean_handoff::HostWriteBound::Unknown,
    );
    assert_eq!(
        state.borrow().changed_ranges_in_spans(&full_view, &watched),
        Some(Vec::new()),
        "the flush must advance the baseline over the byte its view could not reach"
    );
    state.borrow_mut().finish_host_transaction(token);
    PENDING_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
}

/// Each range that a span touches with the spans that do.
type Touched = Vec<(u32, Vec<(u32, u32)>)>;

/// The ranges that `spans` lead to and the changes found in them, once by the
/// search and once by asking every watched range about every span.
fn searched_and_asked(
    state: &CanonicalExecutableMutationStateV1,
    view: &fn64_runtime::RdramView<'_>,
    spans: &[(u32, u32)],
) -> [(Touched, Vec<(u32, u32)>); 2] {
    let set = crate::write_barrier::DirtySpanSet::try_new(spans).unwrap();
    let mut found = Vec::new();
    let mut starts = Vec::new();
    for (range, touching) in state.dirty_candidates(set) {
        starts.push((range.physical_start, touching.to_vec()));
        assert!(range.changed_ranges_within(view, touching, &mut found));
    }
    let ranges = state.watched_ranges_slice().iter().map(|&(start, end)| {
        let touching = spans.iter().filter(|&&(lo, hi)| lo < end && start < hi);
        (start, touching.copied().collect::<Vec<_>>())
    });
    let asked = ranges.filter(|(_, touching)| !touching.is_empty()).collect();
    let all = state.changed_ranges_in_spans(view, spans).unwrap();
    [(starts, found), (asked, all)]
}

fn sealed_state(watched: &[(u32, u32)], storage: &[u8]) -> CanonicalExecutableMutationStateV1 {
    PENDING_ATTRIBUTED_EXECUTABLE_WRITES.with(|pending| pending.borrow_mut().clear());
    let view = fn64_runtime::RdramView::from_storage(storage);
    let mut state = CanonicalExecutableMutationStateV1::new(watched);
    state.seal_with(|physical| view.read_u8(fn64_runtime::RdramAddr::from_offset(physical)));
    state
}

/// Every way to watch six bytes against every list of spans over them, with
/// every byte changed: none, touching, equal, inside, across, at both ends.
#[test]
fn the_search_finds_what_asking_every_range_finds_for_every_small_layout() {
    const BYTES: u32 = 6;
    /// Off a word boundary, so that spans share words with their neighbours.
    const BASE: u32 = 0x101;
    let baseline = vec![0u8; 0x200];
    let changed = vec![0xffu8; 0x200];
    let view = fn64_runtime::RdramView::from_storage(&changed);
    // Each byte is outside, starts a piece or continues the one before it.
    let layouts: Vec<Vec<(u32, u32)>> = (0..3u32.pow(BYTES))
        .filter_map(|code| {
            let mut pieces: Vec<(u32, u32)> = Vec::new();
            for byte in 0..BYTES {
                let at = BASE + byte;
                match code / 3u32.pow(byte) % 3 {
                    0 => {}
                    1 => pieces.push((at, at + 1)),
                    _ => pieces.last_mut().filter(|piece| piece.1 == at)?.1 += 1,
                }
            }
            Some(pieces)
        })
        .collect();
    let apart = |pieces: &&Vec<(u32, u32)>| {
        !pieces.is_empty() && pieces.windows(2).all(|pair| pair[0].1 < pair[1].0)
    };
    assert_eq!(layouts.len(), 233);
    assert_eq!(layouts.iter().filter(apart).count(), 63);
    for watched in layouts.iter().filter(apart) {
        let state = sealed_state(watched, &baseline);
        for spans in &layouts {
            let [searched, asked] = searched_and_asked(&state, &view, spans);
            assert_eq!(searched, asked, "watched {watched:x?}, spans {spans:x?}");
        }
    }
}

/// Many ranges and spans of all sizes, and bytes that mostly did not change.
#[test]
fn the_search_finds_what_asking_every_range_finds_in_random_layouts() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move |below: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 33) as u32 % below
    };
    let mut pieces = |gap: u32| {
        let (mut at, mut pieces) = (next(64), Vec::new());
        while at < 0xf00 {
            let end = at + 1 + next(90);
            pieces.push((at, end));
            at = end + gap + next(120);
        }
        pieces
    };
    let baseline = vec![0u8; 0x1000];
    for round in 0..300u32 {
        let (watched, spans) = (pieces(1), pieces(0));
        let mut live = baseline.clone();
        for byte in live.iter_mut().skip(round as usize % 7).step_by(7) {
            *byte = 1;
        }
        let view = fn64_runtime::RdramView::from_storage(&live);
        let state = sealed_state(&watched, &baseline);
        for spans in [&spans[..], &spans[..1], &spans[spans.len() - 1..], &[]] {
            let [searched, asked] = searched_and_asked(&state, &view, spans);
            assert_eq!(searched, asked, "watched {watched:x?}, spans {spans:x?}");
        }
    }
}

/// The ranges between two spans far apart are what the search is there to skip.
#[test]
fn ranges_that_no_span_touches_are_not_visited() {
    let watched: Vec<_> = (0..200).map(|index| (index * 16, index * 16 + 8)).collect();
    let state = CanonicalExecutableMutationStateV1::new(&watched);
    let visited = |spans: &[(u32, u32)]| {
        let set = crate::write_barrier::DirtySpanSet::try_new(spans).unwrap();
        let ranges = state.dirty_candidates(set);
        ranges.map(|(range, _)| range.physical_start).collect::<Vec<_>>()
    };
    assert_eq!(visited(&[(4, 6), (3190, 3200)]), [0, 3184]);
    // In the gap behind a range, up to the next one, and across both.
    assert!(visited(&[(8, 16)]).is_empty());
    assert_eq!(visited(&[(7, 16), (16, 17)]), [0, 16]);
    // Two spans in one range name it once.
    assert_eq!(visited(&[(16, 18), (20, 22)]), [16]);
}
