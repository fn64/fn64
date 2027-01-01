use super::*;

/// Whether this thread runs the experimental issue clock (#1087). Every wait is
/// then a deadline, so no instant depends on how often the host stops.
pub(crate) fn issue_clock() -> bool {
    #[cfg(feature = "recomp-rs")]
    return fn64_cpu_runtime::cpi::issue_timing();
    #[cfg(not(feature = "recomp-rs"))]
    false
}

/// Whether a host may jump over a runnable thread of this priority to the next
/// device event, once it has had a turn. On the issue clock a host never skips
/// a CPU that can run: the idle loop would see Compare, or an interrupt it
/// polls for, only at that event.
pub fn host_may_skip_idle_thread(
    priority: fn64_runtime::Priority,
    guest_thread_started: bool,
) -> bool {
    !issue_clock() && fn64_runtime::is_idle_drain_priority(priority, guest_thread_started)
}

/// Put this thread on the issue clock, which no host selects yet (#1087).
/// Only a host crate's tests enable `issue-clock-test`; a boot selects the play
/// clock again.
#[doc(hidden)]
#[cfg(all(feature = "recomp-rs", feature = "issue-clock-test"))]
pub fn select_issue_clock_for_tests() {
    fn64_cpu_runtime::cpi::set_issue_timing(Some(fn64_cpu_runtime::cpi::TransferPolicy::Carry));
}

pub(crate) fn require_no_mmio_write_effect(
    result: Result<fn64_runtime::DeviceMmioWriteEffect, DeviceFault>,
    context: &'static str,
) {
    match result.unwrap_or_else(|error| panic!("{context}: {error}")) {
        fn64_runtime::DeviceMmioWriteEffect::None => {}
        effect => panic!("{context}: non-host MMIO latch produced unexpected effect {effect:?}"),
    }
}

pub(super) fn canonical_direct_physical(vaddr: u64) -> Option<u32> {
    let upper = vaddr >> 32;
    let low = vaddr as u32;
    ((upper == 0 || upper == u32::MAX as u64) && (0x8000_0000..0xC000_0000).contains(&low))
        .then_some(low & 0x1FFF_FFFF)
}

/// Multiplexed N64 AD16 PI bus open-bus word for unpopulated peripheral reads
/// (ISC ares `ares/n64/pi/bus.hpp` lines 27-68): latches the low 16-bit
/// physical address once and returns that latch across both unclaimed
/// halfwords of a 32-bit word read.
pub(crate) fn pi_open_bus_word(physical: u32) -> u32 {
    let lo = physical & 0xFFFF;
    (lo << 16) | lo
}

/// Unpopulated RDRAM slots above the 8 MiB Expansion Pak ceiling and below
/// RDRAM MMIO registers (`0x0080_0000..0x03F0_0000`, public N64brew Memory
/// Map / ISC ares). Retail `osGetMemSize` and boot stubs probe `0xA080_0000` /
/// `0x8080_0000`; hardware ignores writes and reads `0`.
// Unpopulated RDRAM is keyed by physical 1 MiB region, so cached and uncached
// aliases share an id and a guest memory sweep cannot grow the census per word.
fn census_rdram_region(vaddr: u64) -> u64 {
    vaddr & 0x1FFF_FFFF & !0xF_FFFF
}

fn is_unpopulated_rdram_window(vaddr: u64) -> bool {
    canonical_direct_physical(vaddr)
        .is_some_and(|physical| (0x0080_0000..0x03F0_0000).contains(&physical))
}

/// A physical address that KSEG1 does not reach, from uncached XKPHYS. That is how
/// `fn64_cpu_runtime` names one, a TLB mapping included.
fn above_kseg1_physical(vaddr: u64) -> Option<u32> {
    (vaddr >> 32 == 0x9000_0000 && (0x2000_0000..0x8000_0000).contains(&(vaddr as u32)))
        .then_some(vaddr as u32)
}

/// The address the RCP takes for a byte or halfword access: the aligned word,
/// or on the PI bus the CPU's own halfword. The Rust lanes' copy of this rule,
/// with its sources, is `lane_word_address` in fn64-cpu-runtime.
pub(crate) fn subword_bus_address(vaddr: u64) -> u64 {
    let on_pi_bus = above_kseg1_physical(vaddr).is_some()
        || canonical_direct_physical(vaddr).is_some_and(|physical| {
            physical >= 0x0500_0000 && !(0x1FC0_0000..0x1FD0_0000).contains(&physical)
        });
    vaddr & if on_pi_bus { !1 } else { !3 }
}

/// Absent PI Domain 1 Address 3 window (`0x1FD0_0000..=0x7FFF_FFFF`, e.g.
/// IS-Viewer / devkit debug buffer at `0x1FF0_0000`). Retail cartridges have
/// no device mapped here; reads return PI open-bus and writes are discarded.
fn pi_dom1_addr3_physical(vaddr: u64) -> Option<u32> {
    above_kseg1_physical(vaddr)
        .or_else(|| canonical_direct_physical(vaddr).filter(|physical| *physical >= 0x1FD0_0000))
}

