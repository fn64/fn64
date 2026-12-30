//! End-to-end tests proving synthetic guest faults (unmodeled MMIO, device
//! faults, malformed raw RDP rejection, and wild HLE guest pointers) return
//! typed `GuestCrashReport` errors via `try_run_one_step` /
//! `try_advance_virtual_time` with zero Rust panics and zero double-panics in
//! `prepare_process_exit` / `teardown_and_reset_session`.

use std::cell::RefCell;

use fn64_abi::{
    boot_thread0, configure_tv_type, fn64_c_backedge, fn64_c_mmio_read_w, fn64_c_mmio_write_w,
    install_crash_panic_hook, load_rom, osGbpakGetStatus_recomp, osPfsInitPak_recomp,
    osRecvMesg_recomp, osVoiceInit_recomp, prepare_process_exit, session_crash,
    set_controller_port_state, set_render_backend, sim_time, teardown_and_reset_session,
    try_advance_virtual_time, try_run_one_step, try_run_to_idle, RecompContext,
};
use fn64_render::{
    DpFullSyncStatus, FrameStatus, NonRdpWrite16, NonRdpWrite16Disposition, OsTask,
    PresentRequest, RawDpcBackend, RenderBackend, RenderConfig, RenderError, SettingsSink,
    UcodeId,
};
use fn64_runtime::rdram::DEFAULT_RDRAM_SIZE;
use fn64_runtime::{PortState, RdramAddr, RdramPtr, TvType};

const BACKEDGE_YIELD_ITERS: u32 = 4096;

#[derive(Clone, Copy)]
enum FaultScenario {
    UnmodeledMmioRead,
    UnmodeledMmioWrite,
    InvalidDpcRange,
    UnsupportedPifControlDma,
    MalformedRawRdpStream,
    WildPointerOsRecvMesg,
    WildPointerOsPfsInitPak,
    WildPointerOsGbpakGetStatus,
    WildPointerOsVoiceInit,
    HealthyYield,
}

thread_local! {
    static SCENARIO: RefCell<FaultScenario> = const { RefCell::new(FaultScenario::HealthyYield) };
}

fn sign_extend_kseg1(addr: u32) -> u64 {
    addr as i32 as i64 as u64
}

