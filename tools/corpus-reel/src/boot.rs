//! Cold boot with an optional generated resident bank, shared by the
//! corpus reel, the Stage D probe and the K10 probe (`tools/k10-probe`, which
//! includes this file). Capture tools pass their own audio backend so output
//! is silent on the host and independent of the audio device.

use fn64_abi::recompiled::{
    AbiHostShimBindingV1 as Binding, AbiHostShimV1 as Shim, CatalogGenerationInstallV1,
    CatalogResolverInstallV1,
};
use fn64_cpu_runtime::{
    BackedPrecompiledGenerationCatalogV1, BankId, BlockExit, BlockProgram, BlockRun,
    BootCicIdentity, BootContext, BootCop0Context, BootRegion, BootTvStandard,
    CatalogBlockProgramV1, CodeBank, ExecutionKey, GeneratedBankRunner, GuestPc,
    InstructionBudget, PrecompiledGenerationCatalog, ProgramArtifactIdentity, Rdram, RecompContext,
    Sha256Digest, BOOT_CONTEXT_SCHEMA_V1,
};
use fn64_discover_core::banks::BOOT_BANK;
use fn64_discover_core::facts::{Fact, FactDb};
use fn64_discover_core::host_bindings::{
    choose_kernel_authority, discover_flash_host_bindings, discover_guest_thread_globals,
    discover_pi_start_dma_host_binding, discover_programmed_io_host_bindings,
    discover_stop_thread_host_binding, extract_flash_handle_vram, guest_only_kernel_routines,
    probe_wm_block_runtime_host_bindings, stop_timer_beside_host_set_timer, GuestKernelReason,
    HostBindingProbeOutcome, HostBindingSymbol, KernelAuthorityChoice, StopTimerBesideHostSetTimer,
};
use fn64_render::RenderBackend as _;
use fn64_runtime::TvType;
use sha2::{Digest, Sha256};
use std::path::Path;

