//! Whole cold boot with a stock wgpu backend, for the corpus reel, Stage D
//! and the K10 probe (through `tools/corpus-reel/src/boot.rs`). Capture tools
//! pass their own audio backend so output is silent on the host and
//! independent of the audio device. A refused boot panics: the tools' panic
//! hooks turn that into their failure record.

use crate::{
    configure_interactive_observation, DiscoverOptions, GeneratedProgram, PreparedRom,
    StartOptions, GUEST_RDRAM_LEN,
};
use fn64_render::RenderBackend as _;
use fn64_runtime::TvType;
use std::path::Path;

pub struct BootInfo {
    /// Nominal field rate for the reel. Stage D uses fixed 60-field buckets.
    pub tv_type: TvType,
    pub cart_id: String,
    pub rom_sha256_hex: String,
    pub save_type: String,
    /// The boot kept host shims for the libultra thread/message calls
    /// (`BootOptions::host_kernel` and a whole discovered core).
    pub host_kernel: bool,
}

/// Opens the cartridge save store for the boot's device type and normalized ROM SHA-256 (hex).
pub type SaveOpener =
    Box<dyn FnOnce(fn64_runtime::SaveType, &str) -> Box<dyn fn64_runtime::SaveStorage>>;

/// Cartridge save-chip selection for headless boots.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SaveTypeChoice {
    /// Use ROM-intrinsic static boot-bank save-chip inference
    /// (FlashRAM, 4K/16K EEPROM, SRAM, or no cartridge save chip).
    #[default]
    Inferred,
    /// Authoritatively install no cartridge save chip (overrides static inference).
    None,
    /// Authoritatively install this cartridge save device (overrides static inference).
    Device(fn64_runtime::SaveType),
}

impl SaveTypeChoice {
    pub const fn from_override(save_type: Option<fn64_runtime::SaveType>) -> Self {
        match save_type {
            Some(ty) => Self::Device(ty),
            None => Self::Inferred,
        }
    }
}

pub struct BootOptions {
    /// Cartridge save-chip selection (`Inferred` uses static boot-bank inference;
    /// `None` or `Device(ty)` authoritatively overrides it).
    pub save_type: SaveTypeChoice,
    /// `None` installs no audio backend; AI DMA still runs.
    pub audio: Option<Box<dyn fn64_audio::AudioBackend>>,
    /// Prefix of the boot's stderr lines, e.g. `corpus-reel`.
    pub log_tag: &'static str,
    /// See [`StartOptions::wait_pc_telemetry`].
    pub wait_pc_telemetry: bool,
    /// Diagnostic: the HostKernel arm. Boots default to GuestKernel and drop
    /// every boot binding and the dynamic recognizer (#768 A/B against #767);
    /// this keeps the host shims when discovery binds a whole kernel core.
    pub host_kernel: bool,
    /// `None` keeps the cartridge save in memory, gone when the process exits.
    pub save_storage: Option<SaveOpener>,
    /// See [`StartOptions::diag_entry_count`].
    pub diag_entry_count: Option<u32>,
    /// See [`StartOptions::diag_ipl3_stage2`].
    pub diag_ipl3_stage2: bool,
    /// See [`StartOptions::caches`].
    pub caches: fn64_runtime::CacheModel,
}

pub fn boot(
    rom_path: &Path,
    save_type: Option<fn64_runtime::SaveType>,
    audio: Box<dyn fn64_audio::AudioBackend>,
) -> BootInfo {
    boot_with(
        rom_path,
        BootOptions {
            save_type: SaveTypeChoice::from_override(save_type),
            audio: Some(audio),
            log_tag: "corpus-reel",
            wait_pc_telemetry: false,
            host_kernel: false,
            save_storage: None,
            diag_entry_count: None,
            diag_ipl3_stage2: false,
            caches: fn64_runtime::CacheModel::Coherent,
        },
    )
}

pub fn boot_with(rom_path: &Path, options: BootOptions) -> BootInfo {
    boot_with_program(rom_path, options, None)
}

pub fn boot_with_program(
    rom_path: &Path,
    options: BootOptions,
    generated: Option<GeneratedProgram>,
) -> BootInfo {
    boot_rom(std::fs::read(rom_path).expect("read rom"), options, generated)
}

/// The boot of a ROM file already read, for a caller that must know which bytes it booted.
pub fn boot_rom(
    raw: Vec<u8>,
    options: BootOptions,
    generated: Option<GeneratedProgram>,
) -> BootInfo {
    let prepared = options.prepare(&raw);
    drop(raw);
    boot_prepared(prepared, options, generated)
}

