use super::*;
use crate::test_support::*;

/// RDRAM holding the IPL3 `osRomBase` (0x308) that handle-free PI calls OR
/// into their device address.
fn rdram_with_os_rom_base(len: usize) -> Vec<u8> {
    let mut rdram = vec![0u8; len];
    rdram[0x308..0x30c].copy_from_slice(&fn64_runtime::CART_ROM_KSEG1_BASE.to_ne_bytes());
    rdram
}

fn install_cart_handle(rdram: &mut [u8], offset: u32) -> u64 {
    let handle_vram = 0x8000_0000 | offset;
    set_cart_rom_handle_vram(handle_vram);
    let mut ctx = ctx_zeroed();
    unsafe { osCartRomInit_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2 as u32, handle_vram);
    ctx.r2
}

fn install_sram_handle(rdram: &mut [u8], offset: u32, timing: fn64_runtime::PiDomainTiming) -> u64 {
    let handle_vram = 0x8000_0000 | offset;
    unsafe {
        write_epi_handle(
            rdram.as_mut_ptr(),
            handle_vram,
            DEVICE_TYPE_SRAM,
            fn64_runtime::PiDomain::Domain2,
            timing,
            0xa800_0000,
        )
    };
    handle_vram as i32 as u64
}

#[test]
fn rom_byte_orders_seed_the_same_initial_domain1_timing() {
    let expected = fn64_runtime::PiDomainTiming {
        latency: 0x40,
        pulse_width: 0x12,
        page_size: 7,
        release: 3,
    };
    for header in [
        [0x80, 0x37, 0x12, 0x40],
        [0x40, 0x12, 0x37, 0x80],
        [0x37, 0x80, 0x40, 0x12],
    ] {
        assert_eq!(initial_pi_domain1_timing(&header), Some(expected));
    }
    assert_eq!(initial_pi_domain1_timing(&[0; 4]), None);
}

#[test]
fn ordinary_and_explicit_fixed_rom_loaders_bind_distinct_pi_policies() {
    load_rom(vec![0x80, 0x37, 0x12, 0x40]);
    let live = device_evidence_snapshot();
    assert_eq!(live.pi_timing_policy, b"fn64.pi-timing.rcp-domain.v1\0");
    assert_eq!(
        live.guest.pi_domain1,
        fn64_runtime::PiDomainTiming {
            latency: 0x40,
            pulse_width: 0x12,
            page_size: 7,
            release: 3,
        }
    );

    load_rom_with_fixed_pi_latency(vec![0x80, 0x37, 0x12, 0x40], 9);
    let fixed = device_evidence_snapshot();
    let mut expected = b"fn64.pi-timing.fixed.v1\0".to_vec();
    expected.extend_from_slice(&9u64.to_be_bytes());
    assert_eq!(fixed.pi_timing_policy, expected);
    assert_eq!(fixed.guest.pi_domain1, live.guest.pi_domain1);
}

#[test]
fn loading_a_rom_clears_prior_rsp_rdp_observations() {
    load_rom(vec![0]);
    crate::record_rsp_rdp_observations(vec![crate::RspRdpObservationKind::DramDpcCommitted {
        start: 0,
        end: 8,
        command_sha256: [0x5a; 32],
    }]);
    assert_eq!(crate::copy_rsp_rdp_observations().len(), 1);

    load_rom(vec![1]);

    assert!(crate::copy_rsp_rdp_observations().is_empty());
    assert_eq!(crate::rsp_rdp_observation_count(), 0);
}

#[test]
fn interactive_rsp_rdp_retention_is_constant_space_and_counted() {
    load_rom(vec![0]);
    crate::set_rsp_rdp_observation_retention(
        crate::RspRdpObservationRetention::InteractiveConstantSpace,
    );
    for start in 0..10_000u32 {
        crate::record_rsp_rdp_observations(vec![crate::RspRdpObservationKind::DramDpcCommitted {
            start,
            end: start + 8,
            command_sha256: [0x5a; 32],
        }]);
    }

    assert_eq!(crate::rsp_rdp_observation_count(), 10_000);
    crate::with_host(|host| {
        assert!(host.rsp_rdp_observations.is_empty());
        assert_eq!(host.rsp_rdp_observations.capacity(), 0);
    });
    assert_eq!(
        crate::rsp_rdp_observation_retention(),
        crate::RspRdpObservationRetention::InteractiveConstantSpace
    );
    let unavailable = std::panic::catch_unwind(crate::copy_rsp_rdp_observations);
    assert!(unavailable.is_err());

    // A new ROM starts a new evidence lifetime. No payload has been
    // discarded in that lifetime, so complete retention can be selected
    // again without pretending the prior history was reconstructed.
    load_rom(vec![1]);
    crate::set_rsp_rdp_observation_retention(crate::RspRdpObservationRetention::CompleteEvidence);
    assert!(crate::copy_rsp_rdp_observations().is_empty());
}

#[test]
fn complete_rsp_rdp_retention_cannot_resume_after_discarding_payloads() {
    load_rom(vec![0]);
    crate::set_rsp_rdp_observation_retention(
        crate::RspRdpObservationRetention::InteractiveConstantSpace,
    );
    crate::record_rsp_rdp_observations(vec![crate::RspRdpObservationKind::DramDpcCommitted {
        start: 0,
        end: 8,
        command_sha256: [0x5a; 32],
    }]);

    let restore = std::panic::catch_unwind(|| {
        crate::set_rsp_rdp_observation_retention(
            crate::RspRdpObservationRetention::CompleteEvidence,
        );
    });
    assert!(restore.is_err());

    load_rom(vec![1]);
    crate::set_rsp_rdp_observation_retention(crate::RspRdpObservationRetention::CompleteEvidence);
}

#[test]
fn synchronous_pi_boundaries_preserve_same_cycle_cross_owner_save_order() {
    load_rom(vec![0; 0x100]);
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::Eeprom4k,
    )));

    with_pi_dma("same-cycle save ordering", |dma| {
        dma.eeprom_read_block(Cycles::ZERO, 0).unwrap();
    });
    crate::record_save_operation(
        fn64_runtime::SaveType::ControllerPak,
        fn64_runtime::SaveOperationKind::Read,
        0x20,
        fn64_runtime::pfs::PFS_BLOCK_SIZE,
    );
    with_pi_dma("same-cycle save ordering", |dma| {
        dma.eeprom_read_block(Cycles::ZERO, 1).unwrap();
    });

    assert_eq!(
        crate::copy_save_operations()
            .iter()
            .map(|event| (event.device, event.offset))
            .collect::<Vec<_>>(),
        vec![
            (fn64_runtime::SaveType::Eeprom4k, 0),
            (fn64_runtime::SaveType::ControllerPak, 0x20),
            (
                fn64_runtime::SaveType::Eeprom4k,
                fn64_runtime::save::EEPROM_BLOCK_SIZE as u32,
            ),
        ]
    );
}

#[test]
fn sram_evidence_uses_pi_commit_cycle_not_outer_advance_target() {
    load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::SramBanked,
    )));
    let mut rdram = vec![0u8; 64];
    let started_at = crate::sim_time();
    start_timed_pi_dma(
        rdram.as_mut_ptr(),
        rdram.len(),
        PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0),
            device: fn64_runtime::PiDeviceAddress::SramOffset(0),
            len: 4,
        },
        crate::PendingPiCompletionOwner::Managed {
            ret_queue: None,
            ret_mesg: 0,
        },
        "SRAM evidence timing test",
    )
    .unwrap();
    crate::advance_virtual_time(started_at + 9);

    // Managed transfers commit bytes (and save evidence) at issue time, not
    // at the completion deadline and never at the outer advance target.
    assert_eq!(
        crate::copy_save_operations(),
        vec![fn64_runtime::SaveOperationEvent {
            at: Cycles::new(started_at),
            device: fn64_runtime::SaveType::SramBanked,
            operation: fn64_runtime::SaveOperationKind::Read,
            offset: 0,
            len: 4,
        }]
    );
}

#[test]
fn typed_cartridge_save_configuration_is_exact_release_evidence() {
    load_rom(vec![0; 0x100]);
    set_cartridge_save(
        CartridgeSaveType::SramBanked,
        Box::new(fn64_runtime::InMemorySaveStorage::new(
            CartridgeSaveType::SramBanked.byte_len(),
        )),
    );
    assert_eq!(
        host_evidence_snapshot().cartridge_save,
        CartridgeSaveEvidenceSnapshot::Configured(CartridgeSaveType::SramBanked)
    );

    load_rom(vec![1; 0x100]);
    assert_eq!(
        host_evidence_snapshot().cartridge_save,
        CartridgeSaveEvidenceSnapshot::Unidentified
    );
    configure_no_cartridge_save();
    assert_eq!(
        host_evidence_snapshot().cartridge_save,
        CartridgeSaveEvidenceSnapshot::NoCartridgeSave
    );
    // With no cartridge save or an EEPROM cartridge, PI Domain 2 Address 2 is
    // unpopulated: writes are discarded and reads do not hit phantom SRAM.
    assert!(write_raw_mmio_word(0xFFFF_FFFF_A801_0000, 0xE100_0000));
    assert!(
        crate::copy_save_operations().is_empty(),
        "unpopulated PI Domain 2 write must not record a save operation"
    );

    load_rom(vec![2; 0x100]);
    set_cartridge_save(
        CartridgeSaveType::Eeprom4k,
        Box::new(fn64_runtime::InMemorySaveStorage::for_device(
            fn64_runtime::SaveType::Eeprom4k,
        )),
    );
    assert!(write_raw_mmio_word(0xFFFF_FFFF_A800_0000, 0xDEAD_BEEF));
    assert!(
        crate::copy_save_operations().is_empty(),
        "PI Domain 2 write on an EEPROM cartridge must not touch EEPROM storage"
    );
}

#[test]
fn legacy_or_wrong_sized_save_configuration_cannot_claim_a_type() {
    load_rom(vec![0; 0x100]);
    let wrong_size = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        set_cartridge_save(
            CartridgeSaveType::Eeprom4k,
            Box::new(fn64_runtime::InMemorySaveStorage::new(511)),
        );
    }));
    assert!(wrong_size.is_err());
    assert_eq!(
        host_evidence_snapshot().cartridge_save,
        CartridgeSaveEvidenceSnapshot::Unidentified
    );

    set_save(Box::new(fn64_runtime::InMemorySaveStorage::new(512)));
    assert_eq!(
        host_evidence_snapshot().cartridge_save,
        CartridgeSaveEvidenceSnapshot::Unidentified
    );
    let relabel = std::panic::catch_unwind(configure_no_cartridge_save);
    assert!(relabel.is_err());
}

#[test]
fn raw_pif_ram_window_round_trips_through_the_device_fabric() {
    // KSEG1 and KSEG0 views hit the same 64-byte PIF RAM; the boot
    // handshake's status word lives in the final word (0x1FC007FC).
    assert_eq!(read_raw_mmio_word(0xFFFF_FFFF_BFC0_07C0), Some(0));
    assert!(write_raw_mmio_word(0xFFFF_FFFF_BFC0_07C8, 0xDEAD_BEEF));
    assert_eq!(read_raw_mmio_word(0xFFFF_FFFF_BFC0_07C8), Some(0xDEAD_BEEF));
    assert_eq!(read_raw_mmio_word(0xFFFF_FFFF_9FC0_07C8), Some(0xDEAD_BEEF));
    assert_eq!(crate::next_device_deadline(), None);
    // The final-word store runs the PIF command interpreter; a zero
    // command byte must leave a readable (non-faulting) window behind.
    assert!(write_raw_mmio_word(0xFFFF_FFFF_BFC0_07FC, 0));
    assert_eq!(read_raw_mmio_word(0xFFFF_FFFF_BFC0_07FC), Some(0));
    assert_eq!(crate::next_device_deadline(), None);
    assert!(write_raw_mmio_word(0x0000_0000_9FC0_07CC, 0x1234_5678));
    assert_eq!(read_raw_mmio_word(0x0000_0000_BFC0_07CC), Some(0x1234_5678));
    // One byte past the window is NOT PIF RAM.
    assert_eq!(pif_ram_window_offset(0xFFFF_FFFF_BFC0_0800), None);
    assert_eq!(pif_ram_window_offset(0x0000_0000_1FC0_07C0), None);
    assert_eq!(pif_ram_window_offset(0xFFFF_FFFF_DFC0_07C0), None);
    assert_eq!(pif_ram_window_offset(0x0000_0001_BFC0_07C0), None);
    assert_eq!(read_raw_mmio_word(0x0000_0000_1FC0_07C0), None);
    assert!(!write_raw_mmio_word(0xFFFF_FFFF_DFC0_07C0, 1));
    assert_eq!(live_device_mmio_addr(0x0000_0001_A440_0000, false), None);
}

#[test]
fn raw_pif_terminate_boot_retains_exact_occurrence_until_cpu_acceptance() {
    load_rom(vec![0; 0x100]);
    with_host(|host| {
        host.device_fabric
            .set_pif_control_latency(fn64_runtime::Cycles::new(5))
    });
    let started_at = sim_time();

    assert!(write_raw_mmio_word(0xFFFF_FFFF_BFC0_07FC, 0x0000_0008));
    assert_eq!(read_raw_mmio_word(0xFFFF_FFFF_BFC0_07FC), Some(8));
    assert_eq!(read_raw_mmio_word(0xFFFF_FFFF_A480_0018), Some(3));

    advance_virtual_time(started_at + 4);
    assert_eq!(read_raw_mmio_word(0xFFFF_FFFF_BFC0_07FC), Some(8));
    assert_eq!(read_raw_mmio_word(0xFFFF_FFFF_A480_0018), Some(3));
    advance_virtual_time(started_at + 5);
    assert_eq!(read_raw_mmio_word(0xFFFF_FFFF_BFC0_07FC), Some(0));
    assert_eq!(read_raw_mmio_word(0xFFFF_FFFF_A480_0018), Some(1 << 12));
    assert!(with_host(|host| host.pending_si_completion.is_none()));
    assert_eq!(
        peripherals_evidence_snapshot()
            .pending_host_interrupt_routes
            .iter()
            .map(|route| route.occurrence.source)
            .collect::<Vec<_>>(),
        vec![fn64_runtime::InterruptSource::Si],
        "masked direct-PIF completion must retain one future service occurrence"
    );

    set_mi_interrupt_mask(fn64_runtime::InterruptSource::Si.bit());
    assert_eq!(
        read_raw_mmio_word(0xFFFF_FFFF_A480_0018),
        Some(1 << 12),
        "enabling MI-SI must not bypass architectural CPU acceptance"
    );
    assert_eq!(
        peripherals_evidence_snapshot()
            .pending_host_interrupt_routes
            .len(),
        1
    );
}

#[test]
fn raw_si_status_matches_the_exact_occurrence_even_when_masked() {
    load_rom(vec![0; 0x100]);
    assert!(write_raw_mmio_word(0xBFC0_07FC, 8));
    advance_virtual_time(sim_time() + 3_225);

    // A sentinel with the same source and instant catches source-only or FIFO removal.
    let sentinel = with_host(|host| {
        let routes = &mut host.pending_host_interrupt_routes;
        let mut other = routes[0];
        other.occurrence.event_sequence += 1;
        routes.push_front(other);
        other
    });
    for value in [u32::MAX, 0] {
        assert!(write_raw_mmio_word(0xA480_0018, value));
        assert_eq!(device_snapshot().si_status, 0);
        with_host(|host| assert_eq!(host.pending_host_interrupt_routes, [sentinel]));
    }
    load_rom(vec![0; 0x100]);
}

#[test]
fn guest_kernel_raw_si_status_clears_ip2_without_host_work() {
    with_executor(|exec| {
        *exec = fn64_runtime::Executor::new_with_kernel_authority(
            fn64_runtime::KernelAuthority::guest_kernel(),
        )
    });
    load_rom(vec![0; 0x100]);
    set_mi_interrupt_mask(fn64_runtime::InterruptSource::Si.bit());
    assert!(write_raw_mmio_word(0xBFC0_07FC, 8));
    advance_virtual_time(sim_time() + 3_225);
    assert!(cpu_interrupt_pending());
    assert!(peripherals_evidence_snapshot()
        .pending_host_interrupt_routes
        .is_empty());
    assert!(write_raw_mmio_word(0xA480_0018, 1));
    assert!(!cpu_interrupt_pending());
    assert!(executor_control_evidence_snapshot()
        .host_kernel_work
        .is_none());
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
}

#[test]
fn rom_reload_discards_a_retained_direct_pif_service_route() {
    load_rom(vec![0; 0x100]);
    with_host(|host| {
        host.device_fabric
            .set_pif_control_latency(fn64_runtime::Cycles::new(1))
    });

    assert!(write_raw_mmio_word(0xFFFF_FFFF_BFC0_07FC, 0x0000_0008));
    advance_virtual_time(sim_time() + 1);
    assert_eq!(
        peripherals_evidence_snapshot()
            .pending_host_interrupt_routes
            .len(),
        1
    );

    load_rom(vec![0; 0x100]);
    assert!(
        peripherals_evidence_snapshot()
            .pending_host_interrupt_routes
            .is_empty(),
        "a route retained for the prior ROM survived runtime reinitialization"
    );
}

thread_local! {
    static LEGACY_C_DIRECT_PIF_MARKER: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(not(feature = "recomp-rs"))]
unsafe extern "C" fn legacy_c_direct_pif_interrupt_entry(rdram: *mut u8, ctx: *mut RecompContext) {
    let ctx = unsafe { &mut *ctx };
    ctx.r4 = u64::from(1 | (1 << 10) | (fn64_runtime::InterruptSource::Si.bit() << 16));
    unsafe { crate::osSetIntMask_recomp(rdram, ctx) };
    LEGACY_C_DIRECT_PIF_MARKER.with(|marker| marker.set(1));

    crate::fn64_c_mmio_write_w(0xFFFF_FFFF_BFC0_07FC, 0x0000_0008);
    LEGACY_C_DIRECT_PIF_MARKER.with(|marker| marker.set(2));

    let _ = crate::fn64_c_mmio_read_w(0xFFFF_FFFF_A430_0008);
    LEGACY_C_DIRECT_PIF_MARKER.with(|marker| marker.set(3));
}

#[test]
#[cfg(not(feature = "recomp-rs"))]
fn c_lane_device_accesses_charge_the_shared_region_table() {
    thread_local! {
        static CHARGED: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }
    unsafe extern "C" fn entry(_rdram: *mut u8, _ctx: *mut RecompContext) {
        let charge = |access: &dyn Fn()| {
            let before = crate::sim_time();
            access();
            CHARGED.with(|charged| charged.borrow_mut().push(crate::sim_time() - before));
        };
        for &(vaddr, _) in MMIO_COST_PROBES {
            charge(&|| {
                let _ = crate::fn64_c_mmio_read_w(vaddr);
            });
        }
        charge(&|| {
            let _ = crate::fn64_c_mmio_read_subword(0xFFFF_FFFF_A430_0009, 1);
        });
        charge(&|| crate::fn64_c_mmio_write_w(0xFFFF_FFFF_A450_000C, 0));
    }

    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x1000]);
    with_host(|host| {
        host.device_fabric
            .set_pi_domain_timing(fn64_runtime::PiDomain::Domain1, RETAIL_PI_DOM1)
    });
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x1000);
    unsafe { crate::boot_thread0(rdram.as_mut_ptr(), rdram.len(), entry, 1, 10) };
    let mut steps = 0;
    while crate::run_one_step() {
        steps += 1;
        assert!(steps < 100, "probe thread did not finish");
    }

    let mut expected = MMIO_COST_PROBES
        .iter()
        .map(|&(_, cycles)| u64::from(cycles))
        .collect::<Vec<_>>();
    expected.extend([2, 0]);
    assert_eq!(CHARGED.with(|charged| charged.borrow().clone()), expected);
}

#[test]
#[cfg(not(feature = "recomp-rs"))]
fn raw_si_status_retires_masked_direct_pif_before_second_boot_command() {
    use fn64_runtime::{
        DeviceTraceKind, EmulatedInstant, InterruptOccurrence, InterruptSource::Si,
    };

    unsafe extern "C" fn entry(rdram: *mut u8, ctx: *mut RecompContext) {
        const STATUS: u64 = 0xFFFF_FFFF_A480_0018;
        for command in 0..2 {
            crate::fn64_c_mmio_write_w(0xFFFF_FFFF_BFC0_07FC, 8);
            while crate::fn64_c_mmio_read_w(STATUS) & 3 != 0 {}
            if command == 0 {
                crate::fn64_c_mmio_write_w(STATUS, 0);
                unsafe {
                    (*ctx).r4 = u64::from(1 | (1 << 10) | (Si.bit() << 16));
                    crate::osSetIntMask_recomp(rdram, ctx);
                }
            }
        }
    }

    const OS_EVENT_SI: u32 = 5;
    let queue = RdramAddr::from_offset(0x300);
    with_executor(|exec| {
        *exec = fn64_runtime::Executor::new();
        exec.create_mesg_queue(queue, 2);
        exec.set_event_mesg(OS_EVENT_SI, queue, 0xCAFE);
    });
    load_rom(vec![0; 0x100]);
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x1000);
    unsafe { crate::boot_thread0(rdram.as_mut_ptr(), rdram.len(), entry, 1, 10) };

    let mut routes = Vec::new();
    let mut accepted = Vec::new();
    let mut steps = 0;
    while crate::run_one_step() {
        steps += 1;
        // One step per 6-cycle SI_STATUS poll read across two 4616-cycle commands.
        assert!(steps < 2_000, "boot polling did not finish");
        let current = with_host(|host| {
            host.pending_host_interrupt_routes
                .iter()
                .map(|route| route.occurrence)
                .collect::<Vec<_>>()
        });
        if routes.last() != Some(&current) {
            if let [route] = current.as_slice() {
                assert_eq!(
                    device_snapshot().mi_mask & Si.bit() != 0,
                    route.event_sequence == 1
                );
            }
            routes.push(current);
        }
        if let Some(work) = executor_control_evidence_snapshot().host_kernel_work {
            accepted.push(work.occurrence);
        }
    }
    let clears = copy_device_trace()
        .iter()
        .filter(|event| event.kind == DeviceTraceKind::MiInterruptCleared(Si))
        .map(|event| event.at.get())
        .collect::<Vec<_>>();
    // Writes post free and each SI_STATUS read stalls one RCP register read,
    // so a command issued at `t` completes at `t + PIF` and is first seen by
    // the poll read that ends on or after it.
    const PIF: u64 = 3_225;
    const ACCEPTED_SERVICE: u64 = 536;
    let read = u64::from(fn64_runtime::device::access_cost::RCP_REGISTER_READ_CYCLES);
    let seen_at =
        |completion: u64, issued: u64| issued + (completion - issued).div_ceil(read) * read;
    let first_seen = seen_at(PIF, 0);
    let first = InterruptOccurrence {
        source: Si,
        at: EmulatedInstant::new(PIF),
        event_sequence: 0,
    };
    let second = InterruptOccurrence {
        source: Si,
        at: EmulatedInstant::new(first_seen + PIF),
        event_sequence: 1,
    };
    assert_eq!(routes, [vec![], vec![first], vec![], vec![second], vec![]]);
    assert_eq!(accepted, [second]);
    assert_eq!(
        clears,
        [first_seen, seen_at(first_seen + PIF, first_seen) + ACCEPTED_SERVICE]
    );
    assert_eq!(device_snapshot().si_status, 0);
    assert_eq!(with_executor(|exec| exec.queue_valid_count(queue)), Some(0));
}

