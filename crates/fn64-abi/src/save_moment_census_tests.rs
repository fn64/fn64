use super::*;
use crate::test_support::{install_test_present_rdram, process_lifetime_rdram};
use fn64_render::{
    FrameStatus, NonRdpWrite16, NonRdpWrite16Disposition, OsTask, PresentRequest,
    PresentedPostViField, PresentedPostViFieldAvailability, PresentedSourceFieldAvailability,
    RawDpcBackend, RenderBackend, RenderConfig, RenderError, RendererSaveCoherenceSnapshot,
    SettingsSink, UcodeId,
};
use fn64_runtime::{
    Cycles, DeviceFabric, DmaDirection, DpcSubmissionSource, EmulatedInstant, FixedPiTiming,
    InMemoryRom, InMemorySaveStorage, InterruptSource, MmioAddr, PiDeviceAddress, PiDma,
    PiDmaRequest, RcpTaskCompletionPlan, RdramAddr, RspMemory, SaveType, SiDmaKind, SiDmaRequest,
    TvType,
};
use std::sync::{Arc, Mutex};

const VI_INTERVAL: u64 = 1_562_500;

#[derive(Clone, Copy, Debug)]
enum TestPresentMode {
    PostVi,
    Unsupported,
}

struct ConfigurableTestBackend {
    mode: Arc<Mutex<TestPresentMode>>,
    coherence: Arc<Mutex<RendererSaveCoherenceSnapshot>>,
    pending_post_vi: Option<PresentedPostViField>,
}

impl ConfigurableTestBackend {
    fn new(mode: TestPresentMode) -> (
        Self,
        Arc<Mutex<TestPresentMode>>,
        Arc<Mutex<RendererSaveCoherenceSnapshot>>,
    ) {
        let mode = Arc::new(Mutex::new(mode));
        let coherence = Arc::new(Mutex::new(RendererSaveCoherenceSnapshot::default()));
        (
            Self {
                mode: Arc::clone(&mode),
                coherence: Arc::clone(&coherence),
                pending_post_vi: None,
            },
            mode,
            coherence,
        )
    }
}

impl RenderBackend for ConfigurableTestBackend {
    fn create(&mut self, _cfg: &RenderConfig) -> Result<(), RenderError> {
        Ok(())
    }

    fn observe_non_rdp_write16(&mut self, _write: NonRdpWrite16) -> NonRdpWrite16Disposition {
        NonRdpWrite16Disposition::NoRustHiddenSidecar
    }

    fn process_task(
        &mut self,
        _rdram: &mut [u8],
        _rsp_memory: &mut RspMemory,
        _task: &OsTask,
        _output_addr: u32,
    ) -> Result<FrameStatus, RenderError> {
        Ok(FrameStatus::Complete)
    }

    fn present(&mut self, request: PresentRequest<'_>) -> Result<(), RenderError> {
        let (presentation, _) = request.into_parts();
        self.pending_post_vi = match *self.mode.lock().unwrap() {
            TestPresentMode::PostVi => {
                let (w, h) = (640u32, 237u32);
                Some(PresentedPostViField::rgba8888(
                    presentation,
                    w,
                    h,
                    vec![0xaa; (w as usize) * (h as usize) * 4],
                )?)
            }
            TestPresentMode::Unsupported => None,
        };
        Ok(())
    }

    fn take_presented_source_field(&mut self) -> PresentedSourceFieldAvailability {
        PresentedSourceFieldAvailability::Unsupported
    }

    fn take_presented_post_vi_field(&mut self) -> PresentedPostViFieldAvailability {
        match self.pending_post_vi.take() {
            Some(field) => PresentedPostViFieldAvailability::Ready(field),
            None => PresentedPostViFieldAvailability::Unsupported,
        }
    }

    fn resize(&mut self, _w: u32, _h: u32) {}

    fn supported_ucodes(&self) -> &[UcodeId] {
        &[]
    }
}

impl RawDpcBackend for ConfigurableTestBackend {
    fn save_coherence_snapshot(&self) -> RendererSaveCoherenceSnapshot {
        *self.coherence.lock().unwrap()
    }
}

impl SettingsSink for ConfigurableTestBackend {}

fn make_fabric() -> DeviceFabric<InMemoryRom, FixedPiTiming> {
    let rom = InMemoryRom::new(vec![0u8; 0x10_0000]);
    let mut pi_dma = PiDma::new(rom);
    pi_dma.set_save(Box::new(InMemorySaveStorage::for_device(SaveType::Eeprom4k)));
    let mut fabric = DeviceFabric::new(pi_dma, FixedPiTiming(Cycles::new(100)));
    fabric.arm_vi(Cycles::new(VI_INTERVAL)).unwrap();
    fabric
}

