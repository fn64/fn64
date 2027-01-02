use super::*;
use fn64_session::save_states::{projection, restore_session};

pub(super) fn arm_vi() {
    for (reg, value) in [
        (0x00, 0x3202),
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
        assert!(fn64_abi::write_live_device_mmio(
            0xffff_ffff_a440_0000 + reg,
            value
        ));
    }
}

pub(super) fn field() {
    let next = fn64_abi::next_vi_instant().expect("armed VI");
    fn64_abi::advance_virtual_time(next.get());
}

pub(super) fn start_video() {
    use fn64_render::RenderBackend;
    let (mut backend, session) = fn64_render_wgpu::WgpuBackend::try_new().unwrap();
    backend.enable_presented_post_vi_field_delivery().unwrap();
    backend
        .create(&fn64_render::RenderConfig::ntsc(320, 240))
        .unwrap();
    fn64_abi::set_threaded_render_backend(Box::new(backend), fn64_session::GUEST_RDRAM_LEN);
    fn64_abi::set_raw_dpc_session(session);
    arm_vi();
}

#[test]
fn frozen_replay() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0x48);
        rig.save_in_game((*b"changed!", 0x22));
        start_video();
        let frozen = include_bytes!("synthetic_v26.fn64save");
        let slots = rig.slots.with_archive(&Desktop);
        let slot = session_slot(StateSlot::One);
        write_atomically(&slots.path(slot), frozen).unwrap();
        let (_, owners) = slots.read_with_meta(slot).unwrap();
        let stored = projection::separate(&owners).unwrap().0;
        assert_eq!(save_in(&owners), (*b"pattern!", 0x75));
        let run = |execute: bool| {
            let state = LoadableState::decode(&owners).unwrap();
            restore_session::<SaveStateError>(state, |_| Ok(())).unwrap();
            assert!(capture_session().unwrap() == owners);
            let before = fn64_abi::save_moment_census::field_ordinal();
            for n in 0..120 {
                if execute {
                    while fn64_abi::save_moment_census::field_ordinal() == before + n {
                        assert!(fn64_abi::run_one_step());
                    }
                } else {
                    field();
                }
            }
            assert_eq!(fn64_abi::save_moment_census::field_ordinal() - before, 120);
            let current = fn64_abi::save_state::capture_detached().unwrap().0;
            assert_eq!(save_in(&current), (*b"pattern!", 0x75));
            projection::separate(&current).unwrap().0
        };
        // A parked CPU must retain every stored register and byte through
        // 120 device fields. Executing the counter loop changes both, and
        // must produce exactly the same changes on a second replay.
        let idle = run(false);
        assert_eq!(idle.cpu, stored.cpu);
        assert!(idle.rdram == stored.rdram);
        let a = run(true);
        let b = run(true);
        assert_ne!(a.cpu.gprs, stored.cpu.gprs);
        assert!(a.rdram != stored.rdram);
        assert_eq!(a.cpu, b.cpu);
        assert!(a.rdram == b.rdram);
        assert_eq!(a.clocks, b.clocks);
        assert_eq!(std::fs::read(slots.path(slot)).unwrap(), frozen.as_slice());
    });
}

#[test]
fn post_field_dispatch_times_out_after_300_fields_without_mutating_the_guest() {
    on_shell_session_thread(|| {
        let rig = Rig::new(0x48);
        rig.save_in_game((*b"original", 0x72));
        start_video();
        let start = capture_session().unwrap();
        let run = |observe: bool| {
            let state = LoadableState::decode(&start).unwrap();
            restore_session::<SaveStateError>(state, |_| Ok(())).unwrap();
            let wait = CaptureWait::default();
            for n in 1..=300 {
                field();
                // The CPU ran after the VI walk, so this park fails K3.
                play(1);
                if observe {
                    let time = fn64_abi::sim_time();
                    if n < 300 {
                        assert!(!wait.ready().unwrap());
                    } else {
                        assert!(matches!(
                            wait.ready(),
                            Err(SaveStateError::CaptureTimeout { fields: 300 })
                        ));
                    }
                    assert_eq!(time, fn64_abi::sim_time());
                }
            }
            capture_session().unwrap()
        };
        let unobserved = run(false);
        let observed = run(true);
        assert!(observed == unobserved);
        assert_eq!(save_in(&observed), (*b"original", 0x72));
    });
}

#[test]
fn queued_slot_capture_waits_for_the_next_clean_field() {
    on_shell_session_thread(|| {
        let mut rig = Rig::new(0x42);
        rig.slots = rig.slots.with_archive(&Desktop);
        rig.save_in_game((*b"deferred", 11));
        start_video();
        let mut states = rig.open();
        let mut perf = crate::perf::Recorder::new(crate::netplay::ExecutionLane::Dynamic, None);
        let slot = session_slot(StateSlot::One);
        let time = fn64_abi::sim_time();
        states.save(StateSlot::One, None);
        assert!(states.pending_capture.is_some());
        assert!(!rig.slots.path(slot).exists());
        assert_eq!(time, fn64_abi::sim_time());
        field();
        let at_cut = fn64_abi::sim_time();
        assert!(!states.poll_capture(&mut perf));
        states.finish();
        assert!(states.pending_capture.is_none());
        assert_eq!(at_cut, fn64_abi::sim_time());
        let raw = rig.slots.read(slot).unwrap();
        assert_eq!(save_in(&raw), (*b"deferred", 11));
        assert!(fn64_abi::save_state::capture_detached().unwrap().0 == raw);
        assert_eq!(rig.slots.path(slot).extension().unwrap(), "fn64save");
    });
}

#[test]
fn legacy_slot_offers_recovery_without_starting_a_console_load() {
    on_shell_session_thread(|| {
        use fn64_ui::couch::UnloadableReason;
        let rig = Rig::new(0x28);
        let bytes = include_bytes!(
            "../../../../../fn64-save-format/fixtures/legacy/v25_fn64sta2.fn64state"
        );
        let rom = crate::legacy::recover_from_bytes(bytes).unwrap().rom_sha256;
        let slots = StateSlots::new(rig._dir.path(), rom).with_archive(&Desktop);
        let slot = session_slot(StateSlot::One);
        let path = slots.path(slot).with_extension("fn64state");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        let mut states = SaveStates::new(slots, rig.save.clone(), Rc::downgrade(&rig.pak));
        let card = states.board().snapshot().slots[0].clone().unwrap();
        assert!(!card.loadable);
        assert_eq!(card.unloadable_reason, Some(UnloadableReason::Development));
        let mut perf = crate::perf::Recorder::new(crate::netplay::ExecutionLane::Dynamic, None);
        let before = capture_session().unwrap();
        assert!(!states.restore(Restore::Slot(StateSlot::One), None, &mut perf));
        assert_eq!(perf.load_count(), 0);
        assert!(capture_session().unwrap() == before);
        assert!(states.undo.is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), bytes.as_slice());
        let recovered = std::fs::read(path.with_extension("recovered.fn64save")).unwrap();
        let report = crate::container::inspect_archive(&recovered, None);
        assert_eq!(
            report.status,
            crate::container::ArchiveStatus::ReadyMediaOnly
        );
        assert_eq!(report.recovered_media.len(), 3);
    });
}
