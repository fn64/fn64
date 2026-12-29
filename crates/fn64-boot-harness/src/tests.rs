use super::*;

#[cfg(feature = "recomp-rs")]
mod clock_exact;

thread_local! {
    static BOUNDARY_RDRAM: std::cell::RefCell<&'static mut [u8]> =
        std::cell::RefCell::new(vec![0; rdram_len()].leak());
}

struct BoundaryRenderBackend;

impl fn64_render::RenderBackend for BoundaryRenderBackend {
    fn create(&mut self, _cfg: &fn64_render::RenderConfig) -> Result<(), fn64_render::RenderError> {
        Ok(())
    }

    fn observe_non_rdp_write16(
        &mut self,
        _write: fn64_render::NonRdpWrite16,
    ) -> fn64_render::NonRdpWrite16Disposition {
        fn64_render::NonRdpWrite16Disposition::NoRustHiddenSidecar
    }

    fn process_task(
        &mut self,
        _rdram: &mut [u8],
        _rsp_memory: &mut fn64_runtime::RspMemory,
        _task: &fn64_render::OsTask,
        _output_addr: u32,
    ) -> Result<fn64_render::FrameStatus, fn64_render::RenderError> {
        Ok(fn64_render::FrameStatus::Complete)
    }

    fn present(
        &mut self,
        _request: fn64_render::PresentRequest<'_>,
    ) -> Result<(), fn64_render::RenderError> {
        Ok(())
    }

    fn resize(&mut self, _w: u32, _h: u32) {}

    fn supported_ucodes(&self) -> &[fn64_render::UcodeId] {
        &[]
    }
}

impl fn64_render::RawDpcBackend for BoundaryRenderBackend {}

impl fn64_render::SettingsSink for BoundaryRenderBackend {}

fn boundary_rdram() -> (*mut u8, usize) {
    BOUNDARY_RDRAM.with(|cell| {
        let mut storage = cell.borrow_mut();
        (storage.as_mut_ptr(), storage.len())
    })
}

pub(super) fn install_boundary_render_backend() {
    let (rdram, rdram_len) = boundary_rdram();
    // SAFETY: BOUNDARY_RDRAM outlives thread-local HostState teardown.
    // The boot_thread0 tests reuse the same fixed allocation.
    unsafe { fn64_abi::register_process_rdram(rdram, rdram_len) };
    fn64_abi::set_render_backend(Box::new(BoundaryRenderBackend), rdram_len);
}

pub(super) fn configure_test_vi() {
    assert_eq!(
        fn64_abi::configure_tv_type(fn64_runtime::TvType::Ntsc),
        None
    );
    let mut rdram = vec![0u8; 0x80];
    let mode = fn64_runtime::RdramAddr::from_offset(0x20);
    {
        let mut view = fn64_runtime::RdramViewMut::from_storage(&mut rdram);
        view.write_u32(mode.checked_add(4).unwrap(), 2);
        view.write_u32(mode.checked_add(8).unwrap(), 320);
        view.write_u32(mode.checked_add(16).unwrap(), 525);
        view.write_u32(mode.checked_add(20).unwrap(), 3_093);
        view.write_u32(mode.checked_add(56).unwrap(), 100);
    }
    let mut context = fn64_abi::RecompContext::zeroed();
    context.r4 = u64::from(mode.to_kseg0());
    // SAFETY: osViSetMode reads the complete public OSViMode image from the
    // live allocation during this call and retains only decoded values.
    unsafe { fn64_abi::osViSetMode_recomp(rdram.as_mut_ptr(), &mut context) };
    assert!(fn64_abi::vi_field_interval().is_some());
}

#[test]
fn rdram_length_covers_physical_memory_and_raw_mmio_window() {
    assert!(rdram_len() >= DEFAULT_RDRAM_SIZE);
    assert!(rdram_len() >= fn64_runtime::RDRAM_MMIO_WINDOW_END as usize);
}

