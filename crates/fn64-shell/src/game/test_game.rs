//! Made-up cartridges that the real [`super::Shell`] boots in a test.
//!
//! One process may publish one ROM image, so each game runs in a child of the
//! test binary: a test calls [`Game::play`], which starts [`child`] again with
//! the scene to run there.

use super::{
    trial, BootedShell, ControllerPortMask, EmuCommand, EmuSession, Endpoint, ExitReport,
    FramePayload, PadLatch, ReadyInfo, RumbleLatch, Shell, WindowApp,
};
use crate::aot_trial::Progress;
use crate::cli::{Knobs, RenderBackendKind};
use crate::controller_pak::tests::unsaved_pak;
use crate::emulation_session::{run_paced, Flow, PacedEmulator, Schedule, SessionEvent};
use crate::leave::{Read, READING_TIME};
use crate::native_program::{self, NativeCode};
use crate::native_start::{self, EarlyPlay};
use crate::save_states::{SaveStateBoard, Warning};
use fn64_cpu_runtime::{BankId, BlockExit, BlockRun, CodeBank, GuestPc, ProgramArtifactIdentity};
use fn64_runtime::{InMemorySaveStorage, SaveStorage, SaveType};
use fn64_session::{DiscoverOptions, GeneratedProgram, PreparedRom, SessionError};
use sha2::Digest as _;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ENTRY: u32 = 0x8000_0400;
const ROM_START: u32 = 0x1000;
const BANK_LEN: u32 = 0x1000;
const FRAMEBUFFER: u32 = 0xa020_0000;
const PIXELS: u32 = 320 * 240;

/// [`PreparedRom::discover`] for a cartridge without boot code.
pub(super) fn discover(rom: &[u8], options: DiscoverOptions) -> Result<PreparedRom, SessionError> {
    Ok(PreparedRom::from_boot_bank_for_test(
        rom.to_vec(),
        ROM_START,
        ROM_START + BANK_LEN,
        ENTRY,
        options,
    ))
}

/// A game that paints the screen once and then waits.
#[derive(Clone, Copy, Debug)]
struct Game {
    /// RGBA 5551.
    colour: u16,
    /// One pixel in the middle of the screen.
    spot: Option<u16>,
    /// The save chip it has, by its name in `fn64.toml`, and stores two pixels in.
    saves: Option<&'static str>,
}

const RED: u16 = 0xf801;
const GAME: Game = Game {
    colour: RED,
    spot: None,
    saves: None,
};

mod asm {
    pub const T0: u32 = 8;
    pub const T1: u32 = 9;
    pub const T2: u32 = 10;
    fn i(op: u32, rs: u32, rt: u32, imm: u32) -> u32 {
        op << 26 | rs << 21 | rt << 16 | (imm & 0xffff)
    }
    /// `rt = value`
    pub fn li(rt: u32, value: u32) -> [u32; 2] {
        [i(15, 0, rt, value >> 16), i(13, rt, rt, value)]
    }
    pub fn addiu(rt: u32, rs: u32, imm: i32) -> u32 {
        i(9, rs, rt, imm as u32)
    }
    pub fn sw(rt: u32, at: i32, rs: u32) -> u32 {
        i(43, rs, rt, at as u32)
    }
    pub fn bne(rs: u32, rt: u32, words: i32) -> u32 {
        i(5, rs, rt, words as u32)
    }
    pub const NOP: u32 = 0;
}

/// A native build of [`GAME`] with one compiled instruction, its first. The
/// dynamic engine does the rest.
fn native_build() -> GeneratedProgram {
    let rom = GAME.rom();
    let first = &rom[ROM_START as usize..][..4];
    let word = u32::from_be_bytes(first.try_into().unwrap());
    GeneratedProgram {
        timing_revision: fn64_runtime::TimingRevision::PLAY,
        rom_digest: sha2::Sha256::digest(&rom).into(),
        code: CodeBank::new(BankId::new(1), GuestPc::new(ENTRY), vec![word]).unwrap(),
        runner: |entry, _, ctx, _| {
            assert_eq!(entry.pc.get(), ENTRY);
            let high = FRAMEBUFFER & 0xffff_0000;
            ctx.set_r(asm::T0 as u8, i64::from(high as i32) as u64);
            let next = BlockExit::ResolveTransfer {
                source_bank: entry.bank,
                target_pc: GuestPc::new(ENTRY + 4),
            };
            BlockRun::new(next, 1)
        },
        artifact: ProgramArtifactIdentity::new([1; 32]),
    }
}

/// Makes this process a native build of the game with the digest `rom`.
fn install_native(rom: [u8; 32]) {
    native_program::install(rom, NativeCode::Resident, native_build);
}

static CUSTOM_NATIVE_DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();

fn native_build_for_custom_digest() -> GeneratedProgram {
    let mut program = native_build();
    program.rom_digest = *CUSTOM_NATIVE_DIGEST
        .get()
        .expect("custom native digest installed");
    program
}

/// Makes this process a native build of a synthetic [`Game`] variant keyed by
/// its post-patch effective normalized ROM digest.
fn install_native_for_digest(rom_digest: [u8; 32]) {
    CUSTOM_NATIVE_DIGEST.set(rom_digest).expect("one digest per process");
    native_program::install(
        rom_digest,
        NativeCode::Resident,
        native_build_for_custom_digest,
    );
}

impl Game {
    fn code(self) -> Vec<u32> {
        use asm::*;
        let mut code = Vec::new();
        let store = |code: &mut Vec<u32>, address: u32, value: u32| {
            code.extend(li(T0, address));
            code.extend(li(T1, value));
            code.push(sw(T1, 0, T0));
        };
        let two = u32::from(self.colour) << 16 | u32::from(self.colour);
        code.extend(li(T0, FRAMEBUFFER));
        code.extend(li(T1, two));
        code.extend(li(T2, FRAMEBUFFER + PIXELS * 2));
        code.extend([addiu(T0, T0, 4), bne(T0, T2, -2), sw(T1, -4, T0)]);
        if let Some(spot) = self.spot {
            let middle = FRAMEBUFFER + (120 * 320 + 160) * 2;
            store(&mut code, middle, u32::from(spot) << 16 | two & 0xffff);
        }
        // 320x240 16-bit NTSC scanout, interrupt on half-line 2.
        for (register, value) in [
            (0x04, FRAMEBUFFER & 0x1fff_ffff),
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
            (0x00, 0x3202),
        ] {
            store(&mut code, 0xa440_0000 + register, value);
        }
        match self.saves {
            None => {}
            Some("sram") => {
                store(&mut code, 0xa460_0000, FRAMEBUFFER & 0x1fff_ffff);
                store(&mut code, 0xa460_0004, 0x0800_0000);
                store(&mut code, 0xa460_0008, 15);
            }
            // Never looks whether the chip has finished.
            Some("flash") => {
                store(&mut code, 0xa801_0000, 0xb400_0000);
                store(&mut code, 0xa800_0000, two);
                store(&mut code, 0xa801_0000, 0xa500_0000);
            }
            Some(chip) => panic!("no code for {chip}"),
        }
        // Acknowledge the VI interrupt for ever.
        code.extend(li(T0, 0xa440_0010));
        code.extend([sw(0, 0, T0), bne(T0, 0, -2), NOP]);
        code
    }

    fn rom(self) -> Vec<u8> {
        let mut rom = vec![0u8; (ROM_START + BANK_LEN) as usize];
        rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        rom[8..12].copy_from_slice(&ENTRY.to_be_bytes());
        rom[0x3b..0x3f].copy_from_slice(b"NTSE");
        let code = self.code();
        assert!(code.len() * 4 <= BANK_LEN as usize);
        for (word, at) in code.iter().zip((ROM_START as usize..).step_by(4)) {
            rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
        rom
    }

    /// Plays `scene` of [`child`] in a process and a profile of its own.
    fn play(self, scene: &str) -> std::process::Output {
        self.play_in(&tempfile::tempdir().unwrap(), scene)
    }

    /// Where a player with the folder `dir` has the cartridge save.
    fn save_file(self, dir: &tempfile::TempDir) -> std::path::PathBuf {
        let sha = format!("{:x}", sha2::Sha256::digest(self.rom()));
        let saves = knobs(dir.path()).profile_paths().saves_dir().to_path_buf();
        crate::save_file::save_path_for_sha(&saves, &sha)
    }

    fn play_in(self, dir: &tempfile::TempDir, scene: &str) -> std::process::Output {
        let _forks = crate::hold_test_forks();
        self.command(dir, scene).output().unwrap()
    }

    fn command(self, dir: &tempfile::TempDir, scene: &str) -> Command {
        std::fs::write(dir.path().join("game.z64"), self.rom()).unwrap();
        let chip = self.saves.unwrap_or("sram");
        std::fs::write(dir.path().join("save-type"), chip).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "game::test_game::child",
                "--ignored",
                "--nocapture",
            ])
            .env(SCENE, scene)
            .env(FOLDER, dir.path());
        child
    }

    /// Another window that plays until it is killed, or told to restart. It has
    /// saved already.
    fn open_window(self, dir: &tempfile::TempDir) -> Window {
        let _forks = crate::hold_test_forks();
        let mut command = self.command(dir, "play until told");
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut process = command.spawn().unwrap();
        let mut said = BufReader::new(process.stdout.take().unwrap());
        let mut line = String::new();
        while line != "SAVED\n" {
            line.clear();
            assert_ne!(said.read_line(&mut line).unwrap(), 0, "the game ended");
        }
        Window { process, said }
    }
}

struct Window {
    process: Child,
    said: BufReader<ChildStdout>,
}

