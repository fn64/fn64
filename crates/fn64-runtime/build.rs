//! Lists `sim-changes/` for `SIMULATION_CHANGES` in `src/multiplayer/wire.rs`.

use std::path::{Path, PathBuf};

fn main() {
    let dir = Path::new("sim-changes");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", dir.display());
    let changes = simulation_changes(dir).unwrap_or_else(|error| panic!("{error}"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    std::fs::write(out.join("sim_changes.rs"), format!("&{changes:?}"))
        .expect("write the simulation change list");
}

/// The id of every entry, in byte order. An id is its file's name without
/// `.toml`. Nothing else of a file reaches the build, so a checkout's line
/// endings and directory order do not either.
pub fn simulation_changes(dir: &Path) -> Result<Vec<String>, String> {
    let fail = |path: &Path, why: &str| Err(format!("{}: {why}", path.display()));
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => return fail(dir, &error.to_string()),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(error) => return fail(dir, &error.to_string()),
        };
        let name = path.file_name().and_then(|name| name.to_str());
        // Finder and editors leave dotfiles.
        if name.is_some_and(|name| name.starts_with('.')) {
            continue;
        }
        let Some(id) = name
            .and_then(|name| name.strip_suffix(".toml"))
            .filter(|id| is_id(id))
        else {
            return fail(
                &path,
                "want <issue>-<slug>.toml, in lowercase letters, digits and dashes",
            );
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => return fail(&path, &error.to_string()),
        };
        if !is_summary(&text) {
            return fail(
                &path,
                "want exactly one line, summary = \"what moved for the guest\"",
            );
        }
        ids.push(id.to_owned());
    }
    ids.sort_unstable();
    Ok(ids)
}

fn is_id(id: &str) -> bool {
    let Some((issue, slug)) = id.split_once('-') else {
        return false;
    };
    !issue.is_empty()
        && issue.bytes().all(|b| b.is_ascii_digit())
        && slug.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn is_summary(text: &str) -> bool {
    let text = text.trim_end();
    !text.contains('\n')
        && text
            .strip_prefix("summary = \"")
            .and_then(|rest| rest.strip_suffix('"'))
            .is_some_and(|summary| !summary.trim().is_empty())
}