#[test]
#[cfg(not(feature = "recomp-rs"))]
fn masked_double_direct_pif_coalesces_to_single_retained_route_until_ack() {
    use fn64_runtime::{DeviceTraceKind, EmulatedInstant, InterruptSource::Si};

    unsafe extern "C" fn entry(rdram: *mut u8, ctx: *mut RecompContext) {
        const STATUS: u64 = 0xFFFF_FFFF_A480_0018;
        // Command 0 raises MI_INTR_SI while masked; command 1 completes while
        // MI_INTR_SI is still unacknowledged and coalesces onto the pending
        // 1-bit level without registering a second route.
        for command in 0..3 {
            crate::fn64_c_mmio_write_w(0xFFFF_FFFF_BFC0_07FC, 8);
            while crate::fn64_c_mmio_read_w(STATUS) & 3 != 0 {}
            if command == 1 {
                crate::fn64_c_mmio_write_w(STATUS, 0);
                unsafe {
                    (*ctx).r4 = u64::from(1 | (1 << 10) | (Si.bit() << 16));
                    crate::osSetIntMask_recomp(rdram, ctx);
                }
            }
        }
    }

    const OS_EVENT_SI: u32 = 5;
    let queue = RdramAddr::from_offset(0x300);
    with_executor(|exec| {
        *exec = fn64_runtime::Executor::new();
        exec.create_mesg_queue(queue, 2);
        exec.set_event_mesg(OS_EVENT_SI, queue, 0xCAFE);
    });
    load_rom(vec![0; 0x100]);
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x1000);
    unsafe { crate::boot_thread0(rdram.as_mut_ptr(), rdram.len(), entry, 1, 10) };

    let mut routes = Vec::new();
    let mut accepted = Vec::new();
    let mut steps = 0;
    while crate::run_one_step() {
        steps += 1;
        // One step per 6-cycle SI_STATUS poll read across three 4616-cycle commands.
        assert!(steps < 3_000, "double direct-PIF boot polling did not finish");
        let current = with_host(|host| {
            host.pending_host_interrupt_routes
                .iter()
                .map(|route| route.occurrence)
                .collect::<Vec<_>>()
        });
        assert!(
            current.len() <= 1,
            "coalesced direct-PIF completions must never retain duplicate routes: {current:?}"
        );
        if routes.last() != Some(&current) {
            routes.push(current);
        }
        if let Some(work) = executor_control_evidence_snapshot().host_kernel_work {
            accepted.push(work.occurrence);
        }
    }
    let trace = copy_device_trace();
    let pif_completions = trace
        .iter()
        .filter(|event| matches!(event.kind, DeviceTraceKind::PifControlComplete(_)))
        .count();
    let si_raises = trace
        .iter()
        .filter(|event| event.kind == DeviceTraceKind::MiInterruptRaised(Si))
        .count();
    let si_clears = trace
        .iter()
        .filter(|event| event.kind == DeviceTraceKind::MiInterruptCleared(Si))
        .count();
    assert_eq!(pif_completions, 3, "all three direct-PIF commands retired");
    assert_eq!(
        si_raises, 2,
        "command 1 coalesced onto command 0's latched MI_INTR_SI level"
    );
    assert_eq!(si_clears, 2);
    assert_eq!(routes.len(), 5, "empty -> [first] -> empty -> [third] -> empty");
    assert!(routes[0].is_empty());
    assert_eq!(routes[1].len(), 1);
    assert_eq!(routes[1][0].source, Si);
    assert_eq!(routes[1][0].event_sequence, 0);
    assert!(routes[2].is_empty());
    assert_eq!(routes[3].len(), 1);
    assert_eq!(routes[3][0].source, Si);
    assert_eq!(routes[3][0].event_sequence, 2);
    assert!(routes[4].is_empty());
    assert_eq!(accepted, routes[3]);
    assert!(routes[3][0].at > EmulatedInstant::new(0));
    assert_eq!(device_snapshot().si_status, 0);
    assert_eq!(with_executor(|exec| exec.queue_valid_count(queue)), Some(0));
}

#[test]
#[cfg(not(feature = "recomp-rs"))]
fn legacy_c_lane_samples_direct_pif_before_guest_continuation() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    with_host(|host| {
        host.device_fabric
            .set_pif_control_latency(fn64_runtime::Cycles::new(1))
    });
    LEGACY_C_DIRECT_PIF_MARKER.with(|marker| marker.set(0));
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x1000);
    unsafe {
        crate::boot_thread0(
            rdram.as_mut_ptr(),
            rdram.len(),
            legacy_c_direct_pif_interrupt_entry,
            79,
            10,
        )
    };

    // The PIF command write posts without a stall; the MI read after it
    // parks the guest once the command has completed.
    assert!(crate::run_one_step());
    assert_eq!(
        LEGACY_C_DIRECT_PIF_MARKER.with(std::cell::Cell::get),
        2,
        "the charged read checkpoint must park after the PIF command"
    );
    assert_eq!(
        peripherals_evidence_snapshot()
            .pending_host_interrupt_routes
            .len(),
        1
    );
    assert_ne!(
        device_snapshot().mi_pending & fn64_runtime::InterruptSource::Si.bit(),
        0
    );

    let accepted_at = sim_time();
    assert!(crate::run_one_step());
    assert_eq!(
        LEGACY_C_DIRECT_PIF_MARKER.with(std::cell::Cell::get),
        2,
        "guest C continued after accepting HostKernel work"
    );
    assert_eq!(
        with_executor(|executor| executor.host_kernel_work_deadline()),
        Some(fn64_runtime::EmulatedInstant::new(accepted_at + 536))
    );

    assert!(crate::run_one_step());
    assert_eq!(sim_time(), accepted_at + 536);
    assert_eq!(
        LEGACY_C_DIRECT_PIF_MARKER.with(std::cell::Cell::get),
        3,
        "guest C did not continue after exact acknowledgement"
    );
    assert_eq!(
        device_snapshot().mi_pending & fn64_runtime::InterruptSource::Si.bit(),
        0
    );
    assert!(peripherals_evidence_snapshot()
        .pending_host_interrupt_routes
        .is_empty());
    assert!(with_executor(|executor| executor
        .host_kernel_work_deadline()
        .is_none()));
}

#[test]
#[cfg(not(feature = "recomp-rs"))]
fn first_typed_resume_cannot_sample_parked_legacy_c_status() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    with_host(|host| {
        host.device_fabric
            .set_pif_control_latency(fn64_runtime::Cycles::new(1))
    });
    LEGACY_C_DIRECT_PIF_MARKER.with(|marker| marker.set(0));
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x1000);
    unsafe {
        crate::boot_thread0(
            rdram.as_mut_ptr(),
            rdram.len(),
            legacy_c_direct_pif_interrupt_entry,
            79,
            10,
        )
    };

    assert!(crate::run_one_step());
    assert_eq!(LEGACY_C_DIRECT_PIF_MARKER.with(std::cell::Cell::get), 2);
    assert!(host_interrupt_occurrence_ready().is_some());

    let typed_marker = std::rc::Rc::new(std::cell::Cell::new(0));
    let body_marker = std::rc::Rc::clone(&typed_marker);
    let rdram_addr = rdram.as_mut_ptr() as usize;
    with_executor(|executor| {
        executor.create_thread_with_saved_rcp_interrupt_mask(
            80,
            20,
            fn64_runtime::SavedRcpInterruptMask::from_bits(0).unwrap(),
            move |yielder, _| {
                crate::with_active_yielder(80, rdram_addr as *mut u8, yielder, || {
                    crate::sample_legacy_c_host_interrupt_boundary();
                    body_marker.set(1);
                });
            },
        );
        executor.start_thread(80);
    });

    assert!(crate::run_one_step());
    assert_eq!(
        typed_marker.get(),
        1,
        "typed B sampled parked legacy A's enabled Status on its first resume"
    );
    assert!(with_executor(|executor| executor
        .host_kernel_work_deadline()
        .is_none()));
    assert_eq!(
        peripherals_evidence_snapshot()
            .pending_host_interrupt_routes
            .len(),
        1,
        "typed B accepted legacy A's retained occurrence despite a closed saved gate"
    );
    assert!(crate::run_one_step());
    assert_eq!(
        LEGACY_C_DIRECT_PIF_MARKER.with(std::cell::Cell::get),
        2,
        "legacy A continued before its accepted HostKernel work committed"
    );
    assert!(crate::run_one_step());
    assert_eq!(LEGACY_C_DIRECT_PIF_MARKER.with(std::cell::Cell::get), 3);
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
}

#[test]
fn generated_c_mi_mask_command_survives_thread_switch_round_trip() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    let mut rdram = vec![0u8; 0x1000];
    let rdram_addr = rdram.as_mut_ptr() as usize;
    let source_bit = fn64_runtime::InterruptSource::Sp.bit();
    let a_marker = std::rc::Rc::new(std::cell::Cell::new(0));
    let a_body_marker = std::rc::Rc::clone(&a_marker);
    with_executor(|executor| {
        executor.create_thread_with_saved_rcp_interrupt_mask(
            81,
            10,
            fn64_runtime::SavedRcpInterruptMask::from_bits(0).unwrap(),
            move |yielder, _| {
                crate::with_active_yielder(81, rdram_addr as *mut u8, yielder, || {
                    crate::fn64_c_mmio_write_w(0xFFFF_FFFF_A430_000C, 1 << 1);
                    a_body_marker.set(1);
                    assert_eq!(
                        yielder.suspend(fn64_runtime::Yield::PauseSelf),
                        fn64_runtime::Resume::Continue
                    );
                    assert_eq!(
                        u32::from(crate::live_saved_rcp_interrupt_mask().bits()),
                        source_bit,
                        "A's raw MI command was replaced by its stale saved mask"
                    );
                    a_body_marker.set(2);
                });
            },
        );
        executor.start_thread(81);
    });

    // An MI register write posts without stalling the CPU, so A runs to its pause.
    assert!(crate::run_one_step());
    assert_eq!(a_marker.get(), 1);
    assert_eq!(
        u32::from(crate::live_saved_rcp_interrupt_mask().bits()),
        source_bit
    );

    let b_marker = std::rc::Rc::new(std::cell::Cell::new(0));
    let b_body_marker = std::rc::Rc::clone(&b_marker);
    with_executor(|executor| {
        executor.create_thread_with_saved_rcp_interrupt_mask(
            82,
            20,
            fn64_runtime::SavedRcpInterruptMask::from_bits(0).unwrap(),
            move |yielder, _| {
                crate::with_active_yielder(82, rdram_addr as *mut u8, yielder, || {
                    assert_eq!(crate::live_saved_rcp_interrupt_mask().bits(), 0);
                    b_body_marker.set(1);
                });
            },
        );
        executor.start_thread(82);
    });

    assert!(crate::run_one_step());
    assert_eq!(b_marker.get(), 1);
    assert!(crate::run_one_step());
    assert_eq!(a_marker.get(), 2);
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
}

#[test]
fn outer_scheduler_commits_exact_direct_pif_work_before_guest_resume() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    with_host(|host| {
        host.device_fabric
            .set_pif_control_latency(fn64_runtime::Cycles::new(1))
    });
    assert!(write_raw_mmio_word(0xFFFF_FFFF_BFC0_07FC, 0x0000_0008));
    advance_virtual_time(sim_time() + 1);
    set_mi_interrupt_mask(fn64_runtime::InterruptSource::Si.bit());
    let occurrence = host_interrupt_occurrence_ready().expect("SI occurrence must be ready");
    let accepted_at = sim_time();
    let marker = std::rc::Rc::new(std::cell::Cell::new(0));
    let body_marker = std::rc::Rc::clone(&marker);
    with_executor(|executor| {
        executor.create_thread_with_saved_rcp_interrupt_mask(
            77,
            10,
            fn64_runtime::SavedRcpInterruptMask::from_bits(
                fn64_runtime::InterruptSource::Si.bit() as u8
            )
            .unwrap(),
            move |yielder, _| {
                body_marker.set(1);
                assert_eq!(
                    yielder.suspend(fn64_runtime::Yield::HostInterruptAccepted {
                        occurrence,
                        profile: fn64_runtime::HostKernelAdapterProfile::N64RecompLibultraV1,
                        service_class: fn64_runtime::HostKernelServiceClass::DirectPifSi,
                    }),
                    fn64_runtime::Resume::Continue
                );
                body_marker.set(2);
            },
        );
        executor.start_thread(77);
    });

    assert!(crate::run_one_step());
    assert_eq!(marker.get(), 1, "accepted work must park the guest");
    assert_eq!(
        with_executor(|executor| executor.host_kernel_work_deadline()),
        Some(fn64_runtime::EmulatedInstant::new(accepted_at + 536))
    );
    assert_eq!(
        peripherals_evidence_snapshot()
            .pending_host_interrupt_routes
            .len(),
        1
    );

    assert!(crate::run_one_step());
    assert_eq!(sim_time(), accepted_at + 536);
    assert_eq!(marker.get(), 2, "guest resumed before exact work commit");
    assert!(with_executor(|executor| executor
        .host_kernel_work_deadline()
        .is_none()));
    assert!(peripherals_evidence_snapshot()
        .pending_host_interrupt_routes
        .is_empty());
}

#[test]
fn rom_reload_retires_active_direct_pif_work_with_its_route() {
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
    load_rom(vec![0; 0x100]);
    with_host(|host| {
        host.device_fabric
            .set_pif_control_latency(fn64_runtime::Cycles::new(1))
    });
    assert!(write_raw_mmio_word(0xFFFF_FFFF_BFC0_07FC, 0x0000_0008));
    advance_virtual_time(sim_time() + 1);
    set_mi_interrupt_mask(fn64_runtime::InterruptSource::Si.bit());
    let occurrence = host_interrupt_occurrence_ready().expect("SI occurrence must be ready");
    with_executor(|executor| {
        executor.create_thread_with_saved_rcp_interrupt_mask(
            78,
            10,
            fn64_runtime::SavedRcpInterruptMask::from_bits(
                fn64_runtime::InterruptSource::Si.bit() as u8
            )
            .unwrap(),
            move |yielder, _| {
                let _ = yielder.suspend(fn64_runtime::Yield::HostInterruptAccepted {
                    occurrence,
                    profile: fn64_runtime::HostKernelAdapterProfile::N64RecompLibultraV1,
                    service_class: fn64_runtime::HostKernelServiceClass::DirectPifSi,
                });
            },
        );
        executor.start_thread(78);
    });
    assert!(crate::run_one_step());
    assert!(with_executor(|executor| executor
        .host_kernel_work_deadline()
        .is_some()));

    load_rom(vec![0; 0x100]);

    assert!(with_executor(|executor| executor
        .host_kernel_work_deadline()
        .is_none()));
    assert!(peripherals_evidence_snapshot()
        .pending_host_interrupt_routes
        .is_empty());
    with_executor(|executor| *executor = fn64_runtime::Executor::new());
}

#[test]
#[cfg(not(feature = "recomp-rs"))]
fn cartridge_write_latch_c_coroutine_samples_before_the_read_stall() {
    thread_local! {
        static RESULT: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    }
    unsafe extern "C" fn entry(_rdram: *mut u8, _ctx: *mut RecompContext) {
        let cart = 0xffff_ffff_b000_0000;
        crate::fn64_c_mmio_write_w(cart, 0x1234_5678);
        let word = crate::fn64_c_mmio_read_w(cart + 4) as u32;
        crate::fn64_c_mmio_write_w(cart, 0xabcd_0123);
        let half = crate::fn64_c_mmio_read_subword(cart + 6, 2);
        let rom = crate::fn64_c_mmio_read_w(cart) as u32;
        RESULT.with(|result| *result.borrow_mut() = vec![word, half, rom]);
    }

    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    load_rom(vec![0; 64]);
    with_host(|host| {
        host.device_fabric
            .set_pi_domain_timing(fn64_runtime::PiDomain::Domain1, RETAIL_PI_DOM1)
    });
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x1000);
    unsafe { crate::boot_thread0(rdram.as_mut_ptr(), rdram.len(), entry, 1, 10) };
    let mut steps = 0;
    while crate::run_one_step() {
        steps += 1;
        assert!(steps < 10, "cartridge probe did not finish");
    }
    assert_eq!(crate::sim_time(), 3 * 194);
    assert_eq!(RESULT.with(|result| result.take()), [0x1234_5678, 0x0123, 0]);
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
}

#[test]
fn cartridge_write_latch_returns_the_first_word_once_across_addresses() {
    load_rom(vec![0x11; 64]);
    let status = 0xffff_ffff_a460_0010;
    let cart = 0xffff_ffff_b000_0000;
    assert!(write_raw_mmio_word(cart + 12, 1));
    assert!(write_raw_mmio_word(cart + 16, 0));
    assert!(write_raw_mmio_word(cart + 20, 2));
    assert_eq!(read_raw_mmio_word(cart), Some(1));
    assert_eq!(read_raw_mmio_word(cart), Some(0x1111_1111));
    assert_eq!(read_raw_mmio_word(cart + 12), Some(0x1111_1111));
    assert!(write_raw_mmio_word(cart, 0x3456_7890));
    assert_eq!(read_raw_mmio_word(status), Some(fn64_runtime::PI_STATUS_IO_BUSY));
    assert_eq!(read_raw_mmio_word(cart + 4), Some(0x3456_7890));
    assert_eq!(read_raw_mmio_word(status), Some(0));
}

/// nemu64-test's "cart-writing: Write32 (outside of ROM), Read32".
#[test]
fn a_write_to_the_locked_pif_rom_leaves_the_cartridge_latch_alone() {
    load_rom(vec![0x11; 64]);
    let cart = 0xffff_ffff_b000_0000;
    for pif_rom in [0xffff_ffff_bfc0_0000, 0xffff_ffff_bfc0_07bc] {
        assert!(write_raw_mmio_word(pif_rom, 0xbadc_0ffe));
        assert!(write_raw_mmio_word(cart, 0xdecaf));
        assert_eq!(read_raw_mmio_word(cart), Some(0xdecaf));
        assert_eq!(read_raw_mmio_word(cart), Some(0x1111_1111));
    }
}

#[test]
fn the_pi_answers_up_to_the_end_of_its_domain() {
    load_rom(vec![0x11; 64]);
    for physical in [0x2000_0000u32, 0x3000_0000, 0x7fff_fff8] {
        let at = 0x9000_0000_0000_0000 | u64::from(physical);
        assert!(write_raw_mmio_word(at, 1));
        assert_eq!(
            read_raw_mmio_word(at),
            Some((physical & 0xffff) * 0x1_0001),
            "{at:#x}"
        );
    }
    let cart = 0xffff_ffff_b000_0000;
    assert_eq!(read_raw_mmio_word(cart), Some(0x1111_1111));
}

#[test]
fn cartridge_write_latch_expires_with_the_bus_and_clears_on_pi_reset() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    load_rom(vec![0; 64]);
    let cart = 0xffff_ffff_b000_0000;
    let status = 0xffff_ffff_a460_0010;
    with_host(|host| {
        host.device_fabric.set_pi_domain_timing(
            fn64_runtime::PiDomain::Domain1,
            fn64_runtime::PiDomainTiming {
                latency: 64,
                pulse_width: 18,
                page_size: 7,
                release: 3,
            },
        );
    });
    assert!(write_raw_mmio_word(cart, 7));
    advance_virtual_time(193);
    assert_eq!(read_raw_mmio_word(status), Some(fn64_runtime::PI_STATUS_IO_BUSY));
    assert!(write_raw_mmio_word(cart + 4, 8));
    advance_virtual_time(194);
    assert_eq!(read_raw_mmio_word(status), Some(0));
    assert_eq!(read_raw_mmio_word(cart), Some(0));
    assert!(write_raw_mmio_word(cart, 9));
    assert!(write_raw_mmio_word(status, 1));
    assert_eq!(read_raw_mmio_word(cart), Some(0));
    assert_eq!(read_raw_mmio_word(status), Some(0));
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
}

/// The probe and the flush of MIT nemu64-test `src/isviewer.rs`.
#[test]
fn a_debug_port_is_absent_until_attached_and_then_collects_text() {
    const TEXT: u64 = 0xffff_ffff_b3ff_0020;
    const LENGTH: u64 = 0xffff_ffff_b3ff_0014;
    let settle = || with_host(|host| host.device_fabric.take_cart_write());
    let store = |address, word| {
        assert!(write_raw_mmio_word(address, word));
        settle();
    };
    load_rom(vec![0u8; 0x1000]);
    store(TEXT, 0x1234_5678);
    assert_eq!(read_raw_mmio_word(TEXT), Some(0x0020_0020));

    let heard = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = heard.clone();
    crate::attach_debug_port(move |text| sink.borrow_mut().push(text.to_vec()));
    store(TEXT, 0x1234_5678);
    assert_eq!(read_raw_mmio_word(TEXT), Some(0x1234_5678));
    store(TEXT, u32::from_be_bytes(*b"hell"));
    store(TEXT + 4, u32::from_be_bytes(*b"o\nxx"));
    assert!(heard.borrow().is_empty());
    store(LENGTH, 6);
    store(LENGTH, u32::MAX);
    let heard = heard.borrow();
    assert_eq!(heard[0], b"hello\n");
    assert_eq!((heard.len(), heard[1].len()), (2, 0xffe0));

    // The port keeps to its 64 KiB, and the bus latch still answers first.
    assert_eq!(read_raw_mmio_word(0xffff_ffff_b3fe_fffc), Some(0xfffc_fffc));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_b400_0000), Some(0));
    assert!(write_raw_mmio_word(TEXT, 7));
    assert_eq!(read_raw_mmio_word(LENGTH), Some(7));
    drop(heard);
    let _ = crate::teardown_and_reset_session();
    load_rom(vec![0u8; 0x1000]);
    assert_eq!(read_raw_mmio_word(TEXT), Some(0x0020_0020));
}

#[test]
fn raw_cartridge_window_reads_installed_rom_through_both_direct_segments() {
    load_rom(vec![0x10, 0x20, 0x30, 0x40, 0xAA, 0xBB, 0xCC, 0xDD]);
    assert_eq!(read_raw_mmio_word(0xFFFF_FFFF_B000_0000), Some(0x1020_3040));
    assert_eq!(read_raw_mmio_word(0x0000_0000_9000_0004), Some(0xAABB_CCDD));
    assert_eq!(cartridge_rom_window_offset(0xFFFF_FFFF_AFFF_FFFC), None);
    assert_eq!(cartridge_rom_window_offset(0xFFFF_FFFF_C000_0000), None);
    assert_eq!(cartridge_rom_window_offset(0x0000_0001_B000_0000), None);
}

/// nemu64-test's "cart: Read16" and "cart: Read8", then the end of the ROM, in
/// the generated-C and the Rust lane.
#[test]
fn subword_cartridge_reads_skip_every_other_halfword() {
    let rom = [
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x21, 0x43, 0x65, 0x87,
    ];
    load_rom(rom.to_vec());
    let hooks = fn64_cpu_runtime::set_mmio_hooks(Some(read_raw_mmio_word), None);
    let mut none = [];
    let rust = fn64_cpu_runtime::Rdram::new(&mut none);
    let cart = 0xffff_ffff_b000_0000;
    let half = |at: u64| {
        let value = crate::fn64_c_mmio_read_subword(cart + at, 2);
        assert_eq!(u32::from(rust.load_hu(cart + at)), value, "{at}");
        value
    };
    let byte = |at: u64| {
        let value = crate::fn64_c_mmio_read_subword(cart + at, 1);
        assert_eq!(u32::from(rust.load_bu(cart + at)), value, "{at}");
        value
    };
    assert_eq!(
        [0, 2, 4, 6, 8].map(half),
        [0x0123, 0x89ab, 0x89ab, 0x2143, 0x2143]
    );
    assert_eq!(
        [0, 1, 2, 3, 4, 5, 6, 7].map(byte),
        [0x01, 0x23, 0x89, 0xab, 0x89, 0xab, 0x21, 0x43]
    );
    assert_eq!([half(10), half(12), half(14)], [0x000a, 0x000c, 0x000e]);
    fn64_cpu_runtime::set_mmio_hooks(hooks.0, hooks.1);
}

