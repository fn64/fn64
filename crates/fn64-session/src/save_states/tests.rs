use super::*;
use crate::synthetic_kernel::{synthetic_kernel, COUNTERS};
use crate::{on_session_thread, StartOptions, GUEST_RDRAM_LEN};
use fn64_render::RenderBackend as _;
use fn64_runtime::CacheModel;

const FIELDS_BEFORE_SAVE: usize = 7;
const FIELDS_COMPARED: usize = 120;

/// Holds the host to the DMA order the production backend asserts, and to a
/// timeline restart before any identity comes back.
#[derive(Default)]
struct OrderedAudio {
    queued: Vec<u64>,
    started: u64,
}

impl fn64_audio::AudioBackend for OrderedAudio {
    fn create(&mut self, _: &fn64_audio::AudioConfig) -> Result<(), fn64_audio::AudioError> {
        Ok(())
    }
    fn queue_samples(
        &mut self,
        _: fn64_audio::GuestPcm16<'_>,
    ) -> Result<(), fn64_audio::AudioError> {
        panic!("every AI buffer has a DMA identity")
    }
    fn queue_dma(
        &mut self,
        id: fn64_runtime::AiDmaId,
        _: fn64_audio::GuestPcm16<'_>,
    ) -> Result<(), fn64_audio::AudioError> {
        assert!(self.queued.last().is_none_or(|last| *last < id.get()));
        self.queued.push(id.get());
        Ok(())
    }
    fn notify_dma_started(
        &mut self,
        start: fn64_runtime::AiDmaStart,
    ) -> Result<(), fn64_audio::AudioError> {
        assert!(self.started < start.id.get() && self.queued.contains(&start.id.get()));
        self.started = start.id.get();
        Ok(())
    }
    fn restart_timeline(&mut self) {
        *self = Self::default();
    }
    fn frames_remaining(&self) -> Result<fn64_audio::HostFrameCount, fn64_audio::AudioError> {
        Ok(fn64_audio::HostFrameCount::new(0))
    }
    fn set_frequency(&mut self, _: fn64_audio::GuestSampleRateHz) {}
}

/// Boot the synthetic kernel with the production renderer on this thread.
fn boot() {
    boot_cartridge(synthetic_kernel(), CacheModel::Coherent);
}

fn boot_cartridge(prepared: crate::PreparedRom, caches: CacheModel) {
    boot_cartridge_with(prepared, caches, |config| {
        let (mut backend, session) = fn64_render_wgpu::WgpuBackend::try_new().expect("GPU adapter");
        backend.enable_presented_post_vi_field_delivery().expect("post-VI delivery");
        backend.create(config).expect("create renderer");
        fn64_abi::set_threaded_render_backend(Box::new(backend), GUEST_RDRAM_LEN);
        fn64_abi::set_raw_dpc_session(session);
    });
}

fn boot_cartridge_with(
    prepared: crate::PreparedRom,
    caches: CacheModel,
    set_renderer: impl FnOnce(&fn64_render::RenderConfig),
) {
    let tv_type = prepared.tv_type();
    let save_type = prepared.inferred_save_type();
    let installed = prepared.install();
    crate::configure_interactive_observation();
    fn64_abi::set_audio_task_lle_accuracy();
    fn64_abi::set_audio_backend(Box::new(OrderedAudio::default()), GUEST_RDRAM_LEN);
    match save_type {
        Some(ty) => fn64_abi::set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(ty))),
        None => fn64_abi::configure_no_cartridge_save(),
    }
    installed.bind_flash_handle();
    set_renderer(&fn64_render::RenderConfig::for_tv(320, 240, tv_type));
    installed.start(StartOptions { caches, ..StartOptions::default() }).expect("start");
}

fn restore(state: LoadableState) -> Result<(), SaveStateError> {
    restore_session(state, |_| Ok(()))
}

fn run_field() {
    let vi_interrupts = || fn64_abi::device_trace_summary().vi_interrupts;
    let start = vi_interrupts();
    while vi_interrupts() == start {
        assert!(fn64_abi::run_one_step());
    }
}

fn read_u32(offset: u32) -> u32 {
    fn64_abi::with_registered_physical_rdram_read(|rdram| {
        rdram.read_u32(fn64_runtime::RdramAddr::from_offset(offset))
    })
    .expect("live RDRAM")
}

/// Digest of the whole machine at every field, then of the encoded state.
fn run_and_digest(fields: usize) -> Vec<String> {
    let mut digests: Vec<String> = (0..fields)
        .map(|_| {
            run_field();
            let mut rdram = Vec::new();
            fn64_abi::with_registered_physical_rdram_read(|live| {
                live.copy_storage_range(0, GUEST_RDRAM_LEN, &mut rdram)
            })
            .expect("live RDRAM");
            let screen = match fn64_abi::take_presented_post_vi_field() {
                Some(fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. }) => {
                    format!("{:x}", Sha256::digest(field.rgba8()))
                }
                Some(fn64_abi::PresentedPostViFieldDelivery::Unsupported { .. }) => {
                    panic!("the renderer declined to present")
                }
                None => "none".to_string(),
            };
            format!("t={} rdram={:x} screen={screen}", fn64_abi::sim_time(), Sha256::digest(&rdram))
        })
        .collect();
    let state = capture_session().expect("capture the final machine");
    digests.push(format!("{:x}", Sha256::digest(&state)));
    digests
}

fn boot_to_save_point() {
    boot();
    (0..FIELDS_BEFORE_SAVE).for_each(|_| run_field());
}

#[test]
fn clean_frame_readback_is_detached() {
    on_session_thread(|| {
        boot_to_save_point();
        let wait = CaptureWait::default();
        for _ in 0..12 {
            if wait.ready().unwrap() {
                let before = fn64_abi::sim_time();
                let a = fn64_abi::save_state::capture_detached().unwrap().0;
                let b = fn64_abi::save_state::capture_detached().unwrap().0;
                assert!(a == b);
                let (machine, media) = projection::separate(&a).unwrap();
                let reconstructed = projection::join(machine, media).unwrap();
                assert_eq!(a.iter().zip(&reconstructed).position(|(a, b)| a != b), None);
                assert_eq!(a.len(), reconstructed.len());
                assert_eq!(before, fn64_abi::sim_time());
                return;
            }
            // Let device deadlines pass while the test CPU remains parked.
            // Its PI handler would otherwise launch another DMA immediately.
            let next = fn64_abi::next_vi_instant().unwrap();
            fn64_abi::advance_virtual_time(next.get());
        }
        panic!("the synthetic kernel never reached a clean frame");
    });
}

fn assert_same_timeline(name: &str, expected: &[String], actual: &[String]) {
    assert_eq!(expected.len(), FIELDS_COMPARED + 1);
    assert_eq!(expected.len(), actual.len());
    for (field, (a, b)) in expected.iter().zip(actual).enumerate() {
        assert_eq!(a, b, "{name} diverged at field {field}");
    }
}

#[test]
fn rcp_history_does_not_change_the_guest_timeline_or_saved_machine() {
    let run = |observe| {
        on_session_thread(move || {
            boot_to_save_point();
            if observe {
                fn64_runtime::rcp_trace::start(4096, 0..u32::MAX, fn64_abi::sim_time());
            }
            let result = run_and_digest(FIELDS_COMPARED);
            if observe {
                let trace = fn64_runtime::rcp_trace::finish().unwrap();
                assert!(trace.records.iter().any(|r| matches!(
                    r.event,
                    fn64_runtime::rcp_trace::Event::Device { .. }
                )));
            }
            result
        })
    };
    assert_same_timeline("RCP observation", &run(false), &run(true));
}

/// The session that saved, the same session after loading, a new session that
/// loaded the file, and one that never saved must all run the same 120 fields.
#[test]
fn a_loaded_session_replays_120_fields_bit_for_bit() {
    let (state, saved, loaded) = on_session_thread(|| {
        boot_to_save_point();
        let state = capture_session().expect("capture");
        let saved = run_and_digest(FIELDS_COMPARED);
        for source in [0, 2, 3, 4, 5] {
            let serviced = read_u32((COUNTERS & 0xff_ffff) + 4 * source);
            assert!(serviced > 100, "interrupt source {source} ran {serviced} times");
        }
        LoadableState::decode(&state).and_then(restore).expect("restore");
        (state, saved, run_and_digest(FIELDS_COMPARED))
    });
    let distinct: std::collections::HashSet<_> = saved.iter().collect();
    assert_eq!(distinct.len(), saved.len(), "the guest must keep changing");
    assert!(saved[1..FIELDS_COMPARED].iter().all(|field| !field.ends_with("none")));
    assert_same_timeline("the loaded session", &saved, &loaded);

    let root = tempfile::tempdir().expect("tempdir");
    let slots = StateSlots::new(root.path(), ROM);
    slots.write(StateSlot::default(), &state).expect("write");
    let from_disk = slots.read(StateSlot::default()).expect("read");
    let fresh = on_session_thread(move || {
        boot();
        LoadableState::decode(&from_disk).and_then(restore).expect("restore");
        run_and_digest(FIELDS_COMPARED)
    });
    assert_same_timeline("a fresh session", &saved, &fresh);

    let unsaved = on_session_thread(|| {
        boot_to_save_point();
        run_and_digest(FIELDS_COMPARED)
    });
    assert_same_timeline("a session that never saved", &saved, &unsaved);
}

/// Stepping every word takes longer, so there are fewer fields.
const EXACT_FIELDS_COMPARED: usize = 5;

fn boot_exact() {
    boot_cartridge(synthetic_kernel(), CacheModel::Exact);
}

/// The counters live in dirty lines that RDRAM lacks, so a state without the
/// caches would lose them.
#[test]
fn a_loaded_session_with_exact_caches_replays_bit_for_bit() {
    const MI_MODE: u64 = 0xffff_ffff_a430_0000;
    let replay = || {
        assert_eq!(fn64_abi::fn64_c_mmio_read_w(MI_MODE), 0x9f);
        run_and_digest(EXACT_FIELDS_COMPARED)
    };
    let (state, saved, loaded) = on_session_thread(move || {
        boot_exact();
        (0..3).for_each(|_| run_field());
        assert_eq!(read_u32((COUNTERS & 0xff_ffff) + 4 * 3), 0, "the VI count is in its line");
        fn64_abi::fn64_c_mmio_write_w(MI_MODE, 0x11f);
        let state = capture_session().expect("capture");
        let saved = replay();
        LoadableState::decode(&state).and_then(restore).expect("restore");
        (state, saved, replay())
    });
    assert_eq!(saved, loaded, "the loaded session");
    let fresh = on_session_thread(move || {
        boot_exact();
        LoadableState::decode(&state).and_then(restore).expect("restore");
        replay()
    });
    assert_eq!(saved, fresh, "a fresh session");
}

#[test]
fn a_state_without_the_caches_of_this_session_is_refused() {
    use fn64_cpu_runtime::primary_cache;
    on_session_thread(|| {
        boot_exact();
        run_field();
        let refused = |state: &[u8]| {
            LoadableState::decode(state).and_then(restore).unwrap_err().to_string()
        };
        let exact = capture_session().expect("capture");
        primary_cache::select_exact(false);
        let coherent = capture_session().expect("capture");
        let error = refused(&exact);
        assert!(error.contains("another model of the CPU caches"), "{error}");
        primary_cache::select_exact(true);
        let error = refused(&coherent);
        assert!(error.contains("another model of the CPU caches"), "{error}");
    });
}

/// Runs [`diagnostics_child`] in its own process, because the switches are
/// read from the environment at boot, and returns its lines.
fn diagnostics_run(env: &[(&str, &str)]) -> Vec<String> {
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "save_states::tests::diagnostics_child", "--nocapture"])
        .env(DIAGNOSTICS_CHILD, "1")
        .envs(env.iter().copied())
        .output()
        .expect("child process");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{env:?}: {stderr}");
    assert_eq!(stderr.contains("[exception-forensics] vector_writes="), !env.is_empty(), "{stderr}");
    String::from_utf8(output.stdout)
        .expect("UTF-8")
        .lines()
        .filter_map(|line| line.strip_prefix("LINE ").map(str::to_owned))
        .collect()
}

const DIAGNOSTICS_CHILD: &str = "FN64_SESSION_TEST_DIAGNOSTICS_CHILD";

/// The first line says how a load went, the rest are [`run_and_digest`]'s.
#[test]
fn diagnostics_child() {
    if std::env::var_os(DIAGNOSTICS_CHILD).is_none() {
        return;
    }
    let lines = on_session_thread(|| {
        fn64_diag::arm();
        boot_to_save_point();
        let state = capture_session().expect("a save changes nothing and is allowed");
        let load = || LoadableState::decode(&state).expect("decode");
        let before = fn64_abi::sim_time();
        let through_session = restore(load());
        let loaded = match (&through_session, load().restore()) {
            (Ok(()), Ok(())) => "loaded".to_owned(),
            (Err(session), Err(direct)) => {
                assert!(matches!(session, SaveStateError::Unsupported(_)), "{session}");
                assert_eq!(session.to_string(), direct.to_string());
                assert_eq!(fn64_abi::sim_time(), before, "a refusal does not run the guest");
                session.to_string()
            }
            mixed => panic!("{mixed:?}"),
        };
        let mut lines = vec![loaded];
        lines.extend(run_and_digest(FIELDS_COMPARED));
        lines
    });
    // libtest can leave its own text on the current line.
    println!();
    lines.iter().for_each(|line| println!("LINE {line}"));
}

/// Two folders for snapshots, which exist only on Unix.
fn snapshot_folders() -> Vec<tempfile::TempDir> {
    #[cfg(not(unix))]
    return Vec::new();
    #[cfg(unix)]
    [(); 2]
        .map(|()| {
            use std::os::unix::fs::PermissionsExt as _;
            let folder = tempfile::tempdir().expect("tempdir");
            std::fs::set_permissions(folder.path(), std::fs::Permissions::from_mode(0o700))
                .expect("owner-only folder");
            folder
        })
        .into()
}

fn snapshots(folder: &tempfile::TempDir) -> (&str, &str) {
    ("FN64_EXC_SNAPSHOTS", folder.path().to_str().expect("UTF-8 path"))
}

/// Their records follow one timeline, so a load has no place in them. Apart
/// from that refusal the guest cannot tell that any of them is on.
#[test]
fn exception_diagnostics_refuse_a_load_and_change_nothing_else() {
    let vectors = ("FN64_EXC_VECTOR_WATCH", "1");
    let storm = ("FN64_EXC_STORM_CUTOFF", "1");
    let ram = ("FN64_EXC_RAM_WATCH", "0x0..0x800000");
    let mut switches =
        vec![vec![], vec![vectors], vec![ram], vec![storm], vec![vectors, ram, storm]];
    let folders = snapshot_folders();
    if let [alone, with_all] = &folders[..] {
        switches[4].push(snapshots(with_all));
        switches.push(vec![snapshots(alone)]);
    }
    let runs: Vec<_> = std::thread::scope(|scope| {
        let runs: Vec<_> =
            switches.iter().map(|env| scope.spawn(move || diagnostics_run(env))).collect();
        runs.into_iter().map(|run| run.join().expect("run")).collect()
    });
    let (off, on) = runs.split_first().expect("runs");
    assert_eq!(off[0], "loaded");
    for (env, run) in switches[1..].iter().zip(on) {
        assert!(
            run[0].starts_with("save states are not available: ") && run[0].contains("FN64_EXC_"),
            "{env:?}: {}",
            run[0]
        );
        assert_same_timeline(&format!("a session with {env:?}"), &off[1..], &run[1..]);
    }
}

/// A payload that decodes but cannot belong to this session, or that stops
/// anywhere, is refused with the session untouched.
#[test]
fn a_refused_load_leaves_the_session_unchanged() {
    on_session_thread(|| {
        boot_to_save_point();
        let state = capture_session().expect("capture");
        for len in (0..state.len()).step_by(state.len() / 61) {
            assert!(matches!(
                LoadableState::decode(&state[..len]).err(),
                Some(SaveStateError::Malformed(_))
            ));
        }
        // A session with another save device.
        fn64_abi::set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
            fn64_runtime::SaveType::Eeprom4k,
        )));
        let before = capture_session().expect("capture");
        let error = LoadableState::decode(&state).and_then(restore).unwrap_err();
        assert!(matches!(error, SaveStateError::Incompatible(_)), "{error}");
        assert_eq!(capture_session().expect("capture"), before);
    });
}

