use serde::Deserialize;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use crate::commands::build_aot_probe::Host;

const BUILD_HINT: &str = "capture the gate's build with scripts/build-aot-gate.sh > artifacts.jsonl and set FN64_CARGO_ARTIFACTS to that file";

#[derive(Deserialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
enum Message {
    CompilerArtifact {
        manifest_path: PathBuf,
        target: Target,
        executable: Option<PathBuf>,
        filenames: Vec<PathBuf>,
        #[serde(default)]
        features: Vec<String>,
    },
    BuildScriptExecuted {
        #[serde(default)]
        linked_paths: Vec<String>,
    },
    BuildFinished {
        success: bool,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
}

pub(super) fn runtime_link_args() -> Result<Vec<OsString>, String> {
    let executable = std::env::current_exe().map_err(|err| err.to_string())?;
    let (libraries, directories) = if let Some(path) = std::env::var_os("FN64_CARGO_ARTIFACTS") {
        let path = PathBuf::from(path);
        let records = std::fs::read_to_string(&path)
            .map_err(|err| format!("reading {}: {err}", path.display()))?;
        from_build(&records, &executable)?
    } else {
        let parent = executable.parent().ok_or("missing executable directory")?;
        let deps = if parent.ends_with("deps") {
            parent.to_owned()
        } else {
            parent.join("deps")
        };
        let mut libraries = BTreeSet::new();
        for entry in std::fs::read_dir(&deps)
            .map_err(|err| format!("reading {}: {err}; {BUILD_HINT}", deps.display()))?
        {
            let path = entry.map_err(|err| err.to_string())?.path();
            if path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("libfn64_cpu_runtime-") && s.ends_with(".rlib"))
            {
                libraries.insert(path);
            }
        }
        (libraries, BTreeSet::from([deps]))
    };
    link_args(libraries, directories)
}

fn link_args(
    libraries: BTreeSet<PathBuf>,
    directories: BTreeSet<PathBuf>,
) -> Result<Vec<OsString>, String> {
    let count = libraries.len();
    let mut libraries = libraries.into_iter();
    let library = libraries.next().filter(|_| count == 1).ok_or_else(|| {
        format!(
            "found {count} candidate fn64_cpu_runtime rlibs; expected exactly one; {BUILD_HINT}"
        )
    })?;
    let mut external = OsString::from("fn64_cpu_runtime=");
    external.push(library);
    let mut args = vec!["--extern".into(), external];
    for directory in directories {
        let mut dependency = OsString::from("dependency=");
        dependency.push(directory);
        args.extend(["-L".into(), dependency]);
    }
    Ok(args)
}

type LibraryPaths = (BTreeSet<PathBuf>, BTreeSet<PathBuf>);

fn from_build(records: &str, executable: &Path) -> Result<LibraryPaths, String> {
    let artifacts = collect(records, Build::Discover(executable), None)?;
    Ok((artifacts.libraries, artifacts.directories))
}

#[derive(Default)]
struct Artifacts {
    libraries: BTreeSet<PathBuf>,
    directories: BTreeSet<PathBuf>,
    probe: BTreeSet<PathBuf>,
    abi: BTreeSet<PathBuf>,
    native: BTreeSet<String>,
    dynamic: bool,
}

pub(super) struct ProbeLink {
    pub runtime: Vec<OsString>,
    pub driver: Vec<OsString>,
}

/// The library a generated driver links, by the build that must have made it.
#[derive(Clone, Copy)]
struct HostLibrary<'a> {
    name: &'static str,
    manifest: &'a Path,
}

pub(super) fn host_link_args_in(
    records: &str,
    host: Host,
    base_dir: Option<&Path>,
) -> Result<ProbeLink, String> {
    let (name, manifest) = match host {
        Host::Probe => ("fn64_k10_probe", "../../tools/k10-probe/Cargo.toml"),
        Host::Shell => ("fn64_shell_play", "../fn64-shell/play/Cargo.toml"),
    };
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join(manifest);
    host_link_args_for(
        records,
        HostLibrary {
            name,
            manifest: &manifest,
        },
        base_dir,
    )
}

#[cfg(test)]
pub(super) fn host_link_args(records: &str, host: Host) -> Result<ProbeLink, String> {
    host_link_args_in(records, host, None)
}