fn setup_guest_kernel_session(
    mode: TestPresentMode,
) -> (
    Arc<Mutex<TestPresentMode>>,
    Arc<Mutex<RendererSaveCoherenceSnapshot>>,
) {
    let _ = crate::teardown_and_reset_session();
    let rdram = process_lifetime_rdram();
    crate::load_rom(vec![0u8; 0x10_0000]);
    crate::set_cartridge_save(
        crate::CartridgeSaveType::FlashRam,
        Box::new(InMemorySaveStorage::for_device(SaveType::FlashRam)),
    );
    // Register RDRAM and install a sole GuestKernel thread that yields cleanly
    // so eligibility holds, plus a configurable test renderer.
    unsafe { crate::register_process_rdram(rdram.as_mut_ptr(), rdram.len()) };
    let (backend, mode_handle, coherence_handle) = ConfigurableTestBackend::new(mode);
    crate::set_render_backend(Box::new(backend), rdram.len());
    with_host(|host| {
        // Program standard 320x240 16-bit NTSC VI scanout registers so
        // PresentedPostViField extent validation matches live VI registers.
        for (offset, value) in [
            (0x00u32, 0x3202u32),
            (0x04, 0x0020_0000),
            (0x08, 320),
            (0x0c, 2),
            (0x14, 0x03e5_2239),
            (0x18, 0x20d),
            (0x1c, 0xc15),
            (0x20, 0x0c15_0c15),
            (0x24, 0x006c_02ec),
            (0x28, 0x0025_01ff),
            (0x2c, 0x000e_0204),
            (0x30, 0x200),
            (0x34, 0x400),
        ] {
            let _ = host
                .device_fabric
                .write_mmio(MmioAddr::new(0xA440_0000 + offset), value)
                .unwrap();
        }
        host.device_fabric.arm_vi(Cycles::new(VI_INTERVAL)).unwrap();
        host.device_fabric.write_sp_status(0x2); // SET_HALT
    });
    (mode_handle, coherence_handle)
}

#[test]
fn b0_env_flag_defaults_off_and_parses_strict_truthy_values() {
    let name = "SAVE_MOMENT_CENSUS_SELF_TEST_FLAG";
    std::env::remove_var(name);
    assert!(!env_flag(name));
    for off in ["", "0", "false", "no", "off", "maybe"] {
        std::env::set_var(name, off);
        assert!(!env_flag(name), "{off:?} must be off");
    }
    for on in ["1", "true", "TRUE", " yes ", "on"] {
        std::env::set_var(name, on);
        assert!(env_flag(name), "{on:?} must be on");
    }
    std::env::remove_var(name);
}

#[test]
fn b0_fabric_quiet_snapshot_never_mutates_sp_semaphore() {
    let mut fabric = make_fabric();
    assert!(!fabric.evidence_snapshot().sp_semaphore);
    let _ = fabric.quiet_snapshot();
    assert!(
        !fabric.evidence_snapshot().sp_semaphore,
        "quiet_snapshot must read SP_SEMAPHORE directly without setting it"
    );
    // Contrast: a guest MMIO read sets SP_SEMAPHORE to true.
    assert_eq!(fabric.read_mmio(MmioAddr::new(0xA404_001C)).unwrap(), 0);
    assert!(fabric.evidence_snapshot().sp_semaphore);
}

