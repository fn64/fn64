use super::{Cli, Preset};
use crate::profile_paths::ProfilePaths;
use clap::{CommandFactory, Subcommand, ValueEnum};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod build;
mod cache;

type Result<T> = std::result::Result<T, String>;

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    /// Play a ROM directly. All runtime flags from fn64 --help are accepted.
    #[command(
        after_help = "Use --fullscreen for borderless play and --no-launcher to skip the build screen. See fn64 --help for all runtime options."
    )]
    Play { rom: PathBuf },
    /// Build one ROM or a directory of ROMs without opening a window.
    Recompile(Recompile),
    /// Assemble a standalone game.
    Pack(Pack),
    /// Show normalized identity, header and native build status.
    Inspect { rom: PathBuf },
    /// Check the local installation without starting the app.
    Doctor {
        /// Test the default relay's TCP endpoint for at most two seconds.
        #[arg(long)]
        check_relay: bool,
    },
    /// List generated files or reclaim space.
    Cache {
        #[command(subcommand)]
        action: cache::Action,
    },
    /// Print a shell completion script.
    Completions { shell: Shell },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum Shell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Target {
    Macos,
    Linux,
    Windows,
}

#[derive(Debug, clap::Args)]
struct Defaults {
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    preset: Option<Preset>,
}

#[derive(Debug, clap::Args)]
pub(super) struct Recompile {
    #[arg(value_name = "ROM_OR_DIR")]
    input: PathBuf,
    #[arg(long, conflicts_with = "into_app_cache")]
    out: Option<PathBuf>,
    #[arg(long)]
    into_app_cache: bool,
    /// Maximum number of compiler workers.
    #[arg(long, default_value = "1")]
    jobs: std::num::NonZeroUsize,
    #[arg(long)]
    resume: bool,
    #[arg(long)]
    recursive: bool,
    #[command(flatten)]
    defaults: Defaults,
    #[arg(long)]
    pack_standalone: bool,
    #[arg(long, requires = "pack_standalone")]
    target: Option<Target>,
    #[arg(long, requires = "pack_standalone")]
    romless: bool,
    /// Play the result of a single build.
    #[arg(long)]
    run: bool,
}

#[derive(Debug, clap::Args)]
pub(super) struct Pack {
    #[arg(value_name = "ROM_OR_BINARY")]
    input: PathBuf,
    #[arg(long)]
    target: Target,
    #[arg(long)]
    romless: bool,
    /// Source ROM when packaging a binary.
    #[arg(long)]
    rom: Option<PathBuf>,
    /// Verify that the bundle contains no ROM slices.
    #[arg(long, requires = "romless")]
    audit_rom: bool,
    #[arg(long)]
    out: Option<PathBuf>,
    #[command(flatten)]
    defaults: Defaults,
}

fn completions(shell: Shell) -> String {
    let cli = Cli::command();
    let mut words: Vec<_> = cli
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    words.extend(
        [
            "list",
            "clean",
            "--keep-current",
            "--dry-run",
            "--no-launcher",
            "--help",
        ]
        .map(str::to_owned),
    );
    for cmd in std::iter::once(&cli).chain(cli.get_subcommands()) {
        for arg in cmd.get_arguments().filter(|a| !a.is_hide_set()) {
            if let Some(flag) = arg.get_long() {
                words.push(format!("--{flag}"));
            }
            words.extend(
                arg.get_possible_values()
                    .iter()
                    .filter(|v| !v.is_hide_set())
                    .map(|v| v.get_name().to_owned()),
            );
        }
    }
    words.sort();
    words.dedup();
    let list = words.join(" ");
    match shell {
        Shell::Bash => format!("complete -o default -W '{list}' fn64"),
        Shell::Zsh => format!("#compdef fn64\n_fn64() {{ local -a opts; opts=({list}); compadd -- \"${{opts[@]}}\"; _files }}\ncompdef _fn64 fn64"),
        Shell::Fish => format!("complete -c fn64 -a '{list}'"),
        Shell::Powershell => format!("Register-ArgumentCompleter -Native -CommandName fn64 -ScriptBlock {{ param($wordToComplete) '{list}'.Split(' ') | Where-Object {{ $_ -like \"$wordToComplete*\" }} }}"),
    }
}

