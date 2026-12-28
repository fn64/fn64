//! Four apps in one relay room, each running a real `fn64` process.
//!
//! ```sh
//! cargo build --release -p fn64-shell
//! cargo run --release -p fn64-net --example room_soak -- \
//!     --fn64 target/release/fn64 --rom <path> --fields 1800
//! ```
//!
//! Every runner opens its window, muted, and plays the soak's fixed input on
//! its own port. `--kill-after SECS` kills the third member's runner. Passes
//! only if every remaining runner finished all its fields and exited cleanly,
//! which its own soak mode allows only once every committed digest matched.

use clap::Parser;
use fn64_net::room::{
    BootSave, GameHost, GameRef, GameTitle, Hex, Invite, MatchOutcome, MatchPhase, RomStatus,
    RoomClient, RoomCommand, RoomConfig, RoomTarget, RunnerSpec,
};
use fn64_relay_local::{FaultProfile, FaultProxy, LocalRelayServer, RelayConfig};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Parser)]
struct Cli {
    #[arg(long)]
    fn64: PathBuf,
    #[arg(long)]
    rom: PathBuf,
    #[arg(long, default_value_t = 1800)]
    fields: u64,
    #[arg(long, default_value_t = 4, value_parser = clap::value_parser!(u8).range(2..=4))]
    members: u8,
    /// One-way delay between two members.
    #[arg(long, default_value_t = 30)]
    latency_ms: u64,
    #[arg(long, value_name = "SECS")]
    kill_after: Option<u64>,
    /// Launch `--fn64` without `--no-native` so a cold Static AOT binary runs natively.
    #[arg(long)]
    native: bool,
}

struct Fn64 {
    fn64: PathBuf,
    rom: PathBuf,
    fields: u64,
    native: bool,
    profile: PathBuf,
    runner: Arc<Mutex<Option<u32>>>,
}

impl GameHost for Fn64 {
    fn boot_saves(&mut self, _rom_sha256: [u8; 32]) -> std::io::Result<Vec<BootSave>> {
        Ok(Vec::new())
    }

    fn launch(&mut self, spec: &RunnerSpec) -> std::io::Result<Child> {
        std::fs::create_dir_all(&self.profile)?;
        let log = std::fs::File::create(self.profile.join("runner.log"))?;
        let mut cmd = Command::new(&self.fn64);
        cmd.arg("--rom")
            .arg(&self.rom)
            .arg("--profile-dir")
            .arg(&self.profile)
            .arg("--no-audio");
        if !self.native {
            cmd.arg("--no-native");
        }
        let child = cmd
            .args(["--netplay-soak-fields", &self.fields.to_string()])
            .args(spec.netplay_args())
            .stdout(log.try_clone()?)
            .stderr(Stdio::from(log))
            .spawn()?;
        *self.runner.lock().unwrap() = Some(child.id());
        Ok(child)
    }
}

