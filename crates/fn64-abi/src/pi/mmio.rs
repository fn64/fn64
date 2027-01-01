use super::*;

const SI_STATUS_REG: u32 = 0xA480_0018;

pub(crate) const VI_MMIO_BASE: u32 = 0xA440_0000;
pub(crate) const VI_MMIO_END: u32 =
    VI_MMIO_BASE + fn64_render::ViScanoutRegisters::WORD_COUNT as u32 * 4;

pub(crate) fn read_vi_scanout_registers(
    fabric: &mut LiveDeviceFabric,
) -> fn64_render::ViScanoutRegisters {
    let mut words = [0; fn64_render::ViScanoutRegisters::WORD_COUNT];
    for (index, word) in words.iter_mut().enumerate() {
        let address =
            VI_MMIO_BASE + u32::try_from(index).expect("VI register index exceeds u32") * 4;
        *word = fabric
            .read_mmio(MmioAddr::new(address))
            .expect("complete VI register image is not mapped");
    }
    fn64_render::ViScanoutRegisters::from_words(words)
}

pub(crate) fn notify_committed_dma_write(
    channel: fn64_runtime::DmaWriterChannel,
    offset: usize,
    len: usize,
) {
    #[cfg(feature = "recomp-rs")]
    {
        let notify = match channel {
            fn64_runtime::DmaWriterChannel::Pi => fn64_cpu_runtime::notify_pi_dma_write,
            fn64_runtime::DmaWriterChannel::Si => fn64_cpu_runtime::notify_si_dma_write,
            fn64_runtime::DmaWriterChannel::Sp => fn64_cpu_runtime::notify_sp_dma_write,
        };
        notify(
            u32::try_from(offset).expect("DMA write offset exceeds u32"),
            u32::try_from(len).expect("DMA write length exceeds u32"),
        );
    }
    #[cfg(not(feature = "recomp-rs"))]
    let _ = (channel, offset, len);
}

/// Normalize a cartridge image to canonical big-endian order.
///
/// `.z64` is already big-endian, `.n64` is word-reversed and `.v64` is
/// byte-pair-swapped. Returns `None` when the header magic is unrecognized --
/// the caller then publishes nothing and a shard's later recovery attempt
/// fails loudly with its own span in the message, which is a better error
/// than a silently mis-ordered image would produce.
///
/// This mirrors `fn64_discover::normalize`'s ordering half. `fn64-abi` does
/// not depend on `fn64-discover` (a build-time analysis crate), so the
/// transform is restated here rather than importing the pipeline.
#[cfg(feature = "recomp-rs")]
fn normalize_rom_to_big_endian(bytes: &[u8]) -> Option<Vec<u8>> {
    const MAGIC_Z64: u32 = 0x8037_1240;
    const MAGIC_N64: u32 = 0x4012_3780;
    const MAGIC_V64: u32 = 0x3780_4012;
    if bytes.len() < 4 || !bytes.len().is_multiple_of(4) {
        return None;
    }
    match u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) {
        MAGIC_Z64 => Some(bytes.to_vec()),
        MAGIC_N64 => Some(
            bytes
                .chunks_exact(4)
                .flat_map(|word| [word[3], word[2], word[1], word[0]])
                .collect(),
        ),
        MAGIC_V64 => Some(
            bytes
                .chunks_exact(2)
                .flat_map(|pair| [pair[1], pair[0]])
                .collect(),
        ),
        _ => None,
    }
}

pub(super) fn initial_pi_domain1_timing(bytes: &[u8]) -> Option<fn64_runtime::PiDomainTiming> {
    let raw = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?);
    let canonical = match raw {
        0x8037_1240 => raw,
        0x4012_3780 => raw.swap_bytes(),
        0x3780_4012 => {
            let bytes = raw.to_be_bytes();
            u32::from_be_bytes([bytes[1], bytes[0], bytes[3], bytes[2]])
        }
        _ => return None,
    };
    Some(fn64_runtime::PiDomainTiming {
        latency: canonical as u8,
        pulse_width: (canonical >> 8) as u8,
        page_size: ((canonical >> 16) & 0x0f) as u8,
        release: ((canonical >> 20) & 0x03) as u8,
    })
}

/// Publish the normalized image to `fn64-cpu-runtime` so generated shard crates
/// can recover their instruction words instead of embedding them.
///
/// A no-op without the `recomp-rs` feature, and a no-op for the many tests
/// that install small synthetic ROMs with no valid header magic.
fn publish_normalized_rom_image_for_shards(bytes: &[u8]) {
    #[cfg(feature = "recomp-rs")]
    if let Some(normalized) = normalize_rom_to_big_endian(bytes) {
        fn64_cpu_runtime::publish_normalized_rom_image(normalized);
    }
    #[cfg(not(feature = "recomp-rs"))]
    let _ = bytes;
}

/// Leave SP DMEM and IMEM as the ROM's IPL3 build leaves them
/// ([`fn64_runtime::Ipl3Build::sp_exit`]). Call after [`load_rom`]. Returns
/// whether the build's SP exit state is measured.
pub fn install_ipl3_sp_exit(rom: &[u8]) -> bool {
    let Some(exit) = fn64_runtime::Ipl3Build::identify(rom).sp_exit() else {
        return false;
    };
    let banks = exit.banks();
    with_host(|host| {
        let memory = host.device_fabric.rsp_memory_mut();
        for (base, bank) in [(0, &banks[0]), (0x1000, &banks[1])] {
            memory
                .write_bytes(fn64_runtime::RspMemAddr::from_register(base), bank)
                .expect("SP bank write");
        }
    });
    true
}

/// Leave `PI_DRAM_ADDR` and `PI_CART_ADDR` as the ROM's IPL3 build leaves them
/// ([`fn64_runtime::Ipl3Build::pi_exit`]). Call after [`load_rom`]. Returns
/// whether the build's PI exit state is measured.
pub fn install_ipl3_pi_exit(rom: &[u8], entry_pc: u32) -> bool {
    let Some(exit) = fn64_runtime::Ipl3Build::identify(rom).pi_exit(entry_pc) else {
        return false;
    };
    with_host(|host| host.device_fabric.install_ipl3_pi_exit(exit));
    true
}

/// Leave SP DMEM as a loader other than a measured IPL3 leaves it. Call after
/// [`load_rom`].
pub fn install_sp_dmem(bank: &[u8; 0x1000]) {
    with_host(|host| {
        host.device_fabric
            .rsp_memory_mut()
            .write_bytes(fn64_runtime::RspMemAddr::from_register(0), bank)
            .expect("SP DMEM write");
    });
}

/// Install the real ROM bytes the PI/EPI DMA shims read from. Must be
/// called once before any `osEPiStartDma_recomp`/`osCartRomInit_recomp`
/// call, per `README.md`'s "no game content ships in this repo" rule --
/// `fn64-shell` supplies the user's own loaded ROM file's bytes here.
pub fn load_rom(bytes: Vec<u8>) {
    load_rom_with_pi_timing(bytes, crate::LivePiTiming::Rcp(fn64_runtime::RcpPiTiming));
}

/// Install ROM bytes with an explicit deterministic PI completion latency.
/// The fixed model is a synthetic-host compatibility policy, not a
/// cycle-accuracy claim; ordinary ROM installation uses programmed-domain
/// timing instead.
pub fn load_rom_with_fixed_pi_latency(bytes: Vec<u8>, latency_cycles: u64) {
    assert!(
        latency_cycles > 0,
        "PI latency must be at least one guest cycle so start and completion remain observable"
    );
    load_rom_with_pi_timing(
        bytes,
        crate::LivePiTiming::Fixed(FixedPiTiming(Cycles::new(latency_cycles))),
    );
}

fn load_rom_with_pi_timing(bytes: Vec<u8>, timing: crate::LivePiTiming) {
    with_executor(|executor| executor.preflight_process_reset());
    let initial_domain1 = initial_pi_domain1_timing(&bytes);
    let ipl3 = fn64_runtime::Ipl3Build::identify(&bytes);
    let rsp = super::ipl3_rsp::handoff(ipl3, &bytes, initial_domain1);
    let installed_rom = InstalledRomEvidenceSnapshot {
        byte_len: u64::try_from(bytes.len()).expect("installed ROM length exceeds evidence wire"),
        sha256: Sha256::digest(&bytes).into(),
    };
    // Publish the normalized image for generated shard crates to recover their
    // instruction words from, so no verbatim ROM words ship in the artifact.
    // Every entry point already routes the user's ROM through here, which is
    // why this is the seam rather than each shell's boot path.
    publish_normalized_rom_image_for_shards(&bytes);
    with_executor(|executor| {
        executor.clear_host_kernel_work_for_process_reset();
    });
    with_host(|host| {
        let tv_type = host.device_fabric.tv_type();
        let mut device_fabric = DeviceFabric::new(PiDma::new(InMemoryRom::new(bytes)), timing);
        if let Some(initial_domain1) = initial_domain1 {
            device_fabric.set_pi_domain_timing(fn64_runtime::PiDomain::Domain1, initial_domain1);
        }
        if let Some(tv_type) = tv_type {
            device_fabric
                .configure_tv_type(tv_type)
                .unwrap_or_else(|error| panic!("restoring television standard failed: {error}"));
        }
        super::ipl3_rsp::finish(ipl3, device_fabric.rsp_memory_mut());
        host.device_fabric = device_fabric;
        host.ai_next_buffer_bug_flag = false;
        host.rom_installed = true;
        host.installed_rom = Some(installed_rom);
        host.cartridge_save = CartridgeSaveEvidenceSnapshot::Unidentified;
        host.deferred_dom2_probe = DeferredSaveProbeProgress::default();
        host.pending_pi_completions.clear();
        fn64_runtime::device_history::forget_early_pi_copies();
        host.pending_host_interrupt_routes.clear();
        host.save_operations.clear();
        host.controller_operations.clear();
        host.rsp_rdp_observations.clear();
        host.rsp_rdp_observation_count = 0;
        host.absent_n64dd_accesses = 0;
        host.rdram_regs = crate::pi::RdramChipRegisterFile::post_ipl3_8mib();
        host.rsp_rdp_observation_retention = crate::RspRdpObservationRetention::CompleteEvidence;
        host.rsp_boot_images.clear();
        host.loaded_rsp_task = None;
        host.rsp_task_lineages.clear();
        host.native_execution_destinations.clear();
    });
    crate::ai::MMIO.with_borrow_mut(|mmio| mmio.mi.mode = 0);
    #[cfg(any(feature = "recomp-rs", test))]
    fn64_cpu_runtime::runtime::set_mi_repeat_hook(|| {
        crate::ai::MMIO.with_borrow_mut(|mmio| mmio.mi.take_repeat_length())
    });
    crate::task_dispatch::reset_audio_task_execution_for_rom(rsp);
}

