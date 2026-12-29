use super::*;
mod bundle;
use crate::aot_manager::cli_build::Compiler;
use fn64_rom_intake::{ingest_rom_file, NormalizedRomImage};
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
    mut build: impl FnMut(&Path, &NormalizedRomImage) -> Result<Value>,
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
        let mut row = match ingest_rom_file(&source) {
            Err(error) => json!({"status":"failed","error":error.to_string()}),
            Ok(image) => {
                let mut row = if seen.insert(image.sha256.clone()) {
                    build(&source, &image)
                        .unwrap_or_else(|error| json!({"status":"failed","error":error}))
                } else {
                    json!({"status":"duplicate"})
                };
                row["sha256"] = json!(image.sha256);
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
                let file: super::super::FileConfig =
                    toml::from_str(&text).map_err(|e| e.to_string())?;
                if let Some(url) = file.box_art_index_url {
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

fn host() -> Result<Target> {
    Target::from_str(std::env::consts::OS, false)
}

pub(super) fn recompile(args: Recompile, paths: &ProfilePaths, json: bool) -> Result<Value> {
    if args.run && args.input.is_dir() {
        return Err("--run requires a single ROM.".into());
    }
    if args.into_app_cache
        && !args.pack_standalone
        && (args.defaults.config.is_some() || args.defaults.preset.is_some())
    {
        return Err("--into-app-cache uses the profile fn64.toml. Use --out or --pack-standalone with --config or --preset.".into());
    }
    let defaults = args.defaults.text()?;
    let root = args.out.unwrap_or_else(|| PathBuf::from("fn64-builds"));
    let compiler = Compiler::open(
        paths,
        (!args.into_app_cache).then_some(&root),
        args.jobs.get(),
    );
    batch(&args.input, args.recursive, |source, image| {
        if !json && extension(source) == "zip" {
            eprintln!("Reading archived ROM from {}", source.display());
        }
        let compiler = compiler.as_ref().map_err(Clone::clone)?;
        let built = compiler
            .compile(image, args.resume, |stage| {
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
            let metadata = json!({"source":source.to_string_lossy(), "sha256":image.sha256});
            write_file(&folder.join("game.json"), metadata.to_string().as_bytes())?;
        }
        if args.run {
            let mut cmd = Process::new(&built.executable);
            cmd.arg("play").arg(source);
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
    })
}

pub(super) fn pack(args: Pack, paths: &ProfilePaths, json: bool) -> Result<Value> {
    let out = args.out.unwrap_or_else(|| PathBuf::from("fn64-packages"));
    let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let defaults = args.defaults.text()?;
    let (binary, image) = if is_rom(&args.input) {
        if args.rom.is_some() {
            return Err("Use --rom only with a native executable.".into());
        }
        let image = ingest_rom_file(&args.input).map_err(|e| e.to_string())?;
        let compiler = Compiler::open(paths, Some(temp.path()), 1)?;
        let built = compiler
            .compile(&image, false, |s| {
                if !json {
                    eprintln!("{s}");
                }
            })
            .map_err(|e| e.to_string())?;
        (built.executable, image)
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
        let image = ingest_rom_file(&rom).map_err(|e| e.to_string())?;
        if sidecar["sha256"]
            .as_str()
            .is_some_and(|id| id != image.sha256)
        {
            return Err("This executable belongs to another ROM.".into());
        }
        (args.input, image)
    };
    let config = binary.with_file_name("fn64.toml");
    let defaults = match defaults {
        None if config.is_file() => Some(fs::read_to_string(config).map_err(|e| e.to_string())?),
        text => text,
    };
    let bundle = package(
        &binary,
        &image,
        &out,
        args.target,
        args.romless,
        Publish::Pack {
            audit: args.audit_rom,
        },
        defaults.as_deref(),
        paths,
    )?;
    Ok(json!({"output":bundle.to_string_lossy(),"sha256":image.sha256,"romless":args.romless}))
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

#[cfg(all(test, unix))]
#[test]
fn unified_cli_batch_reports_invalid_filename_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let path = Path::new(std::ffi::OsStr::from_bytes(b"missing\xff.z64"));
    let report = batch(path, false, |_, _| unreachable!()).unwrap();
    assert_eq!(report["failed"], 1);
    assert_eq!(report["results"][0]["source"], "missing\u{fffd}.z64");
}
