use super::*;
use crate::{on_session_thread, synthetic_kernel::synthetic_kernel};
use fn64_abi::save_state::{self, SaveBlocker};
use fn64_render::RenderBackend;
use fn64_render_wgpu::{DpcReadbackMode, WgpuBackend, WgpuKnobs};
use fn64_runtime::{
    ControllerPollOrdinal as Poll, ControllerPort, ControllerPortSet, NetplaySessionId,
};

const SESSION: NetplaySessionId = NetplaySessionId::from_bytes([37; 16]);

fn ports() -> ControllerPortSet {
    ControllerPortSet::from_ports(ControllerPort::ALL)
}

fn renderer(mode: DpcReadbackMode) -> (WgpuBackend, fn64_render::RawDpcAbiSession) {
    let knobs = WgpuKnobs {
        dpc_readback_mode: mode,
        ..WgpuKnobs::default()
    };
    let (mut gpu, dpc) = WgpuBackend::try_new_with_knobs(&knobs).unwrap();
    gpu.enable_presented_post_vi_field_delivery().unwrap();
    gpu.create(&fn64_render::RenderConfig::for_tv(
        320,
        240,
        synthetic_kernel().tv_type(),
    ))
    .unwrap();
    (gpu, dpc)
}

// Extend the synthetic kernel's MI handler. On VI, stage the previous
// response into the motor, EEPROM and RDP fill commands. SI then DMAs the new pad
// response straight into the guest's next AI buffer.
fn install_poll_program() {
    use fn64_abi::recompiled::{read_guest_physical, write_guest_physical};
    let mut packet = [0u8; 64];
    packet[..3].copy_from_slice(&[1, 4, 1]);
    packet[7..12].copy_from_slice(&[35, 1, 3, 0xc0, 0x1b]);
    packet[47..51].copy_from_slice(&[10, 1, 5, 0]);
    packet[60] = 0xfe;
    packet[63] = 1;
    assert!(write_guest_physical(0x310000, &packet));
    let write_words = |addr, words: &[u32]| {
        let bytes: Vec<_> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
        assert!(write_guest_physical(addr, &bytes));
    };
    assert_eq!(
        read_guest_physical(0x4000, 8).unwrap(),
        [0x3c, 0x1a, 0xa4, 0x30, 0x8f, 0x54, 0, 8]
    );
    write_words(0x4000, &[0x0806_8000, 0]);
    write_words(
        0x1a0000,
        &[
            0x3c1a_a430,
            0x8f54_0008, // original lui k0,MI and lw s4,8(k0)
            0x329b_0008,
            0x1360_001a,
            0, // skip on non-VI
            0x3c13_a031,
            0x3c1a_a030,
            0x935b_0004,
            0xa27b_002b, // motor from pad
            0x935b_0003,
            0xa27b_0033, // EEPROM from pad
            0x341b_0001,
            0xa27b_003f, // PIF control
            0x935b_0003,
            0x001b_dac0,
            0x3c13_a018,
            0xae7b_0024, // SetFillColor
            0x3c1a_a480,
            0x3c1b_0031,
            0xaf5b_0000, // SI DRAM
            0x3c1b_1fc0,
            0x377b_07c0,
            0xaf5b_0010, // SI write
            0x8f53_0018,
            0x3273_0003,
            0x1660_fffd,
            0, // wait until idle
            0x3c13_0030,
            0xaf53_0000,
            0xaf5b_0004, // SI read
            0x0800_1002,
            0, // resume original handler
        ],
    );
}

fn boot() -> Rollback {
    let (gpu, dpc) = renderer(DpcReadbackMode::MaterializeHostDigest);
    let session = Rollback::start(
        synthetic_kernel().install(),
        gpu,
        dpc,
        SESSION,
        ports(),
        Some((
            fn64_abi::CartridgeSaveType::Eeprom4k,
            InMemorySaveStorage::new(512),
        )),
    )
    .unwrap();
    fn64_abi::set_controller_port_state(1, fn64_runtime::PortState::StandardControllerRumblePak);
    install_poll_program();
    session
}

