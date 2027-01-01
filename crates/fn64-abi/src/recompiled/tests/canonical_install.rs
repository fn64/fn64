use super::*;
// Every `CodeSpan` use in this file sits inside a
// `#[cfg(feature = "dynamic-mapped-runtime")]` test, so the import needs the
// same gate or it is an unused import under plain `recomp-rs` (5.3b).
#[cfg(feature = "dynamic-mapped-runtime")]
use fn64_cpu_runtime::CodeSpan;

#[test]
fn guest_kernel_aot_raw_sp_status_kick_commits_nested_writer_without_generation_borrow_panic() {
    fn raw_sp_kick_runner(
        entry: ExecutionKey,
        budget: InstructionBudget,
        _ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        assert_eq!(entry, ExecutionKey::new(INSTALL_BANK, INSTALL_PC));
        assert!(budget.get() >= 1);
        // Raw SP_STATUS clear-halt kick (bit 0 = clear HALT), exercising the
        // exact GuestKernel AOT path: BlockProgram::dispatch -> raw MMIO ->
        // dispatch_lle::run_segment -> CatalogNestedWriterTransactionV1::commit.
        mem.store_w(0xFFFF_FFFF_A404_0010, 0x0000_0001);
        BlockRun::new(BlockExit::ThreadReturn, 1)
    }

    with_executor(|executor| {
        *executor = fn64_runtime::Executor::new_with_kernel_authority(
            fn64_runtime::KernelAuthority::guest_kernel(),
        );
    });
    with_host(|host| *host = crate::HostState::default());

    let expected_word = 0x2402_0001;
    let bank = INSTALL_BANK;
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(bank, INSTALL_PC, vec![expected_word]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank,
                raw_sp_kick_runner,
                ProgramArtifactIdentity::new([0xc0; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(bank, INSTALL_PC),
            InstructionBudget::new(4).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xc1; 32]),
    );
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), Vec::new())
            .unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();

    let mut rom = vec![0; 0x40];
    rom[0x20..0x24].copy_from_slice(&expected_word.to_be_bytes());
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    crate::load_rom(rom.clone());
    // Seed RSP IMEM[0] with `BREAK` (0x0000_000d) so the raw SP_STATUS kick
    // executes through `dispatch_lle::run_segment` and commits its nested
    // writer transaction synchronously.
    with_host(|host| {
        host.device_fabric
            .rsp_memory_mut()
            .write_bytes(
                fn64_runtime::RspMemAddr::from_register(0x1000),
                &0x0000_000du32.to_be_bytes(),
            )
            .unwrap();
    });

    let mut transaction = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    transaction
        .publish_resident_rom_image(0x20, 0x8000_7000, 4)
        .unwrap();
    let validated = transaction.commit().unwrap();

    boot_thread0_validated_catalog_generation_program_v1(
        validated,
        install,
        test_boot_context(INSTALL_PC),
        0xb007,
        fn64_runtime::BOOTSTRAP_THREAD_PRIORITY,
    )
    .unwrap();

    let mut steps = 0;
    while !crate::is_thread_dead(0xb007) {
        assert!(crate::run_one_step());
        steps += 1;
        assert!(steps < 4, "GuestKernel AOT test thread did not return");
    }
    assert!(crate::is_thread_dead(0xb007));
    assert!(
        crate::device_trace_summary().rcp_tasks_started >= 1,
        "raw SP_STATUS kick must execute through dispatch_lle::run_segment"
    );

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
}

fn seed_rsp_dmem_to_rdram_overwrite_program(dram_offset: u16, replacement_words: &[u32; 2]) {
    let mtc0 = |rt: u32, rd: u32| (0x10 << 26) | (0x04 << 21) | (rt << 16) | (rd << 11);
    let imem_words = [
        0x2401_0000u32,                          // addiu $1, $0, 0x0000 (DMEM offset 0)
        mtc0(1, 0),                              // mtc0  $1, SP_MEM_ADDR
        0x2402_0000u32 | u32::from(dram_offset), // addiu $2, $0, dram_offset
        mtc0(2, 1),                              // mtc0  $2, SP_DRAM_ADDR
        0x2403_0007u32,                          // addiu $3, $0, 7 (8-byte DMA)
        mtc0(3, 3),                              // mtc0  $3, SP_WR_LEN (DMEM -> RDRAM)
        0x0000_000du32,                          // break
    ];
    let dmem_bytes: Vec<u8> = replacement_words
        .iter()
        .copied()
        .flat_map(u32::to_be_bytes)
        .collect();
    let imem_bytes: Vec<u8> = imem_words.into_iter().flat_map(u32::to_be_bytes).collect();
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        memory
            .write_bytes(fn64_runtime::RspMemAddr::from_register(0x0000), &dmem_bytes)
            .unwrap();
        memory
            .write_bytes(fn64_runtime::RspMemAddr::from_register(0x1000), &imem_bytes)
            .unwrap();
    });
}

