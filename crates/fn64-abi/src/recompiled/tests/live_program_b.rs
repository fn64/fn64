use super::*;

#[test]
fn canonical_publication_binds_prepared_generation_continuation() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let generation_word = 0x2402_0091u32;
    let generation_image = generation_word.to_be_bytes();
    let bytes = crate::test_support::process_lifetime_rdram_with_len(0x7000);
    for (index, byte) in generation_image.iter().copied().enumerate() {
        bytes[(0x80 + index) ^ 3] = byte;
    }

    let mut program = BlockProgram::new();
    for (bank, entry, word, identity) in [
        (PREPARED_STATIC_BANK, PREPARED_STATIC_ENTRY, 0u32, 0x90),
        (
            PREPARED_GENERATION_BANK,
            PREPARED_GENERATION_ENTRY,
            generation_word,
            0x91,
        ),
    ] {
        program
            .register(
                CodeBank::new(bank, entry, vec![word]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    prepared_generation_runner,
                    ProgramArtifactIdentity::new([identity; 32]),
                ),
            )
            .unwrap();
    }
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(PREPARED_STATIC_BANK, PREPARED_STATIC_ENTRY),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0x92; 32]),
    );
    let mut catalog = PrecompiledGenerationCatalog::new();
    catalog
        .register(
            PrecompiledGeneration::new(
                GenerationId::new(0x91),
                PREPARED_GENERATION_ENTRY,
                GuestPc::new(PREPARED_GENERATION_ENTRY.get() + 4),
                PREPARED_GENERATION_ENTRY,
                GuestPc::new(PREPARED_GENERATION_ENTRY.get() + 4),
                sha2::Sha256::digest(generation_image).into(),
                vec![PrecompiledShard::new(
                    PREPARED_GENERATION_BANK,
                    PREPARED_GENERATION_ENTRY,
                    GuestPc::new(PREPARED_GENERATION_ENTRY.get() + 4),
                )
                .unwrap()],
            )
            .unwrap(),
        )
        .unwrap();
    let generations = BackedPrecompiledGenerationCatalogV1::new(
        catalog,
        vec![PrecompiledGenerationBackingV1::new(
            GenerationId::new(0x91),
            vec![BackedExecutableSpanV1::new(PREPARED_GENERATION_ENTRY, 0x80, 4).unwrap()],
        )
        .unwrap()],
    )
    .unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let thread_id = 0xca91;

    // SAFETY: `bytes` remains live through the thread's final return.
    unsafe {
        boot_thread0_catalog_generation_program_v1(
            bytes.as_mut_ptr(),
            bytes.len(),
            install,
            test_boot_context(PREPARED_STATIC_ENTRY),
            thread_id,
            10,
        );
    }

    assert!(crate::run_one_step());
    let publications = copy_canonical_thread_publications_v1();
    let [CanonicalThreadPublicationV1::Exact(checkpoint)] = publications.as_slice() else {
        panic!("prepared generation did not publish an exact checkpoint: {publications:?}");
    };
    assert!(matches!(
        checkpoint.pending_exit,
        BlockExit::Fault(CpuFault {
            kind: CpuFaultKind::NoActiveGeneration,
            ..
        })
    ));
    assert_eq!(
        checkpoint.prepared_continuation,
        Some(CanonicalPreparedContinuationV1::InactiveGeneration {
            entry: ExecutionKey::new(PREPARED_GENERATION_BANK, PREPARED_GENERATION_ENTRY,),
        })
    );

    assert!(crate::run_one_step());
    assert!(crate::run_one_step());
    assert!(crate::is_thread_dead(thread_id));
}

