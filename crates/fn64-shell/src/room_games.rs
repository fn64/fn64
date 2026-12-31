//! The app's games as a room sees them: finding the room's game in the local
//! library, and running it as a supervised child process.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Read};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use fn64_net::room::{
    BootSave, GameHost, GameRef, GameTitle, Hex, MemberId, RomStatus, RunnerSpec, SaveKind,
};

use crate::cli::ConfigLocation;
use crate::profile_paths::ProfilePaths;
use crate::room_ui::RelayLatencyPreflight;
use crate::save_file::{mounted_image, resolved_chip, SavePaths};
use crate::save_lock::{in_use, IN_USE};
use crate::user_profiles::UserProfileStore;

/// Parse a `ws://` or `wss://` relay URL into `(host, port)` without
/// transmitting any game data.
pub fn parse_relay_host_port(url: &str) -> Result<(String, u16), String> {
    let trimmed = url.trim();
    let (default_port, rest) = if let Some(rest) = trimmed.strip_prefix("ws://") {
        (80u16, rest)
    } else if let Some(rest) = trimmed.strip_prefix("wss://") {
        (443u16, rest)
    } else {
        return Err("expected ws:// or wss:// scheme".to_owned());
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err("missing host name".to_owned());
    }
    if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, tail) = bracketed
            .split_once(']')
            .ok_or_else(|| "unterminated IPv6 host bracket".to_owned())?;
        if host.is_empty() {
            return Err("empty IPv6 host".to_owned());
        }
        if tail.is_empty() {
            return Ok((host.to_owned(), default_port));
        }
        let port_str = tail
            .strip_prefix(':')
            .ok_or_else(|| "unexpected characters after IPv6 host".to_owned())?;
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port `{port_str}`"))?;
        return Ok((host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port_str)) if !host.is_empty() => {
            let port = port_str
                .parse::<u16>()
                .map_err(|_| format!("invalid port `{port_str}`"))?;
            Ok((host.to_owned(), port))
        }
        _ => Ok((authority.to_owned(), default_port)),
    }
}

/// Probe TCP reachability and handshake RTT to a netplay relay endpoint off the
/// UI thread with a strict timeout. Never transmits ROM bytes or room secrets.
pub fn probe_relay_endpoint(relay_url: &str, timeout: Duration) -> RelayLatencyPreflight {
    let (host, port) = match parse_relay_host_port(relay_url) {
        Ok(pair) => pair,
        Err(error) => {
            return RelayLatencyPreflight::InvalidUrl {
                raw: relay_url.to_owned(),
                error,
            };
        }
    };
    let endpoint = format!("{host}:{port}");
    let addrs: Vec<_> = match (host.as_str(), port).to_socket_addrs() {
        Ok(iter) => iter.collect(),
        Err(error) => {
            return RelayLatencyPreflight::Unreachable {
                endpoint,
                error: error.to_string(),
            };
        }
    };
    if addrs.is_empty() {
        return RelayLatencyPreflight::Unreachable {
            endpoint,
            error: "DNS returned no addresses".to_owned(),
        };
    }
    let start = Instant::now();
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                drop(stream);
                let rtt_ms = start.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                return RelayLatencyPreflight::Reachable {
                    endpoint,
                    relay_rtt_ms: rtt_ms,
                    slowest_peer_ping_ms: None,
                };
            }
            Err(error) => last_err = Some(error.to_string()),
        }
    }
    RelayLatencyPreflight::Unreachable {
        endpoint,
        error: last_err.unwrap_or_else(|| "connection refused".to_owned()),
    }
}

/// Where the games this app has identified live, by normalized SHA-256.
#[derive(Clone, Default)]
pub struct KnownGames(Arc<Mutex<BTreeMap<[u8; 32], PathBuf>>>);

impl KnownGames {
    fn insert(&self, sha256: [u8; 32], rom: PathBuf) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(sha256, rom);
    }

    fn get(&self, sha256: &[u8; 32]) -> io::Result<PathBuf> {
        let games = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        games.get(sha256).cloned().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "this game is not in your library")
        })
    }
}