/// Register the guest BSS address of libultra's cartridge `OSPiHandle`.
///
/// `osCartRomInit` returns an `OSPiHandle*` that ordinary recompiled game code
/// may dereference before passing it back to an EPI shim. The address therefore
/// cannot be an opaque host token: it must be the aligned, guest-visible BSS
/// object from this particular ROM's link map.
pub fn set_cart_rom_handle_vram(vram: u32) {
    assert!(
        (0x8000_0000..0xC000_0000).contains(&vram),
        "cart OSPiHandle must be a KSEG0/KSEG1 guest address, got {vram:#010x}"
    );
    assert!(
        vram.is_multiple_of(4),
        "cart OSPiHandle must be word-aligned, got {vram:#010x}"
    );
    with_host(|host| host.cart_rom_handle_vram = Some(vram));
}

/// Guest storage and PI timing needed to construct the 64DD-register
/// `OSPiHandle` returned by `osLeoDiskInit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeoDiskConfig {
    pub handle_vram: u32,
    pub latency: u8,
    pub page_size: u8,
    pub release: u8,
    pub pulse_width: u8,
}

// Public os_pi.h defines four device types: CART=0, BULK=1 ("ROM bulk", used
// by osDriveRomInit's N64DD Drive-ROM handle), 64DD=2, SRAM=3 -- N64
// Programming Manual Chapter 27's os_pi.h listing documents "values 0 through
// 3" as the supported range. BULK has no named constant or constructor here:
// like the 64DD register window traced in `abi.pi.absent-domain1-device`
// (pi/timing.rs), Drive-ROM access is 64DD accessory territory this crate
// does not model, so no code path ever builds a handle carrying it. The
// `<= DEVICE_TYPE_SRAM` bound below is deliberately inclusive of the BULK
// value for that reason: a handle claiming it still decodes and then falls
// through `resolve_epi_device_address`'s final branch to the same loud
// "no backing device" trap an unbacked 64DD handle already hits, not a
// silent gap.
pub(crate) const DEVICE_TYPE_CART: u8 = 0;
pub(crate) const DEVICE_TYPE_64DD: u8 = 2;
pub(crate) const DEVICE_TYPE_SRAM: u8 = 3;
/// Public `<PR/os_flash.h>` `DEVICE_TYPE_FLASH` (`osFlashInit` sets `type = 8`).
pub(crate) const DEVICE_TYPE_FLASH: u8 = 8;
pub(crate) const PI_DOMAIN1: u8 = 0;
pub(crate) const PI_DOMAIN2: u8 = 1;
pub(crate) const KSEG1_BASE: u32 = 0xa000_0000;
pub(crate) const KSEG1_END: u32 = 0xc000_0000;
pub(crate) const PI_DOM1_ADDR1: std::ops::RangeInclusive<u32> = 0x0600_0000..=0x07ff_ffff;
pub(crate) const PI_DOM1_ADDR2: std::ops::RangeInclusive<u32> = 0x1000_0000..=0x1fbf_ffff;
pub(crate) const PI_DOM1_ADDR3: std::ops::RangeInclusive<u32> = 0x1fd0_0000..=0x7fff_ffff;
pub(crate) const PI_DOM2_ADDR1: std::ops::RangeInclusive<u32> = 0x0500_0000..=0x05ff_ffff;
pub(crate) const PI_DOM2_ADDR2: std::ops::RangeInclusive<u32> = 0x0800_0000..=0x0fff_ffff;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EpiHandle {
    pub(crate) device_type: u8,
    pub(crate) domain: fn64_runtime::PiDomain,
    pub(crate) timing: fn64_runtime::PiDomainTiming,
    pub(crate) base_address: u32,
}

pub(crate) fn trap_epi_handle(shim: &str, detail: impl std::fmt::Display) -> ! {
    let message = format!("{shim}: {detail}");
    fn64_runtime::record_unsupported_event(
        fn64_runtime::UnsupportedSubsystem::Abi,
        "abi.pi.epi-handle",
        &message,
        Some(Cycles::new(with_host(|host| {
            host.device_fabric.now().get()
        }))),
        fn64_runtime::UnsupportedDisposition::LoudTrap,
    );
    panic!("{message}")
}

pub(crate) fn epi_domain_for_address(shim: &str, address: u32) -> fn64_runtime::PiDomain {
    if PI_DOM1_ADDR1.contains(&address)
        || PI_DOM1_ADDR2.contains(&address)
        || PI_DOM1_ADDR3.contains(&address)
    {
        fn64_runtime::PiDomain::Domain1
    } else if PI_DOM2_ADDR1.contains(&address) || PI_DOM2_ADDR2.contains(&address) {
        fn64_runtime::PiDomain::Domain2
    } else {
        trap_epi_handle(
            shim,
            format_args!(
                "OSPiHandle base address {address:#010x} is outside the public PI domain map"
            ),
        )
    }
}

pub(crate) fn epi_physical_base(shim: &str, base_address: u32) -> u32 {
    if !(KSEG1_BASE..KSEG1_END).contains(&base_address) {
        trap_epi_handle(
            shim,
            format_args!(
                "OSPiHandle base address {base_address:#010x} is not the public uncached KSEG1 device address form"
            ),
        );
    }
    base_address & 0x1fff_ffff
}

/// Decode one public `OSPiHandle` and apply its bus parameters to the same
/// domain registers exposed through raw PI MMIO. Chapter 27 defines this as
/// the common authority for managed and raw EPI calls: a handle switch updates
/// the bus before the operation. The public SRAM example stores
/// `PHYS_TO_K1(device_start)` in `baseAddress`; the decoder applies the
/// documented `baseAddress | devAddr` operation in that public address form,
/// then removes the uncached CPU segment tag at the PI boundary. Absent
/// `PI_DOM1_ADDR3` (IS-Viewer / devkit `0x1fd0_0000..=0x7fff_ffff`) resolves
/// to its open-bus device so EPI DMA and programmed IO match raw PI DMA and
/// direct CPU access.
///
/// # Safety
/// `rdram` must point at guest storage containing the complete handle named by
/// `handle_gpr`.
pub(crate) unsafe fn resolve_epi_device_address(
    rdram: *mut u8,
    handle_gpr: u64,
    dev_addr: u32,
    shim: &str,
) -> fn64_runtime::PiDeviceAddress {
    let upper = handle_gpr >> 32;
    let handle_vram = handle_gpr as u32;
    if (upper != 0 && upper != u32::MAX as u64)
        || !(0x8000_0000..0xc000_0000).contains(&handle_vram)
        || !handle_vram.is_multiple_of(4)
    {
        trap_epi_handle(
            shim,
            format_args!(
                "OSPiHandle pointer {handle_gpr:#018x} is not an aligned zero/sign-extended KSEG0/KSEG1 address"
            ),
        );
    }
    let handle_offset = handle_vram & 0x1fff_ffff;
    let public_end = handle_offset
        .checked_add(20)
        .expect("OSPiHandle public range overflow");
    if public_end > fn64_runtime::rdram::DEFAULT_RDRAM_SIZE as u32 {
        trap_epi_handle(
            shim,
            format_args!(
                "OSPiHandle pointer {handle_gpr:#018x} maps outside physical RDRAM: {handle_offset:#010x}..{public_end:#010x}"
            ),
        );
    }

    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    let base = RdramAddr::from_gpr(handle_gpr);
    let handle = EpiHandle {
        device_type: unsafe { storage.read_u8(base.checked_add(4).unwrap()) },
        timing: fn64_runtime::PiDomainTiming {
            latency: unsafe { storage.read_u8(base.checked_add(5).unwrap()) },
            page_size: unsafe { storage.read_u8(base.checked_add(6).unwrap()) },
            release: unsafe { storage.read_u8(base.checked_add(7).unwrap()) },
            pulse_width: unsafe { storage.read_u8(base.checked_add(8).unwrap()) },
        },
        domain: match unsafe { storage.read_u8(base.checked_add(9).unwrap()) } {
            PI_DOMAIN1 => fn64_runtime::PiDomain::Domain1,
            PI_DOMAIN2 => fn64_runtime::PiDomain::Domain2,
            value => trap_epi_handle(shim, format_args!("OSPiHandle has invalid domain {value}")),
        },
        base_address: unsafe { storage.read_u32(base.checked_add(12).unwrap()) },
    };
    if handle.device_type > DEVICE_TYPE_SRAM && handle.device_type != DEVICE_TYPE_FLASH {
        trap_epi_handle(
            shim,
            format_args!("OSPiHandle has invalid device type {}", handle.device_type),
        );
    }
    if handle.timing.page_size > 0x0f || handle.timing.release > 0x03 {
        trap_epi_handle(
            shim,
            format_args!(
                "OSPiHandle timing fields exceed PI register width: pageSize={:#04x}, relDuration={:#04x}",
                handle.timing.page_size, handle.timing.release
            ),
        );
    }
    let physical_base = epi_physical_base(shim, handle.base_address);
    let mapped_domain = epi_domain_for_address(shim, physical_base);
    if mapped_domain != handle.domain {
        trap_epi_handle(
            shim,
            format_args!(
                "OSPiHandle domain {:?} disagrees with base address {:#010x} ({mapped_domain:?})",
                handle.domain, handle.base_address
            ),
        );
    }
    let device_address = handle.base_address | dev_addr;
    let physical = epi_physical_base(shim, device_address);
    if epi_domain_for_address(shim, physical) != handle.domain {
        trap_epi_handle(
            shim,
            format_args!(
                "OSPiHandle base {:#010x} OR device address {dev_addr:#010x} escapes {:?}",
                handle.base_address, handle.domain
            ),
        );
    }
    with_host(|host| {
        host.device_fabric
            .set_pi_domain_timing(handle.domain, handle.timing)
    });

    if PI_DOM1_ADDR2.contains(&physical) {
        if handle.device_type != DEVICE_TYPE_CART {
            trap_epi_handle(
                shim,
                format_args!(
                    "OSPiHandle type {} cannot use the Game Pak ROM address space",
                    handle.device_type
                ),
            );
        }
        fn64_runtime::PiDeviceAddress::RomOffset(physical - 0x1000_0000)
    } else if PI_DOM2_ADDR2.contains(&physical) {
        if !matches!(handle.device_type, DEVICE_TYPE_SRAM | DEVICE_TYPE_FLASH) {
            trap_epi_handle(
                shim,
                format_args!(
                    "OSPiHandle type {} cannot use the SRAM/FlashRAM address space",
                    handle.device_type
                ),
            );
        }
        fn64_runtime::PiDeviceAddress::SramOffset(physical - 0x0800_0000)
    } else if PI_DOM1_ADDR3.contains(&physical) {
        if handle.device_type != DEVICE_TYPE_CART {
            trap_epi_handle(
                shim,
                format_args!(
                    "OSPiHandle type {} cannot use PI domain-1 address 3 space",
                    handle.device_type
                ),
            );
        }
        fn64_runtime::PiDeviceAddress::Dom1Addr3Offset(
            physical - fn64_runtime::rom::PI_DOM1_ADDR3_BASE,
        )
    } else {
        trap_epi_handle(
            shim,
            format_args!(
                "OSPiHandle selects documented PI device space {physical:#010x}, but no backing device is attached for that space"
            ),
        )
    }
}