fn run_active_generation_rsp_dma_kick_test(
    bank_a: BankId,
    bank_b: BankId,
    runner_a: fn(ExecutionKey, InstructionBudget, &mut RsContext, &mut Rdram<'_>) -> BlockRun,
    runner_b: fn(ExecutionKey, InstructionBudget, &mut RsContext, &mut Rdram<'_>) -> BlockRun,
    expected_marker: u32,
) {
    const SENTINEL_ADDR: u64 = 0xFFFF_FFFF_8000_0020;
    const CODE_PHYS: u32 = 0x7000;
    let image_a_words = [0x2402_0001u32, 0x2402_0002u32];
    // Word 0 changes while word 1 at PC+4 stays identical, proving the
    // boundary comes from ExecutableWrite rather than an incidental word miss.
    let image_b_words = [0x2402_0009u32, 0x2402_0002u32];
    let image_a: Vec<u8> = image_a_words
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    let image_b: Vec<u8> = image_b_words
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();

    with_executor(|executor| {
        *executor = fn64_runtime::Executor::new_with_kernel_authority(
            fn64_runtime::KernelAuthority::guest_kernel(),
        );
    });
    with_host(|host| *host = crate::HostState::default());

    let mut bytes = crate::test_support::process_lifetime_rdram_with_len(0x8000);
    for (index, byte) in image_a.iter().copied().enumerate() {
        bytes[(CODE_PHYS as usize + index) ^ 3] = byte;
    }

    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(bank_a, INSTALL_PC, image_a_words.to_vec()).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank_a,
                runner_a,
                ProgramArtifactIdentity::new([0xd1; 32]),
            ),
        )
        .unwrap();
    program
        .register(
            CodeBank::new(bank_b, INSTALL_PC, image_b_words.to_vec()).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank_b,
                runner_b,
                ProgramArtifactIdentity::new([0xd2; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(bank_a, INSTALL_PC),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xd3; 32]),
    );
    let mut catalog = PrecompiledGenerationCatalog::new();
    for (id, bank, image) in [(1, bank_a, &image_a), (2, bank_b, &image_b)] {
        catalog
            .register(
                PrecompiledGeneration::new(
                    GenerationId::new(id),
                    INSTALL_PC,
                    GuestPc::new(INSTALL_PC.get() + 8),
                    INSTALL_PC,
                    GuestPc::new(INSTALL_PC.get() + 8),
                    sha2::Sha256::digest(image).into(),
                    vec![PrecompiledShard::new(
                        bank,
                        INSTALL_PC,
                        GuestPc::new(INSTALL_PC.get() + 8),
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
            vec![BackedExecutableSpanV1::new(INSTALL_PC, CODE_PHYS, 8).unwrap()],
        )
        .unwrap()
    };
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing(1), backing(2)]).unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();

    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    crate::load_rom(vec![0u8; 0x40]);
    seed_rsp_dmem_to_rdram_overwrite_program(CODE_PHYS as u16, &image_b_words);

    // SAFETY: `bytes` remains live until the test thread returns and host state resets.
    unsafe {
        boot_thread0_catalog_generation_program_v1(
            bytes.as_mut_ptr(),
            bytes.len(),
            install,
            test_boot_context(INSTALL_PC),
            0xb008,
            fn64_runtime::BOOTSTRAP_THREAD_PRIORITY,
        );
    }

    assert!(crate::run_one_step());
    let after_kick = catalog_generation_install_evidence_snapshot().unwrap();
    assert!(
        after_kick.generations.active_segments.is_empty(),
        "nested RSP DMA overwrite must retire generation A before resuming guest code"
    );
    assert_eq!(
        Rdram::new(&mut bytes).load_w(SENTINEL_ADDR) as u32,
        0,
        "retired generation A must not continue past the SP_STATUS executable-write boundary"
    );
    assert!(!crate::is_thread_dead(0xb008));

    let mut steps = 1;
    while !crate::is_thread_dead(0xb008) {
        assert!(crate::run_one_step());
        steps += 1;
        assert!(steps < 6, "generation B continuation did not return");
    }
    assert_eq!(
        Rdram::new(&mut bytes).load_w(SENTINEL_ADDR) as u32,
        expected_marker,
        "continuation after RSP DMA overwrite must execute generation B"
    );

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
}

#[test]
fn guest_kernel_aot_raw_sp_status_rsp_dma_preserves_executable_write_boundary_on_straight_kick() {
    const BANK_A: BankId = BankId::new(0xca91);
    const BANK_B: BankId = BankId::new(0xca92);
    const SENTINEL_ADDR: u64 = 0xFFFF_FFFF_8000_0020;

    fn straight_runner_a(
        entry: ExecutionKey,
        budget: InstructionBudget,
        _ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        assert_eq!(entry, ExecutionKey::new(BANK_A, INSTALL_PC));
        // Emitted straight-instruction pattern: raw SP_STATUS kick followed by
        // `post_straight_instruction_exit` before continuing locally to PC+4.
        mem.store_w(0xFFFF_FFFF_A404_0010, 0x0000_0001);
        if let Some(exit) = fn64_cpu_runtime::post_straight_instruction_exit(
            BANK_A,
            GuestPc::new(INSTALL_PC.get() + 4),
            1,
            budget,
            true,
        ) {
            return BlockRun::new(
                fn64_cpu_runtime::finalize_executable_write_exit(BANK_A, exit),
                1,
            );
        }
        mem.store_w(SENTINEL_ADDR, 0xDEAD_A001);
        BlockRun::new(BlockExit::ThreadReturn, 2)
    }

    fn straight_runner_b(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        assert_eq!(
            entry,
            ExecutionKey::new(BANK_B, GuestPc::new(INSTALL_PC.get() + 4))
        );
        mem.store_w(SENTINEL_ADDR, 0xBEEF_B001);
        BlockRun::new(BlockExit::ThreadReturn, 1)
    }

    run_active_generation_rsp_dma_kick_test(
        BANK_A,
        BANK_B,
        straight_runner_a,
        straight_runner_b,
        0xBEEF_B001,
    );
}

#[test]
fn guest_kernel_aot_raw_sp_status_rsp_dma_preserves_executable_write_boundary_on_delay_slot_kick() {
    const BANK_A: BankId = BankId::new(0xca93);
    const BANK_B: BankId = BankId::new(0xca94);
    const SENTINEL_ADDR: u64 = 0xFFFF_FFFF_8000_0020;

    fn delay_slot_runner_a(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        let next_pc = GuestPc::new(INSTALL_PC.get() + 4);
        if entry.pc == INSTALL_PC {
            // Emitted branch+delay-slot pattern: SP_STATUS kick in the delay
            // slot exits through `finalize_executable_write_exit(Transfer)`.
            mem.store_w(0xFFFF_FFFF_A404_0010, 0x0000_0001);
            return BlockRun::new(
                fn64_cpu_runtime::finalize_executable_write_exit(
                    BANK_A,
                    BlockExit::Transfer(ExecutionKey::new(BANK_A, next_pc)),
                ),
                2,
            );
        }
        assert_eq!(entry, ExecutionKey::new(BANK_A, next_pc));
        mem.store_w(SENTINEL_ADDR, 0xDEAD_A002);
        BlockRun::new(BlockExit::ThreadReturn, 1)
    }

    fn delay_slot_runner_b(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        assert_eq!(
            entry,
            ExecutionKey::new(BANK_B, GuestPc::new(INSTALL_PC.get() + 4))
        );
        mem.store_w(SENTINEL_ADDR, 0xBEEF_B002);
        BlockRun::new(BlockExit::ThreadReturn, 1)
    }

    run_active_generation_rsp_dma_kick_test(
        BANK_A,
        BANK_B,
        delay_slot_runner_a,
        delay_slot_runner_b,
        0xBEEF_B002,
    );
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_static_image_changed_falls_back_to_dynamic_without_looping() {
    use std::cell::Cell;

    thread_local! {
        static STATIC_CALLS: Cell<u32> = const { Cell::new(0) };
    }

    const BANK: BankId = BankId::new(0xca95);
    const EXPECTED_WORD: u32 = 0x2402_0001; // addiu $v0, $zero, 1
    const LIVE_WORD: u32 = 0x2402_0007; // addiu $v0, $zero, 7
    let static_resume = GuestPc::new(INSTALL_PC.get() + 0x40);

    fn mismatched_static_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        if entry.pc == GuestPc::new(INSTALL_PC.get() + 0x40) {
            assert_eq!(ctx.r_u32(2), 7);
            return BlockRun::new(BlockExit::ThreadReturn, 1);
        }
        let calls = STATIC_CALLS.with(|c| {
            let next = c.get() + 1;
            c.set(next);
            next
        });
        assert!(
            calls <= 1,
            "unified dispatch re-selected the same mismatched static key {entry} ({calls} times)"
        );
        let Err(miss) = fn64_cpu_runtime::verify_precompiled_instruction_word(
            entry.bank,
            entry.pc,
            EXPECTED_WORD,
            mem,
        ) else {
            panic!("test fixture must present a live word mismatch at {entry}");
        };
        BlockRun::new(BlockExit::ImageChanged { at: entry, miss }, 0)
    }

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    STATIC_CALLS.with(|c| c.set(0));

    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::from_spans(
                BANK,
                vec![
                    CodeSpan::new(BANK, INSTALL_PC, vec![EXPECTED_WORD]).unwrap(),
                    CodeSpan::new(BANK, static_resume, vec![0]).unwrap(),
                ],
            )
            .unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                BANK,
                mismatched_static_runner,
                ProgramArtifactIdentity::new([0xd5; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(BANK, INSTALL_PC),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xd6; 32]),
    );
    let live = set_catalog_block_program(resolver, 0x8000);
    live.enable_dynamic_mapped_execution();

    let mut storage = vec![0u8; 0x8000];
    let phys = INSTALL_PC.get() & 0x1fff_ffff;
    let jump_to_resume = 0x0800_0000 | ((static_resume.get() >> 2) & 0x03ff_ffff);
    // Live RDRAM holds modified code: `addiu $v0, $zero, 7; j static_resume; nop`.
    put_physical_word(&mut storage, phys, LIVE_WORD);
    put_physical_word(&mut storage, phys + 4, jump_to_resume);
    put_physical_word(&mut storage, phys + 8, 0x0000_0000);
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();

    let run = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(BANK, INSTALL_PC)),
        InstructionBudget::new(64).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();

    assert_eq!(run.exit, BlockExit::ThreadReturn);
    assert_eq!(ctx.r_u32(2), 7);
    assert_eq!(STATIC_CALLS.with(Cell::get), 1);
    assert_eq!(run.instructions, 4);
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_image_changed_rejects_repeated_same_key_selection() {
    const BANK: BankId = BankId::new(0xca96);
    const LIVE_WORD: u32 = 0x2402_0001;
    const CODE_PHYS: u32 = 0x7000;

    fn always_mismatched_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        let miss = fn64_cpu_runtime::verify_precompiled_instruction_word(
            entry.bank,
            entry.pc,
            0x2402_0099,
            mem,
        )
        .unwrap_err();
        BlockRun::new(BlockExit::ImageChanged { at: entry, miss }, 0)
    }

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());

    let image = LIVE_WORD.to_be_bytes();
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(BANK, INSTALL_PC, vec![LIVE_WORD]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                BANK,
                always_mismatched_runner,
                ProgramArtifactIdentity::new([0xd7; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(BANK, INSTALL_PC),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xd8; 32]),
    );
    let mut catalog = PrecompiledGenerationCatalog::new();
    catalog
        .register(
            PrecompiledGeneration::new(
                GenerationId::new(1),
                INSTALL_PC,
                GuestPc::new(INSTALL_PC.get() + 4),
                INSTALL_PC,
                GuestPc::new(INSTALL_PC.get() + 4),
                sha2::Sha256::digest(image).into(),
                vec![PrecompiledShard::new(BANK, INSTALL_PC, GuestPc::new(INSTALL_PC.get() + 4))
                    .unwrap()],
            )
            .unwrap(),
        )
        .unwrap();
    let backing = PrecompiledGenerationBackingV1::new(
        GenerationId::new(1),
        vec![BackedExecutableSpanV1::new(INSTALL_PC, CODE_PHYS, 4).unwrap()],
    )
    .unwrap();
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing]).unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let live = set_catalog_generation_program(install, 0x8000);
    live.enable_dynamic_mapped_execution();

    let mut storage = vec![0u8; 0x8000];
    put_physical_word(&mut storage, CODE_PHYS, LIVE_WORD);
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();

    let error = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(BANK, INSTALL_PC)),
        InstructionBudget::new(8).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap_err();
    assert!(
        matches!(
            error,
            RunnersDispatchError::UnifiedCatalogNoProgress {
                key,
                exit: BlockExit::ImageChanged { .. }
            } if key == ExecutionKey::new(BANK, INSTALL_PC)
        ),
        "expected UnifiedCatalogNoProgress for repeated mismatched static key, got {error:?}"
    );
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_two_generation_miss_falls_back_to_dynamic() {
    const BANK_A: BankId = BankId::new(0xca97);
    const BANK_B: BankId = BankId::new(0xca98);
    const STATIC_BANK: BankId = BankId::new(0xca99);
    const CODE_PHYS: u32 = 0x7000;
    const GEN_A_WORD: u32 = 0x2402_0001;
    const GEN_B_WORD: u32 = 0x2402_0002;
    const LIVE_WORD: u32 = 0x2402_0009; // matches neither generation -> NoGenerationMatched
    let static_resume = GuestPc::new(INSTALL_PC.get() + 0x40);

    fn unused_generation_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        panic!("unmatched generation runner at {entry} must not execute")
    }

    fn resume_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        ctx: &mut RsContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        assert_eq!(entry.pc, GuestPc::new(INSTALL_PC.get() + 0x40));
        assert_eq!(ctx.r_u32(2), 9);
        BlockRun::new(BlockExit::ThreadReturn, 1)
    }

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());

    let mut program = BlockProgram::new();
    for (bank, word, id) in [(BANK_A, GEN_A_WORD, 0xd9), (BANK_B, GEN_B_WORD, 0xda)] {
        program
            .register(
                CodeBank::new(bank, INSTALL_PC, vec![word]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    unused_generation_runner,
                    ProgramArtifactIdentity::new([id; 32]),
                ),
            )
            .unwrap();
    }
    program
        .register(
            CodeBank::new(STATIC_BANK, static_resume, vec![0]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                STATIC_BANK,
                resume_runner,
                ProgramArtifactIdentity::new([0xdb; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(BANK_A, INSTALL_PC),
            InstructionBudget::new(64).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xdc; 32]),
    );
    let mut catalog = PrecompiledGenerationCatalog::new();
    for (id, bank, word) in [(1, BANK_A, GEN_A_WORD), (2, BANK_B, GEN_B_WORD)] {
        catalog
            .register(
                PrecompiledGeneration::new(
                    GenerationId::new(id),
                    INSTALL_PC,
                    GuestPc::new(INSTALL_PC.get() + 4),
                    INSTALL_PC,
                    GuestPc::new(INSTALL_PC.get() + 4),
                    sha2::Sha256::digest(word.to_be_bytes()).into(),
                    vec![PrecompiledShard::new(
                        bank,
                        INSTALL_PC,
                        GuestPc::new(INSTALL_PC.get() + 4),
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
            vec![BackedExecutableSpanV1::new(INSTALL_PC, CODE_PHYS, 4).unwrap()],
        )
        .unwrap()
    };
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing(1), backing(2)]).unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let live = set_catalog_generation_program(install, 0x8000);
    live.enable_dynamic_mapped_execution();

    let mut storage = vec![0u8; 0x8000];
    let jump_to_resume = 0x0800_0000 | ((static_resume.get() >> 2) & 0x03ff_ffff);
    put_physical_word(&mut storage, CODE_PHYS, LIVE_WORD);
    put_physical_word(&mut storage, CODE_PHYS + 4, jump_to_resume);
    put_physical_word(&mut storage, CODE_PHYS + 8, 0x0000_0000);
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();

    // Entry resolution sees NoActiveGeneration -> activate_for_fetch returns
    // NoGenerationMatched (2 candidates) -> must fall back to dynamic.
    let target = resolve_unified_catalog_entry(&live, INSTALL_PC, &ctx, &mem).unwrap();
    assert!(matches!(target, UnifiedCatalogTargetV1::Dynamic { .. }));
    // Target resolution on NoActiveGeneration must do the same.
    let target2 = resolve_unified_catalog_target(&live, BANK_A, INSTALL_PC, &ctx, &mem).unwrap();
    assert!(matches!(target2, UnifiedCatalogTargetV1::Dynamic { .. }));

    let run = dispatch_unified_catalog_slice(
        &live,
        target,
        InstructionBudget::new(64).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();
    assert_eq!(run.exit, BlockExit::ThreadReturn);
    assert_eq!(ctx.r_u32(2), 9);
    assert_eq!(run.instructions, 4);
}

#[test]
fn external_host_abi_flush_discards_executable_write_boundary() {
    const BANK_A: BankId = BankId::new(0xca9a);
    const CODE_PHYS: u32 = 0x7000;
    const WORD_A: u32 = 0x2402_0001;
    const WORD_B: u32 = 0x2402_0002;

    fn noop_runner(
        _entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        BlockRun::new(BlockExit::ThreadReturn, 1)
    }

    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    fn64_cpu_runtime::discard_executable_write_boundary();

    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(BANK_A, INSTALL_PC, vec![WORD_A]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                BANK_A,
                noop_runner,
                ProgramArtifactIdentity::new([0xdd; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(BANK_A, INSTALL_PC),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xde; 32]),
    );
    let mut catalog = PrecompiledGenerationCatalog::new();
    catalog
        .register(
            PrecompiledGeneration::new(
                GenerationId::new(1),
                INSTALL_PC,
                GuestPc::new(INSTALL_PC.get() + 4),
                INSTALL_PC,
                GuestPc::new(INSTALL_PC.get() + 4),
                sha2::Sha256::digest(WORD_A.to_be_bytes()).into(),
                vec![PrecompiledShard::new(
                    BANK_A,
                    INSTALL_PC,
                    GuestPc::new(INSTALL_PC.get() + 4),
                )
                .unwrap()],
            )
            .unwrap(),
        )
        .unwrap();
    let backing = PrecompiledGenerationBackingV1::new(
        GenerationId::new(1),
        vec![BackedExecutableSpanV1::new(INSTALL_PC, CODE_PHYS, 4).unwrap()],
    )
    .unwrap();
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing]).unwrap();
    let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
    let live = set_catalog_generation_program(install, 0x8000);

    let mut storage = vec![0u8; 0x8000];
    for (index, byte) in WORD_A.to_be_bytes().into_iter().enumerate() {
        storage[(CODE_PHYS as usize + index) ^ 3] = byte;
    }
    let mem = Rdram::new(&mut storage);
    // Activate generation 1 so the boundary observer treats writes into
    // [CODE_PHYS, CODE_PHYS + 4) as an active executable overwrite.
    let ctx = RsContext::new();
    let activated = live.activate_for_fetch(INSTALL_PC, &ctx, &mem).unwrap();
    assert_eq!(activated, ExecutionKey::new(BANK_A, INSTALL_PC));
    live.invalidate_pending_physical_writes(&mem);
    drop(mem);

    let prior_thread = crate::ACTIVE_THREAD_ID.with(|id| id.replace(Some(0x99)));
    let mut mem = Rdram::new(&mut storage);
    let (transaction, _) = live.begin_host_abi_transaction(
        INSTALL_PC,
        ExecutionKey::new(BANK_A, INSTALL_PC),
        &mem,
    );
    assert!(transaction.is_some());
    // Simulate a host ABI shim overwriting active generation 1's backing.
    for (index, byte) in WORD_B.to_be_bytes().into_iter().enumerate() {
        mem.as_mut_slice()[(CODE_PHYS as usize + index) ^ 3] = byte;
    }
    live.finish_host_abi_transaction(transaction, &mem);
    crate::ACTIVE_THREAD_ID.with(|id| id.set(prior_thread));

    assert!(
        !fn64_cpu_runtime::take_executable_write_boundary(),
        "external host-ABI flush must not leave a stale ExecutableWrite boundary for the next dispatch"
    );
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_image_changed_resets_after_progress_and_traps_second_zero_progress_hop() {
    const BANK_STATIC: BankId = BankId::new(0xca9b);
    const BANK_GEN: BankId = BankId::new(0xca9c);
    const CODE_PHYS: u32 = 0x7000;
    const WORD_LIVE: u32 = 0x2402_0005;

    // Hop 1 (0 instructions): static bank reports ImageChanged -> activates BANK_GEN.
    fn zero_progress_static_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        let miss = fn64_cpu_runtime::verify_precompiled_instruction_word(
            entry.bank,
            entry.pc,
            0x2402_0099,
            mem,
        )
        .unwrap_err();
        BlockRun::new(BlockExit::ImageChanged { at: entry, miss }, 0)
    }

    // Hop 2 (also 0 instructions): newly activated BANK_GEN also reports ImageChanged.
    fn zero_progress_gen_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        let miss = fn64_cpu_runtime::verify_precompiled_instruction_word(
            entry.bank,
            entry.pc,
            0x2402_0088,
            mem,
        )
        .unwrap_err();
        BlockRun::new(BlockExit::ImageChanged { at: entry, miss }, 0)
    }

    // Positive-work variant: BANK_STATIC retires 1 instruction before ImageChanged,
    // resetting the zero-progress guard so BANK_GEN can cleanly handle a 0-insn miss.
    fn progress_then_image_changed_runner(
        entry: ExecutionKey,
        _budget: InstructionBudget,
        _ctx: &mut RsContext,
        mem: &mut Rdram<'_>,
    ) -> BlockRun {
        let miss = fn64_cpu_runtime::verify_precompiled_instruction_word(
            entry.bank,
            entry.pc,
            0x2402_0099,
            mem,
        )
        .unwrap_err();
        BlockRun::new(BlockExit::ImageChanged { at: entry, miss }, 1)
    }

    fn succeeding_gen_runner(
        _entry: ExecutionKey,
        _budget: InstructionBudget,
        ctx: &mut RsContext,
        _mem: &mut Rdram<'_>,
    ) -> BlockRun {
        ctx.set_r(2, 5);
        BlockRun::new(BlockExit::ThreadReturn, 1)
    }

    // Part 1: two consecutive 0-instruction ImageChanged hops across distinct
    // keys must trap with UnifiedCatalogNoProgress.
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(BANK_STATIC, INSTALL_PC, vec![0x2402_0099]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                BANK_STATIC,
                zero_progress_static_runner,
                ProgramArtifactIdentity::new([0xdf; 32]),
            ),
        )
        .unwrap();
    program
        .register(
            CodeBank::new(BANK_GEN, INSTALL_PC, vec![WORD_LIVE]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                BANK_GEN,
                zero_progress_gen_runner,
                ProgramArtifactIdentity::new([0xe1; 32]),
            ),
        )
        .unwrap();
    let resolver = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(BANK_STATIC, INSTALL_PC),
            InstructionBudget::new(16).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xe2; 32]),
    );
    let mut catalog = PrecompiledGenerationCatalog::new();
    for (id, bank, word) in [(1, BANK_STATIC, 0x2402_0099u32), (2, BANK_GEN, WORD_LIVE)] {
        catalog
            .register(
                PrecompiledGeneration::new(
                    GenerationId::new(id),
                    INSTALL_PC,
                    GuestPc::new(INSTALL_PC.get() + 4),
                    INSTALL_PC,
                    GuestPc::new(INSTALL_PC.get() + 4),
                    sha2::Sha256::digest(word.to_be_bytes()).into(),
                    vec![PrecompiledShard::new(
                        bank,
                        INSTALL_PC,
                        GuestPc::new(INSTALL_PC.get() + 4),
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
            vec![BackedExecutableSpanV1::new(INSTALL_PC, CODE_PHYS, 4).unwrap()],
        )
        .unwrap()
    };
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(catalog, vec![backing(1), backing(2)]).unwrap();
    let live = set_catalog_generation_program(
        CatalogGenerationInstallV1::new(resolver, generations).unwrap(),
        0x8000,
    );
    live.enable_dynamic_mapped_execution();

    let mut storage = vec![0u8; 0x8000];
    put_physical_word(&mut storage, CODE_PHYS, WORD_LIVE);
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();
    let err = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(BANK_STATIC, INSTALL_PC)),
        InstructionBudget::new(16).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            RunnersDispatchError::UnifiedCatalogNoProgress {
                key,
                exit: BlockExit::ImageChanged { .. }
            } if key == ExecutionKey::new(BANK_GEN, INSTALL_PC)
        ),
        "second consecutive zero-progress ImageChanged hop must trap, got {err:?}"
    );

    // Part 2: positive progress before ImageChanged resets the guard and lets
    // the activated generation complete cleanly.
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let mut program2 = BlockProgram::new();
    program2
        .register(
            CodeBank::new(BANK_STATIC, INSTALL_PC, vec![0x2402_0099]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                BANK_STATIC,
                progress_then_image_changed_runner,
                ProgramArtifactIdentity::new([0xe3; 32]),
            ),
        )
        .unwrap();
    program2
        .register(
            CodeBank::new(BANK_GEN, INSTALL_PC, vec![WORD_LIVE]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                BANK_GEN,
                succeeding_gen_runner,
                ProgramArtifactIdentity::new([0xe4; 32]),
            ),
        )
        .unwrap();
    let resolver2 = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program2,
            ExecutionKey::new(BANK_STATIC, INSTALL_PC),
            InstructionBudget::new(16).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xe5; 32]),
    );
    let mut catalog2 = PrecompiledGenerationCatalog::new();
    for (id, bank, word) in [(1, BANK_STATIC, 0x2402_0099u32), (2, BANK_GEN, WORD_LIVE)] {
        catalog2
            .register(
                PrecompiledGeneration::new(
                    GenerationId::new(id),
                    INSTALL_PC,
                    GuestPc::new(INSTALL_PC.get() + 4),
                    INSTALL_PC,
                    GuestPc::new(INSTALL_PC.get() + 4),
                    sha2::Sha256::digest(word.to_be_bytes()).into(),
                    vec![PrecompiledShard::new(
                        bank,
                        INSTALL_PC,
                        GuestPc::new(INSTALL_PC.get() + 4),
                    )
                    .unwrap()],
                )
                .unwrap(),
            )
            .unwrap();
    }
    let generations2 =
        BackedPrecompiledGenerationCatalogV1::new(catalog2, vec![backing(1), backing(2)]).unwrap();
    let live2 = set_catalog_generation_program(
        CatalogGenerationInstallV1::new(resolver2, generations2).unwrap(),
        0x8000,
    );
    live2.enable_dynamic_mapped_execution();
    let run = dispatch_unified_catalog_slice(
        &live2,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(BANK_STATIC, INSTALL_PC)),
        InstructionBudget::new(16).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();
    assert_eq!(run.exit, BlockExit::ThreadReturn);
    assert_eq!(run.instructions, 2);
    assert_eq!(ctx.r_u32(2), 5);
}