/// Every device on the PI bus answers from the halfword it is asked for.
#[test]
fn pi_bus_words_start_at_any_halfword() {
    load_rom(vec![0u8; 0x1000]);
    crate::attach_debug_port(|_| {});
    let port = 0xffff_ffff_b3ff_0000u64;
    let settle = || with_host(|host| host.device_fabric.take_cart_write());
    for (at, word) in [
        (0x20, 0x0123_4567),
        (0x24, 0x89ab_cdef),
        (0x2a, 0x1122_3344),
    ] {
        assert!(write_raw_mmio_word(port + at, word));
        settle();
    }
    assert_eq!(read_raw_mmio_word(port + 0x22), Some(0x4567_89ab));
    assert_eq!(read_raw_mmio_word(port + 0x28), Some(0x0000_1122));
    assert_eq!(read_raw_mmio_word(port + 0x2c), Some(0x3344_0000));
    assert!(write_raw_mmio_word(port + 0xfffe, 0x5566_7788));
    settle();
    assert_eq!(read_raw_mmio_word(port + 0xfffe), Some(0x5566_0000));
    crate::fn64_c_mmio_write_subword(port + 0x32, 2, 0x99aa);
    settle();
    assert_eq!(read_raw_mmio_word(port + 0x32), Some(0x0000_99aa));
    let _ = crate::teardown_and_reset_session();
}

fn complete_pi_dma() {
    let deadline = with_host(|host| {
        host.device_fabric
            .next_deadline()
            .expect("test expected one pending PI deadline")
            .get()
    });
    advance_virtual_time(deadline);
}

#[test]
fn live_rdram_dma_bounds_logical_bytes_by_complete_native_words() {
    let mut storage = [0u8; 4];
    let mut committed = notify_committed_dma_write;
    let mut dma = unsafe {
        fn64_runtime::ProcessDmaMemory::from_raw_parts(
            storage.as_mut_ptr(),
            storage.len(),
            &mut committed,
        )
    };

    fn64_runtime::DmaMemory::dma_write_bytes(
        &mut dma,
        fn64_runtime::DmaWriterChannel::Pi,
        3,
        &[0xA5],
    );
    assert_eq!(
        fn64_runtime::RdramView::from_storage(&storage).read_u8(RdramAddr::from_offset(3)),
        0xA5
    );

    let outside = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        fn64_runtime::DmaMemory::dma_write_bytes(
            &mut dma,
            fn64_runtime::DmaWriterChannel::Pi,
            4,
            &[0x5A],
        );
    }));
    assert!(outside.is_err(), "one-past-end PI DMA byte must trap");
}

#[test]
fn managed_pi_dma_commits_state_then_posts_completion_before_resume() {
    let mut rom = vec![0u8; 0x100];
    rom[0x20..0x24].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    load_rom_with_fixed_pi_latency(rom, 5);

    let mut rdram = vec![0u8; 0x1000];
    let cart_handle = install_cart_handle(&mut rdram, 0x800);
    let queue = RdramAddr::from_offset(0x300);
    with_executor(|exec| exec.create_mesg_queue(queue, 1));
    let mb = 0x100usize;
    rdram[mb + 0x4..mb + 0x8].copy_from_slice(&0x8000_0300u32.to_ne_bytes());
    rdram[mb + 0x8..mb + 0xC].copy_from_slice(&0x8000_0400u32.to_ne_bytes());
    rdram[mb + 0xC..mb + 0x10].copy_from_slice(&0x20u32.to_ne_bytes());
    rdram[mb + 0x10..mb + 0x14].copy_from_slice(&4u32.to_ne_bytes());

    let mut ctx = ctx_zeroed();
    ctx.r4 = cart_handle;
    ctx.r5 = 0x8000_0100;
    ctx.r6 = 0;
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);
    // Bytes land at issue (hardware streams them in microseconds); busy
    // status and the completion message still honor the modeled latency.
    assert_eq!(
        u32::from_ne_bytes(rdram[0x400..0x404].try_into().unwrap()),
        0xDEAD_BEEF
    );
    assert_eq!(
        with_host(|host| host.device_fabric.snapshot().pi_status),
        fn64_runtime::PI_STATUS_DMA_BUSY
    );
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(99, queue, false)),
        fn64_runtime::RecvMesgOutcome::WouldBlock
    );

    advance_virtual_time(4);
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(99, queue, false)),
        fn64_runtime::RecvMesgOutcome::WouldBlock
    );
    advance_virtual_time(5);
    let snapshot = with_host(|host| host.device_fabric.snapshot());
    assert_eq!(snapshot.pi_status, 0);
    assert_ne!(
        snapshot.mi_pending & fn64_runtime::InterruptSource::Pi.bit(),
        0
    );
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(99, queue, false)),
        fn64_runtime::RecvMesgOutcome::Delivered(0)
    );
    let kinds = with_host(|host| {
        host.device_fabric
            .trace()
            .iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>()
    });
    assert!(matches!(
        kinds[0],
        fn64_runtime::DeviceTraceKind::PiDmaStarted(_)
    ));
    assert!(matches!(
        kinds[1],
        fn64_runtime::DeviceTraceKind::PiBytesCommitted(_)
    ));
    assert_eq!(kinds[2], fn64_runtime::DeviceTraceKind::PiBusyCleared);
    assert_eq!(
        kinds[3],
        fn64_runtime::DeviceTraceKind::MiInterruptRaised(fn64_runtime::InterruptSource::Pi)
    );
    assert!(matches!(
        kinds[4],
        fn64_runtime::DeviceTraceKind::NotificationReady(_)
    ));
    assert_eq!(
        copy_device_trace()
            .into_iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>(),
        kinds,
        "public release-evidence accessor must copy the fabric-owned trace verbatim"
    );
}

#[test]
fn guest_kernel_rejects_managed_pi_host_delivery_after_hardware_commit() {
    with_executor(|exec| {
        *exec = fn64_runtime::Executor::new_with_kernel_authority(
            fn64_runtime::KernelAuthority::guest_kernel(),
        )
    });
    with_host(|host| *host = HostState::default());

    let mut rom = vec![0u8; 0x100];
    rom[0x20..0x24].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    load_rom_with_fixed_pi_latency(rom, 5);
    let mut rdram = vec![0u8; 0x1000];
    let cart_handle = install_cart_handle(&mut rdram, 0x800);
    let queue = RdramAddr::from_offset(0x300);
    with_executor(|exec| exec.create_mesg_queue(queue, 1));
    let mb = 0x100usize;
    rdram[mb + 0x4..mb + 0x8].copy_from_slice(&0x8000_0300u32.to_ne_bytes());
    rdram[mb + 0x8..mb + 0xC].copy_from_slice(&0x8000_0400u32.to_ne_bytes());
    rdram[mb + 0xC..mb + 0x10].copy_from_slice(&0x20u32.to_ne_bytes());
    rdram[mb + 0x10..mb + 0x14].copy_from_slice(&4u32.to_ne_bytes());

    let mut ctx = ctx_zeroed();
    ctx.r4 = cart_handle;
    ctx.r5 = 0x8000_0100;
    ctx.r6 = 0;
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        advance_virtual_time(5);
    }))
    .expect_err("GuestKernel accepted managed PI host delivery");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .expect("kernel-authority panic did not carry a string message");
    assert!(message.contains(
        "device interrupt produced host delivery while GuestKernel owns RCP interrupt delivery"
    ));

    assert_eq!(
        u32::from_ne_bytes(rdram[0x400..0x404].try_into().unwrap()),
        0xDEAD_BEEF
    );
    assert_ne!(
        device_snapshot().mi_pending & fn64_runtime::InterruptSource::Pi.bit(),
        0
    );
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(99, queue, false)),
        fn64_runtime::RecvMesgOutcome::WouldBlock
    );

    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
}

/// Regression for the real OoT interleaving: the object-loading thread
/// submitted DmaMgr's second chunk while another guest thread's managed
/// PI request still owned the hardware channel. Exposing `PiBusy` made
/// DmaMgr return after its first 0x2000-byte chunk and left the display
/// list tail zero. Both calls must succeed immediately, while bytes and
/// completion posts remain strictly FIFO at their separate deadlines.
#[test]
fn managed_pi_dma_serializes_concurrent_callers_fifo() {
    let mut rom = vec![0u8; 0x100];
    rom[0x20..0x24].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    rom[0x40..0x44].copy_from_slice(&[0x55, 0x66, 0x77, 0x88]);
    load_rom_with_fixed_pi_latency(rom, 5);
    fn64_runtime::device_history::keep(true);

    let mut rdram = vec![0u8; 0x1000];
    let cart_handle = install_cart_handle(&mut rdram, 0x800);
    let first_queue = RdramAddr::from_offset(0x300);
    let second_queue = RdramAddr::from_offset(0x340);
    with_executor(|exec| {
        exec.create_mesg_queue(first_queue, 1);
        exec.create_mesg_queue(second_queue, 1);
    });

    let write_mb = |rdram: &mut [u8], mb: usize, queue: u32, dram: u32, dev: u32| {
        rdram[mb + 0x4..mb + 0x8].copy_from_slice(&queue.to_ne_bytes());
        rdram[mb + 0x8..mb + 0xC].copy_from_slice(&dram.to_ne_bytes());
        rdram[mb + 0xC..mb + 0x10].copy_from_slice(&dev.to_ne_bytes());
        rdram[mb + 0x10..mb + 0x14].copy_from_slice(&4u32.to_ne_bytes());
    };
    write_mb(&mut rdram, 0x100, 0x8000_0300, 0x8000_0400, 0x20);
    write_mb(&mut rdram, 0x140, 0x8000_0340, 0x8000_0440, 0x40);

    let mut first = ctx_zeroed();
    first.r4 = cart_handle;
    first.r5 = 0x8000_0100;
    first.r6 = 0;
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut first) };
    assert_eq!(first.r2, 0);

    let mut second = ctx_zeroed();
    second.r4 = cart_handle;
    second.r5 = 0x8000_0140;
    second.r6 = 0;
    second.r2 = 0xBAD0_BAD0;
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut second) };
    assert_eq!(second.r2, 0, "queued managed PI work is accepted");
    assert_eq!(with_host(|host| host.pending_pi_completions.len()), 2);

    // Both transfers' bytes land at issue (hardware drains the burst in
    // microseconds); completion posts stay strictly FIFO at their deadlines.
    assert_eq!(
        u32::from_ne_bytes(rdram[0x400..0x404].try_into().unwrap()),
        0x1122_3344
    );
    assert_eq!(
        u32::from_ne_bytes(rdram[0x440..0x444].try_into().unwrap()),
        0x5566_7788
    );
    advance_virtual_time(5);
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(99, first_queue, false)),
        fn64_runtime::RecvMesgOutcome::Delivered(0)
    );
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(99, second_queue, false)),
        fn64_runtime::RecvMesgOutcome::WouldBlock
    );
    assert_eq!(with_host(|host| host.pending_pi_completions.len()), 1);

    advance_virtual_time(10);
    assert_eq!(
        u32::from_ne_bytes(rdram[0x440..0x444].try_into().unwrap()),
        0x5566_7788
    );
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(99, second_queue, false)),
        fn64_runtime::RecvMesgOutcome::Delivered(0)
    );
    assert!(with_host(|host| host.pending_pi_completions.is_empty()));

    // The queued transfer was admitted at 5, but its bytes landed at issue.
    let history = fn64_runtime::device_history::snapshot().expect("a history");
    fn64_runtime::device_history::keep(false);
    let times: Vec<_> = history
        .operations(fn64_runtime::device_history::OperationClass::Pi)
        .iter()
        .map(|op| (op.started.get(), op.bytes.map(|at| at.get()), op.completed.map(|at| at.get())))
        .collect();
    assert_eq!(times, [(0, Some(0), Some(5)), (5, Some(0), Some(10))]);
}

/// More equal requests can wait than the history keeps copy times for. The
/// ones without a kept time must not take a later one's.
#[test]
fn a_queued_pi_transfer_never_takes_the_copy_time_of_an_equal_later_one() {
    load_rom_with_fixed_pi_latency(vec![0x5a; 0x100], 5);
    fn64_runtime::device_history::keep(true);
    let mut rdram = vec![0u8; 0x1000];
    let cart_handle = install_cart_handle(&mut rdram, 0x800);
    with_executor(|exec| exec.create_mesg_queue(RdramAddr::from_offset(0x300), 1));
    let mut request = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
    for (at, word) in [(0x104, 0x8000_0300), (0x108, 0x8000_0400), (0x10c, 0x20), (0x110, 4)] {
        request.write_u32(RdramAddr::from_offset(at), word);
    }
    let mut start = |times: usize| {
        for _ in 0..times {
            let mut ctx = ctx_zeroed();
            ctx.r4 = cart_handle;
            ctx.r5 = 0x8000_0100;
            unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
            assert_eq!(ctx.r2, 0);
        }
    };
    start(2);
    advance_virtual_time(1);
    start(64);
    assert_eq!(with_host(|host| host.pending_pi_completions.len()), 66);

    let queue = RdramAddr::from_offset(0x300);
    let mut times = Vec::new();
    for deadline in [5, 10, 15] {
        advance_virtual_time(deadline);
        let delivered = with_executor(|exec| exec.recv_mesg(99, queue, false));
        assert_eq!(delivered, fn64_runtime::RecvMesgOutcome::Delivered(0));
        let history = fn64_runtime::device_history::snapshot().expect("a history");
        let last = history.operations(fn64_runtime::device_history::OperationClass::Pi).back().copied();
        times.push(last.map(|op| (op.started.get(), op.bytes.map(|at| at.get()))));
    }
    fn64_runtime::device_history::keep(false);
    with_host(|host| *host = HostState::default());
    // 65 waited and 64 times were kept: the first one's, 0, is gone.
    assert_eq!(times, [Some((5, None)), Some((10, Some(1))), Some((15, Some(1)))]);
}

#[test]
fn mi_authority_exists_before_cartridge_rom_is_installed() {
    let source = fn64_runtime::InterruptSource::Sp;
    set_mi_interrupt_mask(source.bit());
    raise_device_interrupt(source);
    assert!(cpu_interrupt_pending());
    clear_device_interrupt(source);
    assert!(!cpu_interrupt_pending());
    assert!(!with_host(|host| host.rom_installed));
}

#[test]
fn mi_shim_raw_and_generated_c_proxy_share_fixed_cycle_state_and_trace() {
    const SELECTED_MASK: u32 = (1 << 0) | (1 << 2) | (1 << 4);
    const SELECTED_MASK_COMMAND: u32 = (1 << 1) | (1 << 5) | (1 << 9);

    let capture = |write_mask: &dyn Fn()| {
        load_rom(vec![0; 0x100]);
        write_mask();
        for source in [
            fn64_runtime::InterruptSource::Sp,
            fn64_runtime::InterruptSource::Ai,
            fn64_runtime::InterruptSource::Pi,
        ] {
            raise_device_interrupt(source);
        }
        assert!(cpu_interrupt_pending());
        assert_eq!(
            read_raw_mmio_word(0xFFFF_FFFF_A430_000C),
            Some(SELECTED_MASK)
        );
        with_host(|host| {
            (
                host.device_fabric.evidence_snapshot(),
                host.device_fabric.trace().to_vec(),
            )
        })
    };

    let shim = capture(&|| {
        with_executor(|exec| {
            exec.create_thread(0x6d10, 10, move |_, _| {
                let mut ctx = ctx_zeroed();
                ctx.r4 = u64::from(SELECTED_MASK << 16);
                unsafe { crate::system::osSetIntMask_recomp(std::ptr::null_mut(), &mut ctx) };
            });
            exec.start_thread(0x6d10);
        });
        assert!(crate::run_one_step());
    });
    let raw = capture(&|| {
        assert!(write_raw_mmio_word(
            0xFFFF_FFFF_A430_000C,
            SELECTED_MASK_COMMAND
        ));
    });
    let generated_c_proxy = capture(&|| {
        crate::fn64_c_mmio_write_w(0xFFFF_FFFF_A430_000C, SELECTED_MASK_COMMAND);
    });

    assert_eq!(shim, raw);
    assert_eq!(raw, generated_c_proxy);
    assert_eq!(shim.0.guest.now, fn64_runtime::EmulatedInstant::ZERO);
}