extern "C" fn scenario_entry(rdram: *mut u8, _ctx: *mut RecompContext) {
    let scenario = SCENARIO.with(|s| *s.borrow());
    match scenario {
        FaultScenario::UnmodeledMmioRead => {
            let _ = fn64_c_mmio_read_w(sign_extend_kseg1(0xA450_00FF));
            unreachable!("unmodeled MMIO read must park the guest coroutine");
        }
        FaultScenario::UnmodeledMmioWrite => {
            fn64_c_mmio_write_w(sign_extend_kseg1(0xA450_00FF), 0x1234_5678);
            unreachable!("unmodeled MMIO write must park the guest coroutine");
        }
        FaultScenario::InvalidDpcRange => {
            // Writing AI_DACRATE without an IPL-configured TV clock triggers
            // DeviceFault::AiClockUnconfigured inside write_live_device_mmio.
            fn64_c_mmio_write_w(sign_extend_kseg1(0xA450_0010), 0x0000_0100);
            unreachable!("AI_DACRATE DeviceFault must park the guest coroutine");
        }
        FaultScenario::UnsupportedPifControlDma => {
            // Send an unsupported VRU raw voice command (0x0A) on channel 0 via
            // SI DMA WR64B + RD64B so the fault fires inside
            // `try_advance_virtual_time` -> `execute_controller_pif`.
            let mut frame = [0u8; 64];
            frame[0] = 0x03; // tx = 3 (cmd + 2 args)
            frame[1] = 0x01; // rx = 1
            frame[2] = 0x0A; // unsupported raw Voice command
            frame[3] = 0x00;
            frame[4] = 0x00;
            frame[6] = 0xFE; // end of Joybus block
            frame[63] = 0x01; // PIF configure/execute
            let storage = unsafe { RdramPtr::from_storage_ptr(rdram) };
            for (i, &byte) in frame.iter().enumerate() {
                unsafe { storage.write_u8(RdramAddr::from_offset(0x2000 + i as u32), byte) };
            }
            fn64_c_mmio_write_w(sign_extend_kseg1(0xA480_0000), 0x0000_2000);
            fn64_c_mmio_write_w(sign_extend_kseg1(0xA480_0010), 0x1FC0_07C0);
            for _ in 0..BACKEDGE_YIELD_ITERS {
                fn64_c_backedge();
            }
            fn64_c_mmio_write_w(sign_extend_kseg1(0xA480_0000), 0x0000_2000);
            fn64_c_mmio_write_w(sign_extend_kseg1(0xA480_0004), 0x1FC0_07C0);
            for _ in 0..BACKEDGE_YIELD_ITERS {
                fn64_c_backedge();
            }
        }
        FaultScenario::MalformedRawRdpStream => {
            // Stage an 8-byte RDP command word (SYNC_FULL) in RDRAM; the rejecting
            // backend simulates a raw RDP decoder rejection.
            let storage = unsafe { RdramPtr::from_storage_ptr(rdram) };
            unsafe {
                storage.write_u32(RdramAddr::from_offset(0x2000), 0xE900_0000);
                storage.write_u32(RdramAddr::from_offset(0x2004), 0x0000_0000);
            }
            fn64_c_mmio_write_w(sign_extend_kseg1(0xA410_0000), 0x0000_2000);
            fn64_c_mmio_write_w(sign_extend_kseg1(0xA410_0004), 0x0000_2008);
            unreachable!("rejected raw RDP stream must park the guest coroutine");
        }
        FaultScenario::WildPointerOsRecvMesg => {
            let mut ctx = RecompContext::zeroed();
            ctx.r4 = 0xFFFF_FFFF_8000_1000; // queue
            ctx.r5 = 0xFFFF_FFFF_8090_0000; // beyond 8 MiB RDRAM
            ctx.r6 = 0; // OS_MESG_NOBLOCK
            unsafe { osRecvMesg_recomp(rdram, &mut ctx) };
            unreachable!("wild msg_out pointer must park the guest coroutine");
        }
        FaultScenario::WildPointerOsPfsInitPak => {
            let mut ctx = RecompContext::zeroed();
            ctx.r4 = 0xFFFF_FFFF_8000_1000;
            ctx.r5 = 0x0000_0000_DEAD_BEEF; // wild non-KSEG0 OSPfs*
            ctx.r6 = 0;
            unsafe { osPfsInitPak_recomp(rdram, &mut ctx) };
            unreachable!("wild OSPfs pointer must park the guest coroutine");
        }
        FaultScenario::WildPointerOsGbpakGetStatus => {
            let mut ctx = RecompContext::zeroed();
            ctx.r4 = 0x0000_0000_DEAD_BEEF; // wild non-KSEG0 OSPfs*
            ctx.r5 = 0xFFFF_FFFF_8000_1100;
            unsafe { osGbpakGetStatus_recomp(rdram, &mut ctx) };
            unreachable!("wild gbpak OSPfs pointer must park the guest coroutine");
        }
        FaultScenario::WildPointerOsVoiceInit => {
            let mut ctx = RecompContext::zeroed();
            ctx.r4 = 0xFFFF_FFFF_8000_1000;
            ctx.r5 = 0xFFFF_FFFF_8090_0000; // beyond 8 MiB RDRAM
            ctx.r6 = 0;
            unsafe { osVoiceInit_recomp(rdram, &mut ctx) };
            unreachable!("wild OSVoiceHandle pointer must park the guest coroutine");
        }
        FaultScenario::HealthyYield => {
            for _ in 0..BACKEDGE_YIELD_ITERS {
                fn64_c_backedge();
            }
        }
    }
}

struct RejectingRdpBackend;