#[test]
fn validated_boot_owns_rdram_and_starts_journal_with_bootstrap_batch() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let expected_word = 0x2402_0001;
    let install = bootstrap_test_install(expected_word);
    let mut rom = vec![0; 0x40];
    rom[0x20..0x24].copy_from_slice(&expected_word.to_be_bytes());
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    crate::load_rom(rom.clone());
    let mut transaction = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    transaction
        .publish_resident_rom_image(0x20, 0x8000_7000, 4)
        .unwrap();
    let validated = transaction.commit().unwrap();
    let entry = GuestPc::new(0x8000_7000);

    boot_thread0_validated_catalog_generation_program_v1(
        validated,
        install,
        test_boot_context(entry),
        0xb007,
        10,
    )
    .unwrap();

    let evidence = catalog_generation_install_evidence_snapshot().unwrap();
    assert!(evidence.bootstrap.is_some());
    let journal = evidence.mutation_journal.unwrap();
    assert!(journal.sealed);
    assert_eq!(journal.entries.len(), 1);
    assert_eq!(journal.entries[0].sequence, 0);
    assert!(journal.entries[0]
        .declared_writes
        .iter()
        .all(|write| write.channel == WriterChannel::BootstrapOrImport));
    let completion = take_validated_bootstrap_writer_channel_receipt_v1()
        .expect("validated boot must mint bootstrap writer authority");
    assert!(completion.has_valid_evidence_hash());
    assert_eq!(completion.evidence().journal_entry, journal.entries[0]);
    assert!(take_validated_bootstrap_writer_channel_receipt_v1().is_none());
    let mut steps = 0;
    while !crate::is_thread_dead(0xb007) {
        assert!(
            crate::run_one_step(),
            "validated bootstrap thread stalled before returning"
        );
        steps += 1;
        assert!(steps < 4, "validated bootstrap thread did not return");
    }
    assert!(crate::is_thread_dead(0xb007));
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
}