/// The round trip on a cartridge of your own: `FN64_SAVE_STATE_ROM` names it,
/// `FN64_SAVE_STATE_FIELDS` how long it runs before the save (default 600).
#[test]
#[ignore = "needs a ROM"]
fn a_supplied_rom_replays_120_fields_bit_for_bit() {
    let path = std::env::var_os("FN64_SAVE_STATE_ROM").expect("FN64_SAVE_STATE_ROM");
    let fields = std::env::var("FN64_SAVE_STATE_FIELDS")
        .map_or(600, |fields| fields.parse().expect("a field count"));
    let boot = move || {
        let rom = std::fs::read(&path).expect("read ROM");
        let prepared = crate::PreparedRom::discover(&rom, Default::default()).expect("discover");
        boot_cartridge(prepared, CacheModel::Coherent);
    };
    let boot_again = boot.clone();
    let (state, saved, loaded) = on_session_thread(move || {
        boot();
        (0..fields).for_each(|_| run_field());
        let state = capture_session().expect("capture");
        let saved = run_and_digest(FIELDS_COMPARED);
        LoadableState::decode(&state).and_then(restore).expect("restore");
        (state, saved, run_and_digest(FIELDS_COMPARED))
    });
    assert_same_timeline("the loaded session", &saved, &loaded);
    let fresh = on_session_thread(move || {
        boot_again();
        LoadableState::decode(&state).and_then(restore).expect("restore");
        run_and_digest(FIELDS_COMPARED)
    });
    assert_same_timeline("a fresh session", &saved, &fresh);
}

/// The guest writes its save while the load settles: the backup hook must find
/// those bytes in the save file, before the state replaces them.
#[test]
fn a_save_that_lands_while_a_load_settles_is_on_disk_before_the_load_applies() {
    const WRITTEN: [u8; 8] = *b"progress";
    on_session_thread(|| {
        let root = tempfile::tempdir().expect("temp dir");
        let save = root.path().join("game.sav");
        boot_to_save_point();
        fn64_abi::set_save(Box::new(
            fn64_runtime::FileSaveStorage::open_for_device(&save, fn64_runtime::SaveType::Eeprom4k)
                .expect("save file"),
        ));
        let state = capture_session().expect("capture");

        let mut buffer = [0u32; 2];
        for (word, bytes) in buffer.iter_mut().zip(WRITTEN.chunks_exact(4)) {
            *word = u32::from_be_bytes(bytes.try_into().unwrap());
        }
        let mut ctx = fn64_abi::RecompContext::zeroed();
        ctx.r6 = 0xffff_ffff_8000_0000;
        // SAFETY: the call reads one eight-byte block at the start of `buffer`.
        unsafe { fn64_abi::osEepromWrite_recomp(buffer.as_mut_ptr().cast(), &mut ctx) };
        assert_eq!(ctx.r2, 0, "the chip accepted the block");
        let on_disk = || std::fs::read(&save).expect("save file")[..8].to_vec();
        assert_eq!(on_disk(), [0xff; 8], "the block is latched, not programmed");

        let load = || LoadableState::decode(&state).expect("decode");
        let cancelled = restore_session(load(), |state| {
            assert_eq!(on_disk(), WRITTEN);
            assert_eq!(state.cartridge_save().expect("save")[..8], [0xff; 8]);
            Err(SaveStateError::Busy("the backup failed"))
        });
        assert!(matches!(cancelled, Err(SaveStateError::Busy("the backup failed"))));
        assert_eq!(on_disk(), WRITTEN, "a failed backup cancels the load");
        restore(load()).expect("restore");
        assert_eq!(on_disk(), [0xff; 8]);
    });
}

/// A save the chip is still programming would settle first, so the refusal has
/// to come before that.
#[test]
fn a_state_for_another_accessory_is_refused_before_the_guest_runs() {
    on_session_thread(|| {
        boot_to_save_point();
        fn64_abi::set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
            fn64_runtime::SaveType::Eeprom4k,
        )));
        let state = capture_session().expect("capture");
        attach_pak_filled(1);
        write_eeprom_block(*b"progress");
        let time = fn64_abi::sim_time();
        let refused = restore_session(LoadableState::decode(&state).expect("decode"), |_| {
            panic!("nothing may be backed up for a load that cannot happen")
        });
        assert!(matches!(refused, Err(SaveStateError::Incompatible(_))));
        assert_eq!(fn64_abi::sim_time(), time);
        assert!(load_blocker().is_some(), "the chip is still at it");
    });
}

#[test]
fn a_state_holds_what_the_rdp_policy_charges_by_and_loads_only_under_it() {
    let state = on_session_thread(|| {
        boot_to_save_point();
        capture_session().expect("capture")
    });
    let name = b"fn64.rdp-retirement.work.v3";
    let at = state
        .windows(name.len())
        .position(|bytes| bytes == name)
        .expect("the policy");
    // The last fill's modes, scissor and color image. The guest loads no texture.
    let registers = &state[at + name.len()..][..3 * 9 + 1];
    assert_eq!(
        registers.iter().step_by(9).copied().collect::<Vec<_>>(),
        [1, 1, 1, 0]
    );
    let mut other = state.clone();
    other[at + name.len() - 1] = b'2';

    on_session_thread(move || {
        boot();
        let time = fn64_abi::sim_time();
        let refused = restore_session(LoadableState::decode(&other).expect("decode"), |_| {
            panic!("nothing may be backed up for a load that cannot happen")
        });
        assert!(matches!(refused, Err(SaveStateError::Incompatible(_))));
        assert_eq!(fn64_abi::sim_time(), time);
        LoadableState::decode(&state)
            .and_then(restore)
            .expect("restore");
        assert!(
            capture_session().expect("capture") == state,
            "a load must keep all of it"
        );
    });
}