#[test]
fn host_memory_api_write_is_journaled_as_host_abi() {
    // The point of the attributed host-memory API: a write from OUTSIDE the
    // guest still lands in the mutation journal with a declaring writer.
    // Writing the same bytes through `Rdram::as_mut_slice` declares
    // nothing, which is the hole this closes -- so this test fails if the
    // API ever stops bracketing its write in a child transaction.
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let image_a = 0x2402_0001u32.to_be_bytes();
    let image_b = 0x2402_0002u32.to_be_bytes();
    let bytes = crate::test_support::process_lifetime_rdram_with_len(0x6004);
    for (index, byte) in image_a.iter().copied().enumerate() {
        bytes[(0x80 + index) ^ 3] = byte;
    }
    let mut program = BlockProgram::new();
    for (bank, word, identity) in [
        (CATALOG_REWRITE_A, 0x2402_0001, 0x81),
        (CATALOG_REWRITE_B, 0x2402_0002, 0x82),
    ] {
        program
            .register(
                CodeBank::new(bank, CATALOG_REWRITE_ENTRY, vec![word]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    catalog_rewrite_runner,
                    ProgramArtifactIdentity::new([identity; 32]),
                ),
            )
            .unwrap();
    }
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(CATALOG_REWRITE_A, CATALOG_REWRITE_ENTRY),
            InstructionBudget::new(4).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0x83; 32]),
    );
    let mut catalog = PrecompiledGenerationCatalog::new();
    for (id, bank, image) in [
        (1, CATALOG_REWRITE_A, image_a),
        (2, CATALOG_REWRITE_B, image_b),
    ] {
        catalog
            .register(
                PrecompiledGeneration::new(
                    GenerationId::new(id),
                    CATALOG_REWRITE_ENTRY,
                    GuestPc::new(CATALOG_REWRITE_ENTRY.get() + 4),
                    CATALOG_REWRITE_ENTRY,
                    GuestPc::new(CATALOG_REWRITE_ENTRY.get() + 4),
                    sha2::Sha256::digest(image).into(),
                    vec![PrecompiledShard::new(
                        bank,
                        CATALOG_REWRITE_ENTRY,
                        GuestPc::new(CATALOG_REWRITE_ENTRY.get() + 4),
                    )
                    .unwrap()],
                )
                .unwrap(),
            )
            .unwrap();
    }
    let backing = |id| {
        PrecompiledGenerationBackingV1::new(
            GenerationId::new(id),
            vec![BackedExecutableSpanV1::new(CATALOG_REWRITE_ENTRY, 0x80, 4).unwrap()],
        )
        .unwrap()
    };
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing(2), backing(1)]).unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();

    // SAFETY: `bytes` remains live until the installed thread returns.
    unsafe {
        boot_thread0_catalog_generation_program_v1(
            bytes.as_mut_ptr(),
            bytes.len(),
            install,
            test_boot_context(CATALOG_REWRITE_ENTRY),
            0xca83,
            10,
        );
    }

    let before = catalog_generation_install_evidence_snapshot()
        .unwrap()
        .mutation_journal
        .unwrap()
        .entries
        .len();

    // Write image_b over the watched executable span through the public API.
    assert!(
        crate::recompiled::write_guest_physical(0x80, &image_b),
        "attributed host write was refused"
    );
    process_live_executable_writes_from_host();

    let journal = catalog_generation_install_evidence_snapshot()
        .unwrap()
        .mutation_journal
        .unwrap();
    assert_eq!(
        journal.entries.len(),
        before + 1,
        "host memory API write did not produce a journal entry"
    );
    let entry = journal.entries.last().unwrap();
    assert_eq!(
        entry.declared_writes[0].channel,
        WriterChannel::HostAbi,
        "host memory API write was not attributed to HostAbi"
    );
    assert!(
        entry
            .declared_writes
            .iter()
            .any(|declaration| declaration.physical_start <= 0x80
                && declaration.physical_end >= 0x84),
        "declaration does not cover the bytes written: {:?}",
        entry.declared_writes
    );

    // And the bytes actually landed.
    assert_eq!(
        crate::recompiled::read_guest_physical(0x80, 4).unwrap(),
        image_b.to_vec(),
        "read_guest_physical did not observe the write"
    );
}