impl Window {
    fn is_open(&mut self) -> bool {
        self.process.try_wait().unwrap().is_none()
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

const SCENE: &str = "TEST_GAME_SCENE";
const FOLDER: &str = "TEST_GAME_FOLDER";

fn knobs(dir: &Path) -> Knobs {
    let mut knobs = Knobs {
        rom: Some(dir.join("game.z64")),
        profile_dir: Some(dir.join("profile")),
        ..Knobs::default()
    };
    knobs.audio.enabled = false;
    // No test needs a GPU.
    knobs.render.backend = RenderBackendKind::Reference;
    if let Ok(chip) = std::fs::read_to_string(dir.join("save-type")) {
        let sha = sha2::Sha256::digest(std::fs::read(dir.join("game.z64")).unwrap());
        let game = knobs.games.entry(format!("{sha:x}")).or_default();
        game.settings.insert("save-type".to_owned(), chip.into());
    }
    knobs
}

#[test]
#[ignore = "the process other tests start with a scene"]
fn child() {
    let Ok(scene) = std::env::var(SCENE) else {
        return;
    };
    let dir = std::path::PathBuf::from(std::env::var_os(FOLDER).unwrap());
    let mut knobs = knobs(&dir);
    match scene.as_str() {
        "trial" => trial::play(&knobs, 20),
        "native trial" => {
            install_native(native_build().rom_digest);
            trial::play(&knobs, 20);
        }
        "native early pass trial" => {
            let rom_bytes = std::fs::read(dir.join("game.z64")).unwrap();
            install_native_for_digest(sha2::Sha256::digest(&rom_bytes).into());
            trial::play(&knobs, crate::aot_trial::FIELDS);
        }
        "flat native trial no early pass" => {
            install_native(native_build().rom_digest);
            trial::play(&knobs, 80);
        }
        "trial of another game's build" => {
            install_native([0; 32]);
            trial::play(&knobs, 20);
        }
        "early play" => early_play(&knobs),
        "quick launch" => {
            knobs.players_game = true;
            knobs.home_action = crate::cli::HomeAction::QuickLaunch;
            knobs.profile_paths().create_saves_dir().unwrap();
            let session = EmuSession::spawn(Arc::new(|_| {}), move |endpoint| {
                let ports = endpoint.port_mask();
                let (mut shell, _abi) = Shell::boot(
                    &knobs,
                    false,
                    endpoint.pad(),
                    ports.clone(),
                    endpoint.rumble(),
                );
                assert!(shell.quick_launch.pending());
                ports.store_mask(3);
                shell.command(
                    &endpoint,
                    EmuCommand::Start {
                        worker_presentation: false,
                        gpu_backend: "reference",
                        gpu_adapter: None,
                    },
                );
                assert!(shell.sync_fast_forward(Instant::now()));
                assert!(shell.quick_launch.warping());
                shell.pump(&endpoint);
                assert!(
                    shell.quick_launch.warping(),
                    "the window's port mask must be in effect before boot"
                );
                shell.command(&endpoint, EmuCommand::UserInput);
                assert!(!shell.sync_fast_forward(Instant::now()));
                assert!(!shell.quick_launch.warping());
                ExitReport {
                    exit_code: None,
                    observed_plan_updated: false,
                    guest_crash: None,
                    perf_summary: Default::default(),
                }
            })
            .unwrap();
            if let Err(error) = session.join() {
                std::panic::resume_unwind(error);
            }
        }
        "restore geometry" => {
            use crate::geometry_playback::tests::prime_from;
            use crate::present::field::tests::sample;
            let (mut shell, _abi) = boot(&knobs);
            let next = prime_from(&mut shell.geometry_playback, 100);
            shell
                .field_history
                .prepare(sample(10, 35, 2, 1), 2, Default::default(), 10);
            // A restored timeline can start exactly one retrace after the old one.
            shell.follow_loaded_timeline();
            let first =
                shell
                    .field_history
                    .prepare(sample(20, 37, 2, 1), 2, Default::default(), 10);
            assert_eq!(first.height(), 4, "must not weave in an abandoned field");
            prime_from(&mut shell.geometry_playback, next);
            shell.follow_loaded_timeline();
            prime_from(&mut shell.geometry_playback, 10);
        }
        "save then leave" | "manual then leave" | "save then shutdown" | "save then disconnect" => {
            knobs.render.backend = RenderBackendKind::Wgpu;
            knobs.profile_paths().create_saves_dir().unwrap();
            let (queued, commands) = channel();
            let session = EmuSession::spawn(Arc::new(|_| {}), move |endpoint| {
                let (mut shell, mut abi) = boot(&knobs);
                shell.pump_one_frame();
                assert!(fn64_abi::run_one_step());
                assert!(matches!(
                    fn64_abi::save_state::clean_frame_blocker(),
                    Some(fn64_session::save_states::SaveBlocker::Busy(_))
                ));
                // Force both commands into the same drain. Only teardown can
                // drive another field, even if the sender disconnects late.
                shell.started = false;
                commands.recv().unwrap();
                run_paced(&mut *shell, &endpoint);
                let path = shell.exit_path;
                super::prepare_clean_exit(&mut shell, path, &mut abi);
                ExitReport {
                    exit_code: shell.exit_code,
                    observed_plan_updated: false,
                    guest_crash: shell.guest_crash.take(),
                    perf_summary: Default::default(),
                }
            })
            .unwrap();
            let save = if scene == "manual then leave" {
                EmuCommand::SaveState {
                    slot: fn64_ui::couch::StateSlot::One,
                    thumbnail: None,
                }
            } else {
                EmuCommand::SaveAuto { thumbnail: None }
            };
            assert!(session.send(save).is_ok());
            match scene.as_str() {
                "save then leave" | "manual then leave" => ask_to_leave(&session, Read::default()),
                "save then shutdown" => assert!(session
                    .send(EmuCommand::Shutdown {
                        path: "test-shutdown",
                        exit_code: None,
                    })
                    .is_ok()),
                _ => {}
            }
            queued.send(()).unwrap();
            let report = session.join().unwrap();
            assert!(report.guest_crash.is_none());
        }
        "pak" => leave_during_a_pak_write(knobs),
        "leave" => leave(knobs, Disk::Works),
        "leave, no disk" => leave(knobs, Disk::Fake(SaveType::FlashRam)),
        "leave, locked folder" => leave(knobs, Disk::Refuses),
        "play, locked folder" => play_with_a_locked_folder(knobs),
        #[cfg(unix)]
        "leave, full disk" => leave_a_full_disk(knobs),
        "play until told" => play_until_told(knobs),
        "leave, native" => {
            let game = dir.join("build");
            std::fs::create_dir_all(&game).unwrap();
            let marker = game.join(format!("starting-build-{}", std::process::id()));
            std::fs::write(marker, "").unwrap();
            assert!(native_start::begin(&game));
            leave(knobs, Disk::Works);
        }
        "leave, picked in the app" => {
            knobs.players_game = true;
            leave(knobs, Disk::Works);
        }
        "leave, fresh direct play" => {
            knobs.players_game = true;
            knobs.may_create_saves_dir = true;
            let (event, events) = channel();
            let event = std::sync::Mutex::new(event);
            let waker = move |said| {
                let _ = event.lock().unwrap().send(said);
            };
            let (played, has_played) = channel();
            let session = EmuSession::spawn(Arc::new(waker), move |mut endpoint| {
                let (mut shell, mut abi) = boot(&knobs);
                assert!(
                    shell.save_states.is_some(),
                    "fresh --profile-dir direct play must keep Save States active on first launch"
                );
                endpoint.announce_ready(shell.ready_info(&knobs));
                let mut waiting = Some((played, shell.save_state_board.clone()));
                let before = move |_| {
                    if fn64_abi::device_trace_summary().vi_interrupts >= 3 {
                        if let Some((played, board)) = waiting.take() {
                            played.send(board).unwrap();
                        }
                    }
                };
                let mut game = Observed {
                    shell,
                    pumps: 0,
                    before,
                    disk_fails: false,
                };
                run_paced(&mut game, &endpoint);
                super::prepare_clean_exit(&mut game.shell, "fresh-direct-play-exit", &mut abi);
                ExitReport {
                    exit_code: None,
                    observed_plan_updated: false,
                    guest_crash: None,
                    perf_summary: Default::default(),
                }
            })
            .unwrap();
            let board = has_played.recv().unwrap();
            ask_to_leave(&session, Read::all_of(&board));
            assert_eq!(answer(&events), SessionEvent::Exited);
            assert!(session.join().is_ok());
            println!("FRESH DIRECT PLAY OK");
        }
        "leave, no window" => leave_unseen(knobs),
        "clip on" | "clip off" => {
            use fn64_runtime::{
                bounded_input_loopback, ControllerPollOrdinal, ControllerPort, ControllerPortSet,
                NetplaySessionId,
            };
            let (mut shell, _abi) = boot(&knobs);
            let id = NetplaySessionId::from_bytes([42; 16]);
            let ports = ControllerPortSet::from_ports([ControllerPort::PORT_1]);
            let first = ControllerPollOrdinal::ZERO;
            let (_ingress, source) =
                bounded_input_loopback(id, ports, std::num::NonZeroUsize::MIN, first).unwrap();
            let _gate = fn64_abi::AuthoritativeControllerInput::install(
                Box::new(source),
                id,
                ports,
                first,
            )
            .unwrap();
            let replay =
                crate::instant_replay::Replay::start(scene == "clip on", &dir, None).unwrap();
            if let Some(replay) = &replay {
                replay.request_synthetic_clip();
            }
            for _ in 0..4 {
                shell.pump_one_frame();
                let _ = shell.prepare_frame();
                let digest = fn64_abi::simulation_state_digest().unwrap();
                println!(
                    "CLIP CHECK {} {} {:?}",
                    fn64_abi::sim_time(),
                    fn64_abi::device_trace_summary().vi_interrupts,
                    digest.as_bytes()
                );
            }
            if let Some(replay) = replay {
                if let Err(error) = replay.wait_for_notice() {
                    assert!(error.contains("ffmpeg not found"), "{error}");
                }
            }
        }
        "leave with replay" => {
            let (session, _events, _) = saved_game(knobs, Disk::Works);
            let ready = session.wait_ready().unwrap();
            let mut window = WindowApp::new(
                session,
                ready,
                false,
                None,
                #[cfg(feature = "play-recording")]
                None,
            );
            window.assert_replay_shutdown();
        }
        "leave, covered window" => leave_a_covered_window(knobs),
        #[cfg(feature = "play-recording")]
        "record flight aot" => record_flight_scene(&dir, false),
        #[cfg(feature = "play-recording")]
        "record flight dynamic" => record_flight_scene(&dir, true),
        "soft patch isolated" => run_soft_patch_isolated_scene(&dir),
        "soft patch native aot" => run_soft_patch_native_aot_scene(&dir, false),
        "soft patch native invalidated" => run_soft_patch_native_aot_scene(&dir, true),
        "mod profile memory rules gate" => run_mod_profile_memory_rules_gate_scene(&dir),
        "play script visible native" => run_play_script_scene(&dir, true, false, false, false),
        "play script visible dynamic" => run_play_script_scene(&dir, false, false, false, false),
        "play script dynamic occluded" => run_play_script_scene(&dir, false, true, false, false),
        "play script dynamic minimized" => run_play_script_scene(&dir, false, false, true, false),
        "play script dynamic unfocused" => run_play_script_scene(&dir, false, false, false, true),
        other => panic!("no scene {other}"),
    }
    // Guest threads outlive the shell; see `BootedShell`.
    std::process::exit(0);
}

fn boot(knobs: &Knobs) -> (BootedShell, super::AbiTeardown) {
    let (mut shell, abi) = Shell::boot(
        knobs,
        false,
        PadLatch::default(),
        ControllerPortMask::default(),
        RumbleLatch::default(),
    );
    shell.started = true;
    (shell, abi)
}

/// A shell that calls `before` with the number of each pump that is to follow.
struct Observed<F> {
    shell: BootedShell,
    pumps: u32,
    before: F,
    disk_fails: bool,
}

impl<F: FnMut(u32)> PacedEmulator<ReadyInfo, FramePayload, EmuCommand> for Observed<F> {
    fn schedule(&mut self) -> Schedule {
        self.shell.schedule()
    }

    fn pump(&mut self, endpoint: &Endpoint) -> Flow {
        self.pumps += 1;
        (self.before)(self.pumps);
        self.shell.pump(endpoint)
    }

    fn command(&mut self, endpoint: &Endpoint, command: EmuCommand) -> Flow {
        let state = fn64_abi::flash_evidence_snapshot();
        let flow = self.shell.command(endpoint, command);
        if flow == Flow::Continue && !self.disk_fails {
            // A match compares it with the other players'.
            assert_eq!(fn64_abi::flash_evidence_snapshot(), state);
        }
        flow
    }
}

/// A cartridge save on a disk that takes nothing.
struct NoDisk(InMemorySaveStorage, bool);

impl SaveStorage for NoDisk {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn read_into(&mut self, offset: usize, buf: &mut [u8]) {
        self.0.read_into(offset, buf);
    }

    fn write_from(&mut self, offset: usize, data: &[u8]) {
        self.1 = true;
        self.0.write_from(offset, data);
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.1 {
            return Err(std::io::Error::other("disk full"));
        }
        Ok(())
    }
}

/// What the window hears after it asked a running game to end.
fn answer(events: &Receiver<SessionEvent>) -> SessionEvent {
    loop {
        let event = events.recv_timeout(Duration::from_secs(20));
        match event.expect("an answer") {
            SessionEvent::Ready | SessionEvent::FrameReady => {}
            event => return event,
        }
    }
}

fn ask_to_leave(session: &EmuSession, read: Read) {
    let path = "restart-engine";
    assert!(session.send(EmuCommand::Leave { path, read }).is_ok());
}

/// The window asks for a restart while a field runs that writes to the pak,
/// and the disk refuses that write after the field.
fn leave_during_a_pak_write(knobs: Knobs) {
    let saves = knobs.profile_paths().saves_dir().to_path_buf();
    std::fs::create_dir_all(&saves).unwrap();
    let recovered = saves.with_file_name("recovered");
    let (event, events) = channel();
    let event = std::sync::Mutex::new(event);
    let waker = move |said| {
        let _ = event.lock().unwrap().send(said);
    };
    let (in_field, field_runs) = channel();
    let (asked, was_asked) = channel();
    let pumps = Arc::new(AtomicU32::new(0));
    let seen = pumps.clone();
    let session = EmuSession::spawn(Arc::new(waker), move |endpoint| {
        let (mut shell, _abi) = boot(&knobs);
        let sha = "b".repeat(64);
        let (file, pak) = crate::controller_pak::tests::open_released(&saves, &sha).unwrap();
        fn64_abi::attach_controller_pak(0, pak);
        let file = std::rc::Rc::new(file);
        shell.controller_pak_file = std::rc::Rc::downgrade(&file);
        let path = file.path().to_path_buf();
        let board = shell.save_state_board.clone();
        let mut game = Observed {
            shell,
            pumps: 0,
            disk_fails: false,
            before: move |pump| {
                seen.store(pump, Ordering::SeqCst);
                if pump == 3 {
                    in_field.send(board.clone()).unwrap();
                    was_asked.recv().unwrap();
                    // Another program's file: the next flush leaves it alone.
                    std::fs::write(&path, "in the way").unwrap();
                    fn64_abi::attach_controller_pak(0, unsaved_pak(7));
                }
            },
        };
        run_paced(&mut game, &endpoint);
        ExitReport {
            exit_code: None,
            observed_plan_updated: false,
            guest_crash: None,
            perf_summary: Default::default(),
        }
    })
    .unwrap();

    let board: SaveStateBoard = field_runs.recv().unwrap();
    ask_to_leave(&session, Read::default());
    asked.send(()).unwrap();
    assert_eq!(answer(&events), SessionEvent::Stays);
    let copies: Vec<_> = std::fs::read_dir(recovered)
        .unwrap()
        .map(|copy| std::fs::read(copy.unwrap().path()).unwrap()[0x4000])
        .collect();
    assert_eq!(copies, [7], "the player reads where this copy is");
    let before = pumps.load(Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(20);
    while pumps.load(Ordering::SeqCst) < before + 3 {
        assert!(Instant::now() < deadline, "the game does not go on");
        std::thread::yield_now();
    }

    ask_to_leave(&session, Read::all_of(&board));
    assert_eq!(answer(&events), SessionEvent::Exited, "asked again");
    assert!(session.join().is_ok());
    println!("STAYED, THEN LEFT");
}

/// What a finished FlashRAM page finds when the game is to end.
#[derive(Clone, Copy, PartialEq)]
enum Disk {
    Works,
    /// As the test has set the folder up.
    Refuses,
    /// No file can grow, nor be written, past [`FULL_AT`] any more.
    #[cfg(unix)]
    Fills,
    /// [`NoDisk`], for a chip of this type.
    Fake(SaveType),
}

/// In the middle of the page that the game has written.
#[cfg(unix)]
const FULL_AT: libc::rlim_t = 64;

#[cfg(unix)]
fn limit_files(to: libc::rlim_t) {
    unsafe {
        libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        let mut limit = std::mem::zeroed();
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit), 0);
        limit.rlim_cur = to.min(limit.rlim_max);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    }
}

/// Nobody asks to leave: the player reads it while they play.
fn play_with_a_locked_folder(knobs: Knobs) {
    let (session, _events, board) = saved_game(knobs, Disk::Refuses);
    let deadline = Instant::now() + Duration::from_secs(20);
    while !board.has_warning(Warning::CartridgeNotSaving) {
        assert!(Instant::now() < deadline, "no warning");
        assert!(!session.is_finished(), "the game ended");
        std::thread::yield_now();
    }
    println!("WARNED WHILE PLAYING");
}

/// The disk is full when the player leaves, and has room again when they ask a
/// second time without having read anything.
#[cfg(unix)]
fn leave_a_full_disk(knobs: Knobs) {
    let saves = knobs.profile_paths().saves_dir().to_path_buf();
    let stored = || -> Vec<Vec<u8>> {
        let files = std::fs::read_dir(&saves).unwrap();
        files
            .map(|file| file.unwrap().path())
            .filter(|path| path.is_file() && path.extension().is_none_or(|kind| kind != "lock"))
            .map(|path| std::fs::read(path).unwrap())
            .collect()
    };
    let before = stored();
    let (session, events, _) = saved_game(knobs.clone(), Disk::Fills);
    ask_to_leave(&session, Read::default());
    assert_eq!(answer(&events), SessionEvent::Stays, "the page is lost");
    assert_eq!(stored(), before, "the save from before is still good");
    limit_files(libc::RLIM_INFINITY);
    ask_to_leave(&session, Read::default());
    assert_eq!(answer(&events), SessionEvent::Exited);
    assert!(session.join().is_ok());
    println!("STAYED, THEN STORED");
}

/// The player asks through the window, which has shown the warning for long
/// enough, but not since it was covered.
fn leave_a_covered_window(knobs: Knobs) {
    let (session, events, _) = saved_game(knobs, Disk::Works);
    let ready = session.wait_ready().unwrap();
    let mut window = WindowApp::new(
        session,
        ready,
        false,
        None,
        #[cfg(feature = "play-recording")]
        None,
    );
    let look = || std::thread::sleep(READING_TIME + Duration::from_millis(50));
    let close = |window: &mut WindowApp| {
        window.close("window-close");
        answer(&events)
    };
    assert_eq!(close(&mut window), SessionEvent::Stays, "never warned");
    window.show_why_the_game_stays();
    window.note_occlusion(true);
    look();
    window.note_occlusion(false);
    assert_eq!(close(&mut window), SessionEvent::Stays, "it was covered");
    window.note_occlusion(true);
    window.show_why_the_game_stays();
    look();
    window.note_occlusion(false);
    assert_eq!(
        close(&mut window),
        SessionEvent::Stays,
        "drawn while covered"
    );
    window.show_why_the_game_stays();
    look();
    assert_eq!(close(&mut window), SessionEvent::Exited, "it was read");
    println!("LEFT ONCE READ");
}

/// The window asks a game that has played a few fields to end, and asks again
/// if it does not.
fn leave(knobs: Knobs, disk: Disk) {
    let (session, events, board) = saved_game(knobs, disk);
    let mut answers = 0;
    loop {
        ask_to_leave(&session, Read::all_of(&board));
        answers += 1;
        if answer(&events) == SessionEvent::Exited {
            break;
        }
    }
    assert!(session.join().is_ok());
    println!("LEFT AFTER {answers}");
}

/// Restarts as the drawer does when the test says so, and then leaves.
fn play_until_told(knobs: Knobs) {
    let (session, events, board) = saved_game(knobs, Disk::Works);
    println!("\nSAVED");
    std::io::stdin().read_exact(&mut [0]).unwrap();
    ask_to_leave(&session, Read::all_of(&board));
    assert_eq!(answer(&events), SessionEvent::Exited);
    assert!(session.join().is_ok());
    println!("RESTARTS");
    std::env::set_var(SCENE, "leave");
    panic!("{}", crate::relaunch::relaunch_process(None));
}

/// Nothing ever shows what the game answers.
fn leave_unseen(knobs: Knobs) {
    let (session, events, _) = saved_game(knobs, Disk::Works);
    for ask in 1..=3 {
        ask_to_leave(&session, Read::default());
        assert_eq!(answer(&events), SessionEvent::Stays, "ask {ask}");
    }
    println!("STAYED UNSEEN");
}

/// A game that has played a few fields, and what it says.
fn saved_game(knobs: Knobs, disk: Disk) -> (EmuSession, Receiver<SessionEvent>, SaveStateBoard) {
    let (event, events) = channel();
    let event = std::sync::Mutex::new(event);
    let waker = move |said| {
        let _ = event.lock().unwrap().send(said);
    };
    let (played, has_played) = channel();
    let session = EmuSession::spawn(Arc::new(waker), move |mut endpoint| {
        let (mut shell, _abi) = boot(&knobs);
        endpoint.announce_ready(shell.ready_info(&knobs));
        if let Disk::Fake(chip) = disk {
            let disk = NoDisk(InMemorySaveStorage::for_device(chip), false);
            crate::title::install_save_for_chip(shell.save_chip, Some(Box::new(disk)));
        }
        // It saves right after it has switched the picture on.
        let mut waiting = Some((played, shell.save_state_board.clone()));
        let before = move |_| {
            if fn64_abi::device_trace_summary().vi_interrupts >= 3 {
                if let Some((played, board)) = waiting.take() {
                    #[cfg(unix)]
                    if disk == Disk::Fills {
                        limit_files(FULL_AT);
                    }
                    played.send(board).unwrap();
                }
            }
        };
        let mut game = Observed {
            shell,
            pumps: 0,
            before,
            disk_fails: disk != Disk::Works,
        };
        run_paced(&mut game, &endpoint);
        ExitReport {
            exit_code: None,
            observed_plan_updated: false,
            guest_crash: None,
            perf_summary: Default::default(),
        }
    })
    .unwrap();
    let board = has_played.recv().unwrap();
    (session, events, board)
}

/// Plays until this start counts as a good one, which is after three fields.
fn early_play(knobs: &Knobs) {
    let game = knobs.profile_dir.as_ref().unwrap().join("build");
    std::fs::create_dir_all(&game).unwrap();
    // Of this build, and of one that has replaced it since.
    let [own, newer] = ["crashed-build", "crashed-newer"].map(|name| game.join(name));
    for crash in [&own, &newer] {
        std::fs::write(crash, "").unwrap();
    }
    let marker = game.join(format!("starting-build-{}", std::process::id()));
    std::fs::write(&marker, "").unwrap();
    assert!(native_start::begin(&game));

    let knobs = knobs.clone();
    let session = EmuSession::spawn(Arc::new(|_| {}), move |endpoint| {
        let (mut shell, _abi) = boot(&knobs);
        let whole = EarlyPlay::of(native_start::EARLY_PLAY);
        assert_eq!(shell.early_play, whole, "what a player's game gets");
        shell.early_play = EarlyPlay::of(3);
        let fields = || fn64_abi::device_trace_summary().vi_interrupts;
        let deadline = Instant::now() + Duration::from_secs(20);
        while marker.exists() {
            assert!(fields() <= 3, "the marker outlived early play");
            assert!(Instant::now() < deadline, "the game does not play");
            shell.pump(&endpoint);
        }
        assert!(!own.exists(), "the crash before a good start");
        assert!(newer.exists(), "another build's crash");
        println!("GOOD START AFTER {}", fields());
        std::process::exit(0);
    });
    session.unwrap().wait_ready();
    panic!("the game ended early");
}

#[test]
fn instant_replay_export_preserves_each_committed_simulation_digest_and_vi_time() {
    let trace = |scene| {
        let output = GAME.play(scene);
        assert!(output.status.success(), "{output:?}");
        let rows: Vec<_> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("CLIP CHECK "))
            .map(str::to_owned)
            .collect();
        assert_eq!(rows.len(), 4);
        rows
    };
    assert_eq!(trace("clip off"), trace("clip on"));
}