/// States of this session, made on the issue clock and then altered so that
/// they decode but can never load, each with part of the reason.
fn states_that_cannot_fit() -> [(Vec<u8>, &'static str); 3] {
    use fn64_cpu_runtime::cpi;
    cpi::set_issue_timing(None);
    let other_clock = capture_session().expect("capture");
    cpi::set_issue_timing(Some(cpi::TransferPolicy::Carry));
    let state = capture_session().expect("capture");
    let name = state
        .windows(8)
        .position(|at| at == b"issue-v2")
        .expect("clock name");
    let tags = name + 8;
    assert_eq!(state[tags..tags + 8], 512u64.to_le_bytes());
    let mut older_revision = state.clone();
    older_revision[tags - 1] = b'1';
    let mut short_cache = state;
    short_cache[tags..tags + 8].copy_from_slice(&511u64.to_le_bytes());
    short_cache.drain(tags + 8..tags + 12);
    [
        (other_clock, "another CPU clock"),
        (older_revision, "another CPU clock"),
        (short_cache, "instruction cache"),
    ]
}

/// Settling would commit the pending save, and making room for a new entry
/// would rename the old ones, so the refusal has to come before both.
fn assert_refused_without_a_trace(
    route: &str,
    (state, reason): (&[u8], &str),
    save: &Path,
    dir: &Path,
) {
    let names = UndoRing::new(dir.to_path_buf(), ROM);
    let file = encode_file_with_meta(ROM, &SlotMeta::default(), state);
    let highest = u64::MAX / 2;
    for path in [names.path_for(highest), names.redo_path_for(highest - 1)] {
        write_atomically(&path, &file).expect("write entry");
    }
    let everything = || {
        let history: std::collections::BTreeMap<_, _> = std::fs::read_dir(dir)
            .expect("history")
            .map(|entry| entry.expect("entry").path())
            .map(|path| (path.clone(), std::fs::read(path).expect("read")))
            .collect();
        (
            fn64_abi::sim_time(),
            std::fs::read(save).expect("save file"),
            history,
        )
    };
    let mut ring = UndoRing::open(dir.to_path_buf(), ROM);
    assert_eq!((ring.len(), ring.redo_len()), (1, 1));
    let before = everything();
    let mut hooks = 0;
    let hook = |_: &LoadableState| {
        hooks += 1;
        Ok::<(), io::Error>(())
    };
    let meta = SlotMeta::default();
    let refused = match route {
        "load" => {
            let state = LoadableState::decode(state).expect("decode");
            ring.load_with_undo(state, meta, hook).map(drop)
        }
        "undo" => ring.undo_load(meta, hook).map(drop),
        _ => ring.redo_load(meta, hook).map(drop),
    }
    .expect_err("nothing may load")
    .to_string();
    let after = everything();
    assert_eq!(after.0, before.0, "{route}: the guest ran");
    assert!(after.1 == before.1, "{route}: the save file changed");
    assert!(after.2.keys().eq(before.2.keys()), "{route}: {:?}", after.2.keys());
    assert!(after.2 == before.2, "{route}: the history changed");
    assert_eq!(hooks, 0, "{route}");
    assert!(refused.contains(reason), "{route}: {refused}");
    assert!(load_blocker().is_some(), "the chip is still at it");
}

/// Give the session a save file on disk, and return its path.
fn save_to_disk(root: &tempfile::TempDir) -> PathBuf {
    let path = root.path().join("game.sav");
    fn64_abi::set_save(Box::new(
        fn64_runtime::FileSaveStorage::open_for_device(&path, fn64_runtime::SaveType::Eeprom4k)
            .expect("save file"),
    ));
    path
}

fn a_state_that_cannot_fit_changes_nothing(route: &'static str) {
    on_session_thread(move || {
        let root = tempfile::tempdir().expect("temp dir");
        boot_to_save_point();
        let save = save_to_disk(&root);
        let states = states_that_cannot_fit();
        write_eeprom_block(*b"progress");
        for (case, (state, reason)) in states.iter().enumerate() {
            let dir = root.path().join(format!("history-{case}"));
            assert_refused_without_a_trace(route, (state, reason), &save, &dir);
        }
    });
}

/// The reference renderer can neither save nor load its state, and the shell
/// can fall back to it. An intact save made with the GPU renderer must not get
/// further there than a damaged one.
#[test]
fn a_gpu_renderers_state_is_refused_on_the_reference_renderer() {
    let state = on_session_thread(|| {
        boot_with_eeprom();
        capture_session().expect("capture")
    });
    for route in ["load", "undo", "redo"] {
        let state = state.clone();
        on_session_thread(move || {
            let root = tempfile::tempdir().expect("temp dir");
            boot_cartridge_with(synthetic_kernel(), CacheModel::Coherent, |config| {
                let mut backend = fn64_render_reference::ReferenceBackend::new()
                    .with_f3dex2()
                    .with_clear_color([0, 0, 0, 255]);
                backend.create(config).expect("create renderer");
                fn64_abi::set_render_backend(Box::new(backend), GUEST_RDRAM_LEN);
            });
            (0..FIELDS_BEFORE_SAVE).for_each(|_| run_field());
            let save = save_to_disk(&root);
            write_eeprom_block(*b"progress");
            let dir = root.path().join("undo");
            assert_refused_without_a_trace(route, (&state, "renderer"), &save, &dir);
        });
    }
}

#[test]
fn a_load_that_cannot_fit_is_refused_before_the_guest_runs_or_a_file_moves() {
    a_state_that_cannot_fit_changes_nothing("load");
}

#[test]
fn an_undo_that_cannot_fit_is_refused_before_the_guest_runs_or_a_file_moves() {
    a_state_that_cannot_fit_changes_nothing("undo");
}

#[test]
fn a_redo_that_cannot_fit_is_refused_before_the_guest_runs_or_a_file_moves() {
    a_state_that_cannot_fit_changes_nothing("redo");
}

/// The entry an undo restores can get a new number on the way, and the ones
/// above it that do not fit are passed over under either number.
#[test]
fn an_undo_past_an_entry_that_does_not_fit_can_renumber_both() {
    on_session_thread(|| {
        boot_with_eeprom();
        let [_, (misfit, _), _] = states_that_cannot_fit();
        let [oldest, target] = [1, 2].map(|n| next_state_with_save([n; 8]));
        run_field();
        let live = capture_session().expect("capture");
        let root = tempfile::tempdir().expect("temp dir");
        let dir = root.path().join("undo");
        let highest = u64::MAX / 2;
        let names = UndoRing::new(dir.clone(), ROM);
        let file = |state: &[u8]| encode_file_with_meta(ROM, &SlotMeta::default(), state);
        for (seq, state) in [(5, &oldest), (highest - 1, &target), (highest, &misfit)] {
            write_atomically(&names.path_for(seq), &file(state)).expect("write entry");
        }
        let mut ring = UndoRing::open(dir.clone(), ROM);
        let ok = |_: &LoadableState| Ok::<(), io::Error>(());
        let done = ring.undo_load(SlotMeta::default(), ok).expect("undo");
        assert_eq!((done.skipped_unrestorable, done.not_persisted), (1, None));
        assert!(capture_session().expect("capture") == target);
        assert_eq!((ring.len(), ring.redo_len()), (1, 1));
        let kept: Vec<Vec<u8>> = UndoRing::open(dir, ROM)
            .entries()
            .map(|entry| ring.read_seq(entry.seq).expect("read"))
            .collect();
        assert!(kept == [oldest, misfit], "only the restored entry is gone");
        ring.redo_load(SlotMeta::default(), ok).expect("redo");
        assert!(capture_session().expect("capture") == live);
    });
}

const ROM: [u8; 32] = [7; 32];

#[test]
fn an_oversized_slot_file_is_refused_without_reading_it_whole() {
    let root = tempfile::tempdir().expect("temp dir");
    let slots = StateSlots::new(root.path(), ROM);
    slots.write(StateSlot::One, b"session").expect("write");
    // NTFS reserves space on set_len unless the file was explicitly made
    // sparse. Exercise the first forbidden length there and a huge hole on Unix.
    let oversized = if cfg!(windows) { MAX_FILE_BYTES + 1 } else { 1 << 40 };
    std::fs::File::options()
        .write(true)
        .open(slots.path(StateSlot::One))
        .and_then(|file| file.set_len(oversized))
        .expect("grow the file");
    assert!(matches!(slots.read(StateSlot::One), Err(StateFileError::Damaged)));
}

#[test]
fn a_state_file_opens_only_for_its_own_game() {
    let file = encode_file(ROM, b"session");
    assert_eq!(decode_file(ROM, &file).expect("own game"), b"session");
    assert!(matches!(decode_file([8; 32], &file), Err(StateFileError::OtherRom)));
}

#[test]
fn both_envelopes_refuse_old_state_formats_without_rewriting_the_slot() {
    let root = tempfile::tempdir().expect("temp dir");
    let slots = StateSlots::new(root.path(), ROM);
    let path = slots.path(StateSlot::One);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for mut file in [
        encode_file(ROM, b"session"),
        encode_file_with_meta(ROM, &SlotMeta::default(), b"session"),
    ] {
        for version in 1..FORMAT_VERSION {
            file[8..12].copy_from_slice(&version.to_le_bytes());
            std::fs::write(&path, &file).unwrap();
            assert!(matches!(
                slots.read(StateSlot::One),
                Err(StateFileError::OtherFormat { found }) if found == version
            ));
            assert!(matches!(
                read_file_meta(ROM, &path),
                Err(StateFileError::OtherFormat { found }) if found == version
            ));
            assert_eq!(std::fs::read(&path).unwrap(), file);
        }
    }
}

#[test]
fn every_truncation_and_flipped_bit_is_refused() {
    let file = encode_file(ROM, &[0x5a; 300]);
    for len in 0..file.len() {
        assert!(decode_file(ROM, &file[..len]).is_err(), "truncated to {len}");
    }
    for bit in 0..file.len() * 8 {
        let mut damaged = file.clone();
        damaged[bit / 8] ^= 1 << (bit % 8);
        assert!(decode_file(ROM, &damaged).is_err(), "bit {bit}");
    }
    assert!(matches!(decode_file(ROM, b"not a state"), Err(StateFileError::NotAState)));
    let mut newer = file;
    newer[8..12].copy_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
    assert!(matches!(
        decode_file(ROM, &newer),
        Err(StateFileError::OtherFormat { found }) if found == FORMAT_VERSION + 1
    ));
}

#[test]
fn slots_are_separate_files_under_the_rom_digest() {
    let root = tempfile::tempdir().expect("temp dir");
    let slots = StateSlots::new(root.path(), ROM);
    assert_eq!(
        slots.path(StateSlot::Three),
        root.path().join("07".repeat(32)).join("slot-3.checkpoint")
    );
    assert_eq!(slots.saved_at(), [None; 4]);
    assert!(matches!(slots.read(StateSlot::Two), Err(StateFileError::Empty)));
    slots.write(StateSlot::Two, b"old").expect("write");
    slots.write(StateSlot::Two, b"new").expect("overwrite");
    assert_eq!(slots.read(StateSlot::Two).expect("read"), b"new");
    assert_eq!(slots.saved_at().map(|at| at.is_some()), [false, true, false, false]);
    // No temporary file is left behind.
    let files = std::fs::read_dir(slots.path(StateSlot::Two).parent().unwrap()).unwrap().count();
    assert_eq!(files, 1);
}

fn sample_thumbnail(seed: u8) -> SlotThumbnail {
    let mut rgba = vec![0u8; THUMBNAIL_RGBA_LEN];
    for (i, px) in rgba.chunks_exact_mut(4).enumerate() {
        px[0] = seed.wrapping_add((i % 251) as u8);
        px[1] = seed.wrapping_mul(3).wrapping_add(((i / 160) % 251) as u8);
        px[2] = seed ^ 0x5a;
        px[3] = 0xff;
    }
    SlotThumbnail::new(THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT, rgba).expect("valid 160x120 thumbnail")
}

fn write_eeprom_block(bytes: [u8; 8]) {
    let mut buffer = [0u32; 2];
    for (word, chunk) in buffer.iter_mut().zip(bytes.chunks_exact(4)) {
        *word = u32::from_be_bytes(chunk.try_into().unwrap());
    }
    let mut ctx = fn64_abi::RecompContext::zeroed();
    ctx.r6 = 0xffff_ffff_8000_0000;
    // SAFETY: reads one 8-byte EEPROM block from `buffer`.
    unsafe { fn64_abi::osEepromWrite_recomp(buffer.as_mut_ptr().cast(), &mut ctx) };
    assert_eq!(ctx.r2, 0, "EEPROM accepted block write");
}

fn attach_pak_filled(byte: u8) {
    let mut image = vec![byte; fn64_runtime::pfs::PFS_BANK_CAPACITY];
    image[0] = byte ^ 0xaa;
    let pak = fn64_runtime::ControllerPak::from_raw_image(image.into_boxed_slice())
        .expect("valid Controller Pak image");
    fn64_abi::attach_controller_pak(0, pak);
}

fn port_one() -> (fn64_runtime::PortState, fn64_runtime::AccessoryLink) {
    let pif = fn64_abi::host_evidence_snapshot().runtime_peripherals.peripherals.pif;
    (pif.ports[0], pif.accessory_links[0])
}

/// Save and load three times, as a player would between two button presses.
/// The game never asks about its accessory in between.
fn save_and_load_during_play() {
    let expected = port_one();
    for _ in 0..3 {
        let state = capture_session().expect("save during a swap");
        assert_eq!(port_one(), expected, "saving changes nothing");
        run_field();
        restore(LoadableState::decode(&state).expect("decode")).expect("load during a swap");
        assert_eq!(port_one(), expected);
        assert_eq!(capture_session().expect("save again"), state);
    }
}

#[test]
fn a_session_can_be_saved_and_loaded_at_every_point_of_an_accessory_swap() {
    use fn64_abi::{AccessorySwap, SwapStep};
    use fn64_runtime::{AccessoryLink, ControllerPort, PortState, SwapAccessory};
    let request = |accessory| {
        AccessorySwap::request(ControllerPort::PORT_1, accessory).expect("request")
    };
    let resume = || AccessorySwap::unfinished(ControllerPort::PORT_1);
    let step = |swap: AccessorySwap| {
        run_field();
        swap.advance(|| Ok(()))
    };
    let finish = move |mut swap: AccessorySwap| loop {
        match step(swap) {
            SwapStep::Waiting(next) => swap = next,
            SwapStep::Inserted => break,
            other => panic!("{other:?}"),
        }
    };
    on_session_thread(move || {
        boot();
        fn64_abi::attach_controller_pak(0, fn64_runtime::ControllerPak::new());
        run_field();
        let with_pak = capture_session().expect("save before the swap");

        let mut swap = request(SwapAccessory::RumblePak);
        save_and_load_during_play();
        while resume().is_none() {
            swap = match step(swap) {
                SwapStep::Waiting(next) => next,
                other => panic!("{other:?}"),
            };
        }
        save_and_load_during_play();
        let empty = capture_session().expect("save with an empty slot");
        finish(swap);
        let changed = (PortState::StandardControllerRumblePak, AccessoryLink::Unidentified);
        assert_eq!(port_one(), changed);
        save_and_load_during_play();
        let unread = capture_session().expect("save before the game looks");

        // Loading brings the empty slot back, and the host finishes that swap.
        restore(LoadableState::decode(&empty).expect("decode")).expect("load");
        assert_eq!(capture_session().expect("save"), empty);
        finish(resume().expect("the loaded swap is unfinished"));
        assert_eq!(port_one(), changed);

        // A load can also end a swap that is under way.
        restore(LoadableState::decode(&unread).expect("decode")).expect("load");
        assert_eq!(resume(), None);

        // Any PFS call identifies the accessory, here as the wrong device.
        let mut buffer = [0u32; 0x40];
        let mut ctx = fn64_abi::RecompContext::zeroed();
        ctx.r5 = 0xffff_ffff_8000_0000;
        // SAFETY: the failed call writes nothing to `buffer`.
        unsafe { fn64_abi::osPfsInitPak_recomp(buffer.as_mut_ptr().cast(), &mut ctx) };
        assert_eq!(ctx.r2, 11, "PFS_ERR_DEVICE");
        assert_eq!(port_one().1, AccessoryLink::Identified { motor_ready: false });
        save_and_load_during_play();

        // The other accessory's state fits only once that accessory is back.
        let load_with_pak = || restore(LoadableState::decode(&with_pak).expect("decode"));
        assert!(matches!(load_with_pak(), Err(SaveStateError::Incompatible(_))));
        finish(request(SwapAccessory::ControllerPak));
        load_with_pak().expect("load with the pak back in");
        assert_eq!(capture_session().expect("save"), with_pak);
    });
}

fn current_pak_bytes() -> Vec<u8> {
    let state = capture_session().expect("capture");
    LoadableState::decode(&state)
        .expect("decode")
        .controller_pak_image(0)
        .expect("port 1 pak")
        .to_vec()
}

#[test]
fn metadata_envelope_round_trips_and_old_v1_slot_files_still_load() {
    let root = tempfile::tempdir().expect("temp dir");
    let slots = StateSlots::new(root.path(), ROM);
    let thumb = sample_thumbnail(0x33);
    let meta = SlotMeta {
        saved_at_unix_ms: Some(1_766_500_000_123),
        play_time_secs: Some(845),
        thumbnail: Some(thumb.clone()),
        ..SlotMeta::default()
    };

    // Write a legacy v1 file to Slot 1 and a v2 metadata file to Slot 2.
    slots.write(StateSlot::One, b"legacy-v1-state").expect("write v1");
    slots.write_with_meta(StateSlot::Two, &meta, b"v2-state-payload").expect("write v2");

    let metas = slots.slot_metas();
    let v1_meta = metas[0].as_ref().expect("v1 slot present");
    assert!(v1_meta.saved_at().is_some());
    assert_eq!(v1_meta.play_time_secs, None);
    assert_eq!(v1_meta.thumbnail, None);
    assert_eq!(slots.read(StateSlot::One).expect("read v1"), b"legacy-v1-state");

    let v2_meta = metas[1].as_ref().expect("v2 slot present");
    assert_eq!(v2_meta, &meta);
    assert_eq!(slots.read(StateSlot::Two).expect("read v2"), b"v2-state-payload");
    assert!(metas[2].is_none());
    assert!(metas[3].is_none());

    // Verify truncation and bit-flips in v2 metadata or payload are rejected.
    let encoded = encode_file_with_meta(ROM, &meta, &[0x42; 256]);
    for len in [0, 4, 12, 44, 79, 80, 90, encoded.len() - 1] {
        assert!(decode_file_with_meta(ROM, &encoded[..len]).is_err(), "truncated at {len}");
    }
    for pos in [0, 8, 12, 44, 76, 80, encoded.len() - 1] {
        let mut flipped = encoded.clone();
        flipped[pos] ^= 0x01;
        assert!(decode_file_with_meta(ROM, &flipped).is_err(), "flipped byte {pos}");
    }
    assert!(matches!(decode_file_with_meta([9; 32], &encoded), Err(StateFileError::OtherRom)));
}

#[test]
fn old_v1_slot_file_loads_into_a_live_session() {
    let root = tempfile::tempdir().expect("temp dir");
    let slots = StateSlots::new(root.path(), ROM);
    on_session_thread(move || {
        let _root = root;
        boot_to_save_point();
        let captured = capture_session().expect("capture");
        // Write using the legacy v1 encoder (no metadata).
        slots.write(StateSlot::One, &captured).expect("write v1");
        assert!(slots.read_meta(StateSlot::One).expect("meta").thumbnail.is_none());
        (0..4).for_each(|_| run_field());
        assert_ne!(capture_session().expect("after"), captured);

        let bytes = slots.read(StateSlot::One).expect("read v1");
        let state = LoadableState::decode(&bytes).expect("decode");
        restore(state).expect("restore v1");
        assert_eq!(capture_session().expect("restored"), captured);
    });
}

#[test]
fn battery_salvage_from_decoded_state_is_create_only() {
    on_session_thread(|| {
        let root = tempfile::tempdir().unwrap();
        boot_to_save_point();
        fn64_abi::set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
            fn64_runtime::SaveType::Eeprom4k,
        )));
        attach_pak_filled(0x27);
        write_eeprom_block([37; 8]);
        run_field();
        let bytes = capture_session().unwrap();
        let state = LoadableState::decode(&bytes).unwrap();
        let dir = root.path().join("rescued");
        assert_eq!(InGameSaves::salvage(&state, &dir).unwrap().len(), 2);
        assert_eq!(
            std::fs::read(dir.join("p1.mpk")).unwrap(),
            current_pak_bytes()
        );
        let cart = dir.join("cartridge.sav");
        assert_eq!(&std::fs::read(&cart).unwrap()[..8], &[37; 8]);
        std::fs::write(&cart, [5]).unwrap();
        assert!(InGameSaves::salvage(&state, &dir).is_err());
        assert_eq!(std::fs::read(&cart).unwrap(), [5]);
        assert_eq!(capture_session().unwrap(), bytes);
    });
}

#[test]
fn load_then_undo_and_undo_of_undo_restore_exact_state_and_save_bytes() {
    const SAVE_A: [u8; 8] = *b"slotA111";
    const SAVE_B: [u8; 8] = *b"liveB222";
    on_session_thread(|| {
        let root = tempfile::tempdir().expect("temp dir");
        let save_path = root.path().join("game.sav");
        let backup_path = root.path().join("game.sav.pre-load.bak");
        let mut ring = UndoRing::new(root.path().join("undo"), ROM);

        boot_to_save_point();
        fn64_abi::set_save(Box::new(
            fn64_runtime::FileSaveStorage::open_for_device(
                &save_path,
                fn64_runtime::SaveType::Eeprom4k,
            )
            .expect("save file"),
        ));
        attach_pak_filled(0x11);
        write_eeprom_block(SAVE_A);
        run_field();
        let state_a = capture_session().expect("capture A");
        let pak_a = current_pak_bytes();
        let read_sav = || std::fs::read(&save_path).expect("read game.sav")[..8].to_vec();
        assert_eq!(read_sav(), SAVE_A);

        // Advance and mutate both EEPROM (still latched!) and Controller Pak.
        (0..3).for_each(|_| run_field());
        attach_pak_filled(0x22);
        write_eeprom_block(SAVE_B);
        assert_eq!(read_sav(), SAVE_A, "SAVE_B is still latched until settle");

        let back_up_save = |target: &LoadableState| -> Result<(), std::io::Error> {
            fn64_abi::flush_save()?;
            let current = std::fs::read(&save_path)?;
            if target.cartridge_save().is_some_and(|next| next != current) {
                write_atomically(&backup_path, &current)?;
            }
            Ok(())
        };

        // Load state A through UndoRing: settle commits SAVE_B, safety captures
        // post-settle state B, before_apply backs up SAVE_B, then A applies.
        let load_a = LoadableState::decode(&state_a).expect("decode A");
        ring.load_with_undo(load_a, SlotMeta::default(), back_up_save)
            .expect("load A");
        assert_eq!(ring.len(), 1);
        assert_eq!(capture_session().expect("after load A"), state_a);
        assert_eq!(read_sav(), SAVE_A);
        assert_eq!(current_pak_bytes(), pak_a);
        assert_eq!(
            std::fs::read(&backup_path).expect("pre-load backup")[..8],
            SAVE_B,
            "before_apply backed up the settled pre-load save bytes"
        );

        // Record the exact pre-load state B that was captured into the ring.
        let (_, captured_b) = ring.read_newest().expect("newest undo");

        // Undo Load: restores exact state B + SAVE_B + pak 0x22, and pushes state A to redo.
        let undone = ring.undo_load(SlotMeta::default(), back_up_save).expect("undo load");
        assert_eq!(undone.skipped_damaged, 0);
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.redo_len(), 1);
        assert_eq!(capture_session().expect("after undo"), captured_b);
        assert_eq!(read_sav(), SAVE_B);
        assert_eq!(current_pak_bytes()[0], 0x22 ^ 0xaa);
        assert_eq!(
            std::fs::read(&backup_path).expect("pre-undo backup")[..8],
            SAVE_A
        );

        // Redo Load: restores exact state A + SAVE_A + pak 0x11, and pushes state B back to undo!
        let redone = ring.redo_load(SlotMeta::default(), back_up_save).expect("redo load");
        assert_eq!(redone.skipped_damaged, 0);
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.redo_len(), 0);
        assert_eq!(capture_session().expect("after redo"), state_a);
        assert_eq!(read_sav(), SAVE_A);
        assert_eq!(current_pak_bytes(), pak_a);
    });
}

fn boot_with_eeprom() {
    boot_to_save_point();
    fn64_abi::set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(
        fn64_runtime::SaveType::Eeprom4k,
    )));
}

/// A state one field further on, holding `save` as its in-game save.
fn next_state_with_save(save: [u8; 8]) -> Vec<u8> {
    write_eeprom_block(save);
    run_field();
    capture_session().expect("capture")
}

/// `count` different states that all hold the same in-game save.
fn states_with_one_save(count: usize) -> Vec<Vec<u8>> {
    (0..count)
        .map(|_| next_state_with_save(*b"sameSAVE"))
        .collect()
}

fn damage(path: &Path) -> Vec<u8> {
    let mut bytes = std::fs::read(path).expect("read file to damage");
    *bytes.last_mut().expect("file has bytes") ^= 1;
    std::fs::write(path, &bytes).expect("damage file");
    bytes
}

#[test]
fn undo_ring_evicts_oldest_at_capacity() {
    on_session_thread(undo_ring_evicts_oldest_at_capacity_body);
}

