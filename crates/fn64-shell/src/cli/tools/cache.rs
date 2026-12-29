use super::*;
use std::fs;
use std::io;

#[derive(Debug, Subcommand)]
pub(in crate::cli) enum Action {
    List,
    /// Remove generated data. The running engine is always preserved.
    Clean {
        /// Preserve current builds and Quick Launch snapshots.
        #[arg(long)]
        keep_current: bool,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Engine,
    Game,
    Snapshot,
}

struct Entry {
    path: PathBuf,
    kind: Kind,
    current: bool,
    bytes: u64,
}

const SNAPSHOTS: [&str; 3] = [
    "quick-launch.state",
    "quick-launch.png",
    "quick-launch.meta.json",
];

fn children(dir: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => fs::read_dir(dir)?.map(|e| e.map(|e| e.path())).collect(),
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(vec![]),
    }
}

fn size(path: &Path) -> io::Result<u64> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        other => other?,
    };
    if meta.is_file() {
        return Ok(meta.len());
    }
    if !meta.is_dir() {
        return Ok(0);
    }
    children(path)?
        .iter()
        .try_fold(0, |sum, p| Ok(sum + size(p)?))
}

fn metadata(path: &Path) -> Value {
    if !path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 1_048_576)
    {
        return Value::Null;
    }
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn inventory(paths: &ProfilePaths, revision: Option<&str>) -> io::Result<Vec<Entry>> {
    let mut entries = vec![];
    for (root, kind) in [
        (paths.aot_engine_dir(), Kind::Engine),
        (paths.aot_cache_dir(), Kind::Game),
        (paths.states_dir(), Kind::Snapshot),
    ] {
        for path in children(&root)? {
            if !fs::symlink_metadata(&path)?.is_dir() {
                continue;
            }
            let Some(id) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if id.len() != (if kind == Kind::Engine { 40 } else { 64 })
                || !id.bytes().all(|b| b.is_ascii_hexdigit())
            {
                continue;
            }
            let (current, bytes) = match kind {
                Kind::Snapshot => (
                    true,
                    SNAPSHOTS
                        .iter()
                        .try_fold(0u64, |sum, name| size(&path.join(name)).map(|n| sum + n))?,
                ),
                Kind::Engine => {
                    let manifest = metadata(&path.join("engine.json"));
                    (
                        revision.is_none_or(|r| r == id) || manifest["revision"] != id,
                        size(&path)?,
                    )
                }
                Kind::Game => {
                    let receipt = metadata(&path.join(format!("fn64-{id}.json")));
                    (
                        revision.is_none_or(|r| {
                            receipt["engine_revision"].as_str().is_none_or(|v| v == r)
                        }),
                        size(&path)?,
                    )
                }
            };
            if bytes != 0 {
                entries.push(Entry {
                    path,
                    kind,
                    current,
                    bytes,
                });
            }
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => fs::remove_file(path),
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// Only compiler products are disposable. Preserve unknown files, including
// anything a player has put under an engine's target directory.
fn prune_target(dir: &Path) -> io::Result<()> {
    for file in children(dir)? {
        let meta = fs::symlink_metadata(&file)?;
        if meta.is_dir() {
            prune_target(&file)?;
        } else if meta.is_file()
            && matches!(
                file.extension().and_then(|s| s.to_str()),
                Some(
                    "rlib"
                        | "rmeta"
                        | "o"
                        | "a"
                        | "dylib"
                        | "so"
                        | "dll"
                        | "lib"
                        | "pdb"
                        | "d"
                        | "stamp"
                        | "lock"
                        | "timestamp"
                )
            )
        {
            remove_file(&file)?;
        }
    }
    if fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) && fs::read_dir(dir)?.next().is_none() {
        fs::remove_dir(dir)?;
    }
    Ok(())
}

fn clean(entry: &Entry) -> io::Result<()> {
    let dir = &entry.path;
    match entry.kind {
        Kind::Engine => {
            prune_target(&dir.join("target"))?;
            let scripts = dir.join("scripts");
            if scripts.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                for name in [
                    "fn64-pack.py",
                    "package-macos-game.py",
                    "macos-game-launcher.m",
                    "clean-ip-bundle-audit.py",
                    "rom-content-audit-search.py",
                ] {
                    remove_file(&scripts.join(name))?;
                }
            }
            for name in [
                "fn64-discover",
                "fn64-discover.exe",
                "generator.jsonl",
                "shell.jsonl",
                "engine.json",
            ] {
                remove_file(&dir.join(name))?;
            }
            if fs::read_dir(dir)?.next().is_none() {
                fs::remove_dir(dir)?;
            }
        }
        Kind::Snapshot => {
            for name in SNAPSHOTS {
                remove_file(&dir.join(name))?;
            }
        }
        Kind::Game => {
            #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
            crate::aot_manager::cli_build::prune(dir)?;
            #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
            return Err(io::Error::other(
                "Use a desktop build to clean native games.",
            ));
        }
    }
    Ok(())
}

pub(super) fn usage(paths: &ProfilePaths) -> Result<u64> {
    Ok(inventory(paths, None)
        .map_err(|e| e.to_string())?
        .iter()
        .map(|e| e.bytes)
        .sum())
}

pub(super) fn report(paths: &ProfilePaths, action: Action) -> Result<Value> {
    #[cfg(all(fn64_runtime_rom, not(fn64_game_linked)))]
    let revision = crate::aot_manager::cli_build::expected_revision();
    #[cfg(not(all(fn64_runtime_rom, not(fn64_game_linked))))]
    let revision = None;
    report_for(paths, action, revision)
}

fn report_for(paths: &ProfilePaths, action: Action, revision: Option<&str>) -> Result<Value> {
    let mut rows = vec![];
    let mut total = 0;
    for entry in inventory(paths, revision).map_err(|e| e.to_string())? {
        total += entry.bytes;
        let decision = match action {
            Action::List => "listed",
            Action::Clean { keep_current, .. }
                if entry.current && (keep_current || entry.kind == Kind::Engine) =>
            {
                "kept"
            }
            Action::Clean { dry_run: true, .. } => "would prune",
            Action::Clean { .. } => {
                clean(&entry).map_err(|e| format!("{}: {e}", entry.path.display()))?;
                "pruned"
            }
        };
        rows.push(json!({"path":entry.path.to_string_lossy(),"bytes":entry.bytes,"action":decision,
            "kind":match entry.kind {Kind::Engine=>"engine",Kind::Game=>"game",Kind::Snapshot=>"quick-launch"}}));
    }
    Ok(json!({"entries":rows,"bytes":total}))
}