#[test]
fn instant_replay_stops_before_window_finish_returns() {
    let output = GAME.play("leave with replay");
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn loaded_timeline_discards_the_old_field_and_primes_from_scratch() {
    let output = GAME.play("restore geometry");
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn quick_launch_uses_live_ports_and_releases_turbo_on_input() {
    let output = GAME.play("quick launch");
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn only_a_game_that_outlives_early_play_had_a_good_start() {
    let output = GAME.play("early play");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("GOOD START AFTER 3\n"), "{output:?}");
}

#[test]
fn a_restart_asked_for_during_a_pak_write_that_fails_waits_for_the_player() {
    let output = GAME.play("pak");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("STAYED, THEN LEFT"), "{output:?}");
}

fn saving(chip: &'static str) -> Game {
    Game {
        saves: Some(chip),
        ..GAME
    }
}

#[test]
fn a_game_whose_warning_was_never_on_screen_goes_on() {
    let (dir, game) = (tempfile::tempdir().unwrap(), saving("sram"));
    let file = game.save_file(&dir);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "of another device").unwrap();
    let output = game.play_in(&dir, "leave, no window");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("STAYED UNSEEN"), "{output:?}");
}

#[test]
fn leaving_takes_a_second_ask_only_if_it_loses_the_cartridge_save() {
    let [sram, flash] = ["sram", "flash"].map(saving);
    for (what, game, usable, asks) in [
        ("saved to its file", sram, Some(true), 1),
        ("saved in memory", sram, Some(false), 2),
        ("in memory, nothing saved", GAME, Some(false), 1),
        ("its flash page saved to a file", flash, Some(true), 1),
        ("its flash page in memory", flash, Some(false), 2),
        ("its flash page on a full disk", flash, None, 2),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let file = game.save_file(&dir);
        if usable == Some(false) {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "of another device").unwrap();
        }
        let scene = usable.map_or("leave, no disk", |_| "leave");
        let output = game.play_in(&dir, scene);
        let said = String::from_utf8_lossy(&output.stdout);
        let left = format!("LEFT AFTER {asks}\n");
        assert!(said.contains(&left), "{what}: {output:?}");
        let held = std::fs::read(&file).ok();
        match usable {
            Some(true) => assert_eq!(held.unwrap()[..4], RED.to_be_bytes().repeat(2), "{what}"),
            Some(false) => assert_eq!(held.unwrap(), b"of another device", "{what}"),
            None => assert_eq!(held, None, "{what}"),
        }
    }
}