pub struct BootInfo {
    /// Nominal field rate for the reel. Stage D uses fixed 60-field buckets.
    #[allow(dead_code)]
    pub tv_type: TvType,
    pub cart_id: String,
    pub rom_sha256_hex: String,
    pub save_type: String,
    /// The boot kept host shims for the libultra thread/message calls
    /// (`BootOptions::host_kernel` and a whole discovered core).
    /// Read by `tools/k10-probe --only-guest-kernel`; the capture tools ignore it.
    #[allow(dead_code)]
    pub host_kernel: bool,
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

fn map_symbol(symbol: HostBindingSymbol) -> Option<Shim> {
    Some(match symbol {
        HostBindingSymbol::OsCreateMesgQueue => Shim::OsCreateMesgQueue,
        HostBindingSymbol::OsCreateThread => Shim::OsCreateThread,
        HostBindingSymbol::OsEPiStartDma => Shim::OsEPiStartDma,
        HostBindingSymbol::OsPiStartDma => Shim::OsPiStartDma,
        HostBindingSymbol::OsGetThreadPri => Shim::OsGetThreadPri,
        HostBindingSymbol::OsRecvMesg => Shim::OsRecvMesg,
        HostBindingSymbol::OsSendMesg => Shim::OsSendMesg,
        HostBindingSymbol::OsSetEventMesg => Shim::OsSetEventMesg,
        HostBindingSymbol::OsSiDeviceBusy => Shim::OsSiDeviceBusy,
        HostBindingSymbol::OsSetThreadPri => Shim::OsSetThreadPri,
        HostBindingSymbol::OsSetTimer => Shim::OsSetTimer,
        HostBindingSymbol::OsSpTaskLoad => Shim::OsSpTaskLoad,
        HostBindingSymbol::OsSpTaskStartGo => Shim::OsSpTaskStartGo,
        HostBindingSymbol::OsSpTaskYield => Shim::OsSpTaskYield,
        HostBindingSymbol::OsSpTaskYielded => Shim::OsSpTaskYielded,
        HostBindingSymbol::OsStartThread => Shim::OsStartThread,
        HostBindingSymbol::OsStopThread => Shim::OsStopThread,
        HostBindingSymbol::OsEPiWriteIo => Shim::OsEPiWriteIo,
        HostBindingSymbol::OsEPiReadIo => Shim::OsEPiReadIo,
        HostBindingSymbol::OsFlashInit => Shim::OsFlashInit,
        HostBindingSymbol::OsFlashSectorErase => Shim::OsFlashSectorErase,
        HostBindingSymbol::OsFlashReadArray => Shim::OsFlashReadArray,
        HostBindingSymbol::OsFlashReadId => Shim::OsFlashReadId,
        HostBindingSymbol::OsFlashReadStatus => Shim::OsFlashReadStatus,
        HostBindingSymbol::OsFlashClearStatus => Shim::OsFlashClearStatus,
        HostBindingSymbol::OsFlashAllErase => Shim::OsFlashAllErase,
        HostBindingSymbol::OsFlashWriteBuffer => Shim::OsFlashWriteBuffer,
        HostBindingSymbol::OsFlashWriteArray => Shim::OsFlashWriteArray,
        HostBindingSymbol::OsStopTimer => Shim::OsStopTimer,
        HostBindingSymbol::OsDriveRomInit => return None,
    })
}

#[path = "boot_clock.rs"]
mod boot_clock;

fn derive_cic_boot_context(
    rom: &[u8],
    entry_pc: u32,
    entry_count: Option<u32>,
) -> (BootContext, TvType) {
    let rom_sha256: [u8; 32] = Sha256::digest(rom).into();
    let ipl3_sha256: [u8; 32] = Sha256::digest(&rom[fn64_runtime::IPL3_ROM_START..fn64_runtime::IPL3_ROM_END]).into();
    let build = fn64_runtime::Ipl3Build::identify(rom);
    let cic_seed: u64 = match build {
        fn64_runtime::Ipl3Build::Cic6103Or7103 => 0x78,
        fn64_runtime::Ipl3Build::Cic6105Or7105 => 0x91,
        fn64_runtime::Ipl3Build::Cic6106Or7106 => 0x85,
        fn64_runtime::Ipl3Build::Cic6101
        | fn64_runtime::Ipl3Build::Cic6102Or7101
        | fn64_runtime::Ipl3Build::Cic7102
        | fn64_runtime::Ipl3Build::Unrecognized => 0x3f,
    };
    let destination_code = rom[0x3e];
    let tv_type = match TvType::from_destination_code(destination_code) {
        Ok(Some(tv_type)) => tv_type,
        Ok(None) => TvType::Ntsc,
        Err(error) => {
            eprintln!("warning: {error}. Using the corpus NTSC console");
            TvType::Ntsc
        }
    };
    let mut gprs = [0u64; 32];
    gprs[20] = tv_type as u64;
    gprs[22] = cic_seed;
    gprs[29] = 0xffff_ffff_a400_1ff0;
    let mut cp0 = [0u64; 32];
    cp0[1] = 31;
    cp0[12] = 0x3400_0000;
    cp0[15] = 0x0000_0b10;
    cp0[16] = 0x7006_e463;
    cp0[9] = u64::from(boot_clock::entry_count(
        build, rom[..4].try_into().expect("normalized ROM header"), entry_count,
    ));
    let context = BootContext {
        schema: BOOT_CONTEXT_SCHEMA_V1.to_string(),
        producer: "cic-architectural-derived (non-black-box)".to_string(),
        normalized_rom_sha256: Sha256Digest::from_bytes(rom_sha256),
        cic: BootCicIdentity {
            ipl3_sha256: Sha256Digest::from_bytes(ipl3_sha256),
        },
        region: BootRegion {
            destination_code,
            tv_standard: match tv_type {
                TvType::Pal => BootTvStandard::Pal,
                TvType::Ntsc => BootTvStandard::Ntsc,
                TvType::Mpal => BootTvStandard::Mpal,
            },
        },
        entry_pc,
        gprs,
        hi: 0,
        lo: 0,
        cp0: BootCop0Context { registers: cp0 },
    };
    (context, tv_type)
}

/// Opens the cartridge save store for the boot's device type and normalized ROM SHA-256 (hex).
pub type SaveOpener = Box<dyn FnOnce(fn64_runtime::SaveType, &str) -> Box<dyn fn64_runtime::SaveStorage>>;

pub struct BootOptions {
    /// `None` keeps the flash-binding inference (FlashRam when osFlash* is
    /// bound, else SramBanked).
    pub save_type: Option<fn64_runtime::SaveType>,
    /// `None` installs no audio backend; AI DMA still runs.
    pub audio: Option<Box<dyn fn64_audio::AudioBackend>>,
    /// Prefix of this module's stderr lines, e.g. `corpus-reel`.
    pub log_tag: &'static str,
    /// Execution-destination history plus spin telemetry, for wait-PC sampling.
    pub wait_pc_telemetry: bool,
    /// Diagnostic: the HostKernel arm. Boots default to GuestKernel and drop
    /// every boot binding and the dynamic recognizer (#768 A/B against #767);
    /// this keeps the host shims when discovery binds a whole kernel core.
    pub host_kernel: bool,
    /// `None` keeps the cartridge save in memory, gone when the process exits.
    pub save_storage: Option<SaveOpener>,
    /// Diagnostic: CP0 Count at game entry, in Count ticks (46.875 MHz).
    /// `None` keeps 0 (docs/HARDWARE-AMBIGUITY.md#3-cp0-count-at-game-entry).
    pub diag_entry_count: Option<u32>,
    /// Diagnostic: report the IPL3 build's stage 2 in low RDRAM, the
    /// `osCicId` it stores and its SP DMEM/IMEM exit state
    /// (docs/HARDWARE-AMBIGUITY.md#14-low-rdram-left-by-ipl3).
    pub diag_ipl3_stage2: bool,
}

pub fn boot(
    rom_path: &Path,
    save_type: Option<fn64_runtime::SaveType>,
    audio: Box<dyn fn64_audio::AudioBackend>,
) -> BootInfo {
    boot_with(
        rom_path,
        BootOptions {
            save_type,
            audio: Some(audio),
            log_tag: "corpus-reel",
            wait_pc_telemetry: false,
            host_kernel: false,
            save_storage: None,
            diag_entry_count: None,
            diag_ipl3_stage2: false,
        },
    )
}

pub fn boot_with(rom_path: &Path, options: BootOptions) -> BootInfo {
    boot_with_program(rom_path, options, None)
}

/// A resident image bound to its normalized ROM by the field driver.
pub struct GeneratedProgram {
    pub rom_digest: [u8; 32],
    pub code: CodeBank,
    pub runner: fn64_cpu_runtime::GeneratedBankFn,
    pub artifact: ProgramArtifactIdentity,
}

pub fn boot_with_program(
    rom_path: &Path,
    options: BootOptions,
    generated: Option<GeneratedProgram>,
) -> BootInfo {
    let BootOptions {
        save_type,
        audio,
        log_tag,
        wait_pc_telemetry,
        host_kernel,
        save_storage,
        diag_entry_count,
        diag_ipl3_stage2,
    } = options;
    let raw_bytes = std::fs::read(rom_path).expect("read rom");
    let rom = fn64_discover_core::rom::normalize(&raw_bytes).expect("normalize rom");
    let normalized_digest: [u8; 32] = Sha256::digest(&rom.bytes).into();
    if let Some(image) = &generated {
        assert!(
            image.rom_digest == normalized_digest,
            "generated runner belongs to another ROM"
        );
    }
    let cart_id = String::from_utf8_lossy(&rom.bytes[0x3b..0x3f]).into_owned();

    let mut db = FactDb::new();
    if let fn64_discover_core::banks::BootBankDiscovery::Open { reason } =
        fn64_discover_core::banks::discover_boot_bank(&rom, &mut db)
    {
        panic!("boot bank open: {reason:?}");
    }
    let (boot_rom_start, boot_rom_end, boot_va_start) = db
        .proven_rom_mappings()
        .iter()
        .find_map(|fact| match fact {
            Fact::RomMapping {
                bank,
                rom_start,
                rom_end,
                va_start,
                ..
            } if bank == BOOT_BANK => Some((*rom_start as usize, *rom_end as usize, *va_start)),
            _ => None,
        })
        .expect("boot bank published");
    let entry_pc = boot_va_start;


    let boot_words: Vec<u32> = rom.bytes[boot_rom_start..boot_rom_end]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_be_bytes(*w))
        .collect();

