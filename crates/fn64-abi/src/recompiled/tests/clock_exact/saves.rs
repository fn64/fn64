//! Step 2: saves keep the last executed word and the revision.
use super::*;
use crate::save_state::{capture, LoadableState, SaveStateError};

#[derive(Clone, Copy, Debug)]
enum Save {
    None,
    /// Saving continues from the encoded state, so it can disturb the game too.
    Taken,
    /// Loaded once the game has run on, over other tags and another last word.
    Loaded,
}

/// Count as read after a load and its consumer. The load runs at 3, so its
/// consumer runs at 5 (UM 4.6.5) and the read at 6, wherever the save falls.
/// Cuts after an odd and an even cycle cover both Count phases.
fn save_at_every_cut(lane: Lane, report: &mut Report) {
    let program = program!(XSAVE, xsave, xsave_sparse, xsave_fixed);
    for budget in 2..=8 {
        for save in [Save::None, Save::Taken, Save::Loaded] {
            let setup = Setup {
                budget,
                pi_latency: 40,
                ..Setup::default()
            };
            let Some(guest) = Guest::boot(lane, &program, &setup) else {
                return;
            };
            warm_dcache(0x8000_4000);
            guest.arm_pi();
            assert!(crate::run_one_step());
            if !matches!(save, Save::None) {
                let last = cpi::predecessor();
                let state = capture().expect("a cut between words can be saved");
                if matches!(save, Save::Loaded) {
                    assert!(guest.run_to_handler());
                    cpi::reset_icache();
                    LoadableState::decode(&state).unwrap().restore().unwrap();
                }
                report.check(
                    format_args!("budget {budget}, {save:?}, last word"),
                    cpi::predecessor(),
                    last,
                );
            }
            assert!(guest.run_to_handler());
            report.check(
                format_args!("budget {budget}, {save:?}, Count"),
                guest.get(RECORD + 0x18),
                6 / 2,
            );
        }
    }
}
lanes!(
    s2_a_save_at_any_cut_keeps_the_stall_dynamic,
    s2_a_save_at_any_cut_keeps_the_stall_native,
    save_at_every_cut
);

#[test]
fn s2_a_save_from_another_clock_is_refused() {
    let program = program!(XLINE, xline, xline_sparse, xline_fixed);
    for (made, loaded) in [
        (TimingRevision::Issue, TimingRevision::Block),
        (TimingRevision::Block, TimingRevision::Issue),
    ] {
        let setup = Setup {
            pi_latency: 5_000,
            ..Setup::default()
        };
        let guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
        select_clock(made);
        guest.arm_pi();
        assert!(crate::run_one_step());
        let state = LoadableState::decode(&capture().unwrap()).unwrap();
        select_clock(loaded);
        assert!(crate::run_one_step());
        let before = (crate::sim_time(), cpi::predecessor(), cpi::icache_tags());
        assert!(
            matches!(state.restore(), Err(SaveStateError::Incompatible(_))),
            "a save made on {made:?} loaded on {loaded:?}"
        );
        // A refusal changes nothing.
        assert_eq!(
            before,
            (crate::sim_time(), cpi::predecessor(), cpi::icache_tags())
        );
    }
}

/// A load replaces the tags and the last word whatever the running session
/// holds, and an absent last word replaces a present one.
#[test]
fn s2_a_load_replaces_the_cache_tags_and_the_last_word() {
    let program = program!(XSAVE, xsave, xsave_sparse, xsave_fixed);
    let _guest = Guest::boot(Lane::Dynamic, &program, &Setup::default()).unwrap();
    assert!(crate::run_one_step());
    let load = 0x8fa8_0000;
    let set = |last: Option<u32>, tag: u32| {
        cpi::restore_icache_tags(&std::array::from_fn(|line| tag + line as u32));
        cpi::restore_dcache_tags(&std::array::from_fn(|line| 0xc000_0000 | (tag + line as u32)));
        cpi::restore_predecessor(last);
    };
    for (saved, live) in [(None, Some(load)), (Some(load), None)] {
        set(saved, 0x20);
        let tags = cpi::icache_tags();
        let data = cpi::dcache_tags();
        let state = LoadableState::decode(&capture().unwrap()).unwrap();
        set(live, 0x40);
        assert_ne!(cpi::icache_tags(), tags);
        assert_ne!(cpi::dcache_tags(), data);
        state.restore().unwrap();
        assert_eq!(cpi::predecessor(), saved);
        assert_eq!(cpi::icache_tags(), tags);
        assert_eq!(cpi::dcache_tags(), data);
    }
}