impl RenderBackend for RejectingRdpBackend {
    fn create(&mut self, _config: &RenderConfig) -> Result<(), RenderError> {
        Ok(())
    }

    fn observe_non_rdp_write16(&mut self, _write: NonRdpWrite16) -> NonRdpWrite16Disposition {
        NonRdpWrite16Disposition::NoRustHiddenSidecar
    }

    fn process_task(
        &mut self,
        _rdram: &mut [u8],
        _rsp_memory: &mut fn64_runtime::RspMemory,
        _task: &OsTask,
        _output_addr: u32,
    ) -> Result<FrameStatus, RenderError> {
        Err(RenderError::Backend {
            backend: "rejecting-rdp-test",
            reason: "synthetic task rejection".to_owned(),
        })
    }

    fn last_dp_full_sync(&self) -> DpFullSyncStatus {
        DpFullSyncStatus::NotReached
    }

    fn present(&mut self, _request: PresentRequest<'_>) -> Result<(), RenderError> {
        Ok(())
    }

    fn resize(&mut self, _w: u32, _h: u32) {}

    fn supported_ucodes(&self) -> &[UcodeId] {
        &[]
    }
}

impl RawDpcBackend for RejectingRdpBackend {
    fn process_rdp_commands(
        &mut self,
        _rdram: &mut [u8],
        start: u32,
        end: u32,
        _output_addr: u32,
        _wait: bool,
    ) -> Result<FrameStatus, RenderError> {
        Err(RenderError::Backend {
            backend: "rejecting-rdp-test",
            reason: format!("synthetic malformed raw RDP stream [{start:#010x}, {end:#010x})"),
        })
    }
}

impl SettingsSink for RejectingRdpBackend {}

struct SessionFixture {
    rdram: Vec<u8>,
}

impl SessionFixture {
    fn boot(scenario: FaultScenario) -> Self {
        install_crash_panic_hook();
        let _ = teardown_and_reset_session();
        SCENARIO.with(|s| *s.borrow_mut() = scenario);
        let mut rom = vec![0x5Au8; 0x10_000];
        rom[0..4].copy_from_slice(&0x8037_1240u32.to_be_bytes());
        load_rom(rom);
        if !matches!(scenario, FaultScenario::InvalidDpcRange) {
            configure_tv_type(TvType::Ntsc);
        }
        set_controller_port_state(0, PortState::StandardControllerControllerPak);
        let mut rdram = vec![0u8; DEFAULT_RDRAM_SIZE];
        let mut backend = RejectingRdpBackend;
        backend
            .create(&RenderConfig::ntsc(320, 240))
            .expect("test backend create");
        set_render_backend(Box::new(backend), rdram.len());
        unsafe {
            boot_thread0(
                rdram.as_mut_ptr(),
                rdram.len(),
                scenario_entry,
                1,
                10,
            );
        }
        Self { rdram }
    }

    fn finish(self) {
        let _ = teardown_and_reset_session();
        drop(self.rdram);
    }
}

#[test]
fn unmodeled_mmio_read_and_write_return_recoverable_faults_without_panicking() {
    for (scenario, expected) in [
        (
            FaultScenario::UnmodeledMmioRead,
            "MmioSpace::read_w: unmodeled hardware register",
        ),
        (
            FaultScenario::UnmodeledMmioWrite,
            "MmioSpace::write_w: unmodeled hardware register",
        ),
    ] {
        let fixture = SessionFixture::boot(scenario);
        let report = try_run_to_idle().expect_err("unmodeled MMIO must return Err, never panic");
        assert!(report.message.contains(expected), "{report}");
        assert_eq!(session_crash().as_ref(), Some(&report));
        assert_eq!(
            try_advance_virtual_time(sim_time() + 1_000),
            Err(report.clone())
        );
        fixture.finish();
    }

    // Prove the next session runs cleanly after recovery.
    let clean = SessionFixture::boot(FaultScenario::HealthyYield);
    assert_eq!(try_run_one_step(), Ok(true));
    assert_eq!(session_crash(), None);
    clean.finish();
}

