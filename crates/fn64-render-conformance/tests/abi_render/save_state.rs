mod tests {
    use fn64_abi::save_state::{session_state_shape, FORMAT_VERSION};
    use sha2::{Digest, Sha256};

    /// The versions since shapes are pinned, with the first bytes of the SHA-256
    /// of each. Append to it: an entry that changes is a version with two
    /// encodings.
    const SHAPES: [(u32, &str); 13] = [
        (13, "04eefa8e3c4d748e80fd36ef2a25b448"),
        (14, "9b472917790bd23bafceb9e2a2d97237"),
        (15, "b3b32e1e1cbb99a4fd4c68b4687f9d19"),
        (16, "706fe8b75cebfc1bc35953d63569a66b"),
        (17, "bc5b055c0820277f940e101448ba416d"),
        (18, "a0b84566cf5c9eb86e4c24054e11c4d8"),
        (19, "5916be1e8984f637541729f164667b97"),
        (20, "13e52f3a7c443490d774dca091a33f4f"),
        (21, "f7ba80cc7f244716f14b0458f47f6278"),
        (22, "2d83e0b9469a5ff350320aaf163ea84a"),
        (23, "3e5ec22b70584d1aa1f2ba27fa118a51"),
        (24, "e1fdb1b5880d8acb251befdc53438580"),
        (25, "761b93b7bebd94d06ffc29cfa5a6eb76"),
    ];

    #[test]
    fn the_format_version_names_one_encoding() {
        assert!(
            SHAPES.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "a version is listed once"
        );
        let shape = format!(
            "{}\nrenderer:{}",
            session_state_shape(),
            fn64_render_wgpu::renderer_state_shape(),
        );
        let digest: String = Sha256::digest(&shape)
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            SHAPES.last(),
            Some(&(FORMAT_VERSION, digest.as_str())),
            "the encoding of a saved type changed. Raise FORMAT_VERSION and append the new pair. \
             The encoding is now:\n{shape}"
        );
    }
}

