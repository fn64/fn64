//! Zero-perturbation `SimulationStateDigest` proof (census OFF vs ON) and
//! Experiment E2 (GPU readback perturbation at capture across SI, raw SP, CPU,
//! and PI consumers under all five R3 §13.3 timelines).

use super::*;
use crate::synthetic_kernel::synthetic_kernel;
use crate::{on_session_thread, StartOptions, GUEST_RDRAM_LEN};
use fn64_abi::save_moment_census::{
    self, CommandKind, CommandWaitOutcome,
};
use fn64_render::RenderBackend as _;
use fn64_runtime::{
    CacheModel, ContInput, ControllerInputSource, ControllerPollOrdinal, ControllerPort,
    ControllerPortSet, InMemorySaveStorage, InputBundle, InputPollRequest, InputSourceError,
    NetplaySessionId, RdramAddr, SaveType, SimulationStateDigest,
};

struct NeutralInputSource;
impl ControllerInputSource for NeutralInputSource {
    fn take_for_poll(
        &mut self,
        request: InputPollRequest,
    ) -> Result<InputBundle, InputSourceError> {
        Ok(InputBundle::try_new(
            request.session,
            request.poll_ordinal,
            request
                .ports
                .iter()
                .map(|port| (port, ContInput::default())),
        )
        .expect("neutral input bundle"))
    }
}

fn boot_synthetic_with_readback_mode(mode: fn64_render_wgpu::DpcReadbackMode) {
    let prepared = synthetic_kernel();
    let tv_type = prepared.tv_type();
    let installed = prepared.install();
    crate::configure_interactive_observation();
    fn64_abi::set_audio_task_lle_accuracy();
    fn64_abi::set_cartridge_save(
        fn64_abi::CartridgeSaveType::SramBanked,
        Box::new(InMemorySaveStorage::for_device(SaveType::SramBanked)),
    );
    installed.bind_flash_handle();

    let knobs = fn64_render_wgpu::WgpuKnobs {
        dpc_readback_mode: mode,
        ..fn64_render_wgpu::WgpuKnobs::default()
    };
    let (mut backend, session) =
        fn64_render_wgpu::WgpuBackend::try_new_with_knobs(&knobs).expect("GPU adapter");
    backend
        .presentation_geometry_control()
        .set_vi_edge_blanking(false);
    backend
        .enable_presented_post_vi_field_delivery()
        .expect("post-VI delivery");
    backend
        .create(&fn64_render::RenderConfig::for_tv(320, 240, tv_type))
        .expect("create renderer");
    fn64_abi::set_threaded_render_backend(Box::new(backend), GUEST_RDRAM_LEN);
    fn64_abi::set_raw_dpc_session(session);
    installed
        .start(StartOptions {
            caches: CacheModel::Coherent,
            ..StartOptions::default()
        })
        .expect("start");
}

fn step_one_field() {
    let vi_interrupts = || fn64_abi::device_trace_summary().vi_interrupts;
    let start = vi_interrupts();
    while vi_interrupts() == start {
        if !fn64_abi::run_one_step() {
            let next = fn64_abi::next_device_deadline().expect("VI armed");
            fn64_abi::advance_virtual_time(next.max(fn64_abi::sim_time()));
        }
    }
}

fn settle_to_digest() -> SimulationStateDigest {
    let ports = ControllerPortSet::from_ports([ControllerPort::ALL[0]]);
    let session = NetplaySessionId::from_bytes([1; 16]);
    for _ in 0..5_000 {
        let _guard = fn64_abi::AuthoritativeControllerInput::install(
            Box::new(NeutralInputSource),
            session,
            ports,
            ControllerPollOrdinal::ZERO,
        )
        .expect("install neutral input gate for digest");
        match fn64_abi::simulation_state_digest() {
            Ok(digest) => return digest,
            Err(
                fn64_abi::SimulationStateDigestError::RendererInFlight
                | fn64_abi::SimulationStateDigestError::RspInFlight
                | fn64_abi::SimulationStateDigestError::UncommittedBoundary,
            ) => {
                drop(_guard);
                if !fn64_abi::run_one_step() {
                    let next = fn64_abi::next_device_deadline().expect("next deadline");
                    fn64_abi::advance_virtual_time(next.max(fn64_abi::sim_time()));
                }
            }
            Err(other) => panic!("unexpected SimulationStateDigestError: {other}"),
        }
    }
    panic!("session did not reach a digestable boundary within 5000 steps");
}