#[test]
fn os_virtual_to_physical_masks_kseg0() {
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_1234;
    unsafe { osVirtualToPhysical_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
    assert_eq!(ctx.r2, 0x0000_1234);
}

#[test]
fn os_virtual_to_physical_masks_kseg1() {
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0xA000_5678;
    unsafe { osVirtualToPhysical_recomp(std::ptr::null_mut(), &mut ctx as *mut _) };
    assert_eq!(ctx.r2, 0x0000_5678);
}

#[test]
fn leo_disk_init_returns_a_distinct_public_domain2_handle() {
    let mut rdram = vec![0u8; 0x2000];
    configure_leo_disk(LeoDiskConfig {
        handle_vram: 0x8000_1000,
        latency: 0x12,
        page_size: 0x0D,
        release: 0x02,
        pulse_width: 0x34,
    });
    let mut ctx = ctx_zeroed();
    unsafe { osLeoDiskInit_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0xFFFF_FFFF_8000_1000);

    let view = fn64_runtime::RdramView::from_storage(&rdram);
    let base = RdramAddr::from_offset(0x1000);
    assert_eq!(view.read_u32(base), 0);
    assert_eq!(view.read_u8(base.checked_add(4).unwrap()), 2);
    assert_eq!(view.read_u8(base.checked_add(5).unwrap()), 0x12);
    assert_eq!(view.read_u8(base.checked_add(6).unwrap()), 0x0D);
    assert_eq!(view.read_u8(base.checked_add(7).unwrap()), 0x02);
    assert_eq!(view.read_u8(base.checked_add(8).unwrap()), 0x34);
    assert_eq!(view.read_u8(base.checked_add(9).unwrap()), 1);
    assert_eq!(view.read_u32(base.checked_add(12).unwrap()), 0xa500_0000);
    assert_eq!(view.read_u32(base.checked_add(16).unwrap()), 0);
}

#[test]
fn os_pi_start_dma_marshals_stack_arguments_into_the_shared_epi_path() {
    let mut rom = vec![0u8; 0x100];
    rom[0x20..0x24].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    load_rom(rom);
    let mut rdram = rdram_with_os_rom_base(0x400);
    let stack = 0x40usize;
    rdram[stack + 0x10..stack + 0x14].copy_from_slice(&0x8000_0200u32.to_ne_bytes());
    rdram[stack + 0x14..stack + 0x18].copy_from_slice(&4u32.to_ne_bytes());
    rdram[stack + 0x18..stack + 0x1C].copy_from_slice(&0u32.to_ne_bytes());

    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0100;
    ctx.r5 = 1;
    ctx.r6 = 0;
    ctx.r7 = 0x20;
    ctx.r29 = 0x8000_0040;
    unsafe { osPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    complete_pi_dma();

    assert_eq!(ctx.r2, 0);
    assert_eq!(
        u32::from_ne_bytes(rdram[0x200..0x204].try_into().unwrap()),
        0x1234_5678
    );
    assert_eq!(
        u32::from_ne_bytes(rdram[0x108..0x10C].try_into().unwrap()),
        0x8000_0200
    );
    assert_eq!(
        u32::from_ne_bytes(rdram[0x10C..0x110].try_into().unwrap()),
        0x20
    );
    assert_eq!(
        u32::from_ne_bytes(rdram[0x110..0x114].try_into().unwrap()),
        4
    );
}

#[test]
fn os_pi_start_dma_accepts_a_kseg1_cartridge_address_as_libultra_does() {
    // osRomBase | 0xB000_0020 and osRomBase | 0x20 name the same ROM byte.
    let mut rom = vec![0u8; 0x100];
    rom[0x20..0x24].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    load_rom(rom);
    let mut rdram = rdram_with_os_rom_base(0x400);
    let stack = 0x40usize;
    rdram[stack + 0x10..stack + 0x14].copy_from_slice(&0x8000_0200u32.to_ne_bytes());
    rdram[stack + 0x14..stack + 0x18].copy_from_slice(&4u32.to_ne_bytes());
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x8000_0100;
    ctx.r7 = 0xB000_0020;
    ctx.r29 = 0x8000_0040;
    unsafe { osPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    complete_pi_dma();
    assert_eq!(ctx.r2, 0);
    assert_eq!(
        u32::from_ne_bytes(rdram[0x200..0x204].try_into().unwrap()),
        0x1234_5678
    );

    let mut read_ctx = ctx_zeroed();
    read_ctx.r4 = 0xB000_0020;
    read_ctx.r5 = 0x8000_0240;
    unsafe { osPiReadIo_recomp(rdram.as_mut_ptr(), &mut read_ctx) };
    assert_eq!(read_ctx.r2, 0);
    assert_eq!(
        u32::from_ne_bytes(rdram[0x240..0x244].try_into().unwrap()),
        0x1234_5678
    );
}

#[test]
fn handle_free_pi_calls_trap_without_ipl_os_rom_base() {
    assert_subprocess_aborts_with(
        "pi::tests::__os_pi_start_dma_without_os_rom_base_abort_subprocess_entry",
        "osPiStartDma_recomp",
        "osRomBase is 0x00000000, not a KSEG1 cartridge address",
    );
}

#[test]
#[ignore]
fn __os_pi_start_dma_without_os_rom_base_abort_subprocess_entry() {
    if crate::diag_env::diag_env_present("FN64_ABI_RUN_ABORT_CHECK") {
        load_rom(vec![0u8; 0x100]);
        let mut rdram = vec![0u8; 0x400];
        rdram[0x50..0x54].copy_from_slice(&0x8000_0200u32.to_ne_bytes());
        rdram[0x54..0x58].copy_from_slice(&4u32.to_ne_bytes());
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8000_0100;
        ctx.r7 = 0x20;
        ctx.r29 = 0x8000_0040;
        unsafe { osPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    }
}

#[test]
fn managed_pi_start_that_cannot_complete_traps_instead_of_returning_minus_one() {
    assert_subprocess_aborts_with(
        "pi::tests::__os_pi_start_dma_zero_length_abort_subprocess_entry",
        "osPiStartDma_recomp",
        "cannot start: ZeroLengthPiDma",
    );
}

#[test]
#[ignore]
fn __os_pi_start_dma_zero_length_abort_subprocess_entry() {
    if crate::diag_env::diag_env_present("FN64_ABI_RUN_ABORT_CHECK") {
        load_rom(vec![0u8; 0x100]);
        let mut rdram = rdram_with_os_rom_base(0x400);
        rdram[0x50..0x54].copy_from_slice(&0x8000_0200u32.to_ne_bytes());
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8000_0100;
        ctx.r7 = 0x20;
        ctx.r29 = 0x8000_0040;
        unsafe { osPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    }
}

#[test]
fn os_pi_read_io_remaps_both_arguments_without_losing_the_data_pointer() {
    let mut rom = vec![0u8; 0x80];
    rom[0x20..0x24].copy_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE]);
    load_rom(rom);
    let mut rdram = rdram_with_os_rom_base(0x400);
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x20;
    ctx.r5 = 0x8000_0040;
    unsafe { osPiReadIo_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);
    assert_eq!(
        u32::from_ne_bytes(rdram[0x40..0x44].try_into().unwrap()),
        0xCAFE_BABE
    );

    let mut status = ctx_zeroed();
    status.r2 = 0xDEAD_BEEF;
    unsafe { osPiGetStatus_recomp(std::ptr::null_mut(), &mut status) };
    assert_eq!(status.r2, 0);
}

/// Regression for OoT rs boot's `AudioLoad_Dma` alignment trap.
/// `AudioLoad_Init` stores `osCartRomInit()`'s `$v0` into
/// `gAudioCtx.cartHandle`; ROM PC 0x800B824C later executes the ordinary
/// aligned `sw $t1, 0x14($a0)` through that pointer. The old shim left
/// `$v0` untouched. Seed the exact stale value observed at the failing
/// boot so that implementation returns `0x80125636` and fails this test,
/// while the fixed shim returns the configured aligned guest handle.
#[test]
fn os_cart_rom_init_replaces_stale_unaligned_v0_with_guest_handle() {
    load_rom(vec![0u8; 0x100]);
    set_cart_rom_handle_vram(0x8000_9EA0);
    let mut rdram = vec![0u8; 0x9f00];

    let mut ctx = ctx_zeroed();
    ctx.r2 = 0xFFFF_FFFF_8012_5636;
    unsafe { osCartRomInit_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };

    assert_eq!(ctx.r2, 0xFFFF_FFFF_8000_9EA0);
    assert_eq!(ctx.r2 & 3, 0, "returned OSPiHandle must be word-aligned");
    let view = fn64_runtime::RdramView::from_storage(&rdram);
    let handle = RdramAddr::from_offset(0x9ea0);
    assert_eq!(
        view.read_u8(handle.checked_add(4).unwrap()),
        DEVICE_TYPE_CART
    );
    assert_eq!(view.read_u8(handle.checked_add(9).unwrap()), PI_DOMAIN1);
    assert_eq!(view.read_u32(handle.checked_add(12).unwrap()), 0xb000_0000);
}

/// Regression test for the real double-KSEG0-translation bug
/// `examples/wm2000-boot`'s boot run surfaced (a genuine
/// EXC_BAD_ACCESS deep in `osEPiStartDma_recomp`'s field reads, once
/// boot finally reached its first real PI DMA on thread 6): `mb_addr`
/// is placed at a REALISTIC nonzero vram address (not offset 0, which
/// would hide the bug -- 0 minus 0 is still 0), and the OSIoMesg
/// fields are placed at their real rdram offsets relative to that vram
/// address, not relative to 0.
/// Builds an OSIoMesg exactly as OOTU `DmaMgr_DmaRomToRam` does
/// (`funcs_0.c` asm 0x800008F0-0x80000900): 0x08-byte `OSIoMesgHdr`
/// (retQueue at +0x4), then `dramAddr` +0x8, `devAddr` +0xC, `size`
/// +0x10. The prior version of this test placed fields +0x4 too high to
/// match the buggy 0xC-header shim, so it passed green against the bug --
/// the exact "weak green check" trap. A NON-UNIFORM multi-word ROM
/// payload and a NON-ZERO multi-word `size` make a wrong-offset read
/// (which would pick up size=0, or the wrong devAddr) fail loudly.
#[test]
fn os_epi_start_dma_reads_real_fields_at_a_nonzero_mb_address() {
    // Use a fresh ROM per test (with_pi_dma's HOST state is thread-local
    // per test since each #[test] gets its own OS thread by default).
    // Non-uniform big-endian cart words at devAddr 0x40 so a flat
    // (non-swizzled) DMA, a wrong devAddr, or a truncated len all fail.
    let mut rom = vec![0u8; 0x1000];
    let dev_addr: u32 = 0x40;
    rom[0x40..0x44].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    rom[0x44..0x48].copy_from_slice(&[0x00, 0x00, 0x10, 0x60]); // 0x1060 -- DmaMgr's sentinel
    rom[0x48..0x4C].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    load_rom(rom);

    let mut rdram = vec![0u8; 0x10000];
    let cart_handle = install_cart_handle(&mut rdram, 0x1000);
    let mb_vram: u64 = 0x8000_2000; // a REAL, nonzero vram address
    let mb_offset = 0x2000usize;

    // OSIoMesg fields at mb_offset + {retQueue +0x4, dramAddr +0x8,
    // devAddr +0xC, size +0x10} -- native byte order, DmaMgr's real
    // layout (0x08-byte OSIoMesgHdr).
    let dram_target_vram: u32 = 0x8000_5000;
    let size: u32 = 0xC; // 3 words -- non-zero, multi-word
    rdram[mb_offset + 0x4..mb_offset + 0x8].copy_from_slice(&0u32.to_ne_bytes()); // no retQueue
    rdram[mb_offset + 0x8..mb_offset + 0xC].copy_from_slice(&dram_target_vram.to_ne_bytes());
    rdram[mb_offset + 0xC..mb_offset + 0x10].copy_from_slice(&dev_addr.to_ne_bytes());
    rdram[mb_offset + 0x10..mb_offset + 0x14].copy_from_slice(&size.to_ne_bytes());

    let mut ctx = ctx_zeroed();
    ctx.r4 = cart_handle;
    ctx.r5 = mb_vram;
    ctx.r6 = 0; // OS_READ / ToRdram
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };
    complete_pi_dma();

    // dramAddr (0x8000_5000) -> rdram offset 0x5000. Each big-endian
    // cart word must arrive so the guest's MEM_W reads it intact; rdram
    // is native-word storage, so physical bytes are byte-reversed. A
    // wrong offset would read size=0 (delivering nothing) or the wrong
    // devAddr; a flat copy would byte-reverse the words.
    let w0 = u32::from_ne_bytes(rdram[0x5000..0x5004].try_into().unwrap());
    let w1 = u32::from_ne_bytes(rdram[0x5004..0x5008].try_into().unwrap());
    let w2 = u32::from_ne_bytes(rdram[0x5008..0x500C].try_into().unwrap());
    assert_eq!(w0, 0x1234_5678, "first ROM word must be delivered intact");
    assert_eq!(
        w1, 0x0000_1060,
        "second word (DmaMgr's 0x1060 sentinel) proves the full size was read, not 0/one word"
    );
    assert_eq!(w2, 0xDEAD_BEEF, "third word confirms the exact len (0xC)");
    // And nothing spilled past the declared length.
    let after = u32::from_ne_bytes(rdram[0x500C..0x5010].try_into().unwrap());
    assert_eq!(after, 0, "DMA must not write past size (0xC bytes)");
}

/// Regression test for the OoT-boot hang (2026-07-14): `osEPiReadIo`
/// delivered the cartridge word into rdram FLAT, but the guest reads
/// individual bytes back through `MEM_BU`'s `^3` byte-lane XOR (rdram is
/// native-endian-word storage). `Locale_Init` DMAs the ROM header, `lbu`s
/// the region byte, accepts only 'E'/'J', else `LogUtils_HungupThread`s.
/// A flat copy delivered the wrong byte -> neither-E-nor-J -> deliberate
/// hang. This models that exact read with a distinguishable word so a
/// regression to flat semantics fails here, not 8 frames into a boot.
#[test]
fn os_epi_read_io_word_reads_back_through_mem_bu_unswapped() {
    // ROM word at devAddr 0x3C = `5A 4C 4A 00` (OoT's real `Z L J \0`);
    // guest wants MEM_BU(dram+2) == 0x4A ('J').
    let mut rom = vec![0u8; 0x100];
    rom[0x3C..0x40].copy_from_slice(&[0x5A, 0x4C, 0x4A, 0x00]);
    load_rom(rom);

    let mut rdram = vec![0u8; 0x1000];
    let cart_handle = install_cart_handle(&mut rdram, 0x100);
    let dram_vram: u64 = 0x8000_0024;
    let dram_off = 0x24usize;

    let mut ctx = ctx_zeroed();
    ctx.r4 = cart_handle;
    ctx.r5 = 0x3C; // devAddr
    ctx.r6 = dram_vram; // dramAddr
    unsafe { osEPiReadIo_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };

    // MEM_BU(dram_off ^ 3) is the guest's byte read; +2 must be 'J'.
    assert_eq!(rdram[dram_off ^ 3], 0x5A); // 'Z'
    assert_eq!(rdram[(dram_off + 2) ^ 3], 0x4A); // 'J' -- the region byte
                                                 // And MEM_W reads the cart word intact (native-endian word storage).
    let w = u32::from_ne_bytes(rdram[dram_off..dram_off + 4].try_into().unwrap());
    assert_eq!(w, 0x5A4C_4A00);
}

/// Regression test for the SRAM-DMA-treated-as-ROM crash (2026-07-15):
/// OoT's `Sram_InitSram -> SsSram_ReadWrite -> SsSram_Dma` issues a PI DMA
/// with `devAddr = 0x08000000` (PI_DOM2_ADDR2, the SRAM cartridge base --
/// rcp.h:714), which the old `osEPiStartDma_recomp` blindly read from the
/// ROM image -> `InMemoryRom::read_into` past the 55MB ROM -> loud trap.
/// The fix routes domain-2 devAddrs to the registered `SaveStorage`.
///
/// Drives the REAL raw-pointer shim path (not `PiDma::start_dma`) for both
/// directions: build an OSIoMesg exactly as `SsSram_Dma` does (dramAddr
/// +0x8, devAddr +0xC, size +0x10, per pi.h:52-58), OS_WRITE the pattern to
/// SRAM, then OS_READ it back into a different rdram region and assert the
/// guest's own `MEM_BU`/`MEM_W` accessors read every byte in the SAME
/// order. A flat (non-swizzled) copy in either direction fails here.
#[test]
fn os_epi_start_dma_round_trips_sram_save_domain() {
    // A ROM whose bytes at offset 0 are DISTINCT from the SRAM pattern, so
    // a regression that reads the ROM instead of the save is caught.
    let mut rom = vec![0u8; 0x1000];
    rom[0..4].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
    load_rom(rom);
    // OoT uses 32 KiB banked SRAM.
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::SramBanked,
    )));

    let mut rdram = vec![0u8; 0x10000];
    let sram_handle = install_sram_handle(
        &mut rdram,
        0x1000,
        fn64_runtime::PiDomainTiming {
            latency: 0x12,
            pulse_width: 0x34,
            page_size: 0x0d,
            release: 2,
        },
    );
    let mb_offset = 0x2000usize;
    let mb_vram: u64 = 0x8000_2000;
    // EPI callers provide the offset from the handle's base; the shared
    // resolver must form 0x0800_0010 before entering the PI fabric.
    let sram_dev_addr: u32 = 0x10;
    let size: u32 = 8;

    // Guest lays 8 distinct bytes at rdram 0x5000 via MEM_BU (byte-lane
    // `^3`), the way it would build a save record before writing it out.
    let src = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let src_off = 0x5000usize;
    for (k, &b) in src.iter().enumerate() {
        rdram[(src_off + k) ^ 3] = b;
    }
    // OSIoMesg for the WRITE (OS_WRITE=1 -> FromRdram).
    rdram[mb_offset + 0x4..mb_offset + 0x8].copy_from_slice(&0u32.to_ne_bytes());
    rdram[mb_offset + 0x8..mb_offset + 0xC].copy_from_slice(&0x8000_5000u32.to_ne_bytes());
    rdram[mb_offset + 0xC..mb_offset + 0x10].copy_from_slice(&sram_dev_addr.to_ne_bytes());
    rdram[mb_offset + 0x10..mb_offset + 0x14].copy_from_slice(&size.to_ne_bytes());
    let mut ctx = ctx_zeroed();
    ctx.r4 = sram_handle;
    ctx.r5 = mb_vram;
    ctx.r6 = 1; // OS_WRITE
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };
    assert_eq!(
        with_host(|host| {
            host.device_fabric
                .pi_domain_timing(fn64_runtime::PiDomain::Domain2)
        }),
        fn64_runtime::PiDomainTiming {
            latency: 0x12,
            pulse_width: 0x34,
            page_size: 0x0d,
            release: 2,
        }
    );
    complete_pi_dma();

    // OSIoMesg for the READ back into a DIFFERENT region (0x6000).
    let dst_off = 0x6000usize;
    rdram[mb_offset + 0x8..mb_offset + 0xC].copy_from_slice(&0x8000_6000u32.to_ne_bytes());
    let mut ctx = ctx_zeroed();
    ctx.r4 = sram_handle;
    ctx.r5 = mb_vram;
    ctx.r6 = 0; // OS_READ
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };
    complete_pi_dma();

    // Guest reads readBuff[k] via MEM_BU((dst)+k) = rdram[(dst+k)^3];
    // every byte must match the original -- swizzle cancels round-trip.
    for (k, &b) in src.iter().enumerate() {
        assert_eq!(
            rdram[(dst_off + k) ^ 3],
            b,
            "SRAM round-trip byte {k}: save DMA must route to the save store, \
                 word-swizzled, not the ROM"
        );
    }
    // The ROM byte at offset 0 (0xAA) must NOT appear -- proves the read
    // hit the save store, not the ROM image.
    assert_ne!(rdram[dst_off ^ 3], 0xAA);
    let save_operations = crate::copy_save_operations();
    assert_eq!(save_operations.len(), 2);
    assert_eq!(
        save_operations
            .iter()
            .map(|event| (event.device, event.operation, event.offset, event.len))
            .collect::<Vec<_>>(),
        vec![
            (
                fn64_runtime::SaveType::SramBanked,
                fn64_runtime::SaveOperationKind::Write,
                0x10,
                8,
            ),
            (
                fn64_runtime::SaveType::SramBanked,
                fn64_runtime::SaveOperationKind::Read,
                0x10,
                8,
            ),
        ]
    );
}

/// Regression test for the real infinite-loop bug `examples/wm2000-boot`
/// surfaced (2026-07-14): `osEPiStartDma_recomp` never wrote `ctx.r2`
/// ($v0), so NWXE's chunked-DMA caller (`func_80000660`, asm
/// 0x800006E4-0x800006FC: `bne $v0, $zero, L_800006E4`) read whatever
/// stale value `r2` already held and looped forever instead of falling
/// through to `osRecvMesg`. Seed `ctx.r2` with a realistic STALE
/// NON-ZERO value beforehand (mirroring the real caller's register
/// state at the call site) so a regression that stops writing `ctx.r2`
/// would fail this test even though a zero-initialized `ctx` would
/// have hidden the bug.
#[test]
fn os_epi_start_dma_writes_zero_return_value_even_with_stale_nonzero_r2() {
    load_rom(vec![0xCDu8; 0x1000]);

    let mut rdram = vec![0u8; 0x10000];
    let cart_handle = install_cart_handle(&mut rdram, 0x1000);
    let mb_offset = 0x2000usize;
    // DmaMgr's real OSIoMesg layout: retQueue +0x4, dramAddr +0x8,
    // devAddr +0xC, size +0x10 (0x08-byte OSIoMesgHdr).
    rdram[mb_offset + 0x4..mb_offset + 0x8].copy_from_slice(&0u32.to_ne_bytes());
    rdram[mb_offset + 0x8..mb_offset + 0xC].copy_from_slice(&0x8000_5000u32.to_ne_bytes());
    rdram[mb_offset + 0xC..mb_offset + 0x10].copy_from_slice(&0u32.to_ne_bytes());
    rdram[mb_offset + 0x10..mb_offset + 0x14].copy_from_slice(&4u32.to_ne_bytes());

    let mut ctx = ctx_zeroed();
    ctx.r4 = cart_handle;
    ctx.r5 = 0x8000_2000;
    ctx.r6 = 0; // OS_READ / ToRdram
    ctx.r2 = 0x1234; // stale non-zero, as a real caller's register would hold
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };

    assert_eq!(
        ctx.r2, 0,
        "osEPiStartDma_recomp must overwrite $v0 with 0 (success) on every \
             accepted-start path, or NWXE's chunked-DMA retry loop spins forever"
    );
}

#[test]
fn os_epi_raw_start_dma_reads_rom_with_fifth_argument_from_stack() {
    let mut rom = vec![0u8; 0x100];
    rom[0x20..0x28].copy_from_slice(&[0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87]);
    load_rom(rom);
    let mut rdram = vec![0u8; 0x100];
    let cart_handle = install_cart_handle(&mut rdram, 0x20);
    rdram[0x40 + 0x10..0x40 + 0x14].copy_from_slice(&8u32.to_ne_bytes());

    let mut ctx = ctx_zeroed();
    ctx.r4 = cart_handle;
    ctx.r5 = 0;
    ctx.r6 = 0x20;
    ctx.r7 = 0x8000_0080;
    ctx.r29 = 0x8000_0040;
    unsafe { osEPiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    complete_pi_dma();
    assert_eq!(ctx.r2, 0);
    for (index, expected) in [0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87]
        .into_iter()
        .enumerate()
    {
        assert_eq!(rdram[(0x80 + index) ^ 3], expected);
    }
}

#[test]
fn pi_writes_to_read_only_rom_return_minus_one() {
    load_rom(vec![0u8; 0x100]);
    let mut rdram = vec![0u8; 0x100];
    let cart_handle = install_cart_handle(&mut rdram, 0x20);
    rdram[0x40 + 0x10..0x40 + 0x14].copy_from_slice(&8u32.to_ne_bytes());
    let mut ctx = ctx_zeroed();
    ctx.r4 = cart_handle;
    ctx.r5 = 1;
    ctx.r6 = 0x20;
    ctx.r7 = 0x8000_0080;
    ctx.r29 = 0x8000_0040;
    unsafe { osEPiRawStartDma_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, u64::MAX);
}

#[test]
fn managed_raw_and_programmed_epi_calls_share_handle_address_and_timing_authority() {
    let mut rom = vec![0u8; 0x100];
    rom[0x20..0x24].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    load_rom(rom);
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::SramBanked,
    )));
    let mut rdram = vec![0u8; 0x800];
    let cart_timing = fn64_runtime::PiDomainTiming {
        latency: 0x21,
        pulse_width: 0x32,
        page_size: 0x0b,
        release: 1,
    };
    let save_timing = fn64_runtime::PiDomainTiming {
        latency: 0x43,
        pulse_width: 0x54,
        page_size: 0x0c,
        release: 2,
    };
    unsafe {
        write_epi_handle(
            rdram.as_mut_ptr(),
            0x8000_0100,
            DEVICE_TYPE_CART,
            fn64_runtime::PiDomain::Domain1,
            cart_timing,
            0xb000_0000,
        )
    };
    let cart_handle = 0xFFFF_FFFF_8000_0100;
    let save_handle = install_sram_handle(&mut rdram, 0x140, save_timing);

    // Raw EPI DMA consumes the same handle decode as managed EPI. The
    // request stores fn64's internal ROM offset while raw MMIO exposes
    // the handle's domain timing immediately.
    rdram[0x40 + 0x10..0x40 + 0x14].copy_from_slice(&4u32.to_ne_bytes());
    let mut raw = ctx_zeroed();
    raw.r4 = cart_handle;
    raw.r5 = 0;
    raw.r6 = 0x20;
    raw.r7 = 0x8000_0200;
    raw.r29 = 0x8000_0040;
    unsafe { osEPiRawStartDma_recomp(rdram.as_mut_ptr(), &mut raw) };
    assert_eq!(raw.r2, 0);
    assert_eq!(
        with_host(|host| host.device_fabric.pending_pi_request().unwrap().device),
        fn64_runtime::PiDeviceAddress::RomOffset(0x20)
    );
    assert_eq!(
        read_raw_mmio_word(0xA460_0014),
        Some(cart_timing.latency as u32)
    );
    assert_eq!(
        read_raw_mmio_word(0xA460_0018),
        Some(cart_timing.pulse_width as u32)
    );
    complete_pi_dma();

    // The public OR rule also admits an already-absolute KSEG1 device
    // address. Segment removal happens only after the OR, at the PI
    // boundary, so this reaches the same ROM byte as offset 0x20 above.
    let mut absolute = ctx_zeroed();
    absolute.r4 = cart_handle;
    absolute.r5 = 0xb000_0020;
    absolute.r6 = 0x8000_0204;
    unsafe { osEPiReadIo_recomp(rdram.as_mut_ptr(), &mut absolute) };
    assert_eq!(absolute.r2, 0);
    assert_eq!(
        u32::from_ne_bytes(rdram[0x204..0x208].try_into().unwrap()),
        0x1234_5678
    );

    // Managed EPI forms baseAddress | devAddr for SRAM and publishes the
    // second handle's settings through those same raw registers.
    let mb = 0x300usize;
    rdram[mb + 0x4..mb + 0x8].copy_from_slice(&0u32.to_ne_bytes());
    rdram[mb + 0x8..mb + 0xC].copy_from_slice(&0x8000_0240u32.to_ne_bytes());
    rdram[mb + 0xC..mb + 0x10].copy_from_slice(&0x10u32.to_ne_bytes());
    rdram[mb + 0x10..mb + 0x14].copy_from_slice(&4u32.to_ne_bytes());
    let mut managed = ctx_zeroed();
    managed.r4 = save_handle;
    managed.r5 = 0x8000_0300;
    managed.r6 = 0;
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut managed) };
    assert_eq!(managed.r2, 0);
    assert_eq!(
        with_host(|host| host.device_fabric.pending_pi_request().unwrap().device),
        fn64_runtime::PiDeviceAddress::SramOffset(0x10)
    );
    assert_eq!(
        read_raw_mmio_word(0xA460_0024),
        Some(save_timing.latency as u32)
    );
    assert_eq!(
        read_raw_mmio_word(0xA460_0028),
        Some(save_timing.pulse_width as u32)
    );
    complete_pi_dma();

    // Programmed I/O uses the same resolver in both directions rather
    // than retaining a third handle/address implementation.
    let mut write = ctx_zeroed();
    write.r4 = save_handle;
    write.r5 = 0x20;
    write.r6 = 0xCAFE_BABE;
    unsafe { osEPiWriteIo_recomp(rdram.as_mut_ptr(), &mut write) };
    assert_eq!(write.r2, 0);
    let mut read = ctx_zeroed();
    read.r4 = save_handle;
    read.r5 = 0x20;
    read.r6 = 0x8000_0280;
    unsafe { osEPiReadIo_recomp(rdram.as_mut_ptr(), &mut read) };
    assert_eq!(read.r2, 0);
    assert_eq!(
        u32::from_ne_bytes(rdram[0x280..0x284].try_into().unwrap()),
        0xCAFE_BABE
    );
    assert_eq!(
        crate::copy_save_operations()
            .iter()
            .map(|event| (event.operation, event.offset, event.len))
            .collect::<Vec<_>>(),
        vec![
            (fn64_runtime::SaveOperationKind::Read, 0x10, 4),
            (fn64_runtime::SaveOperationKind::Write, 0x20, 4),
            (fn64_runtime::SaveOperationKind::Read, 0x20, 4),
        ]
    );
}

#[test]
fn epi_handle_for_unbacked_public_device_space_is_a_loud_typed_trap() {
    let mut rdram = vec![0u8; 0x200];
    unsafe {
        write_epi_handle(
            rdram.as_mut_ptr(),
            0x8000_0100,
            DEVICE_TYPE_64DD,
            fn64_runtime::PiDomain::Domain2,
            fn64_runtime::PiDomainTiming::default(),
            0xa500_0000,
        )
    };
    fn64_runtime::arm_unsupported_events(None).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        resolve_epi_device_address(rdram.as_mut_ptr(), 0x8000_0100, 0, "typed EPI test")
    }));
    assert!(result.is_err());
    let events = fn64_runtime::copy_unsupported_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].subsystem, fn64_runtime::UnsupportedSubsystem::Abi);
    assert_eq!(events[0].operation, "abi.pi.epi-handle");
    assert_eq!(
        events[0].disposition,
        fn64_runtime::UnsupportedDisposition::LoudTrap
    );
    assert!(events[0].context.contains("0x05000000"));
    fn64_runtime::complete_unsupported_observation(Cycles::ZERO, &"0".repeat(64));

    assert_subprocess_aborts(
        "pi::tests::__unbacked_epi_handle_abort_subprocess_entry",
        "osEPiReadIo_recomp",
    );
}

#[test]
fn epi_handle_outside_physical_rdram_is_a_loud_typed_trap() {
    let mut rdram = vec![0u8; 0x100];
    fn64_runtime::arm_unsupported_events(None).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        resolve_epi_device_address(
            rdram.as_mut_ptr(),
            0xffff_ffff_807f_fff0,
            0,
            "out-of-range EPI test",
        )
    }));
    assert!(result.is_err());
    let events = fn64_runtime::copy_unsupported_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].operation, "abi.pi.epi-handle");
    assert!(events[0].context.contains("outside physical RDRAM"));
    fn64_runtime::complete_unsupported_observation(Cycles::ZERO, &"0".repeat(64));
}

