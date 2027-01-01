use super::{Cli, Preset};
use crate::profile_paths::ProfilePaths;
use clap::{CommandFactory, Subcommand, ValueEnum};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod build;
mod cache;
mod mod_author;
#[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
mod saves;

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
    #[command(
        after_help = "Recompiled and --romless bundles contain recompiled game code and are for personal use only; do not redistribute them."
    )]
    Pack(Pack),
    /// Show normalized identity, header and native build status.
    Inspect {
        rom: PathBuf,
        /// Optional BPS or IPS soft-patch applied in memory before inspecting.
        #[arg(long, conflicts_with = "mod_profile")]
        patch: Option<PathBuf>,
        /// Optional mod profile manifest applied in memory before inspecting.
        #[arg(long)]
        mod_profile: Option<PathBuf>,
    },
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
    /// Inspect, import or export battery saves for the active player.
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    Saves {
        #[command(subcommand)]
        action: saves::Action,
    },
    /// Author, check, bundle or install offline mod profiles without launching.
    #[command(name = "mod")]
    Mod {
        #[command(subcommand)]
        action: mod_author::Action,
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

#[derive(Debug, Clone, Copy, Eq, PartialEq, ValueEnum)]
pub(super) enum CliShardBackend {
    Auto,
    C,
    Rust,
}

impl CliShardBackend {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::C => "c",
            Self::Rust => "rust",
        }
    }
}