#[test]
fn b0_q_dp_covers_d1_end_below_start_d2_frozen_d3_stalled_and_d7_discarded_tail() {
    let mut fabric = make_fabric();
    // Initially idle: current == end == 0.
    let snap = fabric.quiet_snapshot();
    assert!(!fabric_quiet_flags(&snap).contains(QuietFlags::Q_DP));
    assert!(!snap.dpc_discarded_tail);

    // D1: END written at or below effective START on an idle RDP runs nothing
    // and leaves current >= end (quiet) while preserving START_VALID / FREEZE.
    let _ = fabric
        .write_mmio(MmioAddr::new(0xA410_0000), 0x200)
        .unwrap(); // START = 0x200 (sets START_VALID)
    let _ = fabric
        .write_mmio(MmioAddr::new(0xA410_0004), 0x100)
        .unwrap(); // END = 0x100 <= START => current = 0x200, end = 0x100
    let snap_d1 = fabric.quiet_snapshot();
    assert_eq!(snap_d1.dpc_current, 0x200);
    assert_eq!(snap_d1.dpc_end, 0x100);
    assert!(!snap_d1.dpc_current_below_end);
    assert!(!fabric_quiet_flags(&snap_d1).contains(QuietFlags::Q_DP));

    // D2: Frozen work (FREEZE set, START=0x100, END=0x200) leaves current < end => Q-DP busy.
    let _ = fabric
        .write_mmio(MmioAddr::new(0xA410_000C), 0x08) // SET_FREEZE
        .unwrap();
    let _ = fabric
        .write_mmio(MmioAddr::new(0xA410_0000), 0x100)
        .unwrap();
    let _ = fabric
        .write_mmio(MmioAddr::new(0xA410_0004), 0x200)
        .unwrap();
    let snap_d2 = fabric.quiet_snapshot();
    assert!(snap_d2.dpc_frozen);
    assert!(snap_d2.dpc_current_below_end);
    assert!(!snap_d2.dpc_discarded_tail);
    assert!(fabric_quiet_flags(&snap_d2).contains(QuietFlags::Q_DP));

    // Thaw (CLR_FREEZE) starts pending_dpc => still Q-DP busy; committing restores current == end => quiet!
    let eff = fabric.write_mmio(MmioAddr::new(0xA410_000C), 0x04).unwrap();
    let sub = match eff {
        fn64_runtime::DeviceMmioWriteEffect::DpcSubmissionRequested { submission, .. } => submission,
        other => panic!("expected DpcSubmissionRequested on thaw, got {other:?}"),
    };
    assert!(fabric.quiet_snapshot().pending_dpc);
    assert!(fabric_quiet_flags(&fabric.quiet_snapshot()).contains(QuietFlags::Q_DP));
    fabric.commit_dpc_submission(sub.token).unwrap();
    assert!(!fabric_quiet_flags(&fabric.quiet_snapshot()).contains(QuietFlags::Q_DP));

    // D3: Retained partial tail (stalled_dpc) => Q-DP busy.
    let sub2 = fabric
        .request_dpc_submission(DpcSubmissionSource::Rdram, 0x300, 0x308)
        .unwrap()
        .unwrap();
    fabric
        .park_dpc_submission(sub2.token, 0x300, 0x308, 16, vec![0x0800_0000, 0])
        .unwrap();
    let snap_d3 = fabric.quiet_snapshot();
    assert!(snap_d3.stalled_dpc);
    assert!(snap_d3.dpc_current_below_end);
    assert!(fabric_quiet_flags(&snap_d3).contains(QuietFlags::Q_DP));

    // D7 check on HEAD: writing START alone when !stalled_dpc_can_resume()
    // abandons the tail AND advances current = end in HEAD's fabric_ops.rs,
    // leaving no orphaned current < end!
    let _ = fabric
        .write_mmio(MmioAddr::new(0xA410_0000), 0x400)
        .unwrap();
    let snap_after_start = fabric.quiet_snapshot();
    assert!(!snap_after_start.stalled_dpc);
    assert_eq!(snap_after_start.dpc_current, snap_after_start.dpc_end);
    assert!(snap_after_start.dpc_start_valid);
    assert!(!snap_after_start.dpc_discarded_tail);
    assert!(!fabric_quiet_flags(&snap_after_start).contains(QuietFlags::Q_DP));

    // Redeemed DPC retirement still blocks Q-DP (unlike today's save_blocker,
    // which only blocks on unredeemed retirements).
    let sub3 = fabric
        .request_dpc_submission(DpcSubmissionSource::Rdram, 0x400, 0x408)
        .unwrap()
        .unwrap();
    let ticket = fabric
        .hand_off_dpc_batch_with_publications(
            sub3.token,
            Cycles::new(500),
            fn64_runtime::DpcRetirementCompletion::FullSync,
            &[],
        )
        .unwrap();
    fabric.commit_dpc_submission(sub3.token).unwrap();
    assert!(fabric.save_blocker().is_some());
    assert!(fabric_quiet_flags(&fabric.quiet_snapshot()).contains(QuietFlags::Q_DP));
    fabric.redeem_dpc_retirement(ticket).unwrap();
    // Today's save_blocker now passes, while R3 Q-DP STILL blocks until the
    // retirement event actually fires and drains the deque!
    assert_eq!(fabric.save_blocker(), None);
    let snap_redeemed = fabric.quiet_snapshot();
    assert_eq!(snap_redeemed.dpc_retirements_total, 1);
    assert_eq!(snap_redeemed.dpc_retirements_redeemed, 1);
    assert!(fabric_quiet_flags(&snap_redeemed).contains(QuietFlags::Q_DP));
    assert!(fabric_quiet_flags(&snap_redeemed).contains(QuietFlags::Q_EV));

    // Advance past retirement deadline => both Q-DP and Q-EV clear.
    let mut mem = fn64_runtime::rdram::Rdram::new(0x10_0000);
    let _ = fabric.advance_to(EmulatedInstant::new(fabric.now().get() + 500), &mut mem);
    let snap_done = fabric.quiet_snapshot();
    assert!(!fabric_quiet_flags(&snap_done).contains(QuietFlags::Q_DP));
    assert!(!fabric_quiet_flags(&snap_done).contains(QuietFlags::Q_EV));
}

#[test]
fn b0_q_sp_d4_halt_with_pending_token_blocks_until_completion_and_preserves_mi() {
    let mut fabric = make_fabric();
    let mut mem = fn64_runtime::rdram::Rdram::new(0x10_0000);

    // Start SP task with latency 200 cycles; HALT is clear and pending_sp is held.
    fabric
        .start_rcp_task_with_latency(RcpTaskCompletionPlan::SpOnly, Cycles::new(200))
        .unwrap();
    let snap_running = fabric.quiet_snapshot();
    assert_eq!(
        snap_running.sp_halt_wait,
        SpHaltWait::CompletesAt(EmulatedInstant::new(200))
    );
    assert!(fabric_quiet_flags(&snap_running).contains(QuietFlags::Q_SP));
    assert!(fabric_quiet_flags(&snap_running).contains(QuietFlags::Q_EV));

    // Advance to completion: pending_sp drains, MI SP pending stays raised,
    // and Q-SP + Q-EV both clear (pending MI level is allowed!).
    let _ = fabric.advance_to(EmulatedInstant::new(200), &mut mem);
    let snap_done = fabric.quiet_snapshot();
    assert_eq!(snap_done.sp_halt_wait, SpHaltWait::Halted);
    assert!(fabric.interrupt_pending(InterruptSource::Sp));
    assert!(!fabric_quiet_flags(&snap_done).contains(QuietFlags::Q_SP));
    assert!(!fabric_quiet_flags(&snap_done).contains(QuietFlags::Q_EV));

    // D4 CPU-halt path: starting a new task and issuing CPU SET_HALT cancels
    // pending_sp and leaves zero orphan Sp / SpSignal events.
    fabric
        .start_rcp_task_with_latency(RcpTaskCompletionPlan::SpOnly, Cycles::new(300))
        .unwrap();
    assert!(fabric_quiet_flags(&fabric.quiet_snapshot()).contains(QuietFlags::Q_SP));
    fabric.write_sp_status(0x2); // SET_HALT
    let snap_halted = fabric.quiet_snapshot();
    assert_eq!(snap_halted.sp_halt_wait, SpHaltWait::Halted);
    assert!(!snap_halted.pending_sp);
    assert!(!fabric_quiet_flags(&snap_halted).contains(QuietFlags::Q_SP));
    assert!(!fabric_quiet_flags(&snap_halted).contains(QuietFlags::Q_EV));
}