fn inspect(rom: &Path, paths: &ProfilePaths) -> Result<Value> {
    let image = fn64_rom_intake::ingest_rom_file(rom).map_err(|e| e.to_string())?;
    let bytes = &image.bytes;
    let word = |at| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let cic = fn64_runtime::Ipl3Build::identify(bytes);
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    let (save, ready, cached) = {
        let prepared = fn64_session::PreparedRom::discover(bytes, Default::default());
        (
            prepared
                .as_ref()
                .ok()
                .map(|rom| format!("{:?}", rom.inferred_save_chip())),
            prepared.is_ok(),
            crate::aot_manager::cli_build::status(paths, &image.sha256),
        )
    };
    #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
    let (save, ready, cached) = (None::<String>, false, "unavailable");
    let engine_available = engine(paths).is_ok();
    Ok(json!({
        "sha256": image.sha256, "byte_order": image.source_order.to_string(),
        "size_bytes": bytes.len(), "title": image.header_title,
        "entry_pc": format!("0x{:08x}",word(8)), "crc1": format!("{:08x}",word(16)),
        "crc2": format!("{:08x}",word(20)), "destination_code": bytes[62], "revision": bytes[63],
        "cic": format!("{cic:?}"), "save_chip": save.as_deref().unwrap_or("unknown"),
        "boot_ready": ready, "cached_aot": cached, "engine_available": engine_available,
        "recompile_ready": ready && engine_available,
        "hd_texture_key_prefix": image.sha256, "texture_directory": paths.textures_dir().join(&image.sha256).to_string_lossy()
    }))
}

fn engine(paths: &ProfilePaths) -> Result<String> {
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    {
        crate::aot_manager::cli_build::revision(paths)
    }
    #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
    {
        let _ = paths;
        Err("This build does not include desktop recompilation.".into())
    }
}

fn relay_status(check: bool) -> &'static str {
    if !check {
        return "skipped";
    }
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let host = super::DEFAULT_RELAY_URL.trim_start_matches("wss://");
        let ok = (host, 443).to_socket_addrs().is_ok_and(|mut addrs| {
            addrs.any(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(600)).is_ok())
        });
        let _ = tx.send(ok);
    });
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(true) => "reachable",
        Ok(false) => "unreachable",
        Err(_) => "timeout",
    }
}

fn doctor(paths: &ProfilePaths, check_relay: bool) -> Result<Value> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut file = std::fs::File::open(exe).map_err(|e| e.to_string())?;
    let mut sha = Sha256::new();
    std::io::copy(&mut file, &mut sha).map_err(|e| e.to_string())?;
    let installed = engine(paths);
    let rustc = std::process::Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    let expected = crate::aot_manager::cli_build::expected_revision();
    #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
    let expected = None::<&str>;
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"), "binary_sha256": format!("{:x}", sha.finalize()),
        "engine_revision": expected, "installed_revision": installed.as_ref().ok(),
        "revision_match": expected.map(|rev| installed.as_deref().ok() == Some(rev)),
        "engine_error": installed.err(), "rustc": rustc, "platform": std::env::consts::OS,
        "gpu_backends": format!("{:?}", wgpu::Instance::enabled_backend_features()),
        "relay": relay_status(check_relay), "cache_bytes": cache::usage(paths)?
    }))
}

fn execute(command: Command, paths: &ProfilePaths, json: bool) -> Result<Value> {
    match command {
        Command::Inspect { rom } => inspect(&rom, paths),
        Command::Doctor { check_relay } => doctor(paths, check_relay),
        Command::Cache { action } => cache::report(paths, action),
        Command::Completions { shell } => Ok(Value::String(completions(shell))),
        Command::Play { .. } => Err("Use fn64 play <ROM> [options]".into()),
        #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
        Command::Recompile(args) => build::recompile(args, paths, json),
        #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
        Command::Pack(args) => build::pack(args, paths, json),
        #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
        _ => {
            let _ = json;
            Err("Use a desktop build of fn64 to compile or package games.".into())
        }
    }
}