fn host_link_args_for(
    records: &str,
    host: HostLibrary<'_>,
    base_dir: Option<&Path>,
) -> Result<ProbeLink, String> {
    let HostLibrary { name, manifest } = host;
    let artifacts = collect(records, Build::Host(host), base_dir)?;
    let mut probes = artifacts.probe.into_iter();
    let probe = probes
        .next()
        .filter(|p| p.is_file() && probes.next().is_none())
        .ok_or_else(|| {
            format!(
                "expected a single {name} library from {}",
                manifest.display()
            )
        })?;
    if !artifacts.dynamic {
        return Err("field probe requires a dynamic-mapped-runtime build".into());
    }
    let runtime = link_args(artifacts.libraries, artifacts.directories)?;
    let mut driver = runtime.clone();
    let mut external = OsString::from(format!("{name}="));
    external.push(probe);
    driver.extend(["--extern".into(), external]);
    // The one ABI the host library already links. Overlay drivers stage into it.
    let mut abi = artifacts.abi.into_iter();
    if let (Some(path), None) = (abi.next(), abi.next()) {
        let mut external = OsString::from("fn64_abi=");
        external.push(path);
        driver.extend(["--extern".into(), external]);
    }
    for path in artifacts.native {
        driver.extend(["-L".into(), path.into()]);
    }
    Ok(ProbeLink { runtime, driver })
}