#[test]
fn b0_q_ev_accepts_timed_zero_len_and_dormant_ai_with_colliding_vi_token() {
    let mut fabric = make_fabric();
    let mut mem = fn64_runtime::rdram::Rdram::new(0x10_0000);

    // Configure AI clock via NTSC TV type + standard VI registers so both
    // tv_type and vi_field_interval are active (`arm_vi` clears tv_type).
    fabric.configure_tv_type(TvType::Ntsc).unwrap();
    for (offset, value) in [
        (0x00u32, 0x3202u32),
        (0x0c, 2),
        (0x18, 0x20d),
        (0x1c, 0xc15),
    ] {
        let _ = fabric
            .write_mmio(MmioAddr::new(0xA440_0000 + offset), value)
            .unwrap();
    }
    let vi_step = fabric.vi_field_interval().expect("VI armed from TV+regs").get();
    let _ = fabric
        .write_mmio(MmioAddr::new(0xA450_0010), 1104)
        .unwrap(); // AI_DACRATE
    let _ = fabric.write_mmio(MmioAddr::new(0xA450_0008), 0).unwrap(); // AI_CONTROL = 0
    let _ = fabric
        .write_mmio(MmioAddr::new(0xA450_0000), 0x1000)
        .unwrap(); // AI_DRAM_ADDR
    let _ = fabric
        .write_mmio(MmioAddr::new(0xA450_0004), 0x400)
        .unwrap(); // AI_LEN = 1024 bytes while CONTROL = 0 => dormant!

    // Advance across one VI field so the rescheduled VI event acquires the
    // exact sequence number that the dormant AI slot copied as its placeholder!
    let _ = fabric.advance_to(EmulatedInstant::new(vi_step), &mut mem);
    let snap_dormant = fabric.quiet_snapshot();
    assert!(snap_dormant.q_ev.ai_slot_dormant);
    assert!(
        snap_dormant.q_ev.is_quiet(),
        "dormant AI slot with placeholder token collision must pass Q-EV: {:?}",
        snap_dormant.q_ev
    );
    assert!(!fabric_quiet_flags(&snap_dormant).contains(QuietFlags::Q_EV));

    // Enabling CONTROL starts the dormant buffer as a timed AI slot => still passes Q-EV!
    let _ = fabric.write_mmio(MmioAddr::new(0xA450_0008), 1).unwrap();
    let snap_timed = fabric.quiet_snapshot();
    assert!(snap_timed.q_ev.ai_slot_timed);
    assert!(
        snap_timed.q_ev.is_quiet(),
        "timed AI slot must pass Q-EV: {:?}",
        snap_timed.q_ev
    );

    // Pausing CONTROL again transitions back to dormant with paused_remaining => still passes Q-EV!
    let _ = fabric.write_mmio(MmioAddr::new(0xA450_0008), 0).unwrap();
    let snap_paused = fabric.quiet_snapshot();
    assert!(snap_paused.q_ev.ai_slot_dormant);
    assert!(
        snap_paused.q_ev.is_quiet(),
        "paused AI slot must pass Q-EV: {:?}",
        snap_paused.q_ev
    );

    // Zero-length AI slot on an empty FIFO schedules a timed tick => passes Q-EV!
    let _ = fabric.write_mmio(MmioAddr::new(0xA450_0008), 1).unwrap();
    let _ = fabric.advance_to(EmulatedInstant::new(vi_step * 3), &mut mem);
    let _ = fabric.write_mmio(MmioAddr::new(0xA450_0008), 0).unwrap();
    let _ = fabric.write_mmio(MmioAddr::new(0xA450_0004), 0).unwrap(); // zero-length write
    let snap_zero = fabric.quiet_snapshot();
    assert!(
        snap_zero.q_ev.is_quiet(),
        "zero-length AI slot must pass Q-EV: {:?}",
        snap_zero.q_ev
    );
}