pub(super) fn run(command: Command, profile: Option<&Path>, json: bool) -> ! {
    let paths = ProfilePaths::resolve(profile);
    match execute(command, &paths, json) {
        Ok(value) => {
            if json {
                println!("{value}");
            } else if let Some(text) = value.as_str() {
                println!("{text}");
            } else if let Some(rows) = value["results"].as_array() {
                println!("Status     Functions    Native   Source -> Output");
                for row in rows {
                    let number = |key: &str| {
                        row[key]
                            .as_u64()
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "-".into())
                    };
                    let coverage = row["native_percent"]
                        .as_f64()
                        .map(|n| format!("{n:.1}%"))
                        .unwrap_or_else(|| "-".into());
                    println!(
                        "{:<10} {:>9} {:>9}   {} -> {}",
                        row["status"].as_str().unwrap(),
                        number("functions"),
                        coverage,
                        row["source"].as_str().unwrap_or("?"),
                        row["error"]
                            .as_str()
                            .or(row["output"].as_str())
                            .unwrap_or("-")
                    );
                    if let Some(bundle) = row["bundle"].as_str() {
                        println!("                                 Bundle: {bundle}");
                    }
                }
                println!(
                    "{} built, {} reused, {} duplicates, {} failed",
                    value["built"], value["resumed"], value["duplicates"], value["failed"]
                );
            } else if let Some(entries) = value["entries"].as_array() {
                for row in entries {
                    println!(
                        "{:>12} bytes  {:<12} {}",
                        row["bytes"],
                        row["action"].as_str().unwrap(),
                        row["path"].as_str().unwrap_or("?")
                    );
                }
                println!("{} bytes in cache", value["bytes"]);
            } else {
                for (key, item) in value.as_object().unwrap() {
                    println!(
                        "{}: {}",
                        key.replace('_', " "),
                        item.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| item.to_string())
                    );
                }
            }
            std::process::exit(i32::from(value["failed"].as_u64().unwrap_or(0) > 0));
        }
        Err(error) => {
            if json {
                println!("{}", json!({"error":error}));
            } else {
                eprintln!("fn64: {error}");
            }
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{play_args, preferences, FileConfig, Knobs};
    use clap::Parser;

    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    #[test]
    fn unified_cli_rejects_cache_defaults_before_opening_files() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        for (flag, value) in [("--config", "missing.toml"), ("--preset", "crt-purist")] {
            let cli = Cli::parse_from([
                "fn64",
                "recompile",
                "game.z64",
                "--into-app-cache",
                flag,
                value,
            ]);
            let error = execute(cli.command.unwrap(), &paths, true).unwrap_err();
            assert!(
                error.contains("--pack-standalone") && error.contains("--out"),
                "{error}"
            );
            assert!(!paths.aot_cache_dir().exists());
        }
    }

    #[test]
    fn unified_cli_commands_and_conflicts() {
        for args in [
            "play path.z64",
            "inspect path.v64 --json",
            "doctor --check-relay --json",
            "cache list --json",
            "cache clean --keep-current --dry-run --json",
            "recompile games --jobs 2 --recursive --resume --into-app-cache --config defaults.toml --preset crt-purist --pack-standalone --romless --target macos --json",
            "recompile game.n64 --run --out dir",
            "pack exe --target windows --romless --rom original.z64 --audit-rom --out games --json",
            "completions bash",
        ] {
            let cli = Cli::try_parse_from(std::iter::once("fn64").chain(args.split_whitespace())).unwrap();
            assert!(cli.command.is_some());
        }
        for args in [
            "play",
            "inspect",
            "cache",
            "completions unknown",
            "recompile file --jobs 0",
            "recompile file --romless",
            "recompile file --out x --into-app-cache",
            "pack file",
            "pack file --target linux --audit-rom",
            "--volume 101",
            "--box-art-index-url http://example.invalid",
            "--preset unknown",
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("fn64").chain(args.split_whitespace()))
                    .is_err(),
                "{args}"
            );
        }
        assert!(Cli::parse_from(["fn64"]).command.is_none());
    }

    #[test]
    fn unified_cli_explicit_options_win_and_export_round_trips() {
        let args = play_args(
            [
                "fn64",
                "play",
                "input.v64",
                "--fullscreen",
                "--no-launcher",
                "--preset",
                "120hz-modern",
                "--frame-rate",
                "60hz",
                "--muted",
                "--volume",
                "41",
                "--quick-launch",
                "on",
                "--auto-fetch-box-art",
                "off",
                "--box-art-index-url",
                "https://example.org/art",
                "--solo-screen-crop",
                "p3",
                "--instant-replay",
                "off",
                "--hd-texture-pack",
                "path with spaces",
            ]
            .into_iter()
            .map(Into::into)
            .collect(),
        );
        let file:FileConfig=toml::from_str("[audio]\nvolume = 0.2\nmuted = false\n[video]\nframe-rate = '30hz'\ninstant-replay = true").unwrap();
        let knobs = Knobs::resolve(Cli::parse_from(args), Some(file), |_| None);
        assert!(knobs.quick_launch_allowed() && knobs.fullscreen && knobs.no_build_first);
        let audio = knobs.session_audio_overrides(None);
        assert_eq!(audio.volume, Some(0.41));
        assert_eq!(audio.muted, Some(true));
        let text = preferences::export(&knobs).unwrap();
        assert!(!text.contains("input.v64"));
        let copy = Knobs::resolve(Cli::default(), Some(toml::from_str(&text).unwrap()), |_| {
            None
        });
        assert_eq!(
            copy.video.frame_rate,
            Some(crate::video_config::FrameRateTarget::Hz60)
        );
        assert_eq!(copy.video.instant_replay, Some(false));
        assert_eq!(copy.audio.volume_milli, Some(410));
        assert_eq!(copy.video.solo_screen_crop, knobs.video.solo_screen_crop);
        assert_eq!(copy.hd_texture_pack, knobs.hd_texture_pack);
        assert_eq!(copy.box_art_index_url, knobs.box_art_index_url);
        assert_eq!(copy.auto_fetch_box_art, Some(false));
    }

    #[test]
    fn unified_cli_presets_match_bundled_defaults() {
        for preset in Preset::value_variants() {
            let name = preset.to_possible_value().unwrap();
            let file = toml::from_str(&format!("preset = {:?}", name.get_name())).unwrap();
            let flag = Cli::parse_from(["fn64", "--preset", name.get_name()]);
            assert_eq!(
                Knobs::resolve(flag, None, |_| None),
                Knobs::resolve(Cli::default(), Some(file), |_| None)
            );
        }
    }
}
