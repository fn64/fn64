use super::*;
mod bundle;
use crate::aot_manager::cli_build::Compiler;
use fn64_rom_intake::NormalizedRomImage;
use std::collections::HashSet;
use std::fs;
use std::process::{Command as Process, Stdio};

fn extension(path: &Path) -> String {
    path.extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}

fn is_rom(path: &Path) -> bool {
    matches!(extension(path).as_str(), "z64" | "v64" | "n64" | "zip")
}

fn scan(dir: &Path, recursive: bool, files: &mut Vec<PathBuf>, errors: &mut Vec<Value>) {
    let failed = |path: &Path, e: std::io::Error| json!({"source":path.to_string_lossy(),"status":"failed","error":e.to_string()});
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            errors.push(failed(dir, e));
            return;
        }
    };
    for entry in entries {
        let item = match entry {
            Ok(item) => item,
            Err(e) => {
                errors.push(failed(dir, e));
                continue;
            }
        };
        let path = item.path();
        match item.file_type() {
            Ok(kind) if kind.is_dir() && recursive => scan(&path, true, files, errors),
            Ok(kind) if kind.is_file() && is_rom(&path) => files.push(path),
            Ok(_) => {}
            Err(e) => errors.push(failed(&path, e)),
        }
    }
}

fn batch(
    input: &Path,
    recursive: bool,
    patch: Option<&Path>,
    mod_profile: Option<&Path>,
    paths: &ProfilePaths,
    mut build: impl FnMut(&Path, &ResolvedCliRom) -> Result<Value>,
) -> Result<Value> {
    let mut files = vec![];
    let mut rows = vec![];
    if input.is_dir() {
        scan(input, recursive, &mut files, &mut rows);
        files.sort();
    } else {
        files.push(input.to_owned());
    }
    if files.is_empty() && rows.is_empty() {
        return Err("No ROMs found. Use --recursive to include subfolders.".into());
    }
    let mut seen = HashSet::new();
    for source in files {
        let mut row = match resolve_cli_rom(&source, patch, mod_profile, paths, true) {
            Err(error) => json!({"status":"failed","error":error}),
            Ok(resolved) => {
                let sha = resolved.image.sha256.clone();
                let mut row = if seen.insert(sha.clone()) {
                    build(&source, &resolved)
                        .unwrap_or_else(|error| json!({"status":"failed","error":error}))
                } else {
                    json!({"status":"duplicate"})
                };
                row["sha256"] = json!(sha);
                if patch.is_some() || mod_profile.is_some() {
                    row["source_sha256"] = json!(resolved.source_sha256);
                }
                if let Some(patch_sha) = resolved.patch_sha256 {
                    row["patch_sha256"] = json!(patch_sha);
                }
                if let Some(receipt_sha) = resolved.mod_profile_receipt_sha256 {
                    row["mod_profile_receipt_sha256"] = json!(receipt_sha);
                }
                row
            }
        };
        row["source"] = json!(source.to_string_lossy());
        rows.push(row);
    }
    let count = |status: &str| rows.iter().filter(|r| r["status"] == status).count();
    Ok(
        json!({"built":count("built"),"resumed":count("resumed"),"duplicates":count("duplicate"),"failed":count("failed"),"results":rows}),
    )
}

impl Defaults {
    fn text(&self) -> Result<Option<String>> {
        let mut table = match &self.config {
            Some(path) => {
                let text =
                    fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
                let parsed =
                    super::super::parse_file_config(&text).map_err(|e| e.to_string())?;
                if !parsed.ignored_keys.is_empty() {
                    eprintln!(
                        "{}",
                        super::super::format_ignored_keys_warning(path, &parsed.ignored_keys)
                    );
                }
                if let Some(url) = parsed.config.box_art_index_url {
                    super::super::art_url(&url)?;
                }
                toml::from_str::<toml::Table>(&text).map_err(|e| e.to_string())?
            }
            None => toml::Table::new(),
        };
        if let Some(preset) = self.preset {
            table.insert(
                "preset".into(),
                toml::Value::String(preset.to_possible_value().unwrap().get_name().to_owned()),
            );
        }
        if table.is_empty() && self.config.is_none() {
            return Ok(None);
        }
        toml::to_string_pretty(&table)
            .map(Some)
            .map_err(|e| e.to_string())
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut temp =
        tempfile::NamedTempFile::new_in(path.parent().unwrap()).map_err(|e| e.to_string())?;
    temp.write_all(bytes).map_err(|e| e.to_string())?;
    temp.persist(path).map_err(|e| e.to_string())?;
    Ok(())
}

const RECOMPILE_JOBS_ENV: &str = "FN64_RECOMPILE_JOBS";

/// Default compiler worker count for one CLI build, matching `fn64-discover`'s
/// `default_shard_compile_jobs`: use all available cores up to 8, and reserve
/// 2 cores above 8 so high-core hosts stay responsive during parallel compiles.
fn default_compile_jobs(available_parallelism: usize) -> usize {
    if available_parallelism <= 8 {
        available_parallelism.max(1)
    } else {
        available_parallelism.saturating_sub(2).max(8)
    }
}

fn host_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
}