/// Direct cached/uncached CPU views of PI Domain 2 Address 2
/// (`0x0800_0000..=0x0FFF_FFFF`, cartridge SRAM / FlashRAM window).
fn pi_dom2_addr2_offset(vaddr: u64) -> Option<u32> {
    canonical_direct_physical(vaddr)
        .filter(|physical| PI_DOM2_ADDR2.contains(physical))
        .map(|physical| physical - 0x0800_0000)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PiDom2Addr2Device {
    SramBanked,
    FlashRam,
    Unpopulated,
}

fn classify_pi_dom2_addr2_device(host: &mut HostState) -> PiDom2Addr2Device {
    if !host.rom_installed {
        return PiDom2Addr2Device::Unpopulated;
    }
    match host.cartridge_save {
        CartridgeSaveEvidenceSnapshot::Configured(CartridgeSaveType::SramBanked) => {
            PiDom2Addr2Device::SramBanked
        }
        CartridgeSaveEvidenceSnapshot::Configured(CartridgeSaveType::FlashRam) => {
            PiDom2Addr2Device::FlashRam
        }
        CartridgeSaveEvidenceSnapshot::Configured(
            CartridgeSaveType::Eeprom4k | CartridgeSaveType::Eeprom16k,
        )
        | CartridgeSaveEvidenceSnapshot::NoCartridgeSave => PiDom2Addr2Device::Unpopulated,
        CartridgeSaveEvidenceSnapshot::Unidentified => match host.device_fabric.pi_dma().save_len()
        {
            Some(len) if len == fn64_runtime::SaveType::SramBanked.byte_len() => {
                PiDom2Addr2Device::SramBanked
            }
            Some(len) if len == fn64_runtime::SaveType::FlashRam.byte_len() => {
                PiDom2Addr2Device::FlashRam
            }
            _ => PiDom2Addr2Device::Unpopulated,
        },
    }
}

/// Shared raw word path for typed block execution and the generated-C MMIO
/// proxy. Non-device RCP registers remain in `MmioSpace`; modeled timed
/// devices are intercepted by `DeviceFabric` first.
/// Physical-window match for direct CPU access to the 64-byte PIF RAM
/// (`0x1FC007C0..0x1FC00800`), accepting both KSEG0 and KSEG1 views. Raw
/// PIF polling is real hardware behavior (AKI-era joybus code and boot
/// handshakes); without this window such a load computes an out-of-range
/// flat-RDRAM index instead.
pub(crate) fn pif_ram_window_offset(vaddr: u64) -> Option<usize> {
    let upper = vaddr >> 32;
    let low = vaddr as u32;
    let physical = low & 0x1FFF_FFFF;
    ((upper == 0 || upper == u32::MAX as u64)
        && (0x8000_0000..0xC000_0000).contains(&low)
        && (0x1FC0_07C0..0x1FC0_0800).contains(&physical))
    .then(|| (physical - 0x1FC0_07C0) as usize)
}

/// Direct cached/uncached CPU views of PI domain 1 address 2, whose physical
/// base `0x1000_0000` is byte zero of the installed Game Pak ROM. The public
/// libultra PI/Cartridge Domain contract uses the same KSEG translation for
/// programmed CPU reads and PI DMA device addresses.
pub(crate) fn cartridge_rom_window_offset(vaddr: u64) -> Option<u32> {
    let upper = vaddr >> 32;
    let low = vaddr as u32;
    let physical = low & 0x1FFF_FFFF;
    ((upper == 0 || upper == u32::MAX as u64)
        && (0x8000_0000..0xC000_0000).contains(&low)
        && PI_DOM1_ADDR2.contains(&physical))
    .then(|| physical - 0x1000_0000)
}

/// Model an absent N64DD ASIC/IPL on cartridge-only hosts (`host.leo_disk` is
/// `None`) by default, or trap loudly when `FN64_ABSENT_N64DD=0` is set or a
/// 64DD handle is configured via `configure_leo_disk`.
///
/// `epi_domain_for_address` accepts `PI_DOM1_ADDR1` (`0x0600_0000..=0x07ff_ffff`,
/// 64DD IPL ROM) and `PI_DOM2_ADDR1` (`0x0500_0000..=0x05ff_ffff`, 64DD ASIC
/// registers) for `osPiHandle` operations, while `cartridge_rom_window_offset`
/// accepts only `PI_DOM1_ADDR2` (cartridge ROM). Retail cartridge games probe
/// both windows at boot to detect whether a 64DD is attached:
///
/// - **`PI_DOM1_ADDR1`** (e.g. WM2000's probe at `0x8002_2620`): reads return
///   `0`, encoding all-zero BCD version nibbles ("no drive revision").
/// - **`PI_DOM2_ADDR1`** (e.g. `ASIC_STATUS` at `0x0500_0508`): reads return
///   the AD16 repeated-halfword open-bus word (`pi_open_bus_word(physical)`,
///   e.g. `0x0508_0508`) so bits 23:16 remain nonzero and retail 64DD probes
///   conclude no drive is attached rather than mistaking `0` for a ready ASIC.
///
/// Every modeled absent-64DD read or discarded write increments
/// [`crate::absent_n64dd_access_count`] so diagnostic telemetry still observes
/// the probe without misclassifying a cartridge-only bus response as an
/// unsupported event. Set `FN64_ABSENT_N64DD=0` to disable this model and
/// trigger the loud `trap_absent_pi_domain1_device` traps instead.
fn read_absent_n64dd_asic(vaddr: u64) -> Option<u32> {
    let physical = canonical_direct_physical(vaddr)?;
    if crate::pi::mmio::PI_DOM1_ADDR1.contains(&physical) {
        if absent_n64dd_enabled() {
            record_absent_n64dd_access();
            return Some(0);
        }
        return None;
    }
    if crate::pi::mmio::PI_DOM2_ADDR1.contains(&physical) {
        if absent_n64dd_enabled() {
            record_absent_n64dd_access();
            return Some(sample_pi_word(pi_open_bus_word(physical)));
        }
        return None;
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbsentN64ddMode {
    /// Unset: model an absent N64DD only on cartridge-only hosts (`leo_disk.is_none()`).
    CartridgeDefault,
    /// `FN64_ABSENT_N64DD=1`: explicitly model an absent N64DD.
    ForceAbsent,
    /// `FN64_ABSENT_N64DD=0`: disable the absent-N64DD model and trap loudly.
    ForceTrap,
}

fn absent_n64dd_mode() -> AbsentN64ddMode {
    match crate::diag_env::diag_env("FN64_ABSENT_N64DD").as_deref() {
        None => AbsentN64ddMode::CartridgeDefault,
        Some("1") => AbsentN64ddMode::ForceAbsent,
        Some("0") => AbsentN64ddMode::ForceTrap,
        Some(other) => {
            panic!("FN64_ABSENT_N64DD must be \"0\" or \"1\" when set (got {other:?})")
        }
    }
}

fn absent_n64dd_enabled() -> bool {
    match absent_n64dd_mode() {
        AbsentN64ddMode::CartridgeDefault => with_host(|host| host.leo_disk.is_none()),
        AbsentN64ddMode::ForceAbsent => true,
        AbsentN64ddMode::ForceTrap => false,
    }
}

fn record_absent_n64dd_access() {
    with_host(|host| {
        host.absent_n64dd_accesses = host.absent_n64dd_accesses.saturating_add(1);
    });
}

fn trap_absent_pi_domain1_device(vaddr: u64) {
    let Some(physical) = canonical_direct_physical(vaddr) else {
        return;
    };
    if crate::pi::mmio::PI_DOM1_ADDR1.contains(&physical) {
        let now = Some(Cycles::new(with_host(|host| {
            host.device_fabric.now().get()
        })));
        let message = format!(
            "CPU read of PI domain-1 address 1 at {vaddr:#018x} (physical {physical:#010x}): \
             this window is the N64DD IPL ROM, which has no modeled device here (cartridge-only \
             absent-64DD modeling is disabled by FN64_ABSENT_N64DD=0 or a configured 64DD handle)."
        );
        fn64_runtime::record_unsupported_event(
            fn64_runtime::UnsupportedSubsystem::Abi,
            "abi.pi.absent-domain1-device",
            &message,
            now,
            fn64_runtime::UnsupportedDisposition::LoudTrap,
        );
        panic!("{message}");
    }
    if crate::pi::mmio::PI_DOM2_ADDR1.contains(&physical) {
        let now = Some(Cycles::new(with_host(|host| {
            host.device_fabric.now().get()
        })));
        let message = format!(
            "CPU read of PI domain-2 address 1 at {vaddr:#018x} (physical {physical:#010x}): \
             this window is the N64DD ASIC, which has no modeled device here (cartridge-only \
             absent-64DD modeling is disabled by FN64_ABSENT_N64DD=0 or a configured 64DD handle)."
        );
        fn64_runtime::record_unsupported_event(
            fn64_runtime::UnsupportedSubsystem::Abi,
            "abi.pi.absent-domain2-device",
            &message,
            now,
            fn64_runtime::UnsupportedDisposition::LoudTrap,
        );
        panic!("{message}");
    }
}

/// CPU cycles one guest word access at the direct-mapped `vaddr` stalls the
/// VR4300, from the shared device table and the live PI domain registers.
pub(crate) fn mmio_access_cycles(
    vaddr: u64,
    access: fn64_runtime::device::access_cost::MmioAccess,
) -> u32 {
    let physical = above_kseg1_physical(vaddr).unwrap_or(vaddr as u32 & 0x1FFF_FFFF);
    fn64_runtime::device::access_cost::mmio_access_cycles(physical, access, |domain| {
        with_host(|host| host.device_fabric.pi_domain_timing(domain))
    })
}

pub(crate) fn read_raw_mmio_word(vaddr: u64) -> Option<u32> {
    read_raw_mmio_word_at(vaddr, Cycles::ZERO)
}

pub(crate) fn read_raw_mmio_word_at(vaddr: u64, elapsed: Cycles) -> Option<u32> {
    let value = read_raw_mmio_word_inner(vaddr, elapsed);
    #[cfg(feature = "recomp-rs")]
    crate::recompiled::spin_telemetry::record_mmio_read(vaddr as u32, value);
    if let Some(value) = value {
        census_counter_read(vaddr, value);
    }
    value
}

/// Physical addresses of registers hardware advances on its own: DPC_CLOCK
/// counts RDP clocks (SGI RSP Programmer's Guide, `$c12`; whether it runs while
/// the RDP idles is docs/HARDWARE-AMBIGUITY.md, "DPC counter rates") and VI_CURRENT is the
/// half-line being scanned out (public VI manual, V_CURRENT). The census tags
/// each guest read of one against its previous read, so a register fn64
/// leaves frozen shows up as reads that never advance.
const FREE_RUNNING_COUNTERS: [u32; 2] = [0x0410_0010, 0x0440_0010];

fn census_counter_read(vaddr: u64, value: u32) {
    if !fn64_diag::armed() {
        return;
    }
    let low = vaddr as u32;
    let physical = low & 0x1FFF_FFFF;
    if low & 0xE000_0000 == 0xA000_0000 && FREE_RUNNING_COUNTERS.contains(&physical) {
        let now = with_host(|host| host.device_fabric.now().get());
        fn64_diag::counter_read(physical, value, now);
    }
}

fn sample_pi_word(word: u32) -> u32 {
    with_host(|host| host.device_fabric.pi_dma_mut().latch_bus_word(word))
}

fn read_raw_mmio_word_inner(vaddr: u64, elapsed: Cycles) -> Option<u32> {
    if crate::boot_probe_enabled() {
        let low = vaddr as u32;
        if (0xA480_0000..0xA480_0020).contains(&low) {
            let value = read_live_rcp_interrupt_mmio(vaddr);
            eprintln!("[boot-probe] raw SI read {low:#010x} -> {value:?}");
        }
    }
    if is_unpopulated_rdram_window(vaddr) {
        fn64_diag::hit_words(
            fn64_diag::Kind::Unmodeled,
            "read.rdram_unpopulated_zero",
            &[census_rdram_region(vaddr)],
        );
        return Some(0);
    }
    if let Some(addr) = RdramChipAddress::from_direct_kseg(vaddr) {
        // MI gates the second word of an uncached register pair (ambiguity 54).
        if vaddr & 0x2000_0004 == 0x2000_0004
            && !crate::ai::MMIO.with_borrow(|mmio| mmio.mi.rdram_register_select())
        {
            return Some(0);
        }
        return Some(with_host(|host| host.rdram_regs.read_word(addr)));
    }
    if let Some(offset) = pif_ram_window_offset(vaddr) {
        let (word, interrupt) = with_host(|host| {
            let interrupt = host.device_fabric.drain_pif_word_for_read();
            (host.device_fabric.pif_ram_cpu_read_w(offset), interrupt)
        });
        if let Some(interrupt) = interrupt {
            let authority = with_executor(|exec| exec.kernel_authority_evidence_snapshot());
            if matches!(authority, fn64_runtime::KernelAuthorityEvidenceSnapshot::HostKernel) {
                with_host(|host| retain_host_interrupt_route(host, interrupt));
            }
        }
        return Some(word);
    }
    if let Some(offset) = cartridge_rom_window_offset(vaddr) {
        return Some(with_host(|host| {
            assert!(
                host.rom_installed,
                "direct cartridge ROM read at {vaddr:#018x} requires load_rom first"
            );
            host.device_fabric.expire_cart_write(elapsed);
            if let Some(word) = host.device_fabric.take_cart_write() {
                return word;
            }
            if let Some(word) = crate::debug_port::read(0x1000_0000 + offset) {
                return host.device_fabric.pi_dma_mut().latch_bus_word(word);
            }
            let pi_dma = host.device_fabric.pi_dma();
            // Past the mask ROM in PI_DOM1_ADDR2 (e.g. retail SN64 probe at
            // 0x10FF_B000 on 4/8/12 MiB carts) the PI returns AD16 open bus
            // without faulting. So does the second halfword of a subword access
            // to the last one of the ROM. An aligned word that straddles the
            // end still traps in `read_rom_bytes`.
            let left = pi_dma.rom_len().saturating_sub(offset as usize);
            let in_rom = if offset & 2 == 0 && left > 0 {
                4
            } else {
                left.min(4)
            };
            let mut bytes = pi_open_bus_word(0x1000_0000u32.wrapping_add(offset)).to_be_bytes();
            if in_rom < 4 {
                fn64_diag::hit(fn64_diag::Kind::Unmodeled, "read.pi_open_bus.rom_tail");
            }
            if in_rom > 0 {
                pi_dma.read_rom_bytes(offset, &mut bytes[..in_rom]);
            }
            host.device_fabric.pi_dma_mut().latch_bus_word(u32::from_be_bytes(bytes))
        }));
    }
    if let Some(physical) = pi_dom1_addr3_physical(vaddr) {
        fn64_diag::hit(fn64_diag::Kind::Unmodeled, "read.pi_open_bus.dom1_addr3");
        return Some(sample_pi_word(pi_open_bus_word(physical)));
    }
    if let Some(offset) = pi_dom2_addr2_offset(vaddr) {
        try_resolve_deferred_dom2_save(None);
        let device = with_host(classify_pi_dom2_addr2_device);
        match device {
            PiDom2Addr2Device::SramBanked => {
                let word = with_host(|host| {
                    let mut bytes = [0u8; 4];
                    host.device_fabric
                        .pi_dma_mut()
                        .sram_read_into(offset, &mut bytes);
                    u32::from_be_bytes(bytes)
                });
                crate::record_save_operation(
                    fn64_runtime::SaveType::SramBanked,
                    fn64_runtime::SaveOperationKind::Read,
                    offset as usize,
                    4,
                );
                return Some(sample_pi_word(word));
            }
            PiDom2Addr2Device::FlashRam => {
                return Some(sample_pi_word(crate::save::flash_mmio_read_word(offset)));
            }
            PiDom2Addr2Device::Unpopulated => {
                fn64_diag::hit(fn64_diag::Kind::Unmodeled, "read.pi_open_bus.dom2_addr2");
                return Some(sample_pi_word(pi_open_bus_word(0x0800_0000u32.wrapping_add(offset))));
            }
        }
    }
    if vaddr as u32 == 0xa460_0010 && live_device_mmio_addr(vaddr, false).is_some() {
        with_host(|host| host.device_fabric.expire_cart_write(elapsed));
    }
    if let Some(value) = read_live_device_mmio(vaddr) {
        return Some(value);
    }
    if let Some(value) = read_live_rcp_interrupt_mmio(vaddr) {
        return Some(value);
    }
    if let Some(value) = read_absent_n64dd_asic(vaddr) {
        fn64_diag::hit(fn64_diag::Kind::Unmodeled, "read.absent_n64dd");
        return Some(value);
    }
    trap_absent_pi_domain1_device(vaddr);
    let offset = RdramAddr::from_gpr(vaddr).offset();
    if !fn64_runtime::is_mmio_offset(offset) {
        return None;
    }
    let read = crate::ai::MMIO.with(|cell| {
        cell.borrow_mut()
            .try_read_w(offset - fn64_runtime::RDRAM_MMIO_WINDOW_START)
    });
    match read {
        Ok(value) => Some(value),
        Err(error) => crate::guest_crash::raise_guest_fault("raw_mmio_read", error.to_string()),
    }
}

pub(crate) fn write_raw_mmio_word(vaddr: u64, value: u32) -> bool {
    write_raw_mmio_word_at(vaddr, value, Cycles::ZERO)
}

pub(crate) fn write_raw_mmio_word_at(vaddr: u64, value: u32, elapsed: Cycles) -> bool {
    if above_kseg1_physical(vaddr).is_some() {
        fn64_diag::hit(fn64_diag::Kind::Unmodeled, "write.pi_dom1_discard");
        return true;
    }
    let offset = RdramAddr::from_gpr(vaddr).offset();
    if offset < fn64_runtime::rdram::DEFAULT_RDRAM_SIZE as u32 {
        return false;
    }
    // An uncached write also consumes INIT on an absent chip or a chip
    // register. Populated memory consumes it in the CPU's store path.
    if (0xa080_0000..0xa400_0000).contains(&(vaddr as u32))
        && canonical_direct_physical(vaddr).is_some()
    {
        crate::ai::MMIO.with_borrow_mut(|mmio| mmio.mi.take_repeat_length());
    }
    if is_unpopulated_rdram_window(vaddr) {
        fn64_diag::hit_words(
            fn64_diag::Kind::Unmodeled,
            "write.rdram_unpopulated_drop",
            &[census_rdram_region(vaddr)],
        );
        return true;
    }
    if let Some(addr) = RdramChipAddress::from_direct_kseg(vaddr) {
        with_host(|host| host.rdram_regs.write_word(addr, value));
        return true;
    }
    if crate::boot_probe_enabled() {
        let low = vaddr as u32;
        if (VI_MMIO_BASE..VI_MMIO_END).contains(&low) {
            eprintln!("[boot-probe] raw VI write {low:#010x} = {value:#010x}");
        } else if (0xA480_0000..0xA480_0020).contains(&low)
            || (0xA404_0000..0xA404_0020).contains(&low)
        {
            eprintln!("[boot-probe] raw SI/SP write {low:#010x} = {value:#010x}");
        }
    }
    if let Some(offset) = pif_ram_window_offset(vaddr) {
        match with_host(|host| host.device_fabric.pif_ram_cpu_write_w_at(offset, value, elapsed)) {
            // The fabric has already latched DMA_ERROR and kept the first owner.
            Ok(()) | Err(fn64_runtime::DeviceFault::SiBusy) => {}
            Err(fault) => crate::guest_crash::raise_guest_fault(
                "raw_mmio_write",
                format!("direct PIF RAM write at {vaddr:#018x} value {value:#010x} failed: {fault}"),
            ),
        }
        return true;
    }
    if canonical_direct_physical(vaddr).is_some_and(|at| (0x1FC0_0000..0x1FC0_07C0).contains(&at)) {
        // The PIF has locked its boot ROM before a game runs, and nothing takes
        // the write (docs/HARDWARE-AMBIGUITY.md, 39).
        return true;
    }
    if let Some(offset) = cartridge_rom_window_offset(vaddr) {
        with_host(|host| host.device_fabric.post_cart_write(value, elapsed));
        crate::debug_port::write(0x1000_0000 + offset, value);
        return true;
    }
    if pi_dom1_addr3_physical(vaddr).is_some() {
        sample_pi_word(value);
        fn64_diag::hit(fn64_diag::Kind::Unmodeled, "write.pi_dom1_discard");
        return true;
    }
    if let Some(offset) = pi_dom2_addr2_offset(vaddr) {
        sample_pi_word(value);
        try_resolve_deferred_dom2_save(None);
        let device = with_host(classify_pi_dom2_addr2_device);
        match device {
            PiDom2Addr2Device::SramBanked => {
                with_host(|host| {
                    host.device_fabric
                        .pi_dma_mut()
                        .sram_write_from(offset, &value.to_be_bytes());
                });
                crate::record_save_operation(
                    fn64_runtime::SaveType::SramBanked,
                    fn64_runtime::SaveOperationKind::Write,
                    offset as usize,
                    4,
                );
            }
            PiDom2Addr2Device::FlashRam => {
                crate::save::flash_mmio_write_word(offset, value);
            }
            PiDom2Addr2Device::Unpopulated => {
                fn64_diag::hit(fn64_diag::Kind::Unmodeled, "write.pi_dom2_addr2_discard");
            }
        }
        return true;
    }
    if let Some(physical) = canonical_direct_physical(vaddr) {
        if (crate::pi::mmio::PI_DOM1_ADDR1.contains(&physical)
            || crate::pi::mmio::PI_DOM2_ADDR1.contains(&physical))
            && absent_n64dd_enabled()
        {
            record_absent_n64dd_access();
            fn64_diag::hit(fn64_diag::Kind::Unmodeled, "write.absent_n64dd");
            return true;
        }
    }
    if write_live_device_mmio_at(vaddr, value, elapsed) {
        return true;
    }
    if !fn64_runtime::is_mmio_offset(offset) {
        return false;
    }
    observe_live_interrupt_mmio(vaddr, value);
    let write = crate::ai::MMIO.with(|cell| {
        cell.borrow_mut()
            .try_write_w(offset - fn64_runtime::RDRAM_MMIO_WINDOW_START, value)
    });
    if let Err(error) = write {
        crate::guest_crash::raise_guest_fault("raw_mmio_write", error.to_string());
    }
    true
}

// Commit due device work before any executor resume is possible.
//
// Plain comment, not `///`: rustdoc does not generate documentation for macro
// invocations, so a doc comment here is silently dropped and warns. The
// per-case doc comment inside the macro body does attach to the static.
thread_local! {
    /// [clock_lags+due, clock_lags+nothing_due, current+due, current+nothing_due]
    pub(crate) static DEVICE_ADVANCE_CENSUS: std::cell::RefCell<[u64; 4]> =
        const { std::cell::RefCell::new([0; 4]) };
}

pub(crate) fn reset_device_advance_census_for_session() {
    DEVICE_ADVANCE_CENSUS.with(|c| *c.borrow_mut() = [0; 4]);
}

/// Report the device-advance case census gathered under
/// `FN64_DEVICE_ADVANCE_CENSUS`.
pub fn print_device_advance_census() {
    DEVICE_ADVANCE_CENSUS.with(|c| {
        let c = c.borrow();
        let total: u64 = c.iter().sum();
        if total == 0 {
            println!("[device-census] no samples");
            return;
        }
        println!(
            "[device-census] total={total} lag+due={} ({:.1}%) lag+nothing={} ({:.1}%) current+due={} ({:.1}%) current+nothing={} ({:.1}%)",
            c[0], c[0] as f64 / total as f64 * 100.0,
            c[1], c[1] as f64 / total as f64 * 100.0,
            c[2], c[2] as f64 / total as f64 * 100.0,
            c[3], c[3] as f64 / total as f64 * 100.0,
        );
    });
}

#[cfg(all(test, feature = "recomp-rs"))]
pub(crate) fn advance_device_time(now: u64) -> u32 {
    crate::guest_crash::panic_on_crash(try_advance_device_time(now))
}

pub(crate) fn try_advance_device_time(now: u64) -> Result<u32, crate::GuestCrashReport> {
    // Fast path: nothing to commit.
    //
    // This runs after EVERY guest step, and the loop below always performs at
    // least one `advance_device_time_step`, which takes three separate
    // host/executor borrows and collects pending PI/SI/SP state before
    // discovering there is nothing due. It profiled as 38% of the certified
    // lane's self time.
    //
    // When device time already equals `now` and no deadline is due, that step
    // has no work: no event can fire, and the fabric clock needs no advance.
    // Checking that in one borrow skips the rest.
    // Fast path: no deadline is due, so only the fabric CLOCK needs to move.
    //
    // A census over 60,000 steps found this case is 100% of calls: the clock
    // always lags `now` and nothing is ever due at this point, because due
    // work is committed when it is scheduled rather than discovered here. The
    // loop below nonetheless ran a full `advance_device_time_step` every time,
    // taking three host/executor borrows and collecting pending PI/SI/SP state
    // before finding no event to fire. That was 38% of the lane's self time.
    //
    // With nothing due, no event handler can run and no PIF work can be
    // produced, so advancing the clock is the entire operation. VI retrace
    // ticks are likewise only produced by a firing VI event, hence zero.
    // Advance the clock without a memory view when nothing is due.
    // `advance_clock_if_idle` re-checks the deadline itself and refuses if any
    // event IS due, so this cannot skip real device work -- which is the exact
    // failure mode of the earlier empty-view version.
    let advanced = with_host(|host| {
        host.device_fabric
            .advance_clock_if_idle(fn64_runtime::EmulatedInstant::new(now))
    });
    if advanced {
        return Ok(0);
    }
    // NOTE: an earlier version of this fast path advanced the fabric with an
    // EMPTY `RdramViewMut::from_storage(&mut [])`, on the reasoning that with
    // no deadline due no device work can touch memory. That was wrong, and it
    // is what zeroed the executable baseline: the view is passed as
    // `DmaMemory`, so anything the fabric does commit goes into a zero-length
    // buffer, and the mutation journal then reads zeros where published ROM
    // bytes belong.
    //
    // Measured: with the fast path enabled the route dies at step 421,717 with
    // "unjournaled executable mutation changed physical RDRAM
    // [0x0009b0b3,0x0009b0b4)"; with it disabled the same build reaches the
    // same step cleanly. The baseline probe confirms the byte is seeded
    // correctly at construction (`expected[0x9b0b3]=0x10`, matching ROM) and
    // only becomes zero later.
    //
    // The win was recovered by `advance_clock_if_idle` above, which advances
    // the clock with no memory view at all and re-checks the deadline itself,
    // so it cannot be used to skip real device work. Below this point some
    // event IS due, and the loop advances with the real memory.
    let mut vi_retrace_ticks = 0u32;
    loop {
        let step = with_host(|host| {
            let current = host.device_fabric.now().get();
            assert!(
                now >= current,
                "device time moved backwards from {current} to {now}"
            );
            host.device_fabric
                .next_deadline()
                .filter(|deadline| deadline.get() <= now)
                .map_or(now, fn64_runtime::EmulatedInstant::get)
        });
        let step_ticks = try_advance_device_time_step(step)?;
        vi_retrace_ticks = vi_retrace_ticks
            .checked_add(step_ticks)
            .expect("VI retrace count overflow during one virtual-time advance");
        if crate::si::controller_gate_hold_pending() {
            break;
        }
        // The host already checked renderer joins for this boundary. Resuming
        // a polling RSP while the fabric still held the previous time could
        // schedule a new DPC retirement inside the advance, past that check.
        // Retry only after the whole boundary commits, including any SI gate.
        crate::task_dispatch::try_advance_lle_poll()?;
        if step == now {
            break;
        }
    }
    Ok(vi_retrace_ticks)
}

/// Apply the common (non-field) half of a queued OSViMode. The first mode
/// must be able to establish H_SYNC/V_SYNC while VI is dormant; waiting for
/// a VI event to create the timing that event itself requires is a cycle in
/// the ownership graph, not hardware behavior. Field-parity registers remain
/// deferred to the first resulting retrace.
fn latch_vi_mode_common(host: &mut HostState, mode: PendingViMode) {
    const FIELD_REGISTER_INDICES: [usize; 5] = [1, 13, 10, 11, 3];
    for (index, value) in mode.registers.into_iter().enumerate() {
        if index == 4 || FIELD_REGISTER_INDICES.contains(&index) {
            continue;
        }
        let addr = MmioAddr::new(
            VI_MMIO_BASE + u32::try_from(index).expect("VI register index exceeds u32") * 4,
        );
        require_no_mmio_write_effect(
            host.device_fabric.write_mmio(addr, value),
            "VI mode register latch failed",
        );
    }
    host.active_vi_mode = Some(mode);
    host.active_vi_x_scale = 1.0;
    host.active_vi_y_scale = 1.0;
}

fn latch_vi_mode_field(
    host: &mut HostState,
    mode: PendingViMode,
    field: usize,
    framebuffer: Option<u32>,
) {
    const FIELD_REGISTER_INDICES: [usize; 5] = [1, 13, 10, 11, 3];
    require_no_mmio_write_effect(
        host.device_fabric.write_mmio(
            MmioAddr::new(0xA440_0030),
            scaled_vi_register(mode.registers[12], host.active_vi_x_scale),
        ),
        "VI X-scale latch failed",
    );
    for (index, mut value) in FIELD_REGISTER_INDICES.into_iter().zip(mode.fields[field]) {
        if index == 1 {
            value = framebuffer
                .unwrap_or(0)
                .checked_add(value)
                .expect("VI framebuffer plus field origin overflow")
                & 0x00ff_ffff;
        } else if index == 13 {
            value = scaled_vi_register(value, host.active_vi_y_scale);
        }
        let addr = MmioAddr::new(
            VI_MMIO_BASE + u32::try_from(index).expect("VI register index exceeds u32") * 4,
        );
        require_no_mmio_write_effect(
            host.device_fabric.write_mmio(addr, value),
            "VI field register latch failed",
        );
    }
}

pub(super) fn latch_pending_vi_mode_common(host: &mut HostState) -> bool {
    let Some(mode) = host.pending_vi_mode.take() else {
        return false;
    };
    latch_vi_mode_common(host, mode);
    true
}

/// Install the complete first mode image while VI is dormant. Public-debugger
/// observation shows the initial common and selected-field registers, notably
/// `VI_INTR`, are programmed before the first vertical interrupt. Deferring
/// that field image would first schedule against reset `VI_INTR=0x3ff`, then
/// reschedule against the real value at the synthetic edge and create two
/// near-adjacent callbacks.
pub(super) fn latch_pending_vi_mode_initial(
    host: &mut HostState,
    framebuffer: Option<u32>,
) -> bool {
    let Some(mode) = host.pending_vi_mode.take() else {
        return false;
    };
    latch_vi_mode_common(host, mode);
    latch_vi_mode_field(host, mode, 0, framebuffer);
    true
}

fn retain_host_interrupt_route(
    host: &mut HostState,
    occurrence: fn64_runtime::InterruptOccurrence,
) {
    host.pending_host_interrupt_routes
        .push_back(PendingHostInterruptRoute { occurrence });
}

pub(crate) fn host_interrupt_occurrence_ready() -> Option<fn64_runtime::InterruptOccurrence> {
    let authority = with_executor(|exec| exec.kernel_authority_evidence_snapshot());
    if !matches!(
        authority,
        fn64_runtime::KernelAuthorityEvidenceSnapshot::HostKernel
    ) {
        return None;
    }
    with_host(|host| {
        let route = host.pending_host_interrupt_routes.front()?;
        host.device_fabric
            .prepare_host_interrupt_occurrence_service(route.occurrence)
            .map(|_| route.occurrence)
    })
}

/// Commit one due HostKernel work item between physical device events and OS
/// timer delivery at the same central-clock boundary.
pub(crate) fn commit_due_host_kernel_work() {
    let Some(prepared_work) = with_executor(|exec| exec.prepare_due_host_kernel_work()) else {
        return;
    };
    let work = prepared_work.evidence();
    let route = with_host(|host| {
        let route = host
            .pending_host_interrupt_routes
            .front()
            .copied()
            .expect("due HostKernel work lost its retained interrupt occurrence");
        assert_eq!(
            route.occurrence, work.occurrence,
            "due HostKernel work does not name the admission-ordered interrupt occurrence"
        );
        let prepared_interrupt = host
            .device_fabric
            .prepare_host_interrupt_occurrence_service(route.occurrence)
            .expect("due HostKernel work occurrence is no longer asserted and enabled");
        host.pending_host_interrupt_routes.pop_front();
        let serviced = host
            .device_fabric
            .commit_host_interrupt_service(prepared_interrupt);
        assert_eq!(serviced.source(), route.occurrence.source);
        route
    });
    let serviced_work = with_executor(|exec| exec.commit_host_kernel_work(prepared_work));
    assert_eq!(serviced_work.evidence(), work);

    if crate::boot_probe_enabled() {
        eprintln!(
            "[boot-probe] HostKernel serviced {:?} occurrence={} at={}",
            route.occurrence.source,
            route.occurrence.event_sequence,
            with_host(|host| host.device_fabric.now().get())
        );
    }
}

/// Advance through exactly one due device deadline. Keeping notification
/// handling at this boundary lets a VI mode latch reschedule the following
/// field before the fabric advances again, while executor wakeups remain
/// deferred until the committed event has been converted to owned messages.
#[cfg(all(test, feature = "recomp-rs", feature = "dynamic-mapped-runtime"))]
pub(crate) fn advance_device_time_step(now: u64) -> u32 {
    crate::guest_crash::panic_on_crash(try_advance_device_time_step(now))
}

pub(crate) fn try_advance_device_time_step(now: u64) -> Result<u32, crate::GuestCrashReport> {
    try_advance_device_time_step_inner(now, false)
}

/// Advance same-cycle events at `now` up to (and stopping before) any unjoined
/// `DeviceEvent::DpcRetire`. Used when an authoritative SI poll shares `now`
/// ahead of a DPC retirement and must be gated after earlier same-cycle DMAs
/// commit without prematurely joining the later DPC batch on `Missing`.
pub(crate) fn try_advance_device_time_before_dpc_retire(
    now: u64,
) -> Result<u32, crate::GuestCrashReport> {
    try_advance_device_time_step_inner(now, true)
}

fn try_advance_device_time_step_inner(
    now: u64,
    stop_before_unjoined_dpc: bool,
) -> Result<u32, crate::GuestCrashReport> {
    if crate::boot_probe_enabled() {
        let next = with_host(|host| host.device_fabric.next_deadline().map(|d| d.get()));
        if next.is_some_and(|d| d <= now) {
            eprintln!("[boot-probe] advance_device_time(now={now}) due_deadline={next:?}");
        }
    }
    enum ReadyNotification {
        External(ExternalEvent),
        ViRetrace {
            scanout: fn64_render::ViScanoutState,
            retrace_at: fn64_runtime::EmulatedInstant,
        },
    }

    let kernel_authority = with_executor(|exec| exec.kernel_authority_evidence_snapshot());
    let host_owns_interrupts = matches!(
        kernel_authority,
        fn64_runtime::KernelAuthorityEvidenceSnapshot::HostKernel
    );

    let pending_vi_framebuffer =
        with_executor(|exec| exec.vi().next_framebuffer.map(RdramAddr::offset));
    if crate::has_gpu_resident_ranges() {
        let (due_sp_dmas, due_si_write_range) = with_host(|host| {
            let sp_busy = host.device_fabric.sp_dma_busy();
            let si_writes_rdram = host
                .pending_si_completion
                .is_some_and(|pending| pending.request.kind != fn64_runtime::SiDmaKind::DramToPif);
            if !sp_busy && !si_writes_rdram {
                return ([None; 2], None);
            }
            let snap = host.device_fabric.evidence_snapshot();
            let rdram_len = host.runtime_rdram_len;
            let sp_due = sp_busy
                && snap.scheduled_events.iter().any(|ev| {
                    ev.kind == fn64_runtime::ScheduledDeviceEventKind::SpDma && ev.at.get() <= now
                });
            let sp_requests = if sp_due {
                [
                    snap.active_sp_dma
                        .map(|active| (active.request, rdram_len)),
                    snap.queued_sp_dma.map(|queued| (queued, rdram_len)),
                ]
            } else {
                [None; 2]
            };
            let si_due = si_writes_rdram
                && snap.scheduled_events.iter().any(|ev| {
                    ev.kind == fn64_runtime::ScheduledDeviceEventKind::Si && ev.at.get() <= now
                });
            let si_range = if si_due {
                host.pending_si_completion.and_then(|pending| {
                    let count = pending.request.installed_bytes(rdram_len);
                    let start = pending.request.dram_addr.offset();
                    let end = start.checked_add(u32::try_from(count).ok()?)?;
                    (count > 0)
                        .then(|| fn64_render::ir::PhysicalRange::try_new(start, end).ok())
                        .flatten()
                })
            } else {
                None
            };
            (sp_requests, si_range)
        });
        for (request, rdram_len) in due_sp_dmas.into_iter().flatten() {
            let installed_cap = rdram_len.min(fn64_runtime::rdram::DEFAULT_RDRAM_SIZE);
            let line_len = request.line_len();
            let row_stride = line_len + request.skip();
            for row in 0..request.line_count() {
                let offset = request.dram_addr.offset() as usize + row * row_stride;
                let installed = installed_cap.saturating_sub(offset).min(line_len);
                if installed == 0 {
                    continue;
                }
                let (Ok(start), Ok(len)) = (u32::try_from(offset), u32::try_from(installed)) else {
                    continue;
                };
                let Some(end) = start.checked_add(len) else {
                    continue;
                };
                if let Ok(range) = fn64_render::ir::PhysicalRange::try_new(start, end) {
                    match request.direction {
                        fn64_runtime::SpDmaDirection::RdramToRsp => {
                            let _ = crate::sync_gpu_resident_rdram_range(range);
                        }
                        fn64_runtime::SpDmaDirection::RspToRdram => {
                            crate::sync_and_invalidate_gpu_resident_rdram_range(range);
                        }
                    }
                }
            }
        }
        if let Some(range) = due_si_write_range {
            crate::sync_and_invalidate_gpu_resident_rdram_range(range);
        }
    }
    let host_advance = with_host(|host| -> Result<_, String> {
        let pending_pi = host.pending_pi_completions.front().copied();
        let pending_si = host.pending_si_completion;
        let sp_memory = host
            .device_fabric
            .sp_dma_busy()
            .then_some((host.runtime_rdram, host.runtime_rdram_len));
        let memory = [
            pending_pi.map(|pending| (pending.rdram, pending.rdram_len)),
            pending_si.and_then(|pending| match pending.owner {
                PendingSiCompletionOwner::ProcessRdram { rdram, rdram_len } => {
                    Some((rdram, rdram_len))
                }
                PendingSiCompletionOwner::OsEvent | PendingSiCompletionOwner::PfsIsPlug(_) => None,
            }),
            sp_memory,
        ]
        .into_iter()
        .flatten()
        .fold(
            None::<(*mut u8, usize)>,
            |combined, (ptr, len)| match combined {
                Some((prior_ptr, prior_len)) => {
                    assert_eq!(
                        prior_ptr, ptr,
                        "concurrent device requests reference different process RDRAM allocations"
                    );
                    Some((ptr, prior_len.max(len)))
                }
                None => Some((ptr, len)),
            },
        );
        let mut raw_save_operations = Vec::new();
        let mut raw_controller_operations = Vec::new();
        let mut raw_committed_polls = Vec::new();
        let mut raw_pif_fault: Option<String> = None;
        let mut resolved_cartridge_save: Option<CartridgeSaveType> = None;
        let runtime_rdram = (!host.runtime_rdram.is_null()
            && host.runtime_rdram_len >= fn64_runtime::rdram::DEFAULT_RDRAM_SIZE)
            .then_some((host.runtime_rdram as *const u8, host.runtime_rdram_len));
        let pi_dma_epoch =
            std::cell::Cell::new(host.device_fabric.completed_rom_to_rdram_dmas());
        let ai_busy_before =
            (host.device_fabric.ai_status() & fn64_runtime::AI_STATUS_BUSY) != 0;
        let fabric = &mut host.device_fabric;
        let sections = &mut host.sections;
        let pending_pi_completions = &host.pending_pi_completions;
        let mut pi_complete_cursor = 0usize;
        let mut apply_pi_static_mirror =
            |completion: fn64_runtime::DmaCompletion, pi_dma: &fn64_runtime::PiDma<_>| {
                if completion.direction == DmaDirection::ToRdram
                    && matches!(completion.device, fn64_runtime::PiDeviceAddress::RomOffset(_))
                {
                    pi_dma_epoch.set(pi_dma_epoch.get().wrapping_add(1));
                }
                let pending = pending_pi_completions
                    .get(pi_complete_cursor)
                    .copied()
                    .expect("PI hardware completed without OS-side completion metadata");
                pi_complete_cursor += 1;
                if let (Some(blocks), fn64_runtime::PiDeviceAddress::RomOffset(rom_offset)) =
                    (completion.blocks(), completion.device)
                {
                    if let Some(static_off) =
                        sections.plan_static_mirror(rom_offset, blocks.fetched())
                    {
                        let mut bytes = vec![0u8; blocks.fetched() as usize];
                        pi_dma.read_rom_dma_bytes(rom_offset, &mut bytes);
                        let storage =
                            unsafe { fn64_runtime::RdramPtr::from_storage_ptr(pending.rdram) };
                        for run in blocks.runs() {
                            let mirror = static_off
                                .checked_add(run.dram - completion.dram_addr.offset())
                                .filter(|at| at.checked_add(run.len).is_some())
                                .expect("PI mirror logical address overflow");
                            let run_bytes = &bytes[run.fetched as usize..][..run.len as usize];
                            for (at, &byte) in (mirror..).zip(run_bytes) {
                                unsafe { storage.write_u8(RdramAddr::from_offset(at), byte) };
                            }
                            #[cfg(feature = "recomp-rs")]
                            fn64_cpu_runtime::notify_pi_dma_write(mirror, run.len);
                        }
                    }
                }
            };
        let notifications = if let Some((rdram, rdram_len)) = memory {
            assert!(
                !rdram.is_null(),
                "pending device DMA has a null RDRAM pointer"
            );
            // SAFETY: every managed start records the live caller allocation
            // and every raw start uses the process allocation registered by
            // boot_thread0. This raw-pointer adapter deliberately does not
            // manufacture a second `&mut [u8]` while typed recompiled code's
            // dormant RDRAM view exists across a coroutine suspension.
            #[cfg(feature = "recomp-rs")]
            fn64_cpu_runtime::runtime::RdramOwner::assert_publisher(rdram);
            let mut committed = notify_committed_dma_write;
            let mut view = unsafe {
                fn64_runtime::ProcessDmaMemory::from_raw_parts(rdram, rdram_len, &mut committed)
            };
            let mut dom2_handler = crate::save::FlashDom2DmaHandler::new(&mut host.flash);
            fabric
                .advance_to_with_hooks_and_dom2_handler(
                    fn64_runtime::EmulatedInstant::new(now),
                    &mut view,
                    stop_before_unjoined_dpc,
                    |device_time, pif_ram, pi_dma| {
                        raw_save_operations.extend(pi_dma.take_save_operations());
                        let observations = crate::si::try_execute_controller_pif(
                            Cycles::new(device_time.get()),
                            pif_ram,
                            pi_dma,
                            crate::si::DeferredEepromProbeContext {
                                rdram: runtime_rdram,
                                pi_dma_epoch: pi_dma_epoch.get(),
                            },
                        );
                        if raw_pif_fault.is_none() {
                            raw_pif_fault = observations.fault;
                        }
                        if let Some(save_type) = observations.resolved_cartridge_save {
                            resolved_cartridge_save = Some(save_type);
                        }
                        raw_save_operations.extend(observations.save_operations);
                        raw_controller_operations.extend(observations.controller_operations);
                        raw_committed_polls.extend(observations.committed_polls);
                        raw_save_operations.extend(pi_dma.take_save_operations());
                    },
                    |_, image| crate::si::gate_pif_execution(image),
                    &mut apply_pi_static_mirror,
                    &mut dom2_handler,
                )
                .map_err(|error| format!("device advance failed: {error}"))
        } else {
            let mut empty = fn64_runtime::RdramViewMut::from_storage(&mut []);
            fabric
                .advance_to_with_hooks(
                    fn64_runtime::EmulatedInstant::new(now),
                    &mut empty,
                    stop_before_unjoined_dpc,
                    |device_time, pif_ram, pi_dma| {
                        raw_save_operations.extend(pi_dma.take_save_operations());
                        let observations = crate::si::try_execute_controller_pif(
                            Cycles::new(device_time.get()),
                            pif_ram,
                            pi_dma,
                            crate::si::DeferredEepromProbeContext {
                                rdram: runtime_rdram,
                                pi_dma_epoch: pi_dma_epoch.get(),
                            },
                        );
                        if raw_pif_fault.is_none() {
                            raw_pif_fault = observations.fault;
                        }
                        if let Some(save_type) = observations.resolved_cartridge_save {
                            resolved_cartridge_save = Some(save_type);
                        }
                        raw_save_operations.extend(observations.save_operations);
                        raw_controller_operations.extend(observations.controller_operations);
                        raw_committed_polls.extend(observations.committed_polls);
                        raw_save_operations.extend(pi_dma.take_save_operations());
                    },
                    |_, image| crate::si::gate_pif_execution(image),
                    &mut apply_pi_static_mirror,
                )
                .map_err(|error| format!("device clock advance failed: {error}"))
        };
        let notifications = notifications?;
        if let Some(message) = raw_pif_fault {
            return Err(message);
        }

        if let Some(save_type) = resolved_cartridge_save {
            host.cartridge_save = CartridgeSaveEvidenceSnapshot::Configured(save_type);
            clear_deferred_dom2_save_resolver();
        }
        raw_save_operations.extend(host.device_fabric.pi_dma_mut().take_save_operations());
        host.save_operations.extend(raw_save_operations);
        host.controller_operations.extend(raw_controller_operations);
        let mut events = Vec::new();
        let mut saw_ai_complete = false;
        let mut vi_retrace_at = None;
        let mut overlays = Vec::new();
        for notification in notifications {
            match notification {
                DeviceNotification::PiDmaComplete(completion) => {
                    let pending = host
                        .pending_pi_completions
                        .pop_front()
                        .expect("PI hardware completed without OS-side completion metadata");
                    assert_eq!(
                        pending.request,
                        PiDmaRequest {
                            direction: completion.direction,
                            dram_addr: completion.dram_addr,
                            device: completion.device,
                            len: completion.len,
                        },
                        "PI completion does not match the sole in-flight request"
                    );

                    if let (
                        Some(written_end),
                        fn64_runtime::PiDeviceAddress::RomOffset(rom_offset),
                    ) = (
                        completion.blocks().and_then(|blocks| blocks.written_end()),
                        completion.device,
                    ) {
                        let start = completion.dram_addr.offset();
                        overlays.push((rom_offset, start | 0x8000_0000, written_end - start));
                    }
                    match pending.owner {
                        PendingPiCompletionOwner::Managed {
                            ret_queue: Some(queue_addr),
                            ret_mesg,
                        } => {
                            events.push(ReadyNotification::External(ExternalEvent::DirectPost {
                                queue_addr,
                                msg: ret_mesg,
                            }));
                        }
                        PendingPiCompletionOwner::Managed {
                            ret_queue: None, ..
                        } => {}
                        PendingPiCompletionOwner::RawOsEvent => {
                            if host_owns_interrupts {
                                const OS_EVENT_PI: u32 = 8;
                                events.push(ReadyNotification::External(ExternalEvent::OsEvent(
                                    OS_EVENT_PI,
                                )));
                            }
                        }
                    }
                    if let Some(next) = host.pending_pi_completions.front().copied() {
                        host.device_fabric
                            .start_pi_dma(next.request)
                            .unwrap_or_else(|error| {
                                panic!(
                                    "PI manager could not start queued request {:?}: {error}",
                                    next.request
                                )
                            });
                        if next.bytes_committed {
                            // The managed shim already moved this transfer's
                            // bytes at issue time; copying again at the
                            // deadline would clobber any guest write landed
                            // since. Raw-MMIO transfers (bytes_committed
                            // false) keep their deadline-commit semantics via
                            // the fabric's uncommitted path.
                            host.device_fabric.mark_admitted_pi_dma_bytes_precommitted();
                        }
                    }
                }
                DeviceNotification::AiDmaComplete(request) => {
                    saw_ai_complete = true;
                    crate::ai_stages::note_ai_completed(host, request);
                    if host_owns_interrupts {
                        const OS_EVENT_AI: u32 = 6;
                        events.push(ReadyNotification::External(ExternalEvent::OsEvent(
                            OS_EVENT_AI,
                        )));
                    }
                }
                DeviceNotification::AiDmaStarted(start) => {
                    crate::ai_stages::note_ai_started(host, start.id);
                    crate::task_dispatch::notify_audio_dma_started(start);
                }
                DeviceNotification::SiDmaComplete(request) => {
                    if crate::boot_probe_enabled() {
                        eprintln!("[boot-probe] SiDmaComplete delivered at now={now}");
                    }
                    let pending = host
                        .pending_si_completion
                        .take()
                        .expect("SI hardware completed without OS-side completion metadata");
                    assert_eq!(pending.request, request, "SI completion request drifted");
                    match pending.owner {
                        PendingSiCompletionOwner::PfsIsPlug(mut transaction) => {
                            transaction.bitpattern = crate::si::pak_bitpattern_after_swaps(
                                transaction.bitpattern,
                                host.device_fabric.pif_ram(),
                            );
                            let replaced = host
                                .completed_pfs_is_plug
                                .insert(transaction.thread, transaction);
                            assert!(
                                replaced.is_none(),
                                "osPfsIsPlug completion collided with an unconsumed transaction for thread {}",
                                transaction.thread
                            );
                            events.push(ReadyNotification::External(ExternalEvent::DirectPost {
                                queue_addr: transaction.queue,
                                msg: transaction.message,
                            }));
                        }
                        PendingSiCompletionOwner::ProcessRdram { .. } => {
                            if host_owns_interrupts {
                                const OS_EVENT_SI: u32 = 5;
                                events.push(ReadyNotification::External(ExternalEvent::OsEvent(
                                    OS_EVENT_SI,
                                )));
                            }
                        }
                        PendingSiCompletionOwner::OsEvent => {
                            const OS_EVENT_SI: u32 = 5;
                            events.push(ReadyNotification::External(ExternalEvent::OsEvent(
                                OS_EVENT_SI,
                            )));
                        }
                    }
                }
                DeviceNotification::PifControlComplete { interrupt, .. } => {
                    if host_owns_interrupts {
                        retain_host_interrupt_route(host, interrupt);
                    }
                }
                DeviceNotification::ViRetrace { at } => {
                    assert_eq!(
                        host.device_fabric.now(),
                        at,
                        "VI retrace notification escaped its device deadline"
                    );
                    let had_pending_mode = latch_pending_vi_mode_common(host);
                    if let Some(control) = host.pending_vi_control.take() {
                        require_no_mmio_write_effect(
                            host.device_fabric
                                .write_mmio(MmioAddr::new(VI_MMIO_BASE), control),
                            "VI special-feature latch failed",
                        );
                    }
                    if let Some(scale) = host.pending_vi_x_scale.take() {
                        assert!(
                            host.active_vi_mode.is_some(),
                            "osViSetXScale reached retrace without a latched OSViMode"
                        );
                        host.active_vi_x_scale = scale;
                    }
                    if let Some(scale) = host.pending_vi_y_scale.take() {
                        assert!(
                            host.active_vi_mode.is_some(),
                            "osViSetYScale reached retrace without a latched OSViMode"
                        );
                        host.active_vi_y_scale = scale;
                    }
                    if let Some(mode) = host.active_vi_mode {
                        let field = host.device_fabric.vi_field() as usize;
                        latch_vi_mode_field(host, mode, field, pending_vi_framebuffer);
                    } else if let Some(framebuffer) = pending_vi_framebuffer {
                        require_no_mmio_write_effect(
                            host.device_fabric
                                .write_mmio(MmioAddr::new(0xA440_0004), framebuffer),
                            "VI framebuffer-origin latch failed",
                        );
                    }
                    let vi_registers = read_vi_scanout_registers(&mut host.device_fabric);
                    let words = vi_registers.words();
                    if crate::boot_probe_enabled() {
                        let device = host.device_fabric.snapshot();
                        eprintln!(
                            "[boot-probe] VI retrace at={} pending_mode={} active_mode={} pending_framebuffer={pending_vi_framebuffer:?} mi_pending={:#04x} mi_mask={:#04x} words={words:08x?}",
                            at.get(),
                            had_pending_mode,
                            host.active_vi_mode.is_some(),
                            device.mi_pending,
                            device.mi_mask,
                        );
                    }
                    let scanout = fn64_render::ViScanoutState::Registers(vi_registers);
                    vi_retrace_at = Some(at.get());
                    events.push(ReadyNotification::ViRetrace {
                        scanout,
                        retrace_at: at,
                    });
                }
                DeviceNotification::RcpTaskComplete(completion) => {
                    if completion == fn64_runtime::RcpTaskCompletion::Dp {
                        crate::render_observation::observe_render_batch_dp_completion(
                            host.device_fabric.now(),
                        );
                    }
                    if host_owns_interrupts {
                        let code = match completion {
                            fn64_runtime::RcpTaskCompletion::Sp => 4,
                            fn64_runtime::RcpTaskCompletion::Dp => 9,
                        };
                        events.push(ReadyNotification::External(ExternalEvent::OsEvent(code)));
                    }
                }
            }
        }
        let ai_busy_after =
            (host.device_fabric.ai_status() & fn64_runtime::AI_STATUS_BUSY) != 0;
        Ok((
            events,
            overlays,
            raw_committed_polls,
            saw_ai_complete,
            vi_retrace_at,
            ai_busy_before,
            ai_busy_after,
        ))
    });
    let (
        events,
        overlays,
        committed_polls,
        saw_ai_complete,
        vi_retrace_at,
        ai_busy_before,
        ai_busy_after,
    ) = match host_advance {
        Ok(result) => result,
        Err(message) => {
            return Err(crate::guest_crash::raise_or_return_fault(
                "advance_virtual_time",
                message,
            ));
        }
    };
    // Detect AI FIFO BUSY -> idle transitions independently of nonzero
    // `AiDmaComplete` notifications so a queued masked-zero-length transfer
    // retiring silently still arms host-only idle silence pacing.
    if (ai_busy_before || saw_ai_complete) && !ai_busy_after {
        crate::task_dispatch::note_audio_dma_completed_idle(now);
    }
    if let Some(at) = vi_retrace_at {
        if !ai_busy_after {
            crate::task_dispatch::flush_audio_idle_silence_to(at, false);
        }
    }

    #[cfg(feature = "recomp-rs")]
    crate::recompiled::process_live_executable_writes_from_host();

    for (rom_start, dest_vram, len) in overlays {
        note_dma_overlay_load(rom_start, dest_vram, len);
    }
    let mut committed_vi_ticks = 0u32;
    let mut presentations = Vec::new();
    if !events.is_empty() {
        let (vi_ticks, collected_presentations) = with_executor(|exec| {
            // Interleaving closed here: checkpoint suspend -> PI/SI byte
            // commit, AI drain, or VI mode/framebuffer latch -> device state
            // current -> MI source -> OS message -> later coroutine resume.
            // DeviceFabric has completed hardware state and MI before this
            // loop; `deliver_vi_retrace` then latches manager/presentation
            // state in the same executor borrow immediately before its two
            // queue writes. No coroutine can resume between those steps.
            let mut vi_ticks = 0u32;
            let mut presentations = Vec::new();
            let kernel_authority = exec.kernel_authority_evidence_snapshot();
            for notification in events {
                match notification {
                    ReadyNotification::External(event) => {
                        // Interleaving closed here: hardware completion and MI
                        // raise precede this sole kernel-delivery owner. A
                        // GuestKernel executor must vector on its next block
                        // boundary; allowing this host post as well would let
                        // the same interrupt wake a queue twice.
                        assert!(
                            matches!(
                                kernel_authority,
                                fn64_runtime::KernelAuthorityEvidenceSnapshot::HostKernel
                            ),
                            "device interrupt produced host delivery while GuestKernel owns RCP interrupt delivery: {event:?}"
                        );
                        if let ExternalEvent::OsEvent(code) = event {
                            if !exec.event_table_contains(code) {
                                continue;
                            }
                        }
                        exec.inject_event(event);
                    }
                    ReadyNotification::ViRetrace {
                        scanout,
                        retrace_at,
                    } => {
                        vi_ticks = vi_ticks.saturating_add(1);
                        if matches!(
                            kernel_authority,
                            fn64_runtime::KernelAuthorityEvidenceSnapshot::HostKernel
                        ) {
                            exec.deliver_vi_retrace();
                        }
                        // VI_ORIGIN addresses 24 bits. An origin in an empty RDRAM
                        // slot reads black for this field without aliasing installed RAM.
                        // An active RGBA16 origin with bit 0 set cannot address whole
                        // halfwords; floor it to a halfword boundary for scanout while
                        // preserving the raw 24-bit register value in DeviceFabric
                        // (docs/HARDWARE-AMBIGUITY.md entry 62).
                        let mut blanked = exec.vi().blanked;
                        let mut scanout = scanout;
                        if let Some(regs) = scanout.registers() {
                            if !blanked
                                && regs.status() & 3 >= 2
                                && regs.active_window().is_some()
                            {
                                if regs.origin() as usize
                                    >= fn64_runtime::rdram::DEFAULT_RDRAM_SIZE
                                {
                                    fn64_diag::hit_words(
                                        fn64_diag::Kind::Unmodeled,
                                        "read.vi_unpopulated_zero",
                                        &[census_rdram_region(u64::from(regs.origin()))],
                                    );
                                    blanked = true;
                                } else if regs.status() & 3 == 2 && regs.origin() & 1 != 0 {
                                    fn64_diag::hit_words(
                                        fn64_diag::Kind::Unmodeled,
                                        "read.vi_unaligned_origin_mask",
                                        &[2],
                                    );
                                    let mut words = regs.words();
                                    words[1] &= !1;
                                    scanout = fn64_render::ViScanoutState::Registers(
                                        fn64_render::ViScanoutRegisters::from_words(words),
                                    );
                                }
                            }
                        }
                        presentations.push((
                            fn64_render::ViPresentation {
                                blanked,
                                fade: exec.vi().fade,
                                repeat_line: exec.vi().repeat_line,
                                scanout,
                                noise_seed: retrace_at.get(),
                            },
                            retrace_at,
                        ));
                    }
                }
            }
            (vi_ticks, presentations)
        });
        committed_vi_ticks = vi_ticks;
        crate::vi::note_retrace_ticks(vi_ticks);
        presentations = collected_presentations;
    }

    if !crate::extension::has_installed_extension() {
        for (presentation, retrace_at) in presentations {
            crate::save_moment_census::on_vi_opportunity(retrace_at.get());
            crate::task_dispatch::present_render_backend(presentation, retrace_at);
            crate::memory_rules::execute_on_vi_boundary(retrace_at);
        }
    } else if !presentations.is_empty() || !committed_polls.is_empty() {
        // Dispatch after all host, fabric, and executor borrows are released.
        // Merge committed polls and VI presentations by emulated cycle, stable
        // within kind, with poll strictly before VI on same-cycle ties.
        let mut poll_iter = committed_polls.into_iter().peekable();
        let mut vi_iter = presentations.into_iter().peekable();
        loop {
            let take_poll = match (poll_iter.peek(), vi_iter.peek()) {
                (Some(poll), Some((_, retrace_at))) => poll.at.get() <= retrace_at.get(),
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            if take_poll {
                if let Some(poll) = poll_iter.next() {
                    crate::extension::execute_on_poll_boundary(poll.at, poll.pads);
                }
            } else if let Some((presentation, retrace_at)) = vi_iter.next() {
                crate::save_moment_census::on_vi_opportunity(retrace_at.get());
                crate::task_dispatch::present_render_backend(presentation, retrace_at);
                crate::memory_rules::execute_on_vi_boundary(retrace_at);
                crate::extension::execute_on_vi_boundary(retrace_at);
            }
        }
    }
    crate::guest_crash::ensure_running()?;
    Ok(committed_vi_ticks)
}

// ---------------------------------------------------------------------
// PI/ROM seam: osCartRomInit / osEPiStartDma / osVirtualToPhysical /
// osCreatePiManager / __osSiRawStartDma / osSetIntMask / osInitialize /
// osAiSetFrequency / osSpTaskYielded.
// ---------------------------------------------------------------------

/// `osCartRomInit(void) -> OSPiHandle*` -- no arguments (verified: every
/// real call site is `osCartRomInit_recomp(rdram, ctx)` with no register
/// setup beforehand). The PI engine remains host-owned, but the returned
/// pointer is not optional or opaque: guest code dereferences the handle's
/// public `transferInfo` fields before calling the host DMA shim. Return the
/// game-owned BSS address registered by [`set_cart_rom_handle_vram`].
///
/// OoT exposed the old no-op at `AudioLoad_Dma` ROM PC `0x800B824C`: its
/// aligned `sw $t1, 0x14($a0)` consumed `gAudioCtx.cartHandle`, which
/// `AudioLoad_Init` had populated from this return value. Leaving `$v0`
/// untouched propagated a stale, unaligned address into that store. The C
/// lane's raw memory macro tolerated the host-unaligned write; typed Rust's
/// alignment trap correctly refused it.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osCartRomInit_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osCartRomInit_recomp", || {
        with_pi_dma("osCartRomInit_recomp", |_dma| {});
        let (handle_vram, timing) = with_host(|host| {
            let handle_vram = host.cart_rom_handle_vram.unwrap_or_else(|| {
                panic!(
                    "osCartRomInit_recomp: no guest OSPiHandle address registered -- call \
                 fn64_abi::set_cart_rom_handle_vram with the ROM's aligned __CartRomHandle \
                 BSS address before boot"
                )
            });
            (
                handle_vram,
                host.device_fabric
                    .pi_domain_timing(fn64_runtime::PiDomain::Domain1),
            )
        });
        unsafe {
            write_epi_handle(
                rdram,
                handle_vram,
                DEVICE_TYPE_CART,
                fn64_runtime::PiDomain::Domain1,
                timing,
                0xb000_0000,
            )
        };
        let ctx = unsafe { &mut *ctx };
        ctx.r2 = (handle_vram as i32 as i64) as u64;
    })
}

/// `osEPiStartDma(OSPiHandle *handle, OSIoMesg *mb, s32 direction)` --
/// `a0`=handle (`ctx->r4`, decoded through the public `OSPiHandle` layout),
/// `a1`=mb (`ctx->r5`, an `OSIoMesg*`), `a2`=direction (`ctx->r6`,
/// `OS_READ`=0/`OS_WRITE`=1 per the public manual).
///
/// The `OSIoMesg` field offsets are byte-verified against the OoT decomp
/// header (`oot-decomp/include/ultra64/pi.h`) AND cross-checked against
/// DmaMgr's own stack-struct build in OOTU `funcs_0.c`
/// `DmaMgr_DmaRomToRam` (asm 0x800008F0-0x80000900): `OSIoMesgHdr` is only
/// 0x08 bytes (`type` +0x0, `pri` +0x2, `status` +0x3, `retQueue` +0x4),
/// so `dramAddr` is at +0x8, `devAddr` at +0xC, `size` at +0x10. A prior
/// wave wrongly assumed a 0xC (3-word) header and read every body field
/// +0x4 too high (size fell on the unwritten +0x14, reading 0) -- the OoT
/// `DmaMgr_Init` dmadata-DMA hang. See the inline comment at the field
/// reads below for the full store-to-field mapping. The DMA completion posts
/// through `Executor::inject_event(DirectPost)` -- the same "ONE explicit
/// host-side injection point" every other completion source uses
/// (`docs/DESIGN.md` section 2).
///
/// ## Correction (2026-07-14): must set `ctx.r2` (the `$v0` return value)
///
/// A prior wave never wrote a return value at all, leaving `ctx.r2` at
/// whatever stale value the caller's own earlier computation left there.
/// Real `osEPiStartDma` returns `s32`: 0 on successful enqueue, -1 if
/// `!__osPiDevMgr.active` (byte-identical shape confirmed against WCW
/// Revenge's `func_800219B0`,
/// `aki-recomp/refs/WCWnWoRevengeRecomp/disasm/libultra.md` ~line 213).
/// `examples/wm2000-boot`'s real boot run surfaced the consequence: the
/// chunked-DMA loop in NWXE's `func_80000660`
/// (`aki-recomp/games/NWXE/RecompiledFuncs/funcs_0.c`, asm
/// 0x800006E4-0x800006FC) re-issues `osEPiStartDma` while `$v0 != 0` and
/// only falls through to a blocking `osRecvMesg` once `$v0` reads exactly
/// 0 -- with `ctx.r2` never written, that test read garbage left over from
/// an earlier instruction (observed non-zero), so the loop re-issued the
/// same DMA chunk forever: a real, tens-of-seconds unbounded recompiled loop,
/// not a missing host model. This shim now schedules the shared deterministic
/// PI fabric and returns before bytes move. A request to write the read-only
/// cartridge ROM returns -1; successful starts return 0, and the host clock
/// later commits bytes/status/MI before posting completion. Missing host
/// wiring still traps loudly rather than being misreported as contention.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osEPiStartDma_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osEPiStartDma_recomp", || {
        unsafe { epi_start_dma_impl(rdram, ctx, true) }
    })
}