/// Decode the cartridge address a handle-free libultra PI call reaches.
/// `osPiStartDma`, `osPiReadIo` and their raw forms take no `OSPiHandle`; the
/// PI manager programs `PI_CART_ADDR` with `(osRomBase | devAddr) & 0x1fffffff`
/// (measured in a retail `osPiRawStartDma`: `lw osRomBase; or devAddr; and
/// 0x1fffffff; sw PI_CART_ADDR`). Callers therefore pass either a ROM offset
/// or a full KSEG1 cartridge address and reach the same byte.
///
/// # Safety
/// `rdram` must point at guest storage that includes the IPL boot globals.
pub(crate) unsafe fn resolve_rom_base_device_address(
    rdram: *mut u8,
    dev_addr: u32,
    shim: &str,
) -> fn64_runtime::PiDeviceAddress {
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    let rom_base = unsafe { storage.read_u32(fn64_runtime::OS_ROM_BASE_ADDR) };
    if !(KSEG1_BASE..KSEG1_END).contains(&rom_base) {
        trap_epi_handle(
            shim,
            format_args!(
                "osRomBase is {rom_base:#010x}, not a KSEG1 cartridge address; the IPL boot \
                 globals were not installed before a handle-free PI call"
            ),
        );
    }
    let physical = (rom_base | dev_addr) & 0x1fff_ffff;
    if PI_DOM1_ADDR2.contains(&physical) {
        fn64_runtime::PiDeviceAddress::RomOffset(physical - *PI_DOM1_ADDR2.start())
    } else if PI_DOM1_ADDR3.contains(&physical) {
        fn64_runtime::PiDeviceAddress::Dom1Addr3Offset(
            physical - fn64_runtime::rom::PI_DOM1_ADDR3_BASE,
        )
    } else {
        trap_epi_handle(
            shim,
            format_args!(
                "osRomBase {rom_base:#010x} | devAddr {dev_addr:#010x} selects PI physical \
                 {physical:#010x}, which has no attached device"
            ),
        )
    }
}

/// Write the public portion of an `OSPiHandle` from typed device state. The
/// base address is the public uncached KSEG1 form used by Chapter 27's SRAM
/// acquisition example, not a raw PI physical address.
/// Acquisition shims share this constructor so Cart ROM and 64DD handles
/// cannot drift in field layout or timing-register authority.
///
/// # Safety
/// `rdram` must contain writable storage for the complete public handle.
pub(crate) unsafe fn write_epi_handle(
    rdram: *mut u8,
    handle_vram: u32,
    device_type: u8,
    domain: fn64_runtime::PiDomain,
    timing: fn64_runtime::PiDomainTiming,
    base_address: u32,
) {
    assert!(
        (0x8000_0000..0xc000_0000).contains(&handle_vram) && handle_vram.is_multiple_of(4),
        "OSPiHandle storage must be an aligned KSEG0/KSEG1 address, got {handle_vram:#010x}"
    );
    assert!(
        device_type <= DEVICE_TYPE_SRAM,
        "OSPiHandle device type {device_type} exceeds the public range"
    );
    assert!(
        timing.page_size <= 0x0f && timing.release <= 0x03,
        "OSPiHandle timing exceeds PI register width"
    );
    assert_eq!(
        epi_domain_for_address(
            "write_epi_handle",
            epi_physical_base("write_epi_handle", base_address),
        ),
        domain,
        "OSPiHandle domain disagrees with its public base address"
    );
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    let base = RdramAddr::from_gpr(handle_vram as u64);
    unsafe {
        storage.write_u32(base, 0);
        storage.write_u8(base.checked_add(4).unwrap(), device_type);
        storage.write_u8(base.checked_add(5).unwrap(), timing.latency);
        storage.write_u8(base.checked_add(6).unwrap(), timing.page_size);
        storage.write_u8(base.checked_add(7).unwrap(), timing.release);
        storage.write_u8(base.checked_add(8).unwrap(), timing.pulse_width);
        storage.write_u8(
            base.checked_add(9).unwrap(),
            match domain {
                fn64_runtime::PiDomain::Domain1 => PI_DOMAIN1,
                fn64_runtime::PiDomain::Domain2 => PI_DOMAIN2,
            },
        );
        storage.write_u16(base.checked_add(10).unwrap(), 0);
        storage.write_u32(base.checked_add(12).unwrap(), base_address);
        storage.write_u32(base.checked_add(16).unwrap(), 0);
    }
}

/// Install a 64DD-register handle configuration. This does not fabricate a
/// mounted disk; it makes the public EPI device description available to a
/// host that also supplies the general 64DD device path.
pub fn configure_leo_disk(config: LeoDiskConfig) {
    assert!(
        (0x8000_0000..0xC000_0000).contains(&config.handle_vram),
        "64DD OSPiHandle must be a KSEG0/KSEG1 guest address, got {:#010x}",
        config.handle_vram
    );
    assert!(
        config.handle_vram.is_multiple_of(4),
        "64DD OSPiHandle must be word-aligned, got {:#010x}",
        config.handle_vram
    );
    assert!(
        config.page_size <= 0xF,
        "PI page-size field exceeds four bits"
    );
    assert!(config.release <= 0x3, "PI release field exceeds two bits");
    with_host(|host| host.leo_disk = Some(config));
}

/// Flush and sync the installed save-backing store, if any. Called on clean
/// shutdown and before process relaunch so writes are durable on disk.
pub fn flush_save() -> std::io::Result<()> {
    with_host(|host| host.device_fabric.pi_dma_mut().flush_save())
}

/// Register the game's save-backing store (SRAM/EEPROM/Flash) the domain-2
/// PI-DMA path routes to -- `fn64-shell`/the harness supplies an
/// `InMemorySaveStorage`/`FileSaveStorage` sized for the game's save device
/// (OoT: `SaveType::SramBanked`, 32 KiB). Must be called after `load_rom`
/// (the `PiDma` engine must exist) and before any domain-2 (SRAM) DMA. A
/// domain-2 DMA with no save registered is a loud trap, not a silent ROM
/// read past its end (see `PiDma::set_save`).
pub fn set_save(save: Box<dyn fn64_runtime::SaveStorage>) {
    with_host(|host| {
        assert!(
            host.rom_installed,
            "set_save: no ROM installed -- call fn64_abi::load_rom(bytes) before installing save storage"
        );
        host.save_operations
            .extend(host.device_fabric.pi_dma_mut().take_save_operations());
        host.device_fabric.pi_dma_mut().set_save(save);
        host.cartridge_save = CartridgeSaveEvidenceSnapshot::Unidentified;
        host.deferred_dom2_probe = DeferredSaveProbeProgress::default();
        crate::si::clear_deferred_eeprom_resolver();
        clear_deferred_dom2_save_resolver();
    });
}

/// Install cartridge save storage with an exact closed hardware identity.
///
/// The type excludes Controller Pak by construction. Storage length is
/// checked before ownership moves into the PI engine, preventing an EEPROM,
/// SRAM, or Flash declaration from labeling a differently sized device.
pub fn set_cartridge_save(save_type: CartridgeSaveType, save: Box<dyn fn64_runtime::SaveStorage>) {
    assert_eq!(
        save.len(),
        save_type.byte_len(),
        "cartridge save storage length does not match {save_type:?}"
    );
    with_host(|host| {
        assert!(
            host.rom_installed,
            "set_cartridge_save: no ROM installed -- call fn64_abi::load_rom(bytes) before installing save storage"
        );
        host.save_operations
            .extend(host.device_fabric.pi_dma_mut().take_save_operations());
        host.device_fabric.pi_dma_mut().set_save(save);
        host.cartridge_save = CartridgeSaveEvidenceSnapshot::Configured(save_type);
        host.deferred_dom2_probe = DeferredSaveProbeProgress::default();
        crate::si::clear_deferred_eeprom_resolver();
        clear_deferred_dom2_save_resolver();
    });
}

/// Assert that this cartridge has no mounted save hardware.
///
/// This does not remove a device. Calling it after any save installation is a
/// host configuration error and traps rather than relabeling live storage.
pub fn configure_no_cartridge_save() {
    with_host(|host| {
        assert!(
            host.rom_installed,
            "configure_no_cartridge_save: no ROM installed"
        );
        assert!(
            host.device_fabric
                .pi_dma_mut()
                .save_snapshot_bytes()
                .is_none(),
            "configure_no_cartridge_save cannot relabel installed save storage"
        );
        host.cartridge_save = CartridgeSaveEvidenceSnapshot::NoCartridgeSave;
        host.deferred_dom2_probe = DeferredSaveProbeProgress::default();
        crate::si::clear_deferred_eeprom_resolver();
        clear_deferred_dom2_save_resolver();
    });
}