fn resolve_compile_jobs_with(
    cli_jobs: Option<std::num::NonZeroUsize>,
    env_value: Option<&std::ffi::OsStr>,
    available_parallelism: usize,
) -> Result<usize> {
    if let Some(jobs) = cli_jobs {
        return Ok(jobs.get());
    }
    if let Some(raw) = env_value {
        let text = raw
            .to_str()
            .ok_or_else(|| format!("{RECOMPILE_JOBS_ENV} is not valid UTF-8"))?;
        return match text.parse::<std::num::NonZeroUsize>() {
            Ok(jobs) => Ok(jobs.get()),
            Err(_) => Err(format!(
                "{RECOMPILE_JOBS_ENV} must be a positive integer, got {text:?}"
            )),
        };
    }
    Ok(default_compile_jobs(available_parallelism))
}

fn resolve_compile_jobs(cli_jobs: Option<std::num::NonZeroUsize>) -> Result<usize> {
    let env_value = crate::cli::process_env_os(RECOMPILE_JOBS_ENV);
    resolve_compile_jobs_with(cli_jobs, env_value.as_deref(), host_parallelism())
}

fn host() -> Result<Target> {
    Target::from_str(std::env::consts::OS, false)
}

pub(super) fn recompile(args: Recompile, paths: &ProfilePaths, json: bool) -> Result<Value> {
    if args.run && args.input.is_dir() {
        return Err("--run requires a single ROM.".into());
    }
    if (args.patch.is_some() || args.mod_profile.is_some()) && args.input.is_dir() {
        return Err("--patch and --mod-profile require a single ROM input.".into());
    }
    if args.into_app_cache
        && !args.pack_standalone
        && (args.defaults.config.is_some() || args.defaults.preset.is_some())
    {
        return Err("--into-app-cache uses the profile fn64.toml. Use --out or --pack-standalone with --config or --preset.".into());
    }
    let defaults = args.defaults.text()?;
    let jobs = resolve_compile_jobs(args.jobs)?;
    let cli_shard_backend = args.shard_backend.map(CliShardBackend::as_str);
    let env_shard_backend = crate::cli::process_env_os("FN64_SHARD_BACKEND");
    crate::aot_manager::cli_build::resolve_requested_shard_backend(
        cli_shard_backend,
        env_shard_backend.as_deref(),
    )?;
    let root = args.out.unwrap_or_else(|| PathBuf::from("fn64-builds"));
    let compiler = Compiler::open_with_shard_backend_and_env(
        paths,
        (!args.into_app_cache).then_some(&root),
        jobs,
        cli_shard_backend,
        env_shard_backend.as_deref(),
    );
    batch(
        &args.input,
        args.recursive,
        args.patch.as_deref(),
        args.mod_profile.as_deref(),
        paths,
        |source, resolved| {
            let image = &resolved.image;
            if !json && extension(source) == "zip" {
                eprintln!("Reading archived ROM from {}", source.display());
            }
            let compiler = compiler.as_ref().map_err(Clone::clone)?;
            let built = compiler
                .compile_with_provenance(image, resolved.provenance.clone(), args.resume, |stage| {
                    if !json {
                        eprintln!("{}: {stage}", source.display());
                    }
                })
                .map_err(|e| e.to_string())?;
            let folder = built.executable.parent().unwrap();
            let config = folder.join("fn64.toml");
            let mut row = json!({
                "status": if built.resumed { "resumed" } else { "built" },
                "output": built.executable.to_string_lossy(),
                "functions": built.summary.functions,
                "native_percent": built.summary.native_percent
            });
            if args.pack_standalone {
                let dest = if args.into_app_cache {
                    root.join(&image.sha256)
                } else {
                    folder.to_owned()
                };
                let bundled = if defaults.is_none() && !args.into_app_cache && config.is_file() {
                    Some(fs::read_to_string(&config).map_err(|e| e.to_string())?)
                } else {
                    None
                };
                let bundle = package(
                    &built.executable,
                    image,
                    &dest,
                    args.target.unwrap_or(host()?),
                    args.romless,
                    Publish::Standalone {
                        resume: args.resume && built.resumed,
                    },
                    defaults.as_deref().or(bundled.as_deref()),
                    paths,
                )?;
                row["bundle"] = json!(bundle.to_string_lossy());
            }
            if !args.into_app_cache {
                if let Some(text) = &defaults {
                    write_file(&config, text.as_bytes())?;
                }
                let source = fs::canonicalize(source).map_err(|e| e.to_string())?;
                let mut metadata =
                    json!({"source":source.to_string_lossy(), "sha256":image.sha256});
                if let Some(patch_path) = &args.patch {
                    let abs_patch = fs::canonicalize(patch_path).map_err(|e| e.to_string())?;
                    metadata["source_sha256"] = json!(resolved.source_sha256);
                    metadata["patch"] = json!(abs_patch.to_string_lossy());
                    if let Some(patch_sha) = &resolved.patch_sha256 {
                        metadata["patch_sha256"] = json!(patch_sha);
                    }
                }
                if let Some(profile_path) = &args.mod_profile {
                    let abs_profile = fs::canonicalize(profile_path).map_err(|e| e.to_string())?;
                    metadata["source_sha256"] = json!(resolved.source_sha256);
                    metadata["mod_profile"] = json!(abs_profile.to_string_lossy());
                    if let Some(receipt_sha) = &resolved.mod_profile_receipt_sha256 {
                        metadata["mod_profile_receipt_sha256"] = json!(receipt_sha);
                    }
                }
                write_file(&folder.join("game.json"), metadata.to_string().as_bytes())?;
            }
            if args.run {
                let mut cmd = Process::new(&built.executable);
                cmd.arg("play").arg(source);
                if let Some(patch_path) = &args.patch {
                    cmd.arg("--patch").arg(patch_path);
                }
                if let Some(profile_path) = &args.mod_profile {
                    cmd.arg("--mod-profile").arg(profile_path);
                }
                if !args.into_app_cache && config.is_file() {
                    cmd.arg("--config").arg(config);
                }
                if paths.is_isolated() {
                    cmd.arg("--profile-dir")
                        .arg(paths.saves_dir().parent().unwrap());
                }
                if json {
                    cmd.stdout(Stdio::null());
                }
                cmd.spawn()
                    .map_err(|e| format!("Cannot launch game: {e}"))?;
            }
            Ok(row)
        },
    )
}

