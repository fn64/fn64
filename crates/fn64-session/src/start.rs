//! The ABI-touching half of a boot. Every `fn64-abi` owner is thread-local,
//! so install and start must happen on the thread that will pump the guest.

use crate::bindings::KernelPlan;
use crate::context::derive_cic_boot_context;
use crate::discover::{parse_sha256_hex, GeneratedProvenance, PreparedRom, SessionError};
use crate::elf_boot::ElfBoot;
use fn64_abi::recompiled::{CatalogGenerationInstallV1, CatalogResolverInstallV1};
use fn64_cpu_runtime::{
    BackedPrecompiledGenerationCatalogV1, BankId, BlockExit, BlockProgram, BlockRun,
    CatalogBlockProgramV1, CodeBank, ExecutionKey, GeneratedBankRunner, GuestPc, InstructionBudget,
    PrecompiledGenerationCatalog, ProgramArtifactIdentity, Rdram, RecompContext,
};
use fn64_runtime::CacheModel;
use std::marker::PhantomData;

const IPL3_COPY_ROM_START: u32 = 0x1000;
const IPL3_COPY_VA_START: u32 = 0x8000_0400;
const IPL3_COPY_LEN: u32 = 0x10_0000;

/// A resident image bound to its normalized ROM by the field driver.
pub struct GeneratedProgram {
    pub timing_revision: fn64_runtime::TimingRevision,
    pub rom_digest: [u8; 32],
    pub code: CodeBank,
    pub runner: fn64_cpu_runtime::GeneratedBankFn,
    pub artifact: ProgramArtifactIdentity,
}

#[derive(Default)]
pub struct StartOptions {
    /// An AOT resident bank. `None` runs every block through the
    /// dynamic-mapped runtime.
    pub generated: Option<GeneratedProgram>,
    /// Optional provenance binding verified against the active session's
    /// soft-patch or mod-profile provenance before executing `generated`.
    pub expected_provenance: Option<GeneratedProvenance>,
    /// Execution-destination history plus spin telemetry, for wait-PC sampling.
    pub wait_pc_telemetry: bool,
    /// Diagnostic: CP0 Count at game entry, in Count ticks (46.875 MHz).
    /// `None` uses the IPL3 estimate, or 0 for unmeasured builds
    /// (docs/HARDWARE-AMBIGUITY.md#3-cp0-count-at-game-entry).
    pub diag_entry_count: Option<u32>,
    /// Diagnostic: report the IPL3 build's stage 2 in low RDRAM, the
    /// `osCicId` it stores and its SP DMEM/IMEM exit state
    /// (docs/HARDWARE-AMBIGUITY.md#14-low-rdram-left-by-ipl3).
    pub diag_ipl3_stage2: bool,
    /// Exact caches step every word, so they refuse compiled code and a
    /// HostKernel, which go past them.
    pub caches: CacheModel,
}

/// A cartridge installed in this thread's ABI owners, awaiting its host
/// backends and [`Self::start`]. Not `Send`: the owners are thread-local.
pub struct InstalledRom {
    rom: PreparedRom,
    _thread_bound: PhantomData<*const ()>,
}

/// Bounded observation for a session that runs indefinitely without exporting
/// release evidence.
pub fn configure_interactive_observation() {
    fn64_abi::set_rsp_rdp_observation_retention(
        fn64_abi::RspRdpObservationRetention::InteractiveConstantSpace,
    );
    fn64_abi::set_trace_enabled(false);
    fn64_abi::set_device_trace_enabled(false);
}

fn withheld_entry_runner(
    entry: ExecutionKey,
    _budget: InstructionBudget,
    _ctx: &mut RecompContext,
    _rdram: &mut Rdram<'_>,
) -> BlockRun {
    // The initial redirect is one-shot. On re-entry this bank still has
    // no compiled code, so let unified dispatch fetch the live instruction.
    BlockRun::new(
        BlockExit::Fault(fn64_cpu_runtime::CpuFault {
            at: entry,
            kind: fn64_cpu_runtime::CpuFaultKind::MissingAotEntry,
        }),
        0,
    )
}

impl PreparedRom {
    /// Install the cartridge, its television standard and its kernel
    /// authority in this thread's ABI owners.
    pub fn install(self) -> InstalledRom {
        if let KernelPlan::Guest { .. } = self.kernel {
            fn64_abi::configure_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
        }
        fn64_abi::configure_tv_type(self.tv_type);
        fn64_abi::load_rom(self.rom.clone());
        if let Some(vram) = self.running_thread_global {
            fn64_abi::set_guest_running_thread_global(vram);
        }
        InstalledRom {
            rom: self,
            _thread_bound: PhantomData,
        }
    }
}

impl InstalledRom {
    pub fn rom(&self) -> &PreparedRom {
        &self.rom
    }

    /// Bind the discovered guest address of the `osFlashInit` handle.
    pub fn bind_flash_handle(&self) {
        if let Some(vram) = self.rom.flash_handle_vram {
            fn64_abi::set_flash_handle_vram(vram);
        }
    }