#[test]
fn canonical_scheduler_mirror_commits_exact_host_abi_write_before_dispatch() {
    let _reset = PublicSiRuntimeStateTestReset;
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());

    let entry_word = 0x2402_0001;
    let static_word = 0;
    let physical_word = 0x2404_0003;
    let install =
        bootstrap_test_install_with_additional_banks(entry_word, static_word, physical_word);
    let mut rom = vec![0; 0x40];
    rom[0x20..0x24].copy_from_slice(&entry_word.to_be_bytes());
    rom[0x24..0x28].copy_from_slice(&static_word.to_be_bytes());
    rom[0x28..0x2c].copy_from_slice(&physical_word.to_be_bytes());
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    crate::load_rom(rom.clone());
    let mut transaction = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    for (rom_start, vram_start) in [
        (0x20, 0x8000_7000),
        (0x24, 0x8000_8000),
        (0x28, 0x8000_9000),
    ] {
        transaction
            .publish_resident_rom_image(rom_start, vram_start, 4)
            .unwrap();
    }
    let validated = transaction.commit().unwrap();
    let thread_id = 0xb007;
    let guest_thread_handle = 0x8000_0280;

    boot_thread0_validated_catalog_generation_program_v1(
        validated,
        install,
        test_boot_context(GuestPc::new(0x8000_7000)),
        thread_id,
        10,
    )
    .unwrap();
    crate::set_guest_running_thread_global(0x8000_8000);
    with_host(|host| {
        host.thread_handle_vrams
            .insert(thread_id, guest_thread_handle);
    });

    let mut steps = 0;
    while !crate::is_thread_dead(thread_id) {
        assert!(
            crate::run_one_step(),
            "validated scheduler-mirror thread stalled before returning"
        );
        steps += 1;
        assert!(
            steps < 4,
            "validated scheduler-mirror thread did not return"
        );
    }

    let (rdram, rdram_len) = with_host(|host| (host.runtime_rdram, host.runtime_rdram_len));
    assert!(!rdram.is_null() && rdram_len > 0x8004);
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    assert_eq!(
        unsafe { storage.read_u32(RdramAddr::from_offset(0x8000)) },
        guest_thread_handle
    );

    let evidence = catalog_generation_install_evidence_snapshot().unwrap();
    assert!(evidence.pending_physical_writes.is_empty());
    let journal = evidence.mutation_journal.unwrap();
    assert_eq!(journal.pending_attributed_writes, 0);
    assert!(journal.open_host_transactions.is_empty());
    assert_eq!(journal.entries.len(), 2);
    let mirror = &journal.entries[1];
    assert_eq!(
        mirror.declared_writes,
        [AttributedExecutableWriteEvidenceV1 {
            channel: WriterChannel::HostAbi,
            physical_start: 0x8000,
            physical_end: 0x8004,
        }]
    );
    assert_eq!(
        mirror.changed_ranges,
        [
            PendingExecutableWriteEvidenceSnapshot {
                physical_start: 0x8000,
                physical_end: 0x8001,
            },
            PendingExecutableWriteEvidenceSnapshot {
                physical_start: 0x8002,
                physical_end: 0x8004,
            },
        ]
    );
    assert_ne!(mirror.before_sha256, mirror.after_sha256);
    assert!(mirror.invalidated_generations.is_empty());
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn validated_dynamic_boot_retains_input_provenance_without_static_authority() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let expected_word = 0x2402_0001;
    let install = bootstrap_test_install(expected_word);
    let mut rom = vec![0; 0x40];
    rom[0x20..0x24].copy_from_slice(&expected_word.to_be_bytes());
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    crate::load_rom(rom.clone());
    let mut transaction = install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    transaction
        .publish_resident_rom_image(0x20, 0x8000_7000, 4)
        .unwrap();
    let validated = transaction.commit().unwrap();
    let bootstrap = validated.receipt().evidence().clone();

    boot_thread0_validated_catalog_generation_program_with_dynamic_mapped_v1(
        validated,
        install,
        test_boot_context(GuestPc::new(0x8000_7000)),
        0xb008,
        10,
    )
    .unwrap();

    let telemetry = copy_dynamic_mapped_execution_telemetry_v1();
    assert_eq!(telemetry.rom_sha256, Some(bootstrap.rom_sha256));
    assert_eq!(
        telemetry.bootstrap_receipt_sha256,
        Some(bootstrap.receipt_sha256)
    );
    assert!(telemetry.mutation_journal_root_sha256.is_some());
    assert!(telemetry.aggregates.is_empty());
    assert!(take_validated_bootstrap_writer_channel_receipt_v1().is_none());
    assert_eq!(
        begin_cpu_writer_runtime_trace_epoch_v1().unwrap_err(),
        CpuWriterRuntimeStateErrorV1::DynamicExecutionInstalled
    );
    assert!(std::panic::catch_unwind(recompiled_program_evidence_snapshot).is_err());
    assert_eq!(canonical_block_charged_instructions_v1(), Some(0));

    crate::run_to_idle();
    assert!(crate::is_thread_dead(0xb008));
    assert_eq!(canonical_block_charged_instructions_v1(), Some(1));
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
}

#[test]
fn validated_boot_rejects_a_receipt_from_another_catalog_before_installing_memory() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let expected_word = 0x2402_0001;
    let receipt_install = bootstrap_test_install(expected_word);
    let different_install = bootstrap_test_install(0x2402_0002);
    let mut rom = vec![0; 0x40];
    rom[0x20..0x24].copy_from_slice(&expected_word.to_be_bytes());
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    crate::load_rom(rom.clone());
    let mut transaction = receipt_install
        .begin_bootstrap_import_v1(&rom, bootstrap_test_rdram_len(), fn64_runtime::TvType::Ntsc)
        .unwrap();
    transaction
        .publish_resident_rom_image(0x20, 0x8000_7000, 4)
        .unwrap();

    assert!(matches!(
        boot_thread0_validated_catalog_generation_program_v1(
            transaction.commit().unwrap(),
            different_install,
            test_boot_context(GuestPc::new(0x8000_7000)),
            0xb007,
            10,
        ),
        Err(BootstrapImportErrorV1::ReceiptBindingMismatch {
            field: "resolver_install_sha256"
        })
    ));
    with_host(|host| {
        assert!(host.owned_runtime_rdram.is_none());
        assert!(host.runtime_rdram.is_null());
        assert!(host.canonical_recompiled_program.is_none());
    });
}

#[test]
fn validated_boot_rejects_a_different_installed_rom_before_installing_memory() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let expected_word = 0x2402_0001;
    let install = bootstrap_test_install(expected_word);
    let mut receipt_rom = vec![0; 0x40];
    receipt_rom[0x20..0x24].copy_from_slice(&expected_word.to_be_bytes());
    let mut transaction = install
        .begin_bootstrap_import_v1(
            &receipt_rom,
            bootstrap_test_rdram_len(),
            fn64_runtime::TvType::Ntsc,
        )
        .unwrap();
    transaction
        .publish_resident_rom_image(0x20, 0x8000_7000, 4)
        .unwrap();
    let validated = transaction.commit().unwrap();
    let mut installed_rom = receipt_rom;
    installed_rom[0] = 1;
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    crate::load_rom(installed_rom);

    assert_eq!(
        boot_thread0_validated_catalog_generation_program_v1(
            validated,
            install,
            test_boot_context(GuestPc::new(0x8000_7000)),
            0xb007,
            10,
        ),
        Err(BootstrapImportErrorV1::InstalledRomMismatch)
    );
    with_host(|host| {
        assert!(host.owned_runtime_rdram.is_none());
        assert!(host.runtime_rdram.is_null());
        assert!(host.canonical_recompiled_program.is_none());
    });
}

#[test]
#[should_panic(
    expected = "canonical executable backing ends at physical RDRAM 0x00007004, beyond the installed 0x100-byte allocation"
)]
fn canonical_install_rejects_an_allocation_shorter_than_its_static_backing() {
    set_catalog_generation_program(bootstrap_test_install(0x2402_0001), 0x100);
}

#[test]
fn catalog_resolver_install_captures_pointer_free_canonical_evidence() {
    let bank = BankId::new(0xca71);
    let program = install_test_program(bank, 0x11);
    let program_identity = program.identity();
    let build_receipt = program.build_receipt();
    let hosts = HostFunctionCatalogV1::new(vec![
        (0x8000_9000, alternate_install_test_host),
        (0x8000_8000, install_test_host),
        (INSTALL_PC.get(), install_test_host),
    ])
    .unwrap();
    let dispatch = ProgramArtifactIdentity::new([0xd1; 32]);
    let install = CatalogResolverInstallV1::new(program, hosts, dispatch);

    assert_eq!(
        install.evidence(),
        &CatalogResolverInstallEvidenceV1 {
            schema: CATALOG_RESOLVER_INSTALL_SCHEMA_V2.to_string(),
            program_identity,
            entry: ExecutionKey::new(bank, INSTALL_PC),
            instruction_budget: 2,
            host_target_pcs: vec![INSTALL_PC.get(), 0x8000_8000, 0x8000_9000],
            abi_host_catalog: None,
            dispatch_artifact_identity: dispatch,
            build_receipt,
        }
    );
    assert!(!install.has_abi_host_catalog_authority());
    assert_eq!(
        install.resolve_entry(INSTALL_PC).unwrap(),
        ExecutionKey::new(bank, INSTALL_PC)
    );
    let second_word = GuestPc::new(INSTALL_PC.get() + 4);
    assert_eq!(
        install.resolve_transfer(bank, second_word).unwrap(),
        ExecutionKey::new(bank, second_word)
    );
    let CatalogCallResolutionV1::Host(resolved_host) =
        install.resolve_call(bank, INSTALL_PC).unwrap()
    else {
        panic!("host catalog must precede an overlapping guest target");
    };
    assert!(std::ptr::fn_addr_eq(
        resolved_host,
        install_test_host as RecompFunc
    ));
    assert!(matches!(
        install.resolve_call(bank, second_word),
        Ok(CatalogCallResolutionV1::Guest(key))
            if key == ExecutionKey::new(bank, second_word)
    ));
    assert!(std::ptr::fn_addr_eq(
        install.resolve_host(0x8000_8000).unwrap(),
        install_test_host as RecompFunc
    ));
    assert!(install.resolve_host(0x8000_8004).is_none());
}

#[test]
fn abi_issued_host_catalog_selects_callables_and_effects_privately() {
    let authority = issue_abi_host_function_catalog_v1(vec![
        AbiHostShimBindingV1 {
            target_pc: 0x8000_9000,
            shim: AbiHostShimV1::OsRecvMesg,
        },
        AbiHostShimBindingV1 {
            target_pc: 0x8000_8000,
            shim: AbiHostShimV1::OsSiDeviceBusy,
        },
    ])
    .unwrap();
    assert!(authority.has_valid_evidence_hash());
    assert_eq!(
        authority.evidence().bindings,
        vec![
            AbiHostShimBindingEvidenceV1 {
                target_pc: 0x8000_8000,
                shim: AbiHostShimV1::OsSiDeviceBusy,
                writer_effects: vec![WriterChannel::HostAbi],
            },
            AbiHostShimBindingEvidenceV1 {
                target_pc: 0x8000_9000,
                shim: AbiHostShimV1::OsRecvMesg,
                writer_effects: vec![
                    WriterChannel::CpuInstructionStore,
                    WriterChannel::PiDma,
                    WriterChannel::SiDma,
                    WriterChannel::SpDma,
                    WriterChannel::RspExecutionOrHleWriteback,
                    WriterChannel::RdpRenderer,
                    WriterChannel::HostAbi,
                ],
            },
        ]
    );

    let install = CatalogResolverInstallV1::new_with_abi_host_catalog(
        install_test_program(BankId::new(0xca74), 0x44),
        authority,
        ProgramArtifactIdentity::new([0xd4; 32]),
    );
    assert!(install.has_abi_host_catalog_authority());
    assert!(std::ptr::fn_addr_eq(
        install.resolve_host(0x8000_8000).unwrap(),
        os_si_device_busy as RecompFunc,
    ));
    assert!(std::ptr::fn_addr_eq(
        install.resolve_host(0x8000_9000).unwrap(),
        os_recv_mesg as RecompFunc,
    ));
}

#[test]
fn abi_issued_catalog_resolves_legacy_pi_dma_with_pi_writer_effects() {
    let target_pc = 0x8000_8000;
    let shim = AbiHostShimV1::OsPiStartDma;
    let authority =
        issue_abi_host_function_catalog_v1(vec![AbiHostShimBindingV1 { target_pc, shim }]).unwrap();
    assert_eq!(
        authority.evidence().bindings,
        vec![AbiHostShimBindingEvidenceV1 {
            target_pc,
            shim,
            writer_effects: vec![WriterChannel::PiDma, WriterChannel::HostAbi],
        }]
    );
    let install = CatalogResolverInstallV1::new_with_abi_host_catalog(
        install_test_program(BankId::new(0xca74), 0x44),
        authority,
        ProgramArtifactIdentity::new([0xd4; 32]),
    );
    assert!(std::ptr::fn_addr_eq(
        install.resolve_host(target_pc).unwrap(),
        os_pi_start_dma as RecompFunc,
    ));
}