#[test]
fn canonical_generation_cpu_write_retires_a_before_b_executes() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let image_a = 0x2402_0001u32.to_be_bytes();
    let image_b = 0x2402_0002u32.to_be_bytes();
    let mut bytes = crate::test_support::process_lifetime_rdram_with_len(0x6004);
    for (index, byte) in image_a.iter().copied().enumerate() {
        bytes[(0x80 + index) ^ 3] = byte;
    }
    let mut program = BlockProgram::new();
    for (bank, word, identity) in [
        (CATALOG_REWRITE_A, 0x2402_0001, 0x81),
        (CATALOG_REWRITE_B, 0x2402_0002, 0x82),
    ] {
        program
            .register(
                CodeBank::new(bank, CATALOG_REWRITE_ENTRY, vec![word]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    catalog_rewrite_runner,
                    ProgramArtifactIdentity::new([identity; 32]),
                ),
            )
            .unwrap();
    }
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(CATALOG_REWRITE_A, CATALOG_REWRITE_ENTRY),
            InstructionBudget::new(4).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0x83; 32]),
    );
    let mut catalog = PrecompiledGenerationCatalog::new();
    for (id, bank, image) in [
        (1, CATALOG_REWRITE_A, image_a),
        (2, CATALOG_REWRITE_B, image_b),
    ] {
        catalog
            .register(
                PrecompiledGeneration::new(
                    GenerationId::new(id),
                    CATALOG_REWRITE_ENTRY,
                    GuestPc::new(CATALOG_REWRITE_ENTRY.get() + 4),
                    CATALOG_REWRITE_ENTRY,
                    GuestPc::new(CATALOG_REWRITE_ENTRY.get() + 4),
                    sha2::Sha256::digest(image).into(),
                    vec![PrecompiledShard::new(
                        bank,
                        CATALOG_REWRITE_ENTRY,
                        GuestPc::new(CATALOG_REWRITE_ENTRY.get() + 4),
                    )
                    .unwrap()],
                )
                .unwrap(),
            )
            .unwrap();
    }
    let backing = |id| {
        PrecompiledGenerationBackingV1::new(
            GenerationId::new(id),
            vec![BackedExecutableSpanV1::new(CATALOG_REWRITE_ENTRY, 0x80, 4).unwrap()],
        )
        .unwrap()
    };
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing(2), backing(1)]).unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let thread_id = 0xca82;

    // SAFETY: `bytes` remains live until the installed thread returns.
    unsafe {
        boot_thread0_catalog_generation_program_v1(
            bytes.as_mut_ptr(),
            bytes.len(),
            install,
            test_boot_context(CATALOG_REWRITE_ENTRY),
            thread_id,
            10,
        );
    }

    assert!(crate::run_one_step());
    let after_cpu_write = catalog_generation_install_evidence_snapshot().unwrap();
    assert!(
        after_cpu_write.generations.active_segments.is_empty(),
        "generation A remained active across its committed executable write"
    );
    let cpu_journal = after_cpu_write.mutation_journal.unwrap();
    assert!(cpu_journal.sealed);
    assert_eq!(cpu_journal.entries.len(), 1);
    assert_eq!(
        cpu_journal.entries[0].declared_writes[0].channel,
        WriterChannel::CpuInstructionStore
    );
    assert_eq!(
        cpu_journal.entries[0].invalidated_generations,
        [GenerationId::new(1)]
    );
    assert_eq!(Rdram::new(&mut bytes).load_w(0xffff_ffff_8000_0010), 0);

    assert!(crate::run_one_step());
    let evidence = catalog_generation_install_evidence_snapshot().unwrap();
    assert_eq!(evidence.generations.active_segments.len(), 1);
    assert_eq!(
        evidence.generations.active_segments[0].generation,
        GenerationId::new(2)
    );
    assert_eq!(
        Rdram::new(&mut bytes).load_w(0xffff_ffff_8000_0010),
        0x0000_beef
    );
    fn64_cpu_runtime::notify_host_abi_write(0x80, 4);
    process_live_executable_writes_from_host();
    let after_host_write = catalog_generation_install_evidence_snapshot().unwrap();
    assert!(
        after_host_write.generations.active_segments.is_empty(),
        "host/DMA write notification did not retire generation B"
    );
    let host_journal = after_host_write.mutation_journal.unwrap();
    assert_eq!(host_journal.entries.len(), 2);
    assert_eq!(
        host_journal.entries[1].declared_writes[0].channel,
        WriterChannel::HostAbi
    );
    assert_eq!(
        host_journal.entries[1].invalidated_generations,
        [GenerationId::new(2)]
    );
    assert!(crate::run_one_step());
    assert!(crate::is_thread_dead(thread_id));
}