fn undo_ring_evicts_oldest_at_capacity_body() {
    boot_with_eeprom();
    let states = states_with_one_save(UNDO_RING_CAPACITY + 3);
    let root = tempfile::tempdir().expect("temp dir");
    let dir = root.path().join("undo");
    let mut ring = UndoRing::new(dir.clone(), ROM);

    for seq in 1..=(UNDO_RING_CAPACITY as u64 + 3) {
        let payload = &states[seq as usize - 1];
        let meta = SlotMeta {
            saved_at_unix_ms: Some(1_700_000_000_000 + seq * 1_000),
            play_time_secs: Some(seq * 10),
            thumbnail: None,
            ..SlotMeta::default()
        };
        ring.push(meta, payload).expect("push");
    }

    assert_eq!(ring.len(), UNDO_RING_CAPACITY);
    assert_eq!(ring.oldest().expect("oldest").seq, 4);
    assert_eq!(ring.newest().expect("newest").seq, 11);
    for evicted in 1..=3u64 {
        assert!(!ring.path_for(evicted).exists(), "evicted undo-{evicted} must be deleted");
    }
    for kept in 4..=11u64 {
        assert_eq!(
            ring.read_seq(kept).expect("kept entry"),
            states[kept as usize - 1]
        );
    }

    // Drop 10 compatible redo files in the same directory plus 1 damaged redo
    // file; reopening on restart must keep all 8 undo entries and every intact
    // redo entry, because opening never deletes a file.
    for seq in 20..30u64 {
        let bytes = encode_file_with_meta(ROM, &SlotMeta::default(), &states[seq as usize - 20]);
        write_atomically(&ring.redo_path_for(seq), &bytes).expect("write redo");
    }
    let damaged_redo = ring.redo_path_for(99);
    std::fs::write(&damaged_redo, b"damaged-redo").expect("write damaged redo");
    let reopened = UndoRing::open(dir, ROM);
    let seqs: Vec<u64> = reopened.entries().map(|e| e.seq).collect();
    assert_eq!(seqs, (4..=11).collect::<Vec<_>>());
    let redo_seqs: Vec<u64> = reopened.redo_entries().map(|e| e.seq).collect();
    assert_eq!(redo_seqs, (20..30).collect::<Vec<_>>());
    assert!(damaged_redo.exists(), "damaged redo file left untouched on disk");
}

#[test]
fn fault_injected_safety_capture_failure_leaves_state_and_save_files_untouched() {
    const SAVE_A: [u8; 8] = *b"slotA111";
    const SAVE_B: [u8; 8] = *b"liveB222";
    on_session_thread(|| {
        let root = tempfile::tempdir().expect("temp dir");
        let save_path = root.path().join("game.sav");
        let backup_path = root.path().join("game.sav.pre-load.bak");
        let undo_dir = root.path().join("undo");
        let mut ring = UndoRing::new(undo_dir.clone(), ROM);

        boot_to_save_point();
        fn64_abi::set_save(Box::new(
            fn64_runtime::FileSaveStorage::open_for_device(
                &save_path,
                fn64_runtime::SaveType::Eeprom4k,
            )
            .expect("save file"),
        ));
        write_eeprom_block(SAVE_A);
        run_field();
        let state_a = capture_session().expect("capture A");

        (0..2).for_each(|_| run_field());
        write_eeprom_block(SAVE_B);
        run_field();
        let state_b_before = capture_session().expect("capture B");
        let read_sav = || std::fs::read(&save_path).expect("read game.sav")[..8].to_vec();
        assert_eq!(read_sav(), SAVE_B);

        // 1. Fault-inject safety capture failure during Load.
        let mut backup_called = false;
        let err = ring
            .load_with_capture(
                LoadableState::decode(&state_a).expect("decode A"),
                SlotMeta::default(),
                || Err(SaveStateError::Busy("injected safety capture fault")),
                |_| -> Result<(), std::io::Error> {
                    backup_called = true;
                    write_atomically(&backup_path, b"should-not-exist")
                },
            )
            .unwrap_err();
        assert!(matches!(err, UndoLoadError::SafetyCapture(SaveStateError::Busy(_))), "{err}");
        assert!(!backup_called, "backup must not run if safety capture failed");
        assert!(!backup_path.exists(), "no backup file written on capture failure");
        assert_eq!(read_sav(), SAVE_B, "save file untouched");
        assert_eq!(capture_session().expect("state after fault"), state_b_before);
        assert!(ring.is_empty());

        // 2. Fault-inject before_apply_backup failure after stage_write: staged
        //    undo file must be cleaned up (no leftover files in undo dir).
        let err = ring
            .load_with_undo(
                LoadableState::decode(&state_a).expect("decode A"),
                SlotMeta::default(),
                |_| -> Result<(), std::io::Error> {
                    Err(std::io::Error::other("injected backup fault"))
                },
            )
            .unwrap_err();
        assert!(matches!(err, UndoLoadError::BeforeApply(_)), "{err}");
        assert_eq!(read_sav(), SAVE_B);
        assert_eq!(capture_session().expect("state after backup fault"), state_b_before);
        assert!(ring.is_empty());
        let leaked = std::fs::read_dir(&undo_dir).map(|d| d.count()).unwrap_or(0);
        assert_eq!(leaked, 0, "failed load must remove its staged undo file");

        // 3. Fault-inject safety store failure (point undo dir at a regular file).
        let blocked_dir = root.path().join("not-a-dir");
        std::fs::write(&blocked_dir, b"file").expect("blocker file");
        let mut blocked_ring = UndoRing::new(blocked_dir, ROM);
        let err = blocked_ring
            .load_with_undo(
                LoadableState::decode(&state_a).expect("decode A"),
                SlotMeta::default(),
                |_| -> Result<(), std::io::Error> {
                    backup_called = true;
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(matches!(err, UndoLoadError::SafetyStore(StateFileError::Io(_))), "{err}");
        assert!(!backup_called);
        assert!(!backup_path.exists());
        assert_eq!(read_sav(), SAVE_B);
        assert_eq!(capture_session().expect("state after store fault"), state_b_before);
        assert!(blocked_ring.is_empty());

        // 4. Fault-inject safety capture failure during Undo and during Redo:
        //    must leave live state, saves, and both stacks (including files) untouched!
        let ok = |_: &LoadableState| -> Result<(), std::io::Error> { Ok(()) };
        ring.load_with_undo(LoadableState::decode(&state_a).expect("decode A"), SlotMeta::default(), ok)
            .expect("load A");
        let undo_seq = ring.newest().expect("undo entry").seq;
        let err = ring
            .undo_load_with_capture(
                SlotMeta::default(),
                || Err(SaveStateError::Busy("injected undo capture fault")),
                ok,
            )
            .unwrap_err();
        assert!(matches!(err, UndoLoadError::SafetyCapture(_)), "{err}");
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.redo_len(), 0);
        assert!(ring.path_for(undo_seq).exists(), "restored undo file must not be deleted on failure");
        assert_eq!(capture_session().expect("still A"), state_a);
        assert_eq!(read_sav(), SAVE_A);

        // Now perform a real Undo, then fault-inject capture failure during Redo.
        ring.undo_load(SlotMeta::default(), ok).expect("real undo");
        let redo_seq = ring.redo_entries().next_back().expect("redo entry").seq;
        let err = ring
            .redo_load_with_capture(
                SlotMeta::default(),
                || Err(SaveStateError::Busy("injected redo capture fault")),
                ok,
            )
            .unwrap_err();
        assert!(matches!(err, UndoLoadError::SafetyCapture(_)), "{err}");
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.redo_len(), 1);
        assert!(ring.redo_path_for(redo_seq).exists(), "redo file must stay intact on failure");
        assert_eq!(capture_session().expect("still B"), state_b_before);
        assert_eq!(read_sav(), SAVE_B);
    });
}

#[test]
fn load_slot_one_then_two_same_slot_twice_and_new_branch_after_undo() {
    const SAVE_1: [u8; 8] = *b"slot1AAA";
    const SAVE_2: [u8; 8] = *b"slot2BBB";
    const SAVE_P: [u8; 8] = *b"progCCCC";
    on_session_thread(|| {
        let root = tempfile::tempdir().expect("temp dir");
        let save_path = root.path().join("game.sav");
        let mut ring = UndoRing::new(root.path().join("undo"), ROM);
        let ok = |_: &LoadableState| -> Result<(), std::io::Error> { Ok(()) };
        let decode = |bytes: &[u8]| LoadableState::decode(bytes).expect("decode");
        let read_sav = || std::fs::read(&save_path).expect("read game.sav")[..8].to_vec();

        boot_to_save_point();
        fn64_abi::set_save(Box::new(
            fn64_runtime::FileSaveStorage::open_for_device(
                &save_path,
                fn64_runtime::SaveType::Eeprom4k,
            )
            .expect("save file"),
        ));
        write_eeprom_block(SAVE_1);
        run_field();
        let slot_one = capture_session().expect("slot 1");

        (0..2).for_each(|_| run_field());
        write_eeprom_block(SAVE_2);
        run_field();
        let slot_two = capture_session().expect("slot 2");

        (0..3).for_each(|_| run_field());
        write_eeprom_block(SAVE_P);
        run_field();
        let progress = capture_session().expect("live progress P");
        assert_eq!(read_sav(), SAVE_P);

        // Scenario A: Load slot 1, then slot 2, then Undo back to progress P.
        ring.load_with_undo(decode(&slot_one), SlotMeta::default(), ok).expect("load 1");
        ring.load_with_undo(decode(&slot_two), SlotMeta::default(), ok).expect("load 2");
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.redo_len(), 0);
        assert_eq!(read_sav(), SAVE_2);

        // Undo #1 -> slot 1; Undo #2 -> progress P!
        ring.undo_load(SlotMeta::default(), ok).expect("undo 1");
        assert_eq!(capture_session().expect("after undo 1"), slot_one);
        assert_eq!(read_sav(), SAVE_1);
        assert_eq!((ring.len(), ring.redo_len()), (1, 1));

        ring.undo_load(SlotMeta::default(), ok).expect("undo 2");
        assert_eq!(capture_session().expect("after undo 2"), progress);
        assert_eq!(read_sav(), SAVE_P);
        assert_eq!((ring.len(), ring.redo_len()), (0, 2));
        assert!(matches!(ring.undo_load(SlotMeta::default(), ok), Err(UndoLoadError::Empty)));

        // Redo #1 -> slot 1, then a new Load (slot 2) moves the remaining redo
        // entry (slot 2) onto the undo stack, above the older entry [P].
        ring.redo_load(SlotMeta::default(), ok).expect("redo 1");
        assert_eq!(capture_session().expect("after redo 1"), slot_one);
        assert_eq!((ring.len(), ring.redo_len()), (1, 1));
        let undone = ring.redo_entries().next_back().expect("redo").seq;

        ring.load_with_undo(decode(&slot_two), SlotMeta::default(), ok)
            .expect("branch load");
        assert_eq!(
            ring.redo_len(),
            0,
            "new load after undo leaves nothing to redo"
        );
        assert!(
            !ring.redo_path_for(undone).exists(),
            "undone state moved, not copied"
        );
        assert_eq!(ring.len(), 3, "history is [P, slot_two, slot_one]");

        // Undo returns to before the Load, then to the undone state, then to P.
        ring.undo_load(SlotMeta::default(), ok).expect("branch undo 1");
        assert_eq!(capture_session().expect("slot 1"), slot_one);
        ring.undo_load(SlotMeta::default(), ok).expect("branch undo 2");
        assert_eq!(capture_session().expect("slot 2"), slot_two);
        ring.undo_load(SlotMeta::default(), ok)
            .expect("branch undo 3");
        assert_eq!(capture_session().expect("back to P"), progress);
        assert_eq!(read_sav(), SAVE_P);

        // Scenario B: Load the same slot twice in a row -> Undo steps back to P.
        ring.load_with_undo(decode(&slot_one), SlotMeta::default(), ok).expect("same 1");
        ring.load_with_undo(decode(&slot_one), SlotMeta::default(), ok).expect("same 2");
        ring.undo_load(SlotMeta::default(), ok).expect("same undo 1");
        ring.undo_load(SlotMeta::default(), ok).expect("same undo 2");
        assert_eq!(capture_session().expect("back to P after double load"), progress);
        assert_eq!(read_sav(), SAVE_P);
    });
}

#[test]
fn redo_stack_is_bounded_to_capacity() {
    on_session_thread(|| {
        let root = tempfile::tempdir().expect("temp dir");
        let mut ring = UndoRing::new(root.path().join("undo"), ROM);
        let ok = |_: &LoadableState| -> Result<(), std::io::Error> { Ok(()) };
        boot_to_save_point();
        let s = capture_session().expect("s");
        let decode = || LoadableState::decode(&s).expect("decode");

        // A load empties the redo stack, so only consecutive undos fill it.
        for _ in 0..(UNDO_RING_CAPACITY + 2) {
            ring.load_with_undo(decode(), SlotMeta::default(), ok).expect("load");
        }
        assert_eq!(ring.len(), UNDO_RING_CAPACITY);
        for step in 1..=UNDO_RING_CAPACITY {
            ring.undo_load(SlotMeta::default(), ok).expect("undo");
            assert_eq!(ring.redo_len(), step.min(REDO_RING_CAPACITY));
        }
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.redo_len(), REDO_RING_CAPACITY);
    });
}

#[test]
fn damaged_newest_undo_entry_is_skipped_without_deleting_and_older_restores() {
    on_session_thread(|| {
        let root = tempfile::tempdir().expect("temp dir");
        let dir = root.path().join("undo");
        let mut ring = UndoRing::new(dir.clone(), ROM);
        let ok = |_: &LoadableState| -> Result<(), std::io::Error> { Ok(()) };
        let decode = |bytes: &[u8]| LoadableState::decode(bytes).expect("decode");

        boot_to_save_point();
        let slot_one = capture_session().expect("slot 1");
        (0..2).for_each(|_| run_field());
        let slot_two = capture_session().expect("slot 2");
        (0..3).for_each(|_| run_field());
        let progress = capture_session().expect("progress");

        ring.load_with_undo(decode(&slot_one), SlotMeta::default(), ok).expect("load 1");
        ring.load_with_undo(decode(&slot_two), SlotMeta::default(), ok).expect("load 2");
        let newest_seq = ring.newest().expect("undo-2").seq;
        let older_seq = ring.oldest().expect("undo-1").seq;

        // Corrupt the compressed payload of newest (undo-2) while leaving its header valid.
        let bad_path = ring.path_for(newest_seq);
        let mut bytes = std::fs::read(&bad_path).expect("read newest");
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        std::fs::write(&bad_path, bytes).expect("corrupt newest");

        // 1. Live-session corruption (without reopen): read_newest and undo_load
        //    skip damaged undo-2, report skipped_damaged=1, leave undo-2 on disk,
        //    and restore older undo-1 (progress).
        let (entry, payload) = ring.read_newest().expect("skips damaged newest");
        assert_eq!(entry.seq, older_seq);
        assert_eq!(payload, progress);
        assert!(bad_path.exists(), "damaged file must not be deleted on read");

        // Reopen also excludes damaged undo-2 from the 8-slot count while
        // keeping it on disk and exposing intact undo-1 directly.
        let reopened = UndoRing::open(dir, ROM);
        assert_eq!(reopened.len(), 1);
        assert_eq!(reopened.newest().expect("intact undo-1").seq, older_seq);
        assert!(bad_path.exists(), "damaged file must not be deleted on reopen");

        // Live-session undo_load skips undo-2, restores undo-1 (progress),
        // reports skipped_damaged=1, deletes only the restored good undo-1,
        // and leaves damaged undo-2 on disk!
        let outcome = ring.undo_load(SlotMeta::default(), ok).expect("undo skips damaged");
        assert_eq!(outcome.skipped_damaged, 1);
        assert_eq!(capture_session().expect("restored progress"), progress);
        assert!(bad_path.exists(), "damaged file must not be silently deleted");
        assert!(!ring.path_for(older_seq).exists(), "restored good entry removed after commit");
        assert_eq!(ring.len(), 0);
        assert_eq!(ring.redo_len(), 1);

        // If every remaining entry in a stack is damaged, undo reports AllDamaged
        // and leaves the damaged file and live state untouched.
        let mut all_bad = UndoRing::new(root.path().join("undo-all-bad"), ROM);
        all_bad.push(SlotMeta::default(), &slot_one).expect("push");
        let only_path = all_bad.path_for(1);
        let mut raw = std::fs::read(&only_path).expect("read");
        let last = raw.len() - 1;
        raw[last] ^= 1;
        std::fs::write(&only_path, raw).expect("corrupt");
        let err = all_bad.undo_load(SlotMeta::default(), ok).unwrap_err();
        assert!(matches!(err, UndoLoadError::AllDamaged { skipped: 1, .. }), "{err}");
        assert!(only_path.exists());
        assert_eq!(capture_session().expect("live untouched"), progress);
    });
}