fn64_abi::with_abi_dynamic_runtime! {
    mod rollback {
        mod tests {
            use fn64_abi::recompiled::{
                boot_thread0_validated_catalog_generation_program_with_exact_static_key_withheld_v1,
                read_guest_physical, write_guest_physical, CatalogGenerationInstallV1,
                CatalogResolverInstallV1,
            };
            use fn64_abi::save_state::{
                rollback::{
                    test_support::{self, Damage},
                    Checkpoint, Machine, Readback,
                },
                SaveStateError,
            };
            use fn64_cpu_runtime::{
                BackedPrecompiledGenerationCatalogV1, BankId, BlockExit, BlockRun, BootCicIdentity,
                BootContext, BootCop0Context, BootRegion, BootTvStandard, CatalogBlockProgramV1,
                CodeBank, CpuFault, CpuFaultKind, ExecutionKey, GeneratedBankRunner, GuestPc,
                HostFunctionCatalogV1, InstructionBudget, ProgramArtifactIdentity, Rdram,
                RecompContext, Sha256Digest, BOOT_CONTEXT_SCHEMA_V1,
            };
            use fn64_runtime::{
                rdram::DEFAULT_RDRAM_SIZE, ControllerPollOrdinal, ControllerPortSet, NetplaySessionId,
            };

            const THREAD: u32 = 0xb007;
            const BANK: BankId = BankId::new(0xb007);
            const ENTRY: u32 = 0x8000_2000;
            const FLAG: u32 = 0x3000;
            // Spin until FLAG is set, then jump into an MMIO page.
            const GUEST: [u32; 8] = [
                0x3c08_8000, // lui t0,0x8000
                0x8d09_3000, // lw t1,FLAG(t0)
                0x1120_fffe, // beqz t1,-2
                0,
                0x3c1a_a460, // lui k0,0xa460
                0x0340_0008, // jr k0
                0,
                0,
            ];

            fn withheld(
                at: ExecutionKey,
                _: InstructionBudget,
                _: &mut RecompContext,
                _: &mut Rdram<'_>,
            ) -> BlockRun {
                let kind = CpuFaultKind::MissingAotEntry;
                BlockRun::new(BlockExit::Fault(CpuFault { at, kind }), 0)
            }

            fn boot_context() -> BootContext {
                let rom = test_support::installed_rom_digest();
                BootContext {
                    schema: BOOT_CONTEXT_SCHEMA_V1.to_string(),
                    producer: "fn64-abi rollback restore test".to_string(),
                    normalized_rom_sha256: Sha256Digest::from_bytes(rom),
                    cic: BootCicIdentity {
                        ipl3_sha256: Sha256Digest::from_bytes([0; 32]),
                    },
                    region: BootRegion {
                        destination_code: b'E',
                        tv_standard: BootTvStandard::Ntsc,
                    },
                    entry_pc: ENTRY,
                    gprs: [0; 32],
                    hi: 0,
                    lo: 0,
                    cp0: BootCop0Context { registers: [0; 32] },
                }
            }

            fn boot() {
                let code: Vec<u8> = GUEST.iter().flat_map(|word| word.to_be_bytes()).collect();
                let mut rom = vec![0; 0x1000];
                rom[0x100..0x100 + code.len()].copy_from_slice(&code);
                fn64_abi::configure_tv_type(fn64_runtime::TvType::Ntsc);
                fn64_abi::load_rom(rom.clone());
                test_support::reset_guest_executor();
                let entry = ExecutionKey::new(BANK, GuestPc::new(ENTRY));
                let mut program = fn64_cpu_runtime::BlockProgram::new();
                program
                    .register(
                        CodeBank::new(BANK, entry.pc, vec![GUEST[0]]).unwrap(),
                        GeneratedBankRunner::new_with_artifact_identity(
                            BANK,
                            withheld,
                            ProgramArtifactIdentity::new([1; 32]),
                        ),
                    )
                    .unwrap();
                let program =
                    CatalogBlockProgramV1::new(program, entry, InstructionBudget::new(64).unwrap())
                        .unwrap();
                let resolver = CatalogResolverInstallV1::new(
                    program,
                    HostFunctionCatalogV1::new(Vec::new()).unwrap(),
                    ProgramArtifactIdentity::new([2; 32]),
                );
                let generations = BackedPrecompiledGenerationCatalogV1::new(
                    fn64_cpu_runtime::PrecompiledGenerationCatalog::new(),
                    Vec::new(),
                )
                .unwrap();
                let install = CatalogGenerationInstallV1::new(resolver, generations).unwrap();
                let mut import = install
                    .begin_bootstrap_import_v1(&rom, DEFAULT_RDRAM_SIZE, fn64_runtime::TvType::Ntsc)
                    .unwrap();
                import
                    .publish_resident_rom_image(0x100, ENTRY, code.len() as u32)
                    .unwrap();
                let validated = import.commit().unwrap();
                boot_thread0_validated_catalog_generation_program_with_exact_static_key_withheld_v1(
                    validated,
                    install,
                    entry,
                    boot_context(),
                    THREAD,
                    fn64_runtime::BOOTSTRAP_THREAD_PRIORITY,
                )
                .unwrap();
                let (backend, dpc) = fn64_render_wgpu::WgpuBackend::try_new().unwrap();
                fn64_abi::set_render_backend(Box::new(backend), DEFAULT_RDRAM_SIZE);
                fn64_abi::set_raw_dpc_session(dpc);
            }

            #[test]
            fn a_refused_checkpoint_leaves_the_crashed_session_alone() {
                boot();
                let first = ControllerPollOrdinal::new(3);
                let mut machine = Machine::install(
                    Readback::MaterializeHostDigest,
                    NetplaySessionId::from_bytes([7; 16]),
                    ControllerPortSet::from_ports([fn64_runtime::ControllerPort::PORT_1]),
                    first,
                    1 << 20,
                )
                .unwrap();
                for _ in 0..4 {
                    assert!(fn64_abi::run_one_step());
                }
                let mut slot = Checkpoint::new(1 << 20);
                machine.capture(&mut slot).unwrap();
                let saved_time = fn64_abi::sim_time();

                assert!(write_guest_physical(FLAG, &[0, 0, 0, 1]));
                for _ in 0..64 {
                    if fn64_abi::session_crash().is_some() {
                        break;
                    }
                    let _ = fn64_abi::try_run_one_step();
                }
                let crashed = test_support::crashed_state();

                // A cut-off payload, then whole ones another session made.
                let good = test_support::Owners::capture(&slot);
                good.damage(&mut slot, Damage::Truncated);
                assert!(matches!(
                    machine.restore(&slot),
                    Err(SaveStateError::Malformed(_))
                ));
                assert_eq!(test_support::crashed_state(), crashed);

                for mismatch in [Damage::OtherPolicy, Damage::MissingCacheTags] {
                    good.damage(&mut slot, mismatch);
                    assert!(matches!(
                        machine.restore(&slot),
                        Err(SaveStateError::Incompatible(_))
                    ));
                    assert_eq!(test_support::crashed_state(), crashed);
                }

                // Well-formed owners around a renderer part cut after its format.
                good.damage(&mut slot, Damage::RendererPrefix(4));
                let scratch = DEFAULT_RDRAM_SIZE as u32 - 0x1000;
                let idle_loop = read_guest_physical(scratch, 8).unwrap();
                let refused = machine.restore(&slot);
                assert!(
                    matches!(refused, Err(SaveStateError::Renderer(_))),
                    "{refused:?}"
                );
                assert_eq!(read_guest_physical(scratch, 8).unwrap(), idle_loop);
                assert_eq!(test_support::crashed_state(), crashed);

                // The refusals cost nothing: the intact checkpoint still rewinds.
                good.restore(&mut slot);
                assert_eq!(machine.restore(&slot).unwrap(), first);
                assert!(fn64_abi::session_crash().is_none());
                assert_eq!(fn64_abi::sim_time(), saved_time);
                for _ in 0..4 {
                    assert!(fn64_abi::run_one_step());
                }
                fn64_abi::teardown_and_reset_session();
                assert!(matches!(
                    machine.restore(&slot),
                    Err(SaveStateError::Incompatible("the rollback session ended"))
                ));
            }
        }
    }
}