#[test]
fn interpreter_cpu_store_retires_generation_before_its_next_instruction() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    REWRITE_BUILDS.with(|builds| builds.borrow_mut().clear());
    REWRITE_B_ENTRIES.with(|entries| entries.borrow_mut().clear());
    let mut bytes = crate::test_support::process_lifetime_rdram_with_len(0x200);
    fn64_cpu_runtime::set_write_observer(None);
    fn64_cpu_runtime::set_guest_write_boundary_observer(None);
    {
        let mut mem = Rdram::new(&mut bytes);
        for (index, word) in REWRITE_A_WORDS.into_iter().enumerate() {
            mem.store_w(
                0xFFFF_FFFF_8000_0000
                    | u64::from(REWRITE_PHYSICAL + u32::try_from(index * 4).unwrap()),
                word,
            );
        }
    }
    let mut program = BlockProgram::new();
    let mut region = ExecutableRegion::new(
        REWRITE_ENTRY,
        GuestPc::new(REWRITE_ENTRY.get() + u32::try_from(REWRITE_A_WORDS.len() * 4).unwrap()),
    );
    region
        .install(
            &mut program,
            CodeBank::new(REWRITE_OLD_BANK, REWRITE_ENTRY, REWRITE_A_WORDS.to_vec()).unwrap(),
            GeneratedBankRunner::new(REWRITE_OLD_BANK, rewrite_interpreter_runner),
        )
        .unwrap();
    let thread_id = 0xC0DE;

    // SAFETY: `bytes` remains live until this thread returns below.
    unsafe {
        boot_thread0_block_program(
            bytes.as_mut_ptr(),
            bytes.len(),
            program,
            ExecutionKey::new(REWRITE_OLD_BANK, REWRITE_ENTRY),
            test_boot_context(REWRITE_ENTRY),
            rewrite_lookup,
            rewrite_transfer_lookup,
            InstructionBudget::new(13).unwrap(),
            thread_id,
            10,
        );
    }
    register_live_executable_region(
        REWRITE_PHYSICAL,
        REWRITE_PHYSICAL + u32::try_from(REWRITE_A_WORDS.len() * 4).unwrap(),
        region,
        rewrite_builder,
    );

    assert!(crate::run_one_step());
    let mem = Rdram::new(&mut bytes);
    assert_eq!(mem.load_w(0xFFFF_FFFF_8000_0020) as u32, 0x55);
    assert_eq!(mem.load_w(0xFFFF_FFFF_8000_0024) as u32, 0x66);
    assert_eq!(
        mem.load_w(0xFFFF_FFFF_8000_0010) as u32,
        0,
        "generation A executed its post-store sentinel before invalidation"
    );
    assert_eq!(mem.load_w(0xFFFF_FFFF_8000_0014) as u32, 0);
    let live = with_host(|host| host.recompiled_program.clone().unwrap());
    assert!(live
        .program
        .borrow()
        .code()
        .bank(REWRITE_OLD_BANK)
        .is_none());
    assert!(live
        .program
        .borrow()
        .code()
        .bank(REWRITE_NEW_BANK)
        .is_some());
    assert_eq!(
        live.resolve_entry(REWRITE_ENTRY).unwrap().bank,
        REWRITE_NEW_BANK
    );
    assert_eq!(
        live.resolve_entry(REWRITE_RESUME).unwrap(),
        ExecutionKey::new(REWRITE_NEW_BANK, REWRITE_RESUME)
    );
    assert_eq!(
        REWRITE_BUILDS.with(|builds| builds.borrow().clone()),
        vec![(
            1,
            std::iter::once(0x1122_3344)
                .chain(REWRITE_A_WORDS.into_iter().skip(1))
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>()
        )]
    );
    assert!(REWRITE_B_ENTRIES.with(|entries| entries.borrow().is_empty()));

    assert!(crate::run_one_step());
    let mem = Rdram::new(&mut bytes);
    assert_eq!(mem.load_w(0xFFFF_FFFF_8000_0010) as u32, 0);
    assert_eq!(mem.load_w(0xFFFF_FFFF_8000_0014) as u32, 2);
    assert_eq!(
        REWRITE_B_ENTRIES.with(|entries| entries.borrow().clone()),
        vec![ExecutionKey::new(REWRITE_NEW_BANK, REWRITE_RESUME)]
    );
    assert!(crate::run_one_step());
    assert!(crate::is_thread_dead(thread_id));
}

#[test]
fn pi_dma_rebuilds_executable_region_before_completion_is_observable() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    REWRITE_BUILDS.with(|builds| builds.borrow_mut().clear());
    let mut rom = vec![0u8; 0x100];
    rom[0x20..0x28].copy_from_slice(&[0x3c, 0x08, 0x12, 0x34, 0x35, 0x08, 0x56, 0x78]);
    crate::load_rom_with_fixed_pi_latency(rom, 5);
    let mut bytes = crate::test_support::process_lifetime_rdram_with_len(0x200);
    let mut program = BlockProgram::new();
    let mut region = ExecutableRegion::new(DMA_ENTRY, GuestPc::new(DMA_ENTRY.get() + 8));
    region
        .install(
            &mut program,
            CodeBank::new(DMA_OLD_BANK, DMA_ENTRY, vec![0, 0]).unwrap(),
            GeneratedBankRunner::new(DMA_OLD_BANK, dma_rewrite_runner),
        )
        .unwrap();
    let thread_id = 0xD00D;

    // SAFETY: `bytes` remains live until this thread returns below.
    unsafe {
        boot_thread0_block_program(
            bytes.as_mut_ptr(),
            bytes.len(),
            program,
            ExecutionKey::new(DMA_OLD_BANK, DMA_ENTRY),
            test_boot_context(DMA_ENTRY),
            dma_lookup,
            dma_transfer_lookup,
            InstructionBudget::new(8).unwrap(),
            thread_id,
            10,
        );
    }
    register_live_executable_region(DMA_PHYSICAL, DMA_PHYSICAL + 8, region, dma_rewrite_builder);

    assert!(crate::run_one_step());
    assert_eq!(crate::host::sim_time(), 5);
    let live = with_host(|host| host.recompiled_program.clone().unwrap());
    assert!(live.program.borrow().code().bank(DMA_OLD_BANK).is_none());
    assert_eq!(live.resolve_entry(DMA_ENTRY).unwrap().bank, DMA_NEW_BANK);
    assert_eq!(
        REWRITE_BUILDS.with(|builds| builds.borrow().clone()),
        vec![(1, vec![0x3c, 0x08, 0x12, 0x34, 0x35, 0x08, 0x56, 0x78])]
    );

    assert!(crate::run_one_step());
    let mem = Rdram::new(&mut bytes);
    assert_eq!(mem.load_w(0xFFFF_FFFF_8000_0014) as u32, 0xD00D_0001);
    assert_eq!(
        mem.load_w(0xFFFF_FFFF_8000_0018) as u32,
        0xD00D_0002,
        "the already-serviced DMA boundary split generation B's first turn"
    );
    assert!(crate::run_one_step());
    assert!(crate::is_thread_dead(thread_id));
}