/// Simulation-owned eligibility state for deferred runtime save-chip probing.
///
/// Serialized in save states alongside `DeviceFabric::completed_rom_to_rdram_dmas`
/// so a capture -> probe -> restore cycle never retains future probe history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeferredSaveProbeProgress {
    pub(crate) last_rom_dma_generation: Option<u64>,
    pub(crate) last_scan_at: Option<Cycles>,
    pub(crate) scans: u8,
}

impl DeferredSaveProbeProgress {
    pub(crate) const MAX_TIME_SCANS: u8 = 4;

    pub(crate) fn should_scan(self, now: Cycles, rom_dma_generation: u64) -> bool {
        if self.last_rom_dma_generation != Some(rom_dma_generation) {
            return true;
        }
        self.scans < Self::MAX_TIME_SCANS
            && self
                .last_scan_at
                .is_some_and(|t| now.get().saturating_sub(t.get()) >= fn64_runtime::CPU_CLOCK_HZ)
    }

    pub(crate) fn record_scan(&mut self, now: Cycles, rom_dma_generation: u64) {
        self.last_rom_dma_generation = Some(rom_dma_generation);
        self.last_scan_at = Some(now);
        self.scans = self.scans.saturating_add(1);
    }
}

type DeferredDom2SaveResolverFn = Box<
    dyn FnMut(&[u32]) -> Option<(CartridgeSaveType, Box<dyn fn64_runtime::SaveStorage>)>,
>;

thread_local! {
    static DEFERRED_DOM2_SAVE_RESOLVER: std::cell::RefCell<Option<DeferredDom2SaveResolverFn>> =
        const { std::cell::RefCell::new(None) };
}

/// Register a deterministic runtime PI Domain-2 save-chip resolver for boots
/// whose static boot bank contained no save driver (`NoBootBankSaveDriver`,
/// e.g. compressed or dynamically relocated overlay engines).
///
/// The callback runs only on a PI Domain-2 Address-2 (`0x0800_0000`) DMA or
/// direct MMIO/EPI access while no cartridge save chip is mounted, receives
/// big-endian MIPS words from populated live RDRAM starting at physical
/// `0x0000_0000` (`0x8000_0000`), and is disarmed once an `SramBanked` or
/// `FlashRam` chip is attached or when the session resets. Explicit `None`
/// overrides and Advanced Homebrew headers never install this.
pub fn set_deferred_dom2_save_resolver(
    resolver: impl FnMut(&[u32]) -> Option<(CartridgeSaveType, Box<dyn fn64_runtime::SaveStorage>)>
        + 'static,
) {
    DEFERRED_DOM2_SAVE_RESOLVER.with_borrow_mut(|slot| {
        *slot = Some(Box::new(resolver));
    });
    with_host(|host| host.deferred_dom2_probe = DeferredSaveProbeProgress::default());
}

pub(crate) fn clear_deferred_dom2_save_resolver() {
    DEFERRED_DOM2_SAVE_RESOLVER.with_borrow_mut(|slot| *slot = None);
}

#[inline]
pub(crate) fn has_deferred_dom2_save_resolver() -> bool {
    DEFERRED_DOM2_SAVE_RESOLVER.with_borrow(Option::is_some)
}

pub(crate) fn try_resolve_deferred_dom2_save(rdram_override: Option<(*const u8, usize)>) {
    if !has_deferred_dom2_save_resolver() {
        return;
    }
    let probe = with_host(|host| {
        if !host.rom_installed
            || host.cartridge_save != CartridgeSaveEvidenceSnapshot::NoCartridgeSave
            || host.device_fabric.pi_dma().save_len().is_some()
        {
            return None;
        }
        let now = Cycles::new(host.device_fabric.now().get());
        let rom_dma_generation = host.device_fabric.completed_rom_to_rdram_dmas();
        if !host.deferred_dom2_probe.should_scan(now, rom_dma_generation) {
            return None;
        }
        let rdram = (!host.runtime_rdram.is_null() && host.runtime_rdram_len >= 4)
            .then_some((host.runtime_rdram as *const u8, host.runtime_rdram_len))
            .or_else(|| rdram_override.filter(|(ptr, len)| !ptr.is_null() && *len >= 4))?;
        Some((rdram, now, rom_dma_generation))
    });
    let Some(((rdram_ptr, rdram_len), now, rom_dma_generation)) = probe else {
        return;
    };

    // SAFETY: `rdram_ptr` comes from live guest RDRAM on the single emulation
    // thread while guest execution is paused inside the PI/MMIO handler.
    let words = unsafe { crate::si::read_populated_rdram_words(rdram_ptr, rdram_len) };

    let resolved = DEFERRED_DOM2_SAVE_RESOLVER.with_borrow_mut(|slot| {
        let resolver = slot.as_mut()?;
        let outcome = resolver(&words);
        if outcome.is_some() {
            *slot = None;
        }
        outcome
    });

    with_host(|host| {
        host.deferred_dom2_probe.record_scan(now, rom_dma_generation);
    });

    if let Some((save_type, storage)) = resolved {
        // host-invariant: deferred PI Domain-2 resolver only constructs SRAM or FlashRAM storage
        assert!(
            matches!(
                save_type,
                CartridgeSaveType::SramBanked | CartridgeSaveType::FlashRam
            ),
            "deferred PI Domain-2 save resolver returned non-Domain-2 save type {save_type:?}"
        );
        // host-invariant: deferred Domain-2 storage is created with exact device capacity
        assert_eq!(
            storage.len(),
            save_type.byte_len(),
            "deferred PI Domain-2 save storage length does not match {save_type:?}"
        );
        with_host(|host| {
            host.save_operations
                .extend(host.device_fabric.pi_dma_mut().take_save_operations());
            host.device_fabric.pi_dma_mut().set_save(storage);
            host.cartridge_save = CartridgeSaveEvidenceSnapshot::Configured(save_type);
        });
        crate::si::clear_deferred_eeprom_resolver();
    }
}

pub(crate) fn with_pi_dma<R>(shim: &str, f: impl FnOnce(&mut PiDma<InMemoryRom>) -> R) -> R {
    with_host(|host| {
        if !host.rom_installed {
            panic!(
                "{shim}: no ROM installed -- call fn64_abi::load_rom(bytes) before any PI/EPI \
                 DMA shim runs (see that function's doc comment; this crate never ships game \
                 content, so there is no default ROM to fall back to)"
            )
        }
        host.save_operations
            .extend(host.device_fabric.pi_dma_mut().take_save_operations());
        let result = f(host.device_fabric.pi_dma_mut());
        host.save_operations
            .extend(host.device_fabric.pi_dma_mut().take_save_operations());
        result
    })
}

pub(crate) fn start_timed_pi_dma(
    rdram: *mut u8,
    rdram_len: usize,
    request: PiDmaRequest,
    owner: PendingPiCompletionOwner,
    shim: &str,
) -> Result<(), DeviceFault> {
    // Cached: this sits on the per-chunk PI DMA hot path -- an uncached
    // getenv per 0x200-byte chunk dominated wall time on multi-megabyte
    // overlay streams (lldb-confirmed, BOOT-NOTES-WM2000.md part 7).
    static TRACE_PI_DMA: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *TRACE_PI_DMA.get_or_init(|| crate::diag_env::diag_env_present("FN64_TRACE_PI_DMA")) {
        let thread = crate::current_thread_id("FN64_TRACE_PI_DMA");
        eprintln!(
            "[fn64-abi/pi] thread={thread} {shim} {:?} device={:?} dram={:#010x} len={:#x} \
             owner={owner:?}",
            request.direction,
            request.device,
            request.dram_addr.offset(),
            request.len
        );
    }
    if request.len > 0 && crate::has_gpu_resident_ranges() {
        let start = request.dram_addr.offset();
        let end = request
            .rdram_end()
            .expect("PI DMA RDRAM range end overflow");
        let range = fn64_render::ir::PhysicalRange::try_new(start, end)
            .expect("validated nonzero PI DMA RDRAM span must form a valid PhysicalRange");
        match request.direction {
            DmaDirection::FromRdram => {
                let _ = crate::sync_gpu_resident_rdram_range(range);
            }
            DmaDirection::ToRdram => {
                crate::sync_and_invalidate_gpu_resident_rdram_range(range);
            }
        }
    }
    if matches!(request.device, fn64_runtime::PiDeviceAddress::SramOffset(_))
        && has_deferred_dom2_save_resolver()
    {
        try_resolve_deferred_dom2_save(Some((rdram as *const u8, rdram_len)));
    }
    let result = with_host(|host| {
        if matches!(
            (request.direction, request.device),
            (
                DmaDirection::FromRdram,
                fn64_runtime::PiDeviceAddress::RomOffset(_)
            )
        ) {
            return Err(DeviceFault::PiTransfer(PiDmaError::ReadOnlyDevice {
                device: request.device,
            }));
        }
        if !host.rom_installed {
            panic!(
                "{shim}: no ROM installed -- call fn64_abi::load_rom(bytes) before any PI/EPI DMA"
            )
        }
        if request.len == 0 {
            return Err(DeviceFault::ZeroLengthPiDma);
        }

        let pending = PendingPiCompletion {
            request,
            rdram,
            rdram_len,
            owner,
            bytes_committed: true,
        };
        // Interleaving closed here: thread A starts a managed PI transfer and
        // blocks on its completion queue; before that deadline, thread B
        // submits another managed transfer. The PI manager must accept B and
        // serialize it behind A. Returning raw `PiBusy` to B makes DmaMgr
        // report a completed-but-truncated multi-chunk load to its client.
        let head_of_queue = host.pending_pi_completions.is_empty();
        if head_of_queue {
            host.device_fabric.start_pi_dma(request)?;
        }
        // Land the bytes now, whether this transfer heads the queue or waits
        // behind others; only the completion message/interrupt rides the
        // modeled latency. Hardware drains a whole burst of these transfers
        // in microseconds, and drivers (WM2000's audio sample streamer) race
        // the completion queue: they issue a burst of fills and dispatch the
        // RSP task immediately, counting on the bytes being there.
        assert!(!rdram.is_null(), "PI DMA with a null RDRAM pointer");
        #[cfg(feature = "recomp-rs")]
        fn64_cpu_runtime::runtime::RdramOwner::assert_publisher(rdram);
        let mut committed = notify_committed_dma_write;
        // SAFETY: same contract as advance_device_time_step's adapter --
        // the shim caller owns this live RDRAM allocation and no second
        // `&mut [u8]` is manufactured while recompiled code is suspended.
        let mut view = unsafe {
            fn64_runtime::ProcessDmaMemory::from_raw_parts(rdram, rdram_len, &mut committed)
        };
        let mut dom2_handler = crate::save::FlashDom2DmaHandler::new(&mut host.flash);
        if head_of_queue {
            host.device_fabric
                .commit_admitted_pi_dma_bytes_with_dom2_handler(&mut view, &mut dom2_handler)?;
        } else {
            // Queued transfer: the fabric has not admitted it yet, so move
            // the bytes through the PI device directly. The dequeue path
            // sees bytes_committed and marks the admitted transfer as
            // precommitted instead of copying again.
            host.device_fabric
                .commit_queued_pi_dma_bytes_with_dom2_handler(
                    &mut view,
                    request,
                    &mut dom2_handler,
                )?;
        }
        host.pending_pi_completions.push_back(pending);
        Ok(())
    });
    #[cfg(feature = "recomp-rs")]
    if result.is_ok() {
        crate::recompiled::process_live_executable_writes_from_host();
    }
    if matches!(result, Err(DeviceFault::PiBusy)) {
        // Charge outside the HostState borrow so the checkpoint may advance
        // virtual time and commit the in-flight transfer before the retry.
        crate::charge_guest_device_busy_retry();
    }
    result
}

