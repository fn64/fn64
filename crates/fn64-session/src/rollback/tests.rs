use super::*;
use crate::{on_session_thread, synthetic_kernel::synthetic_kernel};
use fn64_abi::save_state::{self, SaveBlocker};
use fn64_render::RenderBackend;
use fn64_render_wgpu::{DpcReadbackMode, WgpuBackend, WgpuKnobs};
use fn64_runtime::{
    ControllerPollOrdinal as Poll, ControllerPort, ControllerPortSet, NetplaySessionId,
};

mod peers;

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
    boot_with(ports())
}

fn boot_with(ports: ControllerPortSet) -> Rollback {
    let (gpu, dpc) = renderer(DpcReadbackMode::MaterializeHostDigest);
    let session = Rollback::start(
        synthetic_kernel().install(),
        gpu,
        dpc,
        SESSION,
        ports,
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
    motors: Vec<RumbleEvent>,
    saves: Vec<Vec<u8>>,
    paks: Vec<(usize, Vec<u8>)>,
    frames: Vec<[u8; 32]>,
}

impl Trace {
    fn collect(&mut self, session: &mut Rollback) {
        session.drain_confirmed(|out| self.record(&out));
        session.drain_confirmed(|_| panic!("duplicate publication"));
    }

    fn record(&mut self, out: &Confirmed<'_>) {
        assert_eq!(out.poll.get(), self.digests.len() as u64);
        self.digests.push(out.digest);
        self.audio.extend_from_slice(out.audio);
        self.pcm.extend_from_slice(out.pcm);
        for event in out.rumble {
            // A replay that re-announced a motor would repeat its state.
            let last = self.motors.iter().rev().find(|e| e.port == event.port);
            assert_eq!(last.is_some_and(|e| e.on), !event.on);
            assert!(last.is_none_or(|e| e.at < event.at));
            self.motors.push(*event);
        }
        for (port, bytes) in out.paks.iter().enumerate() {
            if let Some(bytes) = bytes {
                let last = self.paks.iter().rev().find(|(p, _)| *p == port);
                assert_ne!(last.map(|(_, b)| b.as_slice()), Some(*bytes));
                self.paks.push((port, bytes.to_vec()));
            }
        }
        if let Some(bytes) = out.cartridge {
            assert_ne!(self.saves.last().map(Vec::as_slice), Some(bytes));
            self.saves.push(bytes.to_vec());
        }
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
        assert!(trace.motors.len() >= 2);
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

fn write_words(address: u32, words: &[u32]) {
    let bytes: Vec<_> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
    assert!(fn64_abi::recompiled::write_guest_physical(address, &bytes));
}

#[derive(Clone, Copy, Debug)]
enum Branch {
    /// The authoritative poll-1 pad makes the guest skip its next poll.
    SkipPoll,
    /// The stale prediction jumps into an MMIO page, which kills the guest.
    Crash,
    /// The stale prediction turns the VI off, so no later field ends.
    VideoOff,
}

// The MI handler runs this once per VI, before it reads the pad response. The
// matched button byte is cleared so one pad branches exactly once.
fn install_branch(branch: Branch) {
    let (matched, taken) = match branch {
        Branch::SkipPoll => (2, [0x0800_1002, 0, 0, 0]),
        Branch::Crash => (1, [0x3c1a_a460, 0x0340_0008, 0, 0]),
        Branch::VideoOff => (1, [0x3c1a_a440, 0xaf40_0000, 0x0800_1002, 0]),
    };
    write_words(0x1a_0014, &[0x0806_8040, 0x3c1a_a030]);
    write_words(
        0x1a_0100,
        &[
            0x935b_0003, // previous P1 button high byte
            0x3b7b_0000 | matched,
            0x1360_0003,
            0x3c13_a031,
            0x0806_8007, // unmatched: back into the poll program
            0,
            0xa340_0003,
        ],
    );
    write_words(0x1a_011c, &taken);
}

#[derive(Clone, Copy, Debug)]
enum Late {
    OnTime,
    /// Poll 1 arrives once its prediction has played up to this boundary.
    At(Boundary),
    /// Poll 1 arrives once its prediction may not run any further.
    Horizon,
}

/// Commit every poll through `until`, accepting any boundary sequence.
fn play_through(session: &mut Rollback, trace: &mut Trace, until: u64) {
    for _ in 0..64 {
        for n in session.first.get()..=until {
            if session.index(Poll::new(n)).is_ok() {
                ready(session, n);
            }
        }
        if session.next.get() > until && session.unconfirmed().is_none() {
            return;
        }
        session.advance().unwrap();
        trace.collect(session);
    }
    panic!("guest never reached poll {until}");
}

fn speculate(session: &mut Rollback, late: Late) {
    for _ in 0..8 {
        match (session.advance(), late) {
            (Ok(now), Late::At(stop)) if now == stop => return,
            (Err(Error::Horizon(poll)), Late::Horizon) => {
                assert_eq!(poll, Poll::new(1));
                return;
            }
            (result, _) => result.map(drop).unwrap(),
        }
    }
    panic!("the prediction never reached {late:?}");
}

fn late_run(install: fn(), late: Late) -> Trace {
    on_session_thread(move || {
        let mut session = boot();
        let mut trace = Trace::default();
        wait(&mut session, 0);
        play_through(&mut session, &mut trace, 0);
        wait(&mut session, 1);
        install();
        if !matches!(late, Late::OnTime) {
            speculate(&mut session, late);
            trace.collect(&mut session);
            assert_eq!(trace.digests.len(), 1);
        }
        ready(&mut session, 1);
        session.reconcile().unwrap();
        trace.collect(&mut session);
        play_through(&mut session, &mut trace, 7);
        assert_eq!(trace.digests.len(), 8);
        trace
    })
}

fn assert_converges(install: fn(), stops: &[Late]) -> Trace {
    let reference = late_run(install, Late::OnTime);
    assert!(reference.pcm.iter().any(|&sample| sample != 0));
    for &stop in stops {
        let got = late_run(install, stop);
        assert_eq!(got.digests, reference.digests, "{stop:?}");
        assert!(got == reference, "{stop:?}");
    }
    reference
}

#[test]
fn rollback_shifted_poll_cadence() {
    // The abandoned timeline polls in a field where the corrected one does not.
    assert_converges(
        || install_branch(Branch::SkipPoll),
        &[
            Late::At(Boundary::Field),
            Late::At(Boundary::Waiting(Poll::new(2))),
            Late::At(Boundary::Committed(Poll::new(2))),
            Late::Horizon,
        ],
    );
}

#[test]
fn rollback_speculative_guest_crash() {
    assert_converges(
        || install_branch(Branch::Crash),
        &[Late::At(Boundary::Faulted(Poll::new(1)))],
    );
}

#[test]
fn rollback_speculative_crash_while_an_rsp_batch_renders() {
    let run = |late: bool| {
        on_session_thread(move || {
            let mut session = boot();
            let mut trace = Trace::default();
            install_spanning_batch(&mut session);
            play_through(&mut session, &mut trace, 0);
            wait(&mut session, 1);
            install_branch(Branch::Crash);
            if late {
                let crossed = || {
                    fn64_abi::concurrent_vi_presentations()
                        + fn64_abi::audio_priority_vi_join_skips()
                };
                let before = crossed();
                speculate(&mut session, Late::At(Boundary::Faulted(Poll::new(1))));
                assert!(fn64_abi::session_crash().is_some());
                // The retrace found the batch of poll 1 in flight, and its
                // handler crashed before the batch's retirement deadline.
                assert_eq!(crossed(), before + 1);
                let device = fn64_abi::device_evidence_snapshot();
                assert!(device.pending_dp_token.is_some());
                trace.collect(&mut session);
                assert_eq!(trace.digests.len(), 1);
            }
            ready(&mut session, 1);
            session.reconcile().unwrap();
            assert!(fn64_abi::session_crash().is_none());
            trace.collect(&mut session);
            play_through(&mut session, &mut trace, 9);
            assert_eq!(trace.digests.len(), 10);
            trace
        })
    };
    let reference = run(false);
    assert!(reference.pcm.iter().any(|&sample| sample != 0));
    let corrected = run(true);
    assert_eq!(corrected.digests, reference.digests);
    assert!(corrected == reference);
}

#[test]
fn rollback_prediction_without_video_stays_bounded() {
    assert_converges(|| install_branch(Branch::VideoOff), &[Late::Horizon]);
}

#[test]
fn rollback_speculative_host_fault() {
    let run = |late| {
        on_session_thread(move || {
            let mut session = boot();
            let mut trace = Trace::default();
            wait(&mut session, 0);
            play_through(&mut session, &mut trace, 0);
            wait(&mut session, 1);
            if late {
                session.advance().unwrap();
                // A device fault raised while the guest is parked latches the
                // executor without touching the coroutine.
                let fault =
                    std::panic::catch_unwind(|| fn64_abi::write_live_device_mmio(0xa460_0002, 0));
                assert!(fault.is_err());
                assert!(fn64_abi::session_crash().is_some());
                let held = Boundary::Faulted(Poll::new(1));
                assert_eq!(session.advance().unwrap(), held);
            }
            play_through(&mut session, &mut trace, 7);
            trace
        })
    };
    assert!(run(true) == run(false));
}

#[test]
fn rollback_real_guest_crash_stays_fatal() {
    for predicted in [false, true] {
        on_session_thread(move || {
            let mut session = boot();
            let mut trace = Trace::default();
            wait(&mut session, 0);
            play_through(&mut session, &mut trace, 0);
            wait(&mut session, 1);
            install_branch(Branch::Crash);
            if predicted {
                speculate(&mut session, Late::At(Boundary::Faulted(Poll::new(1))));
                // Holding must not run, publish or checkpoint the dead guest.
                let at = fn64_abi::sim_time();
                session.advance().unwrap();
                assert_eq!(fn64_abi::sim_time(), at);
                trace.collect(&mut session);
                assert_eq!(trace.digests.len(), 1);
                let mut probe = Checkpoint::new(OWNER_BYTES);
                assert!(session.machine.capture(&mut probe).is_err());
            }
            // Authority agrees with the prediction, so the crash is real.
            for port in ports().iter() {
                session.submit(Poll::new(1), port, pad(0, port)).unwrap();
            }
            let error = loop {
                match session.advance() {
                    Ok(Boundary::Faulted(_)) => panic!("no prediction is left"),
                    Ok(_) => (),
                    Err(error) => break error,
                }
            };
            assert!(matches!(error, Error::Guest(_)));
            assert!(matches!(session.advance(), Err(Error::Guest(_))));
            trace.collect(&mut session);
            assert_eq!(trace.digests.len(), 2);
        });
    }
}

#[test]
fn rollback_audio_capacity_precedes_admission() {
    on_session_thread(|| {
        let mut session = boot();
        wait(&mut session, 0);
        ready(&mut session, 0);
        let held = |session: &Rollback| {
            (
                session.next,
                session.boundary,
                session.ring[0].used,
                fn64_abi::sim_time(),
                fn64_abi::controller_input_wait(),
                fn64_abi::authoritative_controller_poll_ordinal(),
            )
        };
        let before = held(&session);
        session.pending.borrow_mut().overflow = true;
        for _ in 0..2 {
            assert!(matches!(session.advance(), Err(Error::AudioCapacity)));
            assert_eq!(held(&session), before);
        }
        session.pending.borrow_mut().overflow = false;
        assert_eq!(session.advance().unwrap(), Boundary::Committed(Poll::ZERO));
    });
}

#[test]
fn rollback_abandons_an_overflowed_prediction() {
    let run = |late| {
        on_session_thread(move || {
            let mut session = boot();
            let mut trace = Trace::default();
            wait(&mut session, 0);
            play_through(&mut session, &mut trace, 0);
            wait(&mut session, 1);
            if late {
                session.advance().unwrap();
                session.pending.borrow_mut().overflow = true;
                for _ in 0..2 {
                    assert!(matches!(session.advance(), Err(Error::AudioCapacity)));
                }
            }
            play_through(&mut session, &mut trace, 7);
            trace
        })
    };
    assert!(run(true) == run(false));
}

#[test]
fn rollback_zero_fields_is_delayed_lockstep() {
    on_session_thread(|| {
        let mut session = boot();
        assert!(matches!(session.limit_fields(3), Err(Error::Input)));
        session.limit_fields(0).unwrap();
        wait(&mut session, 0);
        ready(&mut session, 0);
        session.advance().unwrap();
        wait(&mut session, 1);
        let at = fn64_abi::sim_time();
        assert!(matches!(session.advance(), Err(Error::Missing(p)) if p == Poll::new(1)));
        assert_eq!(fn64_abi::sim_time(), at);
        assert_eq!(session.unconfirmed(), None);
        ready(&mut session, 1);
        session.advance().unwrap();
    });
}

// Once per VI, before the pad poll, write every port's accessory twice. The
// first block ends in P1's previous button byte. The second, with `clear`,
// ends in zero, so a motor can start and stop between two polls.
fn accessory_writes(address: [u8; 2], clear: bool) -> Vec<u32> {
    for k in 0..8u32 {
        let port = k as usize / 2;
        let mut packet = [0u8; 64];
        packet[port..port + 5].copy_from_slice(&[35, 1, 3, address[0], address[1]]);
        packet[port + 38] = 0xfe;
        packet[63] = 1;
        if k % 2 != 0 && !clear {
            packet = [0xfe; 64];
        }
        let at = 0x32_0000 + 64 * k;
        assert!(fn64_abi::recompiled::write_guest_physical(at, &packet));
    }
    let mut code = Vec::new();
    for k in 0..8u32 {
        if k % 2 == 0 {
            code.extend([
                0x3c13_a030,
                0x927b_0004, // P1 button low byte
                0x3c13_a032,
                0xa27b_0000 | (64 * k + k / 2 + 36),
            ]);
        }
        code.extend([0x3c1a_a480, 0x3c1b_0032, 0x377b_0000 | (64 * k)]);
        for start in [0xaf5b_0010, 0xaf5b_0004] {
            code.extend([
                0xaf5b_0000, // SI_DRAM_ADDR
                0x3c1b_1fc0,
                0x377b_07c0,
                start, // RDRAM to PIF, then the response to 0x330000
                0x8f53_0018,
                0x3273_0003,
                0x1660_fffd,
                0, // wait until idle
                0x3c1b_0033,
            ]);
        }
    }
    code
}

/// Run `code` once per VI, just before the poll program reads the response.
fn hook_poll_program(code: &[u32]) {
    write_words(0x1a_0200, code);
    let resume = [0x3c13_a031, 0x3c1a_a030, 0x0806_8007, 0];
    write_words(0x1a_0200 + 4 * code.len() as u32, &resume);
    write_words(0x1a_0014, &[0x0806_8080, 0]);
}

#[test]
fn rollback_publishes_every_rumble_pulse_on_all_ports() {
    let trace = assert_converges(
        || {
            for port in 0..4 {
                let state = fn64_runtime::PortState::StandardControllerRumblePak;
                fn64_abi::set_controller_port_state(port, state);
            }
            hook_poll_program(&accessory_writes([0xc0, 0x1b], true));
        },
        &[Late::At(Boundary::Committed(Poll::new(2))), Late::Horizon],
    );
    for port in [Port::PORT_1, Port::PORT_3, Port::PORT_4] {
        let pulses: Vec<_> = trace.motors.iter().filter(|e| e.port == port).collect();
        assert!(pulses.len() >= 4, "{port:?}: {pulses:?}");
        for [start, stop] in pulses.as_chunks().0 {
            assert!(start.on && !stop.on);
            // Two SI transactions apart: both edges fall between two polls.
            assert!(stop.at - start.at < FIELD_CYCLES / 10);
        }
    }
}

#[test]
fn rollback_publishes_controller_paks_on_all_ports() {
    let trace = assert_converges(
        || {
            for port in 0..4 {
                let state = fn64_runtime::PortState::StandardControllerControllerPak;
                fn64_abi::set_controller_port_state(port, state);
                fn64_abi::attach_controller_pak(port, fn64_runtime::ControllerPak::new());
            }
            hook_poll_program(&accessory_writes([0, 0], false));
        },
        &[Late::At(Boundary::Committed(Poll::new(2))), Late::Horizon],
    );
    for port in 0..4 {
        let images = trace.paks.iter().filter(|(p, _)| *p == port).count();
        assert!(images >= 4, "port {port}: {images}");
    }
}