#[test]
fn epi_handle_rejects_a_raw_physical_base_instead_of_guessing_its_address_form() {
    let mut rdram = vec![0u8; 0x200];
    unsafe {
        write_epi_handle(
            rdram.as_mut_ptr(),
            0x8000_0100,
            DEVICE_TYPE_SRAM,
            fn64_runtime::PiDomain::Domain2,
            fn64_runtime::PiDomainTiming::default(),
            0xa800_0000,
        )
    };
    rdram[0x10c..0x110].copy_from_slice(&0x0800_0000u32.to_ne_bytes());

    fn64_runtime::arm_unsupported_events(None).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        resolve_epi_device_address(rdram.as_mut_ptr(), 0x8000_0100, 0, "physical-base test")
    }));
    assert!(result.is_err());
    let events = fn64_runtime::copy_unsupported_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].operation, "abi.pi.epi-handle");
    assert!(events[0].context.contains("uncached KSEG1"));
    fn64_runtime::complete_unsupported_observation(Cycles::ZERO, &"0".repeat(64));
}

#[test]
#[ignore]
fn __unbacked_epi_handle_abort_subprocess_entry() {
    if crate::diag_env::diag_env_present("FN64_ABI_RUN_ABORT_CHECK") {
        load_rom(vec![0; 0x100]);
        let mut rdram = vec![0u8; 0x400];
        unsafe {
            write_epi_handle(
                rdram.as_mut_ptr(),
                0x8000_0100,
                2,
                fn64_runtime::PiDomain::Domain2,
                fn64_runtime::PiDomainTiming::default(),
                0xa500_0000,
            )
        };
        fn64_runtime::arm_unsupported_events(None).unwrap();
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x8000_0100;
        ctx.r5 = 0;
        ctx.r6 = 0x8000_0200;
        unsafe { osEPiReadIo_recomp(rdram.as_mut_ptr(), &mut ctx) };
    }
}

#[test]
fn os_epi_start_dma_without_a_loaded_rom_is_a_loud_named_trap() {
    assert_subprocess_aborts(
        "pi::tests::__os_epi_start_dma_no_rom_abort_subprocess_entry",
        "osEPiStartDma_recomp",
    );
}

#[test]
#[ignore]
fn __os_epi_start_dma_no_rom_abort_subprocess_entry() {
    if crate::diag_env::diag_env_present("FN64_ABI_RUN_ABORT_CHECK") {
        // mb points at an all-zero rdram region -> ret_queue==0 (no
        // completion post attempted), dev_addr==0, len==0 -- the load-
        // bearing assertion here is that with_pi_dma panics because no
        // ROM was ever installed in this fresh subprocess, not that the
        // (deliberately trivial) transfer parameters are realistic.
        //
        // `mb` must be a real KSEG0 vram address with a buffer behind it:
        // a bare `r5 = 0` is NOT "rdram offset 0". `RdramAddr::from_gpr(0)`
        // computes `0 - 0xFFFFFFFF_80000000` = 0x80000000, so this shim's
        // `mb`-relative read of `retQueue` (+0x4) dereferenced ~2 GiB past
        // a 64-byte Vec and killed the child with SIGBUS *before* reaching
        // the `no ROM installed` panic -- the test still "passed" on
        // `!status.success()` while proving nothing about the trap.
        const MB_VRAM: u64 = 0xFFFF_FFFF_8000_0000;
        let mut ctx = ctx_zeroed();
        let mut rdram = rdram_for_vram(MB_VRAM + 0x40);
        unsafe {
            write_epi_handle(
                rdram.as_mut_ptr(),
                0x8000_0020,
                DEVICE_TYPE_CART,
                fn64_runtime::PiDomain::Domain1,
                fn64_runtime::PiDomainTiming::default(),
                0xb000_0000,
            )
        };
        ctx.r4 = 0x8000_0020;
        ctx.r5 = MB_VRAM;
        ctx.r6 = 0; // direction = ToRdram
        unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut ctx as *mut _) };
    }
}

#[test]
fn hardware_probe_windows_return_expected_values_and_unmapped_regions_still_reject() {
    let mut rom = vec![0u8; 0x1000];
    rom[0..4].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    load_rom(rom);
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::SramBanked,
    )));

    // 1. Unpopulated RDRAM (0x0080_0000..0x03F0_0000) in KSEG0 and KSEG1:
    // reads return 0, writes are discarded (osGetMemSize hardware probe).
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a080_0000), Some(0));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_8080_0000), Some(0));
    assert!(write_raw_mmio_word(0xffff_ffff_a080_0000, 0xdead_beef));
    assert!(write_raw_mmio_word(0xffff_ffff_8080_0000, 0xdead_beef));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a080_0000), Some(0));

    // 2. PI Domain 1 Address 3 (IS-Viewer / devkit debug window 0x1FF0_0000):
    // reads return AD16 open-bus ((phys & 0xFFFF) repeated across both halfwords),
    // writes are discarded.
    assert_eq!(read_raw_mmio_word(0xffff_ffff_bff0_0000), Some(0x0000_0000));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_bff0_1234), Some(0x1234_1234));
    assert!(write_raw_mmio_word(0xffff_ffff_bff0_0000, 0x4953_3634));

    // 3. PI Domain 1 Address 2 (Cart ROM): in-range returns ROM bytes,
    // completely beyond-ROM programmed reads return AD16 open-bus (e.g.
    // 0x10FF_B000 -> 0xB000_B000). A posted write leaves the ROM intact.
    assert_eq!(read_raw_mmio_word(0xffff_ffff_b000_0000), Some(0x1234_5678));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_b0ff_b000), Some(0xb000_b000));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_b1ff_fff0), Some(0xfff0_fff0));
    assert!(write_raw_mmio_word(0xffff_ffff_b0ff_b000, 0x1122_3344));

    assert_eq!(read_raw_mmio_word(0xffff_ffff_b000_0000), Some(0x1122_3344));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_b000_0000), Some(0x1234_5678));

    // osPiReadIo completely past end of ROM returns AD16 open-bus.
    let mut rdram = rdram_with_os_rom_base(0x1000);
    let mut ctx = ctx_zeroed();
    ctx.r4 = 0x00ff_b000;
    ctx.r5 = 0x8000_0200;
    unsafe { osPiReadIo_recomp(rdram.as_mut_ptr(), &mut ctx) };
    assert_eq!(ctx.r2, 0);
    let read_word = u32::from_ne_bytes(rdram[0x200..0x204].try_into().unwrap());
    assert_eq!(read_word, 0xb000_b000);

    // 4. PI Domain 2 Address 2 (SRAM direct CPU read at 0xA800_0000):
    // Fresh SRAM initializes to 0xFF (0xFFFF_FFFF) and records save evidence.
    let sram_reads_before = crate::copy_save_operations()
        .into_iter()
        .filter(|op| op.device == fn64_runtime::SaveType::SramBanked)
        .count();
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000), Some(0xffff_ffff));
    let sram_reads_after = crate::copy_save_operations()
        .into_iter()
        .filter(|op| op.device == fn64_runtime::SaveType::SramBanked)
        .count();
    assert_eq!(sram_reads_after, sram_reads_before + 1);

    // 5. Negative control: unmodeled RDRAM/RCP gap (0x0490_0000) stays None / false.
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a490_0000), None);
    assert!(!write_raw_mmio_word(0xffff_ffff_a490_0000, 0x1234));
}

#[test]
fn rdram_chip_registers_decode_selected_and_broadcast_windows_and_keep_readonly_fields() {
    load_rom(vec![0u8; 0x1000]);

    assert!(write_raw_mmio_word(0xffff_ffff_a430_0000, 0x2000));
    // Chip 0 (KSEG0 & KSEG1): DeviceType and DeviceManufacturer are read-only.
    assert_eq!(read_raw_mmio_word(0xffff_ffff_83f0_0000), Some(0xb419_0010));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a3f0_0000), Some(0xb419_0010));
    assert!(write_raw_mmio_word(0xffff_ffff_83f0_0000, 0xdead_beef));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_83f0_0000), Some(0xb419_0010));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a3f0_0024), Some(0x0000_0500));
    assert!(write_raw_mmio_word(0xffff_ffff_a3f0_0024, 0x1234_5678));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a3f0_0024), Some(0x0000_0500));

    // Delay masks writable bits and ORs fixed read bits; Mode XORs 0xC0C0_C0C0 on read.
    assert!(write_raw_mmio_word(0xffff_ffff_a3f0_0008, 0xffff_ffff));
    assert_eq!(
        read_raw_mmio_word(0xffff_ffff_a3f0_0008),
        Some(0x3838_1838 | 0x0303_0203)
    );
    assert!(write_raw_mmio_word(0xffff_ffff_a3f0_000c, 0x0e00_0000));
    assert_eq!(
        read_raw_mmio_word(0xffff_ffff_a3f0_000c),
        Some(0x0e00_0000 ^ 0xc0c0_c0c0)
    );

    // Broadcast write (0x03F8_0000) updates all 4 chips; broadcast reads return 0.
    let snapshot_before = crate::host_evidence_snapshot();
    assert!(write_raw_mmio_word(0xffff_ffff_a3f8_0010, 0x0001_2345));
    assert_ne!(
        crate::host_evidence_snapshot().rdram_regs,
        snapshot_before.rdram_regs,
        "RDRAM chip register writes must be reflected in host evidence snapshots"
    );
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a3f8_0010), Some(0));
    for chip in 0u32..4 {
        let chip_addr = 0xffff_ffff_a3f0_0010u64 | (u64::from(chip * 2) << 10);
        assert_eq!(read_raw_mmio_word(chip_addr), Some(0x0001_2345));
    }
    // Unpopulated chip select (>= 8) reads 0 and discards writes.
    assert!(write_raw_mmio_word(0xffff_ffff_a3f0_2010, 0x9999_9999));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a3f0_2010), Some(0));
}

#[test]
fn pi_dom2_addr2_direct_cpu_writes_route_to_sram_or_discard_when_unpopulated() {
    load_rom(vec![0u8; 0x1000]);
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::SramBanked,
    )));
    let writes_before = crate::copy_save_operations()
        .into_iter()
        .filter(|op| {
            op.device == fn64_runtime::SaveType::SramBanked
                && op.operation == fn64_runtime::SaveOperationKind::Write
        })
        .count();
    assert!(write_raw_mmio_word(0xffff_ffff_a800_0010, 0x1357_9bdf));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0010), Some(0x1357_9bdf));
    let writes_after = crate::copy_save_operations()
        .into_iter()
        .filter(|op| {
            op.device == fn64_runtime::SaveType::SramBanked
                && op.operation == fn64_runtime::SaveOperationKind::Write
        })
        .count();
    assert_eq!(writes_after, writes_before + 1);

    // Without SRAM/FlashRAM installed, direct writes discard cleanly and reads return open-bus.
    load_rom(vec![0u8; 0x1000]);
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xe100_0000));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0004), Some(0x0004_0004));
}

#[test]
fn pi_dom2_addr2_dma_and_epi_io_return_open_bus_and_discard_when_unpopulated_or_eeprom() {
    for with_eeprom in [false, true] {
        with_executor(|exec| *exec = fn64_runtime::Executor::new());
        with_host(|host| *host = HostState::default());
        load_rom(vec![0xAA; 0x1000]);
        if with_eeprom {
            use fn64_runtime::SaveStorage;
            let mut eep = fn64_runtime::InMemorySaveStorage::for_device(
                fn64_runtime::SaveType::Eeprom4k,
            );
            eep.write_from(0, &[0x55; 16]);
            crate::set_cartridge_save(crate::CartridgeSaveType::Eeprom4k, Box::new(eep));
        }

        let mut rdram = vec![0u8; 0x2000];
        let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
        let handle = RdramAddr::from_gpr(0x8000_0100);
        unsafe {
            storage.write_u32(handle, 0);
            storage.write_u8(handle.checked_add(4).unwrap(), 3); // SRAM type
            storage.write_u8(handle.checked_add(5).unwrap(), 5);
            storage.write_u8(handle.checked_add(6).unwrap(), 0x0d);
            storage.write_u8(handle.checked_add(7).unwrap(), 2);
            storage.write_u8(handle.checked_add(8).unwrap(), 0x0c);
            storage.write_u8(handle.checked_add(9).unwrap(), 1);
            storage.write_u16(handle.checked_add(10).unwrap(), 0);
            storage.write_u32(handle.checked_add(12).unwrap(), 0xa800_0000);
        }

        // osEPiWriteIo + osEPiReadIo on Domain-2 Address-2 discard writes and return open-bus.
        let mut wio = ctx_zeroed();
        wio.r4 = handle.to_kseg0() as i32 as u64;
        wio.r5 = 0x10;
        wio.r6 = 0x1234_5678;
        unsafe { osEPiWriteIo_recomp(rdram.as_mut_ptr(), &mut wio) };
        assert_eq!(wio.r2, 0);

        let mut rio = ctx_zeroed();
        rio.r4 = handle.to_kseg0() as i32 as u64;
        rio.r5 = 0x10;
        rio.r6 = 0x8000_0300u32 as i32 as u64;
        unsafe { osEPiReadIo_recomp(rdram.as_mut_ptr(), &mut rio) };
        assert_eq!(rio.r2, 0);
        assert_eq!(
            unsafe { storage.read_u32(RdramAddr::from_offset(0x300)) },
            0x0010_0010
        );

        // Raw PI DMA read and write against Domain-2 Address-2 (0x0800_0020)
        // must never panic and must deliver AD16 open-bus halfwords.
        with_host(|host| {
            let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
            let mut dom2 = crate::save::FlashDom2DmaHandler::new(&mut host.flash);
            host.device_fabric
                .pi_dma_mut()
                .try_start_dma_with_dom2_handler(
                    Cycles::new(100),
                    &mut view,
                    fn64_runtime::DmaDirection::FromRdram,
                    RdramAddr::from_offset(0x400),
                    fn64_runtime::PiDeviceAddress::SramOffset(0x20),
                    0x400, // exceeds 512-byte EEPROM capacity!
                    &mut dom2,
                )
                .expect("unpopulated/EEPROM Domain-2 write DMA must discard cleanly");
            host.device_fabric
                .pi_dma_mut()
                .try_start_dma_with_dom2_handler(
                    Cycles::new(200),
                    &mut view,
                    fn64_runtime::DmaDirection::ToRdram,
                    RdramAddr::from_offset(0x400),
                    fn64_runtime::PiDeviceAddress::SramOffset(0x20),
                    8,
                    &mut dom2,
                )
                .expect("unpopulated/EEPROM Domain-2 read DMA must return open-bus");
        });
        assert_eq!(
            unsafe { storage.read_u32(RdramAddr::from_offset(0x400)) },
            0x0020_0022
        );
        assert_eq!(
            unsafe { storage.read_u32(RdramAddr::from_offset(0x404)) },
            0x0024_0026
        );
        if with_eeprom {
            // Confirm EEPROM backing store was completely untouched.
            let mut eep_bytes = [0u8; 8];
            with_host(|host| {
                host.device_fabric
                    .pi_dma_mut()
                    .save_read_into(0, &mut eep_bytes);
            });
            assert_eq!(eep_bytes, [0x55; 8]);
        }
    }
}

#[test]
fn flashram_hardware_mmio_epi_and_dma_round_trip_silicon_id_status_program_erase_and_read_array() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom(vec![0u8; 0x1000]);
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::FlashRam,
    )));

    // Build a guest-native Flash OSPiHandle (type = DEVICE_TYPE_FLASH = 8,
    // domain = 1, baseAddress = 0xA800_0000) without calling osFlashInit_recomp.
    let mut rdram = vec![0u8; 0x2000];
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
    let handle = RdramAddr::from_gpr(0x8000_0100);
    unsafe {
        storage.write_u32(handle, 0);
        storage.write_u8(handle.checked_add(4).unwrap(), crate::pi::DEVICE_TYPE_FLASH);
        storage.write_u8(handle.checked_add(5).unwrap(), 5);
        storage.write_u8(handle.checked_add(6).unwrap(), 0x0f);
        storage.write_u8(handle.checked_add(7).unwrap(), 2);
        storage.write_u8(handle.checked_add(8).unwrap(), 0x0c);
        storage.write_u8(handle.checked_add(9).unwrap(), 1);
        storage.write_u16(handle.checked_add(10).unwrap(), 0);
        storage.write_u32(handle.checked_add(12).unwrap(), 0xa800_0000);
    }

    // 1. Silicon ID mode via direct CPU write to 0xA801_0000 + direct reads + 8-byte PI DMA.
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xe100_0000));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000), Some(0x1111_8001));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0004), Some(0x00c2_001e));
    let mut id_dma_ctx = ctx_zeroed();
    let mb_addr = 0x8000_0200u32;
    let id_buf = 0x8000_0300u32;
    unsafe {
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x04, 0);
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x08, id_buf);
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x0c, 0);
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x10, 8);
    }
    id_dma_ctx.r4 = 0x8000_0100;
    id_dma_ctx.r5 = mb_addr as u64;
    id_dma_ctx.r6 = 0; // OS_READ
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut id_dma_ctx) };
    assert_eq!(id_dma_ctx.r2, 0);
    complete_pi_dma();
    assert_eq!(
        u32::from_ne_bytes(rdram[0x300..0x304].try_into().unwrap()),
        0x1111_8001
    );
    assert_eq!(
        u32::from_ne_bytes(rdram[0x304..0x308].try_into().unwrap()),
        0x00c2_001e
    );

    // 2. Stage 128-byte page via osEPiWriteIo(0xB400_0000) + OS_WRITE DMA, then ProgramPage(3).
    let mut write_io = ctx_zeroed();
    write_io.r4 = 0x8000_0100;
    write_io.r5 = 0x0001_0000;
    write_io.r6 = 0xb400_0000;
    unsafe { osEPiWriteIo_recomp(rdram.as_mut_ptr(), &mut write_io) };
    assert_eq!(write_io.r2, 0);

    let page_src = 0x8000_0400u32;
    let expected_page: [u8; 128] = std::array::from_fn(|i| (i as u8).wrapping_mul(3).wrapping_add(5));
    for (i, &byte) in expected_page.iter().enumerate() {
        rdram[(0x400 + i) ^ 3] = byte;
    }
    unsafe {
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x08, page_src);
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x0c, 0);
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x10, 128);
    }
    let mut stage_dma = ctx_zeroed();
    stage_dma.r4 = 0x8000_0100;
    stage_dma.r5 = mb_addr as u64;
    stage_dma.r6 = 1; // OS_WRITE
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut stage_dma) };
    assert_eq!(stage_dma.r2, 0);
    complete_pi_dma();

    // Execute ProgramPage(3): status becomes busy (bit 0 set, bit 7 clear).
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xa500_0003));
    let busy_word = read_raw_mmio_word(0xffff_ffff_a800_0000).unwrap();
    assert_eq!(busy_word & 0x81, 0x01);
    assert_eq!((busy_word >> 16) & 0x81, 0x01);

    // Advance virtual time past Macronix program deadline (~3.5 ms) and verify settled ready status.
    crate::advance_virtual_time(crate::sim_time() + 1_000_000);
    let mut status_io = ctx_zeroed();
    status_io.r4 = 0x8000_0100;
    status_io.r5 = 0;
    status_io.r6 = 0x8000_0500;
    unsafe { osEPiReadIo_recomp(rdram.as_mut_ptr(), &mut status_io) };
    assert_eq!(status_io.r2, 0);
    let ready_word = u32::from_ne_bytes(rdram[0x500..0x504].try_into().unwrap());
    assert_eq!(ready_word & 0x85, 0x84, "program settled ready + PROGRAM_OK");

    // 3. Enter ReadArray mode (0xF000_0000) and DMA-read page 3 using Macronix halfword offset (3 * 64).
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xf000_0000));
    let read_dst = 0x8000_0600u32;
    unsafe {
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x08, read_dst);
        write_io_mesg_word(
            rdram.as_mut_ptr(),
            RdramAddr::from_gpr(mb_addr as u64),
            0x0c,
            3 * 64,
        );
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x10, 128);
    }
    let mut read_dma = ctx_zeroed();
    read_dma.r4 = 0x8000_0100;
    read_dma.r5 = mb_addr as u64;
    read_dma.r6 = 0; // OS_READ
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut read_dma) };
    assert_eq!(read_dma.r2, 0);
    complete_pi_dma();
    for (i, &expected) in expected_page.iter().enumerate() {
        assert_eq!(rdram[(0x600 + i) ^ 3], expected, "mismatch at page byte {i}");
    }

    // 4. Sector erase sector 0 (pages 0..128) via 0x4B00_0000 + 0x7800_0000.
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0x4b00_0000));
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0x7800_0000));
    let erase_busy = read_raw_mmio_word(0xffff_ffff_a800_0000).unwrap();
    assert_eq!(erase_busy & 0x82, 0x02);
    crate::advance_virtual_time(crate::sim_time() + 10_000_000);
    let erase_done = read_raw_mmio_word(0xffff_ffff_a800_0000).unwrap();
    assert_eq!(erase_done & 0x8a, 0x88);
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xf000_0000));
    assert_eq!(
        read_raw_mmio_word(0xffff_ffff_a800_0000 + 3 * 64),
        Some(0xffff_ffff)
    );
}

/// A programmed status read answers the status byte in both halfwords at any
/// device offset, unlike a status DMA, which follows the byte address.
#[test]
fn flashram_programmed_status_read_ignores_the_offset() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom(vec![0u8; 0x1000]);
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::FlashRam,
    )));
    let mut rdram = vec![0u8; 0x2000];
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
    let handle = RdramAddr::from_gpr(0x8000_0100);
    unsafe {
        storage.write_u32(handle, 0);
        storage.write_u8(handle.checked_add(4).unwrap(), crate::pi::DEVICE_TYPE_FLASH);
        storage.write_u8(handle.checked_add(9).unwrap(), 1);
        storage.write_u32(handle.checked_add(12).unwrap(), 0xa800_0000);
    }
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xd200_0000));
    for offset in 0..4 {
        let mut read = ctx_zeroed();
        read.r4 = 0x8000_0100;
        read.r5 = offset;
        read.r6 = 0x8000_0300;
        unsafe { osEPiReadIo_recomp(rdram.as_mut_ptr(), &mut read) };
        assert_eq!(read.r2, 0);
        assert_eq!(
            u32::from_ne_bytes(rdram[0x300..0x304].try_into().unwrap()),
            0x008c_008c,
            "offset {offset}"
        );
    }
}

#[test]
fn hw2c_flashram_unknown_cir_preserves_state() {
    load_rom(vec![0u8; 0x1000]);
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::FlashRam,
    )));
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xe100_0000));
    let before = crate::flash_evidence_snapshot();
    for value in [0, 0x9900_0000] {
        assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, value));
        assert_eq!(crate::flash_evidence_snapshot(), before);
    }
}