/// The runner's own report, once it has exited.
fn report(profile: &Path) -> Option<String> {
    let log = std::fs::read(profile.join("runner.log")).ok()?;
    String::from_utf8_lossy(&log)
        .lines()
        .find(|line| line.starts_with("[fn64-netplay] role="))
        .map(str::to_owned)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let image = std::fs::read(&cli.rom).expect("read the ROM");
    assert_eq!(image[..4], [0x80, 0x37, 0x12, 0x40], "use a .z64 ROM");
    let rom_sha256: [u8; 32] = sha2::Digest::finalize(sha2::Digest::chain_update(
        <sha2::Sha256 as sha2::Digest>::new(),
        &image,
    ))
    .into();

    let relay =
        LocalRelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let profile = FaultProfile {
        base_delay_ms: cli.latency_ms / 2,
        jitter_ms: 5,
        ..FaultProfile::default()
    };
    let proxy = FaultProxy::start(relay.local_addr(), profile).unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let mut rooms = Vec::new();
    let mut runners = Vec::new();
    let mut profiles = Vec::new();
    let wait = |what: &str, limit: Duration, done: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + limit;
        while !done() {
            if Instant::now() >= deadline {
                println!("timed out: {what}");
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    };
    for id in 0..cli.members {
        let target = match rooms.first() {
            None => RoomTarget::Create {
                private: true,
                public_listing: None,
            },
            Some(host) => {
                let host: &RoomClient = host;
                RoomTarget::Join(Invite::parse(&host.view().invite).unwrap())
            }
        };
        let runner = Arc::new(Mutex::new(None));
        let home = scratch.path().join(id.to_string());
        let games = Fn64 {
            fn64: std::path::absolute(&cli.fn64).unwrap(),
            rom: std::path::absolute(&cli.rom).unwrap(),
            fields: cli.fields,
            native: cli.native,
            profile: home.clone(),
            runner: Arc::clone(&runner),
        };
        let config = RoomConfig {
            relay_url: proxy.ws_base_url(),
            target,
            name: None,
        };
        rooms.push(RoomClient::open(config, Box::new(games), || {}).unwrap());
        runners.push(runner);
        profiles.push(home);
        let joined = usize::from(id) + 1;
        assert!(wait("join", Duration::from_secs(10), &mut || {
            rooms.iter().all(|room| room.view().members.len() == joined)
        }));
    }
    rooms[0].command(RoomCommand::SelectGame(GameRef {
        rom_sha256: Hex(rom_sha256),
        title: GameTitle::new("Soak").unwrap(),
        game_code: Hex([0; 4]),
    }));
    wait("game", Duration::from_secs(10), &mut || {
        rooms.iter().all(|room| room.view().game.is_some())
    });
    for room in &rooms {
        room.set_rom_status(rom_sha256, RomStatus::HasGame);
    }
    wait("ready", Duration::from_secs(10), &mut || {
        let view = rooms[0].view();
        view.start_block.is_none() && view.members[1..].iter().all(|m| m.ping_ms.is_some())
    });
    rooms[0].command(RoomCommand::StartMatch);
    let started = wait("start", Duration::from_secs(120), &mut || {
        let view = rooms[0].view();
        view.phase == MatchPhase::Playing || view.outcome.is_some()
    });
    let view = rooms[0].view();
    println!(
        "phase={:?} outcome={:?} link={:?}",
        view.phase, view.outcome, view.link
    );
    if !started || view.phase != MatchPhase::Playing {
        return ExitCode::FAILURE;
    }
    let began = Instant::now();
    let mut killed = None;
    if let Some(seconds) = cli.kill_after {
        std::thread::sleep(Duration::from_secs(seconds));
        let victim = usize::from(cli.members) / 2;
        let pid = runners[victim].lock().unwrap().unwrap().to_string();
        assert!(
            Command::new("kill")
                .args(["-9", &pid])
                .status()
                .unwrap()
                .success()
        );
        killed = Some(victim);
    }
    // 25 fields a second is under half speed; slower is a failure to report.
    let limit = Duration::from_secs(60 + cli.fields / 25);
    let finished = wait("finish", limit, &mut || {
        rooms.iter().all(|room| {
            let view = room.view();
            matches!(view.phase, MatchPhase::Lobby)
        })
    });
    let mut passed = finished;
    let mut committed = Vec::new();
    for (id, home) in profiles.iter().enumerate() {
        let report = report(home);
        println!("member {id}: {}", report.as_deref().unwrap_or("no report"));
        if killed == Some(id) {
            continue;
        }
        let field = |name: &str| {
            let report = report.as_deref()?;
            let value = report.split(' ').find_map(|part| part.strip_prefix(name))?;
            Some(value.to_owned())
        };
        passed &= report.is_some() && field("committed=") == field("matched=");
        committed.push((field("committed="), field("last_digest=")));
    }
    passed &= committed.iter().all(|result| *result == committed[0]);
    for room in &rooms {
        let view = room.view();
        let desync = matches!(view.outcome, Some(MatchOutcome::Desync { .. }));
        passed &= view.members.len() == rooms.len() && !desync;
    }
    println!(
        "seconds={:.1} {}",
        began.elapsed().as_secs_f64(),
        if passed { "PASS" } else { "FAIL" }
    );
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
