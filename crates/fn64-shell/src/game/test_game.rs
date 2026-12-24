//! Made-up cartridges that the real [`super::Shell`] boots in a test.
//!
//! One process may publish one ROM image, so each game runs in a child of the
//! test binary: a test calls [`Game::play`], which starts [`child`] again with
//! the scene to run there.

use super::{
    trial, BootedShell, ControllerPortMask, EmuCommand, EmuSession, Endpoint, ExitReport,
    FramePayload, PadLatch, ReadyInfo, RumbleLatch, Shell,
};
use crate::aot_trial::Progress;
use crate::cli::{Knobs, RenderBackendKind};
use crate::controller_pak::tests::unsaved_pak;
use crate::emulation_session::{run_paced, Flow, PacedEmulator, Schedule, SessionEvent};
use crate::native_program::{self, NativeCode};
use crate::native_start::{self, EarlyPlay};
use fn64_cpu_runtime::{BankId, BlockExit, BlockRun, CodeBank, GuestPc, ProgramArtifactIdentity};
use fn64_session::{DiscoverOptions, GeneratedProgram, PreparedRom, SessionError};
use sha2::Digest as _;
use std::path::Path;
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
    /// Stores eight pixels in the cartridge's SRAM.
    saves: bool,
}

const RED: u16 = 0xf801;
const GAME: Game = Game {
    colour: RED,
    spot: None,
    saves: false,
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
        if self.saves {
            store(&mut code, 0xa460_0000, FRAMEBUFFER & 0x1fff_ffff);
            store(&mut code, 0xa460_0004, 0x0800_0000);
            store(&mut code, 0xa460_0008, 15);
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
        std::fs::write(dir.path().join("game.z64"), self.rom()).unwrap();
        let _forks = crate::hold_test_forks();
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "game::test_game::child",
                "--ignored",
                "--nocapture",
            ])
            .env(SCENE, scene)
            .env(FOLDER, dir.path())
            .output()
            .unwrap()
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
    knobs
}

#[test]
#[ignore = "the process other tests start with a scene"]
fn child() {
    let Ok(scene) = std::env::var(SCENE) else {
        return;
    };
    let dir = std::path::PathBuf::from(std::env::var_os(FOLDER).unwrap());
    let knobs = knobs(&dir);
    match scene.as_str() {
        "trial" => trial::play(&knobs, 20),
        "native trial" => {
            install_native(native_build().rom_digest);
            trial::play(&knobs, 20);
        }
        "trial of another game's build" => {
            install_native([0; 32]);
            trial::play(&knobs, 20);
        }
        "early play" => early_play(&knobs),
        "pak" => leave_during_a_pak_write(knobs),
        "leave" => leave(knobs),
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
        self.shell.command(endpoint, command)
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

const LEAVE: EmuCommand = EmuCommand::Leave {
    path: "restart-engine",
};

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
        let mut game = Observed {
            shell,
            pumps: 0,
            before: move |pump| {
                seen.store(pump, Ordering::SeqCst);
                if pump == 3 {
                    in_field.send(()).unwrap();
                    was_asked.recv().unwrap();
                    // Another program's file: the next flush leaves it alone.
                    std::fs::write(&path, "in the way").unwrap();
                    fn64_abi::attach_controller_pak(0, unsaved_pak(7));
                }
            },
        };
        run_paced(&mut game, &endpoint);
        ExitReport { exit_code: None }
    })
    .unwrap();

    field_runs.recv().unwrap();
    assert!(session.send(LEAVE).is_ok());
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

    assert!(session.send(LEAVE).is_ok());
    assert_eq!(answer(&events), SessionEvent::Exited, "asked again");
    assert!(session.join().is_ok());
    println!("STAYED, THEN LEFT");
}

/// The window asks a game that has played a few fields to end, and asks again
/// if it does not.
fn leave(knobs: Knobs) {
    let (event, events) = channel();
    let event = std::sync::Mutex::new(event);
    let waker = move |said| {
        let _ = event.lock().unwrap().send(said);
    };
    let (played, has_played) = channel();
    let session = EmuSession::spawn(Arc::new(waker), move |endpoint| {
        let (shell, _abi) = boot(&knobs);
        // It saves right after it has switched the picture on.
        let mut waiting = Some(played);
        let before = move |_| {
            if fn64_abi::device_trace_summary().vi_interrupts >= 3 {
                if let Some(played) = waiting.take() {
                    played.send(()).unwrap();
                }
            }
        };
        let mut game = Observed {
            shell,
            pumps: 0,
            before,
        };
        run_paced(&mut game, &endpoint);
        ExitReport { exit_code: None }
    })
    .unwrap();
    has_played.recv().unwrap();
    let mut answers = 0;
    loop {
        assert!(session.send(LEAVE).is_ok());
        answers += 1;
        if answer(&events) == SessionEvent::Exited {
            break;
        }
    }
    assert!(session.join().is_ok());
    println!("LEFT AFTER {answers}");
}

/// Plays until this start counts as a good one, which is after three fields.
fn early_play(knobs: &Knobs) {
    let game = knobs.profile_dir.as_ref().unwrap().join("build");
    std::fs::create_dir_all(&game).unwrap();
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
        println!("GOOD START AFTER {}", fields());
        std::process::exit(0);
    });
    session.unwrap().wait_ready();
    panic!("the game ended early");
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

#[test]
fn leaving_takes_a_second_ask_only_if_it_loses_the_cartridge_save() {
    let saving = Game {
        saves: true,
        ..GAME
    };
    for (what, game, usable, asks) in [
        ("saved to its file", saving, true, 1),
        ("saved in memory", saving, false, 2),
        ("in memory, nothing saved", GAME, false, 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let file = game.save_file(&dir);
        if !usable {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "of another device").unwrap();
        }
        let output = game.play_in(&dir, "leave");
        let said = String::from_utf8_lossy(&output.stdout);
        let left = format!("LEFT AFTER {asks}\n");
        assert!(said.contains(&left), "{what}: {output:?}");
        let held = std::fs::read(&file).unwrap();
        if usable {
            assert_eq!(held[..16], RED.to_be_bytes().repeat(8), "{what}");
        } else {
            assert_eq!(held, b"of another device", "{what}");
        }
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
            saves: false,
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