pub(crate) unsafe fn epi_start_dma_impl(rdram: *mut u8, ctx: *mut RecompContext, use_handle: bool) {
    let ctx = unsafe { &mut *ctx };
    let mb_addr = RdramAddr::from_gpr(ctx.r5);
    let direction = if ctx.r6 == 0 {
        DmaDirection::ToRdram
    } else {
        DmaDirection::FromRdram
    };

    // OSIoMesg layout, byte-verified against the OoT decomp header
    // `oot-decomp/include/ultra64/pi.h`: `OSIoMesgHdr` is 0x08 bytes
    // (`u16 type` +0x0, `u8 pri` +0x2, `u8 status` +0x3, `OSMesgQueue*
    // retQueue` +0x4), NOT the 3-word (0xC) header a prior wave assumed.
    // The body follows immediately: `dramAddr` +0x8, `devAddr` +0xC,
    // `size` +0x10, `piHandle` +0x14. This exactly matches DmaMgr's own
    // struct build in OOTU `funcs_0.c` DmaMgr_DmaRomToRam (mb = $sp+0x70):
    // `sb $zero,0x72` (pri/status, +0x2), `sw $s6,0x74` (retQueue, +0x4),
    // `sw $s4,0x78` (dramAddr = a1/RAM dest, +0x8, asm 0x800008FC),
    // `sw $s2,0x7C` (devAddr = a0/romStart, +0xC, asm 0x800008F8),
    // `sw $s0,0x80` (size = chunk, +0x10, asm 0x80000900). The prior +0x4-
    // shifted offsets read dramAddr as retMesg, devAddr as dramAddr, size
    // as devAddr, and size from unwritten +0x14 (=0) -- the OoT DmaMgr_Init
    // hang: the dmadata DMA delivered len=0 and MEM_W(dest+4)!=0x1060 ->
    // Fault_AddHungupAndCrash (assert 0x345). There is no `retMesg` field.
    //
    // Correction (this wave): a prior wave called `read_stack_word` (which
    // itself calls `RdramAddr::from_gpr`, subtracting the KSEG0 base) with
    // `mb_addr.offset()` -- an ALREADY-rdram-relative offset (KSEG0 already
    // subtracted once, on line computing `mb_addr` above). Subtracting
    // KSEG0 a SECOND time produced a wildly wrong address, first caught by
    // `examples/wm2000-boot`'s actual boot run (a real EXC_BAD_ACCESS deep
    // in this function once boot finally reached its first real PI DMA,
    // thread 6's `func_800222D8` -> ... -> `osEPiStartDma_recomp` call
    // chain). Fixed via `read_offset_word` (below), a sibling helper that
    // takes an ALREADY-resolved rdram offset and does no further KSEG0
    // translation -- the two helpers now have distinct names specifically
    // so this class of double-translation mistake doesn't recur silently at
    // a future call site (per `AGENTS.md`'s "mechanism over patch": fixing
    // just this one call site without a differently-named sibling helper
    // would leave the same trap for the next `RdramAddr`-holding caller).
    let ret_queue = read_offset_word(rdram, mb_addr.offset(), 0x4);
    // No `retMesg` field exists (OSIoMesgHdr ends at retQueue); DmaMgr's
    // osRecvMesg waits on retQueue with a NULL msg-out pointer, so post a 0.
    let ret_mesg = 0u32;
    // dramAddr is a raw vram POINTER the game computed the normal way (e.g.
    // `&someBuffer`), same as any other vram value -- it needs the SAME
    // KSEG0 translation `RdramAddr::from_gpr` performs, not
    // `RdramAddr::from_offset` (which assumes the value is ALREADY an
    // rdram-relative offset with no translation needed). Using
    // `from_offset` here was a real bug (this field's value is a raw vram
    // address like any other, not a pre-resolved offset) -- caught by this
    // wave's own regression test after the sibling double-translation bug
    // (see the correction note above `read_offset_word`'s introduction).
    let dram_addr = RdramAddr::from_gpr(read_offset_word(rdram, mb_addr.offset(), 0x8) as u64);
    let dev_addr = read_offset_word(rdram, mb_addr.offset(), 0xC);
    let len = read_offset_word(rdram, mb_addr.offset(), 0x10);
    let device = if use_handle {
        unsafe { resolve_epi_device_address(rdram, ctx.r4, dev_addr, "osEPiStartDma_recomp") }
    } else {
        unsafe { resolve_rom_base_device_address(rdram, dev_addr, "osPiStartDma_recomp") }
    };
    if crate::boot_probe_enabled() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static CALLS: AtomicU32 = AtomicU32::new(0);
        let n = CALLS.fetch_add(1, Ordering::Relaxed);
        if n < 12 || n.is_multiple_of(65536) {
            eprintln!(
                "[boot-probe] osEPiStartDma handle={:#010x} dev={:#x}",
                ctx.r4 as u32,
                read_offset_word(rdram, mb_addr.offset(), 0xC)
            );
        }
    }

    let request = PiDmaRequest {
        direction,
        dram_addr,
        device,
        len,
    };
    let logical_end = usize::try_from(request.rdram_end().unwrap_or_else(|| {
        panic!(
            "osEPiStartDma_recomp: PI DMA RDRAM range overflow -- OSIoMesg at {:#010x} carries \
             dramAddr offset {:#010x} + size {len:#010x} (devAddr {dev_addr:#010x}); a garbage \
             size like this usually means the guest OSIoMesg was never initialized by the code \
             that owns it",
            mb_addr.offset(),
            dram_addr.offset(),
        )
    }))
    .expect("PI DMA RDRAM extent exceeds usize");
    let required_len = logical_end
        .checked_add(3)
        .expect("PI DMA RDRAM storage extent overflow")
        & !3;
    let ret_queue = (ret_queue != 0).then(|| RdramAddr::from_gpr(ret_queue as u64));
    let result = start_timed_pi_dma(
        rdram,
        required_len,
        request,
        PendingPiCompletionOwner::Managed {
            ret_queue,
            ret_mesg,
        },
        "osEPiStartDma_recomp",
    );
    // libultra's managed start only queues the request for the PI manager
    // and returns 0; the one refusal fn64 models as -1 is a write to
    // read-only cartridge ROM. Any other fault means the transfer can never
    // complete, and returning -1 would leave the caller blocked on a queue
    // nothing will ever post.
    ctx.r2 = match result {
        Ok(()) => 0,
        Err(DeviceFault::PiTransfer(PiDmaError::ReadOnlyDevice { .. })) => u64::MAX,
        Err(fault) => trap_epi_handle(
            if use_handle { "osEPiStartDma_recomp" } else { "osPiStartDma_recomp" },
            format_args!(
                "managed PI transfer {direction:?} devAddr {dev_addr:#010x} -> {device:?}, \
                 dramAddr {:#010x}, size {len:#x} cannot start: {fault:?}",
                dram_addr.offset()
            ),
        ),
    };
}