#[test]
fn abi_issued_catalog_resolves_os_stop_thread_with_scheduler_writer_effects() {
    let target_pc = 0x8000_8000;
    let shim = AbiHostShimV1::OsStopThread;
    let authority =
        issue_abi_host_function_catalog_v1(vec![AbiHostShimBindingV1 { target_pc, shim }]).unwrap();
    assert_eq!(
        authority.evidence().bindings,
        vec![AbiHostShimBindingEvidenceV1 {
            target_pc,
            shim,
            writer_effects: vec![
                WriterChannel::CpuInstructionStore,
                WriterChannel::PiDma,
                WriterChannel::SiDma,
                WriterChannel::SpDma,
                WriterChannel::RspExecutionOrHleWriteback,
                WriterChannel::RdpRenderer,
                WriterChannel::HostAbi,
            ],
        }]
    );
    let install = CatalogResolverInstallV1::new_with_abi_host_catalog(
        install_test_program(BankId::new(0xca74), 0x44),
        authority,
        ProgramArtifactIdentity::new([0xd4; 32]),
    );
    assert!(std::ptr::fn_addr_eq(
        install.resolve_host(target_pc).unwrap(),
        os_stop_thread as RecompFunc,
    ));
}

#[test]
fn abi_issued_catalog_resolves_all_flash_shims_with_pi_writer_effects() {
    // Existing repr(u8) discriminants must not shift when appending new Flash
    // shims because catalog receipts hash `shim as u8`. Pin existing tail and
    // newly appended discriminants explicitly.
    assert_eq!(AbiHostShimV1::OsFlashReadArray as u8, 19);
    assert_eq!(AbiHostShimV1::OsPiStartDma as u8, 20);
    assert_eq!(AbiHostShimV1::OsStopThread as u8, 21);
    assert_eq!(AbiHostShimV1::OsFlashReadId as u8, 22);
    assert_eq!(AbiHostShimV1::OsFlashReadStatus as u8, 23);
    assert_eq!(AbiHostShimV1::OsFlashClearStatus as u8, 24);
    assert_eq!(AbiHostShimV1::OsFlashAllErase as u8, 25);
    assert_eq!(AbiHostShimV1::OsFlashWriteBuffer as u8, 26);
    assert_eq!(AbiHostShimV1::OsFlashWriteArray as u8, 27);

    let immediate_effects = vec![WriterChannel::PiDma, WriterChannel::HostAbi];
    let time_advancing_effects = vec![
        WriterChannel::PiDma,
        WriterChannel::SiDma,
        WriterChannel::SpDma,
        WriterChannel::RspExecutionOrHleWriteback,
        WriterChannel::RdpRenderer,
        WriterChannel::HostAbi,
    ];
    let cases: [(u32, AbiHostShimV1, RecompFunc, Vec<WriterChannel>); 9] = [
        (
            0x8000_8000,
            AbiHostShimV1::OsFlashInit,
            os_flash_init,
            immediate_effects.clone(),
        ),
        (
            0x8000_8100,
            AbiHostShimV1::OsFlashReadId,
            os_flash_read_id,
            immediate_effects.clone(),
        ),
        (
            0x8000_8200,
            AbiHostShimV1::OsFlashReadStatus,
            os_flash_read_status,
            time_advancing_effects.clone(),
        ),
        (
            0x8000_8300,
            AbiHostShimV1::OsFlashClearStatus,
            os_flash_clear_status,
            immediate_effects.clone(),
        ),
        (
            0x8000_8400,
            AbiHostShimV1::OsFlashAllErase,
            os_flash_all_erase,
            time_advancing_effects.clone(),
        ),
        (
            0x8000_8500,
            AbiHostShimV1::OsFlashSectorErase,
            os_flash_sector_erase,
            time_advancing_effects.clone(),
        ),
        (
            0x8000_8600,
            AbiHostShimV1::OsFlashWriteBuffer,
            os_flash_write_buffer,
            immediate_effects.clone(),
        ),
        (
            0x8000_8700,
            AbiHostShimV1::OsFlashWriteArray,
            os_flash_write_array,
            time_advancing_effects,
        ),
        (
            0x8000_8800,
            AbiHostShimV1::OsFlashReadArray,
            os_flash_read_array,
            immediate_effects,
        ),
    ];
    let authority = issue_abi_host_function_catalog_v1(
        cases
            .iter()
            .map(|&(target_pc, shim, _, _)| AbiHostShimBindingV1 { target_pc, shim })
            .collect(),
    )
    .unwrap();
    assert_eq!(
        authority.evidence().bindings,
        cases
            .iter()
            .map(|(target_pc, shim, _, writer_effects)| AbiHostShimBindingEvidenceV1 {
                target_pc: *target_pc,
                shim: *shim,
                writer_effects: writer_effects.clone(),
            })
            .collect::<Vec<_>>()
    );
    let install = CatalogResolverInstallV1::new_with_abi_host_catalog(
        install_test_program(BankId::new(0xca74), 0x44),
        authority,
        ProgramArtifactIdentity::new([0xd4; 32]),
    );
    for (target_pc, _, expected_fn, _) in cases {
        assert!(std::ptr::fn_addr_eq(
            install.resolve_host(target_pc).unwrap(),
            expected_fn,
        ));
    }
}

#[test]
fn abi_issued_host_catalog_rejects_invalid_target_geometry() {
    assert!(matches!(
        issue_abi_host_function_catalog_v1(vec![AbiHostShimBindingV1 {
            target_pc: 0x8000_8002,
            shim: AbiHostShimV1::OsRecvMesg,
        }]),
        Err(AbiHostFunctionCatalogErrorV1::MisalignedTarget {
            target: 0x8000_8002
        })
    ));
    assert!(matches!(
        issue_abi_host_function_catalog_v1(vec![
            AbiHostShimBindingV1 {
                target_pc: 0x8000_8000,
                shim: AbiHostShimV1::OsRecvMesg,
            },
            AbiHostShimBindingV1 {
                target_pc: 0x8000_8000,
                shim: AbiHostShimV1::OsSiDeviceBusy,
            },
        ]),
        Err(AbiHostFunctionCatalogErrorV1::DuplicateTarget {
            target: 0x8000_8000
        })
    ));
}

#[test]
fn abi_host_function_catalog_error_message_is_byte_identical_to_the_manual_impl() {
    let err = AbiHostFunctionCatalogErrorV1::MisalignedTarget {
        target: 0x8000_8002,
    };
    assert_eq!(
        err.to_string(),
        format!("invalid ABI host-function catalog: {err:?}")
    );
}

#[test]
fn abi_host_semantic_receipt_changes_resolver_and_writer_model_identity() {
    let bank = BankId::new(0xca75);
    let dispatch = ProgramArtifactIdentity::new([0xd5; 32]);
    let arbitrary = CatalogResolverInstallV1::new(
        install_test_program(bank, 0x55),
        HostFunctionCatalogV1::new(vec![(0x8000_8000, os_si_device_busy)]).unwrap(),
        dispatch,
    );
    let authority = issue_abi_host_function_catalog_v1(vec![AbiHostShimBindingV1 {
        target_pc: 0x8000_8000,
        shim: AbiHostShimV1::OsSiDeviceBusy,
    }])
    .unwrap();
    let authoritative = CatalogResolverInstallV1::new_with_abi_host_catalog(
        install_test_program(bank, 0x55),
        authority,
        dispatch,
    );
    assert_ne!(
        resolver_install_definition_sha256(&arbitrary),
        resolver_install_definition_sha256(&authoritative),
    );
    assert_ne!(
        canonical_writer_program_model_sha256(&arbitrary, None, &[]),
        canonical_writer_program_model_sha256(&authoritative, None, &[]),
    );
}