#[test]
fn undo_once_then_restart_preserves_replaced_state_for_redo() {
    on_session_thread(|| {
        let root = tempfile::tempdir().expect("temp dir");
        let dir = root.path().join("undo");
        let mut ring = UndoRing::new(dir.clone(), ROM);
        let ok = |_: &LoadableState| -> Result<(), std::io::Error> { Ok(()) };

        boot_to_save_point();
        let slot = capture_session().expect("slot");
        (0..3).for_each(|_| run_field());
        ring.load_with_undo(LoadableState::decode(&slot).unwrap(), SlotMeta::default(), ok)
            .expect("load");
        (0..9).for_each(|_| run_field());
        let played_since_load = capture_session().expect("play since load");
        ring.undo_load(SlotMeta::default(), ok).expect("undo once");
        drop(ring);

        // Reopen across restart: the state Undo replaced must survive in redo
        // and Redo must restore it bit-for-bit.
        let mut reopened = UndoRing::open(dir, ROM);
        assert_eq!(reopened.redo_len(), 1, "restart must preserve redo state");
        reopened.redo_load(SlotMeta::default(), ok).expect("redo after restart");
        assert_eq!(capture_session().expect("restored play"), played_since_load);
    });
}

#[test]
fn damaged_undo_file_does_not_evict_oldest_good_entry_on_reopen() {
    on_session_thread(damaged_undo_file_does_not_evict_oldest_good_entry_on_reopen_body);
}

fn damaged_undo_file_does_not_evict_oldest_good_entry_on_reopen_body() {
    boot_with_eeprom();
    let states = states_with_one_save(UNDO_RING_CAPACITY);
    let root = tempfile::tempdir().expect("temp dir");
    let dir = root.path().join("undo");
    let mut ring = UndoRing::new(dir.clone(), ROM);

    // Push 8 intact entries (seq 1..=8), then write an extra payload-damaged
    // undo file (seq 9) whose header is still valid.
    for seq in 1..=(UNDO_RING_CAPACITY as u64) {
        ring.push(SlotMeta::default(), &states[seq as usize - 1])
            .expect("push");
    }
    let bad_path = ring.path_for(9);
    let mut raw = encode_file_with_meta(ROM, &SlotMeta::default(), b"corrupt-payload");
    let last = raw.len() - 1;
    raw[last] ^= 1;
    write_atomically(&bad_path, &raw).expect("write damaged file");

    let reopened = UndoRing::open(dir, ROM);
    assert_eq!(reopened.len(), UNDO_RING_CAPACITY);
    assert!(reopened.path_for(1).exists(), "damaged entry must not evict oldest good undo-1");
    assert_eq!(reopened.read_seq(1).expect("read undo-1"), states[0]);
    assert!(bad_path.exists(), "damaged file must be left untouched on disk");
}

#[test]
fn different_version_and_unreadable_undo_redo_files_survive_reopen_byte_identical() {
    on_session_thread(different_version_and_unreadable_files_survive_reopen_body);
}

fn different_version_and_unreadable_files_survive_reopen_body() {
    boot_with_eeprom();
    let states = states_with_one_save(UNDO_RING_CAPACITY + REDO_RING_CAPACITY + 1);
    let (good_undo, rest) = states.split_at(UNDO_RING_CAPACITY);
    let (good_redo, after_reopen) = rest.split_at(REDO_RING_CAPACITY);
    let root = tempfile::tempdir().expect("temp dir");
    let dir = root.path().join("undo");
    let mut ring = UndoRing::new(dir.clone(), ROM);

    // Fill both undo and redo stacks to capacity (8 intact current-version files each).
    for seq in 1..=(UNDO_RING_CAPACITY as u64) {
        ring.push(SlotMeta::default(), &good_undo[seq as usize - 1])
            .expect("push undo");
    }
    for seq in 1..=(REDO_RING_CAPACITY as u64) {
        let bytes = encode_file_with_meta(ROM, &SlotMeta::default(), &good_redo[seq as usize - 1]);
        write_atomically(&ring.redo_path_for(seq), &bytes).expect("write redo");
    }

    let make_other_version = |version: u32, payload: &[u8]| {
        let mut bytes = encode_file_with_meta(ROM, &SlotMeta::default(), payload);
        bytes[8..12].copy_from_slice(&version.to_le_bytes());
        bytes
    };

    let older_version = fn64_abi::save_state::FORMAT_VERSION.wrapping_sub(1);
    let newer_version = fn64_abi::save_state::FORMAT_VERSION.wrapping_add(1);
    let preserved: Vec<(PathBuf, Vec<u8>)> = vec![
        (ring.path_for(0), make_other_version(older_version, b"older-undo")),
        (ring.redo_path_for(0), make_other_version(older_version, b"older-redo")),
        (ring.path_for(9), make_other_version(newer_version, b"newer-undo")),
        (ring.redo_path_for(9), make_other_version(newer_version, b"newer-redo")),
        (ring.path_for(10), b"fn64sta3future-container-undo".to_vec()),
        (ring.redo_path_for(10), b"fn64sta3future-container-redo".to_vec()),
        (ring.path_for(11), b"unreadable-undo-bytes".to_vec()),
        (ring.redo_path_for(11), b"unreadable-redo-bytes".to_vec()),
    ];
    for (path, bytes) in &preserved {
        write_atomically(path, bytes).expect("write preserved file");
    }

    // Reopen: all 8 intact current-version entries in both undo and redo survive
    // without eviction, and every different-version / unreadable file stays
    // byte-identical on disk.
    let mut reopened = UndoRing::open(dir.clone(), ROM);
    let undo_seqs: Vec<u64> = reopened.entries().map(|e| e.seq).collect();
    let redo_seqs: Vec<u64> = reopened.redo_entries().map(|e| e.seq).collect();
    assert_eq!(undo_seqs, (1..=8).collect::<Vec<_>>());
    assert_eq!(redo_seqs, (1..=8).collect::<Vec<_>>());
    for seq in 1..=8u64 {
        assert_eq!(
            reopened.read_seq(seq).expect("read intact undo"),
            good_undo[seq as usize - 1]
        );
        assert_eq!(
            reopened.read_redo_seq(seq).expect("read intact redo"),
            good_redo[seq as usize - 1]
        );
    }
    for (path, expected) in &preserved {
        assert_eq!(
            std::fs::read(path).expect("preserved file must stay on disk"),
            *expected,
            "{} must stay byte-identical after reopen",
            path.display()
        );
    }

    // A subsequent load numbers past the skipped files (first free: 12), moves
    // only the 8 readable redo entries below itself, and leaves every preserved
    // file byte-identical.
    let pushed = reopened
        .push(SlotMeta::default(), &after_reopen[0])
        .expect("push after reopen");
    assert_eq!(pushed.seq, 12 + REDO_RING_CAPACITY as u64);
    // Of the older duplicates, the entries already read go at once (8 and 12),
    // and two more are read per step (1 and 2).
    let kept: Vec<u64> = (3..=7).chain(13..=20).collect();
    assert_eq!(reopened.entries().map(|e| e.seq).collect::<Vec<_>>(), kept);
    assert_eq!(reopened.redo_len(), 0);
    for (path, expected) in &preserved {
        assert_eq!(
            std::fs::read(path).expect("preserved file after push"),
            *expected,
            "{} must stay byte-identical after subsequent load",
            path.display()
        );
    }

    let reopened_again = UndoRing::open(dir, ROM);
    assert_eq!(reopened_again.len(), kept.len());
    assert_eq!(reopened_again.redo_len(), 0);
    for (path, expected) in &preserved {
        assert_eq!(
            std::fs::read(path).expect("preserved file after second reopen"),
            *expected
        );
    }
}

/// Capacity bounds redundant entries only: each distinct in-game save stays,
/// in memory and across a restart, however many loads follow.
#[test]
fn entries_past_capacity_stay_while_they_hold_the_only_copy_of_an_ingame_save() {
    on_session_thread(|| {
        let root = tempfile::tempdir().expect("temp dir");
        let dir = root.path().join("undo");
        let mut ring = UndoRing::new(dir.clone(), ROM);
        boot_with_eeprom();
        let saves: Vec<[u8; 8]> = (0..UNDO_RING_CAPACITY as u8 + 4)
            .map(|n| [n + 1; 8])
            .collect();
        let unique: Vec<Vec<u8>> = saves
            .iter()
            .map(|save| next_state_with_save(*save))
            .collect();
        for state in &unique {
            ring.push(SlotMeta::default(), state).expect("push unique");
        }
        assert_eq!(
            ring.len(),
            unique.len(),
            "every entry holds the only copy of its save"
        );

        // More loads without a new in-game save: the unique ones stay, and of
        // the redundant ones only the newest 8.
        for state in states_with_one_save(UNDO_RING_CAPACITY + 5) {
            ring.push(SlotMeta::default(), &state)
                .expect("push redundant");
        }
        let check = |ring: &UndoRing| {
            assert_eq!(ring.len(), unique.len() + UNDO_RING_CAPACITY);
            for (entry, state) in ring.entries().zip(&unique) {
                assert_eq!(&ring.read_seq(entry.seq).expect("unique entry"), state);
            }
        };
        check(&ring);
        check(&UndoRing::open(dir, ROM));
    });
}

/// A copy that has since been damaged does not make another entry redundant.
#[test]
fn a_damaged_copy_does_not_make_an_ingame_save_redundant() {
    on_session_thread(|| {
        let root = tempfile::tempdir().expect("temp dir");
        let mut ring = UndoRing::new(root.path().join("undo"), ROM);
        boot_with_eeprom();
        let first = next_state_with_save(*b"KEEPsave");
        ring.push(SlotMeta::default(), &first).expect("push first");
        let copy = next_state_with_save(*b"KEEPsave");
        let copy = ring
            .push(SlotMeta::default(), &copy)
            .expect("push copy")
            .seq;
        damage(&ring.path_for(copy));
        for state in states_with_one_save(UNDO_RING_CAPACITY + 4) {
            ring.push(SlotMeta::default(), &state).expect("push");
        }
        assert_eq!(ring.read_seq(1).expect("only intact copy"), first);
        assert!(ring.path_for(copy).exists());
    });
}

/// The same when the damage comes after the ring compared the two entries:
/// neither the damaged one nor its intact twin may then be deleted.
#[test]
fn damage_after_ingame_saves_were_compared_still_protects_both_files() {
    on_session_thread(|| {
        boot_with_eeprom();
        // Entry 1 leaves the newest 8 at the ninth push, which compares it with
        // every other entry; entry 2 follows at the tenth.
        let mut saves: Vec<[u8; 8]> = (1..=10).map(|n| [n; 8]).collect();
        saves[1] = *b"KEEPsave";
        saves[8] = *b"KEEPsave";
        let states: Vec<Vec<u8>> = saves
            .iter()
            .map(|save| next_state_with_save(*save))
            .collect();
        for damaged in [2u64, 9] {
            let root = tempfile::tempdir().expect("temp dir");
            let mut ring = UndoRing::new(root.path().join("undo"), ROM);
            for state in &states[..9] {
                ring.push(SlotMeta::default(), state).expect("push");
            }
            damage(&ring.path_for(damaged));
            ring.push(SlotMeta::default(), &states[9])
                .expect("push tenth");
            assert!(ring.path_for(2).exists(), "entry {damaged} damaged");
            assert!(ring.path_for(9).exists(), "entry {damaged} damaged");
        }
        let root = tempfile::tempdir().expect("temp dir");
        let mut ring = UndoRing::new(root.path().join("undo"), ROM);
        for state in &states {
            ring.push(SlotMeta::default(), state).expect("push");
        }
        assert!(
            !ring.path_for(2).exists(),
            "with both intact the older one is redundant"
        );
    });
}

/// "Left on disk" holds for the rest of the session and after a restart.
#[test]
fn files_reported_as_left_on_disk_survive_every_later_load() {
    on_session_thread(|| {
        let root = tempfile::tempdir().expect("temp dir");
        let dir = root.path().join("undo");
        let mut ring = UndoRing::new(dir.clone(), ROM);
        let ok = |_: &LoadableState| -> Result<(), std::io::Error> { Ok(()) };
        boot_with_eeprom();
        let slot = next_state_with_save(*b"sameSAVE");
        let load = |ring: &mut UndoRing| {
            run_field();
            let target = LoadableState::decode(&slot).expect("decode");
            ring.load_with_undo(target, SlotMeta::default(), ok)
                .expect("load");
        };

        // All undone states are damaged, and Redo said so.
        load(&mut ring);
        ring.undo_load(SlotMeta::default(), ok).expect("undo");
        let redo = ring.redo_path_for(ring.redo_entries().next_back().expect("redo").seq);
        let redo_bytes = damage(&redo);
        let err = ring.redo_load(SlotMeta::default(), ok).unwrap_err();
        assert!(
            matches!(err, UndoLoadError::AllDamaged { skipped: 1, .. }),
            "{err}"
        );

        // The same for Undo, after its in-game save was already compared.
        load(&mut ring);
        assert_eq!(std::fs::read(&redo).expect("damaged redo"), redo_bytes);
        assert_eq!((ring.len(), ring.redo_len()), (1, 0));
        let undo = ring.path_for(ring.newest().expect("undo").seq);
        let undo_bytes = damage(&undo);
        let err = ring.undo_load(SlotMeta::default(), ok).unwrap_err();
        assert!(
            matches!(err, UndoLoadError::AllDamaged { skipped: 1, .. }),
            "{err}"
        );

        for _ in 0..UNDO_RING_CAPACITY + 3 {
            load(&mut ring);
        }
        let mut ring = UndoRing::open(dir, ROM);
        for _ in 0..UNDO_RING_CAPACITY + 3 {
            load(&mut ring);
        }
        assert_eq!(std::fs::read(&redo).expect("damaged redo"), redo_bytes);
        assert_eq!(std::fs::read(&undo).expect("damaged undo"), undo_bytes);
    });
}

/// An intact file whose session does not decode is one Undo reports as damaged,
/// so capacity must not delete it either.
#[test]
fn an_entry_whose_session_does_not_decode_is_never_deleted() {
    let root = tempfile::tempdir().expect("temp dir");
    let dir = root.path().join("undo");
    let mut ring = UndoRing::new(dir.clone(), ROM);
    for seq in 1..=UNDO_RING_CAPACITY as u64 + 4 {
        ring.push(SlotMeta::default(), format!("opaque-{seq}").as_bytes())
            .expect("push");
    }
    let reopened = UndoRing::open(dir, ROM);
    for seq in 1..=UNDO_RING_CAPACITY as u64 + 4 {
        assert_eq!(
            reopened.read_seq(seq).expect("kept"),
            format!("opaque-{seq}").into_bytes()
        );
    }
}

/// No write or rename lands on an existing file: not on names that only parse
/// as sequence numbers, and not on files that appeared after the ring opened.
#[test]
fn history_never_overwrites_a_file_it_did_not_write() {
    on_session_thread(history_never_overwrites_a_file_it_did_not_write_body);
}