#[test]
fn flashram_matsushita_silicon_id_byte_indexed_read_busy_ignore_and_sector_chip_erase() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom(vec![0u8; 0x1000]);
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::FlashRam,
    )));
    crate::set_flash_identity(crate::FlashIdentity {
        flash_type: 0x1111_8001,
        flash_maker: 0x0032_00f1,
    });

    let mut rdram = vec![0u8; 0x2000];
    let storage = unsafe { fn64_runtime::RdramPtr::from_storage_ptr(rdram.as_mut_ptr()) };
    let handle = RdramAddr::from_gpr(0x8000_0100);
    unsafe {
        storage.write_u32(handle, 0);
        storage.write_u8(handle.checked_add(4).unwrap(), crate::pi::DEVICE_TYPE_FLASH);
        storage.write_u8(handle.checked_add(5).unwrap(), 5);
        storage.write_u8(handle.checked_add(6).unwrap(), 0x0f);
        storage.write_u8(handle.checked_add(7).unwrap(), 2);
        storage.write_u8(handle.checked_add(8).unwrap(), 0x0c);
        storage.write_u8(handle.checked_add(9).unwrap(), 1);
        storage.write_u16(handle.checked_add(10).unwrap(), 0);
        storage.write_u32(handle.checked_add(12).unwrap(), 0xa800_0000);
    }

    // 1. Matsushita Silicon ID at offsets 0, 4, 8, 12 agrees between MMIO and PI DMA.
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xe100_0000));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000), Some(0x1111_8001));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0004), Some(0x0032_00f1));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0008), Some(0x00f1_00f1));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_000c), Some(0x00f1_00f1));

    let mb_addr = 0x8000_0200u32;
    let id_dst = 0x8000_0300u32;
    unsafe {
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x04, 0);
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x08, id_dst);
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x0c, 0);
        write_io_mesg_word(rdram.as_mut_ptr(), RdramAddr::from_gpr(mb_addr as u64), 0x10, 16);
    }
    let mut id_dma = ctx_zeroed();
    id_dma.r4 = 0x8000_0100;
    id_dma.r5 = mb_addr as u64;
    id_dma.r6 = 0; // OS_READ
    unsafe { osEPiStartDma_recomp(rdram.as_mut_ptr(), &mut id_dma) };
    complete_pi_dma();
    assert_eq!(u32::from_ne_bytes(rdram[0x300..0x304].try_into().unwrap()), 0x1111_8001);
    assert_eq!(u32::from_ne_bytes(rdram[0x304..0x308].try_into().unwrap()), 0x0032_00f1);
    assert_eq!(u32::from_ne_bytes(rdram[0x308..0x30c].try_into().unwrap()), 0x00f1_00f1);
    assert_eq!(u32::from_ne_bytes(rdram[0x30c..0x310].try_into().unwrap()), 0x00f1_00f1);

    // 2. LoadBytePage readback + Matsushita AND semantics + ProgramPage(3) & ProgramPage(384).
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xb400_0000));
    assert!(write_raw_mmio_word(0xffff_ffff_a800_0000, 0xaa55_f00f));
    assert!(write_raw_mmio_word(0xffff_ffff_a800_0000, 0xff00_0f0f));
    // Matsushita ANDs page-buffer writes: (0xAA55_F00F & 0xFF00_0F0F) == 0xAA00_000F.
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000), Some(0xaa00_000f));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0002), Some(0x000f_ffff));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_007e), Some(0xffff_aa00));
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xa500_0003));
    // Busy-ignore: issuing SiliconId while programming must be ignored (mode stays Status).
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xe100_0000));
    assert_eq!(crate::flash_evidence_snapshot().mode, crate::FlashMode::Status);
    crate::advance_virtual_time(crate::sim_time() + 100_000);
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000).unwrap() & 0x84, 0x84);
    // Matsushita status write clears ok bits.
    assert!(write_raw_mmio_word(0xffff_ffff_a800_0000, 0x1234_5678));
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000).unwrap() & 0x0c, 0x00);

    // Program page 384 (sector 3, offset 384 * 128 = 0xC000).
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xb400_0000));
    assert!(write_raw_mmio_word(0xffff_ffff_a800_0000, 0x1234_5678));
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xa500_0180));
    crate::advance_virtual_time(crate::sim_time() + 100_000);

    // Byte-indexed ReadArray: page 3 is at 3 * 128, page 384 is at 384 * 128.
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xf000_0000));
    assert_eq!(
        read_raw_mmio_word(0xffff_ffff_a800_0000 + 3 * 128),
        Some(0xaa00_000f)
    );
    assert_eq!(
        read_raw_mmio_word(0xffff_ffff_a800_0000 + 384 * 128),
        Some(0x1234_5678)
    );

    // 3. SectorEraseSetup(sector 3 = 0x4B00_0180) erases page 384 while leaving page 3 intact.
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0x4b00_0180));
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0x7800_0000));
    crate::advance_virtual_time(crate::sim_time() + 30_000_000);
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xf000_0000));
    assert_eq!(
        read_raw_mmio_word(0xffff_ffff_a800_0000 + 3 * 128),
        Some(0xaa00_000f)
    );
    assert_eq!(
        read_raw_mmio_word(0xffff_ffff_a800_0000 + 384 * 128),
        Some(0xffff_ffff)
    );

    // 4. ChipEraseSetup (0x3C) + ExecuteErase (0x78) erases page 3 as well.
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0x3c00_0000));
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0x7800_0000));
    crate::advance_virtual_time(crate::sim_time() + 35_000_000);
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xf000_0000));
    assert_eq!(
        read_raw_mmio_word(0xffff_ffff_a800_0000 + 3 * 128),
        Some(0xffff_ffff)
    );
}

#[test]
fn flashram_deferred_pi_dma_uses_pi_event_commit_time_not_advance_window_end() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom(vec![0u8; 0x1000]);
    set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::FlashRam,
    )));
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x2000);
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };

    // Stage page 0 with 0x1122_3344 and start a raw PI MMIO ReadArray DMA from page 0.
    // Then arm a pending Flash program whose ready_at lies strictly BETWEEN the PI
    // event deadline and our advance window target.
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xf000_0000));
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x0000_0400)); // PI_DRAM_ADDR
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x0800_0000)); // PI_CART_ADDR (Flash page 0)
    assert!(write_raw_mmio_word(0xffff_ffff_a460_000c, 7)); // PI_WR_LEN: 8 bytes ToRdram

    let pi_deadline = with_host(|host| {
        host.device_fabric
            .next_deadline()
            .expect("pending raw PI DMA deadline")
            .get()
    });
    let flash_ready_at = pi_deadline + 100;
    let window_end = pi_deadline + 500;

    // Schedule a pending page-0 program maturing at `flash_ready_at` while keeping
    // mode = ReadArray so the deferred PI DMA executes ReadArray at `pi_deadline`.
    with_host(|host| {
        let mut page = [0xFFu8; 128];
        page[0..4].copy_from_slice(&0x1122_3344u32.to_be_bytes());
        host.flash.test_install_pending_program_at(0, page, Cycles::new(flash_ready_at));
    });

    crate::advance_virtual_time(window_end);

    // At `pi_deadline < flash_ready_at`, the program had NOT matured yet, so the DMA
    // must have read erased 0xFFFF_FFFF bytes and stamped the Read op at `pi_deadline`.
    assert_eq!(
        u32::from_ne_bytes(rdram[0x400..0x404].try_into().unwrap()),
        0xffff_ffff,
        "deferred Flash DMA must not prematurely settle a program maturing after pi_deadline"
    );
    let read_ops: Vec<_> = crate::copy_save_operations()
        .into_iter()
        .filter(|op| {
            op.device == fn64_runtime::SaveType::FlashRam
                && op.operation == fn64_runtime::SaveOperationKind::Read
        })
        .collect();
    assert_eq!(read_ops.len(), 1);
    assert_eq!(
        read_ops[0].at.get(),
        pi_deadline,
        "deferred Flash DMA save op must be stamped at PI event commit time, not advance window end"
    );

    // After settling at `window_end >= flash_ready_at`, page 0 holds the programmed word.
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000), Some(0x1122_3344));
}

#[test]
fn os_pi_read_io_rejects_out_of_window_misaligned_and_partial_eof_offsets() {
    // 1. Aligned out-of-window offset (0x0FC0_0000, first byte past 252 MiB
    // PI_DOM1_ADDR2) aborts loudly.
    assert_subprocess_aborts_with(
        "pi::tests::__os_pi_read_io_oob_window_abort_subprocess_entry",
        "osPiReadIo_recomp",
        "selects PI physical 0x1fc00000, which has no attached device",
    );
    // 2. Misaligned offset (0x00FF_B002) aborts loudly.
    assert_subprocess_aborts_with(
        "pi::tests::__os_pi_read_io_misaligned_abort_subprocess_entry",
        "osPiReadIo_recomp",
        "must be 4-byte aligned",
    );
    // 3. Partial EOF straddle via programmed I/O (osPiReadIo_recomp) aborts loudly.
    assert_subprocess_aborts(
        "pi::tests::__os_pi_read_io_partial_eof_abort_subprocess_entry",
        "osPiReadIo_recomp",
    );
    // 4. Partial EOF straddle via raw MMIO (offset = len - 2 on a 6-byte ROM) traps loudly.
    load_rom(vec![0xaa; 6]);
    let partial = std::panic::catch_unwind(|| read_raw_mmio_word(0xffff_ffff_b000_0004));
    assert!(
        partial.is_err(),
        "partial EOF cart read straddling ROM end must trap loudly"
    );
}

#[test]
#[ignore]
fn __os_pi_read_io_oob_window_abort_subprocess_entry() {
    if crate::diag_env::diag_env_present("FN64_ABI_RUN_ABORT_CHECK") {
        load_rom(vec![0u8; 0x1000]);
        let mut rdram = rdram_with_os_rom_base(0x1000);
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x0fc0_0000;
        ctx.r5 = 0x8000_0200;
        unsafe { osPiReadIo_recomp(rdram.as_mut_ptr(), &mut ctx) };
    }
}

#[test]
#[ignore]
fn __os_pi_read_io_misaligned_abort_subprocess_entry() {
    if crate::diag_env::diag_env_present("FN64_ABI_RUN_ABORT_CHECK") {
        load_rom(vec![0u8; 0x1000]);
        let mut rdram = rdram_with_os_rom_base(0x1000);
        let mut ctx = ctx_zeroed();
        ctx.r4 = 0x00ff_b002;
        ctx.r5 = 0x8000_0200;
        unsafe { osPiReadIo_recomp(rdram.as_mut_ptr(), &mut ctx) };
    }
}

#[test]
#[ignore]
fn __os_pi_read_io_partial_eof_abort_subprocess_entry() {
    if crate::diag_env::diag_env_present("FN64_ABI_RUN_ABORT_CHECK") {
        load_rom(vec![0xaa; 6]);
        let mut rdram = rdram_with_os_rom_base(0x1000);
        let mut ctx = ctx_zeroed();
        ctx.r4 = 4;
        ctx.r5 = 0x8000_0200;
        unsafe { osPiReadIo_recomp(rdram.as_mut_ptr(), &mut ctx) };
    }
}

static ABSENT_N64DD_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn absent_n64dd_asic_dom2_addr1_traps_loudly_when_disabled() {
    let _guard = ABSENT_N64DD_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prev = crate::diag_env::diag_env("FN64_ABSENT_N64DD");
    std::env::set_var("FN64_ABSENT_N64DD", "0");
    let result = std::panic::catch_unwind(|| read_raw_mmio_word(0xffff_ffff_a500_0508));
    match prev {
        Some(value) => std::env::set_var("FN64_ABSENT_N64DD", value),
        None => std::env::remove_var("FN64_ABSENT_N64DD"),
    }
    let payload = result.expect_err("PI_DOM2_ADDR1 read must trap when FN64_ABSENT_N64DD=0");
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        message.contains("PI domain-2 address 1"),
        "unexpected panic message: {message}"
    );
}

#[test]
fn absent_n64dd_asic_dom2_addr1_returns_nonzero_open_bus_by_default_and_when_enabled() {
    let _guard = ABSENT_N64DD_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prev = crate::diag_env::diag_env("FN64_ABSENT_N64DD");
    let result = std::panic::catch_unwind(|| {
        with_host(|host| host.leo_disk = None);
        load_rom(vec![0u8; 0x1000]);
        assert_eq!(crate::absent_n64dd_access_count(), 0);
        for (idx, setting) in [None, Some("1")].into_iter().enumerate() {
            match setting {
                Some(value) => std::env::set_var("FN64_ABSENT_N64DD", value),
                None => std::env::remove_var("FN64_ABSENT_N64DD"),
            }
            let status = read_raw_mmio_word(0xffff_ffff_a500_0508);
            assert_eq!(status, Some(0x0508_0508));
            assert_ne!(status.unwrap() & 0x00ff_0000, 0);
            assert!(write_raw_mmio_word(0xffff_ffff_a500_0508, 0));
            // Existing PI_DOM1_ADDR1 contract remains 0.
            assert_eq!(read_raw_mmio_word(0xffff_ffff_a600_0000), Some(0));
            assert_eq!(crate::absent_n64dd_access_count(), (idx as u64 + 1) * 3);
        }
    });
    match prev {
        Some(value) => std::env::set_var("FN64_ABSENT_N64DD", value),
        None => std::env::remove_var("FN64_ABSENT_N64DD"),
    }
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

#[test]
fn absent_n64dd_default_does_not_mask_configured_leo_disk() {
    let _guard = ABSENT_N64DD_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prev = crate::diag_env::diag_env("FN64_ABSENT_N64DD");
    std::env::remove_var("FN64_ABSENT_N64DD");
    let prev_leo = with_host(|host| host.leo_disk);
    configure_leo_disk(LeoDiskConfig {
        handle_vram: 0x8000_0700,
        latency: 0x12,
        page_size: 0x0d,
        release: 0x02,
        pulse_width: 0x34,
    });
    let read_res = std::panic::catch_unwind(|| read_raw_mmio_word(0xffff_ffff_a500_0508));
    let write_handled = write_raw_mmio_word(0xffff_ffff_a500_0508, 0);
    with_host(|host| host.leo_disk = prev_leo);
    match prev {
        Some(value) => std::env::set_var("FN64_ABSENT_N64DD", value),
        None => std::env::remove_var("FN64_ABSENT_N64DD"),
    }
    let payload = read_res
        .expect_err("configured 64DD must trap on unset FN64_ABSENT_N64DD instead of reading absent");
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("");
    assert!(
        message.contains("PI domain-2 address 1"),
        "unexpected panic message: {message}"
    );
    assert!(
        !write_handled,
        "configured 64DD must not silently discard PI_DOM2_ADDR1 writes"
    );
}

#[test]
fn absent_n64dd_rejects_invalid_env_values() {
    let _guard = ABSENT_N64DD_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prev = crate::diag_env::diag_env("FN64_ABSENT_N64DD");
    for bad in ["false", "off", ""] {
        std::env::set_var("FN64_ABSENT_N64DD", bad);
        let res = std::panic::catch_unwind(|| read_raw_mmio_word(0xffff_ffff_a500_0508));
        let payload = res.expect_err("invalid FN64_ABSENT_N64DD value must trap loudly");
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("");
        assert!(
            message.contains("FN64_ABSENT_N64DD must be \"0\" or \"1\""),
            "unexpected panic message for {bad:?}: {message}"
        );
    }
    match prev {
        Some(value) => std::env::set_var("FN64_ABSENT_N64DD", value),
        None => std::env::remove_var("FN64_ABSENT_N64DD"),
    }
}

#[test]
fn os_epi_io_handles_absent_dom1_addr3_is_viewer_open_bus_and_discard() {
    load_rom(vec![0u8; 0x1000]);
    let mut rdram = vec![0u8; 0x2000];
    let handle_vram = 0x8000_0400u32;
    unsafe {
        write_epi_handle(
            rdram.as_mut_ptr(),
            handle_vram,
            DEVICE_TYPE_CART,
            fn64_runtime::PiDomain::Domain1,
            PiDomainTiming {
                latency: 0x40,
                page_size: 0x07,
                release: 0x02,
                pulse_width: 0x12,
            },
            0xbff0_0000,
        );
    }

    let mut read_ctx = ctx_zeroed();
    read_ctx.r4 = u64::from(handle_vram);
    read_ctx.r5 = 0x0508;
    read_ctx.r6 = 0x8000_0800;
    unsafe { osEPiReadIo_recomp(rdram.as_mut_ptr(), &mut read_ctx) };
    assert_eq!(read_ctx.r2, 0);
    let view = fn64_runtime::RdramView::from_storage(&rdram);
    assert_eq!(
        view.read_u32(RdramAddr::from_offset(0x0800)),
        0x0508_0508,
        "PI_DOM1_ADDR3 osEPiReadIo must return AD16 open-bus"
    );

    let mut write_ctx = ctx_zeroed();
    write_ctx.r4 = u64::from(handle_vram);
    write_ctx.r5 = 0x0020;
    write_ctx.r6 = 0x1234_5678;
    unsafe { osEPiWriteIo_recomp(rdram.as_mut_ptr(), &mut write_ctx) };
    assert_eq!(write_ctx.r2, 0, "PI_DOM1_ADDR3 osEPiWriteIo must discard cleanly");

    // EPI DMA resolves PI_DOM1_ADDR3 to the same open-bus device as raw PI DMA.
    let dma_device = unsafe {
        resolve_epi_device_address(
            rdram.as_mut_ptr(),
            u64::from(handle_vram),
            0,
            "osEPiStartDma",
        )
    };
    assert_eq!(
        dma_device,
        fn64_runtime::PiDeviceAddress::Dom1Addr3Offset(0x1ff0_0000 - 0x1fd0_0000)
    );

    // Misaligned dev_addr in PI_DOM1_ADDR3 must trap loudly.
    let misaligned_trap = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut ctx = ctx_zeroed();
        ctx.r4 = u64::from(handle_vram);
        ctx.r5 = 0x050a;
        ctx.r6 = 0x8000_0800;
        unsafe { epi_read_io_impl(rdram.as_mut_ptr(), &mut ctx, true) };
    }));
    assert!(
        misaligned_trap.is_err(),
        "misaligned PI_DOM1_ADDR3 osEPiReadIo must trap loudly"
    );

    // Non-CART device type in PI_DOM1_ADDR3 must trap loudly.
    let bad_type_handle = 0x8000_0500u32;
    unsafe {
        write_epi_handle(
            rdram.as_mut_ptr(),
            bad_type_handle,
            DEVICE_TYPE_SRAM,
            fn64_runtime::PiDomain::Domain1,
            PiDomainTiming {
                latency: 0x40,
                page_size: 0x07,
                release: 0x02,
                pulse_width: 0x12,
            },
            0xbff0_0000,
        );
    }
    let non_cart_trap = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut ctx = ctx_zeroed();
        ctx.r4 = u64::from(bad_type_handle);
        ctx.r5 = 0x0508;
        ctx.r6 = 0x8000_0800;
        unsafe { epi_read_io_impl(rdram.as_mut_ptr(), &mut ctx, true) };
    }));
    assert!(
        non_cart_trap.is_err(),
        "non-CART handle in PI_DOM1_ADDR3 must trap loudly"
    );
}

#[test]
fn configure_kernel_authority_preserves_peripherals_and_rejects_active_state() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    // Pre-boot peripheral configuration (controllers, trace) must survive
    // switching authority before boot.
    crate::set_controller_state(0, 0x8000, 10, -10);
    crate::set_trace_enabled(true);
    let before_peripherals = with_executor(|exec| exec.peripherals_evidence_snapshot());

    crate::configure_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
    assert_eq!(
        executor_control_evidence_snapshot().kernel_authority,
        fn64_runtime::KernelAuthorityEvidenceSnapshot::GuestKernel
    );
    assert_eq!(
        with_executor(|exec| exec.peripherals_evidence_snapshot()),
        before_peripherals,
        "configure_kernel_authority must preserve pre-boot peripheral configuration"
    );

    // Incompatible host event registrations must trap loudly under GuestKernel.
    let event_trap = std::panic::catch_unwind(|| {
        with_executor(|exec| exec.set_event_mesg(6, RdramAddr::from_offset(0x300), 1));
    });
    assert!(
        event_trap.is_err(),
        "osSetEventMesg must trap loudly while GuestKernel owns RCP interrupts"
    );
    let vi_event_trap = std::panic::catch_unwind(|| {
        with_executor(|exec| exec.vi_set_event(RdramAddr::from_offset(0x300), 1, 1));
    });
    assert!(
        vi_event_trap.is_err(),
        "osViSetEvent must trap loudly while GuestKernel owns RCP interrupts"
    );

    crate::configure_kernel_authority(fn64_runtime::KernelAuthority::default());
    assert_eq!(
        executor_control_evidence_snapshot().kernel_authority,
        fn64_runtime::KernelAuthorityEvidenceSnapshot::HostKernel
    );

    // VI retrace registration must block a subsequent authority switch.
    with_executor(|exec| exec.vi_set_event(RdramAddr::from_offset(0x300), 1, 1));
    let after_vi_event = std::panic::catch_unwind(|| {
        crate::configure_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
    });
    assert!(
        after_vi_event.is_err(),
        "configure_kernel_authority must trap loudly after osViSetEvent"
    );

    // Queue creation must also block a subsequent authority switch.
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_executor(|exec| exec.create_mesg_queue(RdramAddr::from_offset(0x300), 1));
    let mid_session = std::panic::catch_unwind(|| {
        crate::configure_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
    });
    assert!(
        mid_session.is_err(),
        "configure_kernel_authority must trap loudly once executor control state is non-fresh"
    );
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
}

#[test]
fn guest_kernel_raw_ai_si_sp_and_dp_raise_mi_without_host_event_delivery() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    crate::configure_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
    with_host(|host| *host = HostState::default());
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    load_rom(vec![0; 0x100]);
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x1000);
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };

    // Raw AI DMA completion under GuestKernel raises MI_INTR_AI without
    // panicking on HostKernel OsEvent delivery.
    set_mi_interrupt_mask(
        fn64_runtime::InterruptSource::Ai.bit()
            | fn64_runtime::InterruptSource::Si.bit()
            | fn64_runtime::InterruptSource::Sp.bit()
            | fn64_runtime::InterruptSource::Dp.bit(),
    );
    assert!(write_raw_mmio_word(0xA450_0000, 0x0000_0200)); // AI_DRAM_ADDR
    assert!(write_raw_mmio_word(0xA450_0008, 0x0000_0001)); // AI_CONTROL (DMA enable)
    assert!(write_raw_mmio_word(0xA450_0010, 0x0000_0400)); // AI_DACRATE
    assert!(write_raw_mmio_word(0xA450_0014, 0x0000_000f)); // AI_BITRATE
    assert!(write_raw_mmio_word(0xA450_0004, 0x0000_0008)); // AI_LEN (8 bytes)
    advance_virtual_time(sim_time() + 100_000);
    assert_ne!(
        device_snapshot().mi_pending & fn64_runtime::InterruptSource::Ai.bit(),
        0,
        "raw AI DMA completion under GuestKernel must assert MI_INTR_AI"
    );
    assert!(cpu_interrupt_pending());
    assert!(write_raw_mmio_word(0xA450_000C, 1)); // AI_STATUS clear MI_INTR_AI

    // Raw SI DMA completion (ProcessRdram) under GuestKernel raises MI_INTR_SI
    // without panicking on HostKernel OsEvent delivery.
    assert!(write_raw_mmio_word(0xA480_0000, 0x0000_0400)); // SI_DRAM_ADDR
    assert!(write_raw_mmio_word(0xA480_0004, 0x1FC0_07C0)); // SI_PIF_ADDR_RD64B
    advance_virtual_time(sim_time() + 100_000);
    assert_ne!(
        device_snapshot().mi_pending & fn64_runtime::InterruptSource::Si.bit(),
        0,
        "raw SI DMA completion under GuestKernel must assert MI_INTR_SI"
    );
    assert!(cpu_interrupt_pending());
    assert!(write_raw_mmio_word(0xA480_0018, 1)); // SI_STATUS clear MI_INTR_SI

    // Guest SP and DP task completions under GuestKernel raise MI_INTR_SP and
    // MI_INTR_DP without injecting HostKernel OsEvent messages.
    with_host(|host| {
        host.device_fabric
            .start_rcp_task(fn64_runtime::RcpTaskCompletionPlan::SpThenDpFullSync)
            .expect("start SP+DP task");
    });
    advance_virtual_time(sim_time() + 100_000);
    let pending = device_snapshot().mi_pending;
    assert_ne!(
        pending & fn64_runtime::InterruptSource::Sp.bit(),
        0,
        "SP task completion under GuestKernel must assert MI_INTR_SP"
    );
    assert_ne!(
        pending & fn64_runtime::InterruptSource::Dp.bit(),
        0,
        "DP task completion under GuestKernel must assert MI_INTR_DP"
    );
    assert!(cpu_interrupt_pending());

    with_executor(|exec| *exec = fn64_runtime::Executor::new());
}

const OS_EVENT_PI: u32 = 8;