/// #1160: a whole session saved while the RSP stands still in a counted wait, and
/// loaded after that wait is over. The CPU's signal then finds the passes it would
/// have found without a save.
#[test]
fn s1160_a_session_save_keeps_a_counted_wait() {
    const PASSES: u32 = 2_000;
    const SET_SIG1: u32 = 1 << 12;
    let wait = [
        0x2411_0000 | PASSES,
        0x4010_2000, // mfc0 s0, SP_STATUS
        0x3210_0100, // SIG1
        0x1600_0004,
        0,
        0x2631_ffff, // addiu s1, s1, -1
        0x1e20_fffa,
        0,
        0xac11_0000, // sw s1, 0(zero)
        0x0000_000d,
    ];
    let program = program!(XSIGNAL, xsignal, xsignal_sparse, xsignal_fixed);
    let step_to = |at: u64| {
        while crate::sim_time() < at {
            assert!(crate::run_one_step());
        }
    };
    for clock in [TimingRevision::Block, TimingRevision::Issue] {
        let run = |save: Save| {
            let setup = Setup { budget: 64, ..Setup::default() };
            let _guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
            select_clock(clock);
            waits::kick_rsp(&wait);
            step_to(10_000);
            assert!(crate::task_dispatch::lle_poll_pending());
            if !matches!(save, Save::None) {
                let state = capture().expect("a counted wait can be saved");
                if matches!(save, Save::Loaded) {
                    step_to(60_000);
                    assert!(!crate::task_dispatch::lle_poll_pending());
                    LoadableState::decode(&state).unwrap().restore().unwrap();
                    assert!(crate::task_dispatch::lle_poll_pending());
                    assert!(crate::sim_time() < 20_000);
                }
            }
            step_to(20_000);
            assert!(crate::pi::write_live_device_mmio(SP_STATUS, SET_SIG1));
            step_to(21_000);
            assert!(!crate::task_dispatch::lle_poll_pending());
            let left = with_host(|host| {
                let memory = host.device_fabric.rsp_memory();
                let dmem = memory.bank(fn64_runtime::RspMemoryBank::Dmem);
                u32::from_be_bytes(dmem[..4].try_into().unwrap())
            });
            assert!((1..PASSES).contains(&left), "{clock:?} {save:?}: {left}");
            (left, crate::sim_time(), crate::pi::live_sp_status())
        };
        let undisturbed = run(Save::None);
        for save in [Save::Taken, Save::Loaded] {
            assert_eq!(run(save), undisturbed, "{clock:?} {save:?}");
        }
    }
}

/// Fields that decode but that no session of this build can hold.
#[test]
fn s2_an_impossible_save_is_refused_before_anything_changes() {
    let program = program!(XSAVE, xsave, xsave_sparse, xsave_fixed);
    let setup = Setup {
        budget: 4,
        ..Setup::default()
    };
    let _guest = Guest::boot(Lane::Dynamic, &program, &setup).unwrap();
    warm_dcache(0x8000_4000);
    // The entry stub, then words that leave a last one behind.
    assert!(crate::run_one_step());
    assert!(crate::run_one_step());
    let state = capture().unwrap();
    let name = state.windows(8).position(|at| at == b"issue-v2").unwrap();
    let tags = name + 8;
    assert_eq!(state[tags..tags + 8], 512u64.to_le_bytes());
    let data = tags + 8 + 4 * 512;
    assert_eq!(state[data..data + 8], 512u64.to_le_bytes());
    let last_word = data + 8 + 4 * 512;
    assert_eq!(state[last_word], 1);

    let caches = last_word + 5;
    assert_eq!(state[caches], 0, "this session has no exact caches");

    // The executor's clocks follow: the running thread, the flag, the last
    // thread, the time, its bias, Count and then the phase.
    let mut time = caches + 1;
    time += 1 + 4 * usize::from(state[time]) + 1;
    time += 1 + 4 * usize::from(state[time]);
    assert_eq!(state[time..time + 8], crate::sim_time().to_le_bytes());
    let phase = time + 20;
    assert!(state[phase] <= 1);

    let mut older_revision = state.clone();
    older_revision[tags - 1] = b'1';
    let mut short_cache = state.clone();
    short_cache[tags..tags + 8].copy_from_slice(&511u64.to_le_bytes());
    short_cache.drain(data - 4..data);
    let mut bad_tag = state.clone();
    bad_tag[data + 8 + 3] |= 0x20;
    let mut late_phase = state.clone();
    late_phase[phase] = 2;
    // Exact caches with no lines.
    let mut empty_caches = state.clone();
    empty_caches.splice(caches..=caches, [[1].as_slice(), &[0; 24]].concat());
    for (altered, reason) in [
        (older_revision, "another CPU clock"),
        (short_cache, "instruction cache"),
        (bad_tag, "data cache tags"),
        (late_phase, "CPU clock is impossible"),
        (empty_caches.clone(), "another model of the CPU caches"),
    ] {
        let refused = LoadableState::decode(&altered).unwrap().restore();
        let refused = refused.expect_err(reason).to_string();
        assert!(refused.contains(reason), "{refused}");
        assert!(capture().unwrap() == state, "{reason}: the session changed");
    }
    fn64_cpu_runtime::primary_cache::select_exact(true);
    let refused = LoadableState::decode(&empty_caches).unwrap().restore().unwrap_err();
    assert!(refused.to_string().contains("the CPU caches have another size"), "{refused}");
    fn64_cpu_runtime::primary_cache::select_exact(false);
    // The last word's presence byte is checked while decoding.
    let mut damaged = state;
    damaged[last_word] = 2;
    assert!(matches!(
        LoadableState::decode(&damaged).err(),
        Some(SaveStateError::Malformed(_))
    ));
}