fn history_never_overwrites_a_file_it_did_not_write_body() {
    boot_with_eeprom();
    let states = states_with_one_save(5);
    let root = tempfile::tempdir().expect("temp dir");
    let dir = root.path().join("undo");
    std::fs::create_dir_all(&dir).expect("undo dir");
    let intact = encode_file_with_meta(ROM, &SlotMeta::default(), &states[4]);
    let mut foreign: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    for kind in ["undo", "redo"] {
        for number in [
            "18446744073709551615",
            "18446744073709551614",
            "007",
            "+8",
            "99999999999999999999",
        ] {
            foreign.push((
                dir.join(format!("{kind}-{number}.checkpoint")),
                intact.clone(),
            ));
            foreign.push((
                dir.join(format!("{kind}-0{number}.checkpoint")),
                b"unreadable".to_vec(),
            ));
        }
    }
    for (path, bytes) in &foreign {
        std::fs::write(path, bytes).expect("write foreign file");
    }
    let mut ring = UndoRing::open(dir.clone(), ROM);
    assert_eq!(
        (ring.len(), ring.redo_len()),
        (0, 0),
        "unreadable names take no place"
    );

    for (name, bytes) in [
        ("undo-2.checkpoint", b"late undo"),
        ("redo-3.checkpoint", b"late redo"),
    ] {
        std::fs::write(dir.join(name), bytes).expect("write late file");
        foreign.push((dir.join(name), bytes.to_vec()));
    }
    let seqs: Vec<u64> = (0..4)
        .map(|n| {
            ring.push(SlotMeta::default(), &states[n])
                .expect("push")
                .seq
        })
        .collect();
    assert_eq!(seqs, [1, 4, 5, 6]);

    let reopened = UndoRing::open(dir, ROM);
    assert_eq!(
        reopened
            .entries()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>(),
        seqs
    );
    for (path, bytes) in &foreign {
        assert_eq!(
            &std::fs::read(path).expect("foreign file"),
            bytes,
            "{}",
            path.display()
        );
    }
}

/// Entries with no room above them move to low numbers, in order, and an
/// interrupted renumbering changes neither the order nor what is reachable.
#[test]
fn entries_at_the_highest_number_are_renumbered_in_order() {
    on_session_thread(|| {
        boot_with_eeprom();
        let states: Vec<Vec<u8>> = (1..=4).map(|n| next_state_with_save([n; 8])).collect();
        let root = tempfile::tempdir().expect("temp dir");
        let dir = root.path().join("undo");
        let highest = u64::MAX / 2;
        let ring = UndoRing::new(dir.clone(), ROM);
        for (seq, state) in [
            (2, &states[0]),
            (highest - 1, &states[1]),
            (highest, &states[2]),
        ] {
            let bytes = encode_file_with_meta(ROM, &SlotMeta::default(), state);
            write_atomically(&ring.path_for(seq), &bytes).expect("write entry");
        }
        std::fs::write(ring.redo_path_for(3), b"unreadable").expect("write");
        let mut ring = UndoRing::open(dir.clone(), ROM);
        assert_eq!(ring.len(), 3);
        ring.push(SlotMeta::default(), &states[3]).expect("push");
        for ring in [ring, UndoRing::open(dir.clone(), ROM)] {
            let entries: Vec<Vec<u8>> = ring
                .entries()
                .map(|entry| ring.read_seq(entry.seq).expect("read"))
                .collect();
            assert!(entries == states, "order and content survive");
            assert!(ring.entries().all(|entry| entry.seq < 10));
        }
        assert_eq!(
            std::fs::read(dir.join("redo-3.checkpoint")).expect("kept"),
            b"unreadable"
        );
        assert_eq!(std::fs::read_dir(dir).expect("dir").count(), 5);
    });
}