/// `osEPiRawStartDma(OSPiHandle *handle, s32 direction, u32 devAddr,
/// void *vAddr, u32 nbytes) -> s32`. The fifth o32 argument is at `sp+0x10`.
/// The public manual requires a two-byte transfer size/device alignment and
/// eight-byte RDRAM alignment; [`start_raw_pi_dma`] enforces those constraints
/// for ROM reads and save-device reads/writes. A write directed at the
/// read-only cartridge ROM returns -1 without posting a managed completion.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osEPiRawStartDma_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osEPiRawStartDma_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let direction = match ctx.r5 as u32 {
            0 => DmaDirection::ToRdram,
            1 => DmaDirection::FromRdram,
            value => panic!("osEPiRawStartDma_recomp: invalid direction {value}"),
        };
        let dram_addr = RdramAddr::from_gpr(ctx.r7);
        let len = unsafe { read_stack_word(rdram, ctx.r29, 0x10) };
        let device = unsafe {
            resolve_epi_device_address(rdram, ctx.r4, ctx.r6 as u32, "osEPiRawStartDma_recomp")
        };
        ctx.r2 = if start_raw_pi_dma(
            rdram,
            direction,
            dram_addr,
            device,
            len,
            "osEPiRawStartDma_recomp",
        ) {
            0
        } else {
            u64::MAX
        };
    })
}