fn identity(rom: &Path) -> Result<([u8; 32], [u8; 4]), String> {
    let fp = fn64_rom_intake::fingerprint_rom_file(rom, || false)
        .map_err(|error| error.to_string())?
        .expect("uncancelled");
    Ok((
        fn64_net::parse_hex(&fp.sha256).expect("canonical SHA-256"),
        fp.header[0x3b..0x3f].try_into().unwrap(),
    ))
}

/// Header bytes 0x3B..0x3F of a ROM in any of its three byte orders.
fn game_code(rom: &Path) -> Option<[u8; 4]> {
    let mut header = [0; 0x40];
    std::fs::File::open(rom)
        .ok()?
        .read_exact(&mut header)
        .ok()?;
    match header[..4] {
        [0x80, 0x37, 0x12, 0x40] => {}
        [0x37, 0x80, 0x40, 0x12] => header.chunks_mut(2).for_each(<[u8]>::reverse),
        [0x40, 0x12, 0x37, 0x80] => header.chunks_mut(4).for_each(<[u8]>::reverse),
        _ => return None,
    }
    header[0x3B..0x3F].try_into().ok()
}

/// Identify a ROM to host. Slow: hashes the whole file.
pub fn identify(rom: &Path, title: &str, known: &KnownGames) -> Result<GameRef, String> {
    let (sha256, game_code) = identity(rom)?;
    known.insert(sha256, rom.to_owned());
    Ok(GameRef {
        rom_sha256: Hex(sha256),
        title: GameTitle::new(title)
            .unwrap_or_else(|| GameTitle::new("Untitled game").expect("printable")),
        game_code: Hex(game_code),
    })
}

/// Look for the room's game among `roms`. Slow: hashes every candidate, which
/// the header narrows to versions of the same game.
pub fn find(game: &GameRef, roms: &[PathBuf], known: &KnownGames) -> RomStatus {
    let mut status = RomStatus::MissingGame;
    for rom in roms {
        if !crate::rom_shelf::is_zip(rom)
            && game_code(rom)
                .is_some_and(|code| code != game.game_code.0 && !game.same_family(code))
        {
            continue;
        }
        let Ok((sha256, code)) = identity(rom) else {
            continue;
        };
        let same_family = game.same_family(code);
        if !same_family && code != game.game_code.0 {
            continue;
        }
        if sha256 == game.rom_sha256.0 {
            known.insert(game.rom_sha256.0, rom.clone());
            return RomStatus::HasGame;
        }
        if same_family {
            status = RomStatus::DifferentVersion;
        }
    }
    status
}

/// Launches runners from this app's own executable.
pub struct ShellGames {
    player_id: String,
    paths: ProfilePaths,
    config: ConfigLocation,
    known: KnownGames,
    /// The running guest match's throwaway profile.
    match_dir: Option<PathBuf>,
}

impl ShellGames {
    pub fn new(
        players: &UserProfileStore,
        config: ConfigLocation,
        known: KnownGames,
    ) -> io::Result<Self> {
        // Another window can change the active player between sharing saves
        // and launching. Pin both the runner and boot saves to this room.
        Ok(Self {
            player_id: players.active_profile().id.clone(),
            paths: players.active_paths()?,
            config,
            known,
            match_dir: None,
        })
    }

    fn prepare_runner(&mut self, own: &[OsString], spec: &RunnerSpec) -> io::Result<Vec<OsString>> {
        let rom = self.known.get(&spec.plan.rom_sha256.0)?;
        // The host plays from its own profile, so its progress is kept.
        if spec.me == MemberId::HOST {
            let save = save_file(&self.paths, &spec.plan.rom_sha256.0, SaveKind::Cartridge);
            if in_use(&save) {
                return Err(io::Error::other(IN_USE));
            }
            let args = crate::relaunch::with_player_id(own, &self.player_id);
            Ok(runner_args(&args, &rom, None, spec))
        } else {
            let dir = self.prepare_match_dir(spec)?;
            let args = crate::relaunch::without_option(own, "--player-id");
            Ok(runner_args(&args, &rom, Some(&dir), spec))
        }
    }