#[test]
fn fetch_activated_region_defers_dirty_image_until_attempted_fetch() {
    REWRITE_BUILDS.with(|builds| builds.borrow_mut().clear());
    PENDING_EXECUTABLE_WRITES
        .with(|pending| *pending.borrow_mut() = vec![(0, 4), (DMA_PHYSICAL - 4, 16)]);
    let completed = [0x3c, 0x08, 0x12, 0x34, 0x35, 0x08, 0x56, 0x78];
    let mut program = BlockProgram::new();
    let mut region = ExecutableRegion::new(DMA_ENTRY, GuestPc::new(DMA_ENTRY.get() + 8));
    region
        .install(
            &mut program,
            CodeBank::new(DMA_OLD_BANK, DMA_ENTRY, vec![0, 0]).unwrap(),
            GeneratedBankRunner::new(DMA_OLD_BANK, dma_rewrite_runner),
        )
        .unwrap();
    let live = LiveBlockProgram {
        program: Rc::new(RefCell::new(program)),
        entry_lookup: dma_lookup,
        transfer_lookup: dma_transfer_lookup,
        budget: InstructionBudget::new(8).unwrap(),
        dispatch_artifact_identity: None,
        executable_regions: Rc::new(RefCell::new(vec![ObservedExecutableRegion {
            physical_start: DMA_PHYSICAL,
            physical_end: DMA_PHYSICAL + 8,
            region,
            next_generation: 1,
            builder: dma_rewrite_builder,
            builder_artifact_identity: None,
            activation: ExecutableActivation::FetchBoundary,
        }])),
        precompiled_generations: Rc::new(RefCell::new(None)),
    };

    assert!(process_executable_writes(&live, |offset| completed
        [usize::try_from(offset - DMA_PHYSICAL).unwrap()])
    .is_empty());
    assert!(REWRITE_BUILDS.with(|builds| builds.borrow().is_empty()));
    assert_eq!(
        PENDING_EXECUTABLE_WRITES.with(|pending| pending.borrow().clone()),
        vec![(DMA_PHYSICAL, 8)]
    );
    assert!(live.program.borrow().code().bank(DMA_OLD_BANK).is_some());

    let attempted = ExecutionKey::new(DMA_OLD_BANK, GuestPc::new(DMA_ENTRY.get() + 4));
    let retry = activate_fetch_generation(
        &live,
        attempted,
        AotMiss {
            expected_bank: DMA_OLD_BANK,
            va_start: DMA_ENTRY,
            byte_len: 8,
            expected_sha256: [0x11; 32],
            actual_sha256: [0x22; 32],
            first_diff_offset: None,
        },
        |offset| completed[usize::try_from(offset - DMA_PHYSICAL).unwrap()],
    )
    .unwrap();
    assert_eq!(retry, ExecutionKey::new(DMA_NEW_BANK, attempted.pc));
    assert!(live.program.borrow().code().bank(DMA_OLD_BANK).is_none());
    assert!(live.program.borrow().code().bank(DMA_NEW_BANK).is_some());
    assert_eq!(
        REWRITE_BUILDS.with(|builds| builds.borrow().clone()),
        vec![(1, completed.to_vec())]
    );
    assert!(PENDING_EXECUTABLE_WRITES.with(|pending| pending.borrow().is_empty()));
}

const RECOMP_TEARDOWN_CHILD_ENV: &str = "FN64_RECOMP_TEARDOWN_BARRIER_CHILD";
const RECOMP_TEARDOWN_STATIC_BANK: BankId = BankId::new(0x8a00);
const RECOMP_TEARDOWN_GEN_BANK: BankId = BankId::new(0x8a01);
const RECOMP_TEARDOWN_STATIC_ENTRY: GuestPc = GuestPc::new(0x8000_0400);
const RECOMP_TEARDOWN_GEN_ENTRY: GuestPc = GuestPc::new(0x8000_4000);
const RECOMP_TEARDOWN_HOST_PARK: GuestPc = GuestPc::new(0x8000_6000);
const RECOMP_TEARDOWN_GEN_WORD: u32 = 0x2402_008a;