#[test]
fn catalog_resolver_install_exposes_only_validated_execution_controls() {
    let first = BankId::new(0xca72);
    let second = BankId::new(0xca73);
    let hosts = HostFunctionCatalogV1::new(Vec::new()).unwrap();
    let mut install = CatalogResolverInstallV1::new(
        install_test_program(first, 0x22),
        hosts,
        ProgramArtifactIdentity::new([0xd2; 32]),
    );
    let first_identity = install.evidence().program_identity;

    assert_eq!(install.entry(), ExecutionKey::new(first, INSTALL_PC));
    install.set_budget(InstructionBudget::new(7).unwrap());
    assert_eq!(install.budget().get(), 7);
    assert_eq!(install.evidence().instruction_budget, 7);
    assert!(install
        .set_entry(ExecutionKey::new(first, GuestPc::new(INSTALL_PC.get() + 8)))
        .is_err());
    assert_eq!(install.entry(), ExecutionKey::new(first, INSTALL_PC));
    let second_word = ExecutionKey::new(first, GuestPc::new(INSTALL_PC.get() + 4));
    install.set_entry(second_word).unwrap();
    assert_eq!(install.evidence().entry, second_word);
    install
        .set_entry(ExecutionKey::new(first, INSTALL_PC))
        .unwrap();

    let mut storage = [];
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();
    assert_eq!(install.run(&mut ctx, &mut mem).instructions, 1);
    assert_eq!(
        install
            .dispatch_exposing_exceptions_at(install.entry(), &mut ctx, &mut mem)
            .unwrap()
            .exit,
        BlockExit::Yield(install.entry())
    );
    assert_eq!(
        install.program_evidence().identity,
        install.evidence().program_identity
    );
    assert_eq!(install.copy_execution_destinations().len(), 2);

    install.replace_program(install_test_program(second, 0x33));
    assert_eq!(install.entry(), ExecutionKey::new(second, INSTALL_PC));
    assert_eq!(install.budget().get(), 2);
    assert_ne!(install.evidence().program_identity, first_identity);
    assert!(install.evidence().host_target_pcs.is_empty());
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_exact_static_key_withhold_is_one_shot_and_restores_static_budget() {
    let bank = BankId::new(0xca7b);
    let selected = ExecutionKey::new(bank, INSTALL_PC);
    let neighbor = ExecutionKey::new(bank, GuestPc::new(INSTALL_PC.get() + 4));
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(bank, INSTALL_PC, vec![0, 0]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank,
                exact_withhold_normal_budget_runner,
                ProgramArtifactIdentity::new([0x7b; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(program, selected, InstructionBudget::new(8).unwrap()).unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xdb; 32]),
    );
    let identity = install.evidence().program_identity;
    let live = set_catalog_block_program(install, 0x8000);
    live.enable_dynamic_mapped_execution_with_exact_static_key_withheld(selected);
    warm_icache(&[INSTALL_PC]);
    let mut storage = vec![0; 0x8000];
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();

    let run = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(selected),
        InstructionBudget::new(8).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();

    assert_eq!(run.exit, BlockExit::Yield(neighbor));
    assert_eq!(run.instructions, 2);
    assert_eq!(live.dynamic_withheld_static_key.get(), None);
    assert_eq!(live.install.evidence().program_identity, identity);
    let telemetry = copy_dynamic_mapped_execution_telemetry_v1();
    assert_eq!(telemetry.aggregates.len(), 1);
    assert_eq!(telemetry.aggregates[0].charged_instructions, 1);
    assert_eq!(
        telemetry.aggregates[0].attempted_entries,
        vec![DynamicMappedEntryCountV1 {
            attempted_entry: selected,
            activations: 1,
            charged_instructions: 1,
            unsupported_exits: 0,
        }]
    );
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_exact_static_key_withhold_rejects_non_entry_member() {
    let program = install_test_program(INSTALL_BANK, 0x7a);
    let install = CatalogResolverInstallV1::new(
        program,
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xda; 32]),
    );
    let live = set_catalog_block_program(install, 0x8000);
    let selected = ExecutionKey::new(INSTALL_BANK, GuestPc::new(INSTALL_PC.get() + 4));

    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        live.enable_dynamic_mapped_execution_with_exact_static_key_withheld(selected);
    }))
    .expect_err("a non-entry static key was accepted for one-shot withholding");
    let failure = failure
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| failure.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(failure.contains("must select the canonical catalog entry"));
    assert!(live.dynamic_units.borrow().is_none());
    assert_eq!(live.dynamic_withheld_static_key.get(), None);
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn dynamic_attempted_alias_with_zero_charge_cannot_borrow_aggregate_work() {
    let live = set_catalog_block_program(
        CatalogResolverInstallV1::new(
            install_test_program(INSTALL_BANK, 0x79),
            HostFunctionCatalogV1::new(Vec::new()).unwrap(),
            ProgramArtifactIdentity::new([0xd9; 32]),
        ),
        0x8000,
    );
    live.enable_dynamic_mapped_execution();
    let first = ExecutionKey::new(INSTALL_BANK, INSTALL_PC);
    let alias = ExecutionKey::new(INSTALL_BANK, GuestPc::new(0xa000_7000));
    let mut storage = vec![0; 0x8000];
    put_physical_word(&mut storage, 0x7000, 0x1000_0001);
    put_physical_word(&mut storage, 0x7004, 0);
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();

    let positive = live
        .dynamic_units
        .borrow_mut()
        .as_mut()
        .unwrap()
        .activate_and_run(
            first,
            InstructionBudget::new(2).unwrap(),
            &mut ctx,
            &mut mem,
            |bank| live.reserves_bank(bank),
        )
        .unwrap();
    assert_eq!(positive.run.instructions, 2);
    live.record_dynamic_execution(first, &positive);

    let zero = live
        .dynamic_units
        .borrow_mut()
        .as_mut()
        .unwrap()
        .activate_and_run(
            alias,
            InstructionBudget::new(1).unwrap(),
            &mut ctx,
            &mut mem,
            |bank| live.reserves_bank(bank),
        )
        .unwrap();
    assert_eq!(zero.identity, positive.identity);
    assert_eq!(zero.run.instructions, 0);
    live.record_dynamic_execution(alias, &zero);

    let telemetry = copy_dynamic_mapped_execution_telemetry_v1();
    let [aggregate] = telemetry.aggregates.as_slice() else {
        panic!("expected one shared dynamic identity: {telemetry:?}");
    };
    assert_eq!(aggregate.charged_instructions, 2);
    let first_count = aggregate
        .attempted_entries
        .iter()
        .find(|entry| entry.attempted_entry == first)
        .unwrap();
    let alias_count = aggregate
        .attempted_entries
        .iter()
        .find(|entry| entry.attempted_entry == alias)
        .unwrap();
    assert_eq!(first_count.charged_instructions, 2);
    assert_eq!(alias_count.charged_instructions, 0);
    assert_eq!(alias_count.activations, 1);
    assert_eq!(alias_count.unsupported_exits, 0);
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_exact_static_key_withhold_preserves_branch_delay_budget() {
    // A cold I-cache refill would spend this test's few-instruction budget.
    warm_icache(&(0..16).map(|k| GuestPc::new(INSTALL_PC.get() + 4 * k)).collect::<Vec<_>>());
    let bank = BankId::new(0xca7a);
    let selected = ExecutionKey::new(bank, INSTALL_PC);
    let target = ExecutionKey::new(bank, GuestPc::new(INSTALL_PC.get() + 8));
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(bank, INSTALL_PC, vec![0, 0, 0]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank,
                install_test_runner,
                ProgramArtifactIdentity::new([0x7a; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(program, selected, InstructionBudget::new(3).unwrap()).unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xda; 32]),
    );
    let live = set_catalog_block_program(install, 0x8000);
    live.enable_dynamic_mapped_execution_with_exact_static_key_withheld(selected);
    let mut storage = vec![0; 0x8000];
    put_physical_word(&mut storage, INSTALL_PC.get() & 0x1fff_ffff, 0x1000_0001);
    put_physical_word(&mut storage, (INSTALL_PC.get() & 0x1fff_ffff) + 4, 0);
    let mut mem = Rdram::new(&mut storage);

    let error = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(selected),
        InstructionBudget::new(1).unwrap(),
        &mut RsContext::new(),
        &mut mem,
    )
    .expect_err("one instruction split a withheld branch/delay pair");
    assert!(error.to_string().contains("indivisible instruction unit"));
    assert_eq!(live.dynamic_withheld_static_key.get(), Some(selected));
    assert!(copy_dynamic_mapped_execution_telemetry_v1()
        .aggregates
        .is_empty());

    let run = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(selected),
        InstructionBudget::new(3).unwrap(),
        &mut RsContext::new(),
        &mut mem,
    )
    .unwrap();
    assert_eq!(run.exit, BlockExit::Yield(target));
    assert_eq!(run.instructions, 3);
    assert_eq!(live.dynamic_withheld_static_key.get(), None);
    let telemetry = copy_dynamic_mapped_execution_telemetry_v1();
    assert_eq!(telemetry.aggregates.len(), 1);
    assert_eq!(telemetry.aggregates[0].charged_instructions, 2);
    assert_eq!(
        telemetry.aggregates[0].attempted_entries[0].attempted_entry,
        selected
    );
    assert_eq!(
        telemetry.aggregates[0].attempted_entries[0].charged_instructions,
        2
    );
    assert_eq!(
        telemetry.aggregates[0].attempted_entries[0].unsupported_exits,
        0
    );
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_transfer_probe_stops_before_static_code_and_rejects_misalignment() {
    let next = ExecutionKey::new(INSTALL_BANK, GuestPc::new(INSTALL_PC.get() + 4));
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(INSTALL_BANK, next.pc, vec![0]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                INSTALL_BANK,
                install_test_runner,
                ProgramArtifactIdentity::new([0x7d; 32]),
            ),
        )
        .unwrap();
    let budget = InstructionBudget::new(2).unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(program, next, budget).unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xdd; 32]),
    );
    let live = set_catalog_block_program(install, 0x8000);
    live.enable_dynamic_mapped_execution();
    let mut storage = vec![0; 0x8000];
    let mut mem = Rdram::new(&mut storage);

    let ctx = RsContext::new();
    let bad_pc = GuestPc::new(INSTALL_PC.get() + 2);
    let expected = CpuFault::instruction_address_error(ExecutionKey::new(INSTALL_BANK, bad_pc));
    assert!(matches!(
        resolve_unified_catalog_target(&live, INSTALL_BANK, bad_pc, &ctx, &mem),
        Err(RunnersDispatchError::TargetUnresolved { target_pc, fault })
            if target_pc == bad_pc && fault == expected.to_string()
    ));

    let start =
        resolve_unified_catalog_target(&live, INSTALL_BANK, INSTALL_PC, &ctx, &mem).unwrap();
    warm_icache(&[INSTALL_PC]);
    for _ in 0..2 {
        let run =
            dispatch_unified_catalog_slice(&live, start, budget, &mut RsContext::new(), &mut mem)
                .unwrap();
        assert_eq!(run.exit, BlockExit::Yield(next));
        assert_eq!(run.instructions, 2);
        assert_eq!(run.blocks, 2);
    }
}