    fn controller_pak_is_on(&self, rom_sha256: &[u8; 32]) -> io::Result<bool> {
        let saved = self
            .config
            .saved_game_setting(&fn64_net::hex(rom_sha256), "controller-pak")?;
        Ok(saved == Some(toml::Value::Boolean(true)))
    }

    /// A guest plays from the host's save in a profile of its own, so its own
    /// saves are neither read nor written. Its settings come along.
    fn prepare_match_dir(&mut self, spec: &RunnerSpec) -> io::Result<PathBuf> {
        let dir = self
            .paths
            .saves_dir()
            .with_file_name("netplay-match")
            .join(fn64_net::hex(&spec.plan.id.0));
        self.match_dir = Some(dir.clone());
        let profile = ProfilePaths::resolve(Some(&dir));
        let config = profile.config_dir().expect("isolated profiles have one");
        std::fs::create_dir_all(config)?;
        std::fs::create_dir_all(profile.saves_dir())?;
        if let Some(own) = self.paths.config_dir() {
            for file in ["fn64.toml", "video.toml", "input.toml"] {
                match std::fs::copy(own.join(file), config.join(file)) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
            }
        }
        for save in &spec.saves {
            let path = save_file(&profile, &spec.plan.rom_sha256.0, save.kind);
            std::fs::write(path, save.bytes())?;
        }
        Ok(dir)
    }
}

fn save_file(paths: &ProfilePaths, rom_sha256: &[u8; 32], kind: SaveKind) -> PathBuf {
    let saves = SavePaths::new(paths.saves_dir(), &fn64_net::hex(rom_sha256));
    match kind {
        SaveKind::Cartridge => saves.cartridge,
        SaveKind::ControllerPak => saves.pak(1),
    }
}

/// Return the host-independent cold Static AOT key for `rom_sha256` if this
/// profile has an intact, trial-passed cold build (without `PlayObserved` pages).
pub fn cold_aot_key(paths: &ProfilePaths, rom_sha256: &[u8; 32]) -> Option<[u8; 32]> {
    crate::aot_manager::cold_aot_build(paths, &fn64_net::hex(rom_sha256)).map(|build| build.key)
}

/// This process's arguments, turned into a runner's.
fn runner_args(
    own: &[OsString],
    rom: &Path,
    match_dir: Option<&Path>,
    spec: &RunnerSpec,
) -> Vec<OsString> {
    let mut args = crate::relaunch::build_relaunch_argv(own, Some(rom));
    args.drain(..args.len().min(1));
    // Soft-patched launches are offline-only until M2 online patch identities exist;
    // suppress both CLI `--patch` and any `patch` configured in `fn64.toml`.
    args = crate::relaunch::with_no_patch_flag(args);
    if let Some(dir) = match_dir {
        args = crate::relaunch::without_option(&args, "--profile-dir");
        args.extend(["--profile-dir".into(), dir.into()]);
    } else {
        // The host's own saves folder may be on a disk that went away.
        args = crate::relaunch::with_players_game_flag(args);
    }
    // Online rooms forbid local memory rules and mod profiles, including any
    // configured in `fn64.toml`. Cold Static AOT runs only when every peer
    // negotiated an identical cold-AOT key (`spec.plan.cold_aot.is_some()`);
    // otherwise all peers run Dynamic via `--no-native`.
    args = crate::relaunch::without_memory_rules(args);
    args = crate::relaunch::without_mod_profile(args);
    args = crate::relaunch::without_option(&args, crate::relaunch::HOME_EXE_FLAG);
    if spec.plan.cold_aot.is_none() {
        args.push("--no-native".into());
    }
    args.extend(spec.netplay_args().into_iter().map(OsString::from));
    args
}