#[test]
fn b0_q_pi_cart_write_q_si_and_q_sp_dma_block_then_clear() {
    let mut fabric = make_fabric();
    let mut mem = fn64_runtime::rdram::Rdram::new(0x10_0000);

    // Unexpired PI bus latch (`cart_write`) blocks Q-PI; advancing past expiration clears it.
    fabric.post_cart_write(0xDEAD_BEEF, Cycles::ZERO);
    assert!(fabric_quiet_flags(&fabric.quiet_snapshot()).contains(QuietFlags::Q_PI));
    let _ = fabric.advance_to(EmulatedInstant::new(10_000), &mut mem);
    assert!(!fabric_quiet_flags(&fabric.quiet_snapshot()).contains(QuietFlags::Q_PI));

    // Pending PI DMA blocks Q-PI and Q-EV; completing clears both.
    fabric
        .start_pi_dma(PiDmaRequest {
            direction: DmaDirection::ToRdram,
            dram_addr: RdramAddr::from_offset(0x1000),
            device: PiDeviceAddress::RomOffset(0x1000),
            len: 64,
        })
        .unwrap();
    let pi_flags = fabric_quiet_flags(&fabric.quiet_snapshot());
    assert!(pi_flags.contains(QuietFlags::Q_PI));
    assert!(pi_flags.contains(QuietFlags::Q_EV));
    let _ = fabric.advance_to(EmulatedInstant::new(10_200), &mut mem);
    assert!(!fabric_quiet_flags(&fabric.quiet_snapshot()).contains(QuietFlags::Q_PI));

    // Pending SI DMA blocks Q-SI and Q-EV; completing clears both.
    fabric
        .start_si_dma(SiDmaRequest {
            kind: SiDmaKind::DramToPif,
            dram_addr: RdramAddr::from_offset(0x2000),
        })
        .unwrap();
    let si_flags = fabric_quiet_flags(&fabric.quiet_snapshot());
    assert!(si_flags.contains(QuietFlags::Q_SI));
    assert!(si_flags.contains(QuietFlags::Q_EV));
    let _ = fabric.advance_to(EmulatedInstant::new(200_000), &mut mem);
    assert!(!fabric_quiet_flags(&fabric.quiet_snapshot()).contains(QuietFlags::Q_SI));

    // Pending SP DMA blocks Q-SP and Q-EV; completing clears both.
    let _ = fabric.write_mmio(MmioAddr::new(0xA404_0000), 0).unwrap();
    let _ = fabric
        .write_mmio(MmioAddr::new(0xA404_0004), 0x3000)
        .unwrap();
    let _ = fabric.write_mmio(MmioAddr::new(0xA404_0008), 63).unwrap();
    let sp_flags = fabric_quiet_flags(&fabric.quiet_snapshot());
    assert!(sp_flags.contains(QuietFlags::Q_SP));
    assert!(sp_flags.contains(QuietFlags::Q_EV));
    let _ = fabric.advance_to(EmulatedInstant::new(210_000), &mut mem);
    assert!(!fabric_quiet_flags(&fabric.quiet_snapshot()).contains(QuietFlags::Q_SP));
}

#[test]
fn b0_capture_cut_k1_crossed_edges_k4_presentation_and_overshoot_delta() {
    let (mode, coherence) = setup_guest_kernel_session(TestPresentMode::PostVi);
    set_enabled(true);
    let first_vi = with_host(|h| h.device_fabric.next_vi_deadline().unwrap().get());

    // 1. Exact hit: advance straight to first_vi => delta == 0, qualifying PostVi.
    let adv1 = crate::advance_virtual_time(first_vi);
    assert_eq!(adv1.vi_retrace_ticks(), 1);
    let p1 = last_park_assessment().expect("park 1 recorded");
    assert_eq!(p1.overshoot_delta, Some(0));
    assert_eq!(
        p1.presentation_outcome,
        Some(PresentationOutcome::CommittedPostViField)
    );
    assert!(p1.cut.is_empty(), "cut should pass: {:?}", p1.cut.names());

    // 2. Overshoot: advance to first_vi + VI_INTERVAL + 137 => delta == 137.
    let adv2 = crate::advance_virtual_time(first_vi + VI_INTERVAL + 137);
    assert_eq!(adv2.vi_retrace_ticks(), 1);
    let p2 = last_park_assessment().expect("park 2 recorded");
    assert_eq!(p2.overshoot_delta, Some(137));
    assert!(p2.cut.is_empty());

    // 3. Multiple edges in one advance (3 VI edges crossed): first 2 are K1
    // crossed-edge misses; only the 3rd edge gets the park.
    let adv3 = crate::advance_virtual_time(first_vi + 4 * VI_INTERVAL + 42);
    assert_eq!(adv3.vi_retrace_ticks(), 3);
    let p3 = last_park_assessment().expect("park 3 recorded");
    assert_eq!(p3.overshoot_delta, Some(42));
    assert!(p3.cut.is_empty());

    // 4. Unsupported presentation fails K4.
    *mode.lock().unwrap() = TestPresentMode::Unsupported;
    let adv4 = crate::advance_virtual_time(first_vi + 5 * VI_INTERVAL);
    assert_eq!(adv4.vi_retrace_ticks(), 1);
    let p4 = last_park_assessment().expect("park 4 recorded");
    assert_eq!(
        p4.presentation_outcome,
        Some(PresentationOutcome::UnsupportedOnly)
    );
    assert!(p4.cut.contains(CutFlags::PRESENTATION_NOT_QUALIFYING));

    // 5. Already-drained slot does NOT fail K4 because outcome is recorded
    // inside present_render_backend before consumers drain.
    *mode.lock().unwrap() = TestPresentMode::PostVi;
    let adv5 = crate::advance_virtual_time(first_vi + 6 * VI_INTERVAL);
    assert_eq!(adv5.vi_retrace_ticks(), 1);
    let _drained = crate::vi::take_presented_post_vi_field();
    let p5 = last_park_assessment().expect("park 5 recorded");
    assert_eq!(
        p5.presentation_outcome,
        Some(PresentationOutcome::CommittedPostViField)
    );
    assert!(p5.cut.is_empty());

    // 6. Explicitly blanked field qualifies (CommittedBlankField).
    with_executor(|exec| {
        exec.vi_set_black(true);
        exec.deliver_vi_retrace();
    });
    let adv6 = crate::advance_virtual_time(first_vi + 7 * VI_INTERVAL);
    assert_eq!(adv6.vi_retrace_ticks(), 1);
    let p6 = last_park_assessment().expect("park 6 recorded");
    assert_eq!(
        p6.presentation_outcome,
        Some(PresentationOutcome::CommittedBlankField)
    );
    assert!(p6.cut.is_empty());
    with_executor(|exec| {
        exec.vi_set_black(false);
        exec.deliver_vi_retrace();
    });

    // 7. Unresolved GPU target sets Q_HOST_GPU_TARGETS while leaving
    // quiet_raw.without_gpu_targets() clear of Q-HOST!
    coherence.lock().unwrap().stale_color_targets = 2;
    let adv7 = crate::advance_virtual_time(first_vi + 8 * VI_INTERVAL);
    assert_eq!(adv7.vi_retrace_ticks(), 1);
    let p7 = last_park_assessment().expect("park 7 recorded");
    assert!(p7.quiet_raw.contains(QuietFlags::Q_HOST_GPU_TARGETS));
    assert!(!p7.quiet_raw.contains(QuietFlags::Q_HOST_INTR_OR_PUB));
    coherence.lock().unwrap().stale_color_targets = 0;

    // 8. Non-VI advance has NO_OPPORTUNITY_IN_STEP (K1).
    let adv8 = crate::advance_virtual_time(first_vi + 8 * VI_INTERVAL + 500);
    assert_eq!(adv8.vi_retrace_ticks(), 0);
    let p8 = last_park_assessment().expect("park 8 recorded");
    assert!(p8.cut.contains(CutFlags::NO_OPPORTUNITY_IN_STEP));

    let s = summary();
    assert_eq!(s.opportunities_total, 9);
    assert_eq!(s.opportunities_crossed_missed, 2);
    assert_eq!(s.opportunities_unsupported_present, 1);
    assert_eq!(s.opportunities_blank, 1);
    assert_eq!(s.exact_hits_delta_zero_all_vi_parks, 5);
    assert_eq!(s.overshoot_delta.max, 137);
    assert_eq!(s.unresolved_gpu_target_vi_parks, 1);

    set_enabled(false);
    let _ = crate::teardown_and_reset_session();
}