/// Execute one raw PI transfer through the single ROM/save engine. This is
/// the convergence point for unmanaged EPI now and for the DeviceFabric
/// migration of managed requests.
pub(crate) fn start_raw_pi_dma(
    rdram: *mut u8,
    direction: DmaDirection,
    dram_addr: RdramAddr,
    device: fn64_runtime::PiDeviceAddress,
    len: u32,
    shim: &str,
) -> bool {
    assert!(
        device.offset().is_multiple_of(2),
        "{shim}: PI device address {device:?} is not 2-byte aligned"
    );
    assert!(
        dram_addr.offset().is_multiple_of(8),
        "{shim}: RDRAM address {:#010x} is not 8-byte aligned",
        dram_addr.offset()
    );
    assert!(
        len != 0 && len.is_multiple_of(2) && len <= 0x0100_0000,
        "{shim}: PI length {len:#x} must be a nonzero multiple of 2 no larger than 16 MiB"
    );

    let logical_end = usize::try_from(
        dram_addr
            .offset()
            .checked_add(len)
            .expect("PI DMA RDRAM range overflow"),
    )
    .expect("PI DMA RDRAM extent exceeds usize");
    let rdram_len = logical_end
        .checked_add(3)
        .expect("PI DMA RDRAM storage extent overflow")
        & !3;
    start_timed_pi_dma(
        rdram,
        rdram_len,
        PiDmaRequest {
            direction,
            dram_addr,
            device,
            len,
        },
        PendingPiCompletionOwner::RawOsEvent,
        shim,
    )
    .is_ok()
}

#[inline]
pub(crate) fn live_device_mmio_addr(vaddr: u64, write: bool) -> Option<MmioAddr> {
    let upper = vaddr >> 32;
    if upper != 0 && upper != u32::MAX as u64 {
        return None;
    }
    let addr = MmioAddr::new(vaddr as u32).get();
    let live = match addr >> 20 {
        0xA40 => {
            (0xA400_0000..0xA400_2000).contains(&addr)
                || matches!(
                    addr,
                    0xA404_0000
                        | 0xA404_0004
                        | 0xA404_0008
                        | 0xA404_000C
                        | 0xA404_0010
                        | 0xA404_0014
                        | 0xA404_0018
                        | 0xA404_001C
                        | 0xA408_0000
                        | 0xA408_0004
                )
        }
        0xA41 => {
            if write {
                matches!(addr, 0xA410_0000 | 0xA410_0004 | 0xA410_000C)
                    || fn64_runtime::mmio::ignores_register_write(addr)
            } else {
                matches!(
                    addr,
                    0xA410_0000
                        | 0xA410_0004
                        | 0xA410_0008
                        | 0xA410_000C
                        // Performance counters (clock/cmd/pipe/tmem) -- readable so the
                        // STATUS counter-clear commands are observable over raw MMIO.
                        | 0xA410_0010
                        | 0xA410_0014
                        | 0xA410_0018
                        | 0xA410_001C
                )
            }
        }
        0xA42 => matches!(addr, 0xA420_0000 | 0xA420_0004 | 0xA420_0008 | 0xA420_000C),
        0xA43 => {
            if write {
                addr == 0xA430_000C || fn64_runtime::mmio::ignores_register_write(addr)
            } else {
                matches!(addr, 0xA430_0008 | 0xA430_000C)
                    || fn64_runtime::mmio::board_register(addr).is_some()
            }
        }
        0xA44 => {
            (VI_MMIO_BASE..VI_MMIO_END).contains(&addr)
                || matches!(addr, 0xA440_0038 | 0xA440_003C)
        }
        0xA45 => matches!(
            addr,
            0xA450_0000
                | 0xA450_0004
                | 0xA450_0008
                | 0xA450_000C
                | 0xA450_0010
                | 0xA450_0014
        ),
        0xA46 => {
            if write {
                (0xA460_0000..=0xA460_0030).contains(&addr)
                    || fn64_runtime::mmio::ignores_register_write(addr)
            } else {
                matches!(
                    addr,
                    0xA460_0000
                        | 0xA460_0004
                        | 0xA460_0008
                        | 0xA460_000C
                        | 0xA460_0010
                        | 0xA460_0014
                        | 0xA460_0018
                        | 0xA460_001C
                        | 0xA460_0020
                        | 0xA460_0024
                        | 0xA460_0028
                        | 0xA460_002C
                        | 0xA460_0030
                        | 0xA460_0034
                        | 0xA460_0038
                )
            }
        }
        0xA47 => {
            if write {
                fn64_runtime::mmio::ignores_register_write(addr)
            } else {
                fn64_runtime::mmio::board_register(addr).is_some()
            }
        }
        0xA48 => matches!(
            addr,
            0xA480_0000
                | 0xA480_0004
                | 0xA480_0008
                | 0xA480_0010
                | 0xA480_0014
                | SI_STATUS_REG
        ),
        _ => {
            if write {
                fn64_runtime::mmio::ignores_register_write(addr)
            } else {
                fn64_runtime::mmio::board_register(addr).is_some()
            }
        }
    };
    live.then(|| MmioAddr::new(addr))
}

/// Sample the level-sensitive RCP interrupt output presented to CPU IP2.
#[cfg(any(test, feature = "recomp-rs"))]
pub(crate) fn cpu_interrupt_pending() -> bool {
    with_host(|host| host.device_fabric.cpu_interrupt_pending())
}

/// Replace the six physical MI gates without dispatching a retained
/// HostKernel occurrence. Scheduler restoration uses this half while the
/// selected logical thread is installed but before its coroutine resumes. The
/// CPU IP2 mask remains separate in the running context's Status register.
pub(crate) fn latch_mi_interrupt_mask(mask: u32) {
    with_host(|host| {
        let fabric = &mut host.device_fabric;
        for source in [
            fn64_runtime::InterruptSource::Sp,
            fn64_runtime::InterruptSource::Si,
            fn64_runtime::InterruptSource::Ai,
            fn64_runtime::InterruptSource::Vi,
            fn64_runtime::InterruptSource::Pi,
            fn64_runtime::InterruptSource::Dp,
        ] {
            fabric.set_interrupt_mask(source, mask & source.bit() != 0);
        }
        if crate::boot_probe_enabled() {
            let snapshot = fabric.snapshot();
            eprintln!(
                "[boot-probe] MI mask set requested={mask:#04x} latched={:#04x} pending={:#04x}",
                snapshot.mi_mask, snapshot.mi_pending
            );
        }
    });
}

pub(crate) fn set_mi_interrupt_mask(mask: u32) {
    latch_mi_interrupt_mask(mask);
}

pub(crate) fn raise_device_interrupt(source: fn64_runtime::InterruptSource) {
    with_host(|host| host.device_fabric.raise_interrupt(source));
}

pub(crate) fn clear_device_interrupt(source: fn64_runtime::InterruptSource) {
    with_host(|host| host.device_fabric.clear_interrupt(source));
}

pub(crate) fn apply_live_ai_write_effect(
    rdram: *mut u8,
    effect: fn64_runtime::DeviceMmioWriteEffect,
) {
    match effect {
        fn64_runtime::DeviceMmioWriteEffect::None => {}
        fn64_runtime::DeviceMmioWriteEffect::AiFrequencyChanged {
            sample_rate_hz,
            affected_dma_ids,
        } => {
            let sample_period = with_host(|host| host.device_fabric.ai_sample_period())
                .unwrap_or_else(|error| {
                    panic!("accepted AI frequency has no exact period: {error}")
                });
            assert_eq!(
                sample_period.floor_hz(),
                sample_rate_hz,
                "AI frequency effect and exact device period disagree"
            );
            crate::task_dispatch::notify_audio_sample_period(sample_period);
            for id in affected_dma_ids.into_iter().flatten() {
                crate::task_dispatch::notify_audio_dma_retimed(id);
            }
        }
        fn64_runtime::DeviceMmioWriteEffect::AiDmaAccepted(admission) => {
            let request = admission.request;
            assert_ne!(
                request.len, 0,
                "zero-length AI FIFO slot must not emit a host PCM admission effect"
            );
            if crate::boot_probe_enabled() {
                use std::sync::atomic::{AtomicU32, Ordering};
                static CALLS: AtomicU32 = AtomicU32::new(0);
                let n = CALLS.fetch_add(1, Ordering::Relaxed);
                if n < 6 || n.is_multiple_of(2048) {
                    eprintln!(
                        "[boot-probe] live AI DMA #{n} len={:#x} rate={}Hz",
                        request.len, request.sample_rate_hz
                    );
                }
            }
            // Host audio is optional. Once a shell/harness registers a bound,
            // both raw and libultra submissions deliver the exact accepted
            // fabric request; an absent consumer does not weaken device state.
            if crate::task_dispatch::AUDIO_RDRAM_LEN.with(Cell::get) != 0 {
                assert!(
                    !rdram.is_null(),
                    "AI DMA reached a registered audio backend without process RDRAM"
                );
                unsafe {
                    crate::task_dispatch::deliver_ai_buffer(
                        rdram,
                        request.dram_addr.offset() as usize,
                        request.len as usize,
                        Some(admission.id),
                    )
                };
            }
            if let Some(start) = admission.start {
                with_host(|host| crate::ai_stages::note_ai_started(host, start.id));
                crate::task_dispatch::notify_audio_dma_started(start);
            }
        }
        fn64_runtime::DeviceMmioWriteEffect::AiDmaStarted(start) => {
            assert_ne!(
                start.request.len, 0,
                "zero-length AI FIFO slot must not emit a host PCM start effect"
            );
            with_host(|host| crate::ai_stages::note_ai_started(host, start.id));
            crate::task_dispatch::notify_audio_dma_started(start);
        }
        fn64_runtime::DeviceMmioWriteEffect::DpcSubmissionRequested { submission, .. } => {
            panic!(
                "AI register write unexpectedly produced DPC transaction token {}",
                submission.token
            )
        }
        fn64_runtime::DeviceMmioWriteEffect::RspStartRequested { pc } => {
            panic!("AI register write unexpectedly started the RSP at {pc:#06x}")
        }
    }
}