fn recomp_teardown_runner(
    entry: ExecutionKey,
    _budget: InstructionBudget,
    ctx: &mut RsContext,
    mem: &mut Rdram<'_>,
) -> BlockRun {
    if entry.bank == RECOMP_TEARDOWN_STATIC_BANK {
        return BlockRun::new(
            BlockExit::Fault(CpuFault {
                kind: CpuFaultKind::NoActiveGeneration,
                at: ExecutionKey::new(RECOMP_TEARDOWN_STATIC_BANK, RECOMP_TEARDOWN_GEN_ENTRY),
            }),
            1,
        );
    }
    assert_eq!(entry.bank, RECOMP_TEARDOWN_GEN_BANK);
    let mut regs = ctx.gprs();
    match regs[8] {
        0 => {
            mem.store_w(0xFFFF_FFFF_8000_0200, 0x1357_2468);
            regs[8] = 1;
            ctx.set_gprs(regs);
            BlockRun::new(
                BlockExit::Yield(ExecutionKey::new(
                    RECOMP_TEARDOWN_GEN_BANK,
                    RECOMP_TEARDOWN_GEN_ENTRY,
                )),
                3,
            )
        }
        1 => {
            regs[8] = 2;
            ctx.set_gprs(regs);
            BlockRun::new(
                BlockExit::HostCall {
                    vram: RECOMP_TEARDOWN_HOST_PARK,
                    resume: ExecutionKey::new(
                        RECOMP_TEARDOWN_GEN_BANK,
                        RECOMP_TEARDOWN_GEN_ENTRY,
                    ),
                },
                2,
            )
        }
        other => panic!("unexpected recomp teardown phase {other}"),
    }
}

fn recomp_teardown_host_park(_ctx: &mut RsContext, mem: &mut Rdram<'_>) {
    mem.store_w(0xFFFF_FFFF_8000_0204, 0xCAFE_BABE);
    crate::suspend_active_coroutine(fn64_runtime::Yield::PauseSelf);
}

fn build_recomp_teardown_install() -> CatalogGenerationInstallV1 {
    let mut program = BlockProgram::new();
    for (bank, entry, word, identity) in [
        (
            RECOMP_TEARDOWN_STATIC_BANK,
            RECOMP_TEARDOWN_STATIC_ENTRY,
            0u32,
            0xa0,
        ),
        (
            RECOMP_TEARDOWN_GEN_BANK,
            RECOMP_TEARDOWN_GEN_ENTRY,
            RECOMP_TEARDOWN_GEN_WORD,
            0xa1,
        ),
    ] {
        program
            .register(
                CodeBank::new(bank, entry, vec![word]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    recomp_teardown_runner,
                    ProgramArtifactIdentity::new([identity; 32]),
                ),
            )
            .unwrap();
    }
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(RECOMP_TEARDOWN_STATIC_BANK, RECOMP_TEARDOWN_STATIC_ENTRY),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(vec![(
            RECOMP_TEARDOWN_HOST_PARK.get(),
            recomp_teardown_host_park as RecompFunc,
        )])
        .unwrap(),
        ProgramArtifactIdentity::new([0xa2; 32]),
    );
    let gen_image = RECOMP_TEARDOWN_GEN_WORD.to_be_bytes();
    let mut catalog = PrecompiledGenerationCatalog::new();
    catalog
        .register(
            PrecompiledGeneration::new(
                GenerationId::new(0x8a),
                RECOMP_TEARDOWN_GEN_ENTRY,
                GuestPc::new(RECOMP_TEARDOWN_GEN_ENTRY.get() + 4),
                RECOMP_TEARDOWN_GEN_ENTRY,
                GuestPc::new(RECOMP_TEARDOWN_GEN_ENTRY.get() + 4),
                sha2::Sha256::digest(gen_image).into(),
                vec![PrecompiledShard::new(
                    RECOMP_TEARDOWN_GEN_BANK,
                    RECOMP_TEARDOWN_GEN_ENTRY,
                    GuestPc::new(RECOMP_TEARDOWN_GEN_ENTRY.get() + 4),
                )
                .unwrap()],
            )
            .unwrap(),
        )
        .unwrap();
    let generations = BackedPrecompiledGenerationCatalogV1::new(
        catalog,
        vec![PrecompiledGenerationBackingV1::new(
            GenerationId::new(0x8a),
            vec![BackedExecutableSpanV1::new(RECOMP_TEARDOWN_GEN_ENTRY, 0x4000, 4).unwrap()],
        )
        .unwrap()],
    )
    .unwrap();
    CatalogGenerationInstallV1::new(resolver, generations).unwrap()
}

fn seed_recomp_teardown_rdram(rdram: &mut [u8]) {
    rdram.fill(0);
    for (index, byte) in RECOMP_TEARDOWN_GEN_WORD
        .to_be_bytes()
        .into_iter()
        .enumerate()
    {
        rdram[(0x4000 + index) ^ 3] = byte;
    }
}