impl BootOptions {
    /// Discover a headless boot before selecting the loader handoff.
    pub fn prepare(&self, raw: &[u8]) -> PreparedRom {
        PreparedRom::discover(
            raw,
            DiscoverOptions {
                log_tag: Some(self.log_tag),
                host_kernel: self.host_kernel,
            },
        )
        .unwrap_or_else(|error| panic!("{error}"))
    }
}

/// The boot after discovery. `options.log_tag` and `options.host_kernel` were
/// discovery's to read and do nothing here.
pub fn boot_prepared(
    prepared: PreparedRom,
    options: BootOptions,
    generated: Option<GeneratedProgram>,
) -> BootInfo {
    boot_prepared_with_wgpu_knobs(
        prepared,
        options,
        generated,
        fn64_render_wgpu::WgpuKnobs::default(),
    )
}

/// Like [`boot_prepared`], but configures the wgpu backend with explicit
/// [`fn64_render_wgpu::WgpuKnobs`] (e.g., to compare `MaterializeHostDigest`
/// against `DeferredGpuResident`).
pub fn boot_prepared_with_wgpu_knobs(
    prepared: PreparedRom,
    options: BootOptions,
    generated: Option<GeneratedProgram>,
    wgpu_knobs: fn64_render_wgpu::WgpuKnobs,
) -> BootInfo {
    boot_with_presentation(prepared, options, generated, wgpu_knobs).0
}