#[test]
fn save_moment_census_changes_zero_guest_state_off_vs_on() {
    let run = |arm_census: bool| -> (Vec<SimulationStateDigest>, Option<save_moment_census::CensusSummary>) {
        on_session_thread(move || {
            save_moment_census::set_enabled(arm_census);
            boot_synthetic_with_readback_mode(fn64_render_wgpu::DpcReadbackMode::MaterializeHostDigest);
            let mut digests = Vec::new();
            for field in 1..=24 {
                if arm_census && field % 4 == 0 {
                    let kind = if field % 8 == 0 {
                        CommandKind::LiveLoadUndo
                    } else {
                        CommandKind::Save
                    };
                    let _ = save_moment_census::begin_command_probe(kind, 600);
                }
                step_one_field();
                if matches!(field, 4 | 10 | 16 | 24) {
                    digests.push(settle_to_digest());
                }
            }
            let report = arm_census.then(save_moment_census::summary);
            save_moment_census::set_enabled(false);
            (digests, report)
        })
    };

    let (digests_off, report_off) = run(false);
    let (digests_on, report_on) = run(true);
    assert!(report_off.is_none());
    assert_eq!(
        digests_off, digests_on,
        "FN64_SAVE_MOMENT_CENSUS must produce bit-identical SimulationStateDigest when ON vs OFF"
    );

    let summary = report_on.expect("census summary when ON");
    assert!(
        summary.opportunities_total >= 24,
        "expected >= 24 VI opportunities, got {}",
        summary.opportunities_total
    );
    assert!(summary.parks_total > 0);
    assert_eq!(summary.command_probes.len(), 6);
    assert!(
        summary
            .command_probes
            .iter()
            .any(|p| p.kind == CommandKind::Save && p.today.outcome == CommandWaitOutcome::CutReached),
        "expected at least one completed Save probe"
    );
    assert!(
        summary.command_probes.iter().any(|p| {
            p.kind == CommandKind::LiveLoadUndo && p.today.outcome == CommandWaitOutcome::CutReached
        }),
        "expected at least one completed LiveLoadUndo probe"
    );
}