#[test]
fn b0_flash_matured_unsettled_projects_quiet_without_mutating_flash() {
    let (_mode, _coherence) = setup_guest_kernel_session(TestPresentMode::PostVi);
    set_enabled(true);
    let first_vi = with_host(|h| h.device_fabric.next_vi_deadline().unwrap().get());

    // Trigger a FlashRAM sector erase via the real ABI path so `host.flash.pending`
    // is populated with a real maturity deadline (`ready_at`).
    with_host(|host| {
        host.flash.set_pending_for_test(
            crate::save::FlashOperation::Erase {
                offset: 0,
                len: 0x400,
            },
            Cycles::new(first_vi + 500),
        );
    });

    // Before readiness: BOTH raw and projected Q-SAVE are busy.
    let _ = crate::advance_virtual_time(first_vi);
    let p_immature = last_park_assessment().expect("immature park");
    assert!(p_immature.quiet_raw.contains(QuietFlags::Q_SAVE));
    assert!(p_immature.quiet_projected.contains(QuietFlags::Q_SAVE));
    assert!(p_immature.detail.flash_pending_raw);
    assert!(!p_immature.detail.flash_would_settle_projected);
    assert_eq!(p_immature.detail.flash_cycles_to_ready, Some(500));

    // Past readiness without any ABI settle: raw Q-SAVE is STILL busy,
    // projected Q-SAVE is CLEAR, and `host.flash.pending` is UNTOUCHED!
    let _ = crate::advance_virtual_time(first_vi + VI_INTERVAL);
    let p_matured = last_park_assessment().expect("matured park");
    assert!(p_matured.quiet_raw.contains(QuietFlags::Q_SAVE));
    assert!(!p_matured.quiet_projected.contains(QuietFlags::Q_SAVE));
    assert!(p_matured.detail.flash_pending_raw);
    assert!(p_matured.detail.flash_would_settle_projected);
    assert_eq!(p_matured.detail.flash_cycles_to_ready, Some(0));
    assert!(
        with_host(|host| host.flash.pending_operation().is_some()),
        "census must NEVER settle flash on the observed session"
    );

    set_enabled(false);
    let _ = crate::teardown_and_reset_session();
}

#[test]
fn b0_rsp_missing_image_d6_blocks_q_sp_while_reset_is_quiet() {
    let (_mode, _coherence) = setup_guest_kernel_session(TestPresentMode::PostVi);
    set_enabled(true);
    let first_vi = with_host(|h| h.device_fabric.next_vi_deadline().unwrap().get());

    let _ = crate::advance_virtual_time(first_vi);
    let p_reset = last_park_assessment().expect("reset park");
    assert_eq!(p_reset.detail.rsp_interpreter, "Reset");
    assert!(!p_reset.quiet_raw.contains(QuietFlags::Q_SP));

    // Direct-IMEM HLE leaves HleCompatibilityUnavailable => blocks Q-SP (D6).
    with_host(|host| {
        host.rsp_interpreter_state =
            crate::task_dispatch::RspInterpreterStateEvidenceSnapshot::HleCompatibilityUnavailable {
                owner: crate::task_dispatch::RspInterpreterOwner::RawKick {
                    admission_generation: crate::task_dispatch::RspTaskAdmissionGeneration::new(
                        std::num::NonZeroU64::new(1).unwrap(),
                    ),
                },
            };
    });
    let _ = crate::advance_virtual_time(first_vi + VI_INTERVAL);
    let p_missing = last_park_assessment().expect("missing-image park");
    assert_eq!(p_missing.detail.rsp_interpreter, "HleCompatibilityUnavailable");
    assert!(p_missing.detail.rsp_interpreter_unsavable);
    assert!(p_missing.quiet_raw.contains(QuietFlags::Q_SP));
    assert_eq!(summary().rsp_missing_image_parks, 1);

    set_enabled(false);
    let _ = crate::teardown_and_reset_session();
}

