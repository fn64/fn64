//! A real RSP FIFO kick, with the worker forced to finish on either side
//! of the RSP tail. All clocks below are device clocks.

use super::*;
use crate::task_dispatch::AFTER_PREFIX;
use fn64_runtime::{
    bounded_input_loopback, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
    NetplaySessionId, SimulationStateDigest,
};
use std::sync::mpsc;

use std::time::Duration;

pub(super) struct PrefixGate {
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
    finished: mpsc::Sender<()>,
}

impl PrefixGate {
    pub(super) fn run(self, job: Box<dyn FnOnce() + Send>) {
        self.entered.send(()).unwrap();
        if self.release.recv().is_ok() {
            job();
            let _ = self.finished.send(());
        }
    }
}

thread_local! {
    pub(super) static PREFIX_GATE: std::cell::Cell<Option<PrefixGate>> = const { std::cell::Cell::new(None) };
}

const FIFO: u32 = 0x4400;
const DEPTH: u32 = 0x9000;
const Z_PIXEL: u32 = DEPTH + 4 * 2;

#[derive(Debug, PartialEq, Eq)]
struct Observation {
    device: Vec<fn64_runtime::DeviceEvidenceSnapshot>,
    fields: Vec<Vec<u8>>,
    memory: Vec<u8>,
    pending_digest: SimulationStateDigest,
    retired_digest: SimulationStateDigest,
    tmem: Vec<Vec<Option<u8>>>,
    commands: Vec<crate::RspRdpObservationEvent>,
    timing: Vec<crate::RenderBatchMemberTimingObservation>,
}

#[derive(Clone, Copy)]
enum Tail {
    Private,
    DepthClear,
    #[cfg(feature = "recomp-rs")]
    PrivateWithCpuStore(u32),
    LateDma,
    LateEnd,
}

impl Tail {
    fn clears_depth(self) -> bool {
        match self {
            Self::DepthClear => true,
            #[cfg(feature = "recomp-rs")]
            Self::PrivateWithCpuStore(Z_PIXEL) => true,
            _ => false,
        }
    }
}