    /// Import the bootstrap image and create thread 0 at the cartridge entry.
    /// The ABI owns guest RDRAM from here until its teardown.
    pub fn start(self, options: StartOptions) -> Result<(), SessionError> {
        let StartOptions {
            generated,
            expected_provenance,
            wait_pc_telemetry,
            diag_entry_count,
            diag_ipl3_stage2,
            caches,
        } = options;
        let entry_pc = self.rom.entry_pc();
        let entry_word = self.rom.entry_word();
        let PreparedRom {
            rom,
            sha256,
            bank,
            elf,
            cp0_handoff,
            tv_type,
            kernel,
            log_tag,
            patch_provenance,
            mod_profile_provenance,
            ..
        } = self.rom;
        let log = |line: std::fmt::Arguments<'_>| {
            if let Some(tag) = log_tag {
                eprintln!("[{tag}] {line}");
            }
        };
        if let Some(image) = &generated {
            if image.rom_digest != sha256 {
                return Err(SessionError::GeneratedProgramMismatch);
            }
            let active_provenance = if let Some(prov) = &mod_profile_provenance {
                prov.verify_for_rom(sha256)?;
                GeneratedProvenance::ModProfile {
                    source_sha256: prov.source_sha256(),
                    derived_sha256: prov.derived_sha256(),
                    receipt_sha256: prov.receipt_sha256(),
                    simulation_policy_sha256: prov.simulation_policy_sha256(),
                }
            } else if let Some(prov) = &patch_provenance {
                let source_sha256 = parse_sha256_hex(&prov.source_sha256).ok_or_else(|| {
                    SessionError::GeneratedProvenanceMismatch(
                        "invalid source digest in patch provenance".into(),
                    )
                })?;
                let patch_sha256 = parse_sha256_hex(&prov.patch_sha256).ok_or_else(|| {
                    SessionError::GeneratedProvenanceMismatch(
                        "invalid patch digest in patch provenance".into(),
                    )
                })?;
                let derived_sha256 = parse_sha256_hex(&prov.derived_sha256).ok_or_else(|| {
                    SessionError::GeneratedProvenanceMismatch(
                        "invalid derived digest in patch provenance".into(),
                    )
                })?;
                if derived_sha256 != sha256
                    || derived_sha256 == source_sha256
                    || image.rom_digest == source_sha256
                {
                    return Err(SessionError::GeneratedProvenanceMismatch(
                        "patch provenance does not match post-patch effective ROM digest".into(),
                    ));
                }
                GeneratedProvenance::SoftPatch {
                    source_sha256,
                    patch_sha256,
                    derived_sha256,
                }
            } else {
                GeneratedProvenance::BaseRom
            };
            if let Some(expected) = expected_provenance {
                if expected != active_provenance {
                    return Err(SessionError::GeneratedProvenanceMismatch(
                        "active session provenance differs from expected runner provenance".into(),
                    ));
                }
            }
            let engine = fn64_runtime::TimingRevision::PLAY;
            if image.timing_revision != engine {
                return Err(SessionError::GeneratedClockMismatch {
                    artifact: image.timing_revision,
                    engine,
                });
            }
        }
        if caches == CacheModel::Exact {
            if generated.is_some() {
                return Err(SessionError::ExactCachesNeedSteps("compiled code"));
            }
            if matches!(kernel, KernelPlan::Host { .. }) {
                return Err(SessionError::ExactCachesNeedSteps("a host kernel"));
            }
        }
        let sp = fn64_abi::install_ipl3_sp_exit(&rom);
        if diag_ipl3_stage2 {
            log(format_args!("diag_ipl3_stage2 sp_exit={sp}"));
        }
        let mut boot_context =
            derive_cic_boot_context(&rom, entry_pc, diag_entry_count, tv_type, cp0_handoff);
        if let Some(elf) = &elf {
            fn64_abi::install_sp_dmem(&elf.sp_dmem(tv_type));
            boot_context.gprs = [0; 32];
            boot_context.gprs[29] = ElfBoot::STACK;
        } else {
            let pi = fn64_abi::install_ipl3_pi_exit(&rom, entry_pc);
            if diag_ipl3_stage2 {
                log(format_args!("diag_ipl3_stage2 pi_exit={pi}"));
            }
        }