#[cfg(target_os = "macos")]
#[test]
fn parallel_executors_keep_independent_write_barriers() {
    use crate::write_barrier::{guard, PageAlignedRdram};

    if !crate::write_barrier::requested() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("recompiled::tests::live_program_b::parallel_executors_keep_independent_write_barriers")
            .env("FN64_MPROTECT_BARRIER", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "barrier child failed: {output:?}"
        );
        return;
    }

    fn boot() -> PageAlignedRdram {
        let mut rdram = PageAlignedRdram::new(0x10000).unwrap();
        seed_recomp_teardown_rdram(&mut rdram);
        unsafe {
            boot_thread0_catalog_generation_program_v1(
                rdram.as_mut_ptr(),
                rdram.len(),
                build_recomp_teardown_install(),
                test_boot_context(RECOMP_TEARDOWN_STATIC_ENTRY),
                0x8a10,
                10,
            );
        }
        assert!(crate::run_one_step());
        assert!(crate::run_one_step());
        assert!(guard::state_snapshot_for_test().0);
        rdram
    }

    fn write_and_capture(rdram: &mut [u8]) {
        rdram[0x4000] ^= 0xff;
        assert_eq!(guard::dirty_spans(), Some(vec![(0x4000, 0x4004)]));
        assert_eq!(guard::dirty_spans(), Some(vec![]));
    }

    let mut first = boot();
    let (ready, start) = std::sync::mpsc::sync_channel(0);
    let (done, finish) = std::sync::mpsc::sync_channel(0);
    let peer = std::thread::spawn(move || {
        let mut second = boot();
        ready.send(()).unwrap();
        write_and_capture(&mut second);
        finish.recv().unwrap();
        crate::teardown_and_reset_session();
    });
    start.recv().unwrap();
    write_and_capture(&mut first);
    done.send(()).unwrap();
    peer.join().unwrap();
    write_and_capture(&mut first);
    crate::teardown_and_reset_session();
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "needs the macOS mmap/sigaction barrier"
)]
fn recomp_rs_session_teardown_disarms_barrier_resets_host_call_depth_and_matches_reboot_digest() {
    const CHILD_COMPLETE: &str = "recomp-rs teardown and reboot verified";
    if crate::diag_env::diag_env(RECOMP_TEARDOWN_CHILD_ENV).as_deref() != Some("1") {
        let output = std::process::Command::new(
            std::env::current_exe().expect("locate fn64-abi test binary"),
        )
        .arg("--exact")
        .arg("recompiled::tests::live_program_b::recomp_rs_session_teardown_disarms_barrier_resets_host_call_depth_and_matches_reboot_digest")
        .arg("--test-threads=1")
        .arg("--nocapture")
        .env(RECOMP_TEARDOWN_CHILD_ENV, "1")
        .env("FN64_MPROTECT_BARRIER", "1")
        .output()
        .expect("spawn recomp-rs barrier teardown child");
        // libtest exits successfully even when a stale --exact filter selects zero tests.
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stderr.lines().any(|line| line == CHILD_COMPLETE),
            "child did not complete: status={}\nstdout:\n{}\nstderr:\n{stderr}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
        );
        return;
    }

    assert!(
        crate::write_barrier::requested(),
        "child must run with FN64_MPROTECT_BARRIER=1"
    );
    let mut rdram =
        crate::write_barrier::PageAlignedRdram::new(0x10000).expect("allocate page-aligned RDRAM");
    let thread_id = 0x8a10;

    // Phase 1: Boot with generation-backed watched code, arm the write barrier,
    // suspend at a Yield checkpoint with `STATE.armed == true`, then tear down.
    seed_recomp_teardown_rdram(&mut rdram);
    unsafe {
        boot_thread0_catalog_generation_program_v1(
            rdram.as_mut_ptr(),
            rdram.len(),
            build_recomp_teardown_install(),
            test_boot_context(RECOMP_TEARDOWN_STATIC_ENTRY),
            thread_id,
            10,
        );
    }
    // Step 1: NoActiveGeneration -> activates generation & seals mutation state.
    assert!(crate::run_one_step());
    // Step 2: BANK_GEN runs phase 0 -> Yield checkpoint with write barrier armed.
    assert!(crate::run_one_step());
    assert!(
        crate::write_barrier::guard::active(),
        "write barrier must be active after clean generation step"
    );
    let (armed, base, spans, _dirty) = crate::write_barrier::guard::state_snapshot_for_test();
    assert!(armed, "write barrier STATE.armed must be true before teardown");
    assert_eq!(base, rdram.as_ptr() as usize);
    assert!(spans >= 1, "expected at least one protected span");

    let summary_phase1 = crate::teardown_and_reset_session();
    assert_eq!(
        summary_phase1,
        fn64_runtime::SessionTeardownSummary {
            threads: 1,
            reclaimed_coroutines: 1,
        }
    );
    assert!(
        !crate::write_barrier::guard::active(),
        "write barrier must be inactive after teardown"
    );
    assert_eq!(
        crate::write_barrier::guard::state_snapshot_for_test(),
        (false, 0, 0, 0),
        "process-global write barrier STATE pointers and spans must be cleared"
    );
    // Writing directly to the previously watched page must succeed without faulting.
    rdram[0x4000] ^= 0xFF;

    // Phase 2: Boot again, drive into a suspended `BlockExit::HostCall` so
    // `HostCallCleanGuard` (`HOST_CALL_DEPTH == 1`) and `CanonicalLiveBlockProgramV1`
    // are both live on the suspended coroutine stack, then tear down.
    seed_recomp_teardown_rdram(&mut rdram);
    unsafe {
        boot_thread0_catalog_generation_program_v1(
            rdram.as_mut_ptr(),
            rdram.len(),
            build_recomp_teardown_install(),
            test_boot_context(RECOMP_TEARDOWN_STATIC_ENTRY),
            thread_id,
            10,
        );
    }
    let weak_install = with_host(|host| {
        Rc::downgrade(
            &host
                .canonical_recompiled_program
                .as_ref()
                .expect("canonical program installed")
                .install,
        )
    });
    assert_eq!(
        weak_install.strong_count(),
        2,
        "HostState and thread 0 coroutine each hold one Rc<CatalogResolverInstallV1>"
    );

    // Step 1: activate generation; Step 2: phase 0 Yield; Step 3: phase 1 HostCall
    // checkpoint; Step 4: invoke_catalog_block_host -> suspends inside host call.
    crate::recompiled::spin_telemetry::set_spin_telemetry_enabled(true);
    assert!(crate::run_one_step());
    assert!(crate::run_one_step());
    assert!(crate::run_one_step());
    assert!(crate::run_one_step());
    let host_calls: Vec<u64> = crate::recompiled::spin_telemetry::copy_spin_telemetry_snapshot()
        .threads
        .iter()
        .filter(|sample| sample.thread == Some(thread_id))
        .map(|sample| sample.host_calls)
        .collect();
    assert_eq!(host_calls, [1], "one catalog host call is one telemetry host call");
    crate::recompiled::spin_telemetry::set_spin_telemetry_enabled(false);
    assert!(
        clean_handoff::in_host_call(),
        "coroutine must be suspended inside invoke_catalog_block_host"
    );
    assert_eq!(clean_handoff::host_call_depth_for_test(), 1);
    assert!(crate::write_barrier::guard::active());
    let (_armed2, base2, spans2, _dirty2) = crate::write_barrier::guard::state_snapshot_for_test();
    assert_eq!(base2, rdram.as_ptr() as usize);
    assert!(spans2 >= 1);

    let digest_boot1 = crate::simulation_state_digest();
    let summary_phase2 = crate::teardown_and_reset_session();
    assert_eq!(
        summary_phase2,
        fn64_runtime::SessionTeardownSummary {
            threads: 1,
            reclaimed_coroutines: 1,
        }
    );
    assert_eq!(
        clean_handoff::host_call_depth_for_test(),
        0,
        "HOST_CALL_DEPTH must be reset to 0 on teardown"
    );
    assert!(!clean_handoff::in_host_call());
    assert!(!crate::write_barrier::guard::active());
    assert_eq!(
        crate::write_barrier::guard::state_snapshot_for_test(),
        (false, 0, 0, 0)
    );
    assert!(catalog_resolver_install_evidence_snapshot().is_none());
    // Documented Stage 8a nonclaim: `HostState`'s Rc clone is dropped, while
    // `force_reset` skips destructors on the suspended `recomp-rs` stack frame,
    // retaining 1 strong reference until frames borrow from TLS per step.
    assert_eq!(
        weak_install.strong_count(),
        1,
        "HostState Rc must drop while suspended recomp-rs frame retains 1 Rc under force_reset"
    );
    // Watched page is writable again.
    rdram[0x4000] ^= 0xFF;

    // Phase 3: Reboot the exact same `recomp-rs` catalog program on the same
    // thread and prove byte-identical `SimulationStateDigest` at the same point.
    seed_recomp_teardown_rdram(&mut rdram);
    unsafe {
        boot_thread0_catalog_generation_program_v1(
            rdram.as_mut_ptr(),
            rdram.len(),
            build_recomp_teardown_install(),
            test_boot_context(RECOMP_TEARDOWN_STATIC_ENTRY),
            thread_id,
            10,
        );
    }
    assert!(crate::run_one_step());
    assert!(crate::run_one_step());
    assert!(crate::run_one_step());
    assert!(crate::run_one_step());
    assert_eq!(clean_handoff::host_call_depth_for_test(), 1);
    assert!(crate::write_barrier::guard::active());
    let digest_boot2 = crate::simulation_state_digest();
    assert_eq!(
        digest_boot2, digest_boot1,
        "recomp-rs second boot after barrier+host-call teardown must match first boot digest"
    );
    let _ = crate::teardown_and_reset_session();
    assert_eq!(clean_handoff::host_call_depth_for_test(), 0);
    assert_eq!(
        crate::write_barrier::guard::state_snapshot_for_test(),
        (false, 0, 0, 0)
    );
    eprintln!("{CHILD_COMPLETE}");
}
