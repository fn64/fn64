use serde::Deserialize;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const BUILD_HINT: &str = "capture the gate's build with cargo build --locked -p fn64-discover --bin fn64-discover --release --message-format=json > artifacts.jsonl and set FN64_CARGO_ARTIFACTS to that file";

#[derive(Deserialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
enum Message {
    CompilerArtifact {
        manifest_path: PathBuf,
        target: Target,
        executable: Option<PathBuf>,
        filenames: Vec<PathBuf>,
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
    let discover = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let runtime = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fn64-cpu-runtime/Cargo.toml");
    let mut matched_binary = false;
    let mut finished = false;
    let mut libraries = BTreeSet::new();
    let mut directories = BTreeSet::new();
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
            } => {
                if target.name == "fn64-discover" && same_path(&manifest_path, &discover) {
                    matched_binary |= built.is_some_and(|path| same_path(&path, executable));
                }
                for path in filenames {
                    let is_rlib = path.extension().is_some_and(|ext| ext == "rlib");
                    if is_rlib
                        || target
                            .kind
                            .iter()
                            .any(|kind| kind == "proc-macro" || kind == "dylib")
                    {
                        let parent = path.parent().ok_or("missing Cargo artifact directory")?;
                        directories.insert(parent.to_owned());
                    }
                    if is_rlib
                        && target.name == "fn64_cpu_runtime"
                        && same_path(&manifest_path, &runtime)
                    {
                        if !path.is_file() {
                            return Err(format!(
                                "Cargo runtime artifact missing: {}",
                                path.display()
                            ));
                        }
                        libraries.insert(path);
                    }
                }
            }
            Message::BuildFinished { success: true } => finished = true,
            Message::BuildFinished { success: false } => {
                return Err("recorded Cargo build failed".into())
            }
            Message::Other => {}
        }
    }
    if !finished || !matched_binary {
        return Err(format!(
            "Cargo records must describe a successful build of {}; {BUILD_HINT}",
            executable.display()
        ));
    }
    Ok((libraries, directories))
}

fn same_path(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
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
    fn rejects_records_without_current_executable_or_successful_finish() {
        let executable = std::env::current_exe().unwrap();
        let record = json!({"reason":"compiler-artifact",
            "manifest_path":Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
            "target":{"name":"fn64-discover","kind":["bin"]},"filenames":[],"executable":executable});
        let finished = json!({"reason":"build-finished","success":true});
        assert!(from_build(&record.to_string(), &executable).is_err());
        assert!(from_build(&format!("{record}\n{finished}"), Path::new("different")).is_err());
    }
}