#[derive(Debug, clap::Args)]
pub(super) struct Recompile {
    #[arg(value_name = "ROM_OR_DIR")]
    input: PathBuf,
    #[arg(long, conflicts_with = "into_app_cache")]
    out: Option<PathBuf>,
    #[arg(long)]
    into_app_cache: bool,
    /// Maximum number of compiler workers per game (defaults to FN64_RECOMPILE_JOBS or automatic host parallelism).
    #[arg(long)]
    jobs: Option<std::num::NonZeroUsize>,
    /// Compiler backend for generated CPU shards (overrides FN64_SHARD_BACKEND; default: auto).
    #[arg(long, value_enum)]
    shard_backend: Option<CliShardBackend>,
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
    /// Optional BPS or IPS soft-patch applied in memory before recompiling.
    #[arg(long, conflicts_with = "mod_profile")]
    patch: Option<PathBuf>,
    /// Optional mod profile manifest applied in memory before recompiling.
    #[arg(long)]
    mod_profile: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
pub(super) struct Pack {
    #[arg(value_name = "ROM_OR_BINARY")]
    input: PathBuf,
    #[arg(long)]
    target: Target,
    /// Omit the ROM image (bundle still contains recompiled game code; personal use only, do not redistribute).
    #[arg(long)]
    romless: bool,
    /// Source ROM when packaging a binary.
    #[arg(long)]
    rom: Option<PathBuf>,
    /// Optional BPS or IPS soft-patch applied in memory before packaging.
    #[arg(long, conflicts_with = "mod_profile")]
    patch: Option<PathBuf>,
    /// Optional mod profile manifest applied in memory before packaging.
    #[arg(long)]
    mod_profile: Option<PathBuf>,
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
    let mut words = vec!["--no-launcher".to_owned(), "--help".to_owned()];
    let mut commands = vec![&cli];
    while let Some(cmd) = commands.pop() {
        for sub in cmd.get_subcommands() {
            words.push(sub.get_name().to_string());
            commands.push(sub);
        }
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

pub(super) struct ResolvedCliRom {
    pub image: fn64_rom_intake::NormalizedRomImage,
    pub source_sha256: String,
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    pub provenance: Option<crate::aot_manager::NativeBuildProvenance>,
    pub patch_sha256: Option<String>,
    pub mod_profile_receipt_sha256: Option<String>,
}

pub(super) fn resolve_cli_rom(
    rom: &Path,
    patch: Option<&Path>,
    mod_profile: Option<&Path>,
    paths: &ProfilePaths,
    require_profile_approval: bool,
) -> Result<ResolvedCliRom> {
    if let Some(profile_path) = mod_profile {
        #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
        {
            let resolved = crate::mod_profile::resolve_mod_profile(
                rom,
                profile_path,
                paths,
                super::RenderBackendKind::Wgpu,
                None,
            )
            .map_err(|e| e.to_string())?;
            let receipt_sha256 = resolved.receipt_sha256.to_hex();
            if require_profile_approval {
                let approved = crate::mod_profile::check_receipt_approved(
                    paths,
                    resolved.receipt_sha256,
                    &resolved.canonical_receipt_bytes,
                )
                .map_err(|e| e.to_string())?;
                if !approved {
                    return Err(crate::mod_profile::ModProfileError::ApprovalRequired {
                        receipt: receipt_sha256,
                    }
                    .to_string());
                }
                if let Some(reason) = resolved.native_aot_ineligible_reason() {
                    return Err(reason.to_owned());
                }
            }
            let source_sha256 = resolved.source_sha256.to_hex();
            let patch_steps_sha256 = resolved
                .patch_steps
                .iter()
                .map(|step| crate::mod_profile::encode_hex_32(&step.patch_sha256))
                .collect();
            let provenance = crate::aot_manager::NativeBuildProvenance::ModProfile {
                profile_id: resolved.preview.profile_id,
                source_sha256: source_sha256.clone(),
                derived_sha256: resolved.derived_sha256.to_hex(),
                receipt_sha256: receipt_sha256.clone(),
                simulation_policy_sha256: resolved.sim_policy_sha256.to_hex(),
                patch_steps_sha256,
            };
            return Ok(ResolvedCliRom {
                image: resolved.derived_image,
                source_sha256,
                provenance: Some(provenance),
                patch_sha256: None,
                mod_profile_receipt_sha256: Some(receipt_sha256),
            });
        }
        #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
        {
            let _ = (profile_path, paths, require_profile_approval);
            return Err("Mod profiles require a runtime-rom desktop build of fn64.".into());
        }
    }
    let source = fn64_rom_intake::ingest_rom_file(rom).map_err(|e| e.to_string())?;
    let source_sha256 = source.sha256.clone();
    if let Some(patch_path) = patch {
        let patch_bytes = fn64_rom_intake::read_patch_file(patch_path).map_err(|e| e.to_string())?;
        if matches!(
            fn64_rom_intake::detect_patch_format(&patch_bytes),
            Ok(fn64_rom_intake::PatchFormat::Vcdiff)
        ) {
            return Err(fn64_rom_intake::PatchError::VcdiffRequiresProfile.to_string());
        }
        let patched = fn64_rom_intake::apply_soft_patch_to_image(&source, &patch_bytes)
            .map_err(|e| e.to_string())?;
        let patch_sha256 = patched.provenance.patch_sha256.clone();
        #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
        let provenance = Some(crate::aot_manager::NativeBuildProvenance::SoftPatch {
            source_sha256: patched.provenance.source_sha256,
            patch_sha256: patch_sha256.clone(),
            derived_sha256: patched.provenance.derived_sha256,
            format: patched.provenance.patch_format.to_string(),
        });
        return Ok(ResolvedCliRom {
            image: patched.image,
            source_sha256,
            #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
            provenance,
            patch_sha256: Some(patch_sha256),
            mod_profile_receipt_sha256: None,
        });
    }
    Ok(ResolvedCliRom {
        image: source,
        source_sha256,
        #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
        provenance: None,
        patch_sha256: None,
        mod_profile_receipt_sha256: None,
    })
}

fn inspect(
    rom: &Path,
    patch: Option<&Path>,
    mod_profile: Option<&Path>,
    paths: &ProfilePaths,
) -> Result<Value> {
    let resolved = resolve_cli_rom(rom, patch, mod_profile, paths, false)?;
    let image = &resolved.image;
    let bytes = &image.bytes;
    let word = |at| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    let cic = fn64_runtime::Ipl3Build::identify(bytes);
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    let (save, save_provenance, ready, cached) = {
        let prepared = fn64_session::PreparedRom::discover(bytes, Default::default());
        (
            prepared
                .as_ref()
                .ok()
                .map(|rom| format!("{:?}", rom.inferred_save_chip())),
            prepared
                .as_ref()
                .ok()
                .map(|rom| format!("{:?}", rom.save_inference().provenance)),
            prepared.is_ok(),
            crate::aot_manager::cli_build::status(paths, &image.sha256),
        )
    };
    #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
    let (save, save_provenance, ready, cached) = (None::<String>, None::<String>, false, "unavailable");
    let engine_available = engine(paths).is_ok();
    let mut out = json!({
        "sha256": image.sha256, "byte_order": image.source_order.to_string(),
        "size_bytes": bytes.len(), "title": image.header_title,
        "entry_pc": format!("0x{:08x}",word(8)), "crc1": format!("{:08x}",word(16)),
        "crc2": format!("{:08x}",word(20)), "destination_code": bytes[62], "revision": bytes[63],
        "cic": format!("{cic:?}"), "save_chip": save.as_deref().unwrap_or("unknown"),
        "save_chip_provenance": save_provenance.as_deref().unwrap_or("unknown"),
        "boot_ready": ready, "cached_aot": cached, "engine_available": engine_available,
        "recompile_ready": ready && engine_available,
        "hd_texture_key_prefix": image.sha256, "texture_directory": paths.textures_dir().join(&image.sha256).to_string_lossy()
    });
    if patch.is_some() || mod_profile.is_some() {
        out["source_sha256"] = json!(resolved.source_sha256);
    }
    if let Some(patch_sha) = resolved.patch_sha256 {
        out["patch_sha256"] = json!(patch_sha);
    }
    if let Some(receipt_sha) = resolved.mod_profile_receipt_sha256 {
        out["mod_profile_receipt_sha256"] = json!(receipt_sha);
    }
    Ok(out)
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
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    let (expected, native_setup_plan, plan_rustc) = {
        let expected = crate::aot_manager::cli_build::expected_revision();
        let plan = crate::aot_manager::setup_plan::probe_native_setup(paths);
        let plan_rustc = plan
            .detected_tools
            .rustc
            .as_ref()
            .map(|tc| tc.version_output.clone());
        let plan_val = serde_json::to_value(&plan).map_err(|e| e.to_string())?;
        (expected, plan_val, plan_rustc)
    };
    #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
    let (expected, native_setup_plan, plan_rustc) = (None::<&str>, Value::Null, None::<String>);

    let rustc = plan_rustc.or_else(|| {
        std::process::Command::new("rustc")
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
    });

    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"), "binary_sha256": format!("{:x}", sha.finalize()),
        "engine_revision": expected, "installed_revision": installed.as_ref().ok(),
        "revision_match": expected.map(|rev| installed.as_deref().ok() == Some(rev)),
        "engine_error": installed.err(), "rustc": rustc, "platform": std::env::consts::OS,
        "gpu_backends": format!("{:?}", wgpu::Instance::enabled_backend_features()),
        "relay": relay_status(check_relay), "cache_bytes": cache::usage(paths)?,
        "native_setup_plan": native_setup_plan
    }))
}