/// The digest two peers compare, after an authoritative input is installed.
fn with_peer_digest(check: impl FnOnce(&dyn Fn() -> fn64_runtime::SimulationStateDigest)) {
    let program = program!(XLINE, xline, xline_sparse, xline_fixed);
    with_peer(Lane::Dynamic, &program, 0, check);
}

fn with_peer<R>(
    lane: Lane,
    program: &Program,
    entry: u32,
    check: impl FnOnce(&dyn Fn() -> fn64_runtime::SimulationStateDigest) -> R,
) -> R {
    let setup = Setup {
        entry,
        ..Setup::default()
    };
    let _guest = Guest::boot(lane, program, &setup).unwrap();
    with_digest_input(check)
}

fn with_digest_input<R>(
    check: impl FnOnce(&dyn Fn() -> fn64_runtime::SimulationStateDigest) -> R,
) -> R {
    use fn64_runtime::{
        bounded_input_loopback, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
        NetplaySessionId,
    };
    let session = NetplaySessionId::from_bytes([0x87; 16]);
    let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
    let first = ControllerPollOrdinal::new(0);
    let one = std::num::NonZeroUsize::new(1).unwrap();
    let (_ingress, source) = bounded_input_loopback(session, ports, one, first).unwrap();
    let _input =
        crate::AuthoritativeControllerInput::install(Box::new(source), session, ports, first)
            .unwrap();
    check(&|| crate::simulation_state_digest().unwrap())
}

/// Recordings hold such digests, so the value for the same state may change only
/// with the digest's domain. Version 11 includes bus latches and diagnostic buffers;
/// Protocol 42 changed default `pif_control_latency` from 4,616 to 3,225 cycles, so
/// we pin the new default digest and assert that restoring 4,616 reproduces the
/// prior domain-v11 digest verbatim.
#[test]
fn s2_a_block_clock_digest_keeps_its_value() {
    with_peer_digest(|digest| {
        select_clock(TimingRevision::Block);
        let format_hex = || -> String {
            digest()
                .as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        };
        assert_eq!(
            format_hex(),
            "359bd16068b4a6e14efbef9f76063fbdbb569c677990a68e3def015ea16df6af"
        );
        with_host(|host| {
            host.device_fabric
                .set_pif_control_latency(fn64_runtime::Cycles::new(4_616));
        });
        assert_eq!(
            format_hex(),
            "57177117fcf8e8f8dbb31cc6844c31e72351e7ef944fb94fd9e24363d9fadef8"
        );
    });
}

#[test]
fn register_coverage_peers_compare_bus_and_test_memory() {
    with_peer_digest(|digest| {
        let before = digest();
        with_host(|host| host.device_fabric.pi_dma_mut().latch_bus_word(0x1234_5678));
        let after_pi = digest();
        assert_ne!(before, after_pi);
        with_host(|host| host.device_fabric.pif_ram_cpu_read_w(16));
        let after_si = digest();
        assert_ne!(after_pi, after_si);
        with_host(|host| {
            for (addr, data) in [(0xa420_0004, 1), (0xa420_000c, 5), (0xa420_0004, 0)] {
                let effect = host.device_fabric
                    .write_mmio(fn64_runtime::MmioAddr::new(addr), data)
                    .unwrap();
                assert!(matches!(effect, fn64_runtime::DeviceMmioWriteEffect::None));
            }
        });
        assert_ne!(after_si, digest());
    });
}