fn pad(n: u64, port: Port) -> ContInput {
    ContInput {
        button: ((n as u16 + 1) * 0x101) ^ u16::from(port.wire_index()),
        stick_x: n as i8,
        stick_y: (n as i8).wrapping_neg(),
    }
}

fn ready(session: &mut Rollback, n: u64) {
    for port in ports().iter() {
        session.submit(Poll::new(n), port, pad(n, port)).unwrap();
    }
}

fn wait(session: &mut Rollback, n: u64) {
    for _ in 0..4 {
        match session.advance().unwrap() {
            Boundary::Waiting(poll) => {
                assert_eq!(poll, Poll::new(n));
                return;
            }
            Boundary::Field => (),
            other => panic!("unexpected {other:?}"),
        }
    }
    panic!(
        "guest did not request poll {n}: {:?}, PIF={:02x?}, handler={:02x?}",
        fn64_abi::device_trace_summary(),
        fn64_abi::device_evidence_snapshot().pif_ram,
        fn64_abi::recompiled::read_guest_physical(0x4000, 8)
    );
}

#[test]
fn rollback_keeps_manual_guard() {
    on_session_thread(|| {
        let mut session = boot();
        wait(&mut session, 0);
        assert_eq!(
            save_state::blocker(),
            Some(SaveBlocker::Unsupported("a netplay session is running"))
        );
        assert!(matches!(
            save_state::capture_detached(),
            Err(SaveStateError::Unsupported(_))
        ));
        let checkpoint = &mut session.ring[0].checkpoint;
        session.machine.capture(checkpoint).unwrap();
        let before = fn64_abi::sim_time();
        ready(&mut session, 0);
        assert_eq!(session.advance().unwrap(), Boundary::Committed(Poll::ZERO));
        let digest = fn64_abi::simulation_state_digest().unwrap();
        session
            .machine
            .restore(&session.ring[0].checkpoint)
            .unwrap();
        assert_eq!(
            fn64_abi::controller_input_wait().unwrap().ordinal,
            Poll::ZERO
        );
        assert_eq!(fn64_abi::sim_time(), before);
        session
            .machine
            .supply(session.ring[0].used.unwrap())
            .unwrap();
        fn64_abi::resume_held_controller_time_target();
        assert_eq!(fn64_abi::simulation_state_digest().unwrap(), digest);
    });
}

#[derive(Clone, Copy, Debug)]
enum Path {
    Never,
    Wrong,
    Capture,
    Fail,
    Late(u64),
}

#[derive(Default, PartialEq, Eq)]
struct Trace {
    digests: Vec<SimulationStateDigest>,
    audio: Vec<AudioEvent>,
    pcm: Vec<i16>,
    motors: Vec<bool>,
    saves: Vec<Vec<u8>>,
    frames: Vec<[u8; 32]>,
}

impl Trace {
    fn collect(&mut self, session: &mut Rollback) {
        session.drain_confirmed(|out| {
            assert_eq!(out.poll.get(), self.digests.len() as u64);
            self.digests.push(out.digest);
            self.audio.extend_from_slice(out.audio);
            self.pcm.extend_from_slice(out.pcm);
            if let Some(on) = out.rumble[1] {
                assert_ne!(self.motors.last(), Some(&on));
                self.motors.push(on);
            }
            if let Some(bytes) = out.cartridge {
                assert_ne!(self.saves.last().map(Vec::as_slice), Some(bytes));
                self.saves.push(bytes.to_vec());
            }
        });
        session.drain_confirmed(|_| panic!("duplicate publication"));
    }

    fn frame(&mut self) {
        use sha2::{Digest, Sha256};
        match fn64_abi::take_presented_post_vi_field() {
            Some(fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. }) => {
                self.frames.push(Sha256::digest(field.rgba8()).into());
            }
            _ => panic!("missing corrected field"),
        }
    }
}