/// `osVirtualToPhysical(void* vaddr) -> u32` -- KSEG0/1 virtual-to-physical
/// translation (M1-WORKLIST.md #15, highest call count in the whole
/// undefined set at 104x). Per the public libultra manual: for KSEG0/KSEG1
/// addresses (the only kind generated code passes -- MIPS o32 KSEG0 base
/// `0x80000000`/KSEG1 base `0xA0000000`), physical address is simply the
/// virtual address with the top 3 bits masked off (`vaddr & 0x1FFFFFFF`) --
/// documented, standard MIPS32 segment-translation arithmetic, not a
/// runtime-specific behavior. Returns the result in `ctx->r2` (`$v0`, the
/// o32 single-word return-value register).
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osVirtualToPhysical_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osVirtualToPhysical_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let vaddr = ctx.r4 as u32;
        ctx.r2 = (vaddr & 0x1FFF_FFFF) as u64;
    })
}

/// `osCreatePiManager(OSPri pri, OSMesgQueue *cmdQ, OSMesg *cmdBuf, s32
/// cmdMsgCnt)` -- spins up the PI-manager thread. Per `docs/DESIGN.md`
/// section 2's stackful-coroutine model, "the PI manager" is not a second
/// host thread in this design (there is exactly one executor thread) --
/// its role (serializing `osEPiStartDma` requests onto the single PI bus,
/// posting completions) is owned by the ABI manager queue in front of the
/// shared timed `DeviceFabric` used by `osEPiStartDma_recomp` and raw PI MMIO.
/// The fabric still has exactly one hardware transfer; accepted managed
/// requests wait FIFO behind it instead of observing `PiBusy` as an API error.
/// This shim's remaining setup effect is
/// registering `cmdQ` as a genuine `MesgQueue` (so a real ROM's own
/// `osSendMesg`/`osRecvMesg` calls against it, if any, behave correctly),
/// matching the one piece of `osCreatePiManager`'s documented contract this
/// milestone's evidence (rung 9) actually needs: a real, non-garbage
/// message queue existing at `cmdQ`'s address.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osCreatePiManager_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osCreatePiManager_recomp", || {
        let ctx = unsafe { &*ctx };
        let cmd_q = RdramAddr::from_gpr(ctx.r5);
        let cmd_msg_cnt = ctx.r7 as usize;
        with_executor(|exec| exec.create_mesg_queue(cmd_q, cmd_msg_cnt.max(1)));
    })
}