/// Keep the same boot path for callers measuring enhanced post-VI deliveries.
pub fn boot_with_presentation(
    prepared: PreparedRom,
    options: BootOptions,
    generated: Option<GeneratedProgram>,
    wgpu_knobs: fn64_render_wgpu::WgpuKnobs,
) -> (BootInfo, fn64_render_wgpu::PresentationGeometryControl) {
    let tv_type = prepared.tv_type();
    let inference = prepared.save_inference();
    let save_type = match options.save_type {
        SaveTypeChoice::Inferred => prepared.inferred_save_type(),
        SaveTypeChoice::None => None,
        SaveTypeChoice::Device(ty) => Some(ty),
    };
    let save_type_name = match save_type {
        Some(ty) => format!("{ty:?}"),
        None => "None".to_owned(),
    };
    if options.save_type != SaveTypeChoice::Inferred {
        eprintln!(
            "[{}] save_type={save_type_name} (explicit override; inferred={:?} via {:?})",
            options.log_tag, inference.chip, inference.provenance
        );
    }
    let info = BootInfo {
        tv_type,
        cart_id: prepared.cart_id(),
        rom_sha256_hex: prepared.sha256_hex(),
        save_type: save_type_name,
        host_kernel: prepared.uses_host_kernel(),
    };

    let installed = prepared.install();
    configure_interactive_observation();
    fn64_abi::set_audio_task_lle_accuracy();
    if let Some(audio) = options.audio {
        fn64_abi::set_audio_backend(audio, GUEST_RDRAM_LEN);
    }
    match save_type {
        Some(ty) => {
            let storage = match options.save_storage {
                Some(open) => open(ty, &info.rom_sha256_hex),
                None => Box::new(fn64_runtime::InMemorySaveStorage::for_device(ty)),
            };
            match ty {
                fn64_runtime::SaveType::Eeprom4k => {
                    fn64_abi::set_cartridge_save(fn64_abi::CartridgeSaveType::Eeprom4k, storage)
                }
                fn64_runtime::SaveType::Eeprom16k => {
                    fn64_abi::set_cartridge_save(fn64_abi::CartridgeSaveType::Eeprom16k, storage)
                }
                fn64_runtime::SaveType::SramBanked => {
                    fn64_abi::set_cartridge_save(fn64_abi::CartridgeSaveType::SramBanked, storage)
                }
                fn64_runtime::SaveType::FlashRam => {
                    fn64_abi::set_cartridge_save(fn64_abi::CartridgeSaveType::FlashRam, storage)
                }
                fn64_runtime::SaveType::ControllerPak => fn64_abi::set_save(storage),
            }
        }
        None => {
            fn64_abi::configure_no_cartridge_save();
            if options.save_type == SaveTypeChoice::Inferred
                && inference.provenance
                    == fn64_discover_core::host_bindings::SaveChipInferenceProvenance::NoBootBankSaveDriver
            {
                let save_storage = std::rc::Rc::new(std::cell::RefCell::new(options.save_storage));
                let eeprom_storage = std::rc::Rc::clone(&save_storage);
                let eeprom_sha = info.rom_sha256_hex.clone();
                let log_tag = options.log_tag;
                fn64_abi::set_deferred_eeprom_resolver(move |rdram_words| {
                    let (cart_ty, save_ty, provenance) =
                        infer_deferred_eeprom_from_rdram(rdram_words)?;
                    eprintln!(
                        "[{log_tag}] deferred_eeprom_chip={save_ty:?} provenance={provenance:?}"
                    );
                    let storage = match eeprom_storage.borrow_mut().take() {
                        Some(open) => open(save_ty, &eeprom_sha),
                        None => Box::new(fn64_runtime::InMemorySaveStorage::for_device(save_ty)),
                    };
                    Some((cart_ty, storage))
                });
                let dom2_storage = save_storage;
                let dom2_sha = info.rom_sha256_hex.clone();
                fn64_abi::set_deferred_dom2_save_resolver(move |rdram_words| {
                    let (cart_ty, save_ty, provenance) =
                        infer_deferred_dom2_save_from_rdram(rdram_words)?;
                    eprintln!(
                        "[{log_tag}] deferred_dom2_save_chip={save_ty:?} provenance={provenance:?}"
                    );
                    let storage = match dom2_storage.borrow_mut().take() {
                        Some(open) => open(save_ty, &dom2_sha),
                        None => Box::new(fn64_runtime::InMemorySaveStorage::for_device(save_ty)),
                    };
                    Some((cart_ty, storage))
                });
            }
        }
    }
    installed.bind_flash_handle();
    for (port, driven) in installed
        .rom()
        .profile
        .driven_ports()
        .into_iter()
        .enumerate()
        .skip(1)
    {
        if driven {
            fn64_abi::set_controller_port_state(
                port,
                fn64_runtime::PortState::StandardControllerNoPak,
            );
        }
    }

    let (mut backend, session) = new_headless_wgpu_backend(&wgpu_knobs);
    let control = backend.presentation_geometry_control();
    backend
        .enable_presented_post_vi_field_delivery()
        .expect("enable post-VI delivery");
    backend
        .create(&fn64_render::RenderConfig::for_tv(320, 240, tv_type))
        .expect("WgpuBackend::create");
    fn64_abi::set_threaded_render_backend(Box::new(backend), GUEST_RDRAM_LEN);
    fn64_abi::set_raw_dpc_session(session);

    installed
        .start(StartOptions {
            generated,
            expected_provenance: None,
            wait_pc_telemetry: options.wait_pc_telemetry,
            diag_entry_count: options.diag_entry_count,
            diag_ipl3_stage2: options.diag_ipl3_stage2,
            caches: options.caches,
        })
        .unwrap_or_else(|error| panic!("{error}"));
    (info, control)
}

fn new_headless_wgpu_backend(
    wgpu_knobs: &fn64_render_wgpu::WgpuKnobs,
) -> (fn64_render_wgpu::WgpuBackend, fn64_render::RawDpcAbiSession) {
    let (backend, session) = fn64_render_wgpu::WgpuBackend::try_new_with_knobs(wgpu_knobs)
        .expect("WgpuBackend::try_new_with_knobs");
    // Headless measurement sessions (`stage-d`, `corpus-reel`, `k10-probe`)
    // keep raw unblanked VI columns, matching `WgpuBackend::try_new()`
    // (`docs/VI-FILTERS.md`).
    backend
        .presentation_geometry_control()
        .set_vi_edge_blanking(false);
    (backend, session)
}

fn infer_deferred_eeprom_from_rdram(
    rdram_words: &[u32],
) -> Option<(
    fn64_abi::CartridgeSaveType,
    fn64_runtime::SaveType,
    fn64_discover_core::host_bindings::SaveChipInferenceProvenance,
)> {
    let inferred = fn64_discover_core::host_bindings::infer_cartridge_save_chip(
        rdram_words,
        0x8000_0000,
        &[],
    );
    let (cart_ty, save_ty) = match inferred.chip {
        fn64_discover_core::host_bindings::InferredCartridgeSave::Eeprom4k => (
            fn64_abi::CartridgeSaveType::Eeprom4k,
            fn64_runtime::SaveType::Eeprom4k,
        ),
        fn64_discover_core::host_bindings::InferredCartridgeSave::Eeprom16k => (
            fn64_abi::CartridgeSaveType::Eeprom16k,
            fn64_runtime::SaveType::Eeprom16k,
        ),
        _ => return None,
    };
    Some((cart_ty, save_ty, inferred.provenance))
}