thread_local! {
    static BEFORE_REMOVAL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Called where the ring has decided that one file makes another unnecessary
/// and is about to remove it.
pub(super) fn run_before_removal() {
    if let Some(change) = BEFORE_REMOVAL.take() {
        change();
    }
}

/// What another program does to a file: replace it whole, not write into it.
fn replace_before_removal(path: PathBuf, bytes: Vec<u8>) {
    BEFORE_REMOVAL.set(Some(Box::new(move || {
        write_atomically(&path, &bytes).expect("replace file");
    })));
}

fn assert_removal_was_reached() {
    assert!(BEFORE_REMOVAL.take().is_none(), "nothing was replaced");
}

fn save_of(payload: &[u8]) -> [u8; 8] {
    let state = LoadableState::decode(payload).expect("decode");
    state.cartridge_save().expect("cartridge save")[..8]
        .try_into()
        .expect("eight bytes")
}

/// The in-game saves both stacks offer, undo first, each oldest first.
fn offered_saves(ring: &UndoRing) -> [Vec<[u8; 8]>; 2] {
    let read = |bytes: Result<Vec<u8>, StateFileError>| save_of(&bytes.expect("offered entry"));
    [
        ring.entries()
            .map(|held| read(ring.read_seq(held.seq)))
            .collect(),
        ring.redo_entries()
            .map(|held| read(ring.read_redo_seq(held.seq)))
            .collect(),
    ]
}

/// A Load moves undone states with a link and a later removal. A program that
/// replaces either name in between must not cost the state or its own file.
#[test]
fn a_file_replaced_during_a_move_costs_neither_the_state_nor_the_new_file() {
    on_session_thread(|| {
        boot_with_eeprom();
        let [first, undone, newest] = [1, 2, 3].map(|n| next_state_with_save([n; 8]));
        let foreign = b"not a state".to_vec();
        for replace_old_name in [true, false] {
            let root = tempfile::tempdir().expect("temp dir");
            let dir = root.path().join("undo");
            let seed = UndoRing::new(dir.clone(), ROM);
            let file = |state: &[u8]| encode_file_with_meta(ROM, &SlotMeta::default(), state);
            write_atomically(&seed.path_for(1), &file(&first)).expect("undo entry");
            write_atomically(&seed.redo_path_for(2), &file(&undone)).expect("redo entry");
            let mut ring = UndoRing::open(dir.clone(), ROM);
            let (old, new) = (ring.redo_path_for(2), ring.path_for(3));
            let replaced = if replace_old_name { &old } else { &new };
            replace_before_removal(replaced.clone(), foreign.clone());
            ring.push(SlotMeta::default(), &newest).expect("push");
            assert_removal_was_reached();

            assert_eq!(std::fs::read(replaced).expect("foreign file"), foreign);
            let expected = if replace_old_name {
                [vec![[1; 8], [2; 8], [3; 8]], vec![]]
            } else {
                [vec![[1; 8], [3; 8]], vec![[2; 8]]]
            };
            assert_eq!(offered_saves(&ring), expected);
            assert_eq!(offered_saves(&UndoRing::open(dir, ROM)), expected);
        }
    });
}

/// The same while entries get lower numbers.
#[test]
fn a_file_replaced_during_renumbering_costs_neither_the_state_nor_the_new_file() {
    on_session_thread(|| {
        boot_with_eeprom();
        let [first, second] = [1, 2].map(|n| next_state_with_save([n; 8]));
        let highest = u64::MAX / 2;
        for replace_old_name in [true, false] {
            let root = tempfile::tempdir().expect("temp dir");
            let dir = root.path().join("undo");
            let seed = UndoRing::new(dir.clone(), ROM);
            let file = encode_file_with_meta(ROM, &SlotMeta::default(), &first);
            write_atomically(&seed.path_for(highest), &file).expect("entry");
            let mut ring = UndoRing::open(dir.clone(), ROM);
            let replaced = ring.path_for(if replace_old_name { highest } else { 1 });
            replace_before_removal(replaced.clone(), b"not a state".to_vec());
            // Without the low number there is no room above the highest one.
            let pushed = ring.push(SlotMeta::default(), &second);
            assert_removal_was_reached();
            assert_eq!(pushed.is_ok(), replace_old_name);
            assert_eq!(
                std::fs::read(replaced).expect("foreign file"),
                b"not a state"
            );
            for ring in [ring, UndoRing::open(dir, ROM)] {
                assert!(offered_saves(&ring)[0].contains(&[1; 8]));
            }
        }
    });
}

/// When only some entries could get a new number, their numbers no longer say
/// which one is older. The older one stays on offer after the step.
#[test]
fn a_step_after_a_renumbering_that_half_failed_hides_no_entry() {
    on_session_thread(|| {
        boot_with_eeprom();
        let [first, second] = [1, 2].map(|n| next_state_with_save([n; 8]));
        run_field();
        let file = |state: &[u8]| encode_file_with_meta(ROM, &SlotMeta::default(), state);
        for redo in [false, true] {
            let root = tempfile::tempdir().expect("temp dir");
            let dir = root.path().join("undo");
            let names = UndoRing::new(dir.clone(), ROM);
            let path = |seq| match redo {
                true => names.redo_path_for(seq),
                false => names.path_for(seq),
            };
            write_atomically(&path(5), &file(&first)).expect("older entry");
            write_atomically(&path(u64::MAX / 2), &file(&second)).expect("newer entry");
            let mut ring = UndoRing::open(dir.clone(), ROM);
            replace_before_removal(path(1), b"not a state".to_vec());
            let ok = |_: &LoadableState| Ok::<(), io::Error>(());
            let done = match redo {
                true => ring.redo_load(SlotMeta::default(), ok),
                false => ring.undo_load(SlotMeta::default(), ok),
            };
            assert_eq!(done.expect("step").not_persisted, None);
            assert_removal_was_reached();
            assert!(capture_session().expect("capture") == second);
            for ring in [ring, UndoRing::open(dir, ROM)] {
                assert_eq!(
                    offered_saves(&ring)[usize::from(redo)],
                    [[1; 8]],
                    "redo {redo}"
                );
            }
            assert_eq!(std::fs::read(path(1)).expect("foreign file"), b"not a state");
        }
    });
}

/// Another program replaces one or two files at some removal of a renumbering
/// that gives 5, 9 and the highest number the numbers 1, 2 and 3.
/// The next run still offers the entries in their order, and `Undo` takes the
/// newest one.
#[test]
fn a_disturbed_renumbering_keeps_the_order_for_the_next_run() {
    fn replace_before_removal_number(number: usize, files: Vec<PathBuf>) {
        BEFORE_REMOVAL.set(Some(Box::new(move || match number {
            1 => {
                for file in files {
                    write_atomically(&file, b"not a state").expect("replace file");
                }
            }
            _ => replace_before_removal_number(number - 1, files),
        })));
    }
    on_session_thread(|| {
        boot_with_eeprom();
        const HIGHEST: u64 = u64::MAX / 2;
        const CASES: [(usize, &[u64]); 18] = [
            (1, &[1]),
            (1, &[2]),
            (1, &[5]),
            (1, &[9]),
            (1, &[HIGHEST]),
            (1, &[1, 2]),
            (1, &[1, 9]),
            (1, &[1, HIGHEST]),
            (1, &[2, 9]),
            (1, &[5, 9]),
            (1, &[9, HIGHEST]),
            (2, &[1]),
            (2, &[2]),
            (2, &[2, HIGHEST]),
            (2, &[9]),
            (3, &[2]),
            (3, &[3]),
            (3, &[HIGHEST]),
        ];
        let states = [1, 2, 3, 4].map(|n| next_state_with_save([n; 8]));
        for (number, damaged) in CASES {
            let case = format!("{damaged:?} at removal {number}");
            let root = tempfile::tempdir().expect("temp dir");
            let dir = root.path().join("undo");
            let names = UndoRing::new(dir.clone(), ROM);
            for (seq, state) in [5, 9, HIGHEST].into_iter().zip(&states) {
                let file = encode_file_with_meta(ROM, &SlotMeta::default(), state);
                std::fs::create_dir_all(&dir).expect("undo folder");
                std::fs::write(names.path_for(seq), file).expect("entry");
            }
            let mut ring = UndoRing::open(dir.clone(), ROM);
            let files: Vec<PathBuf> = damaged.iter().map(|seq| names.path_for(*seq)).collect();
            replace_before_removal_number(number, files.clone());
            // Without a low number for the last entry there is no room above it.
            let pushed = ring.push(SlotMeta::default(), &states[3]).is_ok();
            assert_removal_was_reached();
            let mut reopened = UndoRing::open(dir, ROM);
            let intact: Vec<(u64, u8)> = reopened
                .entries()
                .filter_map(|held| Some((held.seq, reopened.read_seq(held.seq).ok()?)))
                .map(|(seq, state)| (seq, save_of(&state)[0]))
                .collect();
            let saves: Vec<u8> = intact.iter().map(|(_, save)| *save).collect();
            assert!(saves.is_sorted(), "{case}: {intact:?}");
            assert_eq!(saves.contains(&4), pushed, "{case}");
            let lost = 3 + usize::from(pushed) - intact.len();
            assert!(lost <= damaged.len(), "{case}: {intact:?}");
            // This run offers them in the same order.
            let mut live = ring.entries().map(|held| held.seq);
            let same = intact.iter().all(|(seq, _)| live.any(|held| held == *seq));
            assert!(same, "{case}: {intact:?}");
            for file in files {
                let bytes = std::fs::read(file).expect("foreign file");
                assert_eq!(bytes, b"not a state", "{case}");
            }
            reopened
                .undo_load(SlotMeta::default(), |_: &LoadableState| {
                    Ok::<(), io::Error>(())
                })
                .expect("undo");
            let restored = save_of(&capture_session().expect("capture"))[0];
            assert_eq!(Some(&restored), saves.last(), "{case}");
        }
    });
}

/// An older entry stays if the copy that made it redundant changes after the
/// two were compared, and a file that takes the older one's name stays too.
#[test]
fn a_file_replaced_during_trimming_deletes_nothing() {
    on_session_thread(|| {
        boot_with_eeprom();
        let mut saves: Vec<[u8; 8]> = (1..=9).map(|n| [n; 8]).collect();
        saves[8] = saves[0];
        let states: Vec<Vec<u8>> = saves
            .iter()
            .map(|save| next_state_with_save(*save))
            .collect();
        let other = next_state_with_save([99; 8]);
        let other = encode_file_with_meta(ROM, &SlotMeta::default(), &other);
        for replaced in [1, 9] {
            let root = tempfile::tempdir().expect("temp dir");
            let dir = root.path().join("undo");
            let mut ring = UndoRing::new(dir.clone(), ROM);
            for state in &states[..8] {
                ring.push(SlotMeta::default(), state).expect("push");
            }
            replace_before_removal(ring.path_for(replaced), other.clone());
            ring.push(SlotMeta::default(), &states[8]).expect("ninth");
            assert_removal_was_reached();
            let mut expected = saves.clone();
            expected[replaced as usize - 1] = [99; 8];
            assert_eq!(offered_saves(&ring)[0], expected);
            assert_eq!(offered_saves(&UndoRing::open(dir, ROM))[0], expected);
        }
    });
}

/// While a load runs its backup, another program changes the entry the load
/// just published for the live session. The file stays and nothing loads.
#[test]
fn a_changed_safety_entry_stops_the_load_and_is_not_removed() {
    on_session_thread(|| {
        boot_with_eeprom();
        let target = next_state_with_save([1; 8]);
        let other = next_state_with_save([77; 8]);
        let other = encode_file_with_meta(ROM, &SlotMeta::default(), &other);
        write_eeprom_block([2; 8]);
        run_field();
        let live = capture_session().expect("live");
        for (bytes, backup_fails) in [
            (other.clone(), false),
            (other, true),
            (b"unreadable".to_vec(), false),
            (b"unreadable".to_vec(), true),
        ] {
            let root = tempfile::tempdir().expect("temp dir");
            let mut ring = UndoRing::new(root.path().join("undo"), ROM);
            let entry = ring.path_for(1);
            let target = LoadableState::decode(&target).expect("decode");
            let refused = ring.load_with_undo(target, SlotMeta::default(), |_| {
                write_atomically(&entry, &bytes)?;
                if backup_fails {
                    return Err(std::io::Error::other("disk full"));
                }
                Ok(())
            });
            let refused = refused.expect_err("nothing may load").to_string();
            assert!(
                refused.contains(if backup_fails { "disk full" } else { "changed" }),
                "{refused}"
            );
            assert_eq!(std::fs::read(&entry).expect("foreign file"), bytes);
            assert_eq!(capture_session().expect("live"), live);
            assert!(ring.is_empty());
        }
    });
}

#[test]
fn memory_rules_save_state_header_has_zero_delta_when_inactive_and_enforces_match() {
    let root = tempfile::tempdir().expect("temp dir");
    let slots = StateSlots::new(root.path(), ROM);

    // Inactive / rule-free metadata emits only version + flags=0 (2 bytes),
    // identical to pre-memory-rules headers.
    let plain_meta = SlotMeta::default();
    assert_eq!(meta::encode_meta(&plain_meta), vec![1u8, 0u8]);

    // Active memory-rules metadata round-trips digest and fired sequences.
    let digest_a = [0xAA; 32];
    let digest_b = [0xBB; 32];
    let ruled_meta = SlotMeta {
        title: None,
        note: None,
        saved_at_unix_ms: Some(1_766_500_000_000),
        play_time_secs: Some(42),
        thumbnail: None,
        memory_rules_digest: Some(digest_a),
        memory_rules_fired_sequences: vec![1, 5],
        mod_profile: None,
        extension_checkpoint: None,
    };
    slots
        .write_with_meta(StateSlot::One, &plain_meta, b"plain-payload")
        .expect("write plain");
    slots
        .write_with_meta(StateSlot::Two, &ruled_meta, b"ruled-payload")
        .expect("write ruled");

    let (decoded_meta, decoded_payload) = slots.read_with_meta(StateSlot::Two).expect("read ruled");
    assert_eq!(decoded_meta, ruled_meta);
    assert_eq!(decoded_payload, b"ruled-payload");
    assert_eq!(
        slots.read_meta(StateSlot::Two).expect("read meta only"),
        ruled_meta
    );

    // Compatibility checks reject mismatches and accept exact matches.
    assert!(validate_memory_rules_digest(None, None).is_ok());
    assert!(validate_memory_rules_digest(Some(digest_a), Some(digest_a)).is_ok());
    assert!(matches!(
        validate_memory_rules_digest(Some(digest_a), None),
        Err(StateFileError::MemoryRulesMismatch)
    ));
    assert!(matches!(
        validate_memory_rules_digest(None, Some(digest_a)),
        Err(StateFileError::MemoryRulesMismatch)
    ));
    assert!(matches!(
        validate_memory_rules_digest(Some(digest_a), Some(digest_b)),
        Err(StateFileError::MemoryRulesMismatch)
    ));

    // In a rule-free session, slot 1 is loadable and slot 2 (with active rules) is not.
    let summaries = slots.slot_summaries();
    assert!(summaries[0].as_ref().expect("slot 1").loadable);
    assert!(!summaries[1].as_ref().expect("slot 2").loadable);
}

#[test]
fn undo_captures_write_once_latch_after_settlement_and_does_not_refire_on_undo() {
    use fn64_abi::memory_rules::{
        fired_write_once_sequence_numbers, install_rule_group, MemoryRule, MemoryRuleAction,
        MemoryRuleEvent, MemoryRuleGroup, MemoryRulePredicate, MemoryRuleWidth, RdramRuleAddress,
    };

    on_session_thread(|| {
        let root = tempfile::tempdir().expect("temp dir");
        let mut ring = UndoRing::new(root.path().join("undo"), ROM);

        boot_with_eeprom();
        run_field();

        // Install a WriteOnce rule (sequence 77) gated by trigger byte 0x8038_0004 == 0x01.
        // Uses 0x8038_0000..0x8038_0008 (outside synthetic_kernel's 0xa030_0000..0xa030_1000
        // xorshift scatter buffer and 0x0040_0000 PI DMA buffer).
        // While 0x8038_0004 == 0, it does not fire on VI boundaries.
        let group = MemoryRuleGroup::new(
            "undo-write-once",
            "Undo WriteOnce",
            vec![MemoryRule {
                rule_id: "once-77".to_owned(),
                label: "Once 77".to_owned(),
                enabled: true,
                sequence_number: 77,
                event: MemoryRuleEvent::OnViBoundary,
                address: RdramRuleAddress::parse(0x8038_0000, MemoryRuleWidth::U16).unwrap(),
                width: MemoryRuleWidth::U16,
                predicate: MemoryRulePredicate::eq(0x8038_0004, MemoryRuleWidth::U8, 0x01)
                    .unwrap(),
                action: MemoryRuleAction::WriteOnce { value: 0xCAFE },
            }],
        )
        .unwrap();
        let expected_digest = install_rule_group(group)
            .expect("install WriteOnce rule")
            .expect("active digest");

        run_field();
        assert!(
            fired_write_once_sequence_numbers().is_empty(),
            "rule must not fire while trigger is 0"
        );
        let state_a = capture_session().expect("capture A before WriteOnce fired");

        // Advance past the midpoint of the current field (without crossing the
        // next VI boundary), arm the trigger byte, and latch a pending EEPROM
        // write (~15 ms) so `load_with_undo`'s settlement MUST cross the next
        // VI boundary (firing WriteOnce rule 77) before capturing the safety
        // snapshot.
        let field_start_time = fn64_abi::sim_time();
        let vi_before = fn64_abi::device_trace_summary().vi_interrupts;
        while fn64_abi::sim_time() < field_start_time + 800_000
            && fn64_abi::device_trace_summary().vi_interrupts == vi_before
        {
            assert!(fn64_abi::run_one_step());
        }
        assert_eq!(
            fn64_abi::device_trace_summary().vi_interrupts,
            vi_before,
            "still inside the same VI field before latching EEPROM write"
        );
        assert!(fn64_abi::recompiled::write_guest_physical(0x0038_0004, &[0x01]));
        write_eeprom_block(*b"settle99");
        assert!(
            fired_write_once_sequence_numbers().is_empty(),
            "WriteOnce has not fired yet before settlement"
        );
        let pre_settlement_meta = SlotMeta::default().with_live_memory_rules();
        assert!(pre_settlement_meta.memory_rules_fired_sequences.is_empty());

        let load_a = LoadableState::decode(&state_a).expect("decode A");
        let entry = ring
            .load_with_undo(load_a, pre_settlement_meta, |_| Ok::<(), std::io::Error>(()))
            .expect("load A with undo");
        // Verify settlement actually crossed a VI boundary and fired rule 77
        // BEFORE the safety snapshot was written!
        assert_eq!(entry.meta.memory_rules_digest, Some(expected_digest));
        assert_eq!(
            entry.meta.memory_rules_fired_sequences,
            vec![77],
            "safety snapshot metadata must capture post-settlement WriteOnce latch"
        );

        // Now undo back to the settled safety snapshot where rule 77 already fired.
        ring.undo_load(SlotMeta::default(), |_: &LoadableState| {
            Ok::<(), std::io::Error>(())
        })
        .expect("undo back to post-settlement state");
        assert_eq!(
            fired_write_once_sequence_numbers(),
            vec![77],
            "undo must restore the fired WriteOnce latch from safety metadata"
        );
        assert_eq!(
            fn64_abi::recompiled::read_guest_physical(0x0038_0000, 2).unwrap(),
            0xCAFEu16.to_be_bytes()
        );

        // Overwrite the target address to a sentinel value and advance another
        // VI boundary: WriteOnce must NOT fire a second time!
        assert!(fn64_abi::recompiled::write_guest_physical(
            0x0038_0000,
            &0x1111u16.to_be_bytes()
        ));
        run_field();
        assert_eq!(
            fn64_abi::recompiled::read_guest_physical(0x0038_0000, 2).unwrap(),
            0x1111u16.to_be_bytes(),
            "WriteOnce rule must not re-fire after undoing to post-settlement snapshot"
        );
    });
}

#[test]
fn mod_profile_save_state_bit5_enforces_receipt_sim_policy_and_zero_unprofiled_delta() {
    use std::collections::BTreeSet;

    let rom_sha = [0x44u8; 32];
    let payload = b"synthetic-session-bytes";
    let unprofiled_meta = SlotMeta {
        title: None,
        note: None,
        saved_at_unix_ms: Some(1_700_000_000_000),
        play_time_secs: Some(42),
        thumbnail: None,
        memory_rules_digest: None,
        memory_rules_fired_sequences: Vec::new(),
        mod_profile: None,
        extension_checkpoint: None,
    };

    // Unprofiled encoding must keep bit 5 clear and omit R/S bytes completely.
    let encoded_unprofiled = meta::encode_meta(&unprofiled_meta);
    assert_eq!(encoded_unprofiled[0], 1); // meta version 1
    assert_eq!(encoded_unprofiled[1] & (1 << 5), 0);
    assert_eq!(encoded_unprofiled.len(), 2 + 8 + 8);
    assert_eq!(meta::decode_meta(&encoded_unprofiled).unwrap(), unprofiled_meta);

    // Profiled encoding sets bit 5 and appends R (32B) then S (32B).
    let policy_a = ModProfileStatePolicy {
        receipt_sha256: [0x11u8; 32],
        simulation_policy_sha256: [0x22u8; 32],
    };
    let policy_b = ModProfileStatePolicy {
        receipt_sha256: [0x11u8; 32],
        simulation_policy_sha256: [0x33u8; 32],
    };
    let profiled_meta = unprofiled_meta.clone().with_mod_profile(Some(policy_a));
    let encoded_profiled = meta::encode_meta(&profiled_meta);
    assert_ne!(encoded_profiled[1] & (1 << 5), 0);
    assert_eq!(encoded_profiled.len(), encoded_unprofiled.len() + 64);
    assert_eq!(&encoded_profiled[encoded_unprofiled.len()..encoded_unprofiled.len() + 32], &[0x11u8; 32]);
    assert_eq!(&encoded_profiled[encoded_unprofiled.len() + 32..], &[0x22u8; 32]);
    assert_eq!(meta::decode_meta(&encoded_profiled).unwrap(), profiled_meta);

    // Both-sided presence & equality checks in slot_summaries and validate_slot_meta_policy.
    let dir = tempfile::tempdir().unwrap();
    let slots_unprofiled = StateSlots::new(dir.path(), rom_sha);
    slots_unprofiled
        .write_with_meta(StateSlot::One, &unprofiled_meta, payload)
        .unwrap();
    slots_unprofiled
        .write_with_meta(StateSlot::Two, &profiled_meta, payload)
        .unwrap();

    // Unprofiled session accepts slot 1, rejects slot 2 (profiled).
    let unprof_summaries = slots_unprofiled.slot_summaries();
    assert!(unprof_summaries[0].as_ref().unwrap().loadable);
    assert!(!unprof_summaries[1].as_ref().unwrap().loadable);

    // Profiled session A rejects slot 1 (copied unprofiled slot), accepts slot 2.
    let slots_a = StateSlots::new(dir.path(), rom_sha)
        .with_policy(SaveStatePolicy::default().with_mod_profile(policy_a));
    let a_summaries = slots_a.slot_summaries();
    assert!(!a_summaries[0].as_ref().unwrap().loadable);
    assert!(a_summaries[1].as_ref().unwrap().loadable);

    // Alternate simulation policy B rejects both slots.
    let slots_b = StateSlots::new(dir.path(), rom_sha)
        .with_policy(SaveStatePolicy::default().with_mod_profile(policy_b));
    let b_summaries = slots_b.slot_summaries();
    assert!(!b_summaries[0].as_ref().unwrap().loadable);
    assert!(!b_summaries[1].as_ref().unwrap().loadable);

    // Active WriteOnce restriction and sorted/unique check.
    let rules_digest = [0x99u8; 32];
    let allowed: BTreeSet<u64> = [10, 20].into_iter().collect();
    let strict_policy = SaveStatePolicy::default()
        .with_mod_profile(policy_a)
        .with_active_write_once_sequences(allowed);

    let mut good_wo = profiled_meta.clone();
    good_wo.memory_rules_digest = Some(rules_digest);
    good_wo.memory_rules_fired_sequences = vec![10, 20];
    assert!(validate_slot_meta_policy(&good_wo, Some(rules_digest), &strict_policy).is_ok());

    // Unsorted / duplicate sequence rejected.
    let mut dup_wo = good_wo.clone();
    dup_wo.memory_rules_fired_sequences = vec![10, 10];
    assert!(matches!(
        validate_slot_meta_policy(&dup_wo, Some(rules_digest), &strict_policy),
        Err(StateFileError::MemoryRulesMismatch)
    ));

    // Sequence outside active WriteOnce set rejected.
    let mut foreign_wo = good_wo.clone();
    foreign_wo.memory_rules_fired_sequences = vec![10, 99];
    assert!(matches!(
        validate_slot_meta_policy(&foreign_wo, Some(rules_digest), &strict_policy),
        Err(StateFileError::MemoryRulesMismatch)
    ));
}

#[test]
fn undo_ring_reload_from_disk_recovers_profiled_history_after_m1_rules_install() {
    use fn64_abi::memory_rules::{
        MemoryRule, MemoryRuleAction, MemoryRuleEvent, MemoryRuleGroup, MemoryRulePredicate,
        MemoryRuleWidth, RdramRuleAddress,
    };

    on_session_thread(|| {
        boot_with_eeprom();
        run_field();
        let captured = capture_session().expect("capture real session payload");
        let dir = tempfile::tempdir().unwrap();
        let rom_sha = [0x42u8; 32];
        let profile_policy = ModProfileStatePolicy {
            receipt_sha256: [0x11u8; 32],
            simulation_policy_sha256: [0x22u8; 32],
        };

        let make_group = || {
            MemoryRuleGroup::new(
                "mod-profile",
                "undo-relaunch",
                vec![MemoryRule {
                    rule_id: "pkg/0/r1".into(),
                    label: "freeze".into(),
                    enabled: true,
                    sequence_number: 1,
                    event: MemoryRuleEvent::OnViBoundary,
                    address: RdramRuleAddress::parse(0x8010_0000, MemoryRuleWidth::U8).unwrap(),
                    width: MemoryRuleWidth::U8,
                    predicate: MemoryRulePredicate::Always,
                    action: MemoryRuleAction::Freeze { value: 0x77 },
                }],
            )
            .unwrap()
        };

        // Session 1: M1 rules active, record an undo entry on disk.
        let active_digest = fn64_abi::memory_rules::install_rule_group(make_group())
            .unwrap()
            .expect("active mutator digest");
        let policy = SaveStatePolicy::default().with_mod_profile(profile_policy);
        let mut ring1 =
            UndoRing::open_with_policy(dir.path().to_path_buf(), rom_sha, policy.clone());
        let meta = SlotMeta::from_system_time(SystemTime::now(), Some(30), None)
            .with_live_memory_rules()
            .with_mod_profile(Some(profile_policy));
        assert_eq!(meta.memory_rules_digest, Some(active_digest));
        ring1.push(meta, &captured).unwrap();
        assert_eq!(ring1.len(), 1);
        drop(ring1);

        // Session 2 relaunch: UndoRing opens BEFORE M1 rules are installed (simulating boot_inner).
        fn64_abi::memory_rules::clear_rule_group();
        let mut ring2 = UndoRing::open_with_policy(dir.path().to_path_buf(), rom_sha, policy);
        assert_eq!(
            ring2.len(),
            0,
            "pre-install scan cannot admit entries whose M1 rules are not active yet"
        );

        // Install the matching M1 rules, then reload_from_disk -> undo history survives!
        fn64_abi::memory_rules::install_rule_group(make_group()).unwrap();
        ring2.reload_from_disk();
        assert_eq!(
            ring2.len(),
            1,
            "relaunch reload must preserve valid undo history"
        );
        let (_, payload) = ring2.read_newest().expect("undo entry readable");
        assert_eq!(payload, captured);

        fn64_abi::memory_rules::clear_rule_group();
    });
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )
))]
#[test]
fn confined_states_lock_rejects_symlinked_states_rom_dir_and_undo_dir() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let child_root = tmp.path().join("child");
    let states_dir = child_root.join("states");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&states_dir).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let rom_sha = [0xAAu8; 32];
    let other_rom_sha = [0xBBu8; 32];
    let rom_hex: String = rom_sha.iter().map(|b| format!("{b:02x}")).collect();

    // 0. Symlinked `states/<D>.lock` must fail closed at `acquire_confined`.
    let outside_lock = outside.join("escaped.lock");
    std::fs::write(&outside_lock, b"").unwrap();
    symlink(&outside_lock, states_dir.join(format!("{rom_hex}.lock"))).unwrap();
    assert!(
        StatesLock::acquire_confined(&child_root, &states_dir, rom_sha).is_err(),
        "symlinked states/<D>.lock must fail closed"
    );
    std::fs::remove_file(states_dir.join(format!("{rom_hex}.lock"))).unwrap();

    // 1. Symlinked `states/<D>/` must be rejected by `slots_confined`.
    symlink(&outside, states_dir.join(&rom_hex)).unwrap();
    let lock = StatesLock::acquire_confined(&child_root, &states_dir, rom_sha).unwrap();
    assert!(
        lock.slots_confined().is_err(),
        "symlinked states/<D> must fail closed"
    );
    drop(lock);
    std::fs::remove_file(states_dir.join(&rom_hex)).unwrap();

    // 2. Real `states/<D>/` with symlinked `states/<D>/undo` must fail closed.
    std::fs::create_dir_all(states_dir.join(&rom_hex)).unwrap();
    symlink(&outside, states_dir.join(&rom_hex).join("undo")).unwrap();
    let lock = StatesLock::acquire_confined(&child_root, &states_dir, rom_sha).unwrap();
    assert!(
        lock.slots_confined().is_err(),
        "symlinked states/<D>/undo must fail closed"
    );
    drop(lock);
    std::fs::remove_file(states_dir.join(&rom_hex).join("undo")).unwrap();

    // 3. Clean real dirs succeed, reject duplicate same-ROM locks, allow
    //    different-ROM locks concurrently, and write/read strictly inside pinned handles.
    let lock = StatesLock::acquire_confined(&child_root, &states_dir, rom_sha).unwrap();
    assert!(matches!(
        StatesLock::acquire_confined(&child_root, &states_dir, rom_sha),
        Err(StatesLockError::InUse)
    ));
    let _other_lock =
        StatesLock::acquire_confined(&child_root, &states_dir, other_rom_sha).unwrap();
    let slots = lock.slots_confined().unwrap();
    slots.write(StateSlot::One, b"confined-slot-bytes").unwrap();
    assert_eq!(slots.read(StateSlot::One).unwrap(), b"confined-slot-bytes");
    let mut undo = slots.open_undo_ring();
    undo.push(SlotMeta::default(), b"confined-undo-bytes").unwrap();
    assert_eq!(undo.read_newest().unwrap().1, b"confined-undo-bytes");
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )
))]
#[test]
fn confined_undo_reload_enumerates_and_reads_from_same_pinned_dir_after_path_swap() {
    on_session_thread(|| {
        boot_with_eeprom();
        let state_1 = next_state_with_save([1; 8]);
        let state_2 = next_state_with_save([2; 8]);

        let tmp = tempfile::tempdir().unwrap();
        let child_root = tmp.path().join("child");
        let states_dir = child_root.join("states");
        std::fs::create_dir_all(&states_dir).unwrap();

        let rom_hex: String = ROM.iter().map(|b| format!("{b:02x}")).collect();
        let undo_path = states_dir.join(&rom_hex).join("undo");

        let lock = StatesLock::acquire_confined(&child_root, &states_dir, ROM).unwrap();
        let slots = lock.slots_confined().unwrap();
        let mut undo = slots.open_undo_ring();
        let pushed = undo.push(SlotMeta::default(), &state_1).unwrap();
        assert_eq!(pushed.seq, 1);

        // Swap the directory at the original `states/<D>/undo` pathname for a
        // decoy directory containing a different valid undo entry (`seq = 2`).
        let moved_path = states_dir.join(&rom_hex).join("undo-moved");
        std::fs::rename(&undo_path, &moved_path).unwrap();
        std::fs::create_dir_all(&undo_path).unwrap();
        let decoy_bytes = encode_file_with_meta(ROM, &SlotMeta::default(), &state_2);
        std::fs::write(undo_path.join("undo-2.checkpoint"), &decoy_bytes).unwrap();

        // Reloading twice must enumerate and read strictly from the original
        // pinned directory handle (rewinddir + readdir), never seeing the decoy
        // directory placed at the old pathname.
        for _ in 0..2 {
            undo.reload_from_disk();
            assert_eq!(
                undo.entries().map(|e| e.seq).collect::<Vec<_>>(),
                vec![1],
                "confined reload must enumerate only the original pinned directory"
            );
            let (entry, payload) = undo.read_newest().expect("pinned undo entry readable");
            assert_eq!(entry.seq, 1);
            assert_eq!(payload, state_1);
        }
    });
}