#[test]
fn device_faults_from_mmio_and_advance_return_recoverable_errors_without_panicking() {
    let fixture = SessionFixture::boot(FaultScenario::InvalidDpcRange);
    let report =
        try_run_to_idle().expect_err("AI_DACRATE without TV clock must return Err, never panic");
    assert!(
        report.message.contains("raw MMIO write failed")
            && report.message.contains("television clock"),
        "{report}"
    );
    fixture.finish();

    let fixture = SessionFixture::boot(FaultScenario::UnsupportedPifControlDma);
    set_controller_port_state(0, PortState::VoiceRecognitionUnit);
    // Run until the guest coroutine finishes queueing WR64B and yields at backedge.
    for _ in 0..8 {
        assert_eq!(try_run_one_step(), Ok(true));
        if fn64_abi::next_device_deadline().is_some() {
            break;
        }
    }
    assert!(
        try_advance_virtual_time(sim_time() + 200_000).is_ok(),
        "WR64B completes cleanly"
    );
    for _ in 0..8 {
        assert_eq!(try_run_one_step(), Ok(true));
        if fn64_abi::next_device_deadline().is_some() {
            break;
        }
    }
    let report = try_advance_virtual_time(sim_time() + 200_000)
        .expect_err("unsupported VRU raw voice command at advance must return Err, never panic");
    assert!(
        report.message.contains("SI PIF Voice command 0x0a"),
        "{report}"
    );
    assert_eq!(session_crash().as_ref(), Some(&report));
    assert_eq!(try_run_one_step(), Err(report));
    fixture.finish();
}

#[test]
fn malformed_raw_rdp_stream_returns_recoverable_fault_without_panicking() {
    let fixture = SessionFixture::boot(FaultScenario::MalformedRawRdpStream);
    let report =
        try_run_to_idle().expect_err("rejected raw RDP stream must return Err, never panic");
    assert!(
        report
            .message
            .contains("synthetic malformed raw RDP stream"),
        "{report}"
    );
    assert_eq!(session_crash().as_ref(), Some(&report));
    fixture.finish();
}

#[test]
fn wild_guest_pointers_in_hle_shims_return_recoverable_faults_without_oob_access() {
    for scenario in [
        FaultScenario::WildPointerOsRecvMesg,
        FaultScenario::WildPointerOsPfsInitPak,
        FaultScenario::WildPointerOsGbpakGetStatus,
        FaultScenario::WildPointerOsVoiceInit,
    ] {
        let fixture = SessionFixture::boot(scenario);
        if matches!(scenario, FaultScenario::WildPointerOsVoiceInit) {
            set_controller_port_state(0, PortState::VoiceRecognitionUnit);
        }
        let report = try_run_to_idle()
            .expect_err("wild guest pointer in HLE shim must return Err, never access OOB memory");
        assert!(
            report.message.contains("outside KSEG0/KSEG1")
                || report.message.contains("exceeds RDRAM"),
            "{report}"
        );
        fixture.finish();
    }
}

#[test]
fn prepare_process_exit_succeeds_cleanly_after_recoverable_guest_fault() {
    // Run on a dedicated thread because `prepare_process_exit` is terminal for
    // the calling thread's TLS executor slot.
    let summary = std::thread::spawn(|| {
        let fixture = SessionFixture::boot(FaultScenario::UnmodeledMmioRead);
        let report = try_run_to_idle().expect_err("fault must be caught cleanly");
        assert!(report.message.contains("unmodeled hardware register"));
        let summary = prepare_process_exit();
        // Keep `rdram` alive past `prepare_process_exit`, then drop without
        // calling `teardown_and_reset_session` on an exited slot.
        std::mem::forget(fixture);
        summary
    })
    .join()
    .expect("prepare_process_exit must not double-panic after a caught guest fault");
    assert_eq!(summary.threads, 1);
}