#[test]
fn a_warning_has_to_be_up_for_long_enough_since_the_window_was_covered() {
    let (dir, game) = (tempfile::tempdir().unwrap(), saving("sram"));
    let file = game.save_file(&dir);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "of another device").unwrap();
    let output = game.play_in(&dir, "leave, covered window");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("LEFT ONCE READ"), "{output:?}");
}

const IN_USE: &str = "This game is already open in another window";

#[test]
fn a_game_whose_save_another_window_has_does_not_start() {
    let (dir, game) = (tempfile::tempdir().unwrap(), saving("flash"));
    let mut window = game.open_window(&dir);
    let refused = |dir: &tempfile::TempDir| {
        let output = game.play_in(dir, "leave, native");
        let (said, why) = (output.stdout, String::from_utf8_lossy(&output.stderr));
        let said = String::from_utf8_lossy(&said);
        assert!(!said.contains("LEFT"), "two windows play: {said}");
        assert!(why.contains(IN_USE), "{why}");
        assert_eq!(output.status.code(), Some(1));
        let build = std::fs::read_dir(dir.path().join("build")).unwrap();
        assert_eq!(build.count(), 0, "it reads as a crash of the native game");
    };
    refused(&dir);
    #[cfg(unix)]
    for link_the_folder in [true, false] {
        // Another profile, whose save is the same file.
        let other = tempfile::tempdir().unwrap();
        let [real, link] = [&dir, &other].map(|dir| game.save_file(dir));
        let [real, link] = match link_the_folder {
            true => [&real, &link].map(|file| file.parent().unwrap().to_owned()),
            false => [real, link],
        };
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(real, link).unwrap();
        refused(&other);
    }
    assert!(window.is_open());

    // Another profile with a save of its own.
    let output = game.play_in(&tempfile::tempdir().unwrap(), "leave");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("LEFT AFTER 1\n"), "{output:?}");
}

#[test]
fn a_killed_window_leaves_the_save_to_the_next_one() {
    let (dir, game) = (tempfile::tempdir().unwrap(), saving("flash"));
    let mut window = game.open_window(&dir);
    window.process.kill().unwrap();
    window.process.wait().unwrap();
    let output = game.play_in(&dir, "leave");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("LEFT AFTER 1\n"), "{output:?}");
}

#[test]
fn a_game_that_restarts_gets_its_save_again() {
    let (dir, game) = (tempfile::tempdir().unwrap(), saving("flash"));
    let mut window = game.open_window(&dir);
    window
        .process
        .stdin
        .take()
        .unwrap()
        .write_all(b"!")
        .unwrap();
    let mut said = String::new();
    window.said.read_to_string(&mut said).unwrap();
    assert!(said.contains("RESTARTS\n"), "{said}");
    assert!(said.contains("LEFT AFTER 1\n"), "{said}");
}

/// It is on a disk that went away.
#[test]
fn a_game_picked_in_the_app_does_not_make_a_new_saves_folder() {
    let (dir, game) = (tempfile::tempdir().unwrap(), saving("flash"));
    let output = game.play_in(&dir, "leave, picked in the app");
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("LEFT AFTER 2\n"), "{output:?}");
    assert!(!game.save_file(&dir).parent().unwrap().exists());
}

#[test]
fn exit_capture_drains_before_leave_shutdown_and_disconnect() {
    let sha = format!("{:x}", sha2::Sha256::digest(GAME.rom()));
    for (scene, name) in [
        ("save then leave", "auto.fn64save"),
        ("manual then leave", "slot-1.fn64save"),
        ("save then shutdown", "auto.fn64save"),
        ("save then disconnect", "auto.fn64save"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let output = GAME.play_in(&dir, scene);
        assert!(output.status.success(), "{scene}: {output:?}");
        let file = knobs(dir.path())
            .profile_paths()
            .states_dir()
            .join(&sha)
            .join(name);
        let archive = crate::container::inspect_path_readonly(&file, Some(&sha))
            .unwrap_or_else(|error| panic!("{scene}: {error}: {output:?}"));
        assert_eq!(archive.status, crate::container::ArchiveStatus::ReadyState);
    }
}

#[test]
fn fresh_profile_dir_direct_play_creates_saves_and_states_and_exits_cleanly() {
    let (dir, game) = (tempfile::tempdir().unwrap(), saving("flash"));
    let output = game.play_in(&dir, "leave, fresh direct play");
    let said = String::from_utf8_lossy(&output.stdout);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected rc=0 on fresh --profile-dir exit, got {output:?}\nstderr:\n{err}"
    );
    assert!(said.contains("FRESH DIRECT PLAY OK\n"), "{output:?}");
    assert!(
        !err.contains("FATAL:") && !err.contains("the saves folder is missing"),
        "unexpected save/state failure on fresh profile:\n{err}"
    );
    let paths = knobs(dir.path()).profile_paths();
    assert!(paths.saves_dir().is_dir(), "saves/ created");
    assert!(paths.states_dir().is_dir(), "states/ created");
    assert!(
        !paths.saves_dir().with_file_name("recovered").exists(),
        "no recovery dump on clean fresh-profile exit"
    );
    assert_eq!(
        std::fs::read(game.save_file(&dir)).unwrap()[..4],
        RED.to_be_bytes().repeat(2)
    );
}

/// Without a lock file the save cannot be locked, and the game plays with one in
/// memory. With one, only creating the save fails.
#[cfg(unix)]
#[test]
fn a_first_save_whose_file_cannot_be_created_keeps_the_player() {
    use std::os::unix::fs::PermissionsExt as _;
    for (chip, scene, end) in [
        ("flash", "leave, locked folder", "LEFT AFTER 2\n"),
        ("sram", "play, locked folder", "WARNED WHILE PLAYING\n"),
        ("sram", "leave, locked folder", "LEFT AFTER 2\n"),
    ] {
        for lockable in [true, false] {
            let (dir, game) = (tempfile::tempdir().unwrap(), saving(chip));
            let file = game.save_file(&dir);
            let folder = file.parent().unwrap();
            std::fs::create_dir_all(folder).unwrap();
            if lockable {
                std::fs::write(file.with_extension("sav.lock"), "").unwrap();
            }
            let allow = |mode| {
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap()
            };
            allow(0o500);
            let output = game.play_in(&dir, scene);
            allow(0o700);
            let said = String::from_utf8_lossy(&output.stdout);
            assert!(said.contains(end), "{chip}, {scene}: {output:?}");
            let has_a_file = said.contains("[fn64-shell] save file (");
            assert_eq!(has_a_file, lockable, "{output:?}");
            assert!(!file.exists());
        }
    }
}

#[cfg(unix)]
#[test]
fn a_disk_that_is_full_when_the_player_leaves_harms_neither_save() {
    let mut old = vec![0xff; SaveType::FlashRam.byte_len()];
    old[0x4000..].fill(0x5a);
    for before in [Some(old), None] {
        let (dir, game) = (tempfile::tempdir().unwrap(), saving("flash"));
        let file = game.save_file(&dir);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        if let Some(chip) = &before {
            std::fs::write(&file, chip).unwrap();
        }
        let output = game.play_in(&dir, "leave, full disk");
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(said.contains("STAYED, THEN STORED"), "{output:?}");
        let mut chip = before.unwrap_or(vec![0xff; SaveType::FlashRam.byte_len()]);
        chip[..4].copy_from_slice(&RED.to_be_bytes().repeat(2));
        assert!(std::fs::read(&file).unwrap() == chip);
    }
}

/// The last report of a trial that ended well.
fn trial_of(game: Game, scene: &str) -> Progress {
    let output = game.play(scene);
    let said = String::from_utf8_lossy(&output.stdout);
    let last = said.lines().filter_map(Progress::parse).last();
    assert!(output.status.success(), "{game:?} {scene}: {output:?}");
    last.expect("a report")
}

#[test]
fn a_trial_sees_whether_the_picture_has_more_than_one_colour() {
    const BLACK: u16 = 0x0001;
    for (colour, spot, flat) in [
        (BLACK, None, true),
        (RED, None, true),
        (BLACK, Some(RED), false),
    ] {
        let game = Game {
            colour,
            spot,
            saves: None,
        };
        let seen = Progress {
            fields: 20,
            flat,
            compiled: 0,
        };
        assert_eq!(trial_of(game, "trial"), seen, "{game:?}");
    }
}

#[test]
fn a_trial_counts_the_compiled_code_that_ran() {
    for (scene, compiled) in [
        ("trial", 0),
        ("native trial", 1),
        ("trial of another game's build", 0),
    ] {
        assert_eq!(trial_of(GAME, scene).compiled, compiled, "{scene}");
    }
}

#[test]
fn a_healthy_native_trial_exits_early_instead_of_playing_all_600_fields() {
    const BLACK: u16 = 0x0001;
    let non_flat = Game {
        colour: BLACK,
        spot: Some(RED),
        saves: None,
    };
    let progress = trial_of(non_flat, "native early pass trial");
    assert_eq!(
        progress.fields,
        crate::aot_trial::REPORT_EVERY + crate::aot_trial::EARLY_PASS_STREAK
    );
    assert!(!progress.flat);
    assert!(progress.compiled > 0);

    // A flat native game must NOT early-exit; it plays to the full budget.
    let flat_progress = trial_of(GAME, "flat native trial no early pass");
    assert_eq!(flat_progress.fields, 80);
    assert!(flat_progress.flat);
    assert!(flat_progress.compiled > 0);
}