impl GameHost for ShellGames {
    fn boot_saves(&mut self, rom_sha256: [u8; 32]) -> io::Result<Vec<BootSave>> {
        let rom = self.known.get(&rom_sha256)?;
        let sha = fn64_net::hex(&rom_sha256);
        let paths = SavePaths::new(self.paths.saves_dir(), &sha);
        let mut saves = Vec::new();
        let mut share = |kind, bytes: Vec<u8>| -> io::Result<()> {
            let len = bytes.len();
            saves.push(BootSave::new(kind, bytes).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("a {len}-byte save cannot be shared"),
                )
            })?);
            Ok(())
        };
        if paths.cartridge.try_exists()? {
            let chip = resolved_chip(&self.config, &sha, || {
                let image = fn64_rom_intake::ingest_rom_file(&rom).map_err(io::Error::other)?;
                if image.sha256 != sha {
                    return Err(io::Error::other("room ROM changed since identification"));
                }
                Ok(image.bytes)
            })?;
            if let Some(device) = chip.save_type() {
                if let Some(bytes) = mounted_image(std::fs::File::open(&paths.cartridge), device)? {
                    share(SaveKind::Cartridge, bytes)?;
                }
            }
        }
        if self.controller_pak_is_on(&rom_sha256)? {
            let path = paths.pak(1);
            if path.try_exists()? {
                let dir = fn64_boot_harness::pinned_dir::PinnedDir::open(self.paths.saves_dir())?;
                if let Some((bytes, _)) = dir.read(
                    path.file_name().unwrap(),
                    fn64_boot_harness::pinned_dir::Access::Read,
                )? {
                    fn64_runtime::ControllerPak::from_raw_image(bytes.clone().into_boxed_slice())
                        .map_err(|_| io::Error::other("invalid Controller Pak image"))?;
                    share(SaveKind::ControllerPak, bytes)?;
                }
            }
        }
        Ok(saves)
    }

    fn launch(&mut self, spec: &RunnerSpec) -> io::Result<Child> {
        let own: Vec<OsString> = std::env::args_os().collect();
        let args = self.prepare_runner(&own, spec)?;
        let executable = if let Some(expected_key) = spec.plan.cold_aot {
            let rom_sha = fn64_net::hex(&spec.plan.rom_sha256.0);
            let build = crate::aot_manager::cold_aot_build(&self.paths, &rom_sha).ok_or_else(
                || {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "negotiated cold Static AOT build is no longer available",
                    )
                },
            )?;
            if build.key != expected_key.0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "local cold Static AOT build changed since room negotiation",
                ));
            }
            build.executable
        } else {
            std::env::current_exe()?
        };
        crate::relaunch::child_command(&executable, &args).spawn()
    }

    fn runner_exited(&mut self) {
        if let Some(dir) = self.match_dir.take() {
            if let Err(error) = std::fs::remove_dir_all(&dir) {
                eprintln!("[fn64-shell] cannot remove {}: {error}", dir.display());
            }
        }
    }
}