        let with_static_entry = generated.is_some();
        let (code, runner, artifact): (_, fn64_cpu_runtime::GeneratedBankFn, _) = match generated {
            Some(image) => (image.code, image.runner, image.artifact),
            None => (
                CodeBank::new(
                    BankId::new(0x0000_0000_0000_b007),
                    GuestPc::new(entry_pc),
                    vec![entry_word],
                )
                .expect("a one-word entry bank is well formed"),
                withheld_entry_runner,
                ProgramArtifactIdentity::new([0x11; 32]),
            ),
        };
        let entry_bank = code.id();
        let mut program = BlockProgram::new();
        program.set_execution_destination_history_enabled(wait_pc_telemetry);
        program
            .register(
                code,
                GeneratedBankRunner::new_with_artifact_identity(entry_bank, runner, artifact),
            )
            .expect("register entry bank");
        let canonical_entry = ExecutionKey::new(entry_bank, GuestPc::new(entry_pc));
        let catalog_program = CatalogBlockProgramV1::new(
            program,
            canonical_entry,
            InstructionBudget::new(4096).expect("nonzero budget"),
        )
        .expect("catalog program");
        let (bindings, host_kernel) = match kernel {
            KernelPlan::Guest { .. } => (Vec::new(), false),
            KernelPlan::Host { bindings } => (bindings, true),
        };
        let host_catalog = fn64_abi::recompiled::issue_abi_host_function_catalog_v1(bindings)
            .expect("issue host catalog");
        let resolver = CatalogResolverInstallV1::new_with_abi_host_catalog(
            catalog_program,
            host_catalog,
            ProgramArtifactIdentity::new([0x22; 32]),
        );
        let generations = BackedPrecompiledGenerationCatalogV1::new(
            PrecompiledGenerationCatalog::new(),
            Vec::new(),
        )
        .expect("empty precompiled generation catalog");
        let install =
            CatalogGenerationInstallV1::new(resolver, generations).expect("catalog install");
        let install = install.with_caches(caches);

        let at = |stage| move |source| SessionError::Bootstrap { stage, source };
        let mut bootstrap = install
            .begin_bootstrap_import_v1(&rom, crate::GUEST_RDRAM_LEN, tv_type)
            .map_err(at("begin bootstrap"))?;
        let stage2 = bootstrap.install_ipl3_stage2();
        if diag_ipl3_stage2 {
            match stage2 {
                Some(written) => log(format_args!(
                    "diag_ipl3_stage2 bytes={written} (re-applied boot globals; 6106 osCicId=6104 if applicable)"
                )),
                None => log(format_args!(
                    "diag_ipl3_stage2 bytes=None (unmeasured IPL3 build)"
                )),
            }
        }
        let bank_len = bank.rom_end - bank.rom_start;
        if let Some(elf) = elf {
            bootstrap.clear_ipl_globals();
            for segment in elf.segments {
                match &segment.decoded {
                    Some(block) => {
                        bootstrap.publish_lz4_rom_image(segment.rom_start, segment.va_start, block)
                    }
                    None => bootstrap.publish_resident_rom_image(
                        segment.rom_start,
                        segment.va_start,
                        segment.rom_end - segment.rom_start,
                    ),
                }
                .map_err(at("publish ELF segment"))?;
            }
        } else if (bank.va_start, bank.rom_start, bank_len)
            == (IPL3_COPY_VA_START, IPL3_COPY_ROM_START, IPL3_COPY_LEN)
        {
            bootstrap
                .publish_ipl3_cartridge_dma()
                .map_err(at("publish IPL3 1 MiB DMA"))?;
        } else {
            bootstrap
                .publish_resident_rom_image(bank.rom_start, bank.va_start, bank_len)
                .map_err(at("publish relocated boot-bank DMA"))?;
        }
        let validated = bootstrap.commit().map_err(at("commit bootstrap"))?;
        if let Some(count) = diag_entry_count {
            log(format_args!("diag_entry_count={count}"));
        }

        if with_static_entry {
            fn64_abi::recompiled::boot_thread0_validated_catalog_generation_program_with_dynamic_mapped_v1(
                validated,
                install,
                boot_context,
                0,
                fn64_runtime::BOOTSTRAP_THREAD_PRIORITY,
            )
        } else {
            fn64_abi::recompiled::boot_thread0_validated_catalog_generation_program_with_exact_static_key_withheld_v1(
                validated,
                install,
                canonical_entry,
                boot_context,
                0,
                fn64_runtime::BOOTSTRAP_THREAD_PRIORITY,
            )
        }
        .map_err(at("boot thread 0"))?;
        if host_kernel {
            fn64_discover_core::host_bindings::install_discover_dynamic_host_binding_recognizer();
        }
        fn64_abi::recompiled::set_block_host_boundary_history_enabled(false);
        fn64_abi::recompiled::set_executable_mutation_journal_evidence_enabled(false);
        fn64_abi::recompiled::set_spin_telemetry_enabled(wait_pc_telemetry);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discover::DiscoverOptions;
    use crate::synthetic_kernel::{synthetic_kernel, FIRST_STORE};