#[cfg(feature = "play-recording")]
mod flight_aot_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const FLIGHT_BANK_LEN: u32 = 0x10_0000;
    const PIF_BLOCK: u32 = 0x0012_0000;
    const FLIGHT_FB: u32 = 0x0020_0000;
    static AOT_CALLS: AtomicUsize = AtomicUsize::new(0);

    fn flight_code() -> Vec<u32> {
        use asm::*;
        const ZERO: u32 = 0;
        const T3: u32 = 11;
        let ori = |rt: u32, rs: u32, imm: u32| 13 << 26 | rs << 21 | rt << 16 | (imm & 0xffff);
        let andi = |rt: u32, rs: u32, imm: u32| 12 << 26 | rs << 21 | rt << 16 | (imm & 0xffff);
        let lw = |rt: u32, at: i32, rs: u32| 35 << 26 | rs << 21 | rt << 16 | (at as u32 & 0xffff);
        let lui = |rt: u32, hi: u32| 15 << 26 | rt << 16 | (hi & 0xffff);
        let store = |code: &mut Vec<u32>, address: u32, value: u32| {
            code.extend(li(T0, address));
            code.extend(li(T1, value));
            code.push(sw(T1, 0, T0));
        };
        let si_dma = |code: &mut Vec<u32>, offset: u32, reg: u32| {
            store(code, 0xa480_0000, PIF_BLOCK + offset);
            store(code, 0xa480_0000 + reg, 0x1fc0_07c0);
            code.extend([
                lui(T0, 0xa480),
                lw(T1, 0x18, T0),
                andi(T1, T1, 3),
                bne(T1, ZERO, -3),
                NOP,
                sw(ZERO, 0x18, T0),
            ]);
        };

        let mut code = Vec::new();
        // First instruction at ENTRY: compiled in `flight_native_build` below.
        code.push(lui(T0, 0xa020));
        code.push(ori(T0, T0, 0));
        code.extend(li(T1, u32::from(RED) << 16 | u32::from(RED)));
        code.extend(li(T2, (0xa000_0000 | FLIGHT_FB) + PIXELS * 2));
        code.extend([addiu(T0, T0, 4), bne(T0, T2, -2), sw(T1, -4, T0)]);

        // 320x240 16-bit NTSC scanout, interrupt on half-line 2.
        for (register, value) in [
            (0x04, FLIGHT_FB),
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
            (0x00, 0x3202),
        ] {
            store(&mut code, 0xa440_0000 + register, value);
        }

        // One "read controller" PIF command on channel 0; reply lands at +0x44.
        for (index, word) in [0xff01_0401u32, 0xffff_ffff, 0xfe00_0000]
            .into_iter()
            .enumerate()
        {
            store(&mut code, 0xa000_0000 + PIF_BLOCK + 4 * index as u32, word);
        }
        store(&mut code, 0xa000_0000 + PIF_BLOCK + 60, 1);

        // Loop: poll controller 1 via SI DMA, write the polled word into pixel 0,
        // and acknowledge VI.
        let loop_start = code.len();
        si_dma(&mut code, 0, 0x10);
        si_dma(&mut code, 0x40, 0x04);
        code.extend([
            lui(T0, 0xa000 + (PIF_BLOCK >> 16)),
            lw(T3, 0x44, T0),
            lui(T0, 0xa020),
            sw(T3, 0, T0),
            lui(T0, 0xa440),
            sw(ZERO, 0x10, T0),
        ]);
        let back = -((code.len() - loop_start + 1) as i32);
        code.extend([bne(T0, ZERO, back), NOP]);
        code
    }

    fn flight_rom() -> Vec<u8> {
        let mut rom = vec![0u8; (ROM_START + FLIGHT_BANK_LEN) as usize];
        rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        rom[8..12].copy_from_slice(&ENTRY.to_be_bytes());
        rom[0x3b..0x3f].copy_from_slice(b"NTSE");
        let code = flight_code();
        for (word, at) in code.iter().zip((ROM_START as usize..).step_by(4)) {
            rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
        }
        rom
    }

    fn flight_native_build() -> GeneratedProgram {
        let rom = flight_rom();
        let first = &rom[ROM_START as usize..][..4];
        let word = u32::from_be_bytes(first.try_into().unwrap());
        GeneratedProgram {
            timing_revision: fn64_runtime::TimingRevision::PLAY,
            rom_digest: sha2::Sha256::digest(&rom).into(),
            code: CodeBank::new(BankId::new(1), GuestPc::new(ENTRY), vec![word]).unwrap(),
            runner: |entry, _, ctx, _| {
                assert_eq!(entry.pc.get(), ENTRY);
                AOT_CALLS.fetch_add(1, Ordering::Relaxed);
                let high = 0xa020_0000u32;
                ctx.set_r(asm::T0 as u8, i64::from(high as i32) as u64);
                let next = BlockExit::ResolveTransfer {
                    source_bank: entry.bank,
                    target_pc: GuestPc::new(ENTRY + 4),
                };
                BlockRun::new(next, 1)
            },
            artifact: ProgramArtifactIdentity::new([7; 32]),
        }
    }

    pub(super) fn record_flight_scene(dir: &Path, no_native: bool) {
        let rom_path = dir.join("game.z64");
        let rom = std::fs::read(&rom_path).unwrap();
        let digest: [u8; 32] = sha2::Sha256::digest(&rom).into();
        let digest_hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        native_program::install(digest, NativeCode::Resident, flight_native_build);

        let build_info: serde_json::Value =
            serde_json::from_str(&crate::cli::build_info_json()).unwrap();
        assert_eq!(build_info["native_rom"], digest_hex);
        assert!(build_info["features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "play-recording"));

        let mut knobs = Knobs {
            rom: Some(rom_path),
            profile_dir: Some(dir.join("private")),
            no_native,
            ..Default::default()
        };
        knobs.debug.record_flight = Some(dir.join("play.jsonl"));
        let mut knobs = super::super::recording::isolated(knobs).unwrap();
        assert_eq!(knobs.no_native, no_native);
        assert!(!knobs.native.automatic);
        assert!(crate::enter_native_build(&mut knobs).is_none());
        assert_eq!(knobs.no_native, no_native);
        knobs.audio.enabled = false;

        super::super::recording::SYNTHETIC.set(true);
        let (mut shell, mut abi) = Shell::boot(
            &knobs,
            false,
            PadLatch::default(),
            ControllerPortMask::default(),
            RumbleLatch::default(),
        );
        assert_eq!(native_program::running(), !no_native);

        let pads: [(u16, i8, i8); 12] = [
            (0, 0, 0),
            (0, 0, 0),
            (0x8000, 12, -34),
            (0x8000, 12, -34),
            (0x4000, -56, 78),
            (0x4000, -56, 78),
            (0x1000, 0, 0),
            (0x0000, 0, 0),
            (0x2000, 42, -17),
            (0x2000, 42, -17),
            (0x0000, 0, 0),
            (0x0000, 0, 0),
        ];
        shell.port_mask.store_mask(1);
        while let Some(r) = &shell.recording {
            let Some(&pad) = pads.get(r.fields() as usize) else {
                break;
            };
            shell.pad_latch.store(pad);
            if fn64_abi::vi_field_interval().is_none() {
                shell.boot_step().unwrap();
            } else {
                shell.pump_one_frame();
                let _ = shell.prepare_frame();
            }
        }
        assert_eq!(
            AOT_CALLS.load(Ordering::Relaxed) > 0,
            !no_native,
            "Static AOT recording must execute compiled native code"
        );
        super::super::prepare_clean_exit(&mut shell, "synthetic", &mut abi);
    }

    #[test]
    fn static_aot_flight_recording_runs_native_matches_dynamic_and_converts() {
        let rom = flight_rom();
        let run_scene = |scene: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("game.z64"), &rom).unwrap();
            let _forks = crate::hold_test_forks();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "game::test_game::child",
                    "--ignored",
                    "--nocapture",
                ])
                .env(SCENE, scene)
                .env(FOLDER, dir.path())
                .env("RUST_MIN_STACK", (64 << 20).to_string())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{scene} failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            dir
        };

        let aot_dir = run_scene("record flight aot");
        let dyn_dir = run_scene("record flight dynamic");

        let parse = |path: &Path| -> Vec<serde_json::Value> {
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        let aot_rows = parse(&aot_dir.path().join("play.jsonl"));
        let dyn_rows = parse(&dyn_dir.path().join("play.jsonl"));

        assert_eq!(aot_rows[0]["engine"], "aot");
        assert_eq!(dyn_rows[0]["engine"], "dynamic");
        assert_eq!(aot_rows[0]["timing_stamp"], dyn_rows[0]["timing_stamp"]);
        assert_eq!(aot_rows[0]["rom_sha256"], dyn_rows[0]["rom_sha256"]);
        assert_eq!(aot_rows[0]["power_on"], dyn_rows[0]["power_on"]);
        assert_eq!(
            aot_rows[0]["power_on"],
            serde_json::json!({"save_type": "None", "save": "blank", "accessory": "blank"})
        );

        assert_eq!(aot_rows.len(), dyn_rows.len());
        assert!(aot_rows.len() > 2, "expected pump rows between header and footer");
        assert_eq!(
            &aot_rows[1..aot_rows.len() - 1],
            &dyn_rows[1..dyn_rows.len() - 1],
            "Static AOT and dynamic flights must record bit-identical pump rows, frame hashes, sim_time, and RDRAM digests"
        );
        assert!(
            aot_rows[1..aot_rows.len() - 1]
                .iter()
                .any(|row| !row["frame"].as_str().unwrap_or_default().is_empty()),
            "expected non-empty post-VI frame hash"
        );
        assert!(
            aot_rows[1..aot_rows.len() - 1]
                .iter()
                .any(|row| !row["reads"].as_array().unwrap().is_empty()),
            "expected recorded controller reads"
        );
        assert_eq!(aot_rows.last().unwrap()["end"], "complete");
        assert_eq!(dyn_rows.last().unwrap()["end"], "complete");
        assert_eq!(
            aot_rows.last().unwrap()["fields"],
            dyn_rows.last().unwrap()["fields"]
        );

        let script_tool = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tools/stage-d/script_from_flight.py");
        for (label, dir) in [("aot", &aot_dir), ("dynamic", &dyn_dir)] {
            let out = Command::new("python3")
                .arg("-B")
                .arg(&script_tool)
                .arg(dir.path().join("play.jsonl"))
                .arg("--out")
                .arg(dir.path().join("scripts"))
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "script_from_flight.py failed on {label}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let rom_sha = format!("{:x}", sha2::Sha256::digest(&rom));
        let key = &rom_sha[..12];
        assert_eq!(
            std::fs::read(aot_dir.path().join(format!("scripts/{key}.json"))).unwrap(),
            std::fs::read(dyn_dir.path().join(format!("scripts/{key}.json"))).unwrap(),
            "converted field scripts must be byte-identical across Static AOT and dynamic"
        );
        for dir in [&aot_dir, &dyn_dir] {
            let table: serde_json::Value =
                serde_json::from_slice(&std::fs::read(dir.path().join("scripts/table.json")).unwrap())
                    .unwrap();
            assert_eq!(
                table["scripts"][&rom_sha]["start"],
                serde_json::json!({"save_type": "none", "save": "blank", "accessory": "blank"})
            );
        }
    }
}

#[cfg(feature = "play-recording")]
use flight_aot_tests::record_flight_scene;

fn test_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn encode_test_bps_vlq(mut data: u64, out: &mut Vec<u8>) {
    loop {
        let x = (data & 0x7f) as u8;
        data >>= 7;
        if data == 0 {
            out.push(0x80 | x);
            break;
        }
        out.push(x);
        data -= 1;
    }
}