fn run(path: Path) -> Trace {
    on_session_thread(move || {
        let mut session = boot();
        let mut trace = Trace::default();
        let mut small = Checkpoint::new(1);
        let late = if let Path::Late(n) = path { n } else { 0 };
        let mut predicted = None;
        for n in 0..9 {
            wait(&mut session, n);
            let poll = Poll::new(n);
            match path {
                Path::Capture => session
                    .machine
                    .capture(&mut session.ring[n as usize % WINDOW_POLLS].checkpoint)
                    .unwrap(),
                Path::Fail => {
                    let before = (fn64_abi::sim_time(), fn64_abi::controller_input_wait());
                    assert!(matches!(
                        session.machine.capture(&mut small),
                        Err(SaveStateError::Busy(
                            "the checkpoint exceeds the owner budget"
                        ))
                    ));
                    assert_eq!(
                        (fn64_abi::sim_time(), fn64_abi::controller_input_wait()),
                        before
                    );
                }
                _ => (),
            }
            if n == 2 && late > 0 {
                for port in [Port::PORT_2, Port::PORT_4] {
                    session.submit(poll, port, pad(n, port)).unwrap();
                }
            } else if n == 2 && matches!(path, Path::Wrong) {
                for port in ports().iter() {
                    let sample = if port == Port::PORT_1 { n - 1 } else { n };
                    session.submit(poll, port, pad(sample, port)).unwrap();
                }
            } else {
                ready(&mut session, n);
            }
            assert_eq!(session.advance().unwrap(), Boundary::Committed(poll));
            session.acknowledge(Port::PORT_1, poll).unwrap();
            if n == 2 && late > 0 {
                let used = session.ring[2].used.unwrap();
                for port in ports().iter() {
                    let expected = if port.index() % 2 == 0 { 1 } else { 2 };
                    assert_eq!(used.input(port), Some(pad(expected, port)));
                }
                predicted = session.ring[2].digest;
            }
            trace.collect(&mut session);
            assert_eq!(session.advance().unwrap(), Boundary::Field);
            if (2..2 + late).contains(&n) {
                assert_eq!(trace.digests.len(), 2);
                if n + 1 == 2 + late {
                    if late == HORIZON_FIELDS {
                        let at = fn64_abi::sim_time();
                        assert!(matches!(session.advance(), Err(Error::Horizon(_))));
                        assert_eq!(at, fn64_abi::sim_time());
                    }
                    assert_eq!(session.field() - session.ring[2].field, late);
                    for port in [Port::PORT_3, Port::PORT_1] {
                        session.submit(Poll::new(2), port, pad(2, port)).unwrap();
                    }
                    trace.collect(&mut session);
                    assert_eq!(trace.digests.len(), 2);
                    session.reconcile().unwrap();
                    session.acknowledge(Port::PORT_1, Poll::ZERO).unwrap();
                    assert_eq!(session.acknowledged(Port::PORT_1), Some(poll));
                    trace.collect(&mut session);
                    assert_ne!(predicted.unwrap(), trace.digests[2]);
                }
            }
            if n >= 3 {
                trace.frame();
            }
        }
        assert_eq!(trace.digests.len(), 9);
        assert!(trace.pcm.iter().any(|&v| v != 0));
        assert!(trace.motors.windows(2).any(|pair| pair[0] != pair[1]));
        assert!(trace.saves.windows(2).any(|pair| pair[0] != pair[1]));
        assert!(trace.frames.windows(2).any(|pair| pair[0] != pair[1]));
        let mut dma = 0;
        for event in &trace.audio {
            if let AudioEvent::Queue { dma: Some(id), .. } = event {
                assert!(id.get() > dma);
                dma = id.get();
            }
        }
        assert!(dma > 1);
        trace
    })
}

#[test]
fn rollback_determinism_matrix() {
    let reference = run(Path::Never);
    let wrong = run(Path::Wrong);
    assert_ne!(wrong.digests[2], reference.digests[2]);
    assert!(
        wrong.pcm != reference.pcm,
        "guest AI must consume the pad bytes"
    );
    assert_ne!(wrong.motors, reference.motors);
    assert!(wrong.saves != reference.saves);
    assert_ne!(wrong.frames, reference.frames);
    for path in [Path::Capture, Path::Fail, Path::Late(1), Path::Late(2)] {
        let got = run(path);
        assert_eq!(got.digests, reference.digests, "{path:?}");
        assert_eq!(got.audio, reference.audio, "{path:?}");
        assert_eq!(got.pcm.len(), reference.pcm.len());
        assert_eq!(
            got.pcm.iter().zip(&reference.pcm).position(|(a, b)| a != b),
            None,
            "{path:?}"
        );
        assert_eq!(got.motors, reference.motors);
        assert_eq!(got.saves, reference.saves);
        assert_eq!(got.frames, reference.frames);
        eprintln!(
            "{path:?}: {} polls, {} PCM slots, {} video frames, {} motor changes, {} saves",
            got.digests.len(),
            got.pcm.len(),
            got.frames.len(),
            got.motors.len(),
            got.saves.len()
        );
    }
}