    #[test]
    fn withheld_entry_revisit_reports_missing_aot_without_retiring_instructions() {
        use fn64_cpu_runtime::{CpuFault, CpuFaultKind, HostFunctionCatalogV1};

        let entry = ExecutionKey::new(BankId::new(7), GuestPc::new(0x8000_1000));
        let mut program = BlockProgram::new();
        program
            .register(
                CodeBank::new(entry.bank, entry.pc, vec![0]).unwrap(),
                GeneratedBankRunner::new_with_artifact_identity(
                    entry.bank,
                    withheld_entry_runner,
                    ProgramArtifactIdentity::new([1; 32]),
                ),
            )
            .unwrap();
        let catalog =
            CatalogBlockProgramV1::new(program, entry, InstructionBudget::new(2).unwrap()).unwrap();
        let generations = BackedPrecompiledGenerationCatalogV1::new(
            PrecompiledGenerationCatalog::new(),
            Vec::new(),
        )
        .unwrap();
        let hosts = HostFunctionCatalogV1::new(Vec::new()).unwrap();
        let run = catalog
            .dispatch_exposing_exceptions_with_generations_at(
                entry,
                &hosts,
                &generations,
                &mut RecompContext::new(),
                &mut Rdram::new(&mut []),
            )
            .expect("static dispatch must return the missing entry fault");
        assert_eq!(run.instructions, 0);
        assert_eq!(run.blocks, 1);
        assert_eq!(
            run.exit,
            BlockExit::Fault(CpuFault {
                at: entry,
                kind: CpuFaultKind::MissingAotEntry,
            })
        );
    }

    #[test]
    fn a_runtime_image_executes_its_own_code_with_no_linked_title() {
        crate::on_session_thread(|| {
            let prepared = synthetic_kernel();
            assert_eq!(prepared.cart_id(), "NTSE");
            assert_eq!(prepared.tv_type(), fn64_runtime::TvType::Ntsc);
            assert_eq!(prepared.inferred_save_type(), None);
            assert!(!prepared.uses_host_kernel());
            let installed = prepared.install();
            configure_interactive_observation();
            installed.start(StartOptions::default()).expect("start");
            let stored = || {
                fn64_abi::with_registered_physical_rdram_read(|rdram| {
                    rdram.read_u32(fn64_runtime::RdramAddr::from_offset(FIRST_STORE.0 & 0xff_ffff))
                })
                .expect("the ABI owns guest RDRAM after start")
            };
            assert_eq!(stored(), 0);
            for _ in 0..8 {
                if stored() == 0 {
                    assert!(fn64_abi::run_one_step());
                }
            }
            assert_eq!(stored(), FIRST_STORE.1);
        });
    }

    #[test]
    fn a_generated_image_for_another_clock_is_refused_before_dispatch() {
        use fn64_runtime::TimingRevision;
        crate::on_session_thread(|| {
            let prepared = synthetic_kernel();
            let timing_revision = match TimingRevision::PLAY {
                TimingRevision::Block => TimingRevision::Issue,
                TimingRevision::Issue => TimingRevision::Block,
            };
            let generated = GeneratedProgram {
                timing_revision,
                rom_digest: prepared.sha256(),
                code: CodeBank::new(
                    BankId::new(1),
                    GuestPc::new(IPL3_COPY_VA_START),
                    vec![prepared.entry_word()],
                )
                .unwrap(),
                runner: withheld_entry_runner,
                artifact: ProgramArtifactIdentity::new([1; 32]),
            };
            let error = prepared
                .install()
                .start(StartOptions {
                    generated: Some(generated),
                    ..StartOptions::default()
                })
                .unwrap_err();
            assert!(matches!(error, SessionError::GeneratedClockMismatch { .. }));
            assert!(error.to_string().contains("clock"), "{error}");
        });
    }

    #[test]
    fn a_generated_image_for_another_rom_is_refused() {
        crate::on_session_thread(|| {
            let code =
                CodeBank::new(BankId::new(1), GuestPc::new(IPL3_COPY_VA_START), vec![0]).unwrap();
            let error = synthetic_kernel()
                .install()
                .start(StartOptions {
                    generated: Some(GeneratedProgram {
                        timing_revision: fn64_runtime::TimingRevision::PLAY,
                        rom_digest: [0; 32],
                        code,
                        runner: withheld_entry_runner,
                        artifact: ProgramArtifactIdentity::new([1; 32]),
                    }),
                    ..StartOptions::default()
                })
                .unwrap_err();
            assert!(matches!(error, SessionError::GeneratedProgramMismatch));
        });
    }

    #[test]
    fn exact_caches_refuse_compiled_code() {
        crate::on_session_thread(|| {
            let prepared = synthetic_kernel();
            let entry = GuestPc::new(IPL3_COPY_VA_START);
            let generated = GeneratedProgram {
                timing_revision: fn64_runtime::TimingRevision::PLAY,
                rom_digest: prepared.sha256(),
                code: CodeBank::new(BankId::new(1), entry, vec![prepared.entry_word()]).unwrap(),
                runner: withheld_entry_runner,
                artifact: ProgramArtifactIdentity::new([1; 32]),
            };
            let error = prepared
                .install()
                .start(StartOptions {
                    generated: Some(generated),
                    caches: CacheModel::Exact,
                    ..StartOptions::default()
                })
                .unwrap_err();
            assert!(matches!(error, SessionError::ExactCachesNeedSteps(_)), "{error}");
        });
    }

