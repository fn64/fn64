use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

const DEV_INTERPRETER_ARTIFACT_MARKER: &[u8] = b"fn64-cpu-runtime:dev-interpreter:artifact";

/// Symbols only `#[cfg(feature = "dev-interpreter")]` code defines and exports.
/// Several workspace members (`fn64-abi`, `fn64-cpu-runtime-codegen`, the
/// `aot-runtime` example crates) depend on `fn64-cpu-runtime` with
/// `default-features = false, features = ["aot-runtime"]`, so `target/<profile>`
/// routinely holds *both* a dev-interpreter rlib and one or more aot-runtime-only
/// rlibs side by side, all rebuilt together whenever shared source (e.g.
/// `runtime/host.rs`) changes.
///
/// [`DEV_INTERPRETER_ARTIFACT_MARKER`] bytes alone cannot tell those apart:
/// `src/lib.rs` embeds `src/dev_interpreter_artifact.rs` via `include_bytes!`
/// across all feature lanes, and rustc metadata can also retain source text of
/// disabled items, so the marker bytes appear in non-dev-interpreter rlibs too.
/// Confirmed by inspection on both debug and release builds: an
/// aot-runtime-only rlib contains the marker string yet exports neither
/// `run_bank` nor `DEV_INTERPRETER_ARTIFACT_MARKER` as defined symbols via `nm`.
const DEV_INTERPRETER_ONLY_SYMBOL: &str = "run_bank";
const DEV_INTERPRETER_MARKER_SYMBOL: &str = "DEV_INTERPRETER_ARTIFACT_MARKER";
const RUNTIME_CRATE_MANGLED_SUFFIX: &str = "_16fn64_cpu_runtime";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DevInterpreterLinkSpec {
    pub rlib: PathBuf,
    pub dependency_dirs: Vec<PathBuf>,
}

impl DevInterpreterLinkSpec {
    pub fn apply_to_rustc(&self, command: &mut Command) {
        let mut extern_arg = OsString::from("fn64_cpu_runtime=");
        extern_arg.push(&self.rlib);
        command.arg("--extern").arg(extern_arg);
        for dir in &self.dependency_dirs {
            let mut dep_arg = OsString::from("dependency=");
            dep_arg.push(dir);
            command.arg("-L").arg(dep_arg);
        }
    }
}

struct RlibCapabilities {
    disambiguators: BTreeSet<String>,
}

fn nm_output(path: &Path) -> Option<String> {
    let nm = std::env::var("NM").unwrap_or_else(|_| "nm".into());
    let output = Command::new(nm).arg(path).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn defined_nm_symbol(line: &str) -> Option<&str> {
    let mut parts = line.split_whitespace();
    let addr = parts.next()?;
    let kind = parts.next()?;
    let symbol = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let defined = kind.len() == 1
        && !matches!(kind, "U" | "u")
        && addr.bytes().all(|byte| byte.is_ascii_hexdigit());
    defined.then_some(symbol)
}

fn extract_runtime_disambiguators(nm_stdout: &str) -> BTreeSet<String> {
    let mut disambiguators = BTreeSet::new();
    for (idx, _) in nm_stdout.match_indices(RUNTIME_CRATE_MANGLED_SUFFIX) {
        let prefix = &nm_stdout[..idx];
        let tail = &prefix[prefix.len().saturating_sub(16)..];
        let cs_start = ["NtCs", "NvCs", "NcCs"]
            .iter()
            .filter_map(|tag| tail.rfind(tag).map(|pos| pos + 2))
            .max()
            .or_else(|| tail.rfind("Cs"));
        if let Some(pos) = cs_start {
            let disambig = &tail[pos..];
            if (3..=13).contains(&disambig.len())
                && disambig[2..]
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric())
            {
                disambiguators.insert(disambig.to_owned());
            }
        }
    }
    disambiguators
}

fn inspect_dev_interpreter_rlib(path: &Path) -> Option<RlibCapabilities> {
    let bytes = std::fs::read(path).ok()?;
    let has_marker_bytes = bytes
        .windows(DEV_INTERPRETER_ARTIFACT_MARKER.len())
        .any(|window| window == DEV_INTERPRETER_ARTIFACT_MARKER);
    if !has_marker_bytes {
        return None;
    }
    let nm_stdout = nm_output(path)?;
    let mut has_run_bank = false;
    let mut has_marker_symbol = false;
    for symbol in nm_stdout.lines().filter_map(defined_nm_symbol) {
        if symbol.contains(DEV_INTERPRETER_ONLY_SYMBOL) {
            has_run_bank = true;
        }
        if symbol.contains(DEV_INTERPRETER_MARKER_SYMBOL) {
            has_marker_symbol = true;
        }
    }
    if !(has_run_bank && has_marker_symbol) {
        return None;
    }
    Some(RlibCapabilities {
        disambiguators: extract_runtime_disambiguators(&nm_stdout),
    })
}