pub(crate) fn set_live_ai_rates(
    encoded_dac_rate: u32,
    encoded_bit_rate: u32,
) -> Result<(), DeviceFault> {
    let dac_effect = with_host(|host| {
        host.device_fabric
            .write_mmio(MmioAddr::new(0xA450_0010), encoded_dac_rate)
    })?;
    let bit_effect = with_host(|host| {
        host.device_fabric
            .write_mmio(MmioAddr::new(0xA450_0014), encoded_bit_rate)
    })?;
    apply_live_ai_write_effect(std::ptr::null_mut(), dac_effect);
    apply_live_ai_write_effect(std::ptr::null_mut(), bit_effect);
    Ok(())
}

/// Submit one libultra AI range through the same DRAM/LEN register transaction
/// as raw generated-C MMIO. The returned effect is a notification only: the
/// fabric has already enqueued the accepted request exactly once.
///
/// # Safety
/// `rdram` must be the process allocation registered for the active guest.
pub(crate) unsafe fn submit_live_ai_dma(
    rdram: *mut u8,
    dram_addr: u32,
    len: u32,
) -> Result<(), DeviceFault> {
    // The public shim reports a full two-slot FIFO without issuing either
    // register write. Raw MMIO ignores full-FIFO AI_DRAM_ADDR/AI_LEN writes
    // (matching ares/n64/ai/io.cpp), while this typed helper returns AiFull.
    if with_host(|host| host.device_fabric.ai_status()) & fn64_runtime::AI_STATUS_FULL != 0 {
        return Err(DeviceFault::AiFull);
    }
    let dram_effect = with_host(|host| {
        host.device_fabric
            .write_mmio(MmioAddr::new(0xA450_0000), dram_addr)
    })?;
    apply_live_ai_write_effect(rdram, dram_effect);
    let start_effect = with_host(|host| {
        host.device_fabric
            .write_mmio(MmioAddr::new(0xA450_0004), len)
    })?;
    apply_live_ai_write_effect(rdram, start_effect);
    Ok(())
}

fn read_live_si_dma_write_bytes(
    rdram: *mut u8,
    rdram_len: usize,
    request: fn64_runtime::SiDmaRequest,
) -> [u8; 64] {
    assert!(!rdram.is_null() && rdram_len.is_multiple_of(4));
    let count = request.installed_bytes(rdram_len);
    let mut bytes = [0; 64];
    // SAFETY: the registered allocation covers complete XOR-3 words.
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    for (index, byte) in bytes[..count].iter_mut().enumerate() {
        let logical = request.dram_addr.offset() + index as u32;
        // SAFETY: installed_bytes bounds the entire prefix by the allocation.
        *byte = unsafe { storage.read_u8(RdramAddr::from_offset(logical)) };
    }
    bytes
}

fn si_dma_rdram_range(
    request: fn64_runtime::SiDmaRequest,
    rdram_len: usize,
) -> Option<fn64_render::ir::PhysicalRange> {
    let count = request.installed_bytes(rdram_len);
    if count == 0 {
        return None;
    }
    let start = request.dram_addr.offset();
    let end = start.checked_add(u32::try_from(count).ok()?)?;
    fn64_render::ir::PhysicalRange::try_new(start, end).ok()
}

pub(crate) fn start_live_si_dma(
    request: fn64_runtime::SiDmaRequest,
    owner: PendingSiCompletionOwner,
) -> Result<(), DeviceFault> {
    assert!(
        matches!(
            request.kind,
            fn64_runtime::SiDmaKind::PifToDram | fn64_runtime::SiDmaKind::DramToPif
        ),
        "Controller Manager SI request {:?} must stage its frame through start_live_controller_si_dma",
        request.kind
    );
    let deferred_stage = with_host(|host| {
        host.device_fabric.start_si_dma(request)?;
        let deferred_stage = if request.kind == fn64_runtime::SiDmaKind::DramToPif {
            let PendingSiCompletionOwner::ProcessRdram { rdram, rdram_len } = owner else {
                panic!("DramToPif SI DMA requires ProcessRdram completion ownership");
            };
            if crate::has_gpu_resident_ranges() {
                Some((rdram, rdram_len))
            } else {
                let staged = read_live_si_dma_write_bytes(rdram, rdram_len, request);
                host.device_fabric.stage_pending_si_write(staged);
                None
            }
        } else {
            None
        };
        assert!(
            host.pending_si_completion.is_none(),
            "SI hardware accepted a request while prior completion ownership remained live"
        );
        host.pending_si_completion = Some(PendingSiCompletion { request, owner });
        Ok(deferred_stage)
    })?;
    if let Some((rdram, rdram_len)) = deferred_stage {
        if let Some(range) = si_dma_rdram_range(request, rdram_len) {
            let _ = crate::sync_gpu_resident_rdram_range(range);
        }
        let staged = read_live_si_dma_write_bytes(rdram, rdram_len, request);
        with_host(|host| host.device_fabric.stage_pending_si_write(staged));
    }
    Ok(())
}

pub(crate) fn start_live_controller_si_dma(
    request: fn64_runtime::SiDmaRequest,
    owner: PendingSiCompletionOwner,
    command: [u8; 64],
) -> Result<(), DeviceFault> {
    assert!(
        matches!(
            request.kind,
            fn64_runtime::SiDmaKind::ControllerQuery | fn64_runtime::SiDmaKind::ControllerRead
        ),
        "Controller Manager attempted to stage a non-controller SI request"
    );
    with_host(|host| {
        host.device_fabric.start_controller_si_dma(request, command)?;
        assert!(
            host.pending_si_completion.is_none(),
            "SI hardware accepted a request while prior completion ownership remained live"
        );
        host.pending_si_completion = Some(PendingSiCompletion { request, owner });
        Ok(())
    })
}

/// Start an RCP task whose SP work takes `rsp_cycles` RCP (62.5 MHz) cycles;
/// the fabric schedules its completion that many master cycles later
/// (`fn64_audio::rsp::rsp_cycles_to_master`, the one RSP-to-master conversion).
pub(crate) fn start_live_rcp_task_with_latency(
    plan: fn64_runtime::RcpTaskCompletionPlan,
    rsp_cycles: u64,
) -> Result<(), DeviceFault> {
    let latency = fn64_runtime::Cycles::new(fn64_audio::rsp::rsp_cycles_to_master(rsp_cycles));
    with_host(|host| host.device_fabric.start_rcp_task_with_latency(plan, latency))
}

pub(crate) fn begin_live_rcp_task() -> Result<(), DeviceFault> {
    with_host(|host| host.device_fabric.begin_rcp_task())
}

/// Publish what one slice of a begun RCP task writes to the signal bits, at
/// the cycles it issues them.
pub(crate) fn publish_live_sp_signals(
    rsp_cycles: u64,
    writes: &[fn64_runtime::device::SpSignalWrite],
) -> Result<(), DeviceFault> {
    let within = fn64_runtime::Cycles::new(fn64_audio::rsp::rsp_cycles_to_master(rsp_cycles));
    with_host(|host| host.device_fabric.publish_sp_signals(within, writes))
}

/// Finish a begun RCP task `rsp_cycles` RCP cycles from now.
pub(crate) fn finish_live_rcp_task(
    plan: fn64_runtime::RcpTaskCompletionPlan,
    rsp_cycles: u64,
) -> Result<(), DeviceFault> {
    let latency = fn64_runtime::Cycles::new(fn64_audio::rsp::rsp_cycles_to_master(rsp_cycles));
    with_host(|host| host.device_fabric.finish_rcp_task(plan, latency))
}

pub(crate) fn start_live_dp_full_sync() -> Result<fn64_runtime::DpFullSyncSchedule, DeviceFault> {
    // Public documentation defines the FullSync -> DP-interrupt relationship,
    // but not a cycle formula. Keep the existing one-cycle compatibility
    // policy explicit at this single host/device boundary.
    with_host(|host| {
        host.device_fabric
            .start_dp_full_sync(fn64_runtime::Cycles::new(1))
    })
}

/// Hand an RSP task batch to the renderer worker with optional strictly
/// increasing early per-target-run publication latencies (`0 < lat < latency`).
pub(crate) fn hand_off_live_dpc_batch_with_publications(
    first_token: u64,
    latency: fn64_runtime::Cycles,
    completion: fn64_runtime::DpcRetirementCompletion,
    publication_latencies: &[fn64_runtime::Cycles],
) -> Result<fn64_runtime::DpcRetirementTicket, DeviceFault> {
    with_host(|host| {
        host.device_fabric.hand_off_dpc_batch_with_publications(
            first_token,
            latency,
            completion,
            publication_latencies,
        )
    })
}