#[test]
fn television_standard_is_explicit_boot_state_not_zero_fill_accident() {
    for (tv_type, expected) in [(TvType::Pal, 0), (TvType::Ntsc, 1), (TvType::Mpal, 2)] {
        let rdram = new_rdram(tv_type, &[]);
        let view = fn64_runtime::RdramView::from_storage(&rdram);
        assert_eq!(view.read_u32(fn64_runtime::OS_TV_TYPE_ADDR), expected);
        assert_eq!(
            view.read_u32(fn64_runtime::OS_ROM_BASE_ADDR),
            fn64_runtime::CART_ROM_KSEG1_BASE
        );
        assert_eq!(view.read_u32(fn64_runtime::OS_RESET_TYPE_ADDR), 0);
        assert_eq!(
            view.read_u32(fn64_runtime::OS_MEM_SIZE_ADDR),
            fn64_runtime::rdram::DEFAULT_RDRAM_SIZE as u32
        );
        assert_eq!(fn64_abi::configured_tv_type(), tv_type);
        assert_eq!(fn64_abi::vi_field_interval(), None);
    }
}

#[test]
fn ipl3_image_seeding_uses_the_public_rom_and_rdram_ranges() {
    let mut rom = vec![0u8; 0x10_1000];
    rom[0x1000] = 0x12;
    rom[0x10_0fff] = 0x34;
    let mut rdram = vec![0u8; 0x10_0400];

    seed_ipl3_image(&mut rdram, &rom);

    let view = fn64_runtime::RdramView::from_storage(&rdram);
    assert_eq!(
        view.read_u8(fn64_runtime::RdramAddr::from_offset(0x400)),
        0x12
    );
    assert_eq!(
        view.read_u8(fn64_runtime::RdramAddr::from_offset(0x10_03ff)),
        0x34
    );

    // Non-default KSEG0 header entry places the 1 MiB boot copy at the
    // entry's physical RDRAM offset.
    let mut shifted_rom = vec![0u8; 0x10_1000];
    shifted_rom[0x08..0x0c].copy_from_slice(&0x8000_0480u32.to_be_bytes());
    shifted_rom[0x1000] = 0x56;
    shifted_rom[0x10_0fff] = 0x78;
    let mut shifted_rdram = vec![0u8; 0x10_0480];
    seed_ipl3_image(&mut shifted_rdram, &shifted_rom);
    let shifted_view = fn64_runtime::RdramView::from_storage(&shifted_rdram);
    assert_eq!(
        shifted_view.read_u8(fn64_runtime::RdramAddr::from_offset(0x480)),
        0x56
    );
    assert_eq!(
        shifted_view.read_u8(fn64_runtime::RdramAddr::from_offset(0x10_047f)),
        0x78
    );
}

#[test]
fn resident_section_seeding_obeys_registered_geometry() {
    let mut rom = vec![0u8; 0x40];
    rom[0x20..0x24].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    let mut rdram = vec![0u8; 0x80];

    seed_resident_sections(&mut rdram, &rom, &[(0x20, 0x8000_0040, 4)]);

    let mut actual = [0u8; 4];
    fn64_runtime::RdramView::from_storage(&rdram)
        .copy_logical_bytes(fn64_runtime::RdramAddr::from_offset(0x40), &mut actual);
    assert_eq!(actual, [0x11, 0x22, 0x33, 0x44]);
}

#[test]
fn guest_drain_uses_idle_quiescence_not_a_resume_count() {
    let mut drain = GuestDrain::default();

    // Multi-checkpoint pre-scheduler boot work at BOOTSTRAP_THREAD_PRIORITY
    // keeps stepping before any guest OSThread has started.
    for _ in 0..8 {
        assert_eq!(
            drain.before_step(Some(fn64_runtime::BOOTSTRAP_THREAD_PRIORITY), false),
            DrainDecision::Step
        );
        drain.record_step(fn64_runtime::BOOTSTRAP_THREAD_PRIORITY, false);
    }

    for _ in 0..250 {
        assert_eq!(drain.before_step(Some(10), true), DrainDecision::Step);
        drain.record_step(10, true);
    }
    assert_eq!(drain.before_step(Some(0), true), DrainDecision::Step);
    drain.record_step(0, true);
    assert_eq!(drain.before_step(Some(0), true), DrainDecision::AdvanceField);

    drain.begin_field();
    // Once a guest OSThread has started, a resurfacing post-osStartThread
    // bootstrap spin gets one observable turn before advancing the field.
    assert_eq!(
        drain.before_step(Some(fn64_runtime::BOOTSTRAP_THREAD_PRIORITY), true),
        DrainDecision::Step
    );
    drain.record_step(fn64_runtime::BOOTSTRAP_THREAD_PRIORITY, true);
    assert_eq!(
        drain.before_step(Some(fn64_runtime::BOOTSTRAP_THREAD_PRIORITY), true),
        DrainDecision::AdvanceField
    );

    drain.begin_field();
    assert_eq!(drain.before_step(Some(0), true), DrainDecision::Step);
    assert_eq!(drain.before_step(None, true), DrainDecision::AdvanceField);
}