/// Fresh HostKernel executor with OS_EVENT_PI registered on `event_queue`,
/// a 0x1000-byte ROM whose first word is `0x1122_3344`, and process RDRAM.
fn host_kernel_with_pi_event(event_queue: RdramAddr, rdram: &mut [u8]) {
    with_executor(|exec| {
        *exec = fn64_runtime::Executor::new();
        // Two slots, so a duplicate post would be visible instead of dropped.
        exec.create_mesg_queue(event_queue, 2);
        exec.set_event_mesg(OS_EVENT_PI, event_queue, 0xBEEF);
    });
    with_host(|host| *host = HostState::default());
    let mut rom = vec![0u8; 0x1000];
    rom[..4].copy_from_slice(&0x1122_3344u32.to_be_bytes());
    load_rom(rom);
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
}

/// libultra's PI manager starts each transfer with raw PI register writes and
/// then waits on OS_EVENT_PI. Under HostKernel the host owns that event, so a
/// raw completion must post it exactly as raw SI/AI/SP/DP completions do;
/// before this, the manager blocked forever with MI_INTR_PI latched.
#[test]
fn raw_pi_completion_posts_os_event_pi_under_host_kernel() {
    let event_queue = RdramAddr::from_offset(0x300);
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x2000);
    host_kernel_with_pi_event(event_queue, &mut rdram);

    assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x0000_0400)); // PI_DRAM_ADDR
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x1000_0000)); // PI_CART_ADDR: ROM 0
    assert!(write_raw_mmio_word(0xffff_ffff_a460_000c, 7)); // PI_WR_LEN: 8 bytes ToRdram
    assert_eq!(
        with_executor(|exec| exec.queue_valid_count(event_queue)),
        Some(0)
    );

    let deadline = crate::next_device_deadline().expect("raw PI DMA deadline");
    crate::advance_virtual_time(deadline);

    assert_eq!(
        u32::from_ne_bytes(rdram[0x400..0x404].try_into().unwrap()),
        0x1122_3344,
        "raw PI DMA bytes land at the completion deadline"
    );
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(999, event_queue, false)),
        fn64_runtime::RecvMesgOutcome::Delivered(0xBEEF),
        "raw PI completion must post the registered OS_EVENT_PI message"
    );
}

/// A guest whose one-slot reply queue still holds an old reply does not wait for
/// its read, and looks at the first word at once. By then the first block has
/// landed on hardware, so the guest must find it there and not read again
/// (`f6070df42b54`).
#[test]
fn a_guest_that_took_a_stale_reply_finds_the_first_block_of_a_raw_read() {
    let replies = RdramAddr::from_offset(0x300);
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x2000);
    host_kernel_with_pi_event(replies, &mut rdram);
    with_executor(|exec| {
        exec.create_mesg_queue(replies, 1);
        exec.inject_event(fn64_runtime::ExternalEvent::OsEvent(OS_EVENT_PI));
    });
    // The bus timing of a retail header: LAT, PWD, PGS, RLS of Domain 1.
    for (register, value) in [(0x14, 0x40), (0x18, 0x12), (0x1c, 7), (0x20, 3)] {
        assert!(write_raw_mmio_word(0xffff_ffff_a460_0000 + register, value));
    }
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x0000_0400));
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x1000_0000));
    assert!(write_raw_mmio_word(0xffff_ffff_a460_000c, 399));
    let started = sim_time();
    let receive = || with_executor(|exec| exec.recv_mesg(999, replies, false));
    let first_word = |rdram: &[u8]| u32::from_ne_bytes(rdram[0x400..0x404].try_into().unwrap());
    assert_eq!(receive(), fn64_runtime::RecvMesgOutcome::Delivered(0xBEEF), "the stale one");

    crate::advance_virtual_time(started + 2_368);
    assert_eq!(first_word(&rdram), 0);
    crate::advance_virtual_time(started + 4_000);
    assert_eq!(first_word(&rdram), 0x1122_3344);
    assert!(!with_host(|host| host
        .device_fabric
        .interrupt_pending(fn64_runtime::InterruptSource::Pi)));

    crate::advance_virtual_time(started + 7_618);
    assert_eq!(with_executor(|exec| exec.queue_valid_count(replies)), Some(0));
    crate::advance_virtual_time(started + 7_619);
    assert_eq!(receive(), fn64_runtime::RecvMesgOutcome::Delivered(0xBEEF));
    crate::advance_virtual_time(started + 100_000);
    assert_eq!(with_executor(|exec| exec.queue_valid_count(replies)), Some(0));
}

/// A managed osEPiStartDma completion stands in for the whole PI manager: it
/// posts to the request's retQueue and never to OS_EVENT_PI, whose stale
/// message would otherwise complete the guest manager's next raw transfer
/// early.
#[test]
fn managed_pi_completion_posts_only_to_its_return_queue() {
    let event_queue = RdramAddr::from_offset(0x300);
    let ret_queue = RdramAddr::from_offset(0x340);
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x2000);
    host_kernel_with_pi_event(event_queue, &mut rdram);
    with_executor(|exec| exec.create_mesg_queue(ret_queue, 1));

    start_timed_pi_dma(
        rdram.as_mut_ptr(),
        rdram.len(),
        PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0x400),
            device: fn64_runtime::PiDeviceAddress::RomOffset(0),
            len: 8,
        },
        crate::PendingPiCompletionOwner::Managed {
            ret_queue: Some(ret_queue),
            ret_mesg: 0x77,
        },
        "managed PI completion route test",
    )
    .unwrap();
    let deadline = crate::next_device_deadline().expect("managed PI DMA deadline");
    crate::advance_virtual_time(deadline);

    assert_eq!(
        with_executor(|exec| exec.recv_mesg(999, ret_queue, false)),
        fn64_runtime::RecvMesgOutcome::Delivered(0x77)
    );
    assert_eq!(
        with_executor(|exec| exec.queue_valid_count(event_queue)),
        Some(0)
    );
}

/// The `osEPiRawStartDma` shim is a raw start too: its completion posts
/// OS_EVENT_PI, never a managed return message.
#[test]
fn raw_epi_shim_completion_posts_os_event_pi_under_host_kernel() {
    let event_queue = RdramAddr::from_offset(0x300);
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x2000);
    host_kernel_with_pi_event(event_queue, &mut rdram);

    assert!(start_raw_pi_dma(
        rdram.as_mut_ptr(),
        DmaDirection::ToRdram,
        RdramAddr::from_offset(0x400),
        fn64_runtime::PiDeviceAddress::RomOffset(0),
        8,
        "raw EPI shim completion route test",
    ));
    let deadline = crate::next_device_deadline().expect("raw EPI DMA deadline");
    crate::advance_virtual_time(deadline);

    assert_eq!(
        with_executor(|exec| exec.recv_mesg(999, event_queue, false)),
        fn64_runtime::RecvMesgOutcome::Delivered(0xBEEF)
    );
    assert_eq!(
        with_executor(|exec| exec.queue_valid_count(event_queue)),
        Some(0),
        "exactly one OS_EVENT_PI per raw completion"
    );
}

/// A managed request with a null retQueue is fire-and-forget: its completion
/// posts nothing, and in particular not OS_EVENT_PI.
#[test]
fn managed_pi_completion_without_return_queue_posts_nothing() {
    let event_queue = RdramAddr::from_offset(0x300);
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x2000);
    host_kernel_with_pi_event(event_queue, &mut rdram);

    start_timed_pi_dma(
        rdram.as_mut_ptr(),
        rdram.len(),
        PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0x400),
            device: fn64_runtime::PiDeviceAddress::RomOffset(0),
            len: 8,
        },
        crate::PendingPiCompletionOwner::Managed {
            ret_queue: None,
            ret_mesg: 0,
        },
        "managed null-retQueue completion test",
    )
    .unwrap();
    let deadline = crate::next_device_deadline().expect("managed PI DMA deadline");
    crate::advance_virtual_time(deadline);

    assert_eq!(
        with_executor(|exec| exec.queue_valid_count(event_queue)),
        Some(0)
    );
}

/// When a raw transfer completes with a managed transfer queued behind it, the
/// managed transfer is admitted before OS_EVENT_PI wakes the guest PI manager.
/// The manager's next raw start polls PI_STATUS first (libultra waits while
/// DMA/IO busy), so PI_STATUS must report busy until the managed transfer
/// retires rather than letting a PI_WR_LEN write hit a busy PI.
#[test]
fn raw_completion_with_queued_managed_transfer_keeps_pi_status_busy() {
    let event_queue = RdramAddr::from_offset(0x300);
    let ret_queue = RdramAddr::from_offset(0x340);
    let mut rdram = crate::test_support::process_lifetime_rdram_with_len(0x2000);
    host_kernel_with_pi_event(event_queue, &mut rdram);
    with_executor(|exec| exec.create_mesg_queue(ret_queue, 1));

    assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x0000_0400)); // PI_DRAM_ADDR
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x1000_0000)); // PI_CART_ADDR
    assert!(write_raw_mmio_word(0xffff_ffff_a460_000c, 7)); // PI_WR_LEN
    start_timed_pi_dma(
        rdram.as_mut_ptr(),
        rdram.len(),
        PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0x800),
            device: fn64_runtime::PiDeviceAddress::RomOffset(0),
            len: 0x200,
        },
        crate::PendingPiCompletionOwner::Managed {
            ret_queue: Some(ret_queue),
            ret_mesg: 0x77,
        },
        "queued managed transfer behind raw",
    )
    .unwrap();

    let raw_deadline = crate::next_device_deadline().expect("raw PI DMA deadline");
    crate::advance_virtual_time(raw_deadline);
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(999, event_queue, false)),
        fn64_runtime::RecvMesgOutcome::Delivered(0xBEEF)
    );
    assert_eq!(
        with_executor(|exec| exec.queue_valid_count(event_queue)),
        Some(0),
        "exactly one OS_EVENT_PI per raw completion"
    );
    const PI_STATUS_DMA_BUSY: u32 = 1;
    assert_ne!(
        read_raw_mmio_word(0xffff_ffff_a460_0010).expect("PI_STATUS") & PI_STATUS_DMA_BUSY,
        0,
        "the admitted managed transfer must keep PI_STATUS busy"
    );

    let managed_deadline = crate::next_device_deadline().expect("managed PI DMA deadline");
    crate::advance_virtual_time(managed_deadline);
    assert_eq!(
        read_raw_mmio_word(0xffff_ffff_a460_0010).expect("PI_STATUS") & PI_STATUS_DMA_BUSY,
        0
    );
    assert_eq!(
        with_executor(|exec| exec.recv_mesg(999, ret_queue, false)),
        fn64_runtime::RecvMesgOutcome::Delivered(0x77)
    );
    assert_eq!(
        with_executor(|exec| exec.queue_valid_count(event_queue)),
        Some(0)
    );
}

/// GuestKernel owns RCP interrupt delivery: a raw PI completion raises
/// MI_INTR_PI and must not reach the HostKernel-only delivery assert.
#[test]
fn guest_kernel_raw_pi_completion_raises_mi_without_host_event_delivery() {
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    crate::configure_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
    with_host(|host| *host = HostState::default());
    load_rom(vec![0u8; 0x1000]);
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x2000);
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    set_mi_interrupt_mask(fn64_runtime::InterruptSource::Pi.bit());

    assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x0000_0400)); // PI_DRAM_ADDR
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x1000_0000)); // PI_CART_ADDR
    assert!(write_raw_mmio_word(0xffff_ffff_a460_000c, 7)); // PI_WR_LEN
    advance_virtual_time(sim_time() + 100_000);

    assert_ne!(
        device_snapshot().mi_pending & fn64_runtime::InterruptSource::Pi.bit(),
        0,
        "raw PI DMA completion under GuestKernel must assert MI_INTR_PI"
    );
    assert!(cpu_interrupt_pending());
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
}

/// `osPiGetStatus` is a guest PI_STATUS read: it reports the pending level at
/// bit 3 whatever the MI mask, and only a PI_STATUS bit 1 write retires it.
#[test]
fn os_pi_get_status_matches_raw_pi_status_without_consuming_the_interrupt() {
    use fn64_runtime::{InterruptSource::Pi, PI_STATUS_DMA_BUSY, PI_STATUS_INTERRUPT};
    const PI_STATUS: u64 = 0xffff_ffff_a460_0010;

    fn assert_status(expected: u32, phase: &str) {
        let interrupt_state = || {
            with_host(|host| {
                let fabric = &host.device_fabric;
                (
                    fabric.snapshot().mi_pending,
                    fabric.pending_interrupt_occurrence(Pi),
                    fabric.trace().len(),
                )
            })
        };
        let before = (interrupt_state(), cpu_interrupt_pending());
        for _ in 0..2 {
            let mut ctx = ctx_zeroed();
            ctx.r2 = 0xDEAD_BEEF;
            unsafe { osPiGetStatus_recomp(std::ptr::null_mut(), &mut ctx) };
            assert_eq!(ctx.r2, u64::from(expected), "{phase}: osPiGetStatus");
            assert_eq!(read_raw_mmio_word(PI_STATUS), Some(expected), "{phase}: raw");
        }
        let after = (interrupt_state(), cpu_interrupt_pending());
        assert_eq!(after, before, "{phase}: a status read changed interrupt state");
    }

    for mask in [0, Pi.bit()] {
        with_executor(|exec| *exec = fn64_runtime::Executor::new());
        crate::configure_kernel_authority(fn64_runtime::KernelAuthority::guest_kernel());
        with_host(|host| *host = HostState::default());
        load_rom(vec![0u8; 0x1000]);
        let rdram = crate::test_support::process_lifetime_rdram_with_len(0x2000);
        unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
        set_mi_interrupt_mask(mask);
        let start_dma = || {
            assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x0000_0400)); // PI_DRAM_ADDR
            assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x1000_0000)); // PI_CART_ADDR
            assert!(write_raw_mmio_word(0xffff_ffff_a460_000c, 7)); // PI_WR_LEN
        };

        assert_status(0, "idle");
        start_dma();
        assert_status(PI_STATUS_DMA_BUSY, "busy");
        advance_virtual_time(sim_time() + 100_000);
        assert_eq!(cpu_interrupt_pending(), mask != 0);
        assert_status(PI_STATUS_INTERRUPT, "completed");
        start_dma();
        assert_status(PI_STATUS_DMA_BUSY | PI_STATUS_INTERRUPT, "second transfer");
        assert!(write_raw_mmio_word(PI_STATUS, 0b10));
        assert_status(PI_STATUS_DMA_BUSY, "acknowledged while busy");
        advance_virtual_time(sim_time() + 100_000);
        assert_status(PI_STATUS_INTERRUPT, "second completion");
        assert!(write_raw_mmio_word(PI_STATUS, 0b10));
        assert_status(0, "acknowledged");
        assert!(!cpu_interrupt_pending());
    }
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
}

const COUNTER_CHILD: &str = "FN64_COUNTER_READ_CENSUS_CHILD";

/// Child half of `counter_read_census_sees_dpc_clock_advance_and_unconfigured_vi_current_hold`
/// (the census is process-global).
#[test]
fn counter_read_census_child() {
    if !crate::diag_env::diag_env_present(COUNTER_CHILD) {
        return;
    }
    load_rom_with_fixed_pi_latency(vec![0; 0x100], 1);
    fn64_diag::arm();
    let read_both = || {
        read_raw_mmio_word(0xFFFF_FFFF_A410_0010).unwrap();
        read_raw_mmio_word(0xFFFF_FFFF_A440_0010).unwrap();
    };
    read_both();
    read_both();
    let later = with_host(|host| host.device_fabric.now().get()) + 300;
    assert!(with_host(|host| host.device_fabric.advance_clock_if_idle(
        fn64_runtime::EmulatedInstant::new(later)
    )));
    read_both();
    // DPC_STATUS is not a counter: not counted.
    read_raw_mmio_word(0xFFFF_FFFF_A410_000C).unwrap();
    for entry in fn64_diag::snapshot() {
        println!(
            "\nCENSUS {} {} {}",
            entry.id,
            entry.tag.as_str(),
            entry.count
        );
    }
}

#[test]
fn counter_read_census_sees_dpc_clock_advance_and_unconfigured_vi_current_hold() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pi::tests::counter_read_census_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(COUNTER_CHILD, "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let mut census: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once("CENSUS ").map(|(_, row)| row.to_owned()))
        .collect();
    census.sort();
    // DPC_CLOCK moves with device time (#415); VI_CURRENT holds 0 until the
    // VI is configured, so a read after time moved is stale.
    assert_eq!(
        census,
        [
            "counter.read:04100010 advanced 1",
            "counter.read:04100010 hit 2",
            "counter.read:04400010 hit 2",
            "counter.read:04400010 stale 1",
        ]
    );
}

#[test]
fn mi_repeat_uses_bus_lanes_once_and_wraps_in_the_same_page() {
    load_rom(vec![0; 0x1000]);
    let hooks =
        fn64_cpu_runtime::set_mmio_hooks(Some(read_raw_mmio_word), Some(write_raw_mmio_word));
    let mut buf = vec![0xff; 4096];
    let mut ram = fn64_cpu_runtime::Rdram::new(&mut buf);
    let base = 0xffff_ffff_a000_0000;
    let mode = 0xffff_ffff_a430_0000;
    ram.store_w(mode, 0x109);
    ram.store_w(0xffff_ffff_8000_0040, 0);
    ram.try_store_b(base + 1, 0x1234_5678).unwrap();
    assert_eq!(ram.load_d(base), 0xff78_0000_5678_0000);
    assert_eq!(ram.load_w(base + 8) as u32, 0x5678_ffff);
    assert_eq!(read_raw_mmio_word(mode), Some(9));
    ram.store_w(mode, 0x107);
    ram.try_store_h(base + 18, 0x1234_5678).unwrap();
    assert_eq!(ram.load_d(base + 16), 0xffff_5678_1234_5678);
    ram.store_w(mode, 0x102);
    ram.try_store_w(base + 28, 0).unwrap();
    ram.store_w(base + 24, 0x1234_5678);
    assert_eq!(ram.load_d(base + 24), 0x1234_5678_ffff_ffff);
    ram.store_w(mode, 0x10b);
    ram.try_store_w(base + 36, 0xdead_beef).unwrap();
    assert_eq!(ram.load_d(base + 32), 0xffff_ffff_dead_beef);
    assert_eq!(ram.load_d(base + 40), 0xdead_beef_ffff_ffff);
    ram.store_w(mode, 0x10f);
    ram.store_wl_reg(base + 49, 0x0123_4567_89ab_cdef);
    assert_eq!(ram.load_d(base + 48), 0xff89_abcd_6789_abcd);
    assert_eq!(read_raw_mmio_word(mode), Some(0x0f));
    ram.store_w(mode, 0x10f);
    let value = 0x0102_0304_0506_0708;
    ram.try_store_d(base + 2040, value).unwrap();
    assert_eq!(ram.load_d(base + 2040), value);
    assert_eq!(ram.load_d(base), value);
    assert_eq!(ram.load_d(base + 2048), u64::MAX);
    for address in [0xffff_ffff_a080_0000, 0xffff_ffff_a3f0_0000] {
        ram.store_w(mode, 0x17f);
        assert_eq!(read_raw_mmio_word(mode), Some(0xff));
        ram.store_w(address, 0);
        assert_eq!(read_raw_mmio_word(mode), Some(0x7f));
    }
    fn64_cpu_runtime::set_mmio_hooks(hooks.0, hooks.1);
}

#[test]
fn rdram_boot_registers_mirror_and_gate_odd_uncached_words() {
    load_rom(vec![0; 0x1000]);
    let base = 0xffff_ffff_a3f0_0000;
    let mode = 0xffff_ffff_a430_0000;
    assert!(write_raw_mmio_word(mode, 0x1000));
    let mut expected = [0; 16];
    expected[0] = 0xb419_0010;
    expected[2] = 0x2b3b_1a0b;
    expected[6] = 0x101c_0a04;
    for i in 0..128 {
        assert_eq!(
            read_raw_mmio_word(base + 4 * i),
            Some(expected[i as usize % 16]),
            "{i}"
        );
    }
    assert_eq!(read_raw_mmio_word(0xffff_ffff_83f0_0024), Some(0x500));
    assert!(write_raw_mmio_word(mode, 0x2000));
    assert_eq!(read_raw_mmio_word(base + 0x24), Some(0x500));
    assert!(write_raw_mmio_word(mode, 0x1000));
    assert_eq!(read_raw_mmio_word(base + 0x24), Some(0));
}

#[test]
fn hw1_adjacent_pif_stores_drop_the_busy_word_and_keep_one_completion() {
    const FIRST: u64 = 0xffff_ffff_bfc0_07c8;
    const STATUS: u64 = 0xffff_ffff_a480_0018;
    assert!(write_raw_mmio_word(FIRST, 0x1234_5678));
    let deadline = crate::next_device_deadline().unwrap();
    assert!(write_raw_mmio_word(FIRST + 4, 0xdead_beef));
    assert_eq!(crate::next_device_deadline(), Some(deadline));
    assert_eq!(read_raw_mmio_word(STATUS), Some(3 | (1 << 3)));
    advance_virtual_time(deadline);
    assert_eq!(read_raw_mmio_word(FIRST), Some(0x1234_5678));
    assert_eq!(read_raw_mmio_word(STATUS), Some((1 << 12) | (1 << 3)));
    assert_eq!(read_raw_mmio_word(FIRST + 4), Some(0));
    assert_eq!(crate::next_device_deadline(), None);
}

#[test]
fn pif_read_drains_posted_word_before_the_next_subword_store() {
    const FIRST: u64 = 0xffff_ffff_bfc0_07c0;
    const STATUS: u64 = 0xffff_ffff_a480_0018;
    // Bus words after SH +2, SB +0, SB +2 and SB +3 lane expansion.
    for word in [0x4241_31a2, 0x7800_0000, 0x3456_7800, 0x1234_5678] {
        assert!(write_raw_mmio_word(FIRST, word));
        let deadline = crate::next_device_deadline().unwrap();
        assert_eq!(read_raw_mmio_word(STATUS), Some(3));
        assert_eq!(read_raw_mmio_word(FIRST), Some(word));
        assert_eq!(read_raw_mmio_word(STATUS), Some(1 << 12));
        assert_eq!(crate::next_device_deadline(), None);
        assert!(write_raw_mmio_word(STATUS, 0));
        assert_eq!(read_raw_mmio_word(STATUS), Some(0));
        assert!(deadline > 0);
    }
}

#[test]
fn hw2b_raw_mi_ri_and_pi_error() {
    load_rom(vec![0; 128]);
    for (addr, value) in [
        (0xa430_0004u32, 0x0202_0102),
        (0xa470_0000, 14),
        (0xa470_0010, 0x63634),
        (0xa470_001c, 0),
    ] {
        assert_eq!(read_live_device_mmio(u64::from(addr)), Some(value));
        assert_eq!(
            fn64_runtime::MmioSpace::new().read_w(addr - 0xa400_0000),
            value
        );
        assert!(write_live_device_mmio(u64::from(addr), u32::MAX));
        assert_eq!(read_live_device_mmio(u64::from(addr)), Some(value));
    }
    let mut data = [0x55u8; 64];
    with_host(|host| {
        host.runtime_rdram = data.as_mut_ptr();
        host.runtime_rdram_len = data.len();
    });
    assert!(write_live_device_mmio(0xa460_0004, 0x1000_0000));
    for reg in [0xa460_0008, 0xa460_000c] {
        for len in [u32::MAX, 65] {
            assert!(write_live_device_mmio(reg, len));
            assert_eq!(read_live_device_mmio(0xa460_0010), Some(4));
            assert!(write_live_device_mmio(0xa460_0010, 1));
        }
    }
    assert_eq!(data, [0x55; 64]);
}

#[test]
fn hw2c_raw_register_probes() {
    load_rom(vec![0; 128]);
    for addr in [
        0xa4040014, 0xa4040018, 0xa4100010, 0xa4100014, 0xa4100018, 0xa410001c,
    ]
    .into_iter()
    .chain((0xa4700000..=0xa470001c).step_by(4))
    {
        let before = read_raw_mmio_word(addr).unwrap();
        assert!(write_raw_mmio_word(addr, u32::MAX));
        assert_eq!(read_raw_mmio_word(addr), Some(before));
    }
    assert_eq!(read_raw_mmio_word(0xa4800004), Some(0));
}

