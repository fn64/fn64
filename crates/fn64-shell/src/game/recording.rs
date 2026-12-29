//! The private desktop lab. See tools/stage-d/README.md, "Recording play".
mod timing;

use super::{EmuCommand, Shell};
use crate::{cli::Knobs, save_states::Warning};
use fn64_boot_harness::field_replay::{fnv1a_64, HeadlessPolicy, ReplayClock, TimingStamp};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::{
    cell::RefCell,
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Write},
    path::Path,
    rc::Rc,
    sync::mpsc::{sync_channel, Receiver, SyncSender},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use winit::keyboard::KeyCode;

type Pad = (u16, i8, i8);

pub(super) fn controller_pak(rom: &[u8]) -> bool {
    use crate::cartridge_accessories::{for_rom, StartingAccessory};
    StartingAccessory::for_cartridge(for_rom(rom)) == StartingAccessory::ControllerPak
}

pub(crate) fn isolated(knobs: Knobs) -> Result<Knobs, &'static str> {
    let mut lab = Knobs {
        rom: knobs.rom.clone(),
        profile_dir: knobs.profile_dir.clone(),
        no_native: knobs.no_native,
        explicit_no_native: knobs.no_native && knobs.explicit_no_native,
        ..Default::default()
    };
    lab.debug.record_flight = knobs.debug.record_flight.clone();
    lab.debug.record_controller_pak = knobs.debug.record_controller_pak;
    if knobs.rom.is_none() || knobs.config_source_path.is_some() || knobs != lab {
        return Err(
            "--record-flight needs a standalone --rom, default settings and a fresh --profile-dir",
        );
    }
    let root = knobs
        .profile_dir
        .as_ref()
        .ok_or("--record-flight requires --profile-dir")?;
    let mut dir = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.create(root)
        .map_err(|_| "could not create a new, private --profile-dir")?;
    lab.native.automatic = false;
    lab.render.backend = crate::cli::RenderBackendKind::Wgpu;
    Ok(lab)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Engine {
    Dynamic,
    Aot,
}

impl Engine {
    pub(super) fn from_lane(lane: crate::netplay::ExecutionLane) -> Self {
        use crate::netplay::ExecutionLane;
        match lane {
            ExecutionLane::Dynamic => Self::Dynamic,
            ExecutionLane::NativeResident | ExecutionLane::NativeOverlays => Self::Aot,
            ExecutionLane::LinkedC | ExecutionLane::LinkedRust => {
                unreachable!("play-recording is only compiled for unlinked runtime-rom builds")
            }
        }
    }
}

const LIMIT: u64 = 54_000;

fn next_field(field: u64, edges: u64) -> u64 {
    field + edges.max(1).min(LIMIT - field)
}

#[derive(Debug, Eq, PartialEq, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum End {
    Complete,
    Limit,
    Save,
    Settings,
    Load,
    Rewind,
    Pak,
    SecondController,
    Restart,
    Error,
}

impl End {
    fn warning(self) -> Option<&'static str> {
        Some(match self {
            Self::Complete => return None,
            Self::Limit => "Recording saved. The 54,000-field limit was reached.",
            Self::Save => "Recording stopped. A state was saved.",
            Self::Settings => "Recording stopped. Settings were opened.",
            Self::Load => "Recording stopped. A state was loaded.",
            Self::Rewind => "Recording stopped. The timeline changed.",
            Self::Pak => "Recording stopped. The controller accessory changed.",
            Self::SecondController => {
                "Recording stopped. Disconnect the second controller and start again."
            }
            Self::Restart => "Recording stopped. The game restarted.",
            Self::Error => "Recording stopped. The game or writer failed.",
        })
    }
}

#[derive(Default)]
struct Input {
    held: Pad,
    reads: Vec<Pad>,
}

#[derive(Serialize)]
struct Pump<'a> {
    field: u64,
    vi_begin: u64,
    vi_end: u64,
    pad: Pad,
    reads: &'a [Pad],
    frame: &'a str,
    state: State,
}