fn format_bytes_short(bytes: u64) -> String {
    if bytes == 0 {
        return "0 B".to_owned();
    }
    if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.1} KB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
    }
}

fn format_native_setup_plan_text(plan: &Value) -> String {
    let mut lines = vec!["native setup plan:".to_owned()];
    let status = plan["status"].as_str().unwrap_or("unknown");
    let target = plan["target_triple"].as_str().unwrap_or("unknown");
    let abi = plan["abi_lane"].as_str().unwrap_or("unknown");
    let pinned = plan["pinned_rustc_version"].as_str().unwrap_or("1.100.0");
    let total_bytes = plan["total_download_bytes"].as_u64().unwrap_or(0);

    lines.push(format!("  status: {status}"));
    lines.push(format!("  target: {target} (abi: {abi})"));

    if let Some(rustc) = plan["detected_tools"]["rustc"].as_object() {
        let ver = rustc
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or(pinned);
        let path = rustc
            .get("rustc_path")
            .and_then(Value::as_str)
            .unwrap_or("?");
        let src = rustc.get("source").and_then(Value::as_str).unwrap_or("?");
        lines.push(format!("  compiler: rustc {ver} ({path}) [{src}]"));
    } else if let Some(first_mismatch) = plan["detected_tools"]["mismatched_rustc"]
        .as_array()
        .and_then(|arr| arr.first())
    {
        let found = first_mismatch["detected_version"]
            .as_str()
            .unwrap_or("unknown");
        let path = first_mismatch["path"].as_str().unwrap_or("?");
        lines.push(format!(
            "  compiler: mismatch (found rustc {found} at {path}; pinned {pinned} required)"
        ));
    } else {
        lines.push(format!("  compiler: missing (pinned rustc {pinned} required)"));
    }

    if let Some(linker) = plan["detected_tools"]["linker"].as_object() {
        let kind = linker
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("detected");
        let path = linker.get("path").and_then(Value::as_str).unwrap_or("-");
        lines.push(format!("  linker: {kind} ({path})"));
    } else {
        lines.push("  linker: missing".to_owned());
    }

    lines.push(format!(
        "  estimated download: {}",
        format_bytes_short(total_bytes)
    ));

    if let Some(missing) = plan["missing_layers"].as_array() {
        if !missing.is_empty() {
            lines.push("  missing layers:".to_owned());
            for layer in missing {
                let title = layer["title"].as_str().unwrap_or("?");
                let bytes = layer["estimated_download_bytes"].as_u64().unwrap_or(0);
                lines.push(format!("    - {title} ({})", format_bytes_short(bytes)));
            }
        }
    }

    if let Some(steps) = plan["remediation_steps"].as_array() {
        if !steps.is_empty() {
            lines.push("  remediation:".to_owned());
            for (idx, step) in steps.iter().enumerate() {
                let title = step["title"].as_str().unwrap_or("?");
                if let Some(cmd) = step["command"].as_str() {
                    lines.push(format!("    {}. {title}: {cmd}", idx + 1));
                } else {
                    lines.push(format!("    {}. {title}", idx + 1));
                }
            }
        }
    }

    lines.join("\n")
}