/// `__osPiGetAccess(void)` -- no arguments (verified: real call site
/// `funcs_0.c` asm 0x80001608, a bare `jal` with no register setup
/// immediately before it, same no-arg shape `osCartRomInit_recomp`'s doc
/// comment already established for this corpus's PI-bus bring-up
/// sequence). Real hardware effect: acquires the PI-bus mutex so this
/// thread has exclusive access for a following DMA/IO sequence. Per
/// `docs/DESIGN.md`'s single-executor-thread model there is no real
/// concurrent PI-bus contention to arbitrate (see `osSetIntMask_recomp`'s
/// doc comment for the identical reasoning already applied to the
/// interrupt-mask shim) -- a safe no-op beyond existing as a callable
/// symbol.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn __osPiGetAccess_recomp(_rdram: *mut u8, _ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__osPiGetAccess_recomp", || {})
}

/// `__osPiRelAccess(void)` -- no arguments (verified: both real call sites
/// in `funcs_0.c`, asm 0x80001628 and 0x800017B8, are bare `jal`s with no
/// register setup beforehand). Releases the mutex `__osPiGetAccess_recomp`
/// acquires; same no-op reasoning.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn __osPiRelAccess_recomp(_rdram: *mut u8, _ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("__osPiRelAccess_recomp", || {})
}