    let probed = probe_wm_block_runtime_host_bindings(&boot_words, boot_va_start);
    let mut bindings: Vec<Binding> = Vec::new();
    for (sym, outcome) in &probed {
        if let HostBindingProbeOutcome::Resolved { vram } = outcome {
            if let Some(shim) = map_symbol(*sym) {
                bindings.push(Binding {
                    target_pc: *vram,
                    shim,
                });
            }
        }
    }
    if let Ok(Some(stop)) = discover_stop_thread_host_binding(&boot_words, boot_va_start) {
        bindings.push(Binding {
            target_pc: stop.vram,
            shim: Shim::OsStopThread,
        });
    }
    // Without a host `osSetTimer` the guest's own timer pair stays consistent.
    let mut timer_family_fallback = None;
    if bindings.iter().any(|b| b.shim == Shim::OsSetTimer) {
        match stop_timer_beside_host_set_timer(&boot_words, boot_va_start) {
            StopTimerBesideHostSetTimer::Bind(stop) => bindings.push(Binding {
                target_pc: stop.vram,
                shim: Shim::OsStopTimer,
            }),
            StopTimerBesideHostSetTimer::Absent => {}
            StopTimerBesideHostSetTimer::GuestKernel(error) => timer_family_fallback = Some(error),
        }
    }
    if let Ok(Some(pi)) = discover_pi_start_dma_host_binding(&boot_words, boot_va_start) {
        bindings.push(Binding {
            target_pc: pi.vram,
            shim: Shim::OsPiStartDma,
        });
    }
    let pio = discover_programmed_io_host_bindings(&boot_words, boot_va_start);
    for b in &pio {
        if let Some(shim) = map_symbol(b.symbol) {
            bindings.push(Binding {
                target_pc: b.vram,
                shim,
            });
        }
    }
    let flash = discover_flash_host_bindings(&boot_words, boot_va_start, &pio);
    let mut flash_handle_vram: Option<u32> = None;
    for b in &flash {
        if let Some(shim) = map_symbol(b.symbol) {
            bindings.push(Binding {
                target_pc: b.vram,
                shim,
            });
            if b.symbol == HostBindingSymbol::OsFlashInit {
                flash_handle_vram = extract_flash_handle_vram(&boot_words, boot_va_start, b.vram);
            }
        }
    }
    let profile = fn64_abi::BootDeviceProfile::neutral_v1(flash.is_empty());
    let save_type = save_type.unwrap_or(profile.save_type());