impl Drop for ShellGames {
    fn drop(&mut self) {
        self.runner_exited();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fn64_net::room::{MatchPlan, MatchPlayer, Seat};

    fn shell_games(paths: ProfilePaths, known: KnownGames) -> ShellGames {
        let profile = paths.config_dir().unwrap().parent().unwrap().to_owned();
        let knobs = crate::cli::Knobs {
            profile_dir: Some(profile),
            ..crate::cli::Knobs::default()
        };
        let players = UserProfileStore::load(&paths.household()).unwrap();
        ShellGames::new(&players, knobs.config_location(), known).unwrap()
    }

    fn write_rom(dir: &Path, name: &str, code: &[u8; 4], fill: u8) -> PathBuf {
        let mut image = vec![fill; 0x1000];
        image[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        image[0x3B..0x3F].copy_from_slice(code);
        if name.ends_with(".v64") {
            image.chunks_mut(2).for_each(<[u8]>::reverse);
        } else if name.ends_with(".n64") {
            image.chunks_mut(4).for_each(<[u8]>::reverse);
        }
        let path = dir.join(name);
        std::fs::write(&path, image).unwrap();
        path
    }

    fn spec(me: u8, saves: Vec<BootSave>, rom_sha256: [u8; 32]) -> RunnerSpec {
        RunnerSpec {
            plan: MatchPlan {
                id: Hex([0xAB; 16]),
                rom_sha256: Hex(rom_sha256),
                players: (0..2)
                    .map(|id| MatchPlayer {
                        id: MemberId(id),
                        seat: Seat::from_number(id + 1),
                    })
                    .collect(),
                delay: 3,
                saves: saves.iter().map(BootSave::reference).collect(),
                cold_aot: None,
            },
            me: MemberId(me),
            saves,
            peer: "127.0.0.1:7100".parse().unwrap(),
            room_link: "127.0.0.1:7200".parse().unwrap(),
        }
    }

    #[test]
    fn the_library_answers_has_differs_or_missing_in_any_byte_order() {
        let dir = tempfile::tempdir().unwrap();
        let known = KnownGames::default();
        let hosted = write_rom(dir.path(), "hosted.z64", b"T00A", 1);
        let game = identify(&hosted, "Hosted", &KnownGames::default()).unwrap();
        let swapped = write_rom(dir.path(), "swapped.v64", b"T00A", 1);
        let words = write_rom(dir.path(), "words.n64", b"T00A", 1);
        let region = write_rom(dir.path(), "region.z64", b"T00B", 2);
        let other = write_rom(dir.path(), "other.z64", b"T01A", 1);
        for same in [&swapped, &words] {
            let roms = [region.clone(), same.clone()];
            assert_eq!(find(&game, &roms, &known), RomStatus::HasGame);
            assert_eq!(known.get(&game.rom_sha256.0).unwrap(), *same);
        }
        assert_eq!(
            find(&game, &[other.clone(), region], &known),
            RomStatus::DifferentVersion
        );
        assert_eq!(find(&game, &[other], &known), RomStatus::MissingGame);
    }

    #[test]
    fn a_guest_boots_the_hosts_save_without_touching_its_own() {
        let home = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(home.path()));
        std::fs::create_dir_all(paths.saves_dir()).unwrap();
        std::fs::create_dir_all(paths.config_dir().unwrap()).unwrap();
        std::fs::write(paths.config_dir().unwrap().join("input.toml"), "x = 1").unwrap();
        let sha256 = [7; 32];
        let own = save_file(&paths, &sha256, SaveKind::Cartridge);
        std::fs::write(&own, [1; 512]).unwrap();

        let save = BootSave::new(SaveKind::Cartridge, vec![2; 512]).unwrap();
        let mut games = shell_games(paths, KnownGames::default());
        let dir = games
            .prepare_match_dir(&spec(1, vec![save], sha256))
            .unwrap();
        let profile = ProfilePaths::resolve(Some(&dir));
        let booted = save_file(&profile, &sha256, SaveKind::Cartridge);
        assert_eq!(std::fs::read(booted).unwrap(), [2; 512]);
        assert!(profile.input_toml_path().unwrap().exists());
        assert_eq!(std::fs::read(&own).unwrap(), [1; 512]);
        games.runner_exited();
        assert!(!dir.exists());
        assert_eq!(std::fs::read(&own).unwrap(), [1; 512]);
    }

    #[test]
    fn shared_save_resolution_matches_the_desktop_mount() {
        let home = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(home.path()));
        std::fs::create_dir_all(paths.saves_dir()).unwrap();
        let known = KnownGames::default();
        known.insert([7; 32], home.path().join("game.z64"));
        let mut games = shell_games(paths.clone(), known);
        assert!(games.boot_saves([8; 32]).is_err());
        assert_eq!(games.boot_saves([7; 32]).unwrap(), []);
        // A desktop runner never mounts a stem-keyed save.
        std::fs::write(paths.saves_dir().join("game.sav"), [3; 2048]).unwrap();
        assert!(games.boot_saves([7; 32]).unwrap().is_empty());
        let pak = save_file(&paths, &[7; 32], SaveKind::ControllerPak);
        std::fs::write(&pak, vec![4; 0x8000]).unwrap();
        let config = paths.config_dir().unwrap().join("fn64.toml");
        std::fs::create_dir_all(paths.config_dir().unwrap()).unwrap();
        let choose = |on: bool| {
            let game = fn64_net::hex(&[7; 32]);
            let text = format!(
                "[game.\"{game}\".settings]\nsave-type = \"eeprom16k\"\ncontroller-pak = {on}\n"
            );
            std::fs::write(&config, text).unwrap();
        };
        let kinds = |games: &mut ShellGames| -> Vec<_> {
            let saves = games.boot_saves([7; 32]).unwrap();
            saves
                .iter()
                .map(|save| (save.kind, save.bytes()[0]))
                .collect()
        };
        let cart = save_file(&paths, &[7; 32], SaveKind::Cartridge);
        choose(false);
        std::fs::write(&cart, [5; 512]).unwrap();
        assert!(games.boot_saves([7; 32]).is_err());
        std::fs::write(&cart, [3; 2048]).unwrap();
        use fn64_runtime::SaveStorage as _;
        let mut local =
            crate::cartridge_file::CartridgeFile::open(&cart, fn64_runtime::SaveType::Eeprom16k)
                .unwrap();
        assert_eq!(
            games.boot_saves([7; 32]).unwrap()[0].bytes(),
            local.snapshot_bytes()
        );
        std::fs::write(
            &config,
            format!(
                "[game.\"{}\".settings]\nsave-type = \"none\"\n",
                fn64_net::hex(&[7; 32])
            ),
        )
        .unwrap();
        assert!(games.boot_saves([7; 32]).unwrap().is_empty());
        choose(false);
        assert_eq!(kinds(&mut games), [(SaveKind::Cartridge, 3)]);
        choose(true);
        assert_eq!(
            kinds(&mut games),
            [(SaveKind::Cartridge, 3), (SaveKind::ControllerPak, 4)]
        );
        // A size no room can carry matters only once the pak is in the match.
        std::fs::write(&pak, vec![4; 0x10000]).unwrap();
        assert!(games.boot_saves([7; 32]).is_err());
        choose(false);
        assert_eq!(kinds(&mut games), [(SaveKind::Cartridge, 3)]);
        std::fs::write(&config, "not toml").unwrap();
        assert!(games.boot_saves([7; 32]).is_err());
        choose(false);
        let cartridge = save_file(&paths, &[7; 32], SaveKind::Cartridge);
        std::fs::write(cartridge, [5; 100]).unwrap();
        assert!(games.boot_saves([7; 32]).is_err());
    }