fn stage(rdram: &mut [u8], tail: Tail) {
    let mut words = vec![0; 3072];
    if tail.clears_depth() {
        words.extend([
            word(0x2d, 0),
            ((FILL_TARGET_WIDTH * 4) << 12) | (FILL_TARGET_HEIGHT * 4),
        ]);
        words.extend(fill_cycle_other_mode());
        words.extend([set_color_image_rgba16()[0], DEPTH]);
        words.extend(set_fill_color(0xfffc_fffc));
        words.extend(fill_rectangle(
            0,
            0,
            FILL_TARGET_WIDTH - 1,
            FILL_TARGET_HEIGHT - 1,
        ));
    }
    words.extend(fill_load_and_copy_texrect_words());
    let split = FIFO + words.len() as u32 * 4 - 8;
    if tail.clears_depth() {
        // One-cycle primitive depth update, following the renderer harness's
        // SetZImage / SetPrimDepth rectangle. Leave the first color pair intact.
        rdram[DEPTH as usize..][..FILL_TARGET_BYTES].fill(0xff);
        words.extend([word(0x3e, 0), DEPTH]);
        words.extend([word(SET_COMBINE, 0xff_ffff), 0xfffd_f6db]);
        words.extend([word(0x3a, 0), 0xf800_00ff]);
        words.extend([word(SET_OTHER_MODE, 0xf0), 0x0f0a_0034]);
        words.extend([word(0x2e, 0), 0x1000_0000]);
        words.extend(fill_rectangle(4, 0, 12, 2));
    }
    let prefix_end = FIFO + words.len() as u32 * 4;
    if tail.clears_depth() {
        // A farther green rectangle cannot replace the nearer red pixels.
        words.extend([word(0x3a, 0), 0x00f8_00ff]);
        words.extend([word(0x2e, 0), 0x4000_0000]);
        words.extend(fill_rectangle(4, 0, 12, 2));
    } else {
        words.extend(fill_cycle_other_mode());
        words.extend(set_fill_color(0x01c1_ff01));
        words.extend(fill_rectangle(1, 5, 8, 6));
    }
    words.extend([word(FULL_SYNC, 0), 0]);
    let end = FIFO + words.len() as u32 * 4;
    fn64_runtime::RdramViewMut::from_storage(rdram)
        .write_logical_bytes(RdramAddr::from_offset(FIFO), &words_to_be_bytes(&words));

    // The first END cuts the texture rectangle in two. Its LoadBlock
    // completes before the SP DMA poisons the texture.
    let mut program = vec![
        addiu_zero(2, FIFO),
        mtc0(2, 8),
        addiu_zero(3, split),
        mtc0(3, 9),
    ];
    let dma = [
        addiu_zero(5, 0x300),
        mtc0(5, 0),
        addiu_zero(6, TEXTURE_SOURCE_ADDR),
        mtc0(6, 1),
        addiu_zero(7, 127),
        mtc0(7, 3),
    ];
    let finish = [addiu_zero(3, prefix_end), mtc0(3, 9)];
    if !matches!(tail, Tail::LateEnd) {
        program.extend(finish);
    }
    if matches!(tail, Tail::LateDma) {
        // The provisional snapshot now differs from command completion.
        program.extend(dma);
    }
    program.extend([
        0x3c08_0001, // lui t0,1
        0x2508_ffff, // addiu t0,t0,-1
        0x1500_fffe, // bne t0,zero,-2
        0,
    ]);
    if matches!(tail, Tail::LateEnd) {
        program.extend(finish);
    }
    if !matches!(tail, Tail::LateDma) {
        program.extend(dma);
    }
    program.extend([addiu_zero(3, end), mtc0(3, 9)]);
    program.push(0x0d);
    with_host(|host| {
        host.runtime_rdram = rdram.as_mut_ptr();
        host.runtime_rdram_len = rdram.len();
        let memory = host.device_fabric.rsp_memory_mut();
        memory
            .write_bytes(
                fn64_runtime::RspMemAddr::from_parts(fn64_runtime::RspMemoryBank::Dmem, 0x300),
                &[0xa5; 128],
            )
            .unwrap();
        write_imem_program(memory, &program);
    });
}

