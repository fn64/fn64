use super::*;
use crate::synthetic_kernel::{synthetic_kernel, COUNTERS};
use crate::{on_session_thread, StartOptions, GUEST_RDRAM_LEN};
use fn64_render::RenderBackend as _;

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
    boot_cartridge(synthetic_kernel());
}

fn boot_cartridge(prepared: crate::PreparedRom) {
    let tv_type = prepared.tv_type();
    let save_type = prepared.inferred_save_type();
    let installed = prepared.install();
    crate::configure_interactive_observation();
    fn64_abi::set_audio_task_lle_accuracy();
    fn64_abi::set_audio_backend(Box::new(OrderedAudio::default()), GUEST_RDRAM_LEN);
    fn64_abi::set_save(Box::new(fn64_runtime::InMemorySaveStorage::for_device(save_type)));
    installed.bind_flash_handle();
    let (mut backend, session) = fn64_render_wgpu::WgpuBackend::try_new().expect("GPU adapter");
    backend.enable_presented_post_vi_field_delivery().expect("post-VI delivery");
    backend
        .create(&fn64_render::RenderConfig::for_tv(320, 240, tv_type))
        .expect("create renderer");
    fn64_abi::set_threaded_render_backend(Box::new(backend), GUEST_RDRAM_LEN);
    fn64_abi::set_raw_dpc_session(session);
    installed.start(StartOptions::default()).expect("start");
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

fn assert_same_timeline(name: &str, expected: &[String], actual: &[String]) {
    assert_eq!(expected.len(), FIELDS_COMPARED + 1);
    assert_eq!(expected.len(), actual.len());
    for (field, (a, b)) in expected.iter().zip(actual).enumerate() {
        assert_eq!(a, b, "{name} diverged at field {field}");
    }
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
        boot_cartridge(crate::PreparedRom::discover(&rom, Default::default()).expect("discover"));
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

const ROM: [u8; 32] = [7; 32];

#[test]
fn an_oversized_slot_file_is_refused_without_reading_it_whole() {
    let root = tempfile::tempdir().expect("temp dir");
    let slots = StateSlots::new(root.path(), ROM);
    slots.write(StateSlot::One, b"session").expect("write");
    // Sparse, and more than any allocation could hold.
    std::fs::File::options()
        .write(true)
        .open(slots.path(StateSlot::One))
        .and_then(|file| file.set_len(1 << 40))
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
        root.path().join("07".repeat(32)).join("slot-3.fn64state")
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