fn hw2c_dpc_probe(end: u32) {
    load_rom(vec![0; 128]);
    let ram = process_lifetime_rdram();
    unsafe { crate::register_process_rdram(ram.as_mut_ptr(), ram.len()) };
    assert!(write_live_device_mmio(0xa4100004, end));
    with_host(|host| assert!(host.device_fabric.pending_dpc_submission().is_none()));
    assert_eq!(read_live_device_mmio(0xa4100008), Some(0));
}

#[test]
fn hw2c_unpopulated_dpc_end() {
    hw2c_dpc_probe(0x00ff_fff8);
    assert!(write_live_device_mmio(0xa4100000, 0x0080_0000));
    assert!(write_live_device_mmio(0xa4100004, 0x0080_0008));
    assert_eq!(read_live_device_mmio(0xa4100000), Some(0x0080_0000));
    assert_eq!(read_live_device_mmio(0xa4100004), Some(0));
    with_host(|host| assert!(host.device_fabric.pending_dpc_submission().is_none()));
}

#[test]
fn hw2c_headless_dpc_end() {
    hw2c_dpc_probe(0x0100_0008);
}

#[test]
fn hw2c_si_above_physical_ram_completes_both_directions() {
    load_rom(vec![0; 128]);
    let ram = process_lifetime_rdram_with_len(0x800200);
    ram[0x800000..].fill(0x55);
    unsafe { crate::register_process_rdram(ram.as_mut_ptr(), ram.len()) };
    assert!(write_raw_mmio_word(0xbfc0_07fc, 1));
    advance_virtual_time(crate::next_device_deadline().unwrap());
    assert_eq!(read_raw_mmio_word(0xbfc0_07fc), Some(0));
    assert!(write_raw_mmio_word(0xa480_0000, 0x4c80_00c1));
    for reg in [0xa480_0004, 0xa480_0010] {
        assert!(write_raw_mmio_word(0xa480_0018, 0));
        assert!(write_raw_mmio_word(reg, 0));
        advance_virtual_time(crate::next_device_deadline().unwrap());
        assert_eq!(read_raw_mmio_word(0xa480_0018), Some(1 << 12));
        assert_eq!(&ram[0x800000..], &[0x55; 512]);
    }
    with_host(|host| assert_eq!(host.device_fabric.pif_ram(), &[0; 64]));
}

#[test]
fn raw_ai_dma_24bit_wrap_reads_unpopulated_zero_and_wraps_into_low_rdram() {
    crate::configure_tv_type(fn64_runtime::TvType::Ntsc);
    load_rom(vec![0; 128]);

    // Allocate slightly past 8 MiB with nonzero sentinel bytes in host backing
    // so the test proves unpopulated RDRAM above 8 MiB reads as silence (0)
    // rather than exposing host backing.
    let rdram = process_lifetime_rdram_with_len(fn64_runtime::rdram::DEFAULT_RDRAM_SIZE + 0x100);
    rdram.fill(0);
    rdram[fn64_runtime::rdram::DEFAULT_RDRAM_SIZE..].fill(0x55);

    let low_samples: [i16; 8] = [0x1111, -0x2222, 0x3333, -0x4444, 0x5555, -0x6666, 0x7777, -0x0888];
    let top_samples: [i16; 4] = [0x1234, -0x2345, 0x3456, -0x4567];
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(rdram);
        for (idx, &sample) in low_samples.iter().enumerate() {
            view.write_u16(RdramAddr::from_offset((idx * 2) as u32), sample as u16);
        }
        for (idx, &sample) in top_samples.iter().enumerate() {
            view.write_u16(
                RdramAddr::from_offset(0x007f_fff8 + (idx * 2) as u32),
                sample as u16,
            );
        }
    }

    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    crate::task_dispatch::set_audio_rdram_len(rdram.len());
    crate::task_dispatch::set_audio_digest_capture(true);

    assert!(write_raw_mmio_word(0xA450_0010, 0x08a4)); // AI_DACRATE
    assert!(write_raw_mmio_word(0xA450_0014, 0x0f)); // AI_BITRATE
    assert!(write_raw_mmio_word(0xA450_0008, 1)); // AI_CONTROL enable

    // Case 1: Minimal counterexample — AI_DRAM_ADDR = 0x00FF_FFFF (masked to
    // 0x00FF_FFF8) + AI_LEN = 16: 4 zero halfwords from unpopulated
    // [0x00FF_FFF8, 0x0100_0000), then 4 wrapped halfwords from [0x0, 0x8).
    assert!(write_raw_mmio_word(0xA450_0000, 0x00FF_FFFF));
    assert!(write_raw_mmio_word(0xA450_0004, 16));
    assert_eq!(live_ai_length(), 16);
    assert_ne!(live_ai_status() & fn64_runtime::AI_STATUS_BUSY, 0);
    let expected_case1: Vec<u8> = [0i16, 0, 0, 0, 0x1111, -0x2222, 0x3333, -0x4444]
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect();
    assert_eq!(
        crate::task_dispatch::copy_audio_digest_bytes().unwrap(),
        expected_case1
    );

    // Advance through completion and confirm MI_INTR_AI fires cleanly.
    let d1 = crate::next_device_deadline().unwrap();
    advance_virtual_time(d1);
    assert_ne!(
        device_snapshot().mi_pending & fn64_runtime::InterruptSource::Ai.bit(),
        0
    );
    assert!(write_raw_mmio_word(0xA450_000C, 0));

    // Case 2: Multi-word wrap + 8-byte alignment masking — AI_DRAM_ADDR =
    // 0xFFFF_FFFF (masked to 0x00FF_FFF8) + AI_LEN = 0x1F (masked to 0x18 = 24B).
    crate::task_dispatch::set_audio_digest_capture(false);
    crate::task_dispatch::set_audio_digest_capture(true);
    assert!(write_raw_mmio_word(0xA450_0000, 0xFFFF_FFFF));
    assert!(write_raw_mmio_word(0xA450_0004, 0x1F));
    assert_eq!(live_ai_length(), 24);
    let mut expected_case2: Vec<u8> = vec![0u8; 8];
    expected_case2.extend(low_samples.into_iter().flat_map(i16::to_le_bytes));
    assert_eq!(
        crate::task_dispatch::copy_audio_digest_bytes().unwrap(),
        expected_case2
    );

    let d2 = crate::next_device_deadline().unwrap();
    advance_virtual_time(d2);

    // Case 3: Crossing installed 8 MiB boundary (0x007F_FFF8 + 16) reads real
    // RDRAM below 8 MiB and zero silence above 8 MiB (never host backing 0x55).
    crate::task_dispatch::set_audio_digest_capture(false);
    crate::task_dispatch::set_audio_digest_capture(true);
    assert!(write_raw_mmio_word(0xA450_0000, 0x007F_FFF8));
    assert!(write_raw_mmio_word(0xA450_0004, 16));
    let expected_case3: Vec<u8> = [
        top_samples[0],
        top_samples[1],
        top_samples[2],
        top_samples[3],
        0,
        0,
        0,
        0,
    ]
    .into_iter()
    .flat_map(i16::to_le_bytes)
    .collect();
    assert_eq!(
        crate::task_dispatch::copy_audio_digest_bytes().unwrap(),
        expected_case3
    );

    crate::task_dispatch::set_audio_digest_capture(false);
}

#[test]
fn register_coverage_pi_bus_samples_are_non_consuming() {
    load_rom(vec![0x80, 0x37, 0x12, 0x40]);
    let cart = 0xffff_ffff_b000_0000;
    let sample = |expected| {
        for addr in [0xa460_0034, 0xa460_0038, 0xa460_0034] {
            assert_eq!(read_raw_mmio_word(addr), Some(expected));
        }
    };
    sample(0);
    assert_eq!(read_raw_mmio_word(cart), Some(0x8037_1240));
    sample(0x8037_1240);
    assert!(write_raw_mmio_word(cart, 0x1234_5678));
    assert!(write_raw_mmio_word(cart, 9));
    sample(0x1234_5678);
    assert_eq!(
        read_raw_mmio_word(0xa460_0010),
        Some(fn64_runtime::PI_STATUS_IO_BUSY)
    );
    assert_eq!(read_raw_mmio_word(cart), Some(0x1234_5678));
    sample(0x1234_5678);
    assert!(write_raw_mmio_word(cart, 42));
    with_host(|host| {
        host.device_fabric
            .expire_cart_write(fn64_runtime::Cycles::new(10000))
    });
    sample(42);
    assert!(write_raw_mmio_word(0xa460_0010, 1));
    sample(0);
}

#[test]
fn register_coverage_si_short_transactions_share_the_mapped_address() {
    load_rom(vec![0; 64]);
    let pif = 0xffff_ffff_bfc0_07d4;
    assert_eq!(read_raw_mmio_word(pif), Some(0));
    assert!(write_raw_mmio_word(0xa480_0008, 0x1234_5678));
    assert_eq!(read_raw_mmio_word(0xa480_0018).unwrap() & 3, 3);
    assert_eq!(read_raw_mmio_word(pif), Some(0x1234_5678));
    assert!(write_raw_mmio_word(0xa480_0018, 0));
    assert!(write_raw_mmio_word(0xa480_0014, 0));
    for addr in [0xa480_0008, 0xa480_0014] {
        assert_eq!(read_raw_mmio_word(addr), Some(0x1234_5678));
    }
}

#[test]
fn register_coverage_diagnostics_and_mirrors() {
    load_rom(vec![0; 64]);
    for (addr, value, expected) in [
        (0xa43f_fff4, 0, 0x0202_0102),
        (0xa410_0020, 0x1230, 0x1230),
        (0xa408_0004, 2, 4),
        (0xa420_0000, 2, 4),
        (0xa420_0004, 1, 1),
        (0xa420_0008, 0x82, 2),
        (0xa420_000c, 0x1234, 0x34),
        (0xa440_0000, 0x880, 0x880),
        (0xa440_0038, 0x81, 1),
        (0xa440_003c, 0xcafe_1234, 0xcafe_1234),
    ] {
        assert!(write_raw_mmio_word(addr, value));
        assert_eq!(read_raw_mmio_word(addr), Some(expected), "{addr:#x}");
    }
    assert_eq!(read_raw_mmio_word(0xa410_0000), Some(0x1230));
    with_host(|host| {
        host.device_fabric
            .raise_interrupt(fn64_runtime::InterruptSource::Dp)
    });
    assert!(write_raw_mmio_word(0xa430_0010, (1 << 11) | (1 << 8) | 7));
    assert_eq!(read_raw_mmio_word(0xa430_0000).unwrap() & 127, 7);
    assert_eq!(read_raw_mmio_word(0xa430_0018).unwrap() & 32, 0);
}

#[test]
#[should_panic(expected = "unmodeled hardware register")]
fn register_coverage_pi_unassigned_word_still_traps() {
    load_rom(vec![0; 64]);
    read_raw_mmio_word(0xa460_003c);
}

#[test]
fn ipl3_pi_exit_seeds_hardware_registers_and_leaves_unrecognized_zero() {
    load_rom(vec![0; 0x2000]);
    assert!(!install_ipl3_pi_exit(&vec![0; 0x2000], 0x8000_1000));
    assert_eq!(read_raw_mmio_word(0xa460_0000), Some(0));
    assert_eq!(read_raw_mmio_word(0xa460_0004), Some(0));

    let exit = fn64_runtime::Ipl3Build::Cic6102Or7101
        .pi_exit(0x8000_1000)
        .expect("CIC-6102 PI exit is measured");
    with_host(|host| host.device_fabric.install_ipl3_pi_exit(exit));
    assert_eq!(read_raw_mmio_word(0xa460_0000), Some(0x0010_1000));
    assert_eq!(read_raw_mmio_word(0xa460_0004), Some(0x1000_000c));
}

#[test]
fn in_slice_mmio_dma_triggers_anchor_deadlines_at_elapsed_offset() {
    let elapsed = Cycles::new(250);
    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x4000);

    // 1. Raw PI DMA (`PI_WR_LEN`).
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom_with_fixed_pi_latency(vec![0u8; 0x1000], 100);
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x1000));
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x1000_0000));
    assert!(write_raw_mmio_word_at(0xffff_ffff_a460_000c, 7, elapsed));
    let pi_deadline = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
    assert_eq!(pi_deadline, 250 + 100);

    // 2. Raw SI 64B DMA (`SI_PIF_ADDR_WR64B`).
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom(vec![0u8; 0x1000]);
    with_host(|host| host.device_fabric.set_si_latency(Cycles::new(120)));
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    assert!(write_raw_mmio_word(0xffff_ffff_a480_0000, 0x1000));
    assert!(write_raw_mmio_word_at(0xffff_ffff_a480_0010, 0x1fc0_07c0, elapsed));
    let si_deadline = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
    assert_eq!(si_deadline, 250 + 120);

    // 3. Direct PIF RAM word write (`0xBFC0_07FC`).
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom(vec![0u8; 0x1000]);
    with_host(|host| host.device_fabric.set_pif_control_latency(Cycles::new(80)));
    assert!(write_raw_mmio_word_at(0xffff_ffff_bfc0_07fc, 8, elapsed));
    let pif_deadline = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
    assert_eq!(pif_deadline, 250 + 80);

    // 4. Raw SP DMA (`SP_WR_LEN`).
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom(vec![0u8; 0x1000]);
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    assert!(write_raw_mmio_word(0xffff_ffff_a404_0000, 0));
    assert!(write_raw_mmio_word(0xffff_ffff_a404_0004, 0x1000));
    assert!(write_raw_mmio_word_at(0xffff_ffff_a404_000c, 7, Cycles::ZERO));
    let sp_zero = with_host(|host| host.device_fabric.next_deadline().unwrap().get());

    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom(vec![0u8; 0x1000]);
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    assert!(write_raw_mmio_word(0xffff_ffff_a404_0000, 0));
    assert!(write_raw_mmio_word(0xffff_ffff_a404_0004, 0x1000));
    assert!(write_raw_mmio_word_at(0xffff_ffff_a404_000c, 7, elapsed));
    let sp_elapsed = with_host(|host| host.device_fabric.next_deadline().unwrap().get());
    assert_eq!(sp_elapsed, sp_zero + 250);
}

#[test]
fn deferred_dom2_save_resolver_attaches_sram_and_flash_and_respects_epoch_and_clear() {
    use std::cell::Cell;
    use std::rc::Rc;

    // 1. Raw PI DMA to Domain 2 (`0x0800_0000`) triggers deferred SRAM attachment
    //    and disarms both the Domain-2 and EEPROM deferred resolvers.
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom_with_fixed_pi_latency(vec![0u8; 0x1000], 10);
    configure_no_cartridge_save();

    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x4000);
    let sentinel: u32 = 0x3c03_a800; // lui $v1, 0xa800
    rdram[0x1000..0x1004].copy_from_slice(&sentinel.to_ne_bytes());
    rdram[0x2000..0x2004].copy_from_slice(&0xdead_beefu32.to_ne_bytes());
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };

    let dom2_calls = Rc::new(Cell::new(0u32));
    let dom2_cb = Rc::clone(&dom2_calls);
    set_deferred_dom2_save_resolver(move |words| {
        dom2_cb.set(dom2_cb.get() + 1);
        assert!(words.len() > 0x400);
        assert_eq!(words[0x400], sentinel);
        use fn64_runtime::SaveStorage as _;
        let mut storage = fn64_runtime::InMemorySaveStorage::for_device(
            fn64_runtime::SaveType::SramBanked,
        );
        storage.write_from(0, &0x1122_3344u32.to_be_bytes());
        Some((CartridgeSaveType::SramBanked, Box::new(storage)))
    });
    let eeprom_calls = Rc::new(Cell::new(0u32));
    let eeprom_cb = Rc::clone(&eeprom_calls);
    crate::set_deferred_eeprom_resolver(move |_| {
        eeprom_cb.set(eeprom_cb.get() + 1);
        None
    });

    assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x2000));
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x0800_0000));
    assert!(write_raw_mmio_word(0xffff_ffff_a460_000c, 3));
    assert_eq!(dom2_calls.get(), 1, "raw PI Domain-2 DMA must invoke resolver");
    crate::advance_virtual_time(20);
    assert_eq!(
        u32::from_ne_bytes(rdram[0x2000..0x2004].try_into().unwrap()),
        0x1122_3344,
        "deferred SRAM must serve real data on the triggering DMA",
    );
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000), Some(0x1122_3344));
    assert_eq!(dom2_calls.get(), 1, "resolver must stay disarmed after attach");

    // Verify EEPROM resolver was also disarmed when SRAM attached.
    let mut pif = [0u8; 64];
    pif[..10].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x01, 0x03, 0x00, 0, 0, 0]);
    pif[10] = 0xFE;
    let ctx = crate::si::DeferredEepromProbeContext {
        rdram: Some((rdram.as_ptr(), rdram.len())),
        pi_dma_epoch: 99,
    };
    let _ = with_pi_dma("dom2-disarms-eeprom", |dma| {
        crate::si::try_execute_controller_pif(Cycles::new(100), &mut pif, dma, ctx)
    });
    assert_eq!(
        eeprom_calls.get(),
        0,
        "attaching Domain-2 save must disarm the deferred EEPROM resolver",
    );

    // 2. Direct CPU MMIO access to Domain 2 (`0xA800_0000`) respects pi_dma_epoch
    //    and attaches FlashRAM once an overlay arrives via PI DMA.
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom_with_fixed_pi_latency(vec![0u8; 0x1000], 10);
    configure_no_cartridge_save();

    let rdram2 = crate::test_support::process_lifetime_rdram_with_len(0x4000);
    unsafe { crate::register_process_rdram(rdram2.as_mut_ptr(), rdram2.len()) };
    let flash_calls = Rc::new(Cell::new(0u32));
    let flash_cb = Rc::clone(&flash_calls);
    set_deferred_dom2_save_resolver(move |words| {
        flash_cb.set(flash_cb.get() + 1);
        if words.get(0x400).copied() == Some(0x3c04_e100) {
            Some((
                CartridgeSaveType::FlashRam,
                Box::new(fn64_runtime::InMemorySaveStorage::for_device(
                    fn64_runtime::SaveType::FlashRam,
                )),
            ))
        } else {
            None
        }
    });

    // Before overlay arrives: returns PI open bus and records epoch 0.
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000), Some(0x0000_0000));
    assert_eq!(flash_calls.get(), 1);
    // Same epoch and < 1s later: must NOT rescan.
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0004), Some(0x0004_0004));
    assert_eq!(flash_calls.get(), 1, "must not rescan within same PI DMA epoch");

    // Advance PI DMA epoch via a ROM DMA, write the Flash sentinel, and issue
    // a direct Domain-2 Flash status read.
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x2000));
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x1000_0000));
    assert!(write_raw_mmio_word(0xffff_ffff_a460_000c, 7));
    crate::advance_virtual_time(20);
    rdram2[0x1000..0x1004].copy_from_slice(&0x3c04_e100u32.to_ne_bytes());
    assert!(write_raw_mmio_word(0xffff_ffff_a801_0000, 0xe100_0000));
    assert_eq!(flash_calls.get(), 2, "must rescan once PI DMA epoch advances");
    // FlashRAM silicon-ID mode reports 0x1111_8001 at offset 0.
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000), Some(0x1111_8001));

    // 3. Explicit configure_no_cartridge_save() clears any armed Domain-2 resolver.
    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom(vec![0u8; 0x1000]);
    unsafe { crate::register_process_rdram(rdram2.as_mut_ptr(), rdram2.len()) };
    let cleared_calls = Rc::new(Cell::new(0u32));
    let cleared_cb = Rc::clone(&cleared_calls);
    set_deferred_dom2_save_resolver(move |_| {
        cleared_cb.set(cleared_cb.get() + 1);
        None
    });
    configure_no_cartridge_save();
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0004), Some(0x0004_0004));
    assert_eq!(
        cleared_calls.get(),
        0,
        "configure_no_cartridge_save must clear any armed deferred Domain-2 resolver",
    );
}

#[test]
fn deferred_dom2_save_resolver_ignores_repeated_unresolved_dom2_dmas_until_rom_dma_completes() {
    use fn64_runtime::SaveStorage as _;
    use std::cell::Cell;
    use std::rc::Rc;

    with_executor(|exec| *exec = fn64_runtime::Executor::new());
    with_host(|host| *host = HostState::default());
    load_rom_with_fixed_pi_latency(vec![0u8; 0x1000], 50);
    configure_no_cartridge_save();

    let rdram = crate::test_support::process_lifetime_rdram_with_len(0x4000);
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };

    let calls = Rc::new(Cell::new(0u32));
    let calls_cb = Rc::clone(&calls);
    set_deferred_dom2_save_resolver(move |words| {
        calls_cb.set(calls_cb.get() + 1);
        if words.get(0x400).copied() == Some(0x3c03_a800) {
            let mut storage = fn64_runtime::InMemorySaveStorage::for_device(
                fn64_runtime::SaveType::SramBanked,
            );
            storage.write_from(0, &0x55aa_1234u32.to_be_bytes());
            Some((CartridgeSaveType::SramBanked, Box::new(storage)))
        } else {
            None
        }
    });

    // Repeated unresolved Domain-2 DMAs (both ToRdram and FromRdram) must NOT
    // advance the completed ROM-to-RDRAM DMA generation or trigger unbounded rescans.
    let mut now = 0u64;
    for i in 0..8u64 {
        assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x2000));
        assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x0800_0000));
        let reg = if i % 2 == 0 { 0xffff_ffff_a460_000c } else { 0xffff_ffff_a460_0008 };
        assert!(write_raw_mmio_word(reg, 7));
        now += 60;
        crate::advance_virtual_time(now);
    }
    assert_eq!(
        with_host(|host| host.device_fabric.completed_rom_to_rdram_dmas()),
        0,
        "Domain-2 DMAs must never increment completed_rom_to_rdram_dmas",
    );
    assert_eq!(
        calls.get(),
        1,
        "repeated unresolved Domain-2 DMAs within <1s must scan only once",
    );

    // Exhaust the 4 bounded 1-second time-gated retries across 6 seconds of
    // unresolved Domain-2 DMAs: scan count must cap at MAX_TIME_SCANS (4).
    for _ in 0..6 {
        now += fn64_runtime::CPU_CLOCK_HZ;
        crate::advance_virtual_time(now);
        assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x2000));
        assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x0800_0000));
        assert!(write_raw_mmio_word(0xffff_ffff_a460_000c, 7));
        now += 60;
        crate::advance_virtual_time(now);
    }
    assert_eq!(
        calls.get(),
        4,
        "unresolved Domain-2 DMAs must cap time-gated scans at MAX_TIME_SCANS (4)",
    );

    // Starting a ROM-to-RDRAM DMA without letting it complete must NOT trigger
    // a rescan yet (bytes have not finished landing).
    rdram[0x1000..0x1004].copy_from_slice(&0x3c03_a800u32.to_ne_bytes());
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0000, 0x2000));
    assert!(write_raw_mmio_word(0xffff_ffff_a460_0004, 0x1000_0000));
    assert!(write_raw_mmio_word(0xffff_ffff_a460_000c, 7));
    assert_eq!(
        with_host(|host| host.device_fabric.completed_rom_to_rdram_dmas()),
        0,
        "in-flight ROM DMA must not advance completed_rom_to_rdram_dmas before completion",
    );
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000), Some(0x0000_0000));
    assert_eq!(
        calls.get(),
        4,
        "must not rescan before the ROM-to-RDRAM DMA actually completes",
    );

    // Once the ROM-to-RDRAM DMA completes, the generation advances and the next
    // Domain-2 access rescans once and mounts SRAM.
    now += 60;
    crate::advance_virtual_time(now);
    assert_eq!(
        with_host(|host| host.device_fabric.completed_rom_to_rdram_dmas()),
        1,
    );
    assert_eq!(read_raw_mmio_word(0xffff_ffff_a800_0000), Some(0x55aa_1234));
    assert_eq!(calls.get(), 5);
}