fn run(tail: Tail, baseline: bool, fast: bool) -> Observation {
    std::thread::spawn(move || {
        crate::load_rom(Vec::new());
        crate::set_render_batch_observation_enabled(true);

        let mut rdram = rdram_with_texture_source();
        make_texrect_s_probe_visible(&mut rdram);
        let poison = poison_fill_target(&mut rdram);
        let delivery = GatedDelivery::PostVi;
        let gate = register_gated_threaded_backend_with(
            rdram.len(),
            delivery,
            true,
            GatedBatchOutcome::Real,
        );
        stage(&mut rdram, tail);
        let session = NetplaySessionId::from_bytes([0x42; 16]);
        let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
        let (_ingress, source) = bounded_input_loopback(
            session,
            ports,
            std::num::NonZeroUsize::new(2).unwrap(),
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        let input = crate::AuthoritativeControllerInput::install(
            Box::new(source),
            session,
            ports,
            ControllerPollOrdinal::ZERO,
        )
        .unwrap();
        program_live_vi(FILL_TARGET_ADDR);
        crate::vi::arm_vi_retrace(VI_INTERVAL);
        let expected = !baseline && !matches!(tail, Tail::LateEnd);
        let (entered, start) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        if !baseline {
            PREFIX_GATE.set(Some(PrefixGate {
                entered,
                release: resume,
                finished,
            }));
        }
        let signal = release.clone();
        AFTER_PREFIX.set(Some(Box::new(move || {
            assert!(expected, "partial command reached the worker");
            start.recv_timeout(Duration::from_secs(10)).unwrap();
            if fast {
                signal.send(()).unwrap();
                done.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            assert_eq!(device_now(), 0);
            assert!(!dp_pending());
            assert!(with_host(|h| h
                .device_fabric
                .pending_dpc_submission()
                .is_none()));
            assert!(crate::copy_rsp_rdp_observations().is_empty());
        })));
        crate::pi::set_live_sp_pc(0);
        assert!(crate::pi::write_live_device_mmio(0xffff_ffff_a404_0010, 1));
        assert_eq!(AFTER_PREFIX.take().is_none(), expected);
        if expected && !fast {
            release.send(()).unwrap();
        }
        gate.entered.recv_timeout(Duration::from_secs(10)).unwrap();
        if fast {
            gate.release.send(()).unwrap();
            wait_for_batch_body(&gate);
        }
        assert!(rdram[TEXTURE_SOURCE_ADDR as usize..][..128]
            .iter()
            .all(|b| *b == 0xa5));
        let deadline = crate::task_dispatch::async_retirement_deadline()
            .unwrap()
            .get();
        assert!(with_host(|h| h.device_fabric.save_blocker().is_some()));
        let mut device = vec![crate::device_evidence_snapshot()];
        let command_busy = fn64_runtime::DPC_STATUS_CMD_BUSY;
        assert_ne!(device[0].guest.dpc_status & command_busy, 0);
        let first_edge = device[0]
            .scheduled_events
            .iter()
            .filter(|e| e.kind == fn64_runtime::ScheduledDeviceEventKind::DpcPublish)
            .map(|e| e.at.get())
            .min()
            .unwrap_or(deadline);
        assert_eq!(first_edge < deadline, tail.clears_depth());
        let mut fields = Vec::new();
        let forbidden = forbid_blocking_join("VI before first modeled publication");
        // Neither DMA source nor command storage is borrowed by the worker.
        rdram[FIFO as usize..][..128].fill(0xff);
        rdram[TEXTURE_SOURCE_ADDR as usize..][..128].fill(0xcc);
        for at in (VI_INTERVAL..first_edge).step_by(VI_INTERVAL as usize) {
            crate::advance_virtual_time(at);
            fields.push(take_delivered(delivery).unwrap().rgba);
            device.push(crate::device_evidence_snapshot());
            assert_eq!(read_fill_target_logical(&rdram), poison);
        }
        crate::advance_virtual_time(first_edge - 1);
        device.push(crate::device_evidence_snapshot());
        assert!(crate::task_dispatch::async_lle_render_pending());
        assert!(!dp_pending());
        let pending_digest = crate::simulation_state_digest().unwrap();
        forbidden.disarm();
        if !fast {
            let release = gate.release.clone();
            crate::task_dispatch::set_before_blocking_render_join_hook(move || {
                release.send(()).unwrap()
            });
        }
        #[cfg(feature = "recomp-rs")]
        if let Tail::PrivateWithCpuStore(target) = tail {
            let address = 0xffff_ffff_a000_0000 | u64::from(target);
            let mut cpu = fn64_cpu_runtime::Rdram::new(&mut rdram);
            assert_eq!(
                cpu.load_hu(address),
                if target == Z_PIXEL {
                    0xffff
                } else {
                    u16::from_be_bytes([poison[0], poison[1]])
                }
            );
            cpu.store_h(address, 0x7a09);
            assert_eq!(cpu.load_hu(address), 0x7a09);
            if target == Z_PIXEL {
                assert_ne!(cpu.load_hu(address + 2), 0xffff);
            } else {
                assert_eq!(cpu.load_hu(address + 2), 0x1085);
            }
            assert!(!crate::task_dispatch::clear_before_blocking_render_join_hook());
            assert!(crate::task_dispatch::async_lle_render_pending());
            assert!(!dp_pending());
            assert_ne!(
                with_host(|h| h.device_fabric.snapshot().dpc_status) & command_busy,
                0
            );
            device.push(crate::device_evidence_snapshot());
        }
        if first_edge < deadline {
            crate::advance_virtual_time(first_edge);
            assert!(!dp_pending());
            assert!(with_host(|h| h.device_fabric.save_blocker().is_some()));
            device.push(crate::device_evidence_snapshot());
            for at in (first_edge.div_ceil(VI_INTERVAL) * VI_INTERVAL..deadline)
                .step_by(VI_INTERVAL as usize)
            {
                crate::advance_virtual_time(at);
                fields.push(take_delivered(delivery).unwrap().rgba);
                device.push(crate::device_evidence_snapshot());
            }
            crate::advance_virtual_time(deadline - 1);
            assert!(!dp_pending());
        }
        assert!(fields.len() >= 2);
        crate::advance_virtual_time(deadline);
        #[cfg(feature = "recomp-rs")]
        if let Tail::PrivateWithCpuStore(target) = tail {
            assert_eq!(
                fn64_runtime::RdramView::from_storage(&rdram)
                    .read_u16(RdramAddr::from_offset(target)),
                0x7a09
            );
        }
        assert!(!crate::task_dispatch::clear_before_blocking_render_join_hook());
        assert!(dp_pending());
        assert_eq!(
            with_host(|host| host.device_fabric.snapshot().dpc_status) & command_busy,
            0
        );
        assert!(with_host(|h| h.device_fabric.save_blocker().is_none()));
        let retired_digest = crate::simulation_state_digest().unwrap();
        assert_ne!(pending_digest, retired_digest);
        assert_ne!(read_fill_target_logical(&rdram), poison);
        if tail.clears_depth() {
            assert_eq!(
                &read_fill_target_logical(&rdram)[8..12],
                &[0xf8, 1, 0xf8, 1]
            );
            assert_ne!(
                fn64_runtime::RdramView::from_storage(&rdram)
                    .read_u16(RdramAddr::from_offset(Z_PIXEL + 2)),
                0xffff
            );
        }
        device.push(crate::device_evidence_snapshot());
        crate::advance_virtual_time(deadline.div_ceil(VI_INTERVAL) * VI_INTERVAL);
        fields.push(take_delivered(delivery).unwrap().rgba);
        assert_ne!(fields.first(), fields.last());
        let tmem = gate.published_tmem.lock().unwrap().clone();
        assert_eq!(tmem.len(), 1);
        assert!(tmem[0].iter().flatten().any(|b| *b != 0));
        assert_tmem_came_from_initial_source(&tmem[0]);
        let mut batches = Vec::new();
        crate::drain_render_batch_observations(&mut batches);
        assert_eq!(batches.len(), 1);
        let timing = batches.pop().unwrap().members;
        assert_eq!(timing[0].dp_end_boundaries.len(), 3);
        let commands = crate::copy_rsp_rdp_observations();
        assert_eq!(commands.len(), 1);
        drop(input);
        teardown_gated();
        Observation {
            device,
            fields,
            memory: rdram,
            tmem,
            commands,
            timing,
            pending_digest,
            retired_digest,
        }
    })
    .join()
    .unwrap_or_else(|e| std::panic::resume_unwind(e))
}

#[test]
fn early_rdp_stream_matches_exit_batch_before_break_and_after_blocking_join() {
    for tail in [Tail::Private, Tail::DepthClear] {
        let reference = run(tail, true, false);
        for fast in [true, false] {
            assert!(
                run(tail, false, fast) == reference,
                "diverged with fast={fast}"
            );
        }
    }
}

#[test]
fn early_rdp_revalidates_mutated_sources_and_defers_partial_commands() {
    for tail in [Tail::LateDma, Tail::LateEnd] {
        assert!(run(tail, false, false) == run(tail, true, true));
    }
}

#[cfg(feature = "recomp-rs")]
#[test]
fn early_rdp_cpu_store_flushes_color_and_depth_without_moving_the_interrupt() {
    for target in [FILL_TARGET_ADDR, Z_PIXEL] {
        let tail = Tail::PrivateWithCpuStore(target);
        let reference = run(tail, true, false);
        for fast in [true, false] {
            assert!(run(tail, false, fast) == reference);
        }
    }
}