#[test]
fn guest_drain_observes_the_authoritative_vi_deadline() {
    fn64_abi::load_rom(Vec::new());
    configure_test_vi();
    install_boundary_render_backend();
    let scheduled = fn64_abi::next_vi_deadline().expect("VI configured");
    let mut drain = GuestDrain::default();

    assert_eq!(
        drain.advance_to_next_device_event(),
        DeviceAdvance::ViFields {
            retrace_ticks: std::num::NonZeroU32::new(1).unwrap(),
        }
    );
    assert!(fn64_abi::next_vi_deadline().is_some_and(|next| next > scheduled));
}

#[test]
fn os_set_time_does_not_make_hardware_vi_deadlines_overdue() {
    fn64_abi::load_rom(Vec::new());
    configure_test_vi();
    install_boundary_render_backend();
    let first = fn64_abi::next_vi_deadline().expect("VI configured");
    let interval = fn64_abi::vi_field_interval().expect("VI interval configured");
    let requested_os_time = first + interval * 2 + 1;
    let mut context = fn64_abi::RecompContext::zeroed();
    context.r4 = requested_os_time >> 32;
    context.r5 = requested_os_time & u64::from(u32::MAX);
    // SAFETY: osSetTime reads only the integer argument pair and ignores
    // RDRAM. The system-time base is independent of monotonic hardware time.
    unsafe { fn64_abi::osSetTime_recomp(std::ptr::null_mut(), &mut context) };

    let mut drain = GuestDrain::default();
    assert_eq!(
        drain.advance_to_next_device_event(),
        DeviceAdvance::ViFields {
            retrace_ticks: std::num::NonZeroU32::new(1).unwrap(),
        }
    );
    assert!(fn64_abi::next_vi_deadline().is_some_and(|next| next > first));
}

#[test]
fn explicit_c_bridge_registers_sections_and_section_locals_without_c_bridge_feature() {
    extern "C" fn synthetic_section_func(_rdram: *mut u8, _ctx: *mut fn64_abi::RecompContext) {
        std::hint::black_box(1u32);
    }

    extern "C" fn synthetic_local_func(_rdram: *mut u8, _ctx: *mut fn64_abi::RecompContext) {
        std::hint::black_box(2u32);
    }

    unsafe extern "C" fn register_all_sections() {
        fn64_register_func(
            0,
            0x1000,
            0x8000_0400,
            0x200,
            0x0,
            0x40,
            synthetic_section_func,
        );
    }

    unsafe extern "C" fn num_sections() -> usize {
        1
    }

    unsafe extern "C" fn register_section_local_funcs() {
        fn64_register_section_local_func(0, 0x8000_0480, synthetic_local_func);
    }

    let _ = fn64_abi::teardown_and_reset_session();
    // SAFETY: every function pointer above is a distinct static Rust `extern "C"`
    // item valid for the process lifetime and invokes the callbacks synchronously.
    let registration = unsafe {
        register_linked_sections_with(LinkedCBridge {
            register_all_sections,
            num_sections,
            register_section_local_funcs,
        })
    };

    assert_eq!(registration.reported_count(), 1);
    assert_eq!(registration.sections().len(), 1);
    assert_eq!(registration.sections()[0].source_index, 0);
    assert_eq!(registration.sections()[0].rom_addr, 0x1000);
    assert_eq!(registration.sections()[0].ram_addr, 0x8000_0400);
    assert_eq!(registration.sections()[0].size, 0x200);
    assert_eq!(registration.sections()[0].function_count, 1);
    assert!(registration.registry_index(0).is_some());
    assert_eq!(registration.section_local_count(), 1);
    let _ = fn64_abi::teardown_and_reset_session();
}