    let running_thread_global = match discover_guest_thread_globals(&boot_words, boot_va_start) {
        Ok(g) => {
            eprintln!("[{log_tag}] running_thread_global=ok");
            Some(g.running_thread_vram)
        }
        Err(e) => {
            eprintln!("[{log_tag}] running_thread_global=err({e:?})");
            None
        }
    };

    eprintln!(
        "[{log_tag}] guest_only_kernel_routines={:?}",
        guest_only_kernel_routines(&boot_words)
    );
    let authority = if !host_kernel {
        None
    } else {
        Some(choose_kernel_authority(
            probed.iter().filter_map(|(symbol, outcome)| {
                matches!(outcome, HostBindingProbeOutcome::Resolved { .. }).then_some(*symbol)
            }),
            timer_family_fallback,
        ))
    };
    let guest_kernel_reason = match authority {
        Some(KernelAuthorityChoice::HostKernel) => None,
        None => Some("default".to_owned()),
        Some(KernelAuthorityChoice::GuestKernel(GuestKernelReason::NoKernelBindings)) => {
            Some("0 kernel bindings".to_owned())
        }
        Some(KernelAuthorityChoice::GuestKernel(GuestKernelReason::PartialKernel {
            unbound,
            ..
        })) => Some(format!("partial kernel: {unbound:?} unbound")),
        Some(KernelAuthorityChoice::GuestKernel(GuestKernelReason::AmbiguousStopTimer(error))) => {
            Some(format!(
                "timer family fallback: osStopTimer {error:?} beside a host osSetTimer"
            ))
        }
    };
    let has_host_kernel = guest_kernel_reason.is_none();
    if let Some(reason) = guest_kernel_reason {
        let dropped = bindings.len();
        bindings.clear();
        fn64_abi::configure_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
        eprintln!("[{log_tag}] kernel_authority=GuestKernel ({reason}; dropped {dropped})");
    } else {
        eprintln!("[{log_tag}] kernel_authority=HostKernel ({} host bindings)", bindings.len());
    }
    let (boot_context, tv_type) = derive_cic_boot_context(&rom.bytes, entry_pc, diag_entry_count);
    eprintln!("[{log_tag}] tv_type={tv_type:?}");
    fn64_abi::configure_tv_type(tv_type);
    fn64_abi::load_rom(rom.bytes.clone());
    let sp = fn64_abi::install_ipl3_sp_exit(&rom.bytes);
    if diag_ipl3_stage2 {
        eprintln!("[{log_tag}] diag_ipl3_stage2 sp_exit={sp}");
    }
    if let Some(vram) = running_thread_global {
        fn64_abi::set_guest_running_thread_global(vram);
    }
    fn64_abi::set_rsp_rdp_observation_retention(
        fn64_abi::RspRdpObservationRetention::InteractiveConstantSpace,
    );
    fn64_abi::set_trace_enabled(false);
    fn64_abi::set_device_trace_enabled(false);
    fn64_abi::set_audio_task_lle_accuracy();
    if let Some(audio) = audio {
        fn64_abi::set_audio_backend(audio, fn64_cpu_runtime::RDRAM_LEN);
    }
    let rom_sha256_hex: String = normalized_digest.iter().map(|b| format!("{b:02x}")).collect();
    fn64_abi::set_save(match save_storage {
        Some(open) => open(save_type, &rom_sha256_hex),
        None => Box::new(fn64_runtime::InMemorySaveStorage::for_device(save_type)),
    });
    if let Some(handle) = flash_handle_vram {
        fn64_abi::set_flash_handle_vram(handle);
    }
    fn64_boot_harness::attach_controllers_for_driven_ports(profile.driven_ports());