#[test]
fn extension_checkpoint_bit6_wire_encoding_and_policy_gates() {
    let profile = ModProfileStatePolicy {
        receipt_sha256: [0x11; 32],
        simulation_policy_sha256: [0x22; 32],
    };
    let mut cp = ExtensionCheckpoint::initial([0x33; 32]);
    cp.vi_ordinal = 9;
    cp.poll_ordinal = 12;
    cp.polls_since_vi = 2;
    cp.event_digest = [0x44; 32];
    cp.fired_effect_mask = 0x0001;
    cp.state_words[0] = 0x1234_5678;

    // 1. Round-trip bit 5 + bit 6 metadata.
    let meta = SlotMeta::from_system_time(SystemTime::now(), Some(42), None)
        .with_mod_profile(Some(profile))
        .with_extension_checkpoint(Some(cp));
    let encoded = encode_file_with_meta(ROM, &meta, b"payload");
    let (decoded_meta, payload) = decode_file_with_meta(ROM, &encoded).expect("decode v2 + bit 6");
    assert_eq!(payload, b"payload");
    assert_eq!(decoded_meta.mod_profile, Some(profile));
    assert_eq!(decoded_meta.extension_checkpoint, Some(cp));

    // 2. Unarmed meta omits bit 6 and stays byte-identical to M2 encoding.
    let unarmed = SlotMeta::from_system_time(SystemTime::now(), Some(42), None)
        .with_mod_profile(Some(profile));
    let unarmed_bytes = meta::encode_meta(&unarmed);
    assert_eq!(unarmed_bytes[1] & (1 << 6), 0);
    let armed_bytes = meta::encode_meta(&meta);
    assert_eq!(armed_bytes.len(), unarmed_bytes.len() + EXTENSION_CHECKPOINT_LEN);
    assert_eq!(armed_bytes[1] & (1 << 6), 1 << 6);

    // 3. Bit 6 without bit 5 must be rejected as Damaged.
    let mut orphan_bit6 = Vec::new();
    orphan_bit6.push(1u8); // META_FORMAT_VERSION
    orphan_bit6.push(1u8 << 6); // bit 6 without bit 5
    orphan_bit6.extend_from_slice(&cp.encode());
    assert!(matches!(
        meta::decode_meta(&orphan_bit6),
        Err(StateFileError::Damaged)
    ));

    // 4. Policy mismatch checks (both-sided presence and digest E equality).
    let policy_armed = SaveStatePolicy::default()
        .with_mod_profile(profile)
        .with_extension_digest([0x33; 32]);
    let policy_unarmed = SaveStatePolicy::default().with_mod_profile(profile);
    let policy_wrong_e = SaveStatePolicy::default()
        .with_mod_profile(profile)
        .with_extension_digest([0x99; 32]);

    assert!(validate_slot_meta_policy(&decoded_meta, None, &policy_armed).is_ok());
    assert!(matches!(
        validate_slot_meta_policy(&decoded_meta, None, &policy_unarmed),
        Err(StateFileError::ExtensionMismatch)
    ));
    assert!(matches!(
        validate_slot_meta_policy(&unarmed, None, &policy_armed),
        Err(StateFileError::ExtensionMismatch)
    ));
    assert!(matches!(
        validate_slot_meta_policy(&decoded_meta, None, &policy_wrong_e),
        Err(StateFileError::ExtensionMismatch)
    ));
}

#[test]
fn extension_armed_session_capture_restore_undo_redo_and_bare_refusal() {
    use fn64_abi::extension::{
        install_extension, ExtensionAdapterFault, ExtensionDriverConfig, ExtensionEventInput,
        ExtensionEventOutput, ExtensionRuntimeAdapter,
    };

    struct CounterExt;
    impl ExtensionRuntimeAdapter for CounterExt {
        fn on_event(
            &mut self,
            input: &ExtensionEventInput<'_>,
        ) -> Result<ExtensionEventOutput, ExtensionAdapterFault> {
            let mut next = input.state;
            next[0] = next[0].wrapping_add(1);
            Ok(ExtensionEventOutput {
                next_state: next,
                emitted_effect: None,
            })
        }
    }

    on_session_thread(|| {
        boot_with_eeprom();
        let ext_digest = [0x77; 32];
        let profile = ModProfileStatePolicy {
            receipt_sha256: [0x11; 32],
            simulation_policy_sha256: [0x22; 32],
        };
        let cfg = ExtensionDriverConfig {
            extension_digest: ext_digest,
            module_sha256: [0x88; 32],
            allow_vi: true,
            allow_poll: false,
            allow_snapshot_cells: false,
            allow_effect_write: false,
            cells: Vec::new(),
            effects: Vec::new(),
            confirmed_data_ranges: Vec::new(),
        };
        install_extension(cfg, Box::new(CounterExt)).unwrap();

        // Bare capture_session() MUST refuse when an extension is armed.
        assert!(matches!(
            capture_session(),
            Err(SaveStateError::Incompatible(_))
        ));

        // Advance one VI so state[0] == 1, capture A.
        fn64_abi::extension::try_execute_on_vi_boundary(fn64_runtime::EmulatedInstant::new(
            1_562_500,
        ))
        .unwrap();
        let (state_a, cp_a) = capture_session_with_extension().expect("capture A with extension");
        let cp_a = cp_a.expect("armed capture returns checkpoint");
        assert_eq!(cp_a.vi_ordinal, 1);
        assert_eq!(cp_a.state_words[0], 1);

        // Bare LoadableState::restore() MUST refuse when armed.
        let bare = LoadableState::decode(&state_a).unwrap();
        assert!(matches!(
            bare.restore(),
            Err(SaveStateError::Incompatible(_))
        ));

        // Advance two more VIs so state[0] == 3.
        fn64_abi::extension::try_execute_on_vi_boundary(fn64_runtime::EmulatedInstant::new(
            3_125_000,
        ))
        .unwrap();
        fn64_abi::extension::try_execute_on_vi_boundary(fn64_runtime::EmulatedInstant::new(
            4_687_500,
        ))
        .unwrap();
        let cp_b = fn64_abi::extension::current_checkpoint().unwrap();
        assert_eq!(cp_b.vi_ordinal, 3);
        assert_eq!(cp_b.state_words[0], 3);

        // Load A through UndoRing::load_with_undo_and_extension, then Undo -> B, Redo -> A!
        let tmp = tempfile::tempdir().unwrap();
        let policy = SaveStatePolicy::default()
            .with_mod_profile(profile)
            .with_extension_digest(ext_digest);
        let mut ring = UndoRing::open_with_policy(tmp.path().join("undo"), ROM, policy.clone());
        let meta_a = SlotMeta::from_system_time(SystemTime::now(), Some(1), None)
            .with_mod_profile(Some(profile))
            .with_extension_checkpoint(Some(cp_a));
        let prep_a = prepare_extension_restore_from_meta(&meta_a, &policy).unwrap();
        let load_a = LoadableState::decode(&state_a).unwrap();
        ring.load_with_undo_and_extension(
            load_a,
            prep_a,
            SlotMeta::default().with_mod_profile(Some(profile)),
            |_| Ok::<(), std::io::Error>(()),
        )
        .expect("extension-aware load_with_undo succeeds");

        assert_eq!(
            fn64_abi::extension::current_checkpoint().unwrap(),
            cp_a,
            "checkpoint restored to A"
        );

        let ok_saves = |_: &LoadableState| Ok::<(), std::io::Error>(());
        ring.undo_load(SlotMeta::default().with_mod_profile(Some(profile)), ok_saves)
            .expect("undo restores pre-load extension checkpoint B");
        let after_undo = fn64_abi::extension::current_checkpoint().unwrap();
        assert_eq!(after_undo.vi_ordinal, 3);
        assert_eq!(after_undo.state_words[0], 3);
        assert_eq!(after_undo.event_digest, cp_b.event_digest);

        ring.redo_load(SlotMeta::default().with_mod_profile(Some(profile)), ok_saves)
            .expect("redo restores extension checkpoint A");
        assert_eq!(fn64_abi::extension::current_checkpoint().unwrap(), cp_a);

        fn64_abi::extension::clear_extension();
    });
}

#[test]
fn b1_metadata_stripping_shortcuts_refuse_extension_checkpoint_slots_and_undo_history() {
    let tmp = tempfile::tempdir().unwrap();
    let profile = ModProfileStatePolicy {
        receipt_sha256: [0x11; 32],
        simulation_policy_sha256: [0x22; 32],
    };
    let ext_digest = [0x55; 32];
    let mut cp = ExtensionCheckpoint::initial(ext_digest);
    cp.vi_ordinal = 7;
    cp.poll_ordinal = 11;
    cp.polls_since_vi = 1;
    cp.event_digest = [0x66; 32];
    cp.state_words[0] = 0xCAFE_BABE;

    let ext_meta = SlotMeta::from_system_time(SystemTime::now(), Some(12), None)
        .with_mod_profile(Some(profile))
        .with_extension_checkpoint(Some(cp));
    let payload = b"synthetic-extension-state-payload";

    // 1. Bare `decode_file` must refuse files carrying bit-6 checkpoint metadata.
    let encoded = encode_file_with_meta(ROM, &ext_meta, payload);
    assert!(matches!(
        decode_file(ROM, &encoded),
        Err(StateFileError::ExtensionMetadataRequired)
    ));
    let (decoded_meta, decoded_payload) =
        decode_file_with_meta(ROM, &encoded).expect("metadata-preserving decode succeeds");
    assert_eq!(decoded_meta.extension_checkpoint, Some(cp));
    assert_eq!(decoded_payload, payload);

    // 2. Numbered slots: bare `StateSlots::write` and `StateSlots::read` must refuse.
    let policy = SaveStatePolicy::default()
        .with_mod_profile(profile)
        .with_extension_digest(ext_digest);
    let slots = StateSlots::new(tmp.path(), ROM).with_policy(policy.clone());
    assert!(matches!(
        slots.write(StateSlot::One, payload),
        Err(StateFileError::ExtensionMetadataRequired)
    ));
    slots
        .write_with_meta(StateSlot::One, &ext_meta, payload)
        .expect("write_with_meta succeeds");
    assert!(matches!(
        slots.read(StateSlot::One),
        Err(StateFileError::ExtensionMetadataRequired)
    ));
    let (slot_meta, slot_payload) = slots
        .read_with_meta(StateSlot::One)
        .expect("read_with_meta succeeds");
    assert_eq!(slot_meta.extension_checkpoint, Some(cp));
    assert_eq!(slot_payload, payload);

    // 3. Undo/redo history: bare `read_seq`, `read_redo_seq`, and `read_newest`
    //    must refuse, while `*_with_meta` preserves the exact 340-byte checkpoint.
    let mut ring = UndoRing::open_with_policy(tmp.path().join("undo"), ROM, policy);
    let pushed = ring.push(ext_meta.clone(), payload).expect("push undo entry");
    assert!(matches!(
        ring.read_seq(pushed.seq),
        Err(StateFileError::ExtensionMetadataRequired)
    ));
    assert!(matches!(
        ring.read_newest(),
        Err(StateFileError::ExtensionMetadataRequired)
    ));
    let (seq_meta, seq_payload) = ring
        .read_seq_with_meta(pushed.seq)
        .expect("read_seq_with_meta preserves checkpoint");
    assert_eq!(seq_meta.extension_checkpoint, Some(cp));
    assert_eq!(seq_payload, payload);
    let (newest_entry, newest_meta, newest_payload) = ring
        .read_newest_with_meta()
        .expect("read_newest_with_meta preserves checkpoint");
    assert_eq!(newest_entry.seq, pushed.seq);
    assert_eq!(newest_meta.extension_checkpoint, Some(cp));
    assert_eq!(newest_payload, payload);

    // Also verify a redo file directly via `read_redo_seq` vs `read_redo_seq_with_meta`.
    std::fs::write(ring.redo_path_for(99), &encoded).unwrap();
    assert!(matches!(
        ring.read_redo_seq(99),
        Err(StateFileError::ExtensionMetadataRequired)
    ));
    let (redo_meta, redo_payload) = ring
        .read_redo_seq_with_meta(99)
        .expect("read_redo_seq_with_meta preserves checkpoint");
    assert_eq!(redo_meta.extension_checkpoint, Some(cp));
    assert_eq!(redo_payload, payload);
}