pub(crate) fn set_live_sp_pc(pc: u32) {
    with_host(|host| host.device_fabric.set_sp_pc(pc));
}

pub(crate) fn write_live_sp_status(command: u32) {
    with_host(|host| host.device_fabric.write_sp_status(command));
    if fn64_runtime::device::sp_status_command_sets_halt(command) {
        crate::task_dispatch::cancel_in_flight_sp_work_on_cpu_halt();
    }
    crate::task_dispatch::wake_rsp_poll_on_cpu_write();
}

pub(crate) fn live_sp_status() -> u32 {
    with_host(|host| host.device_fabric.sp_status())
}

pub(crate) fn live_sp_halt_wait() -> fn64_runtime::SpHaltWait {
    with_host(|host| host.device_fabric.sp_halt_wait())
}

pub(crate) fn live_vi_field() -> u32 {
    with_host(|host| host.device_fabric.vi_field())
}

/// Complete `osSpTaskLoad`'s two documented DMA-and-poll operations against
/// the process's existing RDRAM allocation.
///
/// # Safety
/// `rdram` must remain valid through the end of the task header and aligned
/// rspboot range, as required by the shim's public ABI contract.
pub(crate) unsafe fn admit_live_sp_task(
    rdram: *mut u8,
    task_addr: RdramAddr,
    header: fn64_runtime::OsTaskHeader,
    boot: &[u8],
) -> Result<(), DeviceFault> {
    let boot_size = header
        .ucode_boot_size
        .checked_add(7)
        .map(|size| size & !7)
        .unwrap_or(header.ucode_boot_size);
    let task_end = task_addr.offset() as usize + 64;
    let boot_start = ((header.ucode_boot & 0x1fff_ffff) & !7) as usize;
    let boot_end = boot_start
        .checked_add(boot_size as usize)
        .expect("osSpTaskLoad rspboot range overflow");
    let required_len = task_end.max(boot_end);
    let mut committed = notify_committed_dma_write;
    let view = unsafe {
        fn64_runtime::ProcessDmaMemory::from_raw_parts(rdram, required_len, &mut committed)
    };
    with_host(|host| {
        host.device_fabric
            .admit_sp_task_with_boot_image(&view, task_addr, header, boot)
    })
}

pub(crate) fn arm_live_vi(interval: u64) -> Result<(), DeviceFault> {
    with_host(|host| host.device_fabric.arm_vi(Cycles::new(interval)))
}

pub(crate) fn queue_live_vi_mode(registers: [u32; 14], fields: [[u32; 5]; 2]) {
    if crate::boot_probe_enabled() {
        eprintln!("[boot-probe] queued VI mode common={registers:08x?} fields={fields:08x?}");
    }
    let pending_vi_framebuffer =
        crate::with_executor(|exec| exec.vi().next_framebuffer.map(RdramAddr::offset));
    with_host(|host| {
        host.pending_vi_mode = Some(PendingViMode { registers, fields });
        // The public VI manager resets prior scale/special-feature overrides
        // when a new mode is queued. Later calls may mutate this mode image.
        host.pending_vi_control = None;
        host.pending_vi_x_scale = None;
        host.pending_vi_y_scale = None;
        if host.device_fabric.vi_field_interval().is_none() {
            super::timing::latch_pending_vi_mode_initial(host, pending_vi_framebuffer);
        }
    });
}

pub(crate) fn queue_live_vi_x_scale(scale: f32) {
    assert!(
        scale.is_finite() && (0.25..=1.0).contains(&scale),
        "osViSetXScale: scale {scale:?} is outside the public 0.25..=1.0 range"
    );
    with_host(|host| host.pending_vi_x_scale = Some(scale));
}

pub(crate) fn queue_live_vi_y_scale(scale: f32) {
    assert!(
        scale.is_finite() && (0.05..=1.0).contains(&scale),
        "osViSetYScale: scale {scale:?} is outside the public 0.05..=1.0 range"
    );
    with_host(|host| host.pending_vi_y_scale = Some(scale));
}

pub(crate) fn scaled_vi_register(base: u32, scale: f32) -> u32 {
    let coefficient = ((base & 0x0fff) as f32 * scale) as u32;
    (base & !0x0fff) | coefficient
}

pub(crate) fn queue_live_vi_special_features(commands: u32) {
    const KNOWN_COMMANDS: u32 = 0xff;
    assert_eq!(
        commands & !KNOWN_COMMANDS,
        0,
        "osViSetSpecialFeatures: unknown command bits {:#010x}",
        commands & !KNOWN_COMMANDS
    );

    fn apply(mut control: u32, commands: u32) -> u32 {
        for (on_command, off_command, control_bit) in [
            (0x01, 0x02, 1 << 3),
            (0x04, 0x08, 1 << 2),
            (0x10, 0x20, 1 << 4),
            (0x40, 0x80, 1 << 16),
        ] {
            if commands & on_command != 0 {
                control |= control_bit;
            }
            if commands & off_command != 0 {
                control &= !control_bit;
            }
        }
        control
    }

    with_host(|host| {
        if let Some(mode) = host.pending_vi_mode.as_mut() {
            mode.registers[0] = apply(mode.registers[0], commands);
        } else {
            let control = host.pending_vi_control.unwrap_or_else(|| {
                host.device_fabric
                    .read_mmio(MmioAddr::new(VI_MMIO_BASE))
                    .expect("VI_STATUS register is not mapped")
            });
            host.pending_vi_control = Some(apply(control, commands));
        }
    });
}

pub(crate) fn live_ai_status() -> u32 {
    with_host(|host| host.device_fabric.ai_status())
}

pub(crate) fn live_ai_length() -> u32 {
    with_host(|host| host.device_fabric.ai_length())
}

pub(crate) fn read_live_rcp_interrupt_mmio(vaddr: u64) -> Option<u32> {
    let addr = vaddr as u32;
    with_host(|host| {
        let fabric = &mut host.device_fabric;
        match addr {
            SI_STATUS_REG => {
                Some(u32::from(fabric.interrupt_pending(fn64_runtime::InterruptSource::Si)) << 12)
            }
            _ => None,
        }
    })
}

/// Overlay the authoritative AI/DPC register image onto legacy sparse backing.
/// Generated C and the block lane use the typed handlers directly; this keeps
/// old hosts which still mirror the sparse window from publishing stale
/// shadow values between coroutine resumes.
///
/// # Safety
/// `rdram` must cover `RDRAM_MMIO_WINDOW_END` bytes.
pub(crate) unsafe fn sync_live_ai_dpc_mmio_into_rdram(rdram: *mut u8) {
    let registers = [
        0xA410_0000u64,
        0xA410_0004,
        0xA410_0008,
        0xA410_000C,
        0xA410_0010,
        0xA410_0014,
        0xA410_0018,
        0xA410_001C,
        0xA450_0000,
        0xA450_0004,
        0xA450_0008,
        0xA450_000C,
        0xA450_0010,
        0xA450_0014,
    ];
    let values = registers.map(|vaddr| {
        read_live_device_mmio(vaddr)
            .unwrap_or_else(|| panic!("authoritative AI/DPC register {vaddr:#018X} is unmapped"))
    });
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
    for (vaddr, value) in registers.into_iter().zip(values) {
        unsafe { storage.write_u32(RdramAddr::from_gpr(vaddr), value) };
    }
}

fn write_raw_si_status(value: u32) {
    with_host(|host| {
        // The write erases the identity. Leaving its route queued would block
        // the next direct completion behind an occurrence that cannot be serviced.
        let fabric = &mut host.device_fabric;
        let pending = fabric.pending_interrupt_occurrence(fn64_runtime::InterruptSource::Si);
        require_no_mmio_write_effect(
            fabric.write_mmio(MmioAddr::new(SI_STATUS_REG), value),
            "raw SI_STATUS write failed",
        );
        if let Some(occurrence) = pending {
            let routes = &mut host.pending_host_interrupt_routes;
            if let Some(index) = routes
                .iter()
                .position(|route| route.occurrence == occurrence)
            {
                routes.remove(index);
            }
        }
    });
}

/// Apply interrupt set/acknowledgement side effects for raw RCP register
/// writes which remain backed by [`fn64_runtime::MmioSpace`]. Public `rcp.h`
/// defines SP status bits 3/4 as clear/set SP interrupt, MI mode bit 11 as
/// clear DP interrupt, and writes to VI_CURRENT, AI_STATUS, and SI_STATUS as
/// acknowledgements of their respective interrupt lines.
pub(crate) fn observe_live_interrupt_mmio(vaddr: u64, value: u32) {
    let addr = MmioAddr::new(vaddr as u32).get();
    match addr {
        0xA404_0010 => {
            match fn64_runtime::device::decode_exclusive_clear_set(
                value,
                fn64_runtime::device::SP_CLR_INTR,
                fn64_runtime::device::SP_SET_INTR,
            ) {
                Some(fn64_runtime::device::ExclusiveClearSetCommand::Clear) => {
                    clear_device_interrupt(fn64_runtime::InterruptSource::Sp);
                }
                Some(fn64_runtime::device::ExclusiveClearSetCommand::Set) => {
                    raise_device_interrupt(fn64_runtime::InterruptSource::Sp);
                }
                None => {}
            }
        }
        0xA430_0000 if value & (1 << 11) != 0 => {
            clear_device_interrupt(fn64_runtime::InterruptSource::Dp);
        }
        0xA440_0010 => clear_device_interrupt(fn64_runtime::InterruptSource::Vi),
        0xA450_000C => clear_device_interrupt(fn64_runtime::InterruptSource::Ai),
        SI_STATUS_REG => write_raw_si_status(value),
        _ => {}
    }
}

pub(crate) fn read_live_device_mmio(vaddr: u64) -> Option<u32> {
    let addr = live_device_mmio_addr(vaddr, false)?;
    let read = with_host(|host| host.device_fabric.read_mmio(addr));
    match read {
        Ok(value) => Some(value),
        Err(error) => crate::guest_crash::raise_guest_fault(
            "raw_mmio_read",
            format!("raw MMIO read failed: {error}"),
        ),
    }
}

#[inline]
fn note_external_rdram_writer() {
    #[cfg(feature = "recomp-rs")]
    fn64_cpu_runtime::note_external_rdram_writer();
}