#[test]
fn peers_compare_pi_buffer_bytes_even_when_registers_and_rdram_match() {
    with_peer_digest(|digest| {
        let before = digest();
        // Use scratch memory so only the retained bus bytes change.
        with_host(|host| {
            let latch = host.device_fabric.evidence_snapshot().pi_bus_latch;
            host.device_fabric.pi_dma_mut().start_dma(
                &mut fn64_runtime::Rdram::new(16),
                fn64_runtime::DmaDirection::ToRdram,
                fn64_runtime::RdramAddr::from_offset(0),
                fn64_runtime::PiDeviceAddress::Dom1Addr3Offset(0x120),
                16,
            );
            host.device_fabric.pi_dma_mut().latch_bus_word(latch);
        });
        assert_ne!(before, digest());
    });
}

/// Peers whose next word would cost differently are not in the same state.
#[test]
fn s2_peers_compare_the_last_word_and_the_cache_tags() {
    with_peer_digest(|digest| {
        let base = digest();
        cpi::retire_straight(0x8fa8_0000);
        let after_load = digest();
        assert_ne!(base, after_load);
        cpi::flush_predecessor();
        assert_eq!(base, digest());
        warm_icache(&[GuestPc::new(PC + 0x4000)]);
        assert_ne!(base, digest());

        // `CACHE` Index Load Tag reads a tag on either clock.
        select_clock(TimingRevision::Block);
        let prior = digest();
        warm_dcache(PC + 0x30);
        assert_ne!(prior, digest());
        let cold = digest();
        warm_icache(&[GuestPc::new(PC + 0x8000)]);
        assert_ne!(cold, digest());
    });
}

/// Two peers that stop inside a step compare where they stand in it.
#[test]
fn s6_peers_compare_an_open_step() {
    use crate::save_state::{leave_open, open_step, OpenSlot, OpenStep};
    const AT: u64 = GuestPc::new(PC).sign_extended();
    let open_slot = |pc, target, annulled| OpenSlot {
        pc,
        target,
        annulled,
    };
    // The same jump at the same cycle, to a target only the registers hold.
    let program = stepped_words(&[
        0x3408_2020, // ori t0,zero,0x2020
        0x1000_0004, // b +4
        0,
        0x3408_2024, // ori t0,zero,0x2024
        0x1000_0001, // b +1
        0,
        0x0100_0008, // jr t0
        0,
    ]);
    let slot_of_jump = |entry| {
        with_peer(Lane::Stepped, &program, entry, |digest| {
            while open_step().is_none_or(|step| step.pc != AT + 4 * 6) {
                assert!(crate::sim_time() < 100 && crate::run_one_step());
            }
            (crate::sim_time(), digest())
        })
    };
    let (one, same, other) = (slot_of_jump(0), slot_of_jump(0), slot_of_jump(3));
    assert_eq!(one, same);
    assert_eq!(one.0, other.0);
    assert_ne!(one.1, other.1);

    // A multiply waits before it runs, a jump before its slot does.
    for (words, ran, slot) in [
        ([0x18, 0], false, None),
        ([0x0100_0008, 0], true, Some(open_slot(AT + 4, 0, false))),
    ] {
        let _guest = Guest::boot(Lane::Stepped, &stepped_words(&words), &Setup::default());
        while open_step().is_none() {
            assert!(crate::sim_time() < 100 && crate::run_one_step());
        }
        assert_eq!(open_step(), Some(OpenStep { pc: AT, ran, slot }));
    }

    with_peer_digest(|digest| {
        let at = |step| {
            let mut seen = None;
            leave_open(step, || seen = Some(digest()));
            seen.unwrap()
        };
        let step = |pc, ran, slot| OpenStep { pc, ran, slot };
        let mut seen = vec![
            digest(),
            at(step(AT, false, None)),
            at(step(AT + 4, false, None)),
            at(step(AT, true, None)),
            at(step(AT, true, Some(open_slot(AT + 4, AT, false)))),
            at(step(AT, true, Some(open_slot(AT + 4, AT, true)))),
            at(step(AT, true, Some(open_slot(AT + 4, AT + 4, false)))),
            // A branch in the slot of another has its own at that one's target.
            at(step(AT, true, Some(open_slot(AT + 8, AT, false)))),
        ];
        assert_eq!(digest(), seen[0], "the step is over");
        seen.sort_by_key(|digest| *digest.as_bytes());
        seen.dedup();
        assert_eq!(seen.len(), 8);
    });
}