fn is_runtime_rlib_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("libfn64_cpu_runtime-") && name.ends_with(".rlib"))
}

fn rlibs_in_dir(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && is_runtime_rlib_name(path))
        .collect()
}

fn dir_has_linkable_rust_crate(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.filter_map(Result::ok).any(|entry| {
        let path = entry.path();
        path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| matches!(ext, "rlib" | "dylib" | "so" | "dll"))
    })
}

/// Detect Cargo's per-unit build-dir layout:
/// `.../target/<profile>/build/<pkg>/<unit_hash>/out`.
fn build_layout_roots(exe_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    if exe_dir.file_name()?.to_str()? != "out" {
        return None;
    }
    let unit_dir = exe_dir.parent()?;
    let pkg_dir = unit_dir.parent()?;
    let build_root = pkg_dir.parent()?;
    if build_root.file_name()?.to_str()? != "build" {
        return None;
    }
    Some((build_root.to_path_buf(), pkg_dir.to_path_buf()))
}

fn discover_artifacts(exe_dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    // Legacy flat layout: `target/<profile>/deps` holds both the test binary
    // and every workspace/dependency rlib side by side.
    let flat_rlibs = rlibs_in_dir(exe_dir);
    if !flat_rlibs.is_empty() {
        return (flat_rlibs, vec![exe_dir.to_path_buf()]);
    }

    // Per-unit Cargo build-dir layout: `target/<profile>/build/<pkg>/<hash>/out`.
    let Some((build_root, pkg_dir)) = build_layout_roots(exe_dir) else {
        return (Vec::new(), vec![exe_dir.to_path_buf()]);
    };

    let mut candidates = Vec::new();
    if let Ok(unit_entries) = std::fs::read_dir(&pkg_dir) {
        for unit in unit_entries.filter_map(Result::ok) {
            let out_dir = unit.path().join("out");
            if out_dir.is_dir() {
                candidates.extend(rlibs_in_dir(&out_dir));
            }
        }
    }

    let mut dependency_dirs = Vec::new();
    if let Ok(pkg_entries) = std::fs::read_dir(&build_root) {
        for pkg in pkg_entries.filter_map(Result::ok) {
            let pkg_path = pkg.path();
            if !pkg_path.is_dir() {
                continue;
            }
            if let Ok(unit_entries) = std::fs::read_dir(&pkg_path) {
                for unit in unit_entries.filter_map(Result::ok) {
                    let out_dir = unit.path().join("out");
                    if out_dir.is_dir() && dir_has_linkable_rust_crate(&out_dir) {
                        dependency_dirs.push(out_dir);
                    }
                }
            }
        }
    }
    dependency_dirs.sort();
    (candidates, dependency_dirs)
}

pub fn dev_interpreter_link_spec_for_exe(exe: &Path) -> DevInterpreterLinkSpec {
    let exe_dir = exe
        .parent()
        .expect("integration-test executable parent directory");
    let (candidates, dependency_dirs) = discover_artifacts(exe_dir);
    let candidate_count = candidates.len();
    let exe_disambiguators = nm_output(exe)
        .map(|stdout| extract_runtime_disambiguators(&stdout))
        .unwrap_or_default();

    let rlib = candidates
        .into_iter()
        .filter_map(|path| {
            let caps = inspect_dev_interpreter_rlib(&path)?;
            let matches_exe = !exe_disambiguators.is_empty()
                && !caps.disambiguators.is_disjoint(&exe_disambiguators);
            let modified = path.metadata().and_then(|meta| meta.modified()).ok();
            Some((matches_exe, modified, path))
        })
        .max_by(|(match_a, mod_a, path_a), (match_b, mod_b, path_b)| {
            match_a
                .cmp(match_b)
                .then_with(|| mod_a.cmp(mod_b))
                .then_with(|| path_a.cmp(path_b))
        })
        .map(|(_, _, path)| path)
        .unwrap_or_else(|| {
            panic!(
                "dev-interpreter fn64_cpu_runtime rlib for integration test {} \
                 (searched {} across {candidate_count} candidate rlibs)",
                exe.display(),
                exe_dir.display()
            )
        });

    DevInterpreterLinkSpec {
        rlib,
        dependency_dirs,
    }
}

pub fn current_dev_interpreter_link_spec() -> DevInterpreterLinkSpec {
    let exe = std::env::current_exe().expect("current integration-test executable");
    dev_interpreter_link_spec_for_exe(&exe)
}
