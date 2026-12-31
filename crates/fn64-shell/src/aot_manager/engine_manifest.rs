//! Relocatable Layer 1 `engine.json` v2 manifest parsing and v1 compatibility.
//!
//! Layer 1 (`aot-engine/<revision>/`) stores engine-local paths (`discover_bin`,
//! `shell_jsonl`, `rlib_dir`) relative to `engine_dir` so an engine pack can be
//! extracted anywhere or moved without rewriting its manifest. Layer 2 (`rustc`
//! toolchain) stays independent via optional `toolchain_root` / `toolchain_bin`
//! or external Layer 2 discovery.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::{native_executable_name, BUILDER, ENGINE_MANIFEST, HOST_RECORDS, INSTALL_REMEDY};

pub(super) const ENGINE_MANIFEST_SCHEMA_V2: &str = "fn64.aot-engine.v2";
const DEFAULT_RLIB_DIR_PARTS: [&str; 3] = ["target", "release", "deps"];
const CARGO_1100_RLIB_DIR_PARTS: [&str; 3] = ["target", "release", "build"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedEngineManifest {
    pub(super) discover_bin: PathBuf,
    pub(super) shell_jsonl: PathBuf,
    pub(super) rlib_dir: PathBuf,
    pub(super) toolchain_bin: PathBuf,
    pub(super) toolchain_root: Option<PathBuf>,
}

#[derive(Deserialize)]
struct RawEngineManifest {
    #[serde(default)]
    schema: Option<String>,
    revision: String,
    #[serde(default)]
    discover_bin: Option<String>,
    #[serde(default)]
    shell_jsonl: Option<String>,
    #[serde(default)]
    rlib_dir: Option<String>,
    #[serde(default)]
    toolchain_root: Option<String>,
    #[serde(default)]
    toolchain_bin: Option<String>,
}

impl ResolvedEngineManifest {
    pub(super) fn load(dir: &Path, revision: &str) -> Result<Self, String> {
        Self::load_with_options(dir, revision, None, true)
    }

    fn load_with_options(
        dir: &Path,
        revision: &str,
        external_toolchain_bin: Option<&Path>,
        search_path: bool,
    ) -> Result<Self, String> {
        let bytes = std::fs::read(dir.join(ENGINE_MANIFEST))
            .map_err(|_| format!("the native engine is not installed: {INSTALL_REMEDY}"))?;
        let raw: RawEngineManifest = serde_json::from_slice(&bytes)
            .map_err(|error| format!("unreadable native engine ({error}): {INSTALL_REMEDY}"))?;
        if raw.revision != revision {
            return Err(format!(
                "the native engine is another revision: {INSTALL_REMEDY}"
            ));
        }

        match raw.schema.as_deref() {
            None => Self::resolve_v1(dir, raw),
            Some(ENGINE_MANIFEST_SCHEMA_V2) => {
                Self::resolve_v2(dir, raw, external_toolchain_bin, search_path)
            }
            Some(other) => Err(format!(
                "unsupported native engine manifest schema {other:?}: {INSTALL_REMEDY}"
            )),
        }
    }

    fn resolve_v1(dir: &Path, raw: RawEngineManifest) -> Result<Self, String> {
        let raw_bin = raw.toolchain_bin.ok_or_else(|| {
            format!("unreadable native engine (missing field `toolchain_bin`): {INSTALL_REMEDY}")
        })?;
        if raw_bin.trim().is_empty() || raw_bin.contains('\0') {
            return Err(format!(
                "unreadable native engine (invalid `toolchain_bin`): {INSTALL_REMEDY}"
            ));
        }
        let toolchain_bin = PathBuf::from(raw_bin);
        verify_rustc_in(&toolchain_bin)?;
        let toolchain_root = raw
            .toolchain_root
            .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
            .map(PathBuf::from);
        let deps_dir = DEFAULT_RLIB_DIR_PARTS
            .iter()
            .collect::<PathBuf>()
            .tap_under(dir);
        let build_dir = CARGO_1100_RLIB_DIR_PARTS
            .iter()
            .collect::<PathBuf>()
            .tap_under(dir);
        let rlib_dir = if deps_dir.is_dir() || !build_dir.is_dir() {
            deps_dir
        } else {
            build_dir
        };
        Ok(Self {
            discover_bin: dir.join(BUILDER),
            shell_jsonl: dir.join(HOST_RECORDS),
            rlib_dir,
            toolchain_bin,
            toolchain_root,
        })
    }

    fn resolve_v2(
        dir: &Path,
        raw: RawEngineManifest,
        external_toolchain_bin: Option<&Path>,
        search_path: bool,
    ) -> Result<Self, String> {
        let canonical_dir = std::fs::canonicalize(dir).map_err(|error| {
            format!(
                "unreadable native engine directory {} ({error}): {INSTALL_REMEDY}",
                dir.display()
            )
        })?;

        let discover_raw = raw.discover_bin.as_deref().ok_or_else(|| {
            format!("unreadable native engine v2 (missing `discover_bin`): {INSTALL_REMEDY}")
        })?;
        let shell_raw = raw.shell_jsonl.as_deref().ok_or_else(|| {
            format!("unreadable native engine v2 (missing `shell_jsonl`): {INSTALL_REMEDY}")
        })?;
        let rlib_raw = raw.rlib_dir.as_deref().ok_or_else(|| {
            format!("unreadable native engine v2 (missing `rlib_dir`): {INSTALL_REMEDY}")
        })?;

        let discover_bin = resolve_engine_relative_path(dir, "discover_bin", discover_raw)?;
        let shell_jsonl = resolve_engine_relative_path(dir, "shell_jsonl", shell_raw)?;
        let rlib_dir = resolve_engine_relative_path(dir, "rlib_dir", rlib_raw)?;

        verify_contained_file(&canonical_dir, &discover_bin, "discover_bin")?;
        verify_contained_file(&canonical_dir, &shell_jsonl, "shell_jsonl")?;
        verify_contained_dir(&canonical_dir, &rlib_dir, "rlib_dir")?;

        let toolchain_root = match raw.toolchain_root.as_deref() {
            Some(value) => Some(resolve_optional_toolchain_path(
                dir,
                "toolchain_root",
                value,
            )?),
            None => None,
        };
        let explicit_bin = match raw.toolchain_bin.as_deref() {
            Some(value) => Some(resolve_optional_toolchain_path(
                dir,
                "toolchain_bin",
                value,
            )?),
            None => None,
        };

        let toolchain_bin = if let Some(bin) = explicit_bin {
            verify_rustc_in(&bin)?;
            bin
        } else if let Some(ref root) = toolchain_root {
            let bin = root.join("bin");
            verify_rustc_in(&bin)?;
            bin
        } else {
            discover_layer2_toolchain_bin(dir, external_toolchain_bin, search_path)?
        };

        Ok(Self {
            discover_bin,
            shell_jsonl,
            rlib_dir,
            toolchain_bin,
            toolchain_root,
        })
    }
}

trait PathJoinExt {
    fn tap_under(self, base: &Path) -> PathBuf;
}

impl PathJoinExt for PathBuf {
    fn tap_under(self, base: &Path) -> PathBuf {
        base.join(self)
    }
}

fn verify_rustc_in(toolchain_bin: &Path) -> Result<(), String> {
    let rustc = native_executable_name("rustc");
    if !toolchain_bin.join(&rustc).is_file() {
        return Err(format!(
            "the engine's Rust toolchain is gone from {}: {INSTALL_REMEDY}",
            toolchain_bin.display()
        ));
    }
    Ok(())
}

/// Detect whether `raw` uses an absolute path syntax on either Unix or Windows
/// (leading `/` or `\`, or a Windows drive prefix like `C:\...` or `C:rel`).
fn has_absolute_or_drive_prefix(raw: &str) -> bool {
    if Path::new(raw).is_absolute() || raw.starts_with('/') || raw.starts_with('\\') {
        return true;
    }
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Resolve an engine-local v2 manifest field strictly inside `engine_dir`.
/// Rejects empty strings, NULs, absolute paths, Windows drive prefixes, and any
/// `..` parent traversal across both `/` and `\` separators.
pub(super) fn resolve_engine_relative_path(
    engine_dir: &Path,
    field: &str,
    raw: &str,
) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err(format!(
            "native engine manifest `{field}` must not be empty: {INSTALL_REMEDY}"
        ));
    }
    if raw.contains('\0') {
        return Err(format!(
            "native engine manifest `{field}` contains NUL byte: {INSTALL_REMEDY}"
        ));
    }
    if has_absolute_or_drive_prefix(raw) {
        return Err(format!(
            "native engine manifest `{field}` must be relative to engine_dir (got absolute path {raw:?}): {INSTALL_REMEDY}"
        ));
    }

    let mut resolved = engine_dir.to_path_buf();
    let mut normal_segments = 0usize;
    for segment in raw.split(['/', '\\']) {
        if segment == ".." {
            return Err(format!(
                "native engine manifest `{field}` rejects path traversal (`..`): {INSTALL_REMEDY}"
            ));
        }
        if segment.is_empty() || segment == "." {
            continue;
        }
        resolved.push(segment);
        normal_segments += 1;
    }
    if normal_segments == 0 {
        return Err(format!(
            "native engine manifest `{field}` must name a path inside engine_dir: {INSTALL_REMEDY}"
        ));
    }
    Ok(resolved)
}