#[test]
fn rollback_refuses_deferred_and_non_catalog() {
    on_session_thread(|| {
        let (gpu, dpc) = renderer(DpcReadbackMode::DeferredGpuResident);
        assert!(matches!(
            Rollback::start(
                synthetic_kernel().install(),
                gpu,
                dpc,
                SESSION,
                ports(),
                None
            ),
            Err(Error::State(SaveStateError::Unsupported(
                "rollback requires MaterializeHostDigest"
            )))
        ));
        assert!(matches!(
            Machine::install(
                Readback::MaterializeHostDigest,
                SESSION,
                ports(),
                Poll::ZERO,
                OWNER_BYTES
            ),
            Err(SaveStateError::Unsupported(_))
        ));
        assert_eq!(fn64_abi::authoritative_controller_poll_ordinal(), None);
    });
}

#[test]
fn rollback_rejects_stale_mismatch_and_waits_without_a_seed() {
    on_session_thread(|| {
        let mut session = boot();
        wait(&mut session, 0);
        let at = fn64_abi::sim_time();
        assert!(matches!(session.advance(), Err(Error::Missing(_))));
        assert_eq!(fn64_abi::sim_time(), at);
        ready(&mut session, 0);
        session.advance().unwrap();
        session.drain_confirmed(|_| {});
        let before = fn64_abi::simulation_state_digest().unwrap();
        assert!(matches!(
            session.submit(Poll::ZERO, Port::PORT_1, pad(1, Port::PORT_1)),
            Err(Error::Horizon(_))
        ));
        assert_eq!(fn64_abi::simulation_state_digest().unwrap(), before);
    });
}