fn format_key_value_report(value: &Value) -> String {
    let mut lines = Vec::new();
    for (key, item) in value.as_object().unwrap() {
        if key == "warnings" && item.is_array() {
            continue;
        }
        if key == "native_setup_plan" && item.is_object() {
            lines.push(format_native_setup_plan_text(item));
            continue;
        }
        lines.push(format!(
            "{}: {}",
            key.replace('_', " "),
            item.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| item.to_string())
        ));
    }
    lines.join("\n")
}

fn execute(command: Command, paths: &ProfilePaths, json: bool) -> Result<Value> {
    match command {
        Command::Inspect {
            rom,
            patch,
            mod_profile,
        } => inspect(&rom, patch.as_deref(), mod_profile.as_deref(), paths),
        Command::Doctor { check_relay } => doctor(paths, check_relay),
        Command::Cache { action } => cache::report(paths, action),
        #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
        Command::Saves { action } => saves::run(paths, action).map_err(|error| error.to_string()),
        Command::Mod { action } => mod_author::run(action, paths),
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
                println!("{}", format_key_value_report(&value));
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
            "recompile game.v64 --patch mod.bps --into-app-cache --json",
            "recompile game.z64 --mod-profile profile.toml --out dir --json",
            "pack exe --target windows --romless --rom original.z64 --audit-rom --out games --json",
            "pack game.v64 --patch mod.bps --target macos --romless --audit-rom --out games --json",
            "pack game.z64 --mod-profile profile.toml --target linux --out games --json",
            "inspect game.v64 --patch mod.bps --json",
            "inspect game.z64 --mod-profile profile.toml --json",
            "mod build project --out demo.fn64mod --force",
            "mod install demo.fn64mod --dest installed --force",
            "completions bash",
        ] {
            let cli = Cli::try_parse_from(std::iter::once("fn64").chain(args.split_whitespace())).unwrap();
            assert!(cli.command.is_some());
        }
        for args in [
            "play",
            "inspect",
            "inspect game.z64 --patch a.bps --mod-profile b.toml",
            "cache",
            "completions unknown",
            "recompile file --jobs 0",
            "recompile file --jobs -1",
            "recompile file --jobs abc",
            "recompile file --jobs=",
            "recompile file --romless",
            "recompile file --out x --into-app-cache",
            "recompile file --patch a.bps --mod-profile b.toml",
            "pack file",
            "pack file --target linux --audit-rom",
            "pack file --target linux --patch a.bps --mod-profile b.toml",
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

        // Plain `fn64 play <ROM>` defaults to Build-First Native AOT (no implicit `--no-build-first`).
        let default_play = play_args(
            ["fn64", "play", "input.v64"]
                .into_iter()
                .map(Into::into)
                .collect(),
        );
        let default_knobs = Knobs::resolve(Cli::parse_from(default_play), None, |_| None);
        assert!(!default_knobs.no_build_first);
        assert!(!default_knobs.effective_play_while_building());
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
    fn recompile_jobs_cli_parsing_and_help() {
        let default_cli = Cli::parse_from(["fn64", "recompile", "game.z64"]);
        let Command::Recompile(default_args) = default_cli.command.unwrap() else {
            unreachable!()
        };
        assert_eq!(default_args.jobs, None);

        for expected in [1usize, 4] {
            let cli = Cli::parse_from([
                "fn64",
                "recompile",
                "game.z64",
                "--jobs",
                &expected.to_string(),
            ]);
            let Command::Recompile(args) = cli.command.unwrap() else {
                unreachable!()
            };
            assert_eq!(args.jobs.map(std::num::NonZeroUsize::get), Some(expected));
        }

        for invalid in ["0", "-1", "abc", ""] {
            assert!(
                Cli::try_parse_from(["fn64", "recompile", "game.z64", "--jobs", invalid]).is_err(),
                "invalid --jobs {invalid:?} must be rejected"
            );
        }

        let mut cmd = Cli::command();
        let sub = cmd.find_subcommand_mut("recompile").unwrap();
        let help = sub.render_long_help().to_string();
        assert!(
            !help.contains("[default: 1]"),
            "recompile --help must not advertise [default: 1]:\n{help}"
        );
        assert!(
            help.contains("FN64_RECOMPILE_JOBS"),
            "recompile --help should mention FN64_RECOMPILE_JOBS:\n{help}"
        );
        assert!(
            help.contains("FN64_SHARD_BACKEND"),
            "recompile --help should mention FN64_SHARD_BACKEND:\n{help}"
        );

        let default_backend = Cli::parse_from(["fn64", "recompile", "game.z64"]);
        let Command::Recompile(default_args) = default_backend.command.unwrap() else {
            unreachable!()
        };
        assert_eq!(default_args.shard_backend, None);
        for (raw, expected) in [
            ("auto", CliShardBackend::Auto),
            ("c", CliShardBackend::C),
            ("rust", CliShardBackend::Rust),
        ] {
            let cli = Cli::parse_from([
                "fn64",
                "recompile",
                "game.z64",
                "--shard-backend",
                raw,
            ]);
            let Command::Recompile(args) = cli.command.unwrap() else {
                unreachable!()
            };
            assert_eq!(args.shard_backend, Some(expected));
        }
        assert!(
            Cli::try_parse_from(["fn64", "recompile", "game.z64", "--shard-backend", "bogus"])
                .is_err()
        );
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

    #[test]
    fn doctor_json_includes_native_setup_plan_and_preserves_existing_keys() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProfilePaths::resolve(Some(dir.path()));
        let report = doctor(&paths, false).unwrap();
        let obj = report.as_object().expect("doctor root must be a JSON object");

        // All legacy keys required by `scripts/windows-preplaytest-gate.py` stay intact.
        for key in [
            "version",
            "binary_sha256",
            "engine_revision",
            "installed_revision",
            "revision_match",
            "engine_error",
            "rustc",
            "platform",
            "gpu_backends",
            "relay",
            "cache_bytes",
            "native_setup_plan",
        ] {
            assert!(obj.contains_key(key), "missing doctor JSON key {key:?}");
        }
        assert_eq!(obj["relay"], "skipped");

        #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
        {
            let plan = obj["native_setup_plan"]
                .as_object()
                .expect("native_setup_plan must be a JSON object on runtime-rom builds");
            assert_eq!(
                plan["schema"],
                crate::aot_manager::setup_plan::SETUP_PLAN_SCHEMA
            );
            assert_eq!(
                plan["pinned_rustc_version"],
                crate::aot_manager::setup_plan::PINNED_RUSTC_VERSION
            );
            assert!(plan["status"].is_string());
            assert!(plan["target_triple"].is_string());
            assert!(plan["abi_lane"].is_string());
            assert!(plan["detected_tools"].is_object());
            assert!(plan["missing_layers"].is_array());
            assert!(plan["total_download_bytes"].is_u64());
            assert!(plan["remediation_steps"].is_array());

            let rendered = format_key_value_report(&report);
            assert!(rendered.contains("native setup plan:"), "{rendered}");
            assert!(rendered.contains("  status:"), "{rendered}");
            assert!(rendered.contains("  target:"), "{rendered}");
            assert!(rendered.contains("  estimated download:"), "{rendered}");
        }
    }
}