fn build_test_bps_target_read(source: &[u8], target: &[u8]) -> Vec<u8> {
    let mut out = Vec::from(&b"BPS1"[..]);
    encode_test_bps_vlq(source.len() as u64, &mut out);
    encode_test_bps_vlq(target.len() as u64, &mut out);
    encode_test_bps_vlq(0, &mut out);
    encode_test_bps_vlq(((target.len() as u64 - 1) << 2) | 1, &mut out);
    out.extend_from_slice(target);
    out.extend_from_slice(&test_crc32(source).to_le_bytes());
    out.extend_from_slice(&test_crc32(target).to_le_bytes());
    let patch_crc = test_crc32(&out);
    out.extend_from_slice(&patch_crc.to_le_bytes());
    out
}

fn run_soft_patch_isolated_scene(dir: &Path) {
    let source_z64 = Game {
        colour: RED,
        spot: None,
        saves: Some("sram"),
    }
    .rom();
    let source_digest: [u8; 32] = sha2::Sha256::digest(&source_z64).into();
    // Simulate a cached native binary bound to the UNPATCHED base ROM.
    install_native(source_digest);

    let derived_sha = std::fs::read_to_string(dir.join("derived-sha")).unwrap();
    let mut knobs = Knobs {
        rom: Some(dir.join("base.v64")),
        patch: Some(dir.join("mod.bps")),
        profile_dir: Some(dir.join("profile")),
        ..Knobs::default()
    };
    knobs.audio.enabled = false;
    knobs.render.backend = RenderBackendKind::Reference;
    knobs
        .games
        .entry(derived_sha.trim().to_owned())
        .or_default()
        .settings
        .insert("save-type".to_owned(), "sram".into());

    assert!(knobs.check_launch_mode().is_ok());
    // Must refuse the cached native binary and force isolated dynamic launch.
    assert!(crate::enter_native_build(&mut knobs).is_none());
    assert!(knobs.no_native);

    let (mut shell, mut abi) = boot(&knobs);
    assert!(
        !native_program::running(),
        "soft-patched session must never execute cached unpatched native code"
    );
    for _ in 0..3 {
        shell.pump_one_frame();
        let _ = shell.prepare_frame();
    }
    super::prepare_clean_exit(&mut shell, "soft-patch-test", &mut abi);
}

#[test]
fn soft_patch_boots_v64_source_immutably_isolates_saves_and_refuses_unpatched_native_cache() {
    const GREEN: u16 = 0x07c1;
    let base_game = Game {
        colour: RED,
        spot: None,
        saves: Some("sram"),
    };
    let patched_game = Game {
        colour: GREEN,
        spot: None,
        saves: Some("sram"),
    };

    let base_z64 = base_game.rom();
    let patched_z64 = patched_game.rom();
    let source_sha = format!("{:x}", sha2::Sha256::digest(&base_z64));
    let derived_sha = format!("{:x}", sha2::Sha256::digest(&patched_z64));
    assert_ne!(source_sha, derived_sha);

    // Byte-swap base ROM to .v64 to prove normalization runs before patching.
    let mut base_v64 = base_z64.clone();
    for pair in base_v64.as_chunks_mut::<2>().0 {
        pair.swap(0, 1);
    }

    let dir = tempfile::tempdir().unwrap();
    let rom_path = dir.path().join("base.v64");
    let patch_path = dir.path().join("mod.bps");
    std::fs::write(&rom_path, &base_v64).unwrap();
    std::fs::write(&patch_path, build_test_bps_target_read(&base_z64, &patched_z64)).unwrap();
    std::fs::write(dir.path().join("derived-sha"), &derived_sha).unwrap();
    // Placeholder game.z64 for `knobs(&dir)` in `child()`.
    std::fs::write(dir.path().join("game.z64"), &base_z64).unwrap();

    // Pre-populate the UNPATCHED game's save file to verify it is never touched.
    let profile_paths = crate::profile_paths::ProfilePaths::resolve(Some(&dir.path().join("profile")));
    let unpatched_save = crate::save_file::save_path_for_sha(profile_paths.saves_dir(), &source_sha);
    let derived_save = crate::save_file::save_path_for_sha(profile_paths.saves_dir(), &derived_sha);
    std::fs::create_dir_all(profile_paths.saves_dir()).unwrap();
    let sentinel_save = vec![0xAAu8; 32 * 1024];
    std::fs::write(&unpatched_save, &sentinel_save).unwrap();

    let _forks = crate::hold_test_forks();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "game::test_game::child",
            "--ignored",
            "--nocapture",
        ])
        .env(SCENE, "soft patch isolated")
        .env(FOLDER, dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "soft patch child failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    // Pre-launch identity preview printed source -> derived digests and dynamic lane.
    assert!(stdout.contains(&source_sha), "missing source digest in stdout:\n{stdout}");
    assert!(stdout.contains(&derived_sha), "missing derived digest in stdout:\n{stdout}");
    assert!(stdout.contains("engine: dynamic"), "must boot dynamic lane:\n{stdout}");
    assert!(
        stderr.contains("cached native binary is bound to"),
        "expected mismatch notice for installed unpatched native binary in stderr:\n{stderr}"
    );

    // Original byte-swapped ROM file on disk is 100% unchanged.
    assert_eq!(std::fs::read(&rom_path).unwrap(), base_v64);
    // Unpatched save file is 100% untouched.
    assert_eq!(std::fs::read(&unpatched_save).unwrap(), sentinel_save);
    // Derived save file exists under derived SHA-256 and contains the patched GREEN SRAM bytes!
    let derived_bytes = std::fs::read(&derived_save).expect("derived save file must be created");
    assert_eq!(derived_bytes.len(), 32 * 1024);
    assert_eq!(
        &derived_bytes[..4],
        &[0x07, 0xc1, 0x07, 0xc1],
        "derived SRAM must contain the patched game's GREEN color words"
    );
}

fn run_soft_patch_native_aot_scene(dir: &Path, stale_patch_digest: bool) {
    let installed_hex = std::fs::read_to_string(dir.join("installed-sha")).unwrap();
    let derived_hex = std::fs::read_to_string(dir.join("derived-sha")).unwrap();
    let installed_digest = crate::mod_profile::parse_sha256_hex(installed_hex.trim()).unwrap();
    install_native_for_digest(installed_digest);

    let mut knobs = Knobs {
        rom: Some(dir.join("base.v64")),
        patch: Some(dir.join("mod.bps")),
        profile_dir: Some(dir.join("profile")),
        ..Knobs::default()
    };
    knobs.audio.enabled = false;
    knobs.render.backend = RenderBackendKind::Reference;
    knobs
        .games
        .entry(derived_hex.trim().to_owned())
        .or_default()
        .settings
        .insert("save-type".to_owned(), "sram".into());

    assert!(knobs.check_launch_mode().is_ok());
    assert!(crate::enter_native_build(&mut knobs).is_none());
    if stale_patch_digest {
        assert!(knobs.no_native, "stale patch runner must fall back to dynamic");
    } else {
        assert!(!knobs.no_native, "matching effective-SHA runner must stay native");
    }

    let (mut shell, mut abi) = boot(&knobs);
    if stale_patch_digest {
        assert!(
            !native_program::running(),
            "stale patch binary must never execute compiled code for a changed patch"
        );
    } else {
        assert!(
            native_program::running(),
            "soft-patched session with matching effective-SHA runner must run native AOT"
        );
    }
    for _ in 0..3 {
        shell.pump_one_frame();
        let _ = shell.prepare_frame();
    }
    super::prepare_clean_exit(&mut shell, "soft-patch-native-aot", &mut abi);
}

#[test]
fn soft_patch_native_aot_executes_matching_effective_digest_and_invalidates_on_patch_change() {
    const GREEN: u16 = 0x07c1;
    const BLUE: u16 = 0x003f;
    let base_z64 = Game {
        colour: RED,
        spot: None,
        saves: Some("sram"),
    }
    .rom();
    let patched_v1_z64 = Game {
        colour: GREEN,
        spot: None,
        saves: Some("sram"),
    }
    .rom();
    let patched_v2_z64 = Game {
        colour: BLUE,
        spot: None,
        saves: Some("sram"),
    }
    .rom();
    let source_sha = format!("{:x}", sha2::Sha256::digest(&base_z64));
    let v1_sha = format!("{:x}", sha2::Sha256::digest(&patched_v1_z64));
    let v2_sha = format!("{:x}", sha2::Sha256::digest(&patched_v2_z64));
    assert_ne!(source_sha, v1_sha);
    assert_ne!(v1_sha, v2_sha);

    let mut base_v64 = base_z64.clone();
    for pair in base_v64.as_chunks_mut::<2>().0 {
        pair.swap(0, 1);
    }

    // 1. Matching effective-SHA native runner boots native AOT and isolates saves.
    let dir = tempfile::tempdir().unwrap();
    let rom_path = dir.path().join("base.v64");
    let patch_path = dir.path().join("mod.bps");
    std::fs::write(&rom_path, &base_v64).unwrap();
    std::fs::write(
        &patch_path,
        build_test_bps_target_read(&base_z64, &patched_v1_z64),
    )
    .unwrap();
    std::fs::write(dir.path().join("installed-sha"), &v1_sha).unwrap();
    std::fs::write(dir.path().join("derived-sha"), &v1_sha).unwrap();
    std::fs::write(dir.path().join("game.z64"), &base_z64).unwrap();

    let profile_paths =
        crate::profile_paths::ProfilePaths::resolve(Some(&dir.path().join("profile")));
    let base_save = crate::save_file::save_path_for_sha(profile_paths.saves_dir(), &source_sha);
    let v1_save = crate::save_file::save_path_for_sha(profile_paths.saves_dir(), &v1_sha);
    std::fs::create_dir_all(profile_paths.saves_dir()).unwrap();
    let sentinel = vec![0x55u8; 32 * 1024];
    std::fs::write(&base_save, &sentinel).unwrap();

    let _forks = crate::hold_test_forks();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "game::test_game::child",
            "--ignored",
            "--nocapture",
        ])
        .env(SCENE, "soft patch native aot")
        .env(FOLDER, dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "soft patch native aot child failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("engine: native"),
        "expected native AOT lane:\n{stdout}"
    );
    assert_eq!(std::fs::read(&rom_path).unwrap(), base_v64);
    assert_eq!(std::fs::read(&base_save).unwrap(), sentinel);
    assert_eq!(&std::fs::read(&v1_save).unwrap()[..4], &[0x07, 0xc1, 0x07, 0xc1]);

    // 2. Changing patch bytes (`v1 -> v2`) invalidates the v1 native runner and
    //    falls back cleanly to dynamic, isolating v2's save from both base and v1.
    std::fs::write(
        &patch_path,
        build_test_bps_target_read(&base_z64, &patched_v2_z64),
    )
    .unwrap();
    std::fs::write(dir.path().join("derived-sha"), &v2_sha).unwrap();
    let output2 = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "game::test_game::child",
            "--ignored",
            "--nocapture",
        ])
        .env(SCENE, "soft patch native invalidated")
        .env(FOLDER, dir.path())
        .output()
        .unwrap();
    let stdout2 = String::from_utf8_lossy(&output2.stdout);
    let stderr2 = String::from_utf8_lossy(&output2.stderr);
    assert!(
        output2.status.success(),
        "soft patch invalidated child failed:\nstdout: {stdout2}\nstderr: {stderr2}"
    );
    assert!(
        stdout2.contains("engine: dynamic"),
        "stale v1 runner must fall back to dynamic:\n{stdout2}"
    );
    assert!(
        stderr2.contains("cached native binary is bound to"),
        "expected mismatch notice in stderr:\n{stderr2}"
    );
    let v2_save = crate::save_file::save_path_for_sha(profile_paths.saves_dir(), &v2_sha);
    assert_eq!(&std::fs::read(&v2_save).unwrap()[..4], &[0x00, 0x3f, 0x00, 0x3f]);
    assert_eq!(&std::fs::read(&v1_save).unwrap()[..4], &[0x07, 0xc1, 0x07, 0xc1]);
    assert_eq!(std::fs::read(&base_save).unwrap(), sentinel);
    assert_eq!(std::fs::read(&rom_path).unwrap(), base_v64);
}