#[derive(Serialize)]
struct State {
    sim_time: u64,
    rdram_sha256: String,
}

// Bound both guest copies and the number of completed pumps a crash can lose.
// Emulation waits if storage cannot keep up. It must never skip a snapshot.
const BUFFERS: usize = 3;

#[derive(Default)]
struct Snapshot {
    field: u64,
    vi_begin: u64,
    vi_end: u64,
    input: Input,
    sim_time: u64,
    memory: Vec<u8>,
    size: Option<u64>,
    picture: Vec<u8>,
}

struct Written {
    file: File,
    hashes: Vec<Option<u64>>,
}

struct Writer {
    ready: SyncSender<Snapshot>,
    free: Receiver<Snapshot>,
    worker: JoinHandle<io::Result<Written>>,
}

impl Writer {
    fn new(mut file: File) -> io::Result<Self> {
        let (ready, jobs) = sync_channel::<Snapshot>(BUFFERS);
        let (recycle, free) = sync_channel(BUFFERS);
        for _ in 0..BUFFERS {
            recycle.send(Snapshot::default()).unwrap();
        }
        let worker = std::thread::Builder::new()
            .name("play-log".into())
            .spawn(move || {
                let mut hashes = Vec::with_capacity(LIMIT as usize);
                let mut frame = String::new();
                let mut buffer = Vec::new();
                let mut synced = Instant::now();
                for mut row in jobs {
                    let hash = row.size.map(|size| fnv1a_64(&row.picture) ^ size);
                    hashes.push(hash);
                    if let Some(hash) = hash {
                        frame = format!("{hash:016x}");
                    }
                    buffer.clear();
                    serde_json::to_writer(
                        &mut buffer,
                        &Pump {
                            field: row.field,
                            vi_begin: row.vi_begin,
                            vi_end: row.vi_end,
                            pad: row.input.held,
                            reads: &row.input.reads,
                            frame: &frame,
                            state: State {
                                sim_time: row.sim_time,
                                rdram_sha256: format!("{:x}", Sha256::digest(&row.memory)),
                            },
                        },
                    )?;
                    buffer.push(b'\n');
                    file.write_all(&buffer)?;
                    if synced.elapsed().as_secs() >= 1 {
                        file.sync_data()?;
                        synced = Instant::now();
                    }
                    row.input.reads.clear();
                    let _ = recycle.send(row);
                }
                Ok(Written { file, hashes })
            })?;
        Ok(Self {
            ready,
            free,
            worker,
        })
    }

    fn finish(self) -> io::Result<Written> {
        drop(self.ready);
        self.worker
            .join()
            .map_err(|_| io::Error::other("writer stopped"))?
    }
}

pub(super) fn blocked_key(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::F1 | KeyCode::F3 | KeyCode::F4 | KeyCode::F5 | KeyCode::F6 | KeyCode::F9
    )
}

pub(super) fn single_player(mask: u8) -> bool {
    mask == 1
}

pub(super) struct Recording {
    // The window holds a Weak until teardown. Shortcuts return when capture ends.
    pub(super) live: Arc<()>,
    _source: fn64_abi::ControllerReadOverride,
    input: Rc<RefCell<Input>>,
    writer: Writer,
    timing: timing::Timing,
    pictures: Pictures,
    rows: usize,
    elapsed: Duration,
    fields: u64,
    vi_begin: u64,
    advances: u32,
    active: bool,
}

// The renderer carries the retrace tick in noise_seed across asynchronous
// completion. Remember the producing pump for as long as playback can select it.
#[derive(Default)]
struct Pictures {
    recent: [Option<(u64, Instant)>; crate::geometry_playback::MAX_LAG_FIELDS + 1],
    staged: Option<Instant>,
}