/// R3 §13.3 Experiment E2:
/// Leave distinct bytes in backing RDRAM vs a deferred GPU-resident color target
/// over one 64-byte aligned region, then test all four normal guest consumers:
///   1. SI `DramToPif` transfer -> first PIF word
///   2. Raw SP `RdramToRsp` DMA -> first DMEM word
///   3. CPU read (through `sync_gpu_resident_rdram_range`) -> first RDRAM word
///   4. PI `FromRdram` DMA into SRAM -> first SRAM word
/// across all five timelines:
///   (1) never-saved, (2) capture-only, (3) failed capture (readback before abort),
///   (4) same-session restore, (5) fresh restore,
/// plus `SimulationStateDigest` comparison after SI/SP transfers.
#[test]
fn experiment_e2_gpu_readback_at_capture_perturbation_matrix() {
    const TARGET_ADDR: u32 = 0x0028_0000; // 64-byte aligned unused region inside 8 MiB RDRAM
    const DL_ADDR: u32 = 0x0029_0000;
    const WIDTH: u32 = 64;
    const HEIGHT: u32 = 16;
    // Distinct 32-bit big-endian patterns: backing RDRAM vs GPU FillRectangle color (RGBA5551).
    const BACKING_WORD: u32 = 0x1122_3344;
    const GPU_FILL_WORD: u32 = 0xF801_F801; // bright red pixels (0xF801 repeated)

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Timeline {
        NeverSaved,
        CaptureOnly,
        FailedCaptureAfterReadback,
        SameSessionRestore,
        FreshRestore,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Consumer {
        SiDramToPif,
        SpRdramToDmem,
        CpuRead,
        PiFromRdram,
    }

    fn setup_deferred_gpu_divergence() {
        boot_synthetic_with_readback_mode(fn64_render_wgpu::DpcReadbackMode::DeferredGpuResident);
        // Step a few fields so the session is running normally, then settle any
        // in-flight async DPC batch so we stand at a clean baseline.
        for _ in 0..3 {
            step_one_field();
        }
        let _ = settle_to_digest();

        // Write sentinel BACKING_WORD into the 64-byte-aligned target region in RDRAM.
        let backing_bytes: Vec<u8> = (0..(WIDTH * HEIGHT / 2))
            .flat_map(|_| BACKING_WORD.to_be_bytes())
            .collect();
        assert!(
            fn64_abi::recompiled::write_guest_physical(TARGET_ADDR, &backing_bytes),
            "write backing RDRAM"
        );

        // Submit a real raw-DPC FillRectangle targeting TARGET_ADDR (64x16 RGBA16)
        // with GPU_FILL_WORD + FullSync so WgpuBackend leaves TARGET_ADDR dirty on
        // the GPU while backing RDRAM still holds BACKING_WORD!
        let rdp_words: [u32; 12] = [
            (0x3fu32 << 24) | (2u32 << 19) | (WIDTH - 1),
            TARGET_ADDR,
            0x2du32 << 24,
            ((WIDTH * 4) << 12) | (HEIGHT * 4),
            (0x2fu32 << 24) | (3u32 << 20),
            0,
            0x37u32 << 24,
            GPU_FILL_WORD,
            (0x36u32 << 24) | (((WIDTH - 1) * 4) << 12) | ((HEIGHT - 1) * 4),
            0,
            0x29u32 << 24, // FullSync
            0,
        ];
        let dl_bytes: Vec<u8> = rdp_words.iter().flat_map(|w| w.to_be_bytes()).collect();
        assert!(
            fn64_abi::recompiled::write_guest_physical(DL_ADDR, &dl_bytes),
            "write display list"
        );

        // Dispatch via raw DPC MMIO START + END and advance until DPC retires.
        assert!(fn64_abi::write_live_device_mmio(
            0xFFFF_FFFF_A410_0000,
            DL_ADDR
        ));
        assert!(fn64_abi::write_live_device_mmio(
            0xFFFF_FFFF_A410_0004,
            DL_ADDR + dl_bytes.len() as u32
        ));
        // Advance past any retirement deadline so publication completes.
        let _ = settle_to_digest();

        // Precondition proof: backing RDRAM still has BACKING_WORD while GPU has
        // unresolved stale color target!
        let raw_backing = fn64_abi::with_registered_physical_rdram_read(|view| {
            view.read_u32(RdramAddr::from_offset(TARGET_ADDR))
        })
        .expect("read raw backing");
        assert_eq!(
            raw_backing, BACKING_WORD,
            "E2 precondition: DeferredGpuResident must leave backing RDRAM untouched before sync"
        );
        save_moment_census::set_enabled(true);
        let _ = fn64_abi::advance_virtual_time(fn64_abi::sim_time() + 10);
        let pre = save_moment_census::last_park_assessment().expect("precondition park");
        assert!(
            pre.detail.renderer_coherence.has_unresolved_gpu_targets(),
            "E2 precondition: WgpuBackend must report unresolved GPU target, got {:?}",
            pre.detail.renderer_coherence
        );
        save_moment_census::set_enabled(false);
    }

    fn execute_consumer(consumer: Consumer) -> (u32, SimulationStateDigest) {
        match consumer {
            Consumer::SiDramToPif => {
                // Issue raw SI DramToPif transfer from TARGET_ADDR (64 bytes -> PIF RAM).
                assert!(fn64_abi::write_live_device_mmio(
                    0xFFFF_FFFF_A480_0000,
                    TARGET_ADDR
                ));
                assert!(fn64_abi::write_live_device_mmio(
                    0xFFFF_FFFF_A480_0010,
                    0x1FC0_07C0
                ));
                let target = fn64_abi::sim_time() + 500_000;
                fn64_abi::advance_virtual_time(target);
                let snap = fn64_abi::device_evidence_snapshot();
                let pif_word = u32::from_be_bytes([
                    snap.pif_ram[0],
                    snap.pif_ram[1],
                    snap.pif_ram[2],
                    snap.pif_ram[3],
                ]);
                (pif_word, settle_to_digest())
            }
            Consumer::SpRdramToDmem => {
                // Issue raw SP DMA RdramToRsp (64 bytes from TARGET_ADDR into DMEM 0x0000).
                assert!(fn64_abi::write_live_device_mmio(
                    0xFFFF_FFFF_A404_0000,
                    0x0000
                ));
                assert!(fn64_abi::write_live_device_mmio(
                    0xFFFF_FFFF_A404_0004,
                    TARGET_ADDR
                ));
                assert!(fn64_abi::write_live_device_mmio(
                    0xFFFF_FFFF_A404_0008,
                    63 // 64 bytes
                ));
                let target = fn64_abi::sim_time() + 50_000;
                fn64_abi::advance_virtual_time(target);
                let snap = fn64_abi::device_evidence_snapshot();
                let dmem_word = u32::from_be_bytes([
                    snap.rsp_dmem[0],
                    snap.rsp_dmem[1],
                    snap.rsp_dmem[2],
                    snap.rsp_dmem[3],
                ]);
                (dmem_word, settle_to_digest())
            }
            Consumer::CpuRead => {
                // Normal guest CPU read path syncs overlapping GPU-resident range first.
                let range = fn64_render::ir::PhysicalRange::try_new(TARGET_ADDR, TARGET_ADDR + 64)
                    .expect("valid range");
                let _ = fn64_abi::sync_gpu_resident_rdram_range(range);
                let word = fn64_abi::with_registered_physical_rdram_read(|view| {
                    view.read_u32(RdramAddr::from_offset(TARGET_ADDR))
                })
                .expect("read CPU word");
                (word, settle_to_digest())
            }
            Consumer::PiFromRdram => {
                // Ensure any prior PI DMA has completed, then issue raw PI DMA
                // FromRdram into SRAM (0x0800_0000) which syncs overlapping GPU target.
                while fn64_abi::device_evidence_snapshot().pending_pi.is_some() {
                    let next = fn64_abi::next_device_deadline().expect("pending PI deadline");
                    fn64_abi::advance_virtual_time(next.max(fn64_abi::sim_time()));
                }
                assert!(fn64_abi::write_live_device_mmio(
                    0xFFFF_FFFF_A460_0000,
                    TARGET_ADDR
                ));
                assert!(fn64_abi::write_live_device_mmio(
                    0xFFFF_FFFF_A460_0004,
                    0x0800_0000
                ));
                assert!(fn64_abi::write_live_device_mmio(
                    0xFFFF_FFFF_A460_0008,
                    63 // PI_RD_LEN: RDRAM -> SRAM (64 bytes)
                ));
                while fn64_abi::device_evidence_snapshot().pending_pi.is_some() {
                    let next = fn64_abi::next_device_deadline().expect("PI FromRdram deadline");
                    fn64_abi::advance_virtual_time(next.max(fn64_abi::sim_time()));
                }
                let (cart_bytes, _) = fn64_abi::save_state::live_saves();
                let sram = cart_bytes.expect("SRAM backing");
                let word = u32::from_be_bytes([sram[0], sram[1], sram[2], sram[3]]);
                (word, settle_to_digest())
            }
        }
    }

    // Capture-only control assertion: calling `capture_session()` directly
    // materializes the deferred GPU target into backing RDRAM and clears
    // `has_unresolved_gpu_targets()` even before any guest consumer executes.
    let saved_blob: Vec<u8> = on_session_thread(|| {
        setup_deferred_gpu_divergence();
        let blob = capture_session().expect("capture E2 state");
        let after_backing = fn64_abi::with_registered_physical_rdram_read(|view| {
            view.read_u32(RdramAddr::from_offset(TARGET_ADDR))
        })
        .expect("read backing after capture");
        assert_eq!(
            after_backing, GPU_FILL_WORD,
            "E2 capture-only control: capture_session() must materialize GPU target into backing RDRAM"
        );
        save_moment_census::set_enabled(true);
        let _ = fn64_abi::advance_virtual_time(fn64_abi::sim_time() + 10);
        let post = save_moment_census::last_park_assessment().expect("post-capture park");
        assert!(
            !post.detail.renderer_coherence.has_unresolved_gpu_targets(),
            "E2 capture-only control: capture_session() clears unresolved GPU target state, got {:?}",
            post.detail.renderer_coherence
        );
        save_moment_census::set_enabled(false);
        blob
    });

    let run_cell = |timeline: Timeline, consumer: Consumer| -> (u32, SimulationStateDigest) {
        let blob = saved_blob.clone();
        on_session_thread(move || {
            match timeline {
                Timeline::NeverSaved => {
                    setup_deferred_gpu_divergence();
                }
                Timeline::CaptureOnly => {
                    setup_deferred_gpu_divergence();
                    let _ = capture_session().expect("capture-only");
                }
                Timeline::FailedCaptureAfterReadback => {
                    setup_deferred_gpu_divergence();
                    // Simulate today's capture calling renderer readback
                    // (`sync_all_gpu_resident_to_rdram`) and then aborting before commit.
                    let full = fn64_render::ir::PhysicalRange::try_new(
                        0,
                        GUEST_RDRAM_LEN as u32,
                    )
                    .unwrap();
                    let _ = fn64_abi::sync_gpu_resident_rdram_range(full);
                }
                Timeline::SameSessionRestore => {
                    setup_deferred_gpu_divergence();
                    let bytes = capture_session().expect("capture before same-session restore");
                    let loadable = LoadableState::decode(&bytes).expect("decode");
                    restore_session(loadable, |_| Ok::<(), SaveStateError>(())).expect("restore");
                }
                Timeline::FreshRestore => {
                    boot_synthetic_with_readback_mode(
                        fn64_render_wgpu::DpcReadbackMode::DeferredGpuResident,
                    );
                    step_one_field();
                    let _ = settle_to_digest();
                    let loadable = LoadableState::decode(&blob).expect("decode fresh");
                    restore_session(loadable, |_| Ok::<(), SaveStateError>(()))
                        .expect("fresh restore");
                }
            }
            execute_consumer(consumer)
        })
    };

    let timelines = [
        Timeline::NeverSaved,
        Timeline::CaptureOnly,
        Timeline::FailedCaptureAfterReadback,
        Timeline::SameSessionRestore,
        Timeline::FreshRestore,
    ];

    // 1. CPU read and PI FromRdram already synchronize GPU targets before reading:
    //    all 5 timelines observe GPU_FILL_WORD identically.
    for consumer in [Consumer::CpuRead, Consumer::PiFromRdram] {
        let results: Vec<(Timeline, u32)> = timelines
            .into_iter()
            .map(|tl| (tl, run_cell(tl, consumer).0))
            .collect();
        for (tl, word) in &results {
            assert_eq!(
                *word, GPU_FILL_WORD,
                "E2 {consumer:?} on {tl:?} must observe GPU_FILL_WORD (0x{GPU_FILL_WORD:08x}), got 0x{word:08x}"
            );
        }
    }

    // 2. SI DramToPif and raw SP RdramToDmem read backing RDRAM directly without
    //    synchronizing overlapping GPU targets. Today's capture readback mutates
    //    RDRAM and therefore PERTURBS both transfers AND SimulationStateDigest!
    for consumer in [Consumer::SiDramToPif, Consumer::SpRdramToDmem] {
        let (never_word, never_digest) = run_cell(Timeline::NeverSaved, consumer);
        let (cap_word, cap_digest) = run_cell(Timeline::CaptureOnly, consumer);
        let (fail_word, fail_digest) = run_cell(Timeline::FailedCaptureAfterReadback, consumer);
        let (same_word, same_digest) = run_cell(Timeline::SameSessionRestore, consumer);
        let (fresh_word, fresh_digest) = run_cell(Timeline::FreshRestore, consumer);

        assert_eq!(
            never_word, BACKING_WORD,
            "E2 {consumer:?} never-saved reads stale backing RDRAM (0x{BACKING_WORD:08x}), got 0x{never_word:08x}"
        );
        assert_eq!(
            cap_word, GPU_FILL_WORD,
            "E2 {consumer:?} capture-only observes readback-perturbed GPU bytes (0x{GPU_FILL_WORD:08x}), got 0x{cap_word:08x}"
        );
        assert_eq!(fail_word, GPU_FILL_WORD);
        assert_eq!(same_word, GPU_FILL_WORD);
        assert_eq!(fresh_word, GPU_FILL_WORD);

        assert_ne!(
            never_digest, cap_digest,
            "E2 {consumer:?}: capture readback perturbs SimulationStateDigest vs never-saved"
        );
        assert_ne!(never_digest, fail_digest);
        assert_ne!(never_digest, same_digest);
        assert_ne!(never_digest, fresh_digest);
    }
}