#[doc(hidden)]
pub fn write_live_device_mmio(vaddr: u64, value: u32) -> bool {
    write_live_device_mmio_at(vaddr, value, Cycles::ZERO)
}

pub(crate) fn write_live_device_mmio_at(vaddr: u64, value: u32, elapsed: Cycles) -> bool {
    let Some(addr) = live_device_mmio_addr(vaddr, true) else {
        return false;
    };
    if addr.get() == SI_STATUS_REG {
        write_raw_si_status(value);
        return true;
    }
    let is_pi_dma_start = matches!(addr.get(), 0xA460_0008 | 0xA460_000C);
    if is_pi_dma_start
        && has_deferred_dom2_save_resolver()
        && with_host(|host| host.device_fabric.pi_cart_addr_is_dom2())
    {
        try_resolve_deferred_dom2_save(None);
    }
    let write_outcome = with_host(|host| -> Result<_, String> {
        let is_si_dma_start = matches!(addr.get(), 0xA480_0004 | 0xA480_0010);
        let is_sp_dma_start = matches!(addr.get(), 0xA404_0008 | 0xA404_000C);
        let is_host_memory_transaction_start = matches!(
            addr.get(),
            0xA410_0004 | 0xA460_0008 | 0xA460_000C | 0xA480_0004 | 0xA480_0010
        );
        if is_pi_dma_start && !host.rom_installed {
            return Err("raw MMIO PI DMA start has no installed cartridge ROM".to_owned());
        }
        let (rdram, rdram_len) = (host.runtime_rdram, host.runtime_rdram_len);
        if (is_pi_dma_start
            || is_si_dma_start
            || is_sp_dma_start
            || is_host_memory_transaction_start)
            && (rdram.is_null() || rdram_len == 0)
        {
            return Err(
                "raw MMIO device DMA start has no registered process RDRAM; boot through the typed runtime entrypoint first"
                    .to_owned(),
            );
        }
        let fabric = &mut host.device_fabric;
        let write_result = if is_pi_dma_start {
            let direction = if addr.get() == 0xA460_0008 {
                DmaDirection::FromRdram
            } else {
                DmaDirection::ToRdram
            };
            match fabric.write_pi_length_at(direction, value, rdram_len, elapsed) {
                Ok(None) => {
                    return Ok((
                        fn64_runtime::DeviceMmioWriteEffect::None,
                        rdram,
                        rdram_len,
                        None,
                        None,
                    ))
                }
                Ok(Some(_)) => Ok(fn64_runtime::DeviceMmioWriteEffect::None),
                Err(error) => Err(error),
            }
        } else {
            fabric.write_mmio_at(addr, value, elapsed)
        };
        if (is_si_dma_start || matches!(addr.get(), 0xA480_0008 | 0xA480_0014))
            && matches!(write_result, Err(DeviceFault::SiBusy))
        {
            return Ok((
                fn64_runtime::DeviceMmioWriteEffect::None,
                rdram,
                rdram_len,
                None,
                None,
            ));
        }
        let effect = write_result.map_err(|error| format!("raw MMIO write failed: {error}"))?;
        let mut raw_pi_sync = None;
        let mut raw_si_sync = None;
        if is_pi_dma_start {
            let request = fabric
                .pending_pi_request()
                .expect("PI length write succeeded without a pending transfer");
            let end = request
                .rdram_end()
                .and_then(|end| usize::try_from(end).ok())
                .ok_or_else(|| "raw PI DMA RDRAM range overflow".to_owned())?;
            if end > rdram_len {
                return Err(format!(
                    "raw PI DMA RDRAM range ends at {end:#x}, beyond registered allocation {rdram_len:#x}"
                ));
            }
            host.pending_pi_completions.push_back(PendingPiCompletion {
                request,
                rdram,
                rdram_len,
                owner: PendingPiCompletionOwner::RawOsEvent,
                bytes_committed: false,
            });
            if request.len > 0 && crate::has_gpu_resident_ranges() {
                let start = request.dram_addr.offset();
                let range = fn64_render::ir::PhysicalRange::try_new(
                    start,
                    u32::try_from(end).expect("raw PI DMA end exceeds u32"),
                )
                .expect("validated nonzero raw PI DMA span must form a valid PhysicalRange");
                raw_pi_sync = Some((request.direction, range));
            }
        } else if is_si_dma_start {
            let request = fabric
                .pending_si_request()
                .expect("SI start register write succeeded without a pending transfer");
            if request.kind == fn64_runtime::SiDmaKind::DramToPif {
                if crate::has_gpu_resident_ranges() {
                    raw_si_sync = Some(request);
                } else {
                    let staged = read_live_si_dma_write_bytes(rdram, rdram_len, request);
                    fabric.stage_pending_si_write(staged);
                }
            }
            host.pending_si_completion = Some(PendingSiCompletion {
                request,
                owner: PendingSiCompletionOwner::ProcessRdram { rdram, rdram_len },
            });
        } else if addr.get() == 0xA460_0010 && value & 1 != 0 {
            host.pending_pi_completions.clear();
            fn64_runtime::device_history::forget_early_pi_copies();
        }
        Ok((effect, rdram, rdram_len, raw_pi_sync, raw_si_sync))
    });
    let (effect, rdram, rdram_len, raw_pi_sync, raw_si_sync) = match write_outcome {
        Ok(outcome) => outcome,
        Err(message) => crate::guest_crash::raise_guest_fault("raw_mmio_write", message),
    };
    if let Some((direction, range)) = raw_pi_sync {
        note_external_rdram_writer();
        match direction {
            DmaDirection::FromRdram => {
                let _ = crate::sync_gpu_resident_rdram_range(range);
            }
            DmaDirection::ToRdram => {
                crate::sync_and_invalidate_gpu_resident_rdram_range(range);
            }
        }
    }
    if let Some(request) = raw_si_sync {
        if let Some(range) = si_dma_rdram_range(request, rdram_len) {
            let _ = crate::sync_gpu_resident_rdram_range(range);
        }
        let staged = read_live_si_dma_write_bytes(rdram, rdram_len, request);
        with_host(|host| host.device_fabric.stage_pending_si_write(staged));
    }
    if addr.get() == 0xA404_0010 && fn64_runtime::device::sp_status_command_sets_halt(value) {
        note_external_rdram_writer();
        crate::task_dispatch::cancel_in_flight_sp_work_on_cpu_halt();
    }
    match effect {
        fn64_runtime::DeviceMmioWriteEffect::None => {}
        effect @ (fn64_runtime::DeviceMmioWriteEffect::AiFrequencyChanged { .. }
        | fn64_runtime::DeviceMmioWriteEffect::AiDmaAccepted(_)
        | fn64_runtime::DeviceMmioWriteEffect::AiDmaStarted(_)) => {
            note_external_rdram_writer();
            apply_live_ai_write_effect(rdram, effect);
        }
        fn64_runtime::DeviceMmioWriteEffect::DpcSubmissionRequested {
            submission,
            retained_tail,
        } => {
            // Every RDRAM-mutating path inside `try_dispatch_dpc_submission`
            // marks its own writes: legacy dispatch and GPU-resident range
            // syncs call `note_external_rdram_writer()`, while validated T4
            // session copyback marks the exact written 4 KiB physical pages via
            // `mark_external_rdram_pages` (and state-only submissions touch
            // zero RDRAM bytes). Avoid blindly invalidating every code page.
            assert!(
                !rdram.is_null(),
                "raw DPC submission has no registered RDRAM"
            );
            if submission.source == fn64_runtime::DpcSubmissionSource::Rdram
                && submission.end as usize > rdram_len.min(fn64_runtime::rdram::DEFAULT_RDRAM_SIZE)
            {
                fn64_diag::hit(fn64_diag::Kind::Unmodeled, "write.dpc_unpopulated_range");
                with_host(|host| host.device_fabric.cancel_dpc_submission(submission.token))
                    .expect("unpopulated raw DPC range must still own its transaction");
                return true;
            }
            if let Err(report) = unsafe {
                crate::task_dispatch::try_dispatch_dpc_submission(rdram, submission, retained_tail)
            } {
                let _ = crate::guest_crash::park_or_return_fault(report.clone());
                crate::guest_crash::panic_on_crash::<()>(Err(report));
            }
        }
        fn64_runtime::DeviceMmioWriteEffect::RspStartRequested { pc } => {
            note_external_rdram_writer();
            // A guest kicked the RSP through raw MMIO rather than through the
            // libultra task shim. Run it on the same LLE interpreter the task
            // lane uses; ownership is a raw kick rather than a task lineage.
            unsafe { crate::task_dispatch::dispatch_raw_rsp_start(rdram, pc) };
        }
    }
    // SP_MEM_ADDR to SP_SEMAPHORE: a DMA start sets the busy bit in SP_STATUS
    // and can resume an RSP LLE segment or GPU-resident RDRAM sync.
    if (0xA404_0000..0xA404_0020).contains(&addr.get()) {
        note_external_rdram_writer();
        crate::task_dispatch::wake_rsp_poll_on_cpu_write();
    }
    true
}

/// Hand an RSP task batch's active first DPC member to the renderer worker:
/// command fetch completes now and the batch retires at `now + latency`.
#[cfg(test)]
pub(crate) fn hand_off_live_dpc_batch(
    first_token: u64,
    latency: fn64_runtime::Cycles,
    completion: fn64_runtime::DpcRetirementCompletion,
) -> Result<fn64_runtime::DpcRetirementTicket, DeviceFault> {
    hand_off_live_dpc_batch_with_publications(first_token, latency, completion, &[])
}

#[test]
fn hw2c_si_staging_excludes_host_backing() {
    let mut ram = vec![0x55; 0x800100];
    for (addr, count) in [(0x7fffe1, 31), (0x8000c1, 0)] {
        let bytes = read_live_si_dma_write_bytes(
            ram.as_mut_ptr(),
            ram.len(),
            fn64_runtime::SiDmaRequest {
                kind: fn64_runtime::SiDmaKind::DramToPif,
                dram_addr: RdramAddr::from_offset(addr),
            },
        );
        assert_eq!(
            bytes,
            std::array::from_fn(|i| if i < count { 0x55 } else { 0 })
        );
    }
}