#[derive(Clone, Copy)]
enum Build<'a> {
    Discover(&'a Path),
    Host(HostLibrary<'a>),
}

fn collect(records: &str, build: Build<'_>, base_dir: Option<&Path>) -> Result<Artifacts, String> {
    let discover = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fn64-cpu-runtime/Cargo.toml");
    let abi = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fn64-abi/Cargo.toml");
    let base_dir = base_dir.filter(|dir| !dir.as_os_str().is_empty());
    let mut artifacts = Artifacts::default();
    let mut matched_binary = false;
    let mut finished = false;
    for line in records.lines() {
        if finished {
            return Err("expected exactly one Cargo build in FN64_CARGO_ARTIFACTS".into());
        }
        match serde_json::from_str(line).map_err(|err| format!("invalid Cargo message: {err}"))? {
            Message::CompilerArtifact {
                manifest_path,
                target,
                executable: built,
                filenames,
                features,
            } => {
                if let Build::Discover(executable) = build {
                    if target.name == "fn64-discover" && matches_manifest(&manifest_path, &discover)
                    {
                        matched_binary |= built.is_some_and(|path| same_path(&path, executable));
                    }
                }
                for raw_path in filenames {
                    let path = resolve_artifact_path(base_dir, &raw_path)?;
                    let is_rlib = path.extension().is_some_and(|ext| ext == "rlib");
                    if is_rlib
                        || target
                            .kind
                            .iter()
                            .any(|kind| kind == "proc-macro" || kind == "dylib")
                    {
                        let parent = path.parent().ok_or("missing Cargo artifact directory")?;
                        artifacts.directories.insert(parent.to_owned());
                    }
                    if is_rlib
                        && target.name == "fn64_cpu_runtime"
                        && matches_manifest(&manifest_path, &runtime)
                    {
                        if !path.is_file() {
                            return Err(format!(
                                "Cargo runtime artifact missing: {}",
                                path.display()
                            ));
                        }
                        artifacts.dynamic |= features.iter().any(|f| f == "dynamic-mapped-runtime");
                        artifacts.libraries.insert(path);
                    } else if is_rlib
                        && target.name == "fn64_abi"
                        && matches_manifest(&manifest_path, &abi)
                    {
                        artifacts.abi.insert(path);
                    } else if is_rlib
                        && matches!(build, Build::Host(host)
                            if target.name == host.name && matches_manifest(&manifest_path, host.manifest))
                    {
                        artifacts.probe.insert(path);
                    }
                }
            }
            Message::BuildScriptExecuted { linked_paths } => {
                for linked in linked_paths {
                    artifacts.native.insert(resolve_linked_path(base_dir, &linked)?);
                }
            }
            Message::BuildFinished { success: true } => finished = true,
            Message::BuildFinished { success: false } => {
                return Err("recorded Cargo build failed".into())
            }
            Message::Other => {}
        }
    }
    if !finished {
        return Err("Cargo records missing successful build-finished".into());
    }
    if let Build::Discover(executable) = build {
        if !matched_binary {
            return Err(format!(
                "Cargo records must describe a successful build of {}; {BUILD_HINT}",
                executable.display()
            ));
        }
    }
    Ok(artifacts)
}

fn has_absolute_or_drive_prefix(raw: &str) -> bool {
    if Path::new(raw).is_absolute() || raw.starts_with('/') || raw.starts_with('\\') {
        return true;
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return true;
    }
    raw.split(['/', '\\']).any(|segment| segment.contains(':'))
}

fn has_disallowed_colon_segment(raw: &str, allow_leading_drive: bool) -> bool {
    let trimmed = if allow_leading_drive {
        raw.strip_prefix(r"\\?\")
            .or_else(|| raw.strip_prefix(r"\\.\"))
            .unwrap_or(raw)
    } else {
        raw
    };
    for (idx, segment) in trimmed.split(['/', '\\']).enumerate() {
        if !segment.contains(':') {
            continue;
        }
        if allow_leading_drive && idx == 0 {
            let b = segment.as_bytes();
            if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                continue;
            }
        }
        return true;
    }
    false
}

fn is_leading_absolute_or_drive(raw: &str) -> bool {
    if Path::new(raw).is_absolute() || raw.starts_with('/') || raw.starts_with('\\') {
        return true;
    }
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn resolve_relative_under(base_dir: &Path, raw: &str, kind: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(format!("invalid relative Cargo {kind} path {raw:?}"));
    }
    if has_absolute_or_drive_prefix(raw) {
        return Err(format!(
            "Cargo {kind} path rejects absolute/drive/colon segment: {raw:?}"
        ));
    }
    let mut resolved = base_dir.to_path_buf();
    let mut segments = 0usize;
    for part in raw.split(['/', '\\']) {
        if part == ".." {
            return Err(format!(
                "Cargo {kind} path rejects parent traversal (`..`): {raw:?}"
            ));
        }
        if part.contains(':') {
            return Err(format!(
                "Cargo {kind} path rejects colon segment {part:?}: {raw:?}"
            ));
        }
        if part.is_empty() || part == "." {
            continue;
        }
        resolved.push(part);
        segments += 1;
    }
    if segments == 0 {
        return Err(format!("empty relative Cargo {kind} path {raw:?}"));
    }
    Ok(resolved)
}

fn resolve_artifact_path(base_dir: Option<&Path>, path: &Path) -> Result<PathBuf, String> {
    let Some(raw) = path.to_str() else {
        return Ok(path.to_path_buf());
    };
    if has_disallowed_colon_segment(raw, true) {
        return Err(format!(
            "Cargo artifact path rejects mid-path colon/drive segment: {raw:?}"
        ));
    }
    if is_leading_absolute_or_drive(raw) {
        return Ok(path.to_path_buf());
    }
    if raw.split(['/', '\\']).any(|part| part == "..") {
        return Err(format!(
            "Cargo artifact path rejects parent traversal (`..`): {raw:?}"
        ));
    }
    match base_dir {
        Some(dir) => resolve_relative_under(dir, raw, "artifact"),
        None => Ok(path.to_path_buf()),
    }
}

fn resolve_linked_path(base_dir: Option<&Path>, linked: &str) -> Result<String, String> {
    let (prefix, raw_path) = match [
        "native=",
        "all=",
        "dependency=",
        "crate=",
        "framework=",
    ]
    .into_iter()
    .find_map(|tag| linked.strip_prefix(tag).map(|rest| (tag, rest)))
    {
        Some(pair) => pair,
        None => ("", linked),
    };
    if has_disallowed_colon_segment(raw_path, true) {
        return Err(format!(
            "Cargo linked path rejects mid-path colon/drive segment: {linked:?}"
        ));
    }
    if is_leading_absolute_or_drive(raw_path) {
        return Ok(linked.to_owned());
    }
    if raw_path.split(['/', '\\']).any(|part| part == "..") {
        return Err(format!(
            "Cargo linked path rejects parent traversal (`..`): {linked:?}"
        ));
    }
    match base_dir {
        Some(dir) => {
            let resolved = resolve_relative_under(dir, raw_path, "linked")?;
            Ok(format!("{prefix}{}", resolved.display()))
        }
        None => Ok(linked.to_owned()),
    }
}

/// Match a Cargo `manifest_path` against `expected`. Absolute paths compare
/// via `same_path`; clean workspace-relative paths (e.g. from a relocatable
/// Layer 1 `shell.jsonl`) match against the suffix of `lexical(expected)`.
fn matches_manifest(recorded: &Path, expected: &Path) -> bool {
    if let Some(raw) = recorded.to_str() {
        if has_disallowed_colon_segment(raw, true) {
            return false;
        }
        if !is_leading_absolute_or_drive(raw) {
            if raw.trim().is_empty()
                || raw.contains('\0')
                || raw.split(['/', '\\']).any(|part| part == "..")
            {
                return false;
            }
            let mut rel = PathBuf::new();
            let mut count = 0usize;
            for part in raw.split(['/', '\\']) {
                if part.is_empty() || part == "." {
                    continue;
                }
                #[cfg(windows)]
                rel.push(part.to_ascii_lowercase());
                #[cfg(not(windows))]
                rel.push(part);
                count += 1;
            }
            if count < 2 {
                return false;
            }
            return lexical(expected).ends_with(&rel);
        }
    }
    same_path(recorded, expected)
}

/// Compares spellings when the files are gone: a prebuilt engine outlives the
/// checkout its records name.
fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        (Err(_), Err(_)) => lexical(a) == lexical(b),
        _ => false,
    }
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            #[cfg(windows)]
            Component::Prefix(prefix) => {
                use std::path::Prefix;
                match prefix.kind() {
                    Prefix::VerbatimDisk(drive) | Prefix::Disk(drive) => {
                        let drive = (drive as char).to_ascii_lowercase();
                        out.push(format!("{drive}:"));
                    }
                    _ => {
                        let text = prefix.as_os_str().to_string_lossy().to_ascii_lowercase();
                        out.push(text.strip_prefix(r"\\?\").unwrap_or(&text));
                    }
                }
            }
            #[cfg(windows)]
            Component::Normal(segment) => {
                out.push(segment.to_string_lossy().to_ascii_lowercase());
            }
            part => out.push(part),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cargo_build_records_bind_executable_and_locate_split_artifacts() {
        let executable = std::env::current_exe().unwrap();
        let package = Path::new(env!("CARGO_MANIFEST_DIR"));
        let runtime = std::env::temp_dir().join(format!("fn64-link-{}.rlib", std::process::id()));
        std::fs::File::create_new(&runtime).unwrap();
        let records = [
            json!({"reason":"compiler-artifact", "manifest_path":package.join("Cargo.toml"),
                   "target":{"name":"fn64-discover","kind":["bin"]},"filenames":[executable],"executable":executable}),
            json!({"reason":"compiler-artifact", "manifest_path":package.join("../fn64-cpu-runtime/Cargo.toml"),
                   "target":{"name":"fn64_cpu_runtime","kind":["lib"]},"filenames":[runtime]}),
            json!({"reason":"compiler-artifact", "manifest_path":"other/Cargo.toml",
                   "target":{"name":"other","kind":["lib"]},"filenames":["other/out/libother.rlib"]}),
            json!({"reason":"build-finished","success":true}),
        ].map(|msg| msg.to_string()).join("\n");
        let paths = from_build(&records, &executable);
        std::fs::remove_file(&runtime).unwrap();
        let (libraries, paths) = paths.unwrap();
        assert_eq!(libraries, BTreeSet::from([runtime]));
        assert!(paths.contains(Path::new("other/out")));
    }

    #[test]
    fn probe_requires_its_own_library_and_matching_runtime() {
        let package = Path::new(env!("CARGO_MANIFEST_DIR"));
        let temp =
            super::super::TempDirGuard::create(&std::env::temp_dir(), "fn64-probe-link").unwrap();
        let runtime = temp.path().join("libfn64_cpu_runtime.rlib");
        let probe = temp.path().join("libfn64_k10_probe.rlib");
        std::fs::File::create_new(&runtime).unwrap();
        std::fs::File::create_new(&probe).unwrap();
        let manifest = temp.path().join("Cargo.toml");
        std::fs::File::create_new(&manifest).unwrap();
        let records = [
            json!({"reason":"compiler-artifact", "manifest_path":manifest,
                   "target":{"name":"fn64_k10_probe","kind":["lib"]},"filenames":[probe]}),
            json!({"reason":"compiler-artifact", "manifest_path":package.join("../fn64-cpu-runtime/Cargo.toml"),
                   "target":{"name":"fn64_cpu_runtime","kind":["lib"]},"filenames":[runtime],
                   "features":["dynamic-mapped-runtime"]}),
            json!({"reason":"build-script-executed","linked_paths":["native=/a path/out"]}),
            json!({"reason":"build-finished","success":true}),
        ].map(|msg| msg.to_string()).join("\n");
        let host = HostLibrary {
            name: "fn64_k10_probe",
            manifest: &manifest,
        };
        let parse = |messages: &str| host_link_args_for(messages, host, None);
        assert!(host_link_args(&records, Host::Probe).is_err());
        assert!(host_link_args(&records, Host::Shell).is_err());
        let args = parse(&records).unwrap();
        assert!(args.driver.contains(&OsString::from("native=/a path/out")));
        assert_eq!(args.driver.len(), args.runtime.len() + 4);
        assert!(parse(&records.replace("dynamic-mapped-runtime", "aot-runtime")).is_err());
        assert!(parse(&records.replace("fn64_k10_probe", "other")).is_err());
        assert!(parse(&format!("{records}\n{records}")).is_err());
        std::fs::remove_file(runtime).unwrap();
        assert!(parse(&records).is_err());
    }

    #[test]
    fn rejects_records_without_current_executable_or_successful_finish() {
        let executable = std::env::current_exe().unwrap();
        let record = json!({"reason":"compiler-artifact",
            "manifest_path":Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
            "target":{"name":"fn64-discover","kind":["bin"]},"filenames":[],"executable":executable});
        let finished = json!({"reason":"build-finished","success":true});
        assert!(from_build(&record.to_string(), &executable).is_err());
        assert!(from_build(&format!("{record}\n{finished}"), Path::new("different")).is_err());
    }

    #[test]
    fn host_link_args_collects_proc_macro_dll_and_native_lib_search_dirs() {
        let package = Path::new(env!("CARGO_MANIFEST_DIR"));
        let temp =
            super::super::TempDirGuard::create(&std::env::temp_dir(), "fn64-shell-link").unwrap();
        let runtime = temp.path().join("libfn64_cpu_runtime-abc.rlib");
        let shell = temp.path().join("libfn64_shell_play-def.rlib");
        let abi = temp.path().join("libfn64_abi-123.rlib");
        let proc_macro_dir = temp.path().join("proc-deps");
        std::fs::create_dir(&proc_macro_dir).unwrap();
        let proc_macro = proc_macro_dir.join("serde_derive.dll");
        std::fs::File::create_new(&runtime).unwrap();
        std::fs::File::create_new(&shell).unwrap();
        std::fs::File::create_new(&abi).unwrap();
        std::fs::File::create_new(&proc_macro).unwrap();
        let manifest = temp.path().join("Cargo.toml");
        std::fs::File::create_new(&manifest).unwrap();
        let records = [
            json!({"reason":"compiler-artifact", "manifest_path":manifest,
                   "target":{"name":"fn64_shell_play","kind":["lib"]},"filenames":[shell]}),
            json!({"reason":"compiler-artifact", "manifest_path":package.join("../fn64-cpu-runtime/Cargo.toml"),
                   "target":{"name":"fn64_cpu_runtime","kind":["lib"]},"filenames":[runtime],
                   "features":["dynamic-mapped-runtime","aot-runtime"]}),
            json!({"reason":"compiler-artifact", "manifest_path":package.join("../fn64-abi/Cargo.toml"),
                   "target":{"name":"fn64_abi","kind":["lib"]},"filenames":[abi]}),
            json!({"reason":"compiler-artifact", "manifest_path":"other/Cargo.toml",
                   "target":{"name":"serde_derive","kind":["proc-macro"]},"filenames":[proc_macro]}),
            json!({"reason":"build-script-executed","linked_paths":["native=C:\\sdk\\windows_x86_64_msvc\\out"]}),
            json!({"reason":"build-finished","success":true}),
        ]
        .map(|msg| msg.to_string())
        .join("\n");
        let host = HostLibrary {
            name: "fn64_shell_play",
            manifest: &manifest,
        };
        let args = host_link_args_for(&records, host, None).unwrap();
        assert!(args
            .driver
            .contains(&OsString::from("native=C:\\sdk\\windows_x86_64_msvc\\out")));
        assert!(args
            .driver
            .iter()
            .any(|arg| arg == &OsString::from(format!("dependency={}", proc_macro_dir.display()))));
        assert!(args
            .driver
            .iter()
            .any(|arg| arg.to_string_lossy().starts_with("fn64_abi=")));
    }

    #[test]
    fn relocatable_shell_jsonl_resolves_after_moving_engine_dir_and_rejects_traversal() {
        let orig =
            super::super::TempDirGuard::create(&std::env::temp_dir(), "fn64-reloc-orig").unwrap();
        let moved_parent =
            super::super::TempDirGuard::create(&std::env::temp_dir(), "fn64-reloc-moved").unwrap();

        let engine_orig = orig.path().join("engine");
        let deps_orig = engine_orig.join("target").join("release").join("deps");
        let native_orig = engine_orig
            .join("target")
            .join("release")
            .join("build")
            .join("native-out");
        std::fs::create_dir_all(&deps_orig).unwrap();
        std::fs::create_dir_all(&native_orig).unwrap();
        std::fs::File::create_new(deps_orig.join("libfn64_cpu_runtime-111.rlib")).unwrap();
        std::fs::File::create_new(deps_orig.join("libfn64_shell_play-222.rlib")).unwrap();
        std::fs::File::create_new(deps_orig.join("libfn64_abi-333.rlib")).unwrap();

        let records = [
            json!({
                "reason": "compiler-artifact",
                "manifest_path": "crates/fn64-shell/play/Cargo.toml",
                "target": {"name": "fn64_shell_play", "kind": ["lib"]},
                "filenames": ["target/release/deps/libfn64_shell_play-222.rlib"]
            }),
            json!({
                "reason": "compiler-artifact",
                "manifest_path": "crates/fn64-cpu-runtime/Cargo.toml",
                "target": {"name": "fn64_cpu_runtime", "kind": ["lib"]},
                "filenames": ["target/release/deps/libfn64_cpu_runtime-111.rlib"],
                "features": ["dynamic-mapped-runtime", "aot-runtime"]
            }),
            json!({
                "reason": "compiler-artifact",
                "manifest_path": "crates/fn64-abi/Cargo.toml",
                "target": {"name": "fn64_abi", "kind": ["lib"]},
                "filenames": ["target/release/deps/libfn64_abi-333.rlib"]
            }),
            json!({
                "reason": "build-script-executed",
                "linked_paths": ["native=target/release/build/native-out"]
            }),
            json!({"reason": "build-finished", "success": true}),
        ]
        .map(|msg| msg.to_string())
        .join("\n");

        let engine_moved = moved_parent.path().join("relocated");
        std::fs::rename(&engine_orig, &engine_moved).unwrap();

        let link = host_link_args_in(&records, Host::Shell, Some(&engine_moved)).unwrap();
        let expected_deps = engine_moved.join("target").join("release").join("deps");
        let expected_native = engine_moved
            .join("target")
            .join("release")
            .join("build")
            .join("native-out");
        assert!(link.driver.contains(&OsString::from(format!(
            "fn64_shell_play={}",
            expected_deps.join("libfn64_shell_play-222.rlib").display()
        ))));
        assert!(link.driver.contains(&OsString::from(format!(
            "dependency={}",
            expected_deps.display()
        ))));
        assert!(link.driver.contains(&OsString::from(format!(
            "native={}",
            expected_native.display()
        ))));

        // Path traversal in relative artifact or linked paths must fail loudly.
        let bad_artifact = records.replace(
            "target/release/deps/libfn64_shell_play-222.rlib",
            "../outside/libfn64_shell_play-222.rlib",
        );
        assert!(host_link_args_in(&bad_artifact, Host::Shell, Some(&engine_moved)).is_err());

        let bad_linked = records.replace(
            "native=target/release/build/native-out",
            "native=../../outside/native-out",
        );
        assert!(host_link_args_in(&bad_linked, Host::Shell, Some(&engine_moved)).is_err());

        // Mid-path `:` segments (e.g. `sub/C:/x`) must be rejected across artifacts,
        // linked paths, and manifest paths.
        assert!(has_absolute_or_drive_prefix("sub/C:/x"));
        assert!(has_absolute_or_drive_prefix(r"sub\C:\x"));
        assert!(has_absolute_or_drive_prefix("a/foo:bar/x"));
        assert!(!has_disallowed_colon_segment(r"C:\sdk\windows_x86_64_msvc\out", true));
        assert!(has_disallowed_colon_segment("sub/C:/x", true));
        assert!(has_disallowed_colon_segment(r"C:\sdk\D:\escape", true));

        let mid_colon_artifact = records.replace(
            "target/release/deps/libfn64_shell_play-222.rlib",
            "sub/C:/libfn64_shell_play-222.rlib",
        );
        assert!(host_link_args_in(&mid_colon_artifact, Host::Shell, Some(&engine_moved)).is_err());

        let mid_colon_linked = records.replace(
            "native=target/release/build/native-out",
            "native=sub/C:/x",
        );
        assert!(host_link_args_in(&mid_colon_linked, Host::Shell, Some(&engine_moved)).is_err());

        assert!(!matches_manifest(
            Path::new("sub/C:/crates/fn64-shell/play/Cargo.toml"),
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../fn64-shell/play/Cargo.toml"),
        ));
    }
}