fn infer_deferred_dom2_save_from_rdram(
    rdram_words: &[u32],
) -> Option<(
    fn64_abi::CartridgeSaveType,
    fn64_runtime::SaveType,
    fn64_discover_core::host_bindings::SaveChipInferenceProvenance,
)> {
    let inferred = fn64_discover_core::host_bindings::infer_cartridge_save_chip(
        rdram_words,
        0x8000_0000,
        &[],
    );
    let (cart_ty, save_ty) = match (inferred.chip, inferred.provenance) {
        (
            fn64_discover_core::host_bindings::InferredCartridgeSave::SramBanked,
            fn64_discover_core::host_bindings::SaveChipInferenceProvenance::SramPiHandle,
        ) => (
            fn64_abi::CartridgeSaveType::SramBanked,
            fn64_runtime::SaveType::SramBanked,
        ),
        (
            fn64_discover_core::host_bindings::InferredCartridgeSave::FlashRam,
            fn64_discover_core::host_bindings::SaveChipInferenceProvenance::FlashPiHandle,
        ) => (
            fn64_abi::CartridgeSaveType::FlashRam,
            fn64_runtime::SaveType::FlashRam,
        ),
        _ => return None,
    };
    Some((cart_ty, save_ty, inferred.provenance))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_discover_core::host_bindings::SaveChipInferenceProvenance;

    fn jal_to(vram: u32) -> u32 {
        (0x03u32 << 26) | ((vram & 0x0fff_ffff) >> 2)
    }

    fn synthetic_eep_status_body() -> Vec<u32> {
        vec![
            0x27bd_ffe0, // addiu $sp, $sp, -32
            0x2402_0001, // addiu $v0, $zero, 1 (tx=1)
            0x2403_0003, // addiu $v1, $zero, 3 (rx=3)
            0x2404_00fe, // addiu $a0, $zero, 0xFE (end)
            0xa0a2_0000, // sb $v0, 0($a1)
            0xa0a3_0001, // sb $v1, 1($a1)
            0xa0a4_0002, // sb $a0, 2($a1)
            0xa0a2_0003, // sb $v0, 3($a1)
            jal_to(0x8000_0100),
            0x0000_0000,
            jal_to(0x8000_0120),
            0x0000_0000,
            0x03e0_0008, // jr $ra
            0x27bd_0020, // addiu $sp, $sp, 32
        ]
    }

    #[test]
    fn deferred_rdram_eeprom_inference_detects_4k_and_16k_and_ignores_empty_or_sram() {
        assert_eq!(infer_deferred_eeprom_from_rdram(&[]), None);
        assert_eq!(infer_deferred_eeprom_from_rdram(&[0u32; 512]), None);

        // Build a synthetic decompressed RDRAM image at 0x8000_0000 with
        // `__osEepStatus` at 0x8000_0400 and 16K-capable `osEepromProbe` at 0x8000_0500.
        let mut rdram_16k = vec![0u32; 1024];
        let status_body = synthetic_eep_status_body();
        rdram_16k[0x100..0x100 + status_body.len()].copy_from_slice(&status_body);
        let probe_16k = [
            0x27bd_ffe0, // addiu $sp, $sp, -32
            jal_to(0x8000_0080),
            0x0000_0000,
            jal_to(0x8000_0400), // __osEepStatus
            0x0000_0000,
            0x9443_0000, // lhu $v1, 0($v0)
            0x3064_c000, // andi $a0, $v1, 0xc000
            0x3405_8000, // ori $a1, $zero, 0x8000
            0x3406_c000, // ori $a2, $zero, 0xc000
            jal_to(0x8000_00c0),
            0x0000_0000,
            0x03e0_0008, // jr $ra
            0x27bd_0020,
        ];
        rdram_16k[0x140..0x140 + probe_16k.len()].copy_from_slice(&probe_16k);
        assert_eq!(
            infer_deferred_eeprom_from_rdram(&rdram_16k),
            Some((
                fn64_abi::CartridgeSaveType::Eeprom16k,
                fn64_runtime::SaveType::Eeprom16k,
                SaveChipInferenceProvenance::Eeprom16kSdkDefault,
            ))
        );

        // Pre-16K `osEepromProbe` (checks 0x8000 only, returns 1) resolves to 4K EEPROM.
        let mut rdram_4k = vec![0u32; 1024];
        rdram_4k[0x100..0x100 + status_body.len()].copy_from_slice(&status_body);
        let probe_4k = [
            0x27bd_ffe0, // addiu $sp, $sp, -32
            jal_to(0x8000_0080),
            0x0000_0000,
            jal_to(0x8000_0400), // __osEepStatus
            0x0000_0000,
            0x9443_0000, // lhu $v1, 0($v0)
            0x3064_8000, // andi $a0, $v1, 0x8000
            0x2402_0001, // addiu $v0, $zero, 1
            jal_to(0x8000_00c0),
            0x0000_0000,
            0x03e0_0008, // jr $ra
            0x27bd_0020,
        ];
        rdram_4k[0x140..0x140 + probe_4k.len()].copy_from_slice(&probe_4k);
        assert_eq!(
            infer_deferred_eeprom_from_rdram(&rdram_4k),
            Some((
                fn64_abi::CartridgeSaveType::Eeprom4k,
                fn64_runtime::SaveType::Eeprom4k,
                SaveChipInferenceProvenance::Eeprom4kOnlySdk,
            ))
        );
        assert_eq!(infer_deferred_dom2_save_from_rdram(&rdram_4k), None);
    }

    #[test]
    fn deferred_rdram_dom2_save_inference_detects_sram_and_flash_and_ignores_empty() {
        assert_eq!(infer_deferred_dom2_save_from_rdram(&[]), None);
        assert_eq!(infer_deferred_dom2_save_from_rdram(&[0u32; 512]), None);

        // Synthetic libultra SramInit() in RDRAM (`lui $v1, 0xa800` + 5 `sb`s
        // with immediates 5, 0x0c, 0x0d, 2, 1).
        let mut rdram_sram = vec![0u32; 1024];
        let sram_init = [
            0x27bd_ffe8, // addiu $sp, $sp, -24
            0x3c03_a800, // lui $v1, 0xa800
            0x2404_0005, // addiu $a0, $zero, 5 (latency)
            0x2405_000c, // addiu $a1, $zero, 0x0c (pulse)
            0x2406_000d, // addiu $a2, $zero, 0x0d (pageSize)
            0x2407_0002, // addiu $a3, $zero, 2 (relDuration)
            0x2408_0001, // addiu $t0, $zero, 1 (domain)
            0xa044_0005, // sb $a0, 5($v0)
            0xa045_0008, // sb $a1, 8($v0)
            0xa046_0006, // sb $a2, 6($v0)
            0xa047_0007, // sb $a3, 7($v0)
            0xa048_0009, // sb $t0, 9($v0)
            0xac43_000c, // sw $v1, 12($v0)
            0x03e0_0008, // jr $ra
            0x27bd_0018, // addiu $sp, $sp, 24
        ];
        rdram_sram[0x100..0x100 + sram_init.len()].copy_from_slice(&sram_init);
        assert_eq!(
            infer_deferred_dom2_save_from_rdram(&rdram_sram),
            Some((
                fn64_abi::CartridgeSaveType::SramBanked,
                fn64_runtime::SaveType::SramBanked,
                SaveChipInferenceProvenance::SramPiHandle,
            ))
        );
        assert_eq!(infer_deferred_eeprom_from_rdram(&rdram_sram), None);

        // Synthetic libultra FlashRAM OSPiHandle init (`lui $v1, 0xa800`,
        // pageSize=0x0f, latency=5, pulse=0x0c, release=2, domain=1, type=8)
        // paired with FlashRAM command words (0xe100_0000 / 0xd200_0000).
        let mut rdram_flash = vec![0u32; 1024];
        let flash_init = [
            0x27bd_ffe8, // addiu $sp, $sp, -24
            0x3c03_a800, // lui $v1, 0xa800
            0x2404_0005, // addiu $a0, $zero, 5
            0x2405_000c, // addiu $a1, $zero, 0x0c
            0x2406_000f, // addiu $a2, $zero, 0x0f
            0x2407_0002, // addiu $a3, $zero, 2
            0x2408_0001, // addiu $t0, $zero, 1
            0x2409_0008, // addiu $t1, $zero, 8
            0xa049_0004, // sb $t1, 4($v0)
            0xa044_0005, // sb $a0, 5($v0)
            0xa046_0006, // sb $a2, 6($v0)
            0xa047_0007, // sb $a3, 7($v0)
            0xa045_0008, // sb $a1, 8($v0)
            0xa048_0009, // sb $t0, 9($v0)
            0xac43_000c, // sw $v1, 12($v0)
            0x3c0a_e100, // lui $t2, 0xe100 (Flash SiliconId cmd)
            0x3c0b_d200, // lui $t3, 0xd200 (Flash Status cmd)
            0x3c0c_7800, // lui $t4, 0x7800 (Flash ExecuteErase cmd)
            0x03e0_0008, // jr $ra
            0x27bd_0018, // addiu $sp, $sp, 24
        ];
        rdram_flash[0x100..0x100 + flash_init.len()].copy_from_slice(&flash_init);
        assert_eq!(
            infer_deferred_dom2_save_from_rdram(&rdram_flash),
            Some((
                fn64_abi::CartridgeSaveType::FlashRam,
                fn64_runtime::SaveType::FlashRam,
                SaveChipInferenceProvenance::FlashPiHandle,
            ))
        );
        assert_eq!(infer_deferred_eeprom_from_rdram(&rdram_flash), None);

        // Bare Domain-2 KSEG1 loads/stores (`SramDirectPiDma`) without a real
        // SRAM/Flash OSPiHandle driver must NOT trigger deferred Domain-2 save
        // attachment.
        let mut rdram_bare_probe = vec![0u32; 1024];
        rdram_bare_probe[0x100..0x102].copy_from_slice(&[
            0x3c08_a800, // lui $t0, 0xa800
            0x8d09_0000, // lw  $t1, 0($t0)
        ]);
        assert_eq!(infer_deferred_dom2_save_from_rdram(&rdram_bare_probe), None);
    }

    #[test]
    fn headless_wgpu_backend_keeps_vi_edge_blanking_off() {
        use fn64_render::{
            PresentRequest, PresentedPostViFieldAvailability, ViPresentation, ViScanoutRegisters,
            ViScanoutState,
        };

        const FRAME: u32 = 0x1000;
        let mut words = [0u32; ViScanoutRegisters::WORD_COUNT];
        words[0] = 0x0302;
        words[1] = FRAME;
        words[2] = 320;
        words[6] = 525;
        words[9] = (108 << 16) | 748;
        words[10] = (37 << 16) | 511;
        words[12] = 512;
        words[13] = 1024;
        let display = ViPresentation {
            scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
            ..Default::default()
        };
        let mut storage = vec![0u8; fn64_runtime::rdram::DEFAULT_RDRAM_SIZE];
        {
            let mut memory = fn64_runtime::RdramViewMut::from_storage(&mut storage);
            for y in 0..240 {
                let pixel = fn64_runtime::RdramAddr::from_offset(FRAME + (y * 320 + 319) * 2);
                memory.write_logical_bytes(pixel, &[0xff, 0xff]);
            }
        }

        for knobs in [
            fn64_render_wgpu::WgpuKnobs::default(),
            fn64_render_wgpu::WgpuKnobs {
                dpc_readback_mode: fn64_render_wgpu::DpcReadbackMode::DeferredGpuResident,
                ..fn64_render_wgpu::WgpuKnobs::default()
            },
        ] {
            let (mut backend, _session) = new_headless_wgpu_backend(&knobs);
            assert!(
                !backend.presentation_geometry_control().vi_edge_blanking(),
                "headless boot must keep VI edge blanking OFF for {:?}",
                knobs.dpc_readback_mode
            );
            backend.enable_presented_post_vi_field_delivery().unwrap();
            backend
                .present(PresentRequest::live(
                    display,
                    fn64_runtime::PhysicalRdramRead::from_storage(&storage),
                ))
                .unwrap();
            let PresentedPostViFieldAvailability::Ready(field) =
                backend.take_presented_post_vi_field()
            else {
                panic!("expected presented post-VI field");
            };
            let width = field.width() as usize;
            assert_eq!(width, 640);
            let last_col_lit = field
                .rgba8()
                .chunks_exact(4)
                .enumerate()
                .any(|(idx, px)| idx % width == 639 && px[..3] != [0, 0, 0]);
            assert!(
                last_col_lit,
                "headless boot must preserve raw unblanked edge column 639 for {:?}",
                knobs.dpc_readback_mode
            );
        }
    }
}