fn synthetic_elf_rom_for_mod_profile() -> Vec<u8> {
    let mut rom = vec![0x24u8; 0x4000];
    rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    rom[0x20..0x34].fill(b' ');
    rom[0x20..0x29].copy_from_slice(b"MODRULET ");
    rom[0x3e] = b'E';
    let elf = &mut rom[0x1900..];
    elf[0..6].copy_from_slice(&[0x7f, b'E', b'L', b'F', 1, 2]);
    elf[0x10..0x14].copy_from_slice(&[0, 2, 0, 8]);
    let entry: u32 = ENTRY;
    elf[0x18..0x1c].copy_from_slice(&entry.to_be_bytes());
    elf[0x1c..0x20].copy_from_slice(&0x34u32.to_be_bytes());
    elf[0x2a..0x2c].copy_from_slice(&0x20u16.to_be_bytes());
    elf[0x2c..0x2e].copy_from_slice(&1u16.to_be_bytes());
    let words: [u32; 4] = [0x3c08_8000, 0x2508_0001, 0x1000_ffff, 0];
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
    elf[0x34..0x38].copy_from_slice(&1u32.to_be_bytes());
    elf[0x38..0x3c].copy_from_slice(&0x400u32.to_be_bytes());
    elf[0x3c..0x40].copy_from_slice(&entry.to_be_bytes());
    elf[0x40..0x44].copy_from_slice(&0u32.to_be_bytes());
    elf[0x44..0x48].copy_from_slice(&(code.len() as u32).to_be_bytes());
    elf[0x48..0x4c].copy_from_slice(&(code.len() as u32).to_be_bytes());
    elf[0x4c..0x50].copy_from_slice(&5u32.to_be_bytes());
    elf[0x400..0x400 + code.len()].copy_from_slice(&code);
    rom
}

fn run_mod_profile_memory_rules_gate_scene(dir: &Path) {
    let derived_hex = std::fs::read_to_string(dir.join("derived-sha")).unwrap();
    let receipt_hex = std::fs::read_to_string(dir.join("receipt-sha")).unwrap();
    let derived_digest = crate::mod_profile::parse_sha256_hex(derived_hex.trim()).unwrap();
    // Simulate a native binary compiled for the exact post-patch effective SHA `D`.
    install_native_for_digest(derived_digest);

    let mut knobs = Knobs {
        rom: Some(dir.join("base.z64")),
        mod_profile: Some(dir.join("mod/profile.toml")),
        approved_mod_receipt: Some(receipt_hex.trim().to_owned()),
        profile_dir: Some(dir.join("profile")),
        ..Knobs::default()
    };
    knobs.audio.enabled = false;
    knobs.render.backend = RenderBackendKind::Reference;

    // Even if `enter_native_build` is bypassed (or runs first), both gates keep
    // a mod profile carrying memory rules on the dynamic-mapped runtime.
    assert!(crate::enter_native_build(&mut knobs).is_none());
    assert!(knobs.no_native);
    // Reset `no_native = false` to also prove `native_program::select` enforces
    // the memory-rules gate directly inside `Shell::boot`.
    knobs.no_native = false;
    let (mut shell, mut abi) = boot(&knobs);
    assert!(
        !native_program::running(),
        "mod profile declaring memory rules must stay on dynamic runtime even with matching D"
    );
    assert!(fn64_abi::run_one_step());
    super::prepare_clean_exit(&mut shell, "mod-profile-rules-gate", &mut abi);
}

#[test]
fn mod_profile_with_memory_rules_stays_dynamic_even_with_matching_effective_native_binary() {
    let dir = tempfile::tempdir().unwrap();
    let base_z64 = synthetic_elf_rom_for_mod_profile();
    let base_sha = format!("{:x}", sha2::Sha256::digest(&base_z64));
    let rom_path = dir.path().join("base.z64");
    std::fs::write(&rom_path, &base_z64).unwrap();
    std::fs::write(dir.path().join("game.z64"), &base_z64).unwrap();

    let mut ips = Vec::from(&b"PATCH"[..]);
    ips.extend_from_slice(&[0x00, 0x00, 0x20, 0x00, 0x04]);
    ips.extend_from_slice(b"MRL1");
    ips.extend_from_slice(b"EOF");
    let mut derived = base_z64.clone();
    derived[0x20..0x24].copy_from_slice(b"MRL1");
    let patch_sha = format!("{:x}", sha2::Sha256::digest(&ips));
    let derived_sha = format!("{:x}", sha2::Sha256::digest(&derived));
    assert_ne!(base_sha, derived_sha);

    let mod_dir = dir.path().join("mod");
    std::fs::create_dir_all(mod_dir.join("patches")).unwrap();
    std::fs::create_dir_all(mod_dir.join("rules")).unwrap();
    std::fs::write(mod_dir.join("patches/p.ips"), &ips).unwrap();
    let rules = b"81300010 1234\n";
    let rules_sha = format!("{:x}", sha2::Sha256::digest(rules));
    std::fs::write(mod_dir.join("rules/data.gs"), rules).unwrap();
    let profile_path = mod_dir.join("profile.toml");
    std::fs::write(
        &profile_path,
        format!(
            r#"schema = "fn64.mod-profile.v1"
id = "synthetic-rules-gate"
source_sha256 = "{base_sha}"
output_sha256 = "{derived_sha}"

[[packages]]
id = "core"
version = "1.0.0"
dependencies = []
permissions = ["image.patch", "memory.read", "memory.write"]
settings = []

[[packages.patches]]
path = "patches/p.ips"
sha256 = "{patch_sha}"
format = "ips"
input_sha256 = "{base_sha}"
output_sha256 = "{derived_sha}"

[[packages.memory_rules]]
path = "rules/data.gs"
sha256 = "{rules_sha}"
format = "gameshark"
target_sha256 = "{derived_sha}"
"#
        ),
    )
    .unwrap();

    let profile_dir = dir.path().join("profile");
    let paths = crate::profile_paths::ProfilePaths::resolve(Some(&profile_dir));
    let resolved = crate::mod_profile::resolve_mod_profile(
        &rom_path,
        &profile_path,
        &paths,
        RenderBackendKind::Reference,
        None,
    )
    .expect("resolve profile");
    let receipt_hex = resolved.receipt_sha256.to_hex();
    crate::mod_profile::record_receipt_approval(
        &paths,
        resolved.receipt_sha256,
        &resolved.canonical_receipt_bytes,
    )
    .expect("approve profile");

    std::fs::write(dir.path().join("derived-sha"), &derived_sha).unwrap();
    std::fs::write(dir.path().join("receipt-sha"), &receipt_hex).unwrap();

    let _forks = crate::hold_test_forks();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "game::test_game::child",
            "--ignored",
            "--nocapture",
        ])
        .env(SCENE, "mod profile memory rules gate")
        .env(FOLDER, dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "mod profile memory rules gate child failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("engine: dynamic"),
        "expected dynamic lane when mod profile declares memory rules:\n{stdout}"
    );
}