pub(super) fn pack(args: Pack, paths: &ProfilePaths, json: bool) -> Result<Value> {
    let out = args.out.unwrap_or_else(|| PathBuf::from("fn64-packages"));
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let defaults = args.defaults.text()?;
    let (binary, resolved) = if is_rom(&args.input) {
        if args.rom.is_some() {
            return Err("Use --rom only with a native executable.".into());
        }
        let resolved = resolve_cli_rom(
            &args.input,
            args.patch.as_deref(),
            args.mod_profile.as_deref(),
            paths,
            true,
        )?;
        let jobs = resolve_compile_jobs(None)?;
        let compiler = Compiler::open(paths, Some(temp.path()), jobs)?;
        let built = compiler
            .compile_with_provenance(&resolved.image, resolved.provenance.clone(), false, |s| {
                if !json {
                    eprintln!("{s}");
                }
            })
            .map_err(|e| e.to_string())?;
        (built.executable, resolved)
    } else {
        let folder = args.input.parent().ok_or("Expected a native executable.")?;
        let sidecar: Value = fs::read(folder.join("game.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let rom = args
            .rom
            .or_else(|| sidecar["source"].as_str().map(PathBuf::from))
            .ok_or("Supply --rom <PATH> for this executable.")?;
        let (patch, mod_profile) = if args.patch.is_some() || args.mod_profile.is_some() {
            (args.patch, args.mod_profile)
        } else {
            (
                sidecar["patch"].as_str().map(PathBuf::from),
                sidecar["mod_profile"].as_str().map(PathBuf::from),
            )
        };
        let resolved =
            resolve_cli_rom(&rom, patch.as_deref(), mod_profile.as_deref(), paths, true)?;
        if sidecar["sha256"]
            .as_str()
            .is_some_and(|id| id != resolved.image.sha256)
        {
            return Err("This executable belongs to another ROM.".into());
        }
        (args.input, resolved)
    };
    let image = &resolved.image;
    let config = binary.with_file_name("fn64.toml");
    let defaults = match defaults {
        None if config.is_file() => Some(fs::read_to_string(config).map_err(|e| e.to_string())?),
        text => text,
    };
    let bundle = package(
        &binary,
        image,
        &out,
        args.target,
        args.romless,
        Publish::Pack {
            audit: args.audit_rom,
        },
        defaults.as_deref(),
        paths,
    )?;
    let mut response = json!({
        "output": bundle.to_string_lossy(),
        "sha256": image.sha256,
        "romless": args.romless,
    });
    if resolved.provenance.is_some() {
        response["source_sha256"] = json!(resolved.source_sha256);
    }
    if let Some(patch_sha) = resolved.patch_sha256 {
        response["patch_sha256"] = json!(patch_sha);
    }
    if let Some(receipt_sha) = resolved.mod_profile_receipt_sha256 {
        response["mod_profile_receipt_sha256"] = json!(receipt_sha);
    }
    Ok(response)
}

enum Publish {
    Pack { audit: bool },
    Standalone { resume: bool },
}

#[allow(clippy::too_many_arguments)]
fn package(
    binary: &Path,
    image: &NormalizedRomImage,
    out: &Path,
    target: Target,
    romless: bool,
    publish: Publish,
    config: Option<&str>,
    paths: &ProfilePaths,
) -> Result<PathBuf> {
    let receipt = binary.with_extension("json");
    let receipt = fs::read(&receipt)
        .ok()
        .and_then(|data| serde_json::from_slice::<Value>(&data).ok());
    if let Some(name) = binary
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("fn64-"))
    {
        if name.len() == 64 && name != image.sha256 {
            return Err("This native executable belongs to another ROM.".into());
        }
    }
    let digest = receipt
        .as_ref()
        .and_then(|r| r["executable_sha256"].as_str());
    let record = if let Publish::Standalone { resume } = publish {
        let record = bundle::Record::new(
            out,
            target,
            image,
            digest.ok_or("Missing executable digest.")?,
            romless,
            config,
        )?;
        if resume && record.matches()? {
            return record.path.canonicalize().map_err(|e| e.to_string());
        }
        Some(record)
    } else {
        None
    };
    let scripts = paths
        .aot_engine_dir()
        .join(crate::aot_manager::cli_build::expected_revision().unwrap_or_default())
        .join("scripts");
    let script = [
        scripts,
        #[cfg(debug_assertions)]
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts"),
        #[cfg(debug_assertions)]
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../scripts"),
    ]
    .into_iter()
    .map(|p| p.join("fn64-pack.py"))
    .find(|p| p.is_file())
    .ok_or("Cannot find fn64-pack.py. Reinstall the desktop tools.")?;
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let rom = temp.path().join("game.z64");
    fs::write(&rom, &image.bytes).map_err(|e| e.to_string())?;
    let identity = temp.path().join("identity");
    crate::app_identity::export(&rom, &identity).map_err(|e| e.to_string())?;
    let mut cmd = Process::new("python3");
    cmd.arg(script)
        .arg("--target")
        .arg(target.to_possible_value().unwrap().get_name())
        .arg("--shell")
        .arg(binary)
        .arg("--native")
        .arg("--identity-dir")
        .arg(identity)
        .arg("--output-dir")
        .arg(out);
    if let Some(digest) = digest {
        cmd.arg("--expect-shell-sha256").arg(digest);
    }
    if romless {
        cmd.arg("--romless");
    } else {
        cmd.arg("--rom").arg(&rom);
    }
    if matches!(publish, Publish::Pack { audit: true }) {
        cmd.arg("--audit-rom").arg(&rom);
    }
    if let Some(text) = config {
        let path = temp.path().join("fn64.toml");
        fs::write(&path, text).map_err(|e| e.to_string())?;
        cmd.arg("--config").arg(path);
    }
    let result = cmd
        .output()
        .map_err(|e| format!("Cannot start packager: {e}"))?;
    if !result.status.success() {
        return Err(String::from_utf8_lossy(&result.stderr)
            .lines()
            .last()
            .unwrap_or("Packaging failed")
            .to_owned());
    }
    if let Some(record) = record {
        record.save()?;
        return record.path.canonicalize().map_err(|e| e.to_string());
    }
    String::from_utf8_lossy(&result.stdout)
        .lines()
        .last()
        .map(PathBuf::from)
        .ok_or("Packager did not report an output path.".into())
}

#[cfg(test)]
#[test]
fn compile_jobs_defaults_to_auto_parallelism_and_honors_overrides() {
    use std::ffi::OsStr;
    use std::num::NonZeroUsize;

    for (cores, expected) in [
        (0, 1),
        (1, 1),
        (2, 2),
        (4, 4),
        (8, 8),
        (9, 8),
        (10, 8),
        (12, 10),
        (14, 12),
        (18, 16),
        (24, 22),
    ] {
        assert_eq!(default_compile_jobs(cores), expected, "cores={cores}");
        assert_eq!(
            resolve_compile_jobs_with(None, None, cores).unwrap(),
            expected,
            "default resolve for cores={cores}"
        );
    }

    let live_cores = host_parallelism();
    let live_default = resolve_compile_jobs_with(None, None, live_cores).unwrap();
    assert!(live_default >= 1);
    if live_cores > 1 {
        assert!(
            live_default > 1,
            "multi-core host ({live_cores} cores) should default to > 1 job, got {live_default}"
        );
    }

    // Explicit --jobs overrides both default auto-parallelism and env.
    assert_eq!(
        resolve_compile_jobs_with(NonZeroUsize::new(1), None, 24).unwrap(),
        1
    );
    assert_eq!(
        resolve_compile_jobs_with(NonZeroUsize::new(4), None, 24).unwrap(),
        4
    );
    assert_eq!(
        resolve_compile_jobs_with(NonZeroUsize::new(1), Some(OsStr::new("6")), 24).unwrap(),
        1
    );
    assert_eq!(
        resolve_compile_jobs_with(NonZeroUsize::new(4), Some(OsStr::new("invalid")), 24).unwrap(),
        4
    );

    // FN64_RECOMPILE_JOBS overrides the default when --jobs is omitted.
    assert_eq!(
        resolve_compile_jobs_with(None, Some(OsStr::new("1")), 24).unwrap(),
        1
    );
    assert_eq!(
        resolve_compile_jobs_with(None, Some(OsStr::new("6")), 24).unwrap(),
        6
    );

    for bad in ["0", "-1", "", " 4", "4 ", "abc", "4.0"] {
        assert!(
            resolve_compile_jobs_with(None, Some(OsStr::new(bad)), 24).is_err(),
            "FN64_RECOMPILE_JOBS={bad:?} must be rejected"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bad_utf8 = OsStr::from_bytes(b"\xff");
        assert!(resolve_compile_jobs_with(None, Some(bad_utf8), 24).is_err());
    }
}

#[cfg(all(test, unix))]
#[test]
fn unified_cli_batch_reports_invalid_filename_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let paths = ProfilePaths::resolve(Some(dir.path()));
    let path = Path::new(std::ffi::OsStr::from_bytes(b"missing\xff.z64"));
    let report = batch(path, false, None, None, &paths, |_, _| unreachable!()).unwrap();
    assert_eq!(report["failed"], 1);
    assert_eq!(report["results"][0]["source"], "missing\u{fffd}.z64");
}

#[cfg(all(test, unix))]
#[test]
fn cli_recompile_and_pack_work_end_to_end_with_soft_patched_v64_rom() {
    use clap::Parser as _;
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let profile_dir = dir.path().join("profile");
    let paths = ProfilePaths::resolve(Some(&profile_dir));
    let rev = crate::aot_manager::cli_build::expected_revision()
        .expect("build has revision stamp in test");
    let engine_dir = paths.aot_engine_dir().join(rev);
    fs::create_dir_all(&engine_dir).unwrap();
    fs::write(engine_dir.join("shell.jsonl"), b"{}\n").unwrap();
    let bin_dir = engine_dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let rustc = bin_dir.join("rustc");
    fs::write(&rustc, "#!/bin/sh\necho \"rustc 1.100.0 (test 2026-06-01)\"\n").unwrap();
    fs::set_permissions(&rustc, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        engine_dir.join("engine.json"),
        json!({
            "revision": rev,
            "toolchain_bin": bin_dir,
        })
        .to_string(),
    )
    .unwrap();
    let builder = engine_dir.join("fn64-discover");
    let builder_script = format!(
        "#!/bin/sh\n\
         while [ $# -gt 0 ]; do\n\
           [ \"$1\" = --out ] && OUT=$2\n\
           [ \"$1\" = --rom ] && ROM=$2\n\
           [ \"$1\" = --profile ] && AS_PROFILE=$2\n\
           [ \"$1\" = --overlays ] && AS_OVERLAYS=$2\n\
           shift\n\
         done\n\
         SHA=$(shasum -a 256 \"$ROM\" | cut -c1-64)\n\
         printf '#!/bin/sh\\n# synthetic-native-%s\\n' \"$SHA\" > \"$OUT\"\n\
         chmod +x \"$OUT\"\n\
         echo '{{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"built\",\"rom_sha256\":\"'\"$SHA\"'\",\"profile\":\"'\"$AS_PROFILE\"'\",\"overlay_policy\":\"'\"$AS_OVERLAYS\"'\",\"timing_revision\":\"{}\",\"fn64_sha\":\"{rev}\",\"dirty\":\"false\",\"build_secs\":0.1,\"functions\":4,\"native_words\":16,\"staged_words\":16}}'\n",
        fn64_boot_harness::field_replay::TIMING_REVISION
    );
    fs::write(&builder, builder_script).unwrap();
    fs::set_permissions(&builder, fs::Permissions::from_mode(0o755)).unwrap();

    // Deterministic high-entropy synthetic ROM so `--audit-rom` exercises real
    // clean-IP window sampling end-to-end.
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut base_z64 = vec![0u8; 0x4000];
    for byte in &mut base_z64 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        *byte = (state >> 56) as u8;
    }
    base_z64[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    base_z64[0x20..0x34].fill(b' ');
    base_z64[0x20..0x29].copy_from_slice(b"CLISYNTH ");
    base_z64[0x3e] = b'E';
    let base_sha = format!("{:x}", Sha256::digest(&base_z64));

    // Byte-swap base ROM to .v64 to verify normalization + immutability on disk.
    let mut base_v64 = base_z64.clone();
    for pair in base_v64.as_chunks_mut::<2>().0 {
        pair.swap(0, 1);
    }
    let rom_path = dir.path().join("base.v64");
    fs::write(&rom_path, &base_v64).unwrap();

    let mut ips = Vec::from(&b"PATCH"[..]);
    ips.extend_from_slice(&[0x00, 0x00, 0x20, 0x00, 0x08]);
    ips.extend_from_slice(b"CLIPATCH");
    ips.extend_from_slice(b"EOF");
    let patch_path = dir.path().join("mod.ips");
    fs::write(&patch_path, &ips).unwrap();

    let mut expected_derived = base_z64.clone();
    expected_derived[0x20..0x28].copy_from_slice(b"CLIPATCH");
    let derived_sha = format!("{:x}", Sha256::digest(&expected_derived));
    assert_ne!(base_sha, derived_sha);

    // 1. Directory input with `--patch` fails closed.
    let dir_cli = Cli::parse_from([
        "fn64",
        "recompile",
        dir.path().to_str().unwrap(),
        "--patch",
        patch_path.to_str().unwrap(),
    ]);
    let Command::Recompile(dir_args) = dir_cli.command.unwrap() else {
        unreachable!()
    };
    assert!(recompile(dir_args, &paths, true).is_err());

    // 2. `fn64 recompile base.v64 --patch mod.ips --out <out>` builds under `<out>/<derived_sha>/`.
    let out_dir = dir.path().join("builds");
    let rec_cli = Cli::parse_from([
        "fn64",
        "recompile",
        rom_path.to_str().unwrap(),
        "--patch",
        patch_path.to_str().unwrap(),
        "--out",
        out_dir.to_str().unwrap(),
    ]);
    let Command::Recompile(rec_args) = rec_cli.command.unwrap() else {
        unreachable!()
    };
    let report = recompile(rec_args, &paths, true).expect("soft-patched recompile");
    assert_eq!(report["built"], 1);
    assert_eq!(report["failed"], 0);
    assert_eq!(report["results"][0]["sha256"], derived_sha);
    assert_eq!(report["results"][0]["source_sha256"], base_sha);
    let built_exe = out_dir.join(&derived_sha).join(format!("fn64-{derived_sha}"));
    assert!(built_exe.is_file(), "missing {}", built_exe.display());
    assert!(
        !out_dir.join(&base_sha).exists(),
        "base ROM cache directory must stay isolated"
    );
    let receipt: Value = serde_json::from_slice(
        &fs::read(out_dir.join(&derived_sha).join(format!("fn64-{derived_sha}.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["provenance"]["kind"], "soft_patch");
    assert_eq!(receipt["provenance"]["source_sha256"], base_sha);
    assert_eq!(receipt["provenance"]["derived_sha256"], derived_sha);

    // 3. `fn64 pack <built_exe> --target linux --romless --audit-rom --out <pkgs>`
    //    reads provenance from `game.json` and packages cleanly with zero ROM bytes.
    let pkg_dir = dir.path().join("packages");
    let pack_cli = Cli::parse_from([
        "fn64",
        "pack",
        built_exe.to_str().unwrap(),
        "--target",
        "linux",
        "--romless",
        "--audit-rom",
        "--out",
        pkg_dir.to_str().unwrap(),
    ]);
    let Command::Pack(pack_args) = pack_cli.command.unwrap() else {
        unreachable!()
    };
    let pack_report = pack(pack_args, &paths, true).expect("soft-patched pack");
    assert_eq!(pack_report["sha256"], derived_sha);
    assert_eq!(pack_report["source_sha256"], base_sha);
    assert_eq!(pack_report["romless"], true);
    assert!(Path::new(pack_report["output"].as_str().unwrap()).exists());

    // Base .v64 ROM on disk is 100% untouched.
    assert_eq!(fs::read(&rom_path).unwrap(), base_v64);
}

#[cfg(all(test, unix))]
#[test]
fn cli_recompile_and_pack_require_mod_profile_approval_while_inspect_stays_open() {
    use clap::Parser as _;

    let dir = tempfile::tempdir().unwrap();
    let profile_root = dir.path().join("profile");
    let paths = ProfilePaths::resolve(Some(&profile_root));

    // Minimal ELF-bootable synthetic ROM so `resolve_mod_profile` succeeds.
    let mut base_z64 = vec![0x22u8; 0x4000];
    base_z64[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    base_z64[0x20..0x34].fill(b' ');
    base_z64[0x20..0x29].copy_from_slice(b"MODCLITST");
    base_z64[0x3e] = b'E';
    let elf = &mut base_z64[0x1900..];
    elf[0..6].copy_from_slice(&[0x7f, b'E', b'L', b'F', 1, 2]);
    elf[0x10..0x14].copy_from_slice(&[0, 2, 0, 8]);
    let entry: u32 = 0x8000_0400;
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
    let base_sha = format!("{:x}", Sha256::digest(&base_z64));
    let rom_path = dir.path().join("base.z64");
    fs::write(&rom_path, &base_z64).unwrap();

    let mut ips = Vec::from(&b"PATCH"[..]);
    ips.extend_from_slice(&[0x00, 0x00, 0x20, 0x00, 0x04]);
    ips.extend_from_slice(b"MCLI");
    ips.extend_from_slice(b"EOF");
    let mut derived = base_z64.clone();
    derived[0x20..0x24].copy_from_slice(b"MCLI");
    let patch_sha = format!("{:x}", Sha256::digest(&ips));
    let derived_sha = format!("{:x}", Sha256::digest(&derived));

    let mod_dir = dir.path().join("mod");
    fs::create_dir_all(mod_dir.join("patches")).unwrap();
    fs::write(mod_dir.join("patches/p.ips"), &ips).unwrap();
    let profile_path = mod_dir.join("profile.toml");
    fs::write(
        &profile_path,
        format!(
            r#"schema = "fn64.mod-profile.v1"
id = "cli-approval-test"
source_sha256 = "{base_sha}"
output_sha256 = "{derived_sha}"

[[packages]]
id = "core"
version = "1.0.0"
dependencies = []
permissions = ["image.patch"]
settings = []
memory_rules = []

[[packages.patches]]
path = "patches/p.ips"
sha256 = "{patch_sha}"
format = "ips"
input_sha256 = "{base_sha}"
output_sha256 = "{derived_sha}"
"#
        ),
    )
    .unwrap();

    // `inspect --mod-profile` remains open without prior approval.
    let inspect_cli = Cli::parse_from([
        "fn64",
        "inspect",
        rom_path.to_str().unwrap(),
        "--mod-profile",
        profile_path.to_str().unwrap(),
    ]);
    let inspected = execute(inspect_cli.command.unwrap(), &paths, true).expect("inspect stays open");
    assert_eq!(inspected["sha256"], derived_sha);
    assert_eq!(inspected["source_sha256"], base_sha);

    // `recompile --mod-profile` and `pack --mod-profile` fail closed when unapproved.
    let rec_cli = Cli::parse_from([
        "fn64",
        "recompile",
        rom_path.to_str().unwrap(),
        "--mod-profile",
        profile_path.to_str().unwrap(),
        "--out",
        dir.path().join("out").to_str().unwrap(),
    ]);
    let Command::Recompile(rec_args) = rec_cli.command.unwrap() else {
        unreachable!()
    };
    let rec_report = recompile(rec_args, &paths, true).unwrap();
    assert_eq!(rec_report["failed"], 1);
    assert!(
        rec_report["results"][0]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("approval"),
        "{rec_report}"
    );

    let pack_cli = Cli::parse_from([
        "fn64",
        "pack",
        rom_path.to_str().unwrap(),
        "--mod-profile",
        profile_path.to_str().unwrap(),
        "--target",
        "linux",
        "--romless",
    ]);
    let Command::Pack(pack_args) = pack_cli.command.unwrap() else {
        unreachable!()
    };
    let pack_err = pack(pack_args, &paths, true).unwrap_err();
    assert!(pack_err.contains("approval"), "{pack_err}");
}

#[cfg(all(test, unix))]
#[test]
fn cli_recompile_resume_validates_shard_backend_and_rebuilds_on_mismatch() {
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let profile_dir = dir.path().join("profile");
    let paths = ProfilePaths::resolve(Some(&profile_dir));
    let rev = crate::aot_manager::cli_build::expected_revision()
        .expect("build has revision stamp in test");
    let engine_dir = paths.aot_engine_dir().join(rev);
    fs::create_dir_all(&engine_dir).unwrap();
    fs::write(engine_dir.join("shell.jsonl"), b"{}\n").unwrap();
    let bin_dir = engine_dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let rustc = bin_dir.join("rustc");
    fs::write(&rustc, "#!/bin/sh\necho \"rustc 1.100.0 (test 2026-06-01)\"\n").unwrap();
    fs::set_permissions(&rustc, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        engine_dir.join("engine.json"),
        json!({
            "revision": rev,
            "toolchain_bin": bin_dir,
        })
        .to_string(),
    )
    .unwrap();

    let calls_log = dir.path().join("builder-calls.log");
    let builder = engine_dir.join("fn64-discover");
    let builder_script = format!(
        "#!/bin/sh\n\
         BACKEND=auto\n\
         while [ $# -gt 0 ]; do\n\
           [ \"$1\" = --out ] && OUT=$2\n\
           [ \"$1\" = --rom ] && ROM=$2\n\
           [ \"$1\" = --profile ] && AS_PROFILE=$2\n\
           [ \"$1\" = --overlays ] && AS_OVERLAYS=$2\n\
           [ \"$1\" = --shard-backend ] && BACKEND=$2\n\
           shift\n\
         done\n\
         RESOLVED=$BACKEND\n\
         [ \"$RESOLVED\" = auto ] && RESOLVED=c\n\
         echo \"$RESOLVED\" >> \"{calls}\"\n\
         SHA=$(shasum -a 256 \"$ROM\" | cut -c1-64)\n\
         printf '#!/bin/sh\\n# backend=%s sha=%s\\n' \"$RESOLVED\" \"$SHA\" > \"$OUT\"\n\
         chmod +x \"$OUT\"\n\
         echo '{{\"schema\":\"fn64.aot-probe.build.v1\",\"status\":\"built\",\"rom_sha256\":\"'\"$SHA\"'\",\"profile\":\"'\"$AS_PROFILE\"'\",\"overlay_policy\":\"'\"$AS_OVERLAYS\"'\",\"timing_revision\":\"{timing}\",\"fn64_sha\":\"{rev}\",\"dirty\":\"false\",\"build_secs\":0.1,\"functions\":4,\"native_words\":16,\"staged_words\":16,\"shard_backend\":\"'\"$RESOLVED\"'\"}}'\n",
        calls = calls_log.display(),
        timing = fn64_boot_harness::field_replay::TIMING_REVISION
    );
    fs::write(&builder, builder_script).unwrap();
    fs::set_permissions(&builder, fs::Permissions::from_mode(0o755)).unwrap();

    let mut rom_bytes = vec![0x11u8; 0x2000];
    rom_bytes[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
    let image = fn64_rom_intake::normalize_rom_bytes(rom_bytes).unwrap();
    let out_root = dir.path().join("out");

    // 1. Seed a Rust-shard build in out_root.
    let rust_compiler =
        Compiler::open_with_shard_backend_and_env(&paths, Some(&out_root), 1, Some("rust"), None)
            .unwrap();
    let first = rust_compiler
        .compile_with_provenance_and_env(&image, None, false, None, |_| {})
        .unwrap();
    assert!(!first.resumed);
    assert_eq!(first.summary.shard_backend.as_deref(), Some("rust"));
    assert_eq!(fs::read_to_string(&calls_log).unwrap(), "rust\n");

    // 2. Invalid FN64_SHARD_BACKEND must fail BEFORE reusing the cached Rust binary.
    assert!(
        Compiler::open_with_shard_backend_and_env(
            &paths,
            Some(&out_root),
            1,
            None,
            Some(OsStr::new("bogus")),
        )
        .is_err()
    );
    let auto_compiler =
        Compiler::open_with_shard_backend_and_env(&paths, Some(&out_root), 1, None, None).unwrap();
    assert!(
        auto_compiler
            .compile_with_provenance_and_env(
                &image,
                None,
                true,
                Some(OsStr::new("bogus")),
                |_| {},
            )
            .is_err()
    );
    assert_eq!(fs::read_to_string(&calls_log).unwrap(), "rust\n");

    // 3. Explicit `--shard-backend rust --resume` reuses the cached Rust build without rebuilding.
    let reused_rust = rust_compiler
        .compile_with_provenance_and_env(&image, None, true, None, |_| {})
        .unwrap();
    assert!(reused_rust.resumed);
    assert_eq!(reused_rust.summary.shard_backend.as_deref(), Some("rust"));
    assert_eq!(fs::read_to_string(&calls_log).unwrap(), "rust\n");

    // 4. Explicit `--shard-backend c --resume` against the Rust-built cache MUST trigger a rebuild.
    let c_compiler =
        Compiler::open_with_shard_backend_and_env(&paths, Some(&out_root), 1, Some("c"), None)
            .unwrap();
    let rebuilt_c = c_compiler
        .compile_with_provenance_and_env(&image, None, true, None, |_| {})
        .unwrap();
    assert!(!rebuilt_c.resumed);
    assert_eq!(rebuilt_c.summary.shard_backend.as_deref(), Some("c"));
    assert_eq!(fs::read_to_string(&calls_log).unwrap(), "rust\nc\n");

    // 5. Explicit `--shard-backend c --resume` and `auto --resume` now reuse the C build.
    let reused_c = c_compiler
        .compile_with_provenance_and_env(&image, None, true, None, |_| {})
        .unwrap();
    assert!(reused_c.resumed);
    assert_eq!(reused_c.summary.shard_backend.as_deref(), Some("c"));
    let reused_auto = auto_compiler
        .compile_with_provenance_and_env(&image, None, true, None, |_| {})
        .unwrap();
    assert!(reused_auto.resumed);
    assert_eq!(reused_auto.summary.shard_backend.as_deref(), Some("c"));
    assert_eq!(fs::read_to_string(&calls_log).unwrap(), "rust\nc\n");

    // 6. Shared-cache refresh promotion: a Rust-built working active entry
    //    refreshed by a C-shard build and then promoted must NOT be reused by
    //    explicit `--shard-backend rust`, and MUST be recognized/reused by
    //    explicit `--shard-backend c` via its digest-bound metadata.
    let shared_rust =
        Compiler::open_with_shard_backend_and_env(&paths, None, 1, Some("rust"), None).unwrap();
    let shared_first = shared_rust
        .compile_with_provenance_and_env(&image, None, false, None, |_| {})
        .unwrap();
    assert!(!shared_first.resumed);
    assert_eq!(shared_first.summary.shard_backend.as_deref(), Some("rust"));
    let shared_dir = paths.aot_cache_dir().join(&image.sha256);
    let active_exe = shared_dir.join(format!("fn64-{}", image.sha256));
    let active_receipt = shared_dir.join(format!("fn64-{}.json", image.sha256));
    let active_trial = shared_dir.join("trial.json");
    let rust_exe_sha = format!("{:x}", Sha256::digest(fs::read(&active_exe).unwrap()));
    // Mark the active Rust build as trial-passed so a shared C rebuild takes
    // the refresh staging branch (`commit_refresh`).
    fs::write(
        &active_trial,
        json!({
            "schema": "fn64.native-game-trial.v1",
            "executable_sha256": rust_exe_sha,
            "attempts": 1,
            "passed": { "fields": 120, "flat": false },
        })
        .to_string(),
    )
    .unwrap();

    let shared_c =
        Compiler::open_with_shard_backend_and_env(&paths, None, 1, Some("c"), None).unwrap();
    let staged_refresh = shared_c
        .compile_with_provenance_and_env(&image, None, true, None, |_| {})
        .unwrap();
    assert!(!staged_refresh.resumed);
    assert_eq!(staged_refresh.summary.shard_backend.as_deref(), Some("c"));
    assert!(staged_refresh.executable.starts_with(shared_dir.join("refresh")));

    // Simulate `Cache::promote_refresh`: swap refresh executable + receipt over
    // the active build and clear `refresh/` without rewriting `summary.json`.
    let refresh_dir = shared_dir.join("refresh");
    let refresh_exe = refresh_dir.join(format!("fn64-{}", image.sha256));
    let refresh_receipt = refresh_dir.join(format!("fn64-{}.json", image.sha256));
    let c_exe_sha = format!("{:x}", Sha256::digest(fs::read(&refresh_exe).unwrap()));
    assert_ne!(rust_exe_sha, c_exe_sha);
    fs::rename(&refresh_exe, &active_exe).unwrap();
    fs::rename(&refresh_receipt, &active_receipt).unwrap();
    fs::write(
        &active_trial,
        json!({
            "schema": "fn64.native-game-trial.v1",
            "executable_sha256": c_exe_sha,
            "attempts": 1,
            "passed": { "fields": 120, "flat": false },
        })
        .to_string(),
    )
    .unwrap();
    fs::remove_dir_all(&refresh_dir).unwrap();

    // After promotion, explicit `--shard-backend c` recognizes & reuses the promoted C build!
    let calls_before = fs::read_to_string(&calls_log).unwrap();
    let reused_promoted_c = shared_c
        .compile_with_provenance_and_env(&image, None, true, None, |_| {})
        .unwrap();
    assert!(reused_promoted_c.resumed);
    assert_eq!(reused_promoted_c.summary.shard_backend.as_deref(), Some("c"));
    assert_eq!(
        reused_promoted_c.summary.executable_sha256.as_deref(),
        Some(c_exe_sha.as_str())
    );
    assert_eq!(fs::read_to_string(&calls_log).unwrap(), calls_before);

    // And explicit `--shard-backend rust` MUST NOT reuse the promoted C build!
    let rebuild_rust = shared_rust
        .compile_with_provenance_and_env(&image, None, true, None, |_| {})
        .unwrap();
    assert!(!rebuild_rust.resumed);
    assert_eq!(rebuild_rust.summary.shard_backend.as_deref(), Some("rust"));
    assert_eq!(
        fs::read_to_string(&calls_log).unwrap(),
        format!("{calls_before}rust\n")
    );
}