impl Pictures {
    fn stage(
        &mut self,
        current: Option<&fn64_render::PresentedPostViField>,
        completed_at: Option<Instant>,
        stage: &super::Stage,
    ) -> Option<Instant> {
        use super::Stage;
        if let Some(field) = current {
            self.recent.rotate_right(1);
            self.recent[0] = completed_at.map(|at| (field.presentation().noise_seed, at));
        }
        self.staged = match stage {
            Stage::Keep => self.staged,
            Stage::Native { .. } => self.recent[0].map(|(_, at)| at),
            Stage::PostVi(picture) => self
                .recent
                .iter()
                .flatten()
                .find(|(tick, _)| *tick == picture.field.presentation().noise_seed)
                .map(|(_, at)| *at),
        };
        self.staged
    }
}

impl Recording {
    #[cfg(test)]
    pub(super) fn fields(&self) -> u64 {
        self.fields
    }

    pub(super) fn picture_at(
        &mut self,
        current: Option<&fn64_render::PresentedPostViField>,
        completed_at: Option<Instant>,
        stage: &super::Stage,
    ) -> Option<Instant> {
        self.pictures.stage(current, completed_at, stage)
    }

    pub(super) fn start(
        path: &Path,
        rom: &str,
        file_digest: &str,
        chip: Option<fn64_runtime::SaveType>,
        pak: bool,
        engine: Engine,
    ) -> io::Result<Self> {
        let revision = option_env!("FN64_BUILD_SHA")
            .ok_or_else(|| io::Error::other("missing build revision"))?;
        let save_type = match chip {
            Some(chip) => format!("{chip:?}"),
            None => "None".to_owned(),
        };
        let mut policy = HeadlessPolicy::dynamic(&save_type);
        policy.controller_pak = pak;
        policy.rumble_pak = !pak;
        let clock = ReplayClock::Rust(fn64_runtime::TimingRevision::PLAY);
        let stamp = TimingStamp::current(file_digest, policy.digest(), clock)?;
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        writeln!(
            file,
            "{}",
            serde_json::json!({
                "schema":"fn64.play.v1", "engine_revision":revision, "engine":engine,
                "rom_sha256":rom, "timing_stamp": stamp, "field_clock":"stage-d",
                "vi_edge_blanking":false, "until_footer":"cut_short",
                "power_on":{"save_type":save_type,"save":"blank","accessory":if pak {"blank"} else {"rumble"}}
            })
        )?;
        file.sync_data()?;
        let input = Rc::new(RefCell::new(Input::default()));
        let pad = input.clone();
        let source =
            fn64_abi::ControllerReadOverride::install([true, false, false, false], move |port| {
                assert_eq!(port.index(), 0, "only controller 1 is connected");
                let mut input = pad.borrow_mut();
                let held = input.held;
                input.reads.push(held);
                fn64_runtime::ContInput {
                    button: held.0,
                    stick_x: held.1,
                    stick_y: held.2,
                }
            });
        Ok(Self {
            live: Arc::new(()),
            _source: source,
            input,
            writer: Writer::new(file)?,
            timing: timing::Timing::new(),
            pictures: Pictures::default(),
            rows: 0,
            elapsed: Duration::ZERO,
            fields: 0,
            vi_begin: 0,
            advances: 0,
            active: false,
        })
    }

    fn complete(&mut self, vi_end: u64) -> io::Result<()> {
        let start = Instant::now();
        let stopped = || io::Error::other("recording writer stopped");
        let mut row = self.writer.free.recv().map_err(|_| stopped())?;
        row.field = self.fields;
        row.vi_begin = self.vi_begin;
        row.vi_end = vi_end;
        row.sim_time = fn64_abi::sim_time();
        std::mem::swap(&mut row.input, &mut *self.input.borrow_mut());
        row.size = None;
        fn64_abi::inspect_pending_vi_fields(|delivery, _| {
            if let Some(fn64_abi::PresentedPostViFieldDelivery::Ready { field, .. }) = delivery {
                row.size = Some(u64::from(field.width()) << 32 | u64::from(field.height()));
                row.picture.clear();
                row.picture.extend_from_slice(field.rgba8());
            }
        });
        fn64_abi::with_registered_physical_rdram_read(|r| {
            r.copy_storage_range(0, r.len(), &mut row.memory)
        })
        .expect("the running guest owns RDRAM");
        self.writer.ready.send(row).map_err(|_| stopped())?;
        self.elapsed += start.elapsed();
        self.rows += 1;
        self.fields = next_field(self.fields, vi_end - self.vi_begin);
        self.vi_begin = vi_end;
        self.advances = 0;
        self.active = false;
        Ok(())
    }