#[test]
fn rollback_ring_reuses_storage_and_measures_replay() {
    use std::time::Instant;
    fn distribution(label: &str, mut values: Vec<u64>) {
        values.sort_unstable();
        let percentiles = [50, 95, 99, 100].map(|p| values[(p * values.len()).div_ceil(100) - 1]);
        eprintln!("{label} p50/p95/p99/max {percentiles:?}");
    }
    on_session_thread(|| {
        let mut session = boot();
        let measured = if std::env::var_os("FN64_ROLLBACK_TIMINGS").is_some() {
            128
        } else {
            8
        };
        let mut captures = Vec::new();
        let mut restores = Vec::new();
        let mut replays = Vec::new();
        let mut digests = Vec::new();
        let mut bytes = Vec::new();
        let allocations = session
            .ring
            .each_ref()
            .map(|e| session.machine.storage(&e.checkpoint));
        let mut eligible = 0;
        wait(&mut session, 0);
        for n in 0..(measured + WINDOW_POLLS) {
            let next_wait = Boundary::Waiting(Poll::new(n as u64 + 1));
            ready(&mut session, n as u64);
            let i = n % WINDOW_POLLS;
            let start = Instant::now();
            let result = session.machine.capture(&mut session.ring[i].checkpoint);
            let capture = start.elapsed().as_nanos() as u64;
            if matches!(result, Err(SaveStateError::Busy(_))) {
                session.advance().unwrap();
                session.drain_confirmed(|_| {});
                wait(&mut session, n as u64 + 1);
                continue;
            }
            result.unwrap();
            let cut = session.pending.borrow().cut();
            let bundle = InputBundle::try_new(
                SESSION,
                Poll::new(n as u64),
                ports().iter().map(|p| (p, pad(n as u64, p))),
            )
            .unwrap();
            session.machine.supply(bundle).unwrap();
            fn64_abi::resume_held_controller_time_target();
            let start = Instant::now();
            let digest = fn64_abi::simulation_state_digest().unwrap();
            let digest_ns = start.elapsed().as_nanos() as u64;
            assert_eq!(session.pump().unwrap(), Boundary::Field);
            assert_eq!(session.pump().unwrap(), next_wait);
            let expected_time = fn64_abi::sim_time();
            assert!(fn64_abi::inspect_pending_vi_fields(|post, _| post.is_some()));
            let checkpoint = &session.ring[i].checkpoint;
            let start = Instant::now();
            assert_eq!(
                session.machine.restore(checkpoint).unwrap(),
                Poll::new(n as u64)
            );
            let restore = start.elapsed().as_nanos() as u64;
            assert!(fn64_abi::inspect_pending_vi_fields(|post, source| post
                .is_none()
                && source.is_none()));
            assert_eq!(session.machine.storage(checkpoint), allocations[i]);
            session.pending.borrow_mut().truncate(cut);
            session.discarded_fields += 1;
            let start = Instant::now();
            assert_eq!(
                session.advance().unwrap(),
                Boundary::Committed(Poll::new(n as u64))
            );
            assert_eq!(session.advance().unwrap(), Boundary::Field);
            assert_eq!(session.advance().unwrap(), next_wait);
            let replay = start.elapsed().as_nanos() as u64;
            assert_eq!(session.ring[i].digest, Some(digest));
            assert_eq!(fn64_abi::sim_time(), expected_time);
            if n >= WINDOW_POLLS {
                eligible += 1;
                captures.push(capture);
                restores.push(restore);
                digests.push(digest_ns);
                replays.push(replay);
                bytes.push(session.ring[i].checkpoint.payload_bytes().unwrap() as u64);
            }
            session.drain_confirmed(|_| {});
        }
        eprintln!(
            "eligible={eligible}/{measured} reserved/slot={}",
            session.ring[0].checkpoint.reserved_bytes()
        );
        assert!(eligible >= WINDOW_POLLS);
        distribution("capture ns", captures);
        distribution("restore ns", restores);
        distribution("replay field incl. poll digest ns", replays);
        distribution("digest ns", digests);
        distribution("checkpoint bytes", bytes);
    })
}

#[test]
fn rollback_failed_capture_never_admits_the_prediction() {
    on_session_thread(|| {
        let mut session = boot();
        wait(&mut session, 0);
        ready(&mut session, 0);
        session.advance().unwrap();
        wait(&mut session, 1);
        session.ring[1].checkpoint = Checkpoint::new(0);
        let held = || {
            (
                fn64_abi::sim_time(),
                fn64_abi::controller_input_wait(),
                fn64_abi::authoritative_controller_poll_ordinal(),
            )
        };
        let before = held();
        assert!(matches!(
            session.advance(),
            Err(Error::State(SaveStateError::Busy(_)))
        ));
        assert_eq!(held(), before);
        assert!(session.ring[1].used.is_none());
        ready(&mut session, 1);
        assert_eq!(
            session.advance().unwrap(),
            Boundary::Committed(Poll::new(1))
        );
    });
}

#[test]
fn rollback_sparse_polls_cannot_extend_the_field_limit() {
    on_session_thread(|| {
        let mut session = boot();
        wait(&mut session, 0);
        ready(&mut session, 0);
        session.advance().unwrap();
        wait(&mut session, 1);
        // Restore the synthetic MI handler's first two instructions. This
        // transaction completes, but the following VI edges issue no polls.
        assert!(fn64_abi::recompiled::write_guest_physical(
            0x4000,
            &[0x3c, 0x1a, 0xa4, 0x30, 0x8f, 0x54, 0, 8]
        ));
        assert_eq!(
            session.advance().unwrap(),
            Boundary::Committed(Poll::new(1))
        );
        for _ in 0..HORIZON_FIELDS {
            assert_eq!(session.advance().unwrap(), Boundary::Field);
        }
        let before = fn64_abi::simulation_state_digest().unwrap();
        assert!(matches!(session.advance(), Err(Error::Horizon(p)) if p == Poll::new(1)));
        assert_eq!(fn64_abi::simulation_state_digest().unwrap(), before);
        // A caller advancing the ABI itself has already exceeded the engine's bound.
        let start = field_ordinal();
        while field_ordinal() == start {
            assert!(fn64_abi::run_one_step());
        }
        let late = fn64_abi::simulation_state_digest().unwrap();
        assert!(matches!(
            session.submit(Poll::new(1), Port::PORT_1, pad(1, Port::PORT_1)),
            Err(Error::Horizon(_))
        ));
        assert_eq!(fn64_abi::simulation_state_digest().unwrap(), late);
    });
}