/// `osEPiReadIo(OSPiHandle *handle, u32 devAddr, void *dramAddr) -> s32` --
/// `a0`=handle (`ctx->r4`, the common handle/address/timing authority shared
/// with raw EPI DMA), `a1`=devAddr
/// (`ctx->r5`), `a2`=dramAddr (`ctx->r6`) -- verified against the real call
/// site (`funcs_0.c:2611`: `ctx->r4=MEM_W(...)` a handle-shaped global,
/// `ctx->r5=0x3C` a devAddr, `ctx->r6=sp+0x24` a stack dramAddr). Public
/// libultra manual: a SYNCHRONOUS single 4-byte cartridge-domain read (no
/// `OSIoMesg`/queue involved, unlike `osEPiStartDma`'s async multi-byte
/// transfer) -- reads one word directly from ROM at `devAddr` into
/// `*dramAddr`.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osEPiReadIo_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osEPiReadIo_recomp", || {
        unsafe { epi_read_io_impl(rdram, ctx, true) }
    })
}

pub(crate) unsafe fn epi_read_io_impl(rdram: *mut u8, ctx: *mut RecompContext, use_handle: bool) {
    let ctx = unsafe { &mut *ctx };
    let target = if use_handle {
        unsafe { resolve_epi_device_address(rdram, ctx.r4, ctx.r5 as u32, "osEPiReadIo_recomp") }
    } else {
        unsafe { resolve_rom_base_device_address(rdram, ctx.r5 as u32, "osPiReadIo_recomp") }
    };
    let dram_addr = RdramAddr::from_gpr(ctx.r6).offset() as usize;
    if let fn64_runtime::PiDeviceAddress::SramOffset(offset) = target {
        try_resolve_deferred_dom2_save(None);
        match with_host(classify_pi_dom2_addr2_device) {
            PiDom2Addr2Device::FlashRam => {
                let buf = sample_pi_word(crate::save::flash_mmio_read_word(offset)).to_be_bytes();
                let swz = [buf[3], buf[2], buf[1], buf[0]];
                unsafe {
                    std::ptr::copy_nonoverlapping(swz.as_ptr(), rdram.add(dram_addr), 4);
                }
                ctx.r2 = 0;
                return;
            }
            PiDom2Addr2Device::Unpopulated => {
                fn64_diag::hit(fn64_diag::Kind::Unmodeled, "read.pi_open_bus.dom2_addr2");
                let buf = sample_pi_word(pi_open_bus_word(
                    fn64_runtime::rom::PI_DOM2_ADDR2_BASE.wrapping_add(offset),
                ))
                .to_be_bytes();
                let swz = [buf[3], buf[2], buf[1], buf[0]];
                unsafe {
                    std::ptr::copy_nonoverlapping(swz.as_ptr(), rdram.add(dram_addr), 4);
                }
                ctx.r2 = 0;
                return;
            }
            PiDom2Addr2Device::SramBanked => {}
        }
    }
    let record_sram = with_pi_dma("osEPiReadIo_recomp", |dma| {
        let mut buf = [0u8; 4];
        let record_sram = match target {
            fn64_runtime::PiDeviceAddress::SramOffset(offset) => {
                dma.sram_read_into(offset, &mut buf);
                dma.save_len() == Some(fn64_runtime::SaveType::SramBanked.byte_len())
            }
            fn64_runtime::PiDeviceAddress::RomOffset(offset) => {
                let max_word_offset = (*PI_DOM1_ADDR2.end() - *PI_DOM1_ADDR2.start()) - 3;
                assert!(
                    offset & 3 == 0 && offset <= max_word_offset,
                    "osEPiReadIo_recomp: cartridge ROM offset {offset:#010x} must be 4-byte aligned \
                     within PI_DOM1_ADDR2 (0..={max_word_offset:#010x})"
                );
                if (offset as usize) >= dma.rom_len() {
                    buf = pi_open_bus_word(0x1000_0000u32 + offset).to_be_bytes();
                } else {
                    dma.read_rom_bytes(offset, &mut buf);
                }
                false
            }
            fn64_runtime::PiDeviceAddress::Dom1Addr3Offset(offset) => {
                let physical = fn64_runtime::rom::PI_DOM1_ADDR3_BASE + offset;
                assert!(
                    physical & 3 == 0 && physical <= *PI_DOM1_ADDR3.end() - 3,
                    "osEPiReadIo_recomp: PI_DOM1_ADDR3 physical address {physical:#010x} must be \
                     4-byte aligned"
                );
                buf = pi_open_bus_word(physical).to_be_bytes();
                false
            }
        };
        dma.latch_bus_word(u32::from_be_bytes(buf));
        // Same word-swizzle as PiDma::start_dma / Rdram::write_bytes: rdram is
        // native-endian-WORD storage, so a big-endian cartridge word must be
        // stored byte-reversed or a later MEM_W/MEM_BU reads it swapped. A flat
        // copy here is exactly the bug that hung OoT's Locale_Init region check.
        let swz = [buf[3], buf[2], buf[1], buf[0]];
        unsafe {
            std::ptr::copy_nonoverlapping(swz.as_ptr(), rdram.add(dram_addr), 4);
        }
        record_sram
    });
    if let (true, fn64_runtime::PiDeviceAddress::SramOffset(offset)) =
        (record_sram, target)
    {
        crate::record_save_operation(
            fn64_runtime::SaveType::SramBanked,
            fn64_runtime::SaveOperationKind::Read,
            offset as usize,
            4,
        );
    }
    ctx.r2 = 0;
}

