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

    let (mut backend, session) =
        fn64_render_wgpu::WgpuBackend::try_new().expect("WgpuBackend::try_new");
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
    info
}