/// Resolve optional Layer 2 `toolchain_root` / `toolchain_bin`. Absolute paths
/// are permitted because Layer 2 lives outside Layer 1; relative paths are still
/// checked against `..` traversal so they cannot escape `engine_dir`.
fn resolve_optional_toolchain_path(
    engine_dir: &Path,
    field: &str,
    raw: &str,
) -> Result<PathBuf, String> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(format!(
            "native engine manifest `{field}` is invalid: {INSTALL_REMEDY}"
        ));
    }
    if has_absolute_or_drive_prefix(raw) {
        return Ok(PathBuf::from(raw));
    }
    resolve_engine_relative_path(engine_dir, field, raw)
}

fn verify_contained_file(canonical_dir: &Path, path: &Path, field: &str) -> Result<(), String> {
    let canonical = std::fs::canonicalize(path).map_err(|_| {
        format!(
            "native engine `{field}` missing at {}: {INSTALL_REMEDY}",
            path.display()
        )
    })?;
    if !canonical.starts_with(canonical_dir) {
        return Err(format!(
            "native engine `{field}` escapes engine_dir via link: {INSTALL_REMEDY}"
        ));
    }
    if !canonical.is_file() {
        return Err(format!(
            "native engine `{field}` is not a regular file at {}: {INSTALL_REMEDY}",
            path.display()
        ));
    }
    Ok(())
}