    let (mut backend, session) =
        fn64_render_wgpu::WgpuBackend::try_new().expect("WgpuBackend::try_new");
    backend
        .enable_presented_post_vi_field_delivery()
        .expect("enable post-VI delivery");
    backend
        .create(&fn64_render::RenderConfig::for_tv(320, 240, tv_type))
        .expect("WgpuBackend::create");
    fn64_abi::set_threaded_render_backend(Box::new(backend), fn64_cpu_runtime::RDRAM_LEN);
    fn64_abi::set_raw_dpc_session(session);

    let with_static_entry = generated.is_some();
    let (code, runner, artifact): (_, fn64_cpu_runtime::GeneratedBankFn, _) = match generated {
        Some(image) => (image.code, image.runner, image.artifact),
        None => {
            let entry_bank = BankId::new(0x0000_0000_0000_b007);
            let entry_word = boot_words[((entry_pc - boot_va_start) / 4) as usize];
            (
                CodeBank::new(entry_bank, GuestPc::new(entry_pc), vec![entry_word]).unwrap(),
                withheld_entry_runner,
                ProgramArtifactIdentity::new([0x11; 32]),
            )
        }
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
        InstructionBudget::new(4096).unwrap(),
    )
    .expect("catalog program");
    let host_catalog = fn64_abi::recompiled::issue_abi_host_function_catalog_v1(bindings)
        .expect("issue host catalog");
    let resolver = CatalogResolverInstallV1::new_with_abi_host_catalog(
        catalog_program,
        host_catalog,
        ProgramArtifactIdentity::new([0x22; 32]),
    );
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), Vec::new())
            .expect("empty precompiled generation catalog");
    let install = CatalogGenerationInstallV1::new(resolver, generations).expect("catalog install");

    let mut bootstrap = install
        .begin_bootstrap_import_v1(&rom.bytes, fn64_cpu_runtime::RDRAM_LEN, tv_type)
        .expect("begin bootstrap");
    let stage2 = bootstrap.install_ipl3_stage2();
    if diag_ipl3_stage2 {
        match stage2 {
            Some(written) => eprintln!(
                "[{log_tag}] diag_ipl3_stage2 bytes={written} (re-applied boot globals; 6106 osCicId=6104 if applicable)"
            ),
            None => eprintln!("[{log_tag}] diag_ipl3_stage2 bytes=None (unmeasured IPL3 build)"),
        }
    }
    if boot_va_start == 0x8000_0400
        && boot_rom_start == 0x1000
        && boot_rom_end - boot_rom_start == 0x10_0000
    {
        bootstrap
            .publish_ipl3_cartridge_dma()
            .expect("publish IPL3 1 MiB DMA");
    } else {
        bootstrap
            .publish_resident_rom_image(
                boot_rom_start as u32,
                boot_va_start,
                (boot_rom_end - boot_rom_start) as u32,
            )
            .expect("publish relocated boot-bank DMA");
    }
    let validated = bootstrap.commit().expect("commit bootstrap");
    if let Some(count) = diag_entry_count {
        eprintln!("[{log_tag}] diag_entry_count={count}");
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
    .expect("boot thread 0");
    if has_host_kernel {
        fn64_discover_core::host_bindings::install_discover_dynamic_host_binding_recognizer();
    }
    fn64_abi::recompiled::set_block_host_boundary_history_enabled(false);
    fn64_abi::recompiled::set_executable_mutation_journal_evidence_enabled(false);
    fn64_abi::recompiled::set_spin_telemetry_enabled(wait_pc_telemetry);

    BootInfo {
        tv_type,
        cart_id,
        rom_sha256_hex,
        save_type: format!("{save_type:?}"),
        host_kernel: has_host_kernel,
    }
}

