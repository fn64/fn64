//! The private desktop lab. See tools/stage-d/README.md, "Recording play".
use super::{EmuCommand, Shell};
use crate::cli::Knobs;
use fn64_boot_harness::field_replay::{fnv1a_64, HeadlessPolicy, TimingStamp};
use serde::Serialize;
use sha2::{Digest, Sha256};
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

type Pad = (u16, i8, i8);

pub(super) fn controller_pak(rom: &[u8]) -> bool {
    use crate::cartridge_accessories::{for_rom, StartingAccessory};
    StartingAccessory::for_cartridge(for_rom(rom)) == StartingAccessory::ControllerPak
}

pub(crate) fn isolated(knobs: Knobs) -> Result<Knobs, &'static str> {
    let mut lab = Knobs {
        rom: knobs.rom.clone(),
        profile_dir: knobs.profile_dir.clone(),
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
    lab.no_native = true;
    lab.native.automatic = false;
    lab.render.backend = crate::cli::RenderBackendKind::Wgpu;
    Ok(lab)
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
    Video,
    Error,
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

struct Writer {
    ready: SyncSender<Snapshot>,
    free: Receiver<Snapshot>,
    worker: JoinHandle<io::Result<File>>,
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
                let mut frame = String::new();
                let mut buffer = Vec::new();
                let mut synced = Instant::now();
                for mut row in jobs {
                    if let Some(size) = row.size {
                        frame = format!("{:016x}", fnv1a_64(&row.picture) ^ size);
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
                Ok(file)
            })?;
        Ok(Self {
            ready,
            free,
            worker,
        })
    }

    fn finish(self) -> io::Result<File> {
        drop(self.ready);
        self.worker
            .join()
            .map_err(|_| io::Error::other("writer stopped"))?
    }
}

pub(super) struct Recording {
    _source: fn64_abi::ControllerReadOverride,
    input: Rc<RefCell<Input>>,
    writer: Writer,
    elapsed: Duration,
    fields: u64,
    vi_begin: u64,
    advances: u32,
    active: bool,
}

impl Recording {
    pub(super) fn start(
        path: &Path,
        rom: &str,
        file_digest: &str,
        chip: fn64_runtime::SaveType,
        pak: bool,
    ) -> io::Result<Self> {
        let revision = option_env!("FN64_BUILD_SHA")
            .ok_or_else(|| io::Error::other("missing build revision"))?;
        let save_type = format!("{chip:?}");
        let mut policy = HeadlessPolicy::dynamic(&save_type);
        policy.controller_pak = pak;
        policy.rumble_pak = !pak;
        let stamp = TimingStamp::current(file_digest, policy.digest())?;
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
                "schema":"fn64.play.v1", "engine_revision":revision, "engine":"dynamic",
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
            _source: source,
            input,
            writer: Writer::new(file)?,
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
        self.fields = next_field(self.fields, vi_end - self.vi_begin);
        self.vi_begin = vi_end;
        self.advances = 0;
        self.active = false;
        Ok(())
    }

    fn finish(self, end: End) -> io::Result<()> {
        let mut file = self.writer.finish()?;
        writeln!(
            file,
            "{}",
            serde_json::json!({"end":end, "fields":self.fields, "snapshot_ns":self.elapsed.as_nanos()})
        )?;
        file.sync_data()
    }
}

fn stop_reason(command: &EmuCommand) -> Option<End> {
    Some(match command {
        EmuCommand::SaveState { .. } => End::Save,
        EmuCommand::LoadState { .. } => End::Load,
        EmuCommand::UndoLoad { .. } | EmuCommand::RedoLoad { .. } => End::Rewind,
        EmuCommand::Video(_) => End::Video,
        EmuCommand::Presented(r) if r.overlay_open_before || r.overlay_open_after => End::Settings,
        EmuCommand::Shutdown {
            path: "dropped-rom" | "restart-native" | "user-restart-now",
            ..
        } => End::Restart,
        _ => return None,
    })
}

impl Shell {
    pub(super) fn end_play(&mut self, end: End) {
        if let Some(recording) = self.recording.take() {
            let result = recording.finish(end);
            if let Err(err) = result {
                eprintln!("Could not finish recording ({})", err.kind());
                self.save_state_board
                    .post("Recording cut short. Check free space.".into(), true);
            } else if end == End::Limit {
                self.save_state_board.post(
                    "Recording saved. Limit of 54,000 fields reached.".into(),
                    false,
                );
            } else if end != End::Complete {
                self.save_state_board.post(
                    "Recording cut short. Close the window and start again.".into(),
                    true,
                );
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
        if self.port_mask.load_mask() != 1 {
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
fn drive(synthetic: bool) {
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
    let mut knobs = isolated(knobs).unwrap();
    knobs.audio.enabled = false;
    let (mut shell, mut abi) = Shell::boot(
        &knobs,
        false,
        PadLatch::default(),
        ControllerPortMask::default(),
        RumbleLatch::default(),
    );
    let mut slots = crate::gamepad::PortSlots::default();
    slots.assign(0);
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
    prepare_clean_exit(&mut shell, "synthetic", &mut abi);
}

#[test]
#[ignore = "driven by Stage D synthetic::desktop_pump_matches_the_script_probe"]
fn synthetic_desktop() {
    drive(true);
}

#[test]
#[ignore = "private lab directory with rom.z64 and desktop-rows.json"]
fn desktop_trial() {
    drive(false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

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
        assert!(pinned.no_native && !pinned.native.automatic);
        assert_eq!(pinned.debug.record_controller_pak, Some(true));
        std::fs::write(profile.join("save"), b"unchanged").unwrap();
        assert!(isolated(knobs).is_err());
        assert_eq!(std::fs::read(profile.join("save")).unwrap(), b"unchanged");
    }

    #[test]
    fn stop_before_timeline_or_settings_commands() {
        use EmuCommand::*;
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
            (Video(Default::default()), End::Video),
            (
                Shutdown {
                    path: "dropped-rom",
                    exit_code: None,
                },
                End::Restart,
            ),
        ] {
            assert_eq!(stop_reason(&cmd), Some(end));
        }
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