    fn finish(self, end: End) -> io::Result<()> {
        let audio = fn64_abi::audio_stream_health();
        let Written { mut file, hashes } = self.writer.finish()?;
        let timing = self.timing.report(&hashes);
        writeln!(
            file,
            "{}",
            serde_json::json!({
                "end":end, "fields":self.fields, "snapshot_ns":self.elapsed.as_nanos(),
                "timing":timing, "inserted_ns":audio.map(|h| h.inserted_ns),
                "removed_ns":audio.map(|h| h.removed_ns),
            })
        )?;
        file.sync_data()
    }
}

fn stop_reason(command: &EmuCommand) -> Option<End> {
    Some(match command {
        EmuCommand::SaveState { .. } | EmuCommand::SaveAuto { .. } => End::Save,
        EmuCommand::LoadState { .. } | EmuCommand::LoadAuto { .. } => End::Load,
        EmuCommand::UndoLoad { .. } | EmuCommand::RedoLoad { .. } => End::Rewind,
        // The drawer changes presentation after the recorded native post-VI image.
        EmuCommand::Video(_) => return None,
        EmuCommand::Presented(r) if r.overlay_open_before || r.overlay_open_after => End::Settings,
        // No recorded game holds a player back: its save is in memory by choice.
        EmuCommand::Leave { path, .. } | EmuCommand::Shutdown { path, .. }
            if matches!(*path, "dropped-rom" | "restart-engine" | "user-restart-now") =>
        {
            End::Restart
        }
        _ => return None,
    })
}

impl Shell {
    pub(super) fn play_completed(&mut self) {
        if let (Some(r), Some(at)) = (&mut self.recording, self.perf.completed_at()) {
            r.timing.complete(at, fn64_abi::sim_time(), r.rows - 1);
        }
    }

    pub(super) fn play_submitted(&mut self, picture_at: Option<Instant>) {
        if let (Some(r), Some(at)) = (&mut self.recording, picture_at) {
            r.timing.submitted(at);
        }
    }

    pub(super) fn end_play(&mut self, end: End) {
        if let Some(recording) = self.recording.take() {
            let result = recording.finish(end);
            if let Err(err) = result {
                eprintln!("Could not finish recording ({})", err.kind());
                self.save_state_board.warn(
                    Warning::RecordingStopped,
                    "Recording cut short. Check free space.",
                );
            } else if let Some(text) = end.warning() {
                self.save_state_board.warn(Warning::RecordingStopped, text);
            }
        }
    }

    pub(super) fn play_command(&mut self, command: &EmuCommand) {
        if let Some(reason) = stop_reason(command) {
            self.end_play(reason);
        }
    }

    pub(super) fn begin_play_pump(&mut self) {
        if self.recording.is_none() {
            return;
        }
        if !single_player(self.port_mask.load_mask()) {
            self.end_play(End::SecondController);
        } else if fn64_abi::AccessorySwap::unfinished(fn64_runtime::ControllerPort::PORT_1)
            .is_some()
        {
            self.end_play(End::Pak);
        } else if let Some(r) = &mut self.recording {
            if !r.active {
                r.input.borrow_mut().held = self.pad_latch.load();
                r.active = true;
            }
        }
    }