#[test]
fn reel_boot_entry_revisit_reports_missing_aot_without_retiring_instructions() {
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
    let generations =
        BackedPrecompiledGenerationCatalogV1::new(PrecompiledGenerationCatalog::new(), Vec::new())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cartridge_tv_selection_sets_entry_region_and_s4() {
        let mut rom = [0; fn64_runtime::IPL3_ROM_END];
        for (code, standard, s4) in [
            (b'P', BootTvStandard::Pal, 0),
            (b'B', BootTvStandard::Mpal, 2),
            (b'E', BootTvStandard::Ntsc, 1),
            (b'A', BootTvStandard::Ntsc, 1),
            (0, BootTvStandard::Ntsc, 1),
        ] {
            rom[0x3e] = code;
            let (context, tv_type) = derive_cic_boot_context(&rom, 0x8000_0400, None);
            assert_eq!(tv_type as u64, s4);
            assert_eq!(context.region.destination_code, code);
            assert_eq!(context.region.tv_standard, standard);
            assert_eq!(context.gprs[20], s4);
        }
    }

    #[test]
    fn cartridge_tv_selection_preserves_ntsc_for_unclassified_headers() {
        for code in [b'7', 0xff] {
            let mut rom = [0; fn64_runtime::IPL3_ROM_END];
            rom[0x3e] = code;
            let (context, tv_type) = derive_cic_boot_context(&rom, 0x8000_0400, None);
            assert_eq!(tv_type, TvType::Ntsc);
            assert_eq!(context.region.destination_code, code);
            assert_eq!(context.region.tv_standard, BootTvStandard::Ntsc);
            assert_eq!(context.gprs[20], 1);
        }
    }
}