#[cfg(feature = "dynamic-mapped-runtime")]
fn opens_an_interrupt_window_then_leaves_the_static_program(
    entry: ExecutionKey,
    _budget: InstructionBudget,
    ctx: &mut RsContext,
    _mem: &mut Rdram<'_>,
) -> BlockRun {
    const STATUS_IE: u32 = 1;
    const STATUS_IM0: u32 = 1 << 8;
    assert_eq!(entry.pc, INSTALL_PC, "nothing after the window may run");
    ctx.cop0_status = STATUS_IE | STATUS_IM0;
    ctx.write_cop0(13, 1 << 8);
    BlockRun::new(
        BlockExit::ResolveTransfer {
            source_bank: entry.bank,
            target_pc: GuestPc::new(INSTALL_PC.get() + 0x10),
        },
        1,
    )
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn an_interrupt_window_is_served_before_a_static_miss_falls_back_to_dynamic_code() {
    let bank = BankId::new(0xca7e);
    let dynamic_pc = GuestPc::new(INSTALL_PC.get() + 0x10);
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::from_spans(bank, vec![CodeSpan::new(bank, INSTALL_PC, vec![0]).unwrap()])
                .unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank,
                opens_an_interrupt_window_then_leaves_the_static_program,
                ProgramArtifactIdentity::new([0x7e; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(bank, INSTALL_PC),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xde; 32]),
    );
    let live = set_catalog_block_program(install, 0x8000);
    live.enable_dynamic_mapped_execution();

    let mut storage = vec![0; 0x8000];
    // addiu $v1,$zero,1 ; then nothing: a dynamic instruction that must not retire.
    put_physical_word(&mut storage, dynamic_pc.get() & 0x1fff_ffff, 0x2403_0001);
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();

    let run = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(bank, INSTALL_PC)),
        InstructionBudget::new(8).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();

    assert_eq!(run.exit, BlockExit::Checkpoint(ExecutionKey::new(bank, dynamic_pc)));
    assert_eq!(run.instructions, 1);
    assert_eq!(ctx.r_u32(3), 0, "the dynamic destination ran before the sample");
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_budget_static_miss_dynamic_static_no_replay() {
    // A cold I-cache refill would spend this test's few-instruction budget.
    warm_icache(&(0..16).map(|k| GuestPc::new(INSTALL_PC.get() + 4 * k)).collect::<Vec<_>>());
    let bank = BankId::new(0xca7d);
    let dynamic_pc = GuestPc::new(INSTALL_PC.get() + 0x10);
    let static_resume = GuestPc::new(INSTALL_PC.get() + 0x20);
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::from_spans(
                bank,
                vec![
                    CodeSpan::new(bank, INSTALL_PC, vec![0]).unwrap(),
                    CodeSpan::new(bank, static_resume, vec![0]).unwrap(),
                ],
            )
            .unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank,
                unified_transition_test_runner,
                ProgramArtifactIdentity::new([0x7d; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(bank, INSTALL_PC),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xdd; 32]),
    );
    let static_identity = install.evidence().program_identity;
    let live = set_catalog_block_program(install, 0x8000);
    live.enable_dynamic_mapped_execution();

    let mut storage = vec![0; 0x8000];
    let jump = 0x0800_0000 | ((static_resume.get() >> 2) & 0x03ff_ffff);
    put_physical_word(&mut storage, dynamic_pc.get() & 0x1fff_ffff, jump);
    put_physical_word(&mut storage, (dynamic_pc.get() & 0x1fff_ffff) + 4, 0);
    let mut mem = Rdram::new(&mut storage);

    let mut checkpoint_ctx = RsContext::new();
    let checkpoint = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(bank, INSTALL_PC)),
        InstructionBudget::new(2).unwrap(),
        &mut checkpoint_ctx,
        &mut mem,
    )
    .expect("prior static work must checkpoint before a final dynamic branch/delay pair");
    assert_eq!(
        checkpoint.exit,
        BlockExit::Checkpoint(ExecutionKey::new(bank, dynamic_pc))
    );
    assert_eq!(checkpoint.instructions, 1);
    assert_eq!(checkpoint.blocks, 1);
    assert_eq!(checkpoint_ctx.r_u32(2), 1);
    assert_eq!(
        live.dynamic_units
            .borrow()
            .as_ref()
            .expect("dynamic catalog remains installed")
            .admitted_len(),
        1,
        "classifying the indivisible unit admits its exact fetched identity"
    );
    assert!(
        copy_dynamic_mapped_execution_telemetry_v1()
            .aggregates
            .is_empty(),
        "a rejected indivisible unit must not publish execution telemetry"
    );

    let mut ctx = RsContext::new();
    set_canonical_block_instruction_limit_v1(Some(4));
    assert_eq!(live.next_dispatch_budget().get(), 4);

    let run = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(bank, INSTALL_PC)),
        live.next_dispatch_budget(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();

    assert_eq!(
        run.exit,
        BlockExit::Yield(ExecutionKey::new(bank, static_resume))
    );
    assert_eq!(run.instructions, 4);
    live.charge_canonical_instructions(run.instructions);
    assert_eq!(live.canonical_charged_instructions.get(), 4);
    let split = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = live.next_dispatch_budget();
    }))
    .expect_err("dispatch may not continue past the exact limit");
    let split = split
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| split.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(split.contains("limit 4 was already reached"));
    assert_eq!(ctx.r_u32(2), 1, "static source replayed after its miss");
    assert_eq!(
        ctx.r_u32(3),
        1,
        "one-instruction static continuation did not reach the exact ceiling"
    );
    assert_eq!(live.install.evidence().program_identity, static_identity);
    assert_eq!(
        live.dynamic_units
            .borrow()
            .as_ref()
            .expect("dynamic catalog remains installed")
            .admitted_len(),
        1
    );
    let telemetry = copy_dynamic_mapped_execution_telemetry_v1();
    assert_eq!(telemetry.aggregates.len(), 1);
    assert_eq!(telemetry.dropped_identity_activations, 0);
    assert_eq!(telemetry.dropped_attempted_entry_activations, 0);
    assert_eq!(telemetry.aggregates[0].activations, 1);
    assert_eq!(telemetry.aggregates[0].charged_instructions, 2);
    assert_eq!(telemetry.aggregates[0].unsupported_exits, 0);
    assert_eq!(
        telemetry.aggregates[0].attempted_entries,
        vec![DynamicMappedEntryCountV1 {
            attempted_entry: ExecutionKey::new(bank, dynamic_pc),
            activations: 1,
            charged_instructions: 2,
            unsupported_exits: 0,
        }]
    );
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_call_host_precedes_dynamic() {
    let bank = BankId::new(0xca7e);
    let host_pc = GuestPc::new(INSTALL_PC.get() + 0x10);
    let resume = ExecutionKey::new(bank, GuestPc::new(INSTALL_PC.get() + 0x20));
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::from_spans(
                bank,
                vec![
                    CodeSpan::new(bank, INSTALL_PC, vec![0]).unwrap(),
                    CodeSpan::new(bank, resume.pc, vec![0]).unwrap(),
                ],
            )
            .unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank,
                unified_host_precedence_runner,
                ProgramArtifactIdentity::new([0x7e; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(bank, INSTALL_PC),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(vec![(host_pc.get(), install_test_host)]).unwrap(),
        ProgramArtifactIdentity::new([0xde; 32]),
    );
    let live = set_catalog_block_program(install, 0x8000);
    live.enable_dynamic_mapped_execution();
    let mut storage = vec![0; 0x8000];
    put_physical_word(&mut storage, host_pc.get() & 0x1fff_ffff, 0x2402_0063);
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();

    let run = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(bank, INSTALL_PC)),
        InstructionBudget::new(8).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();

    assert_eq!(
        run.exit,
        BlockExit::HostCall {
            vram: host_pc,
            resume,
        }
    );
    assert_eq!(run.instructions, 1);
    assert_eq!(ctx.r_u32(2), 1);
    assert_eq!(
        live.dynamic_units
            .borrow()
            .as_ref()
            .expect("dynamic catalog remains installed")
            .admitted_len(),
        0,
        "an exact host binding must win before dynamic admission"
    );
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_precompiled_activation_precedes_dynamic() {
    let generation_word = 0x2402_0001;
    let generation_pc = GuestPc::new(0x8000_a000);
    let generation_bank = BankId::new(0xb00a);
    let live = set_catalog_generation_program(
        bootstrap_test_install_with_generation(0, generation_word),
        0xb000,
    );
    live.enable_dynamic_mapped_execution();
    let mut storage = vec![0; 0xb000];
    put_physical_word(&mut storage, 0xa000, generation_word);
    let mem = Rdram::new(&mut storage);

    let target =
        resolve_unified_catalog_target(&live, INSTALL_BANK, generation_pc, &RsContext::new(), &mem)
            .unwrap();

    assert_eq!(
        target,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(generation_bank, generation_pc))
    );
    assert_eq!(
        live.dynamic_units
            .borrow()
            .as_ref()
            .expect("dynamic catalog remains installed")
            .admitted_len(),
        0,
        "a digest-matched precompiled generation must win before dynamic admission"
    );
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_dynamic_fetch_fault_preserves_prior_work() {
    let bank = BankId::new(0xca7f);
    let target_pc = GuestPc::new(0x0040_0000);
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(bank, INSTALL_PC, vec![0]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank,
                unified_tlb_fault_runner,
                ProgramArtifactIdentity::new([0x7f; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(bank, INSTALL_PC),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xdf; 32]),
    );
    let live = set_catalog_block_program(install, 0x8000);
    live.enable_dynamic_mapped_execution();
    let mut storage = vec![0; 0x8000];
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();
    ctx.initialize_invalid_tlb_entries();

    let run = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(bank, INSTALL_PC)),
        InstructionBudget::new(8).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();

    assert_eq!(run.instructions, 2, "source work plus faulting fetch");
    assert_eq!(ctx.r_u32(2), 1, "static source must not replay");
    assert!(matches!(
        run.exit,
        BlockExit::Fault(CpuFault {
            at: ExecutionKey { pc, .. },
            kind: CpuFaultKind::Exception {
                exception: CpuException::TlbRefillLoad,
                epc,
                branch_delay: false,
                bad_vaddr: Some(0x0040_0000),
                ..
            },
        }) if pc == target_pc && epc == target_pc
    ));
    assert_eq!(
        live.dynamic_units
            .borrow()
            .as_ref()
            .expect("dynamic catalog remains installed")
            .admitted_len(),
        0
    );
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_delay_store_refetches_dynamic_target() {
    let bank = BankId::new(0xca80);
    let branch_pc = GuestPc::new(INSTALL_PC.get() + 0x10);
    let target_pc = GuestPc::new(branch_pc.get() + 0x0c);
    let static_resume = GuestPc::new(INSTALL_PC.get() + 0x40);
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::from_spans(
                bank,
                vec![
                    CodeSpan::new(bank, INSTALL_PC, vec![0]).unwrap(),
                    CodeSpan::new(bank, static_resume, vec![0]).unwrap(),
                ],
            )
            .unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank,
                unified_dynamic_writer_runner,
                ProgramArtifactIdentity::new([0x80; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(bank, INSTALL_PC),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xe0; 32]),
    );
    let live = set_catalog_block_program(install, 0x8000);
    live.enable_dynamic_mapped_execution();
    let mut storage = vec![0; 0x8000];
    put_physical_word(&mut storage, branch_pc.get() & 0x1fff_ffff, 0x1000_0002);
    put_physical_word(
        &mut storage,
        (branch_pc.get() & 0x1fff_ffff) + 4,
        0xac88_0000,
    );
    put_physical_word(&mut storage, target_pc.get() & 0x1fff_ffff, 0x2442_0001);
    put_physical_word(&mut storage, (target_pc.get() & 0x1fff_ffff) + 4, 0);
    let replacement_jump = 0x0800_0000 | ((static_resume.get() >> 2) & 0x03ff_ffff);
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();
    ctx.set_r(4, 0xffff_ffff_0000_0000 | u64::from(target_pc.get()));
    ctx.set_r(8, u64::from(replacement_jump));
    // The target's delay slot sits on the next cache line.
    warm_icache(&[branch_pc, target_pc, GuestPc::new(target_pc.get() + 4)]);
    warm_dcache(target_pc.get());

    let run = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(bank, INSTALL_PC)),
        InstructionBudget::new(8).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();

    assert_eq!(
        run.exit,
        BlockExit::Yield(ExecutionKey::new(bank, static_resume))
    );
    assert_eq!(run.instructions, 6);
    assert_eq!(ctx.r_u32(2), 0, "stale target instruction executed");
    assert_eq!(ctx.r_u32(3), 1);
    assert_eq!(
        mem.load_w(0xffff_ffff_0000_0000 | u64::from(target_pc.get())) as u32,
        replacement_jump
    );
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_executable_write_publishes_before_continuation() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    with_host(|host| *host = crate::HostState::default());
    let bank = BankId::new(0xca82);
    let entry = ExecutionKey::new(bank, INSTALL_PC);
    let resume = ExecutionKey::new(bank, GuestPc::new(INSTALL_PC.get() + 4));
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::new(bank, INSTALL_PC, vec![0, 0]).unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank,
                unified_executable_write_boundary_runner,
                ProgramArtifactIdentity::new([0x82; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(program, entry, InstructionBudget::new(8).unwrap()).unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xe2; 32]),
    );
    let storage = crate::test_support::process_lifetime_rdram_with_len(0x8000);
    let thread_id = 0xca82;

    // SAFETY: `storage` remains live until the installed thread returns.
    unsafe {
        boot_thread0_catalog_program_with_dynamic_mapped_v1(
            storage.as_mut_ptr(),
            storage.len(),
            install,
            test_boot_context(INSTALL_PC),
            thread_id,
            10,
        );
    }

    assert!(crate::run_one_step());
    let publications = copy_canonical_thread_publications_v1();
    let [CanonicalThreadPublicationV1::Exact(write)] = publications.as_slice() else {
        panic!("expected executable-write publication: {publications:?}");
    };
    assert_eq!(
        write.pending_exit,
        BlockExit::ExecutableWrite {
            source_bank: bank,
            resume,
        }
    );
    assert_eq!(write.charged_instructions, 1);
    assert_eq!(
        write.cpu.gprs[2], 0,
        "continuation crossed the write boundary"
    );
    assert!(!crate::is_thread_dead(thread_id));

    assert!(crate::run_one_step());
    let publications = copy_canonical_thread_publications_v1();
    let [CanonicalThreadPublicationV1::Exact(continuation)] = publications.as_slice() else {
        panic!("expected resumed continuation publication: {publications:?}");
    };
    assert_eq!(continuation.pending_exit, BlockExit::ThreadReturn);
    assert_eq!(continuation.charged_instructions, 1);
    assert_eq!(continuation.cpu.gprs[2], 1);
    crate::run_to_idle();
    assert!(crate::is_thread_dead(thread_id));
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_unsupported_dynamic_word_is_loud_with_prior_count() {
    let bank = BankId::new(0xca81);
    let dynamic_pc = GuestPc::new(INSTALL_PC.get() + 0x10);
    let static_resume = GuestPc::new(INSTALL_PC.get() + 0x20);
    let mut program = BlockProgram::new();
    program
        .register(
            CodeBank::from_spans(
                bank,
                vec![
                    CodeSpan::new(bank, INSTALL_PC, vec![0]).unwrap(),
                    CodeSpan::new(bank, static_resume, vec![0]).unwrap(),
                ],
            )
            .unwrap(),
            GeneratedBankRunner::new_with_artifact_identity(
                bank,
                unified_transition_test_runner,
                ProgramArtifactIdentity::new([0x81; 32]),
            ),
        )
        .unwrap();
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(bank, INSTALL_PC),
            InstructionBudget::new(8).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xe1; 32]),
    );
    let live = set_catalog_block_program(install, 0x8000);
    live.enable_dynamic_mapped_execution();
    let mut storage = vec![0; 0x8000];
    put_physical_word(&mut storage, dynamic_pc.get() & 0x1fff_ffff, 0xc800_0000); // lwc2
    let mut mem = Rdram::new(&mut storage);
    let mut ctx = RsContext::new();
    // CU2 clear takes the guest CpU vector before unsupported-op accounting.
    ctx.cop0_status |= 1 << 30;

    let run = dispatch_unified_catalog_slice(
        &live,
        UnifiedCatalogTargetV1::Static(ExecutionKey::new(bank, INSTALL_PC)),
        InstructionBudget::new(8).unwrap(),
        &mut ctx,
        &mut mem,
    )
    .unwrap();

    assert_eq!(run.instructions, 1, "only the static source retired");
    assert_eq!(ctx.r_u32(2), 1, "static source replayed after its miss");
    assert!(matches!(
        run.exit,
        BlockExit::Fault(CpuFault {
            at: ExecutionKey { pc, .. },
            kind: CpuFaultKind::UnsupportedInstruction { word: 0xc800_0000 },
        }) if pc == dynamic_pc
    ));
    let telemetry = copy_dynamic_mapped_execution_telemetry_v1();
    assert_eq!(telemetry.aggregates.len(), 1);
    assert_eq!(telemetry.dropped_identity_unsupported_exits, 0);
    assert_eq!(telemetry.aggregates[0].charged_instructions, 0);
    assert_eq!(telemetry.aggregates[0].unsupported_exits, 1);
    assert_eq!(telemetry.aggregates[0].attempted_entries.len(), 1);
    assert_eq!(
        telemetry.aggregates[0].attempted_entries[0],
        DynamicMappedEntryCountV1 {
            attempted_entry: ExecutionKey::new(bank, dynamic_pc),
            activations: 1,
            charged_instructions: 0,
            unsupported_exits: 1,
        }
    );
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_unified_entry_ambiguity_cannot_fall_back_or_mint_static_evidence() {
    let first = BankId::new(0xca82);
    let second = BankId::new(0xca83);
    let mut program = BlockProgram::new();
    for (bank, artifact) in [(first, 0x82), (second, 0x83)] {
        program
            .register(
                CodeBank::new(bank, INSTALL_PC, vec![0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    install_test_runner,
                    ProgramArtifactIdentity::new([artifact; 32]),
                ),
            )
            .unwrap();
    }
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(first, INSTALL_PC),
            InstructionBudget::new(2).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xe2; 32]),
    );
    let live = set_catalog_block_program(install, 0x8000);
    live.enable_dynamic_mapped_execution();
    let mut storage = vec![0; 0x8000];
    let mem = Rdram::new(&mut storage);

    let error =
        resolve_unified_catalog_entry(&live, INSTALL_PC, &RsContext::new(), &mem).unwrap_err();
    assert!(
        error.to_string().contains("ambiguous"),
        "bankless entry ambiguity was hidden by dynamic fallback: {error}"
    );
    let evidence = std::panic::catch_unwind(recompiled_program_evidence_snapshot);
    assert!(
        evidence.is_err(),
        "dynamic execution exposed an incomplete static program-evidence snapshot"
    );
}