#[test]
fn b0_vi_off_reports_vi_off_cut_flag_and_cos_triggers_evaluate_thresholds() {
    let _ = crate::teardown_and_reset_session();
    install_test_present_rdram();
    set_enabled(true);

    // VI off (no field interval configured): CutFlags::VI_OFF set.
    let _ = crate::advance_virtual_time(1000);
    let p_off = last_park_assessment().expect("vi-off park");
    assert!(p_off.cut.contains(CutFlags::VI_OFF));

    // Verify CoS trigger math directly.
    let clean_probe = CommandProbeRecord {
        id: 1,
        kind: CommandKind::Save,
        request_cycle: 0,
        request_vi_ordinal: 0,
        today: RuleWaitSample {
            outcome: CommandWaitOutcome::CutReached,
            steps_waited: 1,
            cycles_waited: 100,
            vi_opportunities_waited: 0,
            wall_ms_waited: 0.1,
            overshoot_delta: None,
            exact_hit: false,
        },
        quiet_any_strict_raw: RuleWaitSample {
            outcome: CommandWaitOutcome::CutReached,
            steps_waited: 2,
            cycles_waited: 200,
            vi_opportunities_waited: 0,
            wall_ms_waited: 0.2,
            overshoot_delta: None,
            exact_hit: false,
        },
        quiet_any_no_gpu_raw: RuleWaitSample {
            outcome: CommandWaitOutcome::CutReached,
            steps_waited: 2,
            cycles_waited: 200,
            vi_opportunities_waited: 0,
            wall_ms_waited: 0.2,
            overshoot_delta: None,
            exact_hit: false,
        },
        quiet_cut_strict_raw: RuleWaitSample {
            outcome: CommandWaitOutcome::CutReached,
            steps_waited: 10,
            cycles_waited: VI_INTERVAL,
            vi_opportunities_waited: 1,
            wall_ms_waited: 1.0,
            overshoot_delta: Some(40),
            exact_hit: false,
        },
        quiet_cut_no_gpu_raw: RuleWaitSample {
            outcome: CommandWaitOutcome::CutReached,
            steps_waited: 10,
            cycles_waited: VI_INTERVAL,
            vi_opportunities_waited: 1,
            wall_ms_waited: 1.0,
            overshoot_delta: Some(40),
            exact_hit: false,
        },
        quiet_cut_no_gpu_projected: RuleWaitSample {
            outcome: CommandWaitOutcome::CutReached,
            steps_waited: 10,
            cycles_waited: VI_INTERVAL,
            vi_opportunities_waited: 1,
            wall_ms_waited: 1.0,
            overshoot_delta: Some(40),
            exact_hit: false,
        },
    };
    let clean_triggers = evaluate_triggers(100, 50, 5, &[clean_probe.clone()], |p| {
        &p.quiet_cut_strict_raw
    });
    assert!(!clean_triggers.any_fired());

    // Trigger 1: gap >= 600.
    let t1 = evaluate_triggers(700, 1, 600, &[clean_probe.clone()], |p| {
        &p.quiet_cut_strict_raw
    });
    assert!(t1.no_cut_in_600_vi);
    assert!(!t1.p99_wait_over_60_vi);
    assert!(!t1.permanent_block);

    // Trigger 2: p99 wait > 60 (even on LiveLoadUndo alone).
    let mut slow_load = clean_probe;
    slow_load.kind = CommandKind::LiveLoadUndo;
    slow_load.quiet_cut_strict_raw.vi_opportunities_waited = 61;
    let t2 = evaluate_triggers(100, 10, 61, &[slow_load], |p| &p.quiet_cut_strict_raw);
    assert!(t2.p99_wait_over_60_vi);

    // Trigger 3: zero cuts across nonzero opportunities => permanent block.
    let t3 = evaluate_triggers(120, 0, 120, &[], |p| &p.quiet_cut_strict_raw);
    assert!(t3.permanent_block);

    set_enabled(false);
    let _ = crate::teardown_and_reset_session();
}