    #[test]
    fn the_host_starts_no_match_while_another_window_plays_the_game() {
        let home = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(home.path()));
        let known = KnownGames::default();
        known.insert([7; 32], home.path().join("game.z64"));
        let save = save_file(&paths, &[7; 32], SaveKind::Cartridge);
        let _lock = crate::save_lock::SaveLock::acquire(&save).unwrap();
        let refused = shell_games(paths, known).launch(&spec(0, vec![], [7; 32]));
        assert_eq!(refused.unwrap_err().to_string(), IN_USE);
    }

    #[test]
    fn non_primary_host_uses_the_shared_boot_save_and_guest_drops_the_player_id() {
        use clap::Parser as _;

        let home = tempfile::tempdir().unwrap();
        let primary = ProfilePaths::resolve(Some(home.path()));
        let mut players = UserProfileStore::load(&primary).unwrap();
        let id = players.create_profile("Alex", Default::default()).unwrap();
        players.switch_profile(&id).unwrap();
        let paths = players.active_paths().unwrap();
        let sha = [7; 32];
        let known = KnownGames::default();
        known.insert(sha, home.path().join("game.z64"));
        for (profile, byte) in [(&primary, 1), (&paths, 2)] {
            profile.create_saves_dir().unwrap();
            std::fs::write(save_file(profile, &sha, SaveKind::Cartridge), [byte; 512]).unwrap();
        }
        let mut games = shell_games(paths.clone(), known);
        std::fs::create_dir_all(paths.config_dir().unwrap()).unwrap();
        std::fs::write(
            paths.fn64_toml_path().unwrap(),
            format!(
                "[game.\"{}\".settings]\nsave-type = \"eeprom4k\"\n",
                fn64_net::hex(&sha)
            ),
        )
        .unwrap();
        let saves = games.boot_saves(sha).unwrap();
        assert_eq!(saves[0].bytes(), &[2; 512]);
        players
            .switch_profile(crate::user_profiles::DEFAULT_PROFILE_ID)
            .unwrap();
        let mut own = vec![
            "fn64".into(),
            "--profile-dir".into(),
            home.path().as_os_str().to_owned(),
        ];
        let parse = |args: Vec<OsString>| {
            crate::cli::Cli::parse_from(std::iter::once("fn64".into()).chain(args))
        };
        let host = parse(games.prepare_runner(&own, &spec(0, vec![], sha)).unwrap());
        assert_eq!(host.player_id.as_deref(), Some(id.as_str()));
        let household = ProfilePaths::resolve(host.profile_dir.as_deref());
        let resolved = UserProfileStore::load(&household)
            .unwrap()
            .profile_paths(host.player_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(resolved.saves_dir(), paths.saves_dir());
        assert_ne!(resolved.saves_dir(), primary.saves_dir());

        own.push(format!("--player-id={id}").into());
        let guest = parse(games.prepare_runner(&own, &spec(1, saves, sha)).unwrap());
        assert!(guest.player_id.is_none());
        assert_eq!(guest.profile_dir, games.match_dir);
        let temporary = ProfilePaths::resolve(guest.profile_dir.as_deref());
        assert_ne!(temporary.saves_dir(), paths.saves_dir());
        let boot = save_file(&temporary, &sha, SaveKind::Cartridge);
        assert_eq!(std::fs::read(boot).unwrap(), [2; 512]);
    }

    #[test]
    fn a_match_host_does_not_make_a_new_saves_folder() {
        use clap::Parser as _;
        let home = tempfile::tempdir().unwrap();
        let shelf = [
            "fn64".into(),
            "--profile-dir".into(),
            home.path().as_os_str().to_owned(),
        ];
        let picked = crate::relaunch::with_players_game_flag(shelf.to_vec());
        for own in [&shelf[..], &picked] {
            let args = runner_args(own, Path::new("/g.z64"), None, &spec(0, vec![], [7; 32]));
            let cli = crate::cli::Cli::parse_from(std::iter::once("fn64".into()).chain(args));
            let knobs = crate::cli::Knobs::resolve(cli, None, |_| None);
            assert!(knobs.netplay.is_some());
            let paths = knobs.profile_paths();
            assert!(paths.has_saves_dir(&knobs).is_err(), "it plays in memory");
            assert!(!paths.saves_dir_at_game_start(&knobs, false).exists());
            assert!(
                !knobs.is_players_own_game(),
                "a match has no player defaults"
            );
        }
    }

    /// The command line a runner gets must resolve to its half of the match.
    #[test]
    fn runner_arguments_resolve_to_this_members_ports() {
        use clap::Parser as _;
        let own = ["fn64", "--profile-dir", "/own", "--relay-url", "ws://a:1"].map(OsString::from);
        for (me, dir) in [(0, None), (1, Some(Path::new("/match")))] {
            let args = runner_args(&own, Path::new("/g.z64"), dir, &spec(me, vec![], [0; 32]));
            let cli = crate::cli::Cli::parse_from(std::iter::once("fn64".into()).chain(args));
            let expected = if me == 0 { "/own" } else { "/match" };
            assert_eq!(cli.profile_dir.as_deref(), Some(Path::new(expected)));
            assert_eq!(cli.rom.as_deref(), Some(Path::new("/g.z64")));
            assert!(cli.no_native);
            assert!(cli.no_patch);
            assert_eq!(cli.room_link, Some("127.0.0.1:7200".parse().unwrap()));
            let toml_with_patch: crate::cli::FileConfig =
                toml::from_str("patch = \"offline-mod.ips\"\n").unwrap();
            let resolved = crate::cli::Knobs::resolve(cli, Some(toml_with_patch), |_| None);
            assert_eq!(resolved.patch, None);
            assert_eq!(resolved.check_launch_mode(), Ok(()));
            let netplay = resolved.netplay.unwrap();
            assert_eq!(netplay.local_ports().bits(), 1 << me);
            assert_eq!(netplay.ports().bits(), 0b11);
        }

        // Negotiated cold Static AOT omits `--no-native` even if the parent had it.
        let mut cold_spec = spec(0, vec![], [0; 32]);
        cold_spec.plan.cold_aot = Some(Hex([0x55; 32]));
        let own_with_no_native = [
            "fn64",
            "--profile-dir",
            "/own",
            "--no-native",
            "--relay-url",
            "ws://a:1",
        ]
        .map(OsString::from);
        let cold_args = runner_args(&own_with_no_native, Path::new("/g.z64"), None, &cold_spec);
        let cold_cli =
            crate::cli::Cli::parse_from(std::iter::once("fn64".into()).chain(cold_args));
        assert!(!cold_cli.no_native);
        assert!(cold_cli.no_patch);
    }

    #[test]
    fn room_runner_strips_memory_rules_and_suppresses_toml_memory_rules() {
        use clap::Parser as _;
        let own = [
            "fn64",
            "--profile-dir",
            "/own",
            "--memory-rules",
            "/tmp/local.gs",
            "--relay-url",
            "ws://a:1",
        ]
        .map(OsString::from);
        let args = runner_args(&own, Path::new("/g.z64"), None, &spec(0, vec![], [0; 32]));
        let cli = crate::cli::Cli::parse_from(std::iter::once("fn64".into()).chain(args));
        assert!(cli.no_memory_rules);
        assert!(cli.memory_rules.is_none());
        let file: crate::cli::FileConfig =
            toml::from_str("memory-rules = \"/tmp/from-toml.gs\"\n").unwrap();
        let knobs = crate::cli::Knobs::resolve(cli, Some(file), |_| None);
        assert!(knobs.memory_rules.is_none());
        assert!(knobs.netplay.is_some());
        assert_eq!(knobs.check_launch_mode(), Ok(()));
    }

    #[test]
    fn f9_relay_endpoint_probe_detects_reachable_outage_and_invalid_urls() {
        use std::net::TcpListener;

        // Invalid URL fails immediately with InvalidUrl.
        assert!(matches!(
            probe_relay_endpoint("http://example.com:80", Duration::from_millis(200)),
            RelayLatencyPreflight::InvalidUrl { .. }
        ));

        // Live loopback listener probes as Reachable with bounded RTT.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}");
        let reachable = probe_relay_endpoint(&url, Duration::from_secs(1));
        assert!(
            matches!(reachable, RelayLatencyPreflight::Reachable { ref endpoint, .. } if endpoint == &addr.to_string()),
            "expected Reachable, got {reachable:?}"
        );

        // Dropping the listener simulates a relay outage -> Unreachable.
        drop(listener);
        let outage = probe_relay_endpoint(&url, Duration::from_millis(500));
        assert!(
            matches!(outage, RelayLatencyPreflight::Unreachable { ref endpoint, .. } if endpoint == &addr.to_string()),
            "expected Unreachable after listener closed, got {outage:?}"
        );
    }

    #[test]
    fn room_runner_strips_mod_profile_and_receipt_and_suppresses_toml_mod_profile() {
        use clap::Parser as _;
        let receipt = "b".repeat(64);
        let own = [
            "fn64",
            "--profile-dir",
            "/own",
            "--mod-profile",
            "/tmp/profile.toml",
            "--approved-mod-receipt",
            &receipt,
            "--relay-url",
            "ws://a:1",
        ]
        .map(OsString::from);
        let args = runner_args(&own, Path::new("/g.z64"), None, &spec(0, vec![], [0; 32]));
        let cli = crate::cli::Cli::parse_from(std::iter::once("fn64".into()).chain(args));
        assert!(cli.no_mod_profile);
        assert!(cli.mod_profile.is_none());
        assert!(cli.approved_mod_receipt.is_none());
        let file: crate::cli::FileConfig =
            toml::from_str("mod-profile = \"/tmp/from-toml.toml\"\n").unwrap();
        let knobs = crate::cli::Knobs::resolve(cli, Some(file), |_| None);
        assert!(knobs.mod_profile.is_none());
        assert!(knobs.approved_mod_receipt.is_none());
        assert!(knobs.netplay.is_some());
        assert_eq!(knobs.check_launch_mode(), Ok(()));
    }
}