#[test]
fn mi_repeat_arm_and_count_each_change_the_exact_digest() {
    with_peer_digest(|digest| {
        fn64_cpu_runtime::primary_cache::select_exact(true);
        let mode = |value| {
            crate::ai::MMIO.with_borrow_mut(|mmio| mmio.mi.mode = value);
            digest()
        };
        let armed = mode(0x9f);
        assert_ne!(armed, mode(0x1f));
        assert_ne!(armed, mode(0x9e));
        assert_eq!(armed, mode(0x9f));
        fn64_cpu_runtime::primary_cache::select_exact(false);
    });
}

#[test]
fn exact_repeat_resumes_with_stale_code_and_a_dirty_victim() {
    const DATA: u32 = 0x8000_4000;
    let program = stepped_words(&[
        0xafa5_0008, 0, 0, 0, // sw a1,8(sp)
        0x2409_0007, 0x4008_6800, 0x8faa_2000, // addiu t1,zero,7 / mfc0 t0,Cause / lw t2,8192(sp)
    ]);
    let setup = Setup { warm: 0, ..Setup::default() };
    let guest = Guest::boot(Lane::Stepped, &program, &setup).unwrap();
    fn64_cpu_runtime::primary_cache::select_exact(true);
    guest.step_to_pc(PC + 8);
    if with_executor(|e| e.cp0_count_phase()) == 0 {
        guest.step_to_pc(PC + 12);
    }
    assert_eq!(with_executor(|e| e.cp0_count_phase()), 1);
    guest.put(PC + 16, 0x2409_002a);
    assert!(crate::pi::write_raw_mmio_word(MI, 0x11f));
    let digest = || with_digest_input(|read| read());
    let before = digest();
    let saved = capture().unwrap();
    let finish = || {
        assert_eq!(digest(), before);
        assert_eq!(guest.get(DATA), LOADED);
        assert_eq!(crate::pi::read_raw_mmio_word(MI), Some(0x9f));
        let regs = guest.step_to_pc(PC + 28);
        assert_eq!(regs[T1], 7);
        assert_eq!(crate::pi::read_raw_mmio_word(MI), Some(0x1f));
        assert_eq!(std::array::from_fn(|i| guest.get(DATA + 4 * i as u32)), [7, 0, 7, 0, 7, 0, 7, 0]);
        (regs[T0], digest(), capture().unwrap())
    };
    let (cause, evicted, after) = finish();
    LoadableState::decode(&saved).unwrap().restore().unwrap();
    assert_eq!(with_executor(|e| e.cp0_count_phase()), 1);
    assert!(capture().unwrap() == saved);
    let (resumed, restored, replay) = finish();
    assert_eq!(restored, evicted);
    assert_eq!(resumed, cause);
    assert!(after == replay);
    fn64_cpu_runtime::primary_cache::select_exact(false);
}