#[test]
fn b0_k5_no_gpu_used_set_blocks_reuse_when_strict_failed() {
    let make_assessment = |step_index: u64, ordinal: u64, quiet: QuietFlags| ParkAssessment {
        eligibility: EligibilityFlags::NONE,
        cut: CutFlags::NONE,
        quiet_raw: quiet,
        quiet_projected: quiet,
        opportunity_ordinal: Some(ordinal),
        opportunity_instant: Some(ordinal * VI_INTERVAL),
        presentation_outcome: Some(PresentationOutcome::CommittedPostViField),
        overshoot_delta: Some(0),
        detail: ParkDetail {
            step_index,
            park_kind: ParkKind::AdvanceVirtualTime,
            sim_time: ordinal * VI_INTERVAL,
            fabric_now: ordinal * VI_INTERVAL,
            final_target: ordinal * VI_INTERVAL,
            sp_halt_wait: SpHaltWait::Halted,
            lle_poll_wait: None,
            rsp_interpreter: "Reset",
            rsp_interpreter_unsavable: false,
            dpc_start: 0,
            dpc_current: 0,
            dpc_end: 0,
            dpc_frozen: false,
            dpc_start_valid: false,
            dpc_stalled: false,
            dpc_discarded_tail: false,
            dpc_retirements_total: 0,
            dpc_retirements_redeemed: 0,
            dpc_publications_total: 0,
            dpc_publications_redeemed: 0,
            dpc_async_batch_pending: false,
            dpc_hle_continuation_pending: false,
            flash_pending_raw: false,
            flash_cycles_to_ready: None,
            flash_would_settle_projected: false,
            eeprom_pending: false,
            renderer_present: true,
            renderer_worker_busy: false,
            renderer_coherence: RendererSaveCoherenceSnapshot::default(),
            today_save_blocker: None,
            today_load_blocker: None,
            today_late_capture_failure: None,
        },
    };

    set_enabled(true);

    // Opportunity #1 fails `strict_raw` due to `Q_HOST_GPU_TARGETS` while
    // passing and consuming `no_gpu_raw` and `no_gpu_projected`.
    let p1 = make_assessment(1, 1, QuietFlags::Q_HOST_GPU_TARGETS);
    assert!(!p1.passes_cut_strict_raw());
    assert!(p1.passes_cut_no_gpu_raw());
    assert!(p1.passes_cut_no_gpu_projected());

    CENSUS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.parks_total = 1;
        state.next_opportunity_ordinal = 2; // current_vi == 1
        state.used_cut_ordinals_no_gpu_raw.insert(1);
        state.used_cut_ordinals_no_gpu_projected.insert(1);
        state.last_assessment = Some(p1);
    });

    // Starting a command probe while still standing at VI #1 must NOT reuse
    // VI #1 for `no_gpu_raw` or `no_gpu_projected` at 0 VI wait, even though
    // `strict_raw` never used VI #1!
    let probe_id = begin_command_probe(CommandKind::Save, 600).expect("probe id");

    CENSUS.with(|cell| {
        let state = cell.borrow();
        assert_eq!(
            state.active_commands.len(),
            1,
            "probe must remain active instead of reusing already-consumed no_gpu cut at VI #1"
        );
        let active = &state.active_commands[0];
        assert!(
            active.quiet_cut_no_gpu_raw.is_none(),
            "K5 must forbid reusing an already-used no_gpu cut when strict failed"
        );
        assert!(
            active.quiet_cut_no_gpu_projected.is_none(),
            "K5 must forbid reusing an already-used no_gpu_projected cut when strict failed"
        );
        assert!(active.quiet_cut_strict_raw.is_none());
    });

    // Observing a new VI #2 (still `Q_HOST_GPU_TARGETS`) resolves `no_gpu_raw`
    // and `no_gpu_projected` at `vi_opportunities_waited == 1`, while
    // `strict_raw` remains waiting until VI #3 clears `Q_HOST_GPU_TARGETS`.
    let p2 = make_assessment(2, 2, QuietFlags::Q_HOST_GPU_TARGETS);
    let p3 = make_assessment(3, 3, QuietFlags::NONE);
    CENSUS.with(|cell| {
        let mut state = cell.borrow_mut();
        state.parks_total = 2;
        state.next_opportunity_ordinal = 3; // current_vi == 2
        let used_p2 = CutAlreadyUsed {
            strict_raw: state.used_cut_ordinals_strict_raw.contains(&2),
            no_gpu_raw: state.used_cut_ordinals_no_gpu_raw.contains(&2),
            no_gpu_projected: state.used_cut_ordinals_no_gpu_projected.contains(&2),
        };
        state.active_commands[0].observe_park(&p2, 2, used_p2);
        assert!(!state.active_commands[0].all_resolved());

        state.parks_total = 3;
        state.next_opportunity_ordinal = 4; // current_vi == 3
        let used_p3 = CutAlreadyUsed::default();
        let mut cmd = state.active_commands.pop().unwrap();
        cmd.observe_park(&p3, 3, used_p3);
        assert!(cmd.all_resolved());
        state.completed_commands.push(cmd.finish(3, 3 * VI_INTERVAL, 3));
    });

    let report = summary();
    let probe = report
        .command_probes
        .iter()
        .find(|p| p.id == probe_id)
        .expect("completed probe");
    assert_eq!(
        probe.quiet_cut_no_gpu_raw.outcome,
        CommandWaitOutcome::CutReached
    );
    assert_eq!(probe.quiet_cut_no_gpu_raw.vi_opportunities_waited, 1);
    assert_eq!(
        probe.quiet_cut_no_gpu_projected.outcome,
        CommandWaitOutcome::CutReached
    );
    assert_eq!(probe.quiet_cut_no_gpu_projected.vi_opportunities_waited, 1);
    assert_eq!(
        probe.quiet_cut_strict_raw.outcome,
        CommandWaitOutcome::CutReached
    );
    assert_eq!(probe.quiet_cut_strict_raw.vi_opportunities_waited, 2);

    set_enabled(false);
}
