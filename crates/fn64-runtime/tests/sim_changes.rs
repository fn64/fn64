//! `sim-changes/` counts up by adding files, so two branches never edit the
//! same line, and every checkout of one tree lists it alike.

use fn64_runtime::multiplayer::wire::{
    simulation_protocol_version, SIMULATION_CHANGES, SIMULATION_PROTOCOL_VERSION,
};
use std::path::{Path, PathBuf};

#[allow(dead_code)]
#[path = "../build.rs"]
mod build;

fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("sim-changes-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (file, text) in files {
        std::fs::write(dir.join(file), text).unwrap();
    }
    dir
}

fn listed(name: &str, files: &[(&str, &str)]) -> Vec<String> {
    build::simulation_changes(&tree(name, files)).unwrap()
}

fn version(changes: &[String]) -> u16 {
    simulation_protocol_version(changes.len())
}

const ONE: (&str, &str) = ("100-first.toml", "summary = \"One.\"\n");
const TWO: (&str, &str) = ("99-second.toml", "summary = \"Two.\"\n");
const THREE: (&str, &str) = ("100-first-again.toml", "summary = \"Three.\"\n");

#[test]
fn the_build_lists_the_checked_in_entries() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("sim-changes");
    assert_eq!(build::simulation_changes(&dir).unwrap(), SIMULATION_CHANGES);
    assert_eq!(
        SIMULATION_PROTOCOL_VERSION,
        simulation_protocol_version(SIMULATION_CHANGES.len())
    );
}

#[test]
fn each_entry_raises_the_version_by_one_and_both_sides_of_a_merge_count() {
    let base = listed("base", &[ONE]);
    let left = listed("left", &[ONE, TWO]);
    let right = listed("right", &[ONE, THREE]);
    // What git makes of the two branches: both files, no conflict.
    let merged = listed("merged", &[ONE, TWO, THREE]);
    assert_eq!(version(&left), version(&base) + 1);
    assert_eq!(version(&left), version(&right));
    assert_ne!(left, right);
    assert_eq!(version(&merged), version(&base) + 2);
}

#[test]
fn order_line_endings_and_finder_files_do_not_change_the_list() {
    let want = ["100-first", "100-first-again", "99-second"];
    assert_eq!(listed("forward", &[ONE, TWO, THREE]), want);
    assert_eq!(listed("backward", &[THREE, TWO, ONE]), want);
    let crlf = [ONE, TWO, THREE].map(|(file, text)| (file, text.replace('\n', "\r\n")));
    let crlf = crlf.each_ref().map(|(file, text)| (*file, text.as_str()));
    assert_eq!(listed("crlf", &crlf), want);
    assert_eq!(
        listed("finder", &[ONE, TWO, THREE, (".DS_Store", "")]),
        want
    );
}

#[test]
fn a_file_that_is_not_an_entry_stops_the_build() {
    let good = ONE.1;
    for (i, (file, text)) in [
        ("readme.md", good),
        ("first.toml", good),
        ("100.toml", good),
        ("100-.toml", good),
        ("100-First.toml", good),
        ("100-a_b.toml", good),
        ("x100-first.toml", good),
        ("100-first.toml", ""),
        ("100-first.toml", "summary = \"\"\n"),
        ("100-first.toml", "version = 46\n"),
        ("100-first.toml", "summary = \"One.\"\nsummary = \"Two.\"\n"),
    ]
    .into_iter()
    .enumerate()
    {
        let error = build::simulation_changes(&tree(&format!("bad-{i}"), &[(file, text)]));
        assert!(
            error.is_err_and(|error| error.contains(file)),
            "{file}: {text:?}"
        );
    }
    let missing = Path::new(env!("CARGO_TARGET_TMPDIR")).join("sim-changes-none");
    assert!(build::simulation_changes(&missing).is_err());
}