    #[test]
    fn images_discovery_cannot_prove_are_refused_not_guessed() {
        let discover = |raw: &[u8]| PreparedRom::discover(raw, DiscoverOptions::default()).err();
        assert!(matches!(discover(&[0; 8]), Some(SessionError::Rom(_))));
        assert!(matches!(discover(&[0; 0x2000]), Some(SessionError::Rom(_))));
        let mut unknown_ipl3 = vec![0; 0x10_1000];
        unknown_ipl3[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        assert!(matches!(
            discover(&unknown_ipl3),
            Some(SessionError::BootBankOpen(_))
        ));
    }

    #[test]
    fn soft_patched_session_executes_matching_generated_runner_and_rejects_stale_or_base() {
        crate::on_session_thread(|| {
            let base = synthetic_kernel();
            let base_bytes = base.rom.clone();
            let base_image = fn64_rom_intake::normalize_rom_bytes(base_bytes).unwrap();
            // IPS patch modifying the header title (offset 0x20) without touching boot code.
            let mut ips = Vec::from(&b"PATCH"[..]);
            ips.extend_from_slice(&[0x00, 0x00, 0x20, 0x00, 0x07]);
            ips.extend_from_slice(b"PATCHED");
            ips.extend_from_slice(b"EOF");
            let patched =
                fn64_rom_intake::apply_soft_patch_to_image(&base_image, &ips).unwrap();
            assert!(patched.provenance.is_identity_changed());
            let derived_sha_hex = patched.provenance.derived_sha256.clone();

            let make_prepared = || {
                PreparedRom::from_boot_bank_for_test(
                    patched.image.bytes.clone(),
                    base.bank.rom_start,
                    base.bank.rom_end,
                    base.bank.va_start,
                    DiscoverOptions::default(),
                )
                .with_patch_provenance(patched.provenance.clone())
            };

            let prepared = make_prepared();
            assert!(prepared.is_soft_patched());
            assert_eq!(prepared.sha256_hex(), derived_sha_hex);
            assert_ne!(prepared.sha256(), base.sha256());
            let expected_prov = prepared
                .generated_provenance()
                .expect("valid soft-patch provenance");

            // 1. Unpatched base ROM generated runner is refused (cache isolation).
            let base_runner = GeneratedProgram {
                timing_revision: fn64_runtime::TimingRevision::PLAY,
                rom_digest: base.sha256(),
                code: CodeBank::new(
                    BankId::new(1),
                    GuestPc::new(IPL3_COPY_VA_START),
                    vec![base.entry_word()],
                )
                .unwrap(),
                runner: withheld_entry_runner,
                artifact: ProgramArtifactIdentity::new([1; 32]),
            };
            let err = prepared
                .install()
                .start(StartOptions {
                    generated: Some(base_runner),
                    ..StartOptions::default()
                })
                .unwrap_err();
            assert!(matches!(err, SessionError::GeneratedProgramMismatch), "{err:?}");

            // 2. Mismatched expected provenance (e.g. BaseRom or different patch hash) is refused.
            let _ = fn64_abi::teardown_and_reset_session();
            let prepared = make_prepared();
            let matching_runner = GeneratedProgram {
                timing_revision: fn64_runtime::TimingRevision::PLAY,
                rom_digest: prepared.sha256(),
                code: CodeBank::new(
                    BankId::new(1),
                    GuestPc::new(IPL3_COPY_VA_START),
                    vec![prepared.entry_word()],
                )
                .unwrap(),
                runner: withheld_entry_runner,
                artifact: ProgramArtifactIdentity::new([2; 32]),
            };
            let err = prepared
                .install()
                .start(StartOptions {
                    generated: Some(matching_runner),
                    expected_provenance: Some(GeneratedProvenance::BaseRom),
                    ..StartOptions::default()
                })
                .unwrap_err();
            assert!(
                matches!(err, SessionError::GeneratedProvenanceMismatch(_)),
                "{err:?}"
            );

            // 3. Matching post-patch effective ROM digest + soft-patch provenance boots native AOT!
            let _ = fn64_abi::teardown_and_reset_session();
            let prepared = make_prepared();
            let derived_runner = GeneratedProgram {
                timing_revision: fn64_runtime::TimingRevision::PLAY,
                rom_digest: prepared.sha256(),
                code: CodeBank::new(
                    BankId::new(1),
                    GuestPc::new(IPL3_COPY_VA_START),
                    vec![prepared.entry_word()],
                )
                .unwrap(),
                runner: withheld_entry_runner,
                artifact: ProgramArtifactIdentity::new([2; 32]),
            };
            let installed = prepared.install();
            configure_interactive_observation();
            installed
                .start(StartOptions {
                    generated: Some(derived_runner),
                    expected_provenance: Some(expected_prov),
                    ..StartOptions::default()
                })
                .expect("soft-patched native start");
            let stored = || {
                fn64_abi::with_registered_physical_rdram_read(|rdram| {
                    rdram.read_u32(fn64_runtime::RdramAddr::from_offset(FIRST_STORE.0 & 0xff_ffff))
                })
                .expect("ABI owns guest RDRAM")
            };
            for _ in 0..8 {
                if stored() == 0 {
                    assert!(fn64_abi::run_one_step());
                }
            }
            assert_eq!(stored(), FIRST_STORE.1);
        });
    }

    #[test]
    fn discover_patched_rejects_bad_and_noop_patches_loudly() {
        let mut rom = vec![0u8; 4096];
        rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        let err = PreparedRom::discover_patched(&rom, b"NOTAPATCH", DiscoverOptions::default())
            .err()
            .expect("invalid patch must fail");
        assert!(matches!(
            err,
            SessionError::Patch(fn64_rom_intake::PatchError::UnsupportedFormat { .. })
        ));

        let noop_err = PreparedRom::discover_patched(&rom, b"PATCHEOF", DiscoverOptions::default())
            .err()
            .expect("no-op patch must fail");
        assert!(matches!(
            noop_err,
            SessionError::Patch(fn64_rom_intake::PatchError::NoOpPatch {
                format: fn64_rom_intake::PatchFormat::Ips,
                ..
            })
        ));

        // Legacy single-patch discovery refuses VCDIFF even with valid magic.
        let vcdiff_err = PreparedRom::discover_patched(
            &rom,
            &[0xD6, 0xC3, 0xC4, 0x00, 0x00, 0x00, 0x07, 0x01, 0x00, 0x01, 0x01, 0x00, b'A', 0x02],
            DiscoverOptions::default(),
        )
        .err()
        .expect("VCDIFF must require mod profile");
        assert!(matches!(
            vcdiff_err,
            SessionError::Patch(fn64_rom_intake::PatchError::VcdiffRequiresProfile)
        ));
    }

    #[test]
    fn mod_profile_provenance_validates_chain_verifies_receipt_and_allows_matching_native_code() {
        use crate::discover::ModProfileProvenance;

        // Empty stack with source != derived fails without panicking.
        assert!(matches!(
            ModProfileProvenance::try_new([1; 32], [2; 32], [3; 32], [4; 32], Vec::new()),
            Err(SessionError::InvalidProfileProvenance(_))
        ));

        // Broken adjacency fails without panicking.
        let bad_step = fn64_rom_intake::PatchStackStepReceipt {
            step_index: 0,
            format: fn64_rom_intake::PatchFormat::Ips,
            input_sha256: [9; 32],
            input_len: 4096,
            patch_sha256: [8; 32],
            patch_len: 16,
            output_sha256: [2; 32],
            output_len: 4096,
            source_verified_by_patch: false,
        };
        assert!(matches!(
            ModProfileProvenance::try_new([1; 32], [2; 32], [3; 32], [4; 32], vec![bad_step]),
            Err(SessionError::InvalidProfileProvenance(_))
        ));

        // 1. Settings-only profile (source == derived, 0 patch steps) verifies
        //    both ROM digest and mod-profile provenance before running native code.
        crate::on_session_thread(|| {
            let make_profiled = |receipt: [u8; 32], sim_policy: [u8; 32]| {
                let base = synthetic_kernel();
                let digest = base.sha256();
                let prov =
                    ModProfileProvenance::try_new(digest, digest, receipt, sim_policy, Vec::new())
                        .expect("settings-only provenance");
                base.try_with_mod_profile_provenance(prov)
                    .expect("attach profile provenance")
            };

            let prepared = make_profiled([0xAA; 32], [0xBB; 32]);
            assert!(prepared.is_mod_profiled());
            assert!(!prepared.is_soft_patched());
            let expected_ok = prepared
                .generated_provenance()
                .expect("mod-profile provenance");
            let stale_receipt = GeneratedProvenance::ModProfile {
                source_sha256: prepared.sha256(),
                derived_sha256: prepared.sha256(),
                receipt_sha256: [0xCC; 32],
                simulation_policy_sha256: [0xBB; 32],
            };
            let generated = GeneratedProgram {
                timing_revision: fn64_runtime::TimingRevision::PLAY,
                rom_digest: prepared.sha256(),
                code: CodeBank::new(
                    BankId::new(1),
                    GuestPc::new(IPL3_COPY_VA_START),
                    vec![prepared.entry_word()],
                )
                .unwrap(),
                runner: withheld_entry_runner,
                artifact: ProgramArtifactIdentity::new([1; 32]),
            };
            // Stale receipt is refused loudly.
            let err = prepared
                .install()
                .start(StartOptions {
                    generated: Some(generated),
                    expected_provenance: Some(stale_receipt),
                    ..StartOptions::default()
                })
                .unwrap_err();
            assert!(
                matches!(err, SessionError::GeneratedProvenanceMismatch(_)),
                "{err:?}"
            );

            // Matching receipt + effective digest boots native AOT cleanly.
            let _ = fn64_abi::teardown_and_reset_session();
            let prepared = make_profiled([0xAA; 32], [0xBB; 32]);
            let generated = GeneratedProgram {
                timing_revision: fn64_runtime::TimingRevision::PLAY,
                rom_digest: prepared.sha256(),
                code: CodeBank::new(
                    BankId::new(1),
                    GuestPc::new(IPL3_COPY_VA_START),
                    vec![prepared.entry_word()],
                )
                .unwrap(),
                runner: withheld_entry_runner,
                artifact: ProgramArtifactIdentity::new([1; 32]),
            };
            let installed = prepared.install();
            configure_interactive_observation();
            installed
                .start(StartOptions {
                    generated: Some(generated),
                    expected_provenance: Some(expected_ok),
                    ..StartOptions::default()
                })
                .expect("profiled native start");
            let stored = || {
                fn64_abi::with_registered_physical_rdram_read(|rdram| {
                    rdram.read_u32(fn64_runtime::RdramAddr::from_offset(FIRST_STORE.0 & 0xff_ffff))
                })
                .expect("ABI owns guest RDRAM")
            };
            for _ in 0..8 {
                if stored() == 0 {
                    assert!(fn64_abi::run_one_step());
                }
            }
            assert_eq!(stored(), FIRST_STORE.1);
        });
    }

    #[test]
    fn mod_profile_vcdiff_stack_rejects_base_runner_and_executes_derived_native_code() {
        use crate::discover::ModProfileProvenance;

        // Patched VCDIFF mod-profile stack rejects base ROM runner (`B`) and
        // executes native runner bound to post-patch effective digest (`D`).
        crate::on_session_thread(|| {
            let base = synthetic_kernel();
            let source_sha = base.sha256();
            let mut derived_bytes = base.rom.clone();
            derived_bytes[0x20..0x27].copy_from_slice(b"VCDMOD!");
            use sha2::Digest as _;
            let derived_sha: [u8; 32] = sha2::Sha256::digest(&derived_bytes).into();
            assert_ne!(source_sha, derived_sha);

            let step = fn64_rom_intake::PatchStackStepReceipt {
                step_index: 0,
                format: fn64_rom_intake::PatchFormat::Vcdiff,
                input_sha256: source_sha,
                input_len: base.rom.len(),
                patch_sha256: [0x55; 32],
                patch_len: 64,
                output_sha256: derived_sha,
                output_len: derived_bytes.len(),
                source_verified_by_patch: false,
            };
            let make_vcdiff_prepared = || {
                let prov = ModProfileProvenance::try_new(
                    source_sha,
                    derived_sha,
                    [0xD1; 32],
                    [0xE1; 32],
                    vec![step.clone()],
                )
                .expect("valid vcdiff stack provenance");
                PreparedRom::from_boot_bank_for_test(
                    derived_bytes.clone(),
                    base.bank.rom_start,
                    base.bank.rom_end,
                    base.bank.va_start,
                    DiscoverOptions::default(),
                )
                .try_with_mod_profile_provenance(prov)
                .expect("attach vcdiff provenance")
            };

            // Base ROM runner (`source_sha`) is rejected with GeneratedProgramMismatch.
            let prepared = make_vcdiff_prepared();
            let base_runner = GeneratedProgram {
                timing_revision: fn64_runtime::TimingRevision::PLAY,
                rom_digest: source_sha,
                code: CodeBank::new(
                    BankId::new(1),
                    GuestPc::new(IPL3_COPY_VA_START),
                    vec![base.entry_word()],
                )
                .unwrap(),
                runner: withheld_entry_runner,
                artifact: ProgramArtifactIdentity::new([3; 32]),
            };
            let err = prepared
                .install()
                .start(StartOptions {
                    generated: Some(base_runner),
                    ..StartOptions::default()
                })
                .unwrap_err();
            assert!(matches!(err, SessionError::GeneratedProgramMismatch), "{err:?}");

            // Derived effective ROM runner (`derived_sha`) + matching provenance succeeds.
            let _ = fn64_abi::teardown_and_reset_session();
            let prepared = make_vcdiff_prepared();
            let expected_prov = prepared.generated_provenance().expect("provenance");
            let derived_runner = GeneratedProgram {
                timing_revision: fn64_runtime::TimingRevision::PLAY,
                rom_digest: derived_sha,
                code: CodeBank::new(
                    BankId::new(1),
                    GuestPc::new(IPL3_COPY_VA_START),
                    vec![prepared.entry_word()],
                )
                .unwrap(),
                runner: withheld_entry_runner,
                artifact: ProgramArtifactIdentity::new([4; 32]),
            };
            let installed = prepared.install();
            configure_interactive_observation();
            installed
                .start(StartOptions {
                    generated: Some(derived_runner),
                    expected_provenance: Some(expected_prov),
                    ..StartOptions::default()
                })
                .expect("vcdiff mod-profile native start");
            let stored = || {
                fn64_abi::with_registered_physical_rdram_read(|rdram| {
                    rdram.read_u32(fn64_runtime::RdramAddr::from_offset(FIRST_STORE.0 & 0xff_ffff))
                })
                .expect("ABI owns guest RDRAM")
            };
            for _ in 0..8 {
                if stored() == 0 {
                    assert!(fn64_abi::run_one_step());
                }
            }
            assert_eq!(stored(), FIRST_STORE.1);
        });
    }

    #[test]
    fn memory_rules_refuse_dynamically_executed_instruction_addresses_outside_entry_word() {
        use fn64_abi::memory_rules::{
            clear_rule_group, install_rule_group, parse_gameshark_rules,
            try_execute_on_vi_boundary, MemoryRuleError,
        };
        use fn64_render::RenderBackend as _;

        // Case 1: dynamic code executes first, then installing a rule targeting
        // a dynamically executed instruction word outside the 1-word static
        // entry bank (`0x8000_0400..0x8000_0404`) must fail loudly.
        crate::on_session_thread(|| {
            let prepared = synthetic_kernel();
            let installed = prepared.install();
            let mut backend = fn64_render_reference::ReferenceBackend::new();
            backend
                .create(&fn64_render::RenderConfig::ntsc(320, 240))
                .expect("create ReferenceBackend");
            fn64_abi::set_render_backend(Box::new(backend), crate::GUEST_RDRAM_LEN);
            installed.start(StartOptions::default()).expect("start dynamic");

            // Step until the synthetic kernel executes past the entry word and
            // performs its first store (`FIRST_STORE`).
            for _ in 0..32 {
                assert!(fn64_abi::run_one_step());
                let stored = fn64_abi::with_registered_physical_rdram_read(|rdram| {
                    rdram.read_u32(fn64_runtime::RdramAddr::from_offset(
                        FIRST_STORE.0 & 0x1FFF_FFFF,
                    ))
                })
                .expect("live RDRAM");
                if stored == FIRST_STORE.1 {
                    break;
                }
            }

            // `0x8000_0408` is outside the 1-word static entry bank (`0x8000_0400`),
            // so only dynamic executed-word tracking catches it.
            let hits_dynamic_code =
                parse_gameshark_rules("dyn-code", "DynCode", "81000408 0000").unwrap();
            let err = install_rule_group(hits_dynamic_code).unwrap_err();
            assert!(
                matches!(
                    err,
                    MemoryRuleError::ExecutableAddressNotAllowed {
                        physical_start: 0x0000_0408,
                        physical_end: 0x0000_040A,
                        ..
                    }
                ),
                "expected ExecutableAddressNotAllowed for dynamically executed word, got {err:?}"
            );

            // An unexecuted data word (`0x8030_0010`) is still accepted.
            let data_rule = parse_gameshark_rules("data-ok", "DataOk", "81300010 1234").unwrap();
            assert!(install_rule_group(data_rule).is_ok());
            clear_rule_group();
        });

        // Case 2: rule is installed BEFORE execution targeting `0x8000_040C`
        // (not yet executed), then dynamic code executes `0x8000_040C`; a
        // subsequent VI-boundary execution must refuse loudly without writing.
        crate::on_session_thread(|| {
            let prepared = synthetic_kernel();
            let installed = prepared.install();
            let mut backend = fn64_render_reference::ReferenceBackend::new();
            backend
                .create(&fn64_render::RenderConfig::ntsc(320, 240))
                .expect("create ReferenceBackend");
            fn64_abi::set_render_backend(Box::new(backend), crate::GUEST_RDRAM_LEN);
            installed.start(StartOptions::default()).expect("start dynamic");

            let before_word = fn64_abi::with_registered_physical_rdram_read(|rdram| {
                rdram.read_u32(fn64_runtime::RdramAddr::from_offset(0x0000_040C))
            })
            .expect("live RDRAM");
            let pre_rule = parse_gameshark_rules("pre-dyn", "PreDyn", "8100040C FFFF").unwrap();
            install_rule_group(pre_rule).expect("not yet executed at boot");

            // Step once dynamically (without crossing a VI boundary) so
            // `0x8000_040C` retires dynamically.
            assert!(fn64_abi::run_one_step());

            let runtime_err =
                try_execute_on_vi_boundary(fn64_runtime::EmulatedInstant::new(100)).unwrap_err();
            assert!(
                matches!(
                    runtime_err,
                    MemoryRuleError::ExecutableAddressNotAllowed {
                        physical_start: 0x0000_040C,
                        physical_end: 0x0000_040E,
                        ..
                    }
                ),
                "expected runtime ExecutableAddressNotAllowed, got {runtime_err:?}"
            );
            let after_word = fn64_abi::with_registered_physical_rdram_read(|rdram| {
                rdram.read_u32(fn64_runtime::RdramAddr::from_offset(0x0000_040C))
            })
            .expect("live RDRAM");
            assert_eq!(
                after_word, before_word,
                "refused write must leave dynamically executed instruction untouched"
            );
            clear_rule_group();
        });
    }
}