// Route the synthetic kernel's fill through the RSP instead of CPU DPC_END.
// At the synthetic kernel's VI timing, 45 full-screen fills retire after
// the next retrace but before its SI poll. Worker speed cannot move this cut.
fn install_spanning_batch(session: &mut Rollback) {
    use fn64_abi::recompiled::{read_guest_physical, write_guest_physical};
    assert_eq!(
        read_guest_physical(0x4088, 4).unwrap(),
        0x3c1a_a408u32.to_be_bytes()
    );
    let words = [
        0x3c1a_a480u32, // SI_STATUS
        0x8f5b_0018,
        0x337b_0003,
        0x1760_fffd,
        0, // wait for SI to finish
        0x3c1a_a408,
        0xaf40_0000, // SP_PC
        0x3c1a_a404,
        0x341b_0101,
        0xaf5b_0010, // start SP
        0,
        0,
    ];
    let bytes: Vec<_> = words.into_iter().flat_map(u32::to_be_bytes).collect();
    assert!(write_guest_physical(0x4088, &bytes));
    wait(session, 0);
    let mut tail = 0xf64f_c3bc_0000_0000u64.to_be_bytes().repeat(45);
    tail.extend(0xe900_0000_0000_0000u64.to_be_bytes());
    assert!(write_guest_physical(0x18_0028, &tail));
    let program = [
        0x2402_0001,
        0x4082_5800, // clear XBUS
        0x3c02_0018,
        0x4082_4000, // DPC_START
        0x2442_0028 + tail.len() as u32,
        0x4082_4800, // DPC_END
        0x0000_000d, // BREAK
    ];
    for (i, word) in program.into_iter().enumerate() {
        assert!(fn64_abi::write_live_device_mmio(
            0xa400_1000 + 4 * i as u64,
            word
        ));
    }
}

#[test]
fn rollback_corrects_an_rsp_batch_spanning_vi() {
    let run = |late| {
        on_session_thread(move || {
            let mut session = boot();
            let mut trace = Trace::default();
            let mut probe = Checkpoint::new(0);
            install_spanning_batch(&mut session);
            for n in 0..12 {
                if n != 0 {
                    wait(&mut session, n);
                }
                let predict = late && (1..=10).contains(&n);
                if !predict {
                    ready(&mut session, n);
                }
                let poll = Poll::new(n);
                assert_eq!(session.advance().unwrap(), Boundary::Committed(poll));
                let i = n as usize % WINDOW_POLLS;
                let speculative = session.ring[i].digest;
                let crossed = || {
                    fn64_abi::concurrent_vi_presentations()
                        + fn64_abi::audio_priority_vi_join_skips()
                };
                let before = crossed();
                assert_eq!(session.advance().unwrap(), Boundary::Field);
                assert_eq!(crossed(), before + 1);
                assert!(matches!(
                    session.machine.capture(&mut probe),
                    Err(SaveStateError::Busy("a graphics task is rendering"))
                ));
                if predict {
                    ready(&mut session, n);
                    session.reconcile()?;
                    assert_ne!(session.ring[i].digest, speculative);
                    assert_eq!(crossed(), before + 2);
                }
                trace.collect(&mut session);
                assert_eq!(trace.digests.len(), n as usize + 1);
            }
            Ok::<_, Error>(trace)
        })
    };
    let baseline = run(false).unwrap();
    let corrected = run(true).unwrap();
    assert_eq!(corrected.digests, baseline.digests);
    assert_eq!(corrected.audio, baseline.audio);
    assert!(baseline.pcm.iter().any(|&sample| sample != 0));
    assert!(corrected.pcm == baseline.pcm);
    eprintln!(
        "10 corrections, {} poll digests, {} PCM samples",
        corrected.digests.len(),
        corrected.pcm.len()
    );
}