/// Synthetic N64 ROM that fills a 320x240 framebuffer, enables NTSC VI, and
/// continuously polls P1 via SI DMA writing the controller state word into
/// pixel 0 so field-indexed input changes deterministically alter the picture.
/// Returns `(rom_bytes, loop_vi_ack_lui_pc)` where `loop_vi_ack_lui_pc` is the
/// guest PC of `lui $t0, 0xa440` executed every loop iteration across all fields.
fn controller_polling_rom() -> (Vec<u8>, u32) {
    use asm::*;
    const ZERO: u32 = 0;
    const T3: u32 = 11;
    const PIF_BUF: u32 = 0x0012_0000;
    const FB_PHYS: u32 = FRAMEBUFFER & 0x1fff_ffff;
    let ori = |rt: u32, rs: u32, imm: u32| 13 << 26 | rs << 21 | rt << 16 | (imm & 0xffff);
    let andi = |rt: u32, rs: u32, imm: u32| 12 << 26 | rs << 21 | rt << 16 | (imm & 0xffff);
    let lw = |rt: u32, at: i32, rs: u32| 35 << 26 | rs << 21 | rt << 16 | (at as u32 & 0xffff);
    let lui = |rt: u32, hi: u32| 15 << 26 | rt << 16 | (hi & 0xffff);
    let store = |code: &mut Vec<u32>, address: u32, value: u32| {
        code.extend(li(T0, address));
        code.extend(li(T1, value));
        code.push(sw(T1, 0, T0));
    };
    let si_dma = |code: &mut Vec<u32>, offset: u32, reg: u32| {
        store(code, 0xa480_0000, PIF_BUF + offset);
        store(code, 0xa480_0000 + reg, 0x1fc0_07c0);
        code.extend([
            lui(T0, 0xa480),
            lw(T1, 0x18, T0),
            andi(T1, T1, 3),
            bne(T1, ZERO, -3),
            NOP,
            sw(ZERO, 0x18, T0),
        ]);
    };

    let mut code = Vec::new();
    code.push(lui(T0, (FRAMEBUFFER >> 16) & 0xffff));
    code.push(ori(T0, T0, FRAMEBUFFER & 0xffff));
    code.extend(li(T1, u32::from(RED) << 16 | u32::from(RED)));
    code.extend(li(T2, FRAMEBUFFER + PIXELS * 2));
    code.extend([addiu(T0, T0, 4), bne(T0, T2, -2), sw(T1, -4, T0)]);
    for (register, value) in [
        (0x04, FB_PHYS),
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
        (0x00, 0x3202),
    ] {
        store(&mut code, 0xa440_0000 + register, value);
    }
    for (index, word) in [0xff01_0401u32, 0xffff_ffff, 0xfe00_0000]
        .into_iter()
        .enumerate()
    {
        store(&mut code, 0xa000_0000 + PIF_BUF + 4 * index as u32, word);
    }
    store(&mut code, 0xa000_0000 + PIF_BUF + 60, 1);

    let loop_start = code.len();
    si_dma(&mut code, 0, 0x10);
    si_dma(&mut code, 0x40, 0x04);
    code.extend([
        lui(T0, 0xa000 + (PIF_BUF >> 16)),
        lw(T3, 0x44, T0),
        lui(T0, (FRAMEBUFFER >> 16) & 0xffff),
        sw(T3, 0, T0),
    ]);
    let loop_vi_ack_lui_pc = ENTRY + (code.len() as u32) * 4;
    code.extend([lui(T0, 0xa440), sw(ZERO, 0x10, T0)]);
    let back = -((code.len() - loop_start + 1) as i32);
    code.extend([bne(T0, ZERO, back), NOP]);

    let mut rom = vec![0u8; (ROM_START + BANK_LEN) as usize];
    rom[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    rom[8..12].copy_from_slice(&ENTRY.to_be_bytes());
    rom[0x3b..0x3f].copy_from_slice(b"NTSE");
    assert!(code.len() * 4 <= BANK_LEN as usize);
    for (word, at) in code.iter().zip((ROM_START as usize..).step_by(4)) {
        rom[at..at + 4].copy_from_slice(&word.to_be_bytes());
    }
    (rom, loop_vi_ack_lui_pc)
}

static PLAY_SCRIPT_LOOP_PC: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

fn play_script_native_build() -> GeneratedProgram {
    let (rom, target_pc) = controller_polling_rom();
    let _ = PLAY_SCRIPT_LOOP_PC.set(target_pc);
    let words: Vec<u32> = rom[ROM_START as usize..(ROM_START + BANK_LEN) as usize]
        .chunks_exact(4)
        .map(|chunk| u32::from_be_bytes(chunk.try_into().unwrap()))
        .collect();
    GeneratedProgram {
        timing_revision: fn64_runtime::TimingRevision::PLAY,
        rom_digest: sha2::Sha256::digest(&rom).into(),
        code: CodeBank::new(BankId::new(1), GuestPc::new(ENTRY), words).unwrap(),
        runner: |entry, _, ctx, _| {
            let loop_pc = *PLAY_SCRIPT_LOOP_PC.get().expect("loop PC initialized");
            if entry.pc.get() == ENTRY {
                let high = FRAMEBUFFER & 0xffff_0000;
                ctx.set_r(asm::T0 as u8, i64::from(high as i32) as u64);
                let next = BlockExit::ResolveTransfer {
                    source_bank: entry.bank,
                    target_pc: GuestPc::new(ENTRY + 4),
                };
                BlockRun::new(next, 1)
            } else if entry.pc.get() == loop_pc {
                ctx.set_r(asm::T0 as u8, i64::from(0xa440_0000u32 as i32) as u64);
                let next = BlockExit::ResolveTransfer {
                    source_bank: entry.bank,
                    target_pc: GuestPc::new(loop_pc + 4),
                };
                BlockRun::new(next, 1)
            } else {
                BlockRun::new(
                    BlockExit::Fault(fn64_cpu_runtime::CpuFault {
                        at: entry,
                        kind: fn64_cpu_runtime::CpuFaultKind::MissingAotEntry,
                    }),
                    0,
                )
            }
        },
        artifact: ProgramArtifactIdentity::new([2; 32]),
    }
}

fn run_play_script_scene(
    dir: &Path,
    native: bool,
    occlude_mid_run: bool,
    minimize_mid_run: bool,
    unfocus_mid_run: bool,
) {
    let rom_bytes = std::fs::read(dir.join("game.z64")).unwrap();
    if native {
        native_program::install(
            sha2::Sha256::digest(&rom_bytes).into(),
            NativeCode::Resident,
            play_script_native_build,
        );
    }
    let script_path = dir.join("script.play.json");
    let report_path = dir.join("report.json");
    let mut k = knobs(dir);
    k.no_native = !native;
    k.play_script = Some(crate::play_script::PlayScriptKnobs {
        script: script_path,
        report: Some(report_path),
        fields: Some(6),
        play_window_start: Some(4),
        pin_fields: vec![1, 4, 6],
    });
    let (event_tx, event_rx) = channel();
    let event_tx = std::sync::Mutex::new(event_tx);
    let waker = Arc::new(move |ev| {
        let _ = event_tx.lock().unwrap().send(ev);
    });
    let session = EmuSession::spawn(waker, move |mut endpoint| {
        let (mut shell, mut abi) = Shell::boot(
            &k,
            false,
            endpoint.pad(),
            endpoint.port_mask(),
            endpoint.rumble(),
        );
        let ready = shell.ready_info(&k);
        endpoint.announce_ready(ready);
        super::run_play_script_paced(&mut *shell, &endpoint);
        shell.drain_final_reports(&endpoint);
        let path = shell.exit_path;
        super::prepare_clean_exit(&mut shell, path, &mut abi);
        ExitReport {
            exit_code: shell.exit_code,
            observed_plan_updated: false,
            guest_crash: shell.guest_crash.take(),
            perf_summary: shell.session_perf.summary(),
        }
    })
    .unwrap();
    let _ready = session.wait_ready().unwrap();
    let mut ui = super::UiState {
        overlay_active: false,
        surface_occluded: false,
        window_minimized: false,
        window_focused: true,
        window_open: true,
        occlusion_epoch: 0,
    };
    assert!(session.send(EmuCommand::Ui(ui)).is_ok());
    assert!(session
        .send(EmuCommand::Start {
            worker_presentation: false,
            gpu_backend: if native { "metal" } else { "dx12" },
            gpu_adapter: Some("Synthetic Test Adapter".to_owned()),
        })
        .is_ok());

    let mut presented = 0u64;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < deadline, "play-script scene timed out");
        match event_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(SessionEvent::FrameReady) => {
                if let Some(frame) = session.take_frame() {
                    presented += 1;
                    let now = Instant::now();
                    let _ = session.send(EmuCommand::Presented(super::PresentReport {
                        seq: frame.seq,
                        record: Some(frame.record),
                        started: now,
                        ended: now,
                        result: super::PresentResult::Submitted {
                            before_reconfigure: false,
                        },
                        overlay_open_before: false,
                        overlay_open_after: false,
                        overlay_active_after: false,
                        #[cfg(feature = "field-costs")]
                        costs: None,
                        stage_sha256: None,
                    }));
                    if presented == 2 && (occlude_mid_run || minimize_mid_run || unfocus_mid_run) {
                        if occlude_mid_run {
                            ui.surface_occluded = true;
                            ui.occlusion_epoch += 1;
                        }
                        if minimize_mid_run {
                            ui.window_minimized = true;
                        }
                        if unfocus_mid_run {
                            ui.window_focused = false;
                        }
                        let _ = session.send(EmuCommand::Ui(ui));
                    } else if presented == 3 && unfocus_mid_run && !ui.window_focused {
                        // Restore focus after one unfocused frame: the earlier
                        // background focus loss must remain latched false.
                        ui.window_focused = true;
                        let _ = session.send(EmuCommand::Ui(ui));
                    }
                }
            }
            Ok(SessionEvent::Exited) => break,
            Ok(SessionEvent::Ready | SessionEvent::Stays) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let exit_report = session.join().expect("play-script emu thread joined cleanly");
    assert_eq!(exit_report.exit_code, None);
}

#[test]
fn play_script_replays_field_indexed_inputs_and_emits_full_real_play_report() {
    let run_once = |scene: &str, script_json: &str| -> (crate::play_script::PlayReport, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (rom, _) = controller_polling_rom();
        std::fs::write(dir.path().join("game.z64"), &rom).unwrap();
        std::fs::write(dir.path().join("save-type"), "sram").unwrap();
        std::fs::write(dir.path().join("script.play.json"), script_json).unwrap();
        let _forks = crate::hold_test_forks();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "game::test_game::child",
                "--ignored",
                "--nocapture",
            ])
            .env(SCENE, scene)
            .env(FOLDER, dir.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "play-script scene {scene} failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let report_path = dir.path().join("report.json");
        let report: crate::play_script::PlayReport =
            serde_json::from_slice(&std::fs::read(&report_path).unwrap()).unwrap();
        // Play-script runs must use in-memory isolated saves (no on-disk save created).
        let saves_dir = knobs(dir.path()).profile_paths().saves_dir().to_path_buf();
        assert!(
            !saves_dir.exists(),
            "play-script replay must not create player saves on disk: {}",
            saves_dir.display()
        );
        (report, saves_dir)
    };

    // Compact holds script: neutral on fields 0..3, A+stick on fields 3..6.
    let holds_script = serde_json::json!({
        "fields": 8,
        "holds": [
            {"from": 3, "to": 6, "buttons": 0x8000, "stick": [42, -17]}
        ],
        "pin_fields": [1, 4]
    })
    .to_string();

    // 1. Visible native run (twice to verify deterministic pin hashes + play-window split).
    let (native_a, _) = run_once("play script visible native", &holds_script);
    let (native_b, _) = run_once("play script visible native", &holds_script);
    assert_eq!(native_a.schema, crate::play_script::PLAY_REPORT_SCHEMA_V1);
    assert_eq!(native_a.outcome, "completed");
    assert_eq!(native_a.target_fields, 6);
    assert_eq!(native_a.play_start_field, 4);
    assert_eq!(native_a.play_end_field, 6);
    assert_eq!(native_a.fields_run, 6);
    assert_eq!(native_a.engine_mode, "native");
    assert_eq!(native_a.gpu_backend, "metal");
    assert!(native_a.window_visible_all_seconds);
    assert_eq!(native_a.occluded_fields, 0);
    assert_eq!(native_a.occlusion_transitions, 0);
    assert_eq!(native_a.unfocused_fields, 0);
    assert_eq!(native_a.focus_loss_transitions, 0);
    assert!(native_a.submitted_presents >= 1);
    assert!(native_a.unique_presents <= native_a.submitted_presents);
    assert!(
        native_a.unique_presents >= 2,
        "field-indexed input hold must change pixel 0 across fields (unique_presents={})",
        native_a.unique_presents
    );
    assert!(native_a.native_instructions > 0);
    assert!(native_a.play_native_instructions > 0);
    assert!(
        native_a.play_native_instructions < native_a.native_instructions,
        "play-window native count ({}) must exclude pre-window boot fields (total={})",
        native_a.play_native_instructions,
        native_a.native_instructions
    );
    assert!(native_a.play_native_share > 0.0);
    assert!(native_a.non_idle_native_share > 0.0);
    assert!(
        native_a.emulation_cpu_ms.is_some(),
        "Unix/Windows must emit emulation_cpu_ms"
    );
    assert_eq!(native_a.pin_hashes, native_b.pin_hashes);
    assert_eq!(native_a.hd_pin_hashes, native_b.hd_pin_hashes);
    assert_ne!(
        native_a.pin_hashes.get("1"),
        native_a.pin_hashes.get("4"),
        "neutral field 1 and button-held field 4 must produce distinct deterministic picture hashes"
    );
    assert!(native_a.pin_hashes.get("6").and_then(|v| v.as_ref()).is_some());

    // 2. Visible dynamic run: deterministic pin hashes match native, native_instructions = 0.
    let (visible_dyn, _) = run_once("play script visible dynamic", &holds_script);
    assert_eq!(visible_dyn.outcome, "completed");
    assert_eq!(visible_dyn.engine_mode, "dynamic");
    assert_eq!(visible_dyn.gpu_backend, "dx12");
    assert_eq!(visible_dyn.native_instructions, 0);
    assert_eq!(visible_dyn.play_native_instructions, 0);
    assert_eq!(visible_dyn.play_native_share, 0.0);
    assert!(visible_dyn.window_visible_all_seconds);
    assert!(visible_dyn.unique_presents <= visible_dyn.submitted_presents);
    assert_eq!(
        visible_dyn.pin_hashes, native_a.pin_hashes,
        "deterministic pin hashes must match between native and dynamic on visible runs"
    );

    // 3. Occluded dynamic run: flagged false AND does not count unsubmitted pictures after occlusion.
    let (occluded, _) = run_once("play script dynamic occluded", &holds_script);
    assert_eq!(occluded.outcome, "completed");
    assert_eq!(occluded.fields_run, 6);
    assert!(!occluded.window_visible_all_seconds);
    assert!(occluded.occluded_fields > 0);
    assert!(occluded.occlusion_transitions >= 1);
    assert!(occluded.unique_presents <= occluded.submitted_presents);
    assert_eq!(occluded.pin_hashes.get("1"), native_a.pin_hashes.get("1"));
    assert_eq!(
        occluded.pin_hashes.get("6").and_then(|v| v.as_ref()),
        None,
        "occluded unsubmitted field 6 must not fabricate a pin hash"
    );

    // 4. Minimized dynamic run (Windows Resized(0x0) / is_minimized path): flagged false.
    let (minimized, _) = run_once("play script dynamic minimized", &holds_script);
    assert_eq!(minimized.outcome, "completed");
    assert!(!minimized.window_visible_all_seconds);
    assert!(minimized.occluded_fields > 0);

    // 5. Unfocused dynamic run (brief background switch with zero occlusion): latched false!
    let (unfocused, _) = run_once("play script dynamic unfocused", &holds_script);
    assert_eq!(unfocused.outcome, "completed");
    assert!(!unfocused.window_visible_all_seconds);
    assert_eq!(unfocused.occluded_fields, 0);
    assert_eq!(unfocused.occlusion_transitions, 0);
    assert!(unfocused.focus_loss_transitions >= 1);
}