    pub(super) fn observe_play(&mut self, device_advance: bool) {
        let Some(r) = &mut self.recording else { return };
        let vi = fn64_abi::device_trace_summary().vi_interrupts;
        r.advances += u32::from(device_advance);
        // Stage D ends a pump even without VI after this many device advances.
        if device_advance && vi != r.vi_begin {
            return;
        }
        if vi == r.vi_begin && r.advances < 4096 {
            return;
        }
        if let Err(err) = r.complete(vi) {
            self.end_play(End::Error);
            eprintln!(
                "Recording not usable. Could not write a field ({})",
                err.kind()
            );
        } else if r.fields == LIMIT {
            self.end_play(End::Limit);
        } else if device_advance {
            self.begin_play_pump();
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static SYNTHETIC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn drive(synthetic: bool, end: End) {
    use super::*;
    SYNTHETIC.set(synthetic);
    let dir = std::env::current_dir().unwrap();
    let pads: Vec<Pad> =
        serde_json::from_slice(&std::fs::read("desktop-rows.json").unwrap()).unwrap();
    let mut knobs = Knobs {
        rom: Some(dir.join("rom.z64")),
        profile_dir: Some(dir.join("private")),
        ..Default::default()
    };
    knobs.debug.record_flight = Some(dir.join("play.jsonl"));
    knobs.debug.record_controller_pak = synthetic.then_some(true);
    let mut knobs = isolated(knobs).unwrap();
    // Plant files after isolation to catch a boot path that opens profile saves.
    let saves = synthetic.then(|| {
        let digest = format!("{:x}", Sha256::digest(std::fs::read("rom.z64").unwrap()));
        let profile = knobs.profile_paths();
        profile.create_saves_dir().unwrap();
        let paths =
            ["sav", "p1.mpk"].map(|ext| profile.saves_dir().join(format!("{digest}.{ext}")));
        for path in &paths {
            std::fs::write(path, [0x5a; 32 << 10]).unwrap();
        }
        paths
    });
    knobs.audio.enabled = false;
    let (mut shell, mut abi) = Shell::boot(
        &knobs,
        false,
        PadLatch::default(),
        ControllerPortMask::default(),
        RumbleLatch::default(),
    );
    if synthetic {
        let (cart, pak) = fn64_abi::save_state::live_saves();
        assert_eq!(
            cart,
            shell
                .save_chip
                .save_type()
                .map(|ty| vec![0xff; ty.byte_len()])
        );
        assert_eq!(pak.unwrap(), fn64_runtime::ControllerPak::new().raw_image());
    }
    use crate::video_config::{FrameRateTarget, RenderResolution};
    assert_eq!(shell.video.game_resolution(), RenderResolution::Quadruple);
    let mut slots = crate::gamepad::PortSlots::default();
    slots.assign(0);
    let mut video_commands = 0;
    while let Some(r) = &shell.recording {
        let Some(&state) = pads.get(r.fields as usize) else {
            break;
        };
        // Simulate removal and reattachment across two real controller reads.
        if synthetic && r.fields == 3 {
            slots.remove(0);
        } else if synthetic && r.fields == 10 {
            slots.assign(0);
        }
        if synthetic && end == End::Complete && matches!(r.fields, 4 | 7 | 11 | 14 | 17 | 20) {
            use fn64_ui::couch::ViewFilter;
            let mut video = shell.video.clone();
            let id = video.resolution_key().unwrap().to_owned();
            match r.fields {
                4 => video.set_game_resolution(&id, RenderResolution::Double),
                7 => video.set_game_resolution(&id, RenderResolution::Quadruple),
                11 => video.zoom_fill = !video.zoom_fill,
                14 => crate::couch_dock::apply_filter(&mut video, ViewFilter::N64Blur),
                17 => crate::couch_dock::apply_filter(&mut video, ViewFilter::CrtScanlines),
                20 => video.set_frame_rate(FrameRateTarget::Hz30),
                _ => unreachable!(),
            }
            shell.play_command(&EmuCommand::Video(Box::new(video.clone())));
            assert!(shell.recording.is_some());
            shell.update_video(video);
            video_commands += 1;
        }
        shell.port_mask.store_mask(slots.occupied_mask());
        shell
            .pad_latch
            .store(slots.effective_p1().map_or((0, 0, 0), |_| state));
        if fn64_abi::vi_field_interval().is_none() {
            shell.boot_step().unwrap();
        } else {
            shell.pump_one_frame();
            let _ = shell.prepare_frame();
        }
    }
    if synthetic && end == End::Complete {
        assert_eq!(video_commands, 6);
    }
    if end == End::Error {
        shell.exit_code = Some(1);
    } else if end == End::SecondController {
        shell.port_mask.store_mask(3);
        shell.begin_play_pump();
        assert!(shell.recording.is_none());
        assert!(shell
            .save_state_board
            .has_warning(Warning::RecordingStopped));
    }
    prepare_clean_exit(&mut shell, "synthetic", &mut abi);
    if let Some(paths) = saves {
        for path in paths {
            assert_eq!(std::fs::read(path).unwrap(), vec![0x5a; 32 << 10]);
        }
    }
}

#[test]
#[ignore = "driven by Stage D synthetic::desktop_pump_matches_the_script_probe"]
fn synthetic_desktop() {
    drive(true, End::Complete);
}

#[test]
#[ignore = "driven by Stage D synthetic::desktop_pump_matches_the_script_probe"]
fn synthetic_second_pad() {
    drive(true, End::SecondController);
}

#[test]
#[ignore = "driven by Stage D synthetic::desktop_pump_matches_the_script_probe"]
fn synthetic_failed_exit() {
    drive(true, End::Error);
}

#[test]
#[ignore = "private lab directory with rom.z64 and desktop-rows.json"]
fn desktop_trial() {
    drive(false, End::Complete);
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn picture_time_tracks_the_field_selected_after_a_late_geometry_result() {
        use super::super::Stage;
        use fn64_render::{
            PresentationGeometry, PresentedPostViField, ViPresentation, ViScanoutRegisters,
            ViScanoutState,
        };
        let field = |tick| {
            let mut words = [0; ViScanoutRegisters::WORD_COUNT];
            words[0] = 2;
            words[2] = 1;
            words[9] = 1;
            words[10] = 2;
            let vi = ViPresentation {
                noise_seed: tick,
                scanout: ViScanoutState::Registers(ViScanoutRegisters::from_words(words)),
                ..Default::default()
            };
            PresentedPostViField::rgba8888(vi, 1, 1, vec![tick as u8; 4]).unwrap()
        };
        let mut pics = Pictures::default();
        let at = Instant::now();
        let later = at + Duration::from_millis(17);
        let last = at + Duration::from_millis(34);
        let mut a = field(1);
        let b = field(2);
        let c = field(3);
        let mut history = crate::present::field::FieldHistory::default();
        let mut stage = |field| Stage::PostVi(history.prepare(field, 1, Default::default(), 1));
        let buffered = stage(a.share_native_field());
        assert_eq!(pics.stage(Some(&a), Some(at), &buffered), Some(at));
        assert_eq!(pics.stage(None, Some(later), &Stage::Keep), Some(at));
        a.set_presentation_geometry(Ok(
            PresentationGeometry::rgba8888(0, 4, 4, 4, vec![1; 64]).unwrap()
        ));
        let geometry = stage(a);
        assert_eq!(pics.stage(Some(&b), Some(later), &geometry), Some(at));
        let fallback = stage(b);
        assert_eq!(pics.stage(Some(&c), Some(last), &fallback), Some(later));
        assert_eq!(pics.stage(None, Some(last), &Stage::Keep), Some(later));
        assert_eq!(pics.stage(Some(&field(4)), Some(last), &geometry), None);
    }

    #[test]
    fn keep_recordings_and_mark_failed_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("play.jsonl");
        let digest = "a".repeat(64);
        let start = || {
            Recording::start(
                &path,
                &digest,
                &digest,
                Some(fn64_runtime::SaveType::SramBanked),
                false,
                Engine::Dynamic,
            )
        };
        start().unwrap().finish(End::Error).unwrap();
        let original = std::fs::read_to_string(&path).unwrap();
        let footer: serde_json::Value =
            serde_json::from_str(original.lines().last().unwrap()).unwrap();
        assert_eq!(footer["end"], "error");
        assert_eq!(start().err().unwrap().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn only_player_one_and_safe_shortcuts() {
        assert!(single_player(1));
        for mask in [3, 5, 9, 15] {
            assert!(!single_player(mask));
        }
        use KeyCode::*;
        assert!([F1, F3, F4, F5, F6, F9].into_iter().all(blocked_key));
        assert!(![Escape, KeyQ, F2, Enter].into_iter().any(blocked_key));
    }

    #[test]
    fn reject_existing_profile_and_changed_settings_before_boot() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("new");
        let args = crate::cli::Cli::parse_from([
            "fn64",
            "--rom",
            "test.z64",
            "--profile-dir",
            profile.to_str().unwrap(),
            "--record-flight",
            "play.jsonl",
            "--record-controller-pak",
            "true",
        ]);
        let knobs = Knobs::resolve(args, None, |_| None);
        let mut changed = knobs.clone();
        changed.audio.enabled = false;
        assert!(isolated(changed).is_err());
        assert!(!profile.exists());
        let pinned = isolated(knobs.clone()).unwrap();
        assert!(!pinned.no_native && !pinned.native.automatic);
        assert_eq!(pinned.debug.record_controller_pak, Some(true));
        std::fs::write(profile.join("save"), b"unchanged").unwrap();
        assert!(isolated(knobs).is_err());
        assert_eq!(std::fs::read(profile.join("save")).unwrap(), b"unchanged");

        let dynamic_profile = dir.path().join("dynamic-only");
        let dynamic_args = crate::cli::Cli::parse_from([
            "fn64",
            "--rom",
            "test.z64",
            "--profile-dir",
            dynamic_profile.to_str().unwrap(),
            "--record-flight",
            "play.jsonl",
            "--no-native",
        ]);
        let dynamic_knobs = Knobs::resolve(dynamic_args, None, |_| None);
        let pinned_dynamic = isolated(dynamic_knobs).unwrap();
        assert!(pinned_dynamic.no_native && !pinned_dynamic.native.automatic);
    }

    #[test]
    fn header_records_true_engine_mode_with_identical_timing_stamp() {
        use crate::netplay::ExecutionLane;
        assert_eq!(Engine::from_lane(ExecutionLane::Dynamic), Engine::Dynamic);
        assert_eq!(Engine::from_lane(ExecutionLane::NativeResident), Engine::Aot);
        assert_eq!(Engine::from_lane(ExecutionLane::NativeOverlays), Engine::Aot);

        let dir = tempfile::tempdir().unwrap();
        let digest = "a".repeat(64);
        let mut headers = Vec::new();
        for (name, engine, expected) in [
            ("dynamic.jsonl", Engine::Dynamic, "dynamic"),
            ("aot.jsonl", Engine::Aot, "aot"),
        ] {
            let path = dir.path().join(name);
            Recording::start(
                &path,
                &digest,
                &digest,
                Some(fn64_runtime::SaveType::SramBanked),
                true,
                engine,
            )
            .unwrap()
            .finish(End::Complete)
            .unwrap();
            let raw = std::fs::read_to_string(&path).unwrap();
            let header: serde_json::Value =
                serde_json::from_str(raw.lines().next().unwrap()).unwrap();
            assert_eq!(header["engine"], expected);
            headers.push(header);
        }
        assert_eq!(headers[0]["timing_stamp"], headers[1]["timing_stamp"]);
        assert_eq!(headers[0]["power_on"], headers[1]["power_on"]);
    }

    #[test]
    fn header_supports_save_free_and_all_cartridge_save_types() {
        let dir = tempfile::tempdir().unwrap();
        let digest = "a".repeat(64);
        let cases = [
            ("none", None, "None"),
            ("eeprom4k", Some(fn64_runtime::SaveType::Eeprom4k), "Eeprom4k"),
            ("eeprom16k", Some(fn64_runtime::SaveType::Eeprom16k), "Eeprom16k"),
            ("sram", Some(fn64_runtime::SaveType::SramBanked), "SramBanked"),
            ("flash", Some(fn64_runtime::SaveType::FlashRam), "FlashRam"),
        ];
        for (label, chip, expected_name) in cases {
            let mut by_engine = Vec::new();
            for (suffix, engine) in [("dyn", Engine::Dynamic), ("aot", Engine::Aot)] {
                let path = dir.path().join(format!("{label}-{suffix}.jsonl"));
                Recording::start(&path, &digest, &digest, chip, false, engine)
                    .unwrap()
                    .finish(End::Complete)
                    .unwrap();
                let raw = std::fs::read_to_string(&path).unwrap();
                let header: serde_json::Value =
                    serde_json::from_str(raw.lines().next().unwrap()).unwrap();
                assert_eq!(header["power_on"]["save_type"], expected_name);
                assert_eq!(header["power_on"]["save"], "blank");
                assert_eq!(header["power_on"]["accessory"], "rumble");
                let mut policy = HeadlessPolicy::dynamic(expected_name);
                policy.rumble_pak = true;
                let expected_stamp = TimingStamp::current(
                    &digest,
                    policy.digest(),
                    ReplayClock::Rust(fn64_runtime::TimingRevision::PLAY),
                )
                .unwrap();
                assert_eq!(
                    header["timing_stamp"],
                    serde_json::to_value(&expected_stamp).unwrap(),
                    "{label}/{suffix}"
                );
                by_engine.push(header);
            }
            assert_eq!(by_engine[0]["timing_stamp"], by_engine[1]["timing_stamp"]);
            assert_eq!(by_engine[0]["power_on"], by_engine[1]["power_on"]);
        }
    }

    #[test]
    fn stop_before_timeline_or_settings_commands() {
        use EmuCommand::*;
        assert_eq!(stop_reason(&Video(Default::default())), None);
        assert_eq!(End::Complete.warning(), None);
        assert!(End::Limit.warning().unwrap().contains("limit"));
        let slot = Default::default();
        for (cmd, end) in [
            (
                SaveState {
                    slot,
                    thumbnail: None,
                },
                End::Save,
            ),
            (
                LoadState {
                    slot,
                    thumbnail: None,
                },
                End::Load,
            ),
            (UndoLoad { thumbnail: None }, End::Rewind),
            (RedoLoad { thumbnail: None }, End::Rewind),
            (
                Shutdown {
                    path: "dropped-rom",
                    exit_code: None,
                },
                End::Restart,
            ),
        ] {
            assert_eq!(stop_reason(&cmd), Some(end));
            assert!(end.warning().unwrap().starts_with("Recording stopped."));
        }
        let leave = |path| Leave {
            path,
            read: Default::default(),
        };
        for path in ["dropped-rom", "restart-engine", "user-restart-now"] {
            assert_eq!(stop_reason(&leave(path)), Some(End::Restart));
        }
        assert_eq!(stop_reason(&leave("window-close")), None);
        assert_eq!(
            stop_reason(&Shutdown {
                path: "close",
                exit_code: None
            }),
            None
        );
    }

    #[test]
    fn limit_is_an_exact_field_even_across_a_burst() {
        assert_eq!(next_field(0, 0), 1);
        assert_eq!(next_field(1, 3), 4);
        assert_eq!(next_field(53_999, 0), LIMIT);
        assert_eq!(next_field(53_999, 4), LIMIT);
    }

    #[test]
    fn failed_writer_cannot_sign_a_complete_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("play");
        std::fs::write(&path, b"prefix\n").unwrap();
        let writer = Writer::new(File::open(&path).unwrap()).unwrap();
        writer.ready.send(writer.free.recv().unwrap()).unwrap();
        assert!(writer.finish().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"prefix\n");
    }
}