#[test]
fn s2_deferred_save_probe_history_is_restored_across_save_state_roundtrip() {
    use fn64_runtime::SaveStorage as _;
    use std::cell::Cell;
    use std::rc::Rc;

    const SENTINEL_ADDR: u32 = 0x8000_6000;
    const SENTINEL_WORD_INDEX: usize = 0x6000 / 4;
    const SENTINEL_WORD: u32 = 0x3c03_a800;

    // 1. Deferred PI Domain-2 save resolver: capture -> overwrite & fail probes
    //    (exhausting time-gated scans) -> restore -> probe must match
    //    uninterrupted execution and mount SRAM identically.
    let program = program!(XSAVE, xsave, xsave_sparse, xsave_fixed);
    let guest = Guest::boot(Lane::Dynamic, &program, &Setup::default()).unwrap();
    crate::configure_no_cartridge_save();

    let calls = Rc::new(Cell::new(0u32));
    let calls_cb = Rc::clone(&calls);
    crate::set_deferred_dom2_save_resolver(move |words| {
        calls_cb.set(calls_cb.get() + 1);
        if words.get(SENTINEL_WORD_INDEX).copied() == Some(SENTINEL_WORD) {
            let mut storage = fn64_runtime::InMemorySaveStorage::for_device(
                fn64_runtime::SaveType::SramBanked,
            );
            storage.write_from(0, &0x1357_2468u32.to_be_bytes());
            Some((crate::CartridgeSaveType::SramBanked, Box::new(storage)))
        } else {
            None
        }
    });

    guest.put(SENTINEL_ADDR, SENTINEL_WORD);
    assert!(crate::run_one_step());
    let saved = capture().expect("savable boundary before any Domain-2 probe");

    // Divergent future timeline: wipe sentinel and exhaust all 4 time-gated
    // scans at the same completed ROM-to-RDRAM DMA generation.
    guest.put(SENTINEL_ADDR, 0);
    let mut now = crate::sim_time();
    for step in 0..5u64 {
        if step > 0 {
            now += fn64_runtime::CPU_CLOCK_HZ;
            crate::advance_virtual_time(now);
        }
        assert_eq!(crate::pi::read_raw_mmio_word(0xffff_ffff_a800_0000), Some(0));
    }
    assert_eq!(calls.get(), 4, "divergent future timeline must exhaust all 4 scans");

    // Restoring the capture must erase future probe history so the very next
    // Domain-2 probe rescans RDRAM and mounts SRAM identically to uninterrupted execution.
    LoadableState::decode(&saved).unwrap().restore().unwrap();
    assert_eq!(guest.get(SENTINEL_ADDR), SENTINEL_WORD);
    assert_eq!(
        crate::pi::read_raw_mmio_word(0xffff_ffff_a800_0000),
        Some(0x1357_2468),
        "restored timeline must not retain future failed probe history",
    );
    assert_eq!(calls.get(), 5);

    // 2. Deferred EEPROM resolver: same capture -> fail probes -> restore ->
    //    channel-4 probe must restore probe eligibility and mount EEPROM.
    let guest2 = Guest::boot(Lane::Dynamic, &program, &Setup::default()).unwrap();
    crate::configure_no_cartridge_save();

    let eep_calls = Rc::new(Cell::new(0u32));
    let eep_cb = Rc::clone(&eep_calls);
    crate::set_deferred_eeprom_resolver(move |words| {
        eep_cb.set(eep_cb.get() + 1);
        if words.get(SENTINEL_WORD_INDEX).copied() == Some(0x3042_8000) {
            Some((
                crate::CartridgeSaveType::Eeprom4k,
                Box::new(fn64_runtime::InMemorySaveStorage::for_device(
                    fn64_runtime::SaveType::Eeprom4k,
                )),
            ))
        } else {
            None
        }
    });

    guest2.put(SENTINEL_ADDR, 0x3042_8000);
    assert!(crate::run_one_step());
    let saved_eep = capture().expect("savable boundary before any EEPROM probe");

    let probe_ch4 = || {
        let mut pif = [0u8; 64];
        pif[..10].copy_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x01, 0x03, 0x00, 0, 0, 0]);
        pif[10] = 0xFE;
        let (rdram, rom_gen, at) = with_host(|host| {
            (
                (host.runtime_rdram as *const u8, host.runtime_rdram_len),
                host.device_fabric.completed_rom_to_rdram_dmas(),
                fn64_runtime::Cycles::new(host.device_fabric.now().get()),
            )
        });
        let ctx = crate::si::DeferredEepromProbeContext {
            rdram: Some(rdram),
            pi_dma_epoch: rom_gen,
        };
        let obs = crate::pi::with_pi_dma("save-state-eep-probe", |dma| {
            crate::si::try_execute_controller_pif(at, &mut pif, dma, ctx)
        });
        (pif, obs)
    };

    guest2.put(SENTINEL_ADDR, 0);
    let mut now2 = crate::sim_time();
    for step in 0..5u64 {
        if step > 0 {
            now2 += fn64_runtime::CPU_CLOCK_HZ;
            crate::advance_virtual_time(now2);
        }
        let (pif, obs) = probe_ch4();
        assert_eq!(obs.resolved_cartridge_save, None);
        assert_eq!(pif[5], 0x83);
    }
    assert_eq!(eep_calls.get(), 4);

    LoadableState::decode(&saved_eep).unwrap().restore().unwrap();
    let (pif, obs) = probe_ch4();
    assert_eq!(obs.resolved_cartridge_save, Some(crate::CartridgeSaveType::Eeprom4k));
    assert_eq!(pif[5], 0x03);
    assert_eq!(&pif[7..10], &[0x00, 0x80, 0x00]);
    assert_eq!(eep_calls.get(), 5);
}