#[cfg(feature = "dynamic-mapped-runtime")]
#[test]
fn canonical_dynamic_install_rejects_all_static_writer_authority_paths() {
    let bank = BankId::new(0xca84);
    let install = CatalogResolverInstallV1::new(
        install_test_program(bank, 0x84),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xe4; 32]),
    );
    let live = set_catalog_block_program(install, 0x8000);
    live.enable_dynamic_mapped_execution();

    assert_eq!(
        live.mint_bootstrap_writer_completion(&[]).unwrap_err(),
        BootstrapWriterChannelCompletionErrorV1::DynamicExecutionInstalled
    );
    assert_eq!(
        live.begin_cpu_writer_runtime_trace_epoch().unwrap_err(),
        CpuWriterRuntimeStateErrorV1::DynamicExecutionInstalled
    );
    assert_eq!(
        live.begin_host_abi_writer_runtime_trace_epoch()
            .unwrap_err(),
        HostAbiWriterRuntimeStateErrorV1::DynamicExecutionInstalled
    );
    assert_eq!(
        live.begin_rsp_writer_runtime_trace_epoch().unwrap_err(),
        RspWriterRuntimeStateErrorV1::DynamicExecutionInstalled
    );
    assert_eq!(
        live.begin_rdp_renderer_writer_runtime_trace_epoch()
            .unwrap_err(),
        RdpRendererWriterRuntimeStateErrorV1::DynamicExecutionInstalled
    );
    assert_eq!(
        live.begin_pi_writer_runtime_trace_epoch(false, false, false)
            .unwrap_err(),
        PiWriterRuntimeStateErrorV1::DynamicExecutionInstalled
    );
    assert_eq!(
        live.take_si_writer_runtime_state(&[], false, &[], false, false)
            .unwrap_err(),
        SiWriterRuntimeStateErrorV1::DynamicExecutionInstalled
    );
    assert_eq!(
        live.begin_sp_writer_runtime_trace_epoch().unwrap_err(),
        SpWriterRuntimeStateErrorV1::DynamicExecutionInstalled
    );
}

#[test]
fn catalog_resolver_install_preserves_fail_closed_static_resolution() {
    let first = BankId::new(0xca74);
    let second = BankId::new(0xca75);
    let unique = BankId::new(0xca76);
    let unique_pc = GuestPc::new(0x8000_a000);
    let mut program = BlockProgram::new();
    for (bank, pc, artifact_byte) in [
        (second, INSTALL_PC, 0x42),
        (first, INSTALL_PC, 0x41),
        (unique, unique_pc, 0x43),
    ] {
        program
            .register(
                CodeBank::new(bank, pc, vec![0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    bank,
                    install_test_runner,
                    ProgramArtifactIdentity::new([artifact_byte; 32]),
                ),
            )
            .unwrap();
    }
    let install = CatalogResolverInstallV1::new(
        CatalogBlockProgramV1::new(
            program,
            ExecutionKey::new(first, INSTALL_PC),
            InstructionBudget::new(2).unwrap(),
        )
        .unwrap(),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xd4; 32]),
    );
    let evidence = install.evidence().clone();

    assert!(matches!(
        install.resolve_entry(INSTALL_PC),
        Err(CpuFault {
            kind: CpuFaultKind::AmbiguousPc {
                first_candidate,
                second_candidate,
                candidate_count: 2,
            },
            ..
        }) if first_candidate == first && second_candidate == second
    ));
    assert_eq!(
        install.resolve_transfer(second, INSTALL_PC).unwrap(),
        ExecutionKey::new(second, INSTALL_PC)
    );
    assert_eq!(
        install.resolve_transfer(first, unique_pc).unwrap(),
        ExecutionKey::new(unique, unique_pc)
    );

    let sparse_hole = GuestPc::new(INSTALL_PC.get() + 4);
    assert!(matches!(
        install.resolve_transfer(first, sparse_hole),
        Err(CpuFault {
            kind: CpuFaultKind::UnmappedPc { .. },
            ..
        })
    ));
    let misaligned = GuestPc::new(INSTALL_PC.get() + 2);
    assert!(matches!(
        install.resolve_entry(misaligned),
        Err(CpuFault {
            kind: CpuFaultKind::Exception {
                exception: CpuException::AddressErrorLoad,
                ..
            },
            ..
        })
    ));

    let previous = fn64_cpu_runtime::set_host_lookup(Some(install_test_legacy_host_lookup));
    assert!(matches!(
        install.resolve_call(first, sparse_hole),
        Err(CpuFault {
            kind: CpuFaultKind::UnmappedPc { .. },
            ..
        })
    ));
    fn64_cpu_runtime::set_host_lookup(previous);
    assert_eq!(install.evidence(), &evidence);
}

#[test]
fn only_canonical_install_populates_catalog_evidence_and_legacy_clears_it() {
    let bank = BankId::new(0xca77);
    let install = CatalogResolverInstallV1::new(
        install_test_program(bank, 0x61),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xd5; 32]),
    );
    let expected = install.evidence().clone();
    set_catalog_block_program(install, 0x7008);
    assert_eq!(
        catalog_resolver_install_evidence_snapshot(),
        Some(expected.clone())
    );
    assert!(matches!(
        recompiled_program_evidence_snapshot(),
        Some(RecompiledProgramEvidenceSnapshot::Block {
            dispatch_artifact_identity,
            instruction_budget: 2,
            ref executable_regions,
            ref pending_executable_writes,
            ..
        }) if dispatch_artifact_identity == expected.dispatch_artifact_identity
            && executable_regions.is_empty()
            && pending_executable_writes.is_empty()
    ));

    set_entry_lookup(install_test_function_lookup, 0x100);
    assert_eq!(catalog_resolver_install_evidence_snapshot(), None);

    let second = CatalogResolverInstallV1::new(
        install_test_program(bank, 0x62),
        HostFunctionCatalogV1::new(Vec::new()).unwrap(),
        ProgramArtifactIdentity::new([0xd6; 32]),
    );
    set_catalog_block_program(second, 0x7008);
    let legacy = LiveBlockProgram {
        program: Rc::new(RefCell::new(BlockProgram::new())),
        entry_lookup: install_test_entry_lookup,
        transfer_lookup: install_test_transfer_lookup,
        budget: InstructionBudget::new(2).unwrap(),
        dispatch_artifact_identity: None,
        executable_regions: Rc::new(RefCell::new(Vec::new())),
        precompiled_generations: Rc::new(RefCell::new(None)),
    };
    set_block_program(legacy, 0x100);
    assert_eq!(catalog_resolver_install_evidence_snapshot(), None);
}

#[test]
fn catalog_resolver_feature_predicate_is_only_lane_eligibility() {
    let eligible = StaticExecutionBuildReceipt {
        schema: 1,
        aot_runtime: true,
        production_aot: true,
        dev_interpreter: false,
    };
    assert!(catalog_resolver_feature_lane_eligible(eligible));
    assert!(!catalog_resolver_feature_lane_eligible(
        StaticExecutionBuildReceipt {
            production_aot: false,
            ..eligible
        }
    ));
    assert!(!catalog_resolver_feature_lane_eligible(
        StaticExecutionBuildReceipt {
            aot_runtime: false,
            ..eligible
        }
    ));
    assert!(!catalog_resolver_feature_lane_eligible(
        StaticExecutionBuildReceipt {
            dev_interpreter: true,
            ..eligible
        }
    ));
}

#[test]
#[should_panic(expected = "catalog does not match the live BlockProgram")]
fn installing_generation_catalog_rejects_a_missing_shard_bank() {
    let live = LiveBlockProgram {
        program: Rc::new(RefCell::new(BlockProgram::new())),
        entry_lookup: live_entry_lookup,
        transfer_lookup: live_transfer_lookup,
        budget: InstructionBudget::new(2).unwrap(),
        dispatch_artifact_identity: None,
        executable_regions: Rc::new(RefCell::new(Vec::new())),
        precompiled_generations: Rc::new(RefCell::new(None)),
    };
    set_block_program(live, 0x100);
    let start = GuestPc::new(0x8000_0100);
    let end = GuestPc::new(start.get() + 4);
    let bank = BankId::new(0xBAD);
    let mut catalog = PrecompiledGenerationCatalog::new();
    catalog
        .register(
            PrecompiledGeneration::new(
                GenerationId::new(1),
                start,
                end,
                start,
                end,
                [0; 32],
                vec![PrecompiledShard::new(bank, start, end).unwrap()],
            )
            .unwrap(),
        )
        .unwrap();

    install_precompiled_generation_catalog(catalog);
}

#[test]
fn catalog_boot_context_is_checked_before_unified_dispatch() {
    let entry = ExecutionKey::new(INSTALL_BANK, INSTALL_PC);
    let boot_context = test_boot_context(INSTALL_PC);
    let mut ctx = RsContext::new();
    ctx.restore_boot_context(&boot_context).unwrap();
    validate_restored_catalog_boot_context(entry, &boot_context, &ctx);

    ctx.set_r32(20, 1);
    let state_failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        validate_restored_catalog_boot_context(entry, &boot_context, &ctx);
    }))
    .expect_err("a mismatched restored boot register reached unified dispatch");
    let state_failure = state_failure
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| state_failure.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(state_failure.contains("before first unified dispatch"));

    let entry_failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        validate_restored_catalog_boot_context(
            ExecutionKey::new(INSTALL_BANK, GuestPc::new(INSTALL_PC.get() + 4)),
            &boot_context,
            &RsContext::new(),
        );
    }))
    .expect_err("a non-BootContext entry reached first unified dispatch");
    let entry_failure = entry_failure
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| entry_failure.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(entry_failure.contains("dispatch entry differs"));
}