fn verify_contained_dir(canonical_dir: &Path, path: &Path, field: &str) -> Result<(), String> {
    let canonical = std::fs::canonicalize(path).map_err(|_| {
        format!(
            "native engine `{field}` directory missing at {}: {INSTALL_REMEDY}",
            path.display()
        )
    })?;
    if !canonical.starts_with(canonical_dir) {
        return Err(format!(
            "native engine `{field}` escapes engine_dir via link: {INSTALL_REMEDY}"
        ));
    }
    if !canonical.is_dir() {
        return Err(format!(
            "native engine `{field}` is not a directory at {}: {INSTALL_REMEDY}",
            path.display()
        ));
    }
    Ok(())
}

fn discover_layer2_toolchain_bin(
    engine_dir: &Path,
    external_toolchain_bin: Option<&Path>,
    search_path: bool,
) -> Result<PathBuf, String> {
    let rustc = native_executable_name("rustc");
    if let Some(bin) = external_toolchain_bin {
        if bin.join(&rustc).is_file() {
            return Ok(bin.to_path_buf());
        }
        return Err(format!(
            "the engine's Rust toolchain is gone from {}: {INSTALL_REMEDY}",
            bin.display()
        ));
    }

    // Sibling Layer 2 layout: <data_dir>/aot-toolchain/bin next to <data_dir>/aot-engine/<rev>.
    if let Some(data_dir) = engine_dir.parent().and_then(Path::parent) {
        let sibling_bin = data_dir.join("aot-toolchain").join("bin");
        if sibling_bin.join(&rustc).is_file() {
            return Ok(sibling_bin);
        }
    }

    if search_path {
        if let Some(path_var) = std::env::var_os("PATH") {
            for candidate in std::env::split_paths(&path_var) {
                if candidate.join(&rustc).is_file() {
                    return Ok(candidate);
                }
            }
        }
    }

    Err(format!(
        "no Layer 2 Rust toolchain found for native engine: {INSTALL_REMEDY}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_v2_engine_files(engine_dir: &Path) {
        std::fs::create_dir_all(engine_dir.join("target").join("release").join("deps")).unwrap();
        std::fs::write(engine_dir.join(BUILDER), b"discover-stub").unwrap();
        std::fs::write(engine_dir.join(HOST_RECORDS), b"{}\n").unwrap();
    }

    fn create_toolchain(root: &Path) -> PathBuf {
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join(native_executable_name("rustc")), b"rustc-stub").unwrap();
        bin
    }

    #[test]
    fn v2_manifest_loads_cleanly_after_moving_engine_dir() {
        let orig = tempfile::tempdir().unwrap();
        let moved_parent = tempfile::tempdir().unwrap();
        let toolchain_root = tempfile::tempdir().unwrap();
        let toolchain_bin = create_toolchain(toolchain_root.path());

        let engine_orig = orig.path().join("aot-engine").join("0123abcd");
        create_v2_engine_files(&engine_orig);
        let manifest = serde_json::json!({
            "schema": ENGINE_MANIFEST_SCHEMA_V2,
            "revision": "0123abcd",
            "discover_bin": BUILDER,
            "shell_jsonl": HOST_RECORDS,
            "rlib_dir": "target/release/deps",
            "toolchain_root": toolchain_root.path(),
            "toolchain_bin": toolchain_bin,
        });
        std::fs::write(
            engine_orig.join(ENGINE_MANIFEST),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let loaded_orig = ResolvedEngineManifest::load(&engine_orig, "0123abcd").unwrap();
        assert_eq!(loaded_orig.discover_bin, engine_orig.join(BUILDER));
        assert_eq!(loaded_orig.shell_jsonl, engine_orig.join(HOST_RECORDS));
        assert_eq!(
            loaded_orig.rlib_dir,
            engine_orig.join("target").join("release").join("deps")
        );
        assert_eq!(loaded_orig.toolchain_bin, toolchain_bin);

        // Move the entire engine directory to a brand-new temp path and verify
        // every relative path resolves under the new location.
        let engine_moved = moved_parent.path().join("relocated-engine");
        std::fs::rename(&engine_orig, &engine_moved).unwrap();
        assert!(!engine_orig.exists());

        let loaded_moved = ResolvedEngineManifest::load(&engine_moved, "0123abcd").unwrap();
        assert_eq!(loaded_moved.discover_bin, engine_moved.join(BUILDER));
        assert_eq!(loaded_moved.shell_jsonl, engine_moved.join(HOST_RECORDS));
        assert_eq!(
            loaded_moved.rlib_dir,
            engine_moved.join("target").join("release").join("deps")
        );
        assert_eq!(loaded_moved.toolchain_bin, toolchain_bin);
        assert_eq!(
            loaded_moved.toolchain_root.as_deref(),
            Some(toolchain_root.path())
        );
    }

    #[test]
    fn v2_manifest_supports_toolchain_root_only_and_decoupled_layer2_discovery() {
        let data = tempfile::tempdir().unwrap();
        let engine_dir = data.path().join("aot-engine").join("deadbeef");
        create_v2_engine_files(&engine_dir);

        // Case 1: toolchain_root only (toolchain_bin omitted).
        let tc_root = tempfile::tempdir().unwrap();
        let tc_bin = create_toolchain(tc_root.path());
        std::fs::write(
            engine_dir.join(ENGINE_MANIFEST),
            serde_json::to_vec(&serde_json::json!({
                "schema": ENGINE_MANIFEST_SCHEMA_V2,
                "revision": "deadbeef",
                "discover_bin": BUILDER,
                "shell_jsonl": HOST_RECORDS,
                "rlib_dir": "target/release/deps",
                "toolchain_root": tc_root.path(),
            }))
            .unwrap(),
        )
        .unwrap();
        let loaded =
            ResolvedEngineManifest::load_with_options(&engine_dir, "deadbeef", None, false)
                .unwrap();
        assert_eq!(loaded.toolchain_bin, tc_bin);
        assert_eq!(loaded.toolchain_root.as_deref(), Some(tc_root.path()));

        // Case 2: Layer 1 completely decoupled (both toolchain fields omitted/null).
        std::fs::write(
            engine_dir.join(ENGINE_MANIFEST),
            serde_json::to_vec(&serde_json::json!({
                "schema": ENGINE_MANIFEST_SCHEMA_V2,
                "revision": "deadbeef",
                "discover_bin": BUILDER,
                "shell_jsonl": HOST_RECORDS,
                "rlib_dir": "target/release/deps",
                "toolchain_root": serde_json::Value::Null,
                "toolchain_bin": serde_json::Value::Null,
            }))
            .unwrap(),
        )
        .unwrap();

        // Fails loudly when no Layer 2 toolchain exists and PATH search is disabled.
        let err = ResolvedEngineManifest::load_with_options(&engine_dir, "deadbeef", None, false)
            .unwrap_err();
        assert!(err.contains("Layer 2 Rust toolchain"), "{err}");

        // Succeeds when sibling <data_dir>/aot-toolchain/bin is installed.
        let sibling_bin = create_toolchain(&data.path().join("aot-toolchain"));
        let loaded_sibling =
            ResolvedEngineManifest::load_with_options(&engine_dir, "deadbeef", None, false)
                .unwrap();
        assert_eq!(loaded_sibling.toolchain_bin, sibling_bin);
        assert_eq!(loaded_sibling.toolchain_root, None);
    }

    #[test]
    fn v1_manifest_remains_backwards_compatible() {
        let dir = tempfile::tempdir().unwrap();
        let engine_dir = dir.path().join("v1-engine");
        std::fs::create_dir_all(&engine_dir).unwrap();
        let tc_bin = create_toolchain(&dir.path().join("sysroot"));
        std::fs::write(
            engine_dir.join(ENGINE_MANIFEST),
            serde_json::to_vec(&serde_json::json!({
                "revision": "11223344",
                "toolchain_bin": tc_bin,
            }))
            .unwrap(),
        )
        .unwrap();

        let loaded = ResolvedEngineManifest::load(&engine_dir, "11223344").unwrap();
        assert_eq!(loaded.discover_bin, engine_dir.join(BUILDER));
        assert_eq!(loaded.shell_jsonl, engine_dir.join(HOST_RECORDS));
        assert_eq!(
            loaded.rlib_dir,
            engine_dir.join("target").join("release").join("deps")
        );
        assert_eq!(loaded.toolchain_bin, tc_bin);
        assert_eq!(loaded.toolchain_root, None);
    }

    #[test]
    fn v1_manifest_falls_back_to_target_release_build_when_deps_absent() {
        let dir = tempfile::tempdir().unwrap();
        let engine_dir = dir.path().join("v1-cargo1100-engine");
        let build_dir = engine_dir.join("target").join("release").join("build");
        std::fs::create_dir_all(build_dir.join("fn64_shell_play").join("abc123").join("out"))
            .unwrap();
        let tc_bin = create_toolchain(&dir.path().join("sysroot"));
        std::fs::write(
            engine_dir.join(ENGINE_MANIFEST),
            serde_json::to_vec(&serde_json::json!({
                "revision": "11223344",
                "toolchain_bin": tc_bin,
            }))
            .unwrap(),
        )
        .unwrap();

        let loaded = ResolvedEngineManifest::load(&engine_dir, "11223344").unwrap();
        assert_eq!(loaded.rlib_dir, build_dir);

        // Once target/release/deps exists alongside build, deps takes precedence.
        let deps_dir = engine_dir.join("target").join("release").join("deps");
        std::fs::create_dir_all(&deps_dir).unwrap();
        let loaded_with_deps = ResolvedEngineManifest::load(&engine_dir, "11223344").unwrap();
        assert_eq!(loaded_with_deps.rlib_dir, deps_dir);
    }

    #[test]
    fn v2_manifest_loads_cargo_1100_build_rlib_dir_and_rejects_missing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let engine_dir = dir.path().join("v2-cargo1100-engine");
        let build_out = engine_dir
            .join("target")
            .join("release")
            .join("build")
            .join("fn64_shell_play")
            .join("abc123")
            .join("out");
        std::fs::create_dir_all(&build_out).unwrap();
        std::fs::write(build_out.join("libfn64_shell_play-abc123.rlib"), b"rlib").unwrap();
        std::fs::write(engine_dir.join(BUILDER), b"discover-stub").unwrap();
        std::fs::write(engine_dir.join(HOST_RECORDS), b"{}\n").unwrap();
        let tc_bin = create_toolchain(&dir.path().join("tc"));

        std::fs::write(
            engine_dir.join(ENGINE_MANIFEST),
            serde_json::to_vec(&serde_json::json!({
                "schema": ENGINE_MANIFEST_SCHEMA_V2,
                "revision": "55667788",
                "discover_bin": BUILDER,
                "shell_jsonl": HOST_RECORDS,
                "rlib_dir": "target/release/build",
                "toolchain_bin": tc_bin,
            }))
            .unwrap(),
        )
        .unwrap();

        let loaded = ResolvedEngineManifest::load(&engine_dir, "55667788").unwrap();
        assert_eq!(
            loaded.rlib_dir,
            engine_dir.join("target").join("release").join("build")
        );

        // v2 remains strict: pointing rlib_dir at absent target/release/deps fails loudly.
        std::fs::write(
            engine_dir.join(ENGINE_MANIFEST),
            serde_json::to_vec(&serde_json::json!({
                "schema": ENGINE_MANIFEST_SCHEMA_V2,
                "revision": "55667788",
                "discover_bin": BUILDER,
                "shell_jsonl": HOST_RECORDS,
                "rlib_dir": "target/release/deps",
                "toolchain_bin": tc_bin,
            }))
            .unwrap(),
        )
        .unwrap();
        let err = ResolvedEngineManifest::load(&engine_dir, "55667788").unwrap_err();
        assert!(err.contains("rlib_dir"), "{err}");
    }

    #[test]
    fn v2_manifest_rejects_path_traversal_and_absolute_escape() {
        let dir = tempfile::tempdir().unwrap();
        let engine_dir = dir.path().join("engine");
        create_v2_engine_files(&engine_dir);
        let tc_bin = create_toolchain(&dir.path().join("tc"));

        let bad_values = [
            "../outside",
            "sub/../../outside",
            r"..\outside",
            r"sub\..\..\outside",
            "/etc/passwd",
            r"\Windows\System32",
            r"C:\fn64\fn64-discover.exe",
            "C:relative.exe",
            "",
            ".",
            "./",
            "bad\0name",
        ];

        for field in ["discover_bin", "shell_jsonl", "rlib_dir"] {
            for bad in bad_values {
                let mut obj = serde_json::json!({
                    "schema": ENGINE_MANIFEST_SCHEMA_V2,
                    "revision": "0123abcd",
                    "discover_bin": BUILDER,
                    "shell_jsonl": HOST_RECORDS,
                    "rlib_dir": "target/release/deps",
                    "toolchain_bin": tc_bin,
                });
                obj[field] = serde_json::Value::String(bad.to_owned());
                std::fs::write(
                    engine_dir.join(ENGINE_MANIFEST),
                    serde_json::to_vec(&obj).unwrap(),
                )
                .unwrap();
                let err = ResolvedEngineManifest::load(&engine_dir, "0123abcd")
                    .expect_err(&format!("expected rejection for {field}={bad:?}"));
                assert!(err.contains(field), "{field}={bad:?}: {err}");
            }
        }

        // Relative traversal in optional toolchain fields is also rejected.
        for field in ["toolchain_root", "toolchain_bin"] {
            let mut obj = serde_json::json!({
                "schema": ENGINE_MANIFEST_SCHEMA_V2,
                "revision": "0123abcd",
                "discover_bin": BUILDER,
                "shell_jsonl": HOST_RECORDS,
                "rlib_dir": "target/release/deps",
            });
            obj[field] = serde_json::Value::String("../../escape".to_owned());
            std::fs::write(
                engine_dir.join(ENGINE_MANIFEST),
                serde_json::to_vec(&obj).unwrap(),
            )
            .unwrap();
            let err = ResolvedEngineManifest::load(&engine_dir, "0123abcd")
                .expect_err(&format!("expected traversal rejection for {field}"));
            assert!(err.contains("traversal"), "{field}: {err}");
        }

        // Unknown schema is rejected loudly.
        std::fs::write(
            engine_dir.join(ENGINE_MANIFEST),
            serde_json::to_vec(&serde_json::json!({
                "schema": "fn64.aot-engine.v99",
                "revision": "0123abcd",
                "discover_bin": BUILDER,
                "shell_jsonl": HOST_RECORDS,
                "rlib_dir": "target/release/deps",
                "toolchain_bin": tc_bin,
            }))
            .unwrap(),
        )
        .unwrap();
        let err = ResolvedEngineManifest::load(&engine_dir, "0123abcd").unwrap_err();
        assert!(err.contains("unsupported native engine manifest schema"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn v2_manifest_rejects_symlink_escaping_engine_dir() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside-discover");
        std::fs::write(&outside, b"outside").unwrap();
        let engine_dir = dir.path().join("engine");
        std::fs::create_dir_all(engine_dir.join("target/release/deps")).unwrap();
        std::fs::write(engine_dir.join(HOST_RECORDS), b"{}\n").unwrap();
        std::os::unix::fs::symlink(&outside, engine_dir.join(BUILDER)).unwrap();
        let tc_bin = create_toolchain(&dir.path().join("tc"));
        std::fs::write(
            engine_dir.join(ENGINE_MANIFEST),
            serde_json::to_vec(&serde_json::json!({
                "schema": ENGINE_MANIFEST_SCHEMA_V2,
                "revision": "0123abcd",
                "discover_bin": BUILDER,
                "shell_jsonl": HOST_RECORDS,
                "rlib_dir": "target/release/deps",
                "toolchain_bin": tc_bin,
            }))
            .unwrap(),
        )
        .unwrap();
        let err = ResolvedEngineManifest::load(&engine_dir, "0123abcd").unwrap_err();
        assert!(err.contains("escapes engine_dir"), "{err}");
    }
}