/// `osPiReadIo(u32 devAddr, u32 *data) -> s32`, the cartridge-handle-free
/// managed counterpart to `osEPiReadIo`. Both public APIs perform the same
/// synchronous 32-bit PI read, so this adapter remaps their argument
/// registers and reuses the one byte-order-tested implementation.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osPiReadIo_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osPiReadIo_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let dev_addr = ctx.r4;
        let data = ctx.r5;
        ctx.r5 = dev_addr;
        ctx.r6 = data;
        unsafe { epi_read_io_impl(rdram, ctx, false) };
    })
}

pub(crate) unsafe fn write_io_mesg_word(rdram: *mut u8, mb: RdramAddr, offset: u32, value: u32) {
    let address = mb
        .checked_add(offset)
        .expect("OSIoMesg field address overflow")
        .offset() as usize;
    unsafe {
        std::ptr::copy_nonoverlapping(value.to_ne_bytes().as_ptr(), rdram.add(address), 4);
    }
}

/// `osPiStartDma(OSIoMesg *mb, s32 priority, s32 direction, u32 devAddr,
/// void *vAddr, u32 nbytes, OSMesgQueue *mq) -> s32`. The first four o32
/// arguments occupy r4-r7; vAddr/nbytes/mq are at sp+0x10/+0x14/+0x18.
/// This managed wrapper populates the public `OSIoMesg` body and delegates to
/// the same EPI transfer/completion/overlay path used by `osEPiStartDma`.
///
/// # Safety
/// Same raw guest-memory contract as every other DMA shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osPiStartDma_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osPiStartDma_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let mb = RdramAddr::from_gpr(ctx.r4);
        let priority = ctx.r5 as u8;
        let direction = ctx.r6;
        let dev_addr = ctx.r7 as u32;
        let dram_addr = unsafe { read_stack_word(rdram, ctx.r29, 0x10) };
        let nbytes = unsafe { read_stack_word(rdram, ctx.r29, 0x14) };
        let queue = unsafe { read_stack_word(rdram, ctx.r29, 0x18) };

        let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram) };
        unsafe {
            storage.write_u8(
                mb.checked_add(2)
                    .expect("OSIoMesg priority address overflow"),
                priority,
            );
            storage.write_u8(
                mb.checked_add(3).expect("OSIoMesg status address overflow"),
                0,
            );
            write_io_mesg_word(rdram, mb, 0x4, queue);
            write_io_mesg_word(rdram, mb, 0x8, dram_addr);
            write_io_mesg_word(rdram, mb, 0xC, dev_addr);
            write_io_mesg_word(rdram, mb, 0x10, nbytes);
        }

        ctx.r5 = mb.to_kseg0() as i32 as u64;
        ctx.r6 = direction;
        unsafe { epi_start_dma_impl(rdram, ctx, false) };
    })
}

/// `osPiGetStatus(void) -> u32`. A raw guest `PI_STATUS` read, so it includes
/// the pending interrupt that `DeviceSnapshot::pi_status` leaves out.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osPiGetStatus_recomp(_rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osPiGetStatus_recomp", || {
        let status = read_raw_mmio_word(0xFFFF_FFFF_A460_0010).expect("PI_STATUS is not mapped");
        unsafe { &mut *ctx }.r2 = status as u64;
    })
}

/// `osEPiWriteIo(OSPiHandle *handle, u32 devAddr, u32 data) -> s32` --
/// the synchronous single-word counterpart to `osEPiReadIo_recomp`. The
/// shared handle resolver applies `baseAddress | devAddr` and publishes the
/// handle's bus timing through the raw PI registers. SRAM writes reach the
/// same `PiDma` save store as DMA; cartridge-ROM writes return -1 because the
/// installed ROM source is read-only.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osEPiWriteIo_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osEPiWriteIo_recomp", || {
        let ctx = unsafe { &mut *ctx };
        let target =
            unsafe { resolve_epi_device_address(rdram, ctx.r4, ctx.r5 as u32, "osEPiWriteIo_recomp") };
        match target {
            fn64_runtime::PiDeviceAddress::SramOffset(offset) => {
                sample_pi_word(ctx.r6 as u32);
                try_resolve_deferred_dom2_save(None);
                match with_host(classify_pi_dom2_addr2_device) {
                    PiDom2Addr2Device::FlashRam => {
                        crate::save::flash_mmio_write_word(offset, ctx.r6 as u32);
                        ctx.r2 = 0;
                        return;
                    }
                    PiDom2Addr2Device::Unpopulated => {
                        fn64_diag::hit(fn64_diag::Kind::Unmodeled, "write.pi_dom2_addr2_discard");
                        ctx.r2 = 0;
                        return;
                    }
                    PiDom2Addr2Device::SramBanked => {}
                }
                let record_sram = with_pi_dma("osEPiWriteIo_recomp", |dma| {
                    dma.sram_write_from(offset, &(ctx.r6 as u32).to_be_bytes());
                    dma.save_len() == Some(fn64_runtime::SaveType::SramBanked.byte_len())
                });
                if record_sram {
                    crate::record_save_operation(
                        fn64_runtime::SaveType::SramBanked,
                        fn64_runtime::SaveOperationKind::Write,
                        offset as usize,
                        4,
                    );
                }
                ctx.r2 = 0;
            }
            fn64_runtime::PiDeviceAddress::Dom1Addr3Offset(offset) => {
                let physical = fn64_runtime::rom::PI_DOM1_ADDR3_BASE + offset;
                assert!(
                    physical & 3 == 0 && physical <= *PI_DOM1_ADDR3.end() - 3,
                    "osEPiWriteIo_recomp: PI_DOM1_ADDR3 physical address {physical:#010x} must be \
                 4-byte aligned"
                );
                sample_pi_word(ctx.r6 as u32);
                // Retail hardware discards programmed-IO writes to absent PI Domain 1
                // Address 3 (IS-Viewer / devkit), matching direct CPU writes.
                ctx.r2 = 0;
            }
            fn64_runtime::PiDeviceAddress::RomOffset(_) => {
                ctx.r2 = u64::MAX;
            }
        }
    })
}

/// `osLeoDiskInit(void) -> OSPiHandle *` -- constructs the public EPI handle
/// for the N64 Disk Drive register range. Public Chapter 27 documentation
/// defines device type 2 and the domain-2 physical address 0x0500_0000; the
/// public handle stores its uncached KSEG1 form 0xA500_0000, matching Chapter
/// 27's acquisition pattern. Timing parameters are supplied by the host
/// configuration rather than guessed. A retail boot that reaches this path
/// without configuring a drive traps with setup context instead of inventing
/// attached hardware.
///
/// # Safety
/// Same contract as every other shim in this file.
#[no_mangle]
pub unsafe extern "C" fn osLeoDiskInit_recomp(rdram: *mut u8, ctx: *mut RecompContext) {
    crate::guest_crash::guest_boundary("osLeoDiskInit_recomp", || {
        let config = with_host(|host| {
            host.leo_disk.unwrap_or_else(|| {
                panic!(
                    "osLeoDiskInit_recomp: no 64DD configuration installed -- call \
                 fn64_abi::configure_leo_disk with guest handle storage and hardware-derived PI \
                 timing before entering a disk-manager path"
                )
            })
        });
        unsafe {
            write_epi_handle(
                rdram,
                config.handle_vram,
                DEVICE_TYPE_64DD,
                fn64_runtime::PiDomain::Domain2,
                fn64_runtime::PiDomainTiming {
                    latency: config.latency,
                    page_size: config.page_size,
                    release: config.release,
                    pulse_width: config.pulse_width,
                },
                0xa500_0000,
            )
        }
        unsafe { &mut *ctx }.r2 = (config.handle_vram as i32 as i64) as u64;
    })
}
