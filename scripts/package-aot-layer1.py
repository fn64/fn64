#!/usr/bin/env python3
"""Deterministic Layer 1 Native AOT engine packager, manifest builder, and verifier.

Produces verifiable .tar.zst packs per fn64 release revision `<rev>`:
  - aot-engine-<rev>-windows-msvc.tar.zst
  - aot-engine-<rev>-windows-gnullvm.tar.zst
  - aot-engine-<rev>-macos-arm64.tar.zst
  - aot-engine-<rev>-linux-x64.tar.zst

Plus machine-readable manifest & SHA-256 sidecar consumed by the in-app installer:
  - aot-engine-<rev>-manifest.json (schema: fn64.aot-engine-packs.v1)
  - aot-engine-<rev>-manifest.sha256

Subcommands:
  build-stage   Build fn64-discover + fn64-shell-play rlibs for a target pack and stage a clean Layer 1 tree.
  pack          Validate and package a staged Layer 1 tree into a deterministic .tar.zst + .sha256.
  manifest      Verify packed Layer 1 archives and emit aot-engine-<rev>-manifest.json + .sha256.
  verify        Verify a single Layer 1 archive or a complete manifest + archive directory.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import aot_pack_common as common  # noqa: E402

ROOT = common.ROOT
LAYER1_PACK_MANIFEST_SCHEMA = "fn64.aot-engine-packs.v1"
ENGINE_MANIFEST_SCHEMA_V2 = "fn64.aot-engine.v2"
UNIT_SEP = "\x1f"
LAYER1_ARCHIVE_RE = re.compile(
    r"^aot-engine-([0-9a-f]{7,40})-(windows-msvc|windows-gnullvm|macos-arm64|linux-x64)\.tar\.zst$"
)
LINKED_PATH_PREFIXES = ("native=", "all=", "dependency=", "crate=", "framework=")
PRUNE_TARGET_DIRS = frozenset({"incremental", ".fingerprint", "examples", "tmp"})

audit = common.load_sibling_script("clean-ip-bundle-audit")
installer = common.load_sibling_script("install-desktop-app")


def layer1_archive_name(revision: str, pack_id: str) -> str:
    common.validate_revision(revision)
    common.get_target(pack_id)
    return f"aot-engine-{revision}-{pack_id}.tar.zst"


def layer1_extract_subdir(revision: str) -> str:
    common.validate_revision(revision)
    return f"aot-engine/{revision}"


def layer1_manifest_name(revision: str) -> str:
    common.validate_revision(revision)
    return f"aot-engine-{revision}-manifest.json"


def layer1_manifest_sha256_name(revision: str) -> str:
    common.validate_revision(revision)
    return f"aot-engine-{revision}-manifest.sha256"


def _is_abs_or_drive_path(raw: str) -> bool:
    if not raw:
        return False
    if raw.startswith(("/", "\\")):
        return True
    if len(raw) >= 2 and raw[0].isalpha() and raw[1] == ":":
        return True
    return False


def validate_shell_jsonl_relocatable(raw_bytes: bytes) -> None:
    """Verify shell.jsonl is valid JSONL and contains zero absolute runner paths."""
    try:
        text = raw_bytes.decode("utf-8")
    except UnicodeDecodeError as err:
        raise ValueError(f"shell.jsonl is not valid UTF-8: {err}") from None

    non_empty = 0
    for lineno, line in enumerate(text.splitlines(), 1):
        stripped = line.strip()
        if not stripped:
            continue
        non_empty += 1
        try:
            msg = json.loads(stripped)
        except json.JSONDecodeError as err:
            raise ValueError(f"shell.jsonl:{lineno}: invalid JSON ({err})") from None
        if not isinstance(msg, dict):
            raise ValueError(f"shell.jsonl:{lineno}: expected JSON object")

        manifest_path = msg.get("manifest_path")
        if isinstance(manifest_path, str) and _is_abs_or_drive_path(manifest_path):
            raise ValueError(
                f"shell.jsonl:{lineno}: non-relocatable absolute manifest_path detected"
            )

        executable = msg.get("executable")
        if isinstance(executable, str) and _is_abs_or_drive_path(executable):
            raise ValueError(
                f"shell.jsonl:{lineno}: non-relocatable absolute executable path detected"
            )

        filenames = msg.get("filenames")
        if isinstance(filenames, list):
            for item in filenames:
                if isinstance(item, str) and _is_abs_or_drive_path(item):
                    raise ValueError(
                        f"shell.jsonl:{lineno}: non-relocatable absolute artifact filename detected"
                    )

        linked_paths = msg.get("linked_paths")
        if isinstance(linked_paths, list):
            for item in linked_paths:
                if not isinstance(item, str):
                    continue
                raw = item
                for tag in LINKED_PATH_PREFIXES:
                    if raw.startswith(tag):
                        raw = raw[len(tag) :]
                        break
                if _is_abs_or_drive_path(raw):
                    raise ValueError(
                        f"shell.jsonl:{lineno}: non-relocatable absolute linked_paths entry detected"
                    )

    if non_empty == 0:
        raise ValueError("shell.jsonl must contain at least one JSON record")


def validate_engine_json_v2(
    raw_bytes: bytes,
    *,
    expected_revision: str,
    target: common.PackTarget,
    rel_files: set[str],
    rel_dirs: set[str],
) -> dict[str, object]:
    """Validate Layer 1 engine.json matches #1412 fn64.aot-engine.v2 schema strictly."""
    try:
        doc = json.loads(raw_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise ValueError(f"engine.json is unreadable: {err}") from None

    if not isinstance(doc, dict):
        raise ValueError("engine.json must be a JSON object")

    schema = doc.get("schema")
    if schema != ENGINE_MANIFEST_SCHEMA_V2:
        raise ValueError(
            f"engine.json schema must be {ENGINE_MANIFEST_SCHEMA_V2!r}, got {schema!r}"
        )

    revision = doc.get("revision")
    if revision != expected_revision:
        raise ValueError(
            f"engine.json revision mismatch: expected {expected_revision!r}, got {revision!r}"
        )

    discover_raw = doc.get("discover_bin")
    shell_raw = doc.get("shell_jsonl")
    rlib_raw = doc.get("rlib_dir")
    if not isinstance(discover_raw, str):
        raise ValueError("engine.json missing string field `discover_bin`")
    if not isinstance(shell_raw, str):
        raise ValueError("engine.json missing string field `shell_jsonl`")
    if not isinstance(rlib_raw, str):
        raise ValueError("engine.json missing string field `rlib_dir`")

    discover_rel = common.validate_relative_path(discover_raw, field="discover_bin")
    shell_rel = common.validate_relative_path(shell_raw, field="shell_jsonl")
    rlib_rel = common.validate_relative_path(rlib_raw, field="rlib_dir")

    if target.exe_suffix:
        if not discover_rel.lower().endswith(target.exe_suffix):
            raise ValueError(
                f"engine.json discover_bin {discover_rel!r} must end with {target.exe_suffix!r} "
                f"for {target.pack_id}"
            )
    elif discover_rel.lower().endswith(".exe"):
        raise ValueError(
            f"engine.json discover_bin {discover_rel!r} must not end with '.exe' for {target.pack_id}"
        )

    if discover_rel not in rel_files:
        raise ValueError(f"engine.json discover_bin missing from pack: {discover_rel!r}")
    if shell_rel not in rel_files:
        raise ValueError(f"engine.json shell_jsonl missing from pack: {shell_rel!r}")

    rlib_prefix = rlib_rel + "/"
    rlib_files = [
        path for path in rel_files if path.startswith(rlib_prefix) and path.lower().endswith(".rlib")
    ]
    if rlib_rel not in rel_dirs and not any(path.startswith(rlib_prefix) for path in rel_files):
        raise ValueError(f"engine.json rlib_dir directory missing from pack: {rlib_rel!r}")
    if not rlib_files:
        raise ValueError(f"engine.json rlib_dir {rlib_rel!r} contains zero .rlib files")

    # Distributed Layer 1 packs must NEVER embed CI runner absolute toolchain paths.
    if doc.get("toolchain_root") is not None:
        raise ValueError(
            "packaged Layer 1 engine.json must set `toolchain_root` to null "
            "(Layer 2 is discovered independently)"
        )
    if doc.get("toolchain_bin") is not None:
        raise ValueError(
            "packaged Layer 1 engine.json must set `toolchain_bin` to null "
            "(Layer 2 is discovered independently)"
        )

    return doc


def _scrubbed_build_env(
    base_env: dict[str, str],
    *,
    repo_root: Path,
    target_dir: Path,
    revision: str,
    target: common.PackTarget,
    embed_bitcode_no: bool,
) -> dict[str, str]:
    env = dict(base_env)
    for key in (
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CFLAGS",
        "CXXFLAGS",
        "TARGET_CFLAGS",
        "TARGET_CXXFLAGS",
        "RECOMPILED_DIR",
        "RECOMP_H_DIR",
        "ROM",
    ):
        env.pop(key, None)
    for key in list(env):
        if key.startswith(("FN64_", "CARGO_TARGET_")) and key.endswith("RUSTFLAGS"):
            env.pop(key, None)
        elif key.startswith("FN64_"):
            env.pop(key, None)

    home_dir = Path.home().resolve()
    repo_phys = repo_root.resolve()
    target_phys = target_dir.resolve()
    cargo_home = Path(env.get("CARGO_HOME") or (home_dir / ".cargo")).resolve()
    rustup_home = Path(env.get("RUSTUP_HOME") or (home_dir / ".rustup")).resolve()

    remap_pairs = [
        (str(home_dir), "/builder"),
        (str(cargo_home), "/cargo"),
        (str(rustup_home), "/rustup"),
        (str(repo_phys), "/src"),
        (str(target_phys), "/target"),
    ]
    rustflags = [f"--remap-path-prefix={src}={dst}" for src, dst in remap_pairs]
    if embed_bitcode_no:
        rustflags.append("-Cembed-bitcode=no")
    else:
        env["CARGO_PROFILE_RELEASE_LTO"] = "off"

    # Portable CI Layer 1 packs must NEVER enable -Ctarget-cpu=native.
    if target.pack_id == "windows-gnullvm":
        linker = env.get("CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER", "clang")
        env["CC_x86_64_pc_windows_gnullvm"] = env.get("CC_x86_64_pc_windows_gnullvm", "clang")
        env["CXX_x86_64_pc_windows_gnullvm"] = env.get("CXX_x86_64_pc_windows_gnullvm", "clang++")
        env["AR_x86_64_pc_windows_gnullvm"] = env.get("AR_x86_64_pc_windows_gnullvm", "llvm-ar")
        env["CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER"] = linker
        if Path(linker).name.lower() in ("clang", "clang.exe", "clang++", "clang++.exe"):
            rustflags.append("-Clink-arg=-fuse-ld=lld")
        c_prefix = " ".join(f"-ffile-prefix-map={src}={dst}" for src, dst in remap_pairs)
        env["CFLAGS_x86_64_pc_windows_gnullvm"] = c_prefix
        env["CXXFLAGS_x86_64_pc_windows_gnullvm"] = c_prefix
    elif target.pack_id == "windows-msvc":
        rustflags.append("-Clink-arg=/PDBALTPATH:%_PDB%")
        c_prefix = " ".join(f"/clang:-ffile-prefix-map={src}={dst}" for src, dst in remap_pairs)
        env["CC_x86_64_pc_windows_msvc"] = env.get("CC_x86_64_pc_windows_msvc", "clang-cl")
        env["CXX_x86_64_pc_windows_msvc"] = env.get("CXX_x86_64_pc_windows_msvc", "clang-cl")
        env["CFLAGS_x86_64_pc_windows_msvc"] = c_prefix
        env["CXXFLAGS_x86_64_pc_windows_msvc"] = c_prefix
    else:
        c_prefix = " ".join(f"-ffile-prefix-map={src}={dst}" for src, dst in remap_pairs)
        env["CFLAGS"] = c_prefix
        env["CXXFLAGS"] = c_prefix

    env["CARGO_ENCODED_RUSTFLAGS"] = UNIT_SEP.join(rustflags)
    env["CARGO_TARGET_DIR"] = str(target_phys)
    env["CARGO_INCREMENTAL"] = "0"
    env["FN64_BUILD_SHA"] = revision
    env["FN64_BUILD_DIRTY"] = "false"
    env["FN64_AOT_CACHE_REVISION"] = revision
    return env


def _prune_cargo_target_intermediates(target_root: Path) -> None:
    """Remove non-linkable Cargo intermediates (incremental, .fingerprint, *.d) in stage."""
    if not target_root.is_dir():
        return
    for dirpath, dirnames, filenames in os.walk(target_root, topdown=True, followlinks=False):
        current = Path(dirpath)
        keep_dirs: list[str] = []
        for name in dirnames:
            if name in PRUNE_TARGET_DIRS:
                shutil.rmtree(current / name)
            else:
                keep_dirs.append(name)
        dirnames[:] = keep_dirs
        for name in filenames:
            if name.endswith(".d") or name in ("CACHEDIR.TAG", ".rustc_info.json", ".cargo-lock"):
                (current / name).unlink()


def _copy_layer1_notices(repo_root: Path, stage_dir: Path) -> None:
    for rel in ("THIRD-PARTY-NOTICES.txt", "LICENSE-MIT", "LICENSE-APACHE"):
        src = repo_root / rel
        if not src.is_file():
            raise FileNotFoundError(f"required notice/license file missing: {src}")
        shutil.copyfile(src, stage_dir / rel)


APPROVED_GNULLVM_IMPORT_ARCHIVE_RE = re.compile(r"^libwindows\.\d+(?:\.\d+)*\.a$")


def _stage_external_native_libs(
    raw_dir: str,
    stage_dir: Path,
    *,
    pack_id: str,
) -> str | None:
    """Copy ONLY approved `windows_x86_64_gnullvm-*` `libwindows.*.a` import archives.

    Never harvests libraries from system directories (e.g. `/usr/lib/x86_64-linux-gnu`),
    non-`windows-gnullvm` builds, or arbitrary vendor/crate directories.
    """
    if pack_id != "windows-gnullvm":
        return None
    src_dir = Path(raw_dir)
    if not src_dir.is_dir():
        return None
    if src_dir.name.lower() != "lib" or not src_dir.parent.name.lower().startswith(
        "windows_x86_64_gnullvm-"
    ):
        return None
    lower_parts = [p.lower() for p in src_dir.parts]
    if any(seg in audit.FORBIDDEN_MSVC_SDK_PATH_SEGMENTS for seg in lower_parts):
        return None
    dst_dir = stage_dir / "target" / "native-libs"
    copied = False
    for entry in sorted(src_dir.iterdir(), key=lambda p: p.name.lower()):
        if entry.is_dir() or entry.is_symlink():
            continue
        if not APPROVED_GNULLVM_IMPORT_ARCHIVE_RE.fullmatch(entry.name.lower()):
            continue
        if audit._check_aot_toolchain_file(f"target/native-libs/{entry.name}"):
            continue
        dst_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(entry, dst_dir / entry.name)
        copied = True
    return "target/native-libs" if copied else None


def _strip_foreign_shell_jsonl_paths(
    jsonl_path: Path,
    stage_dir: Path,
    repo_root: Path,
    *,
    pack_id: str,
) -> None:
    """Relativize engine/repo paths and stage approved gnullvm crate import archives."""
    installer.relativize_shell_jsonl(jsonl_path, stage_dir, repo_root)
    lines = jsonl_path.read_text(encoding="utf-8").splitlines()
    cleaned: list[str] = []
    for line in lines:
        stripped = line.strip()
        if not stripped:
            continue
        msg = json.loads(stripped)
        if isinstance(msg, dict):
            manifest_path = msg.get("manifest_path")
            if isinstance(manifest_path, str) and _is_abs_or_drive_path(manifest_path):
                # Registry crates have absolute manifest_path under CARGO_HOME; normalize
                # to a deterministic synthetic relative marker so no host paths leak.
                pkg_id = msg.get("package_id") or "external"
                crate_name = msg.get("target", {}).get("name") or str(pkg_id)
                msg["manifest_path"] = f"registry/{crate_name}/Cargo.toml"
            executable = msg.get("executable")
            if isinstance(executable, str):
                rel_exec = installer._relativize_under(executable, stage_dir)
                if rel_exec is not None:
                    msg["executable"] = rel_exec
                elif _is_abs_or_drive_path(executable):
                    msg["executable"] = None
            linked_paths = msg.get("linked_paths")
            if isinstance(linked_paths, list):
                filtered_linked: list[object] = []
                for item in linked_paths:
                    if not isinstance(item, str):
                        continue
                    prefix = ""
                    raw = item
                    for tag in LINKED_PATH_PREFIXES:
                        if raw.startswith(tag):
                            prefix = tag
                            raw = raw[len(tag) :]
                            break
                    if not _is_abs_or_drive_path(raw):
                        filtered_linked.append(item)
                    else:
                        staged_rel = _stage_external_native_libs(
                            raw,
                            stage_dir,
                            pack_id=pack_id,
                        )
                        if staged_rel is not None:
                            rewritten = f"{prefix}{staged_rel}"
                            if rewritten not in filtered_linked:
                                filtered_linked.append(rewritten)
                msg["linked_paths"] = filtered_linked
        cleaned.append(json.dumps(msg))
    jsonl_path.write_text("\n".join(cleaned) + ("\n" if cleaned else ""), encoding="utf-8")


def build_stage_layer1(
    *,
    pack_id: str,
    revision: str,
    stage_dir: Path,
    repo_root: Path = ROOT,
    base_env: dict[str, str] | None = None,
) -> Path:
    """Build fn64-discover + fn64-shell-play for pack_id and stage a clean Layer 1 dir."""
    target = common.get_target(pack_id)
    common.validate_revision(revision)

    if stage_dir.exists():
        shutil.rmtree(stage_dir)
    stage_dir.mkdir(parents=True, exist_ok=True)
    stage_phys = stage_dir.resolve()
    env_src = dict(base_env if base_env is not None else os.environ)

    # 1. Build fn64-discover into a separate scratch target dir so only the binary is staged.
    discover_target_dir = stage_phys.parent / f".discover-target-{pack_id}"
    discover_target_dir.mkdir(parents=True, exist_ok=True)
    discover_env = _scrubbed_build_env(
        env_src,
        repo_root=repo_root,
        target_dir=discover_target_dir,
        revision=revision,
        target=target,
        embed_bitcode_no=False,
    )
    gen_cmd = [
        "cargo",
        "build",
        "--locked",
        "--release",
        "--target",
        target.target_triple,
        "-p",
        "fn64-discover",
        "--bin",
        "fn64-discover",
        "--message-format=json-render-diagnostics",
    ]
    gen_res = subprocess.run(
        gen_cmd,
        cwd=repo_root,
        env=discover_env,
        capture_output=True,
        text=True,
        check=False,
    )
    if gen_res.returncode != 0:
        raise RuntimeError(
            f"fn64-discover build failed for {target.target_triple} (exit {gen_res.returncode}):\n"
            f"{gen_res.stderr}"
        )
    gen_exe = installer.find_generator_executable(gen_res.stdout)
    discover_name = f"fn64-discover{target.exe_suffix}"
    installer.install_binary(
        gen_exe,
        stage_phys / discover_name,
        platform="win32" if target.os_name == "windows" else "linux",
    )

    # 2. Build fn64-shell-play rlibs directly under stage/target with -Cembed-bitcode=no.
    shell_target_dir = stage_phys / "target"
    shell_target_dir.mkdir(parents=True, exist_ok=True)
    shell_env = _scrubbed_build_env(
        env_src,
        repo_root=repo_root,
        target_dir=shell_target_dir,
        revision=revision,
        target=target,
        embed_bitcode_no=True,
    )
    shell_jsonl_path = stage_phys / "shell.jsonl"
    shell_cmd = [
        "cargo",
        "build",
        "--locked",
        "--release",
        "--target",
        target.target_triple,
        "--manifest-path",
        "crates/fn64-shell/play/Cargo.toml",
        "--lib",
        "--message-format=json-render-diagnostics",
    ]
    with shell_jsonl_path.open("wb") as out_fh:
        shell_res = subprocess.run(
            shell_cmd,
            cwd=repo_root,
            env=shell_env,
            stdout=out_fh,
            check=False,
        )
    if shell_res.returncode != 0:
        raise RuntimeError(
            f"fn64-shell-play build failed for {target.target_triple} (exit {shell_res.returncode})"
        )

    _strip_foreign_shell_jsonl_paths(
        shell_jsonl_path,
        stage_phys,
        repo_root,
        pack_id=target.pack_id,
    )
    _prune_cargo_target_intermediates(shell_target_dir)
    installer.copy_support_files(repo_root, stage_phys)
    _copy_layer1_notices(repo_root, stage_phys)

    rlib_dir = installer.detect_rlib_dir(stage_phys, shell_jsonl_path)
    installer.write_engine_manifest(
        stage_phys,
        revision,
        toolchain_bin=None,
        toolchain_root=None,
        discover_bin=discover_name,
        shell_jsonl="shell.jsonl",
        rlib_dir=rlib_dir,
        platform="win32" if target.os_name == "windows" else "linux",
    )

    ok, violations = audit.scan_aot_layer1_bundle(stage_phys)
    if not ok:
        raise ValueError("staged Layer 1 failed clean-IP audit: " + "; ".join(violations[:10]))
    return stage_phys


def _collect_stage_rel_sets(stage_dir: Path) -> tuple[set[str], set[str]]:
    root = stage_dir.resolve()
    rel_files: set[str] = set()
    rel_dirs: set[str] = set()
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        current = Path(dirpath)
        for name in dirnames:
            rel_dirs.add((current / name).relative_to(root).as_posix())
        for name in filenames:
            rel_files.add((current / name).relative_to(root).as_posix())
    return rel_files, rel_dirs


def pack_layer1(
    stage_dir: Path,
    *,
    pack_id: str,
    revision: str,
    output_dir: Path,
    zstd_level: int = common.DEFAULT_ZSTD_LEVEL,
    rustc_version: str | None = None,
) -> dict[str, object]:
    """Audit, deterministically pack, and verify a Layer 1 archive + .sha256 sidecar."""
    target = common.get_target(pack_id)
    common.validate_revision(revision)
    pinned_rustc = rustc_version or common.read_pinned_rustc_version()

    ok, violations = audit.scan_aot_layer1_bundle(stage_dir)
    if not ok:
        raise ValueError("Layer 1 clean-IP audit failed: " + "; ".join(violations[:20]))

    rel_files, rel_dirs = _collect_stage_rel_sets(stage_dir)
    engine_json_path = stage_dir / "engine.json"
    if not engine_json_path.is_file():
        raise ValueError(f"staged Layer 1 directory missing engine.json: {stage_dir}")
    engine_doc = validate_engine_json_v2(
        engine_json_path.read_bytes(),
        expected_revision=revision,
        target=target,
        rel_files=rel_files,
        rel_dirs=rel_dirs,
    )
    shell_rel = str(engine_doc["shell_jsonl"])
    validate_shell_jsonl_relocatable((stage_dir / shell_rel).read_bytes())

    archive_name = layer1_archive_name(revision, pack_id)
    extract_subdir = layer1_extract_subdir(revision)
    archive_path = output_dir / archive_name

    discover_rel = common.validate_relative_path(str(engine_doc["discover_bin"]), field="discover_bin")

    def _is_exec(rel_posix: str, src_path: Path) -> bool:
        if target.os_name == "windows":
            return rel_posix.lower().endswith((".exe", ".bat", ".cmd"))
        return rel_posix == discover_rel or common._is_file_executable(src_path)

    digest, _size_bytes, _uncompressed_bytes, _file_count = common.write_deterministic_tar_zst(
        stage_dir,
        extract_subdir,
        archive_path,
        zstd_level=zstd_level,
        executable_predicate=_is_exec,
    )

    verified = verify_layer1_archive(
        archive_path,
        pack_id=pack_id,
        revision=revision,
        expected_sha256=digest,
        rustc_version=pinned_rustc,
    )
    common.write_sha256_file(
        output_dir / f"{archive_name}.sha256",
        [(archive_name, str(verified["sha256"]))],
    )
    return verified


def verify_layer1_archive(
    archive_path: Path,
    *,
    pack_id: str,
    revision: str,
    expected_sha256: str | None = None,
    rustc_version: str | None = None,
) -> dict[str, object]:
    """Verify SHA-256, archive safety, engine.json v2, shell.jsonl, notices, and clean-IP."""
    target = common.get_target(pack_id)
    common.validate_revision(revision)
    pinned_rustc = rustc_version or common.read_pinned_rustc_version()
    extract_subdir = layer1_extract_subdir(revision)

    # First pass inspects the tar stream and captures engine.json + notices + default shell.jsonl.
    verified = common.inspect_and_verify_tar_zst(
        archive_path,
        expected_prefix=extract_subdir,
        expected_sha256=expected_sha256,
        capture_files=(
            "engine.json",
            "shell.jsonl",
            *audit.AOT_PACK_NOTICE_FILENAMES,
        ),
    )

    notices_bytes = next(
        (
            verified.captured[name]
            for name in audit.AOT_PACK_NOTICE_FILENAMES
            if name in verified.captured
        ),
        None,
    )
    notices_text: str | None = None
    if notices_bytes is not None:
        try:
            notices_text = notices_bytes.decode("utf-8")
        except UnicodeDecodeError as err:
            raise ValueError(f"THIRD-PARTY-NOTICES is not valid UTF-8: {err}") from None

    clean, violations = audit.audit_aot_relative_paths(
        verified.rel_files,
        layer="layer1",
        notices_text=notices_text,
    )
    if not clean:
        raise ValueError(
            f"Layer 1 archive {archive_path.name} failed clean-IP audit: "
            + "; ".join(violations[:20])
        )

    engine_bytes = verified.captured.get("engine.json")
    if engine_bytes is None:
        raise ValueError(f"Layer 1 archive {archive_path.name} missing engine.json")

    rel_files = set(verified.rel_files)
    rel_dirs = set(verified.rel_dirs)
    engine_doc = validate_engine_json_v2(
        engine_bytes,
        expected_revision=revision,
        target=target,
        rel_files=rel_files,
        rel_dirs=rel_dirs,
    )

    shell_rel = common.validate_relative_path(str(engine_doc["shell_jsonl"]), field="shell_jsonl")
    shell_bytes = verified.captured.get(shell_rel)
    if shell_bytes is None:
        second = common.inspect_and_verify_tar_zst(
            archive_path,
            expected_prefix=extract_subdir,
            expected_sha256=verified.sha256,
            capture_files=(shell_rel,),
        )
        shell_bytes = second.captured.get(shell_rel)
    if shell_bytes is None:
        raise ValueError(f"Layer 1 archive {archive_path.name} missing {shell_rel!r}")
    validate_shell_jsonl_relocatable(shell_bytes)

    return {
        "pack_id": target.pack_id,
        "abi_lane": target.abi_lane,
        "target_triple": target.target_triple,
        "os": target.os_name,
        "arch": target.arch,
        "filename": archive_path.name,
        "sha256": verified.sha256,
        "size_bytes": verified.size_bytes,
        "uncompressed_bytes": verified.uncompressed_bytes,
        "file_count": verified.file_count,
        "extract_subdir": extract_subdir,
        "engine_manifest_schema": ENGINE_MANIFEST_SCHEMA_V2,
        "rustc_version": pinned_rustc,
    }


def build_layer1_manifest(
    revision: str,
    archive_paths: list[Path],
    *,
    output_dir: Path,
    base_url: str | None = None,
    rustc_version: str | None = None,
    require_all_targets: bool = False,
) -> tuple[Path, Path, dict[str, object]]:
    """Verify Layer 1 archives and write aot-engine-<rev>-manifest.{json,sha256}."""
    common.validate_revision(revision)
    pinned_rustc = rustc_version or common.read_pinned_rustc_version()
    if not archive_paths:
        raise ValueError("at least one Layer 1 archive is required to build a manifest")

    artifacts: dict[str, dict[str, object]] = {}
    checksum_entries: list[tuple[str, str]] = []
    normalized_base = common.validate_pack_base_url(base_url) if base_url is not None else None

    for archive_path in sorted(archive_paths, key=lambda p: p.name):
        match = LAYER1_ARCHIVE_RE.fullmatch(archive_path.name)
        if match is None:
            raise ValueError(
                f"unexpected Layer 1 archive filename {archive_path.name!r}; "
                f"expected aot-engine-<rev>-<pack_id>.tar.zst"
            )
        file_rev, pack_id = match.group(1), match.group(2)
        if file_rev != revision:
            raise ValueError(
                f"archive {archive_path.name} revision {file_rev!r} does not match {revision!r}"
            )
        if pack_id in artifacts:
            raise ValueError(f"duplicate Layer 1 pack_id {pack_id!r}")

        entry = verify_layer1_archive(
            archive_path,
            pack_id=pack_id,
            revision=revision,
            rustc_version=pinned_rustc,
        )
        if normalized_base is not None:
            entry["url"] = f"{normalized_base}/{archive_path.name}"
        artifacts[pack_id] = entry
        checksum_entries.append((archive_path.name, str(entry["sha256"])))

    if require_all_targets:
        missing = sorted(set(common.PACK_TARGETS) - set(artifacts))
        if missing:
            raise ValueError(f"missing required Layer 1 targets: {', '.join(missing)}")

    manifest_doc: dict[str, object] = {
        "schema": LAYER1_PACK_MANIFEST_SCHEMA,
        "revision": revision,
        "rustc_version": pinned_rustc,
        "engine_manifest_schema": ENGINE_MANIFEST_SCHEMA_V2,
        "artifacts": {k: artifacts[k] for k in sorted(artifacts)},
    }

    output_dir.mkdir(parents=True, exist_ok=True)
    manifest_path = output_dir / layer1_manifest_name(revision)
    tmp_manifest = manifest_path.with_name(manifest_path.name + ".tmp")
    tmp_manifest.write_text(
        json.dumps(manifest_doc, indent=2, sort_keys=False) + "\n",
        encoding="utf-8",
        newline="\n",
    )
    os.replace(tmp_manifest, manifest_path)

    manifest_sha = common.sha256_file(manifest_path)
    checksum_entries.append((manifest_path.name, manifest_sha))
    sha_path = common.write_sha256_file(
        output_dir / layer1_manifest_sha256_name(revision),
        checksum_entries,
    )
    return manifest_path, sha_path, manifest_doc


def verify_layer1_manifest(
    manifest_path: Path,
    archives_dir: Path,
    *,
    expected_revision: str | None = None,
    check_rustc_pin: bool = True,
) -> dict[str, object]:
    """Verify a Layer 1 manifest JSON, optional .sha256 file, and every listed archive."""
    doc = json.loads(manifest_path.read_text(encoding="utf-8"))
    if not isinstance(doc, dict):
        raise ValueError("Layer 1 manifest must be a JSON object")
    if doc.get("schema") != LAYER1_PACK_MANIFEST_SCHEMA:
        raise ValueError(
            f"unsupported Layer 1 manifest schema: {doc.get('schema')!r} "
            f"(expected {LAYER1_PACK_MANIFEST_SCHEMA!r})"
        )
    revision = common.validate_revision(str(doc.get("revision", "")))
    if expected_revision is not None and revision != expected_revision:
        raise ValueError(
            f"manifest revision {revision!r} does not match expected {expected_revision!r}"
        )
    if doc.get("engine_manifest_schema") != ENGINE_MANIFEST_SCHEMA_V2:
        raise ValueError(
            f"unexpected engine_manifest_schema: {doc.get('engine_manifest_schema')!r}"
        )

    rustc_version = doc.get("rustc_version")
    if not isinstance(rustc_version, str) or not common.EXACT_SEMVER_RE.fullmatch(rustc_version):
        raise ValueError(f"invalid rustc_version in manifest: {rustc_version!r}")
    if check_rustc_pin:
        pinned = common.read_pinned_rustc_version()
        if rustc_version != pinned:
            raise ValueError(
                f"manifest rustc_version {rustc_version!r} does not match "
                f"rust-toolchain.toml ({pinned!r})"
            )

    sha_file = manifest_path.with_suffix(".sha256")
    recorded_sha: dict[str, str] | None = None
    if sha_file.is_file():
        recorded_sha = common.parse_sha256_file(sha_file)
        actual_manifest_sha = common.sha256_file(manifest_path)
        if recorded_sha.get(manifest_path.name) != actual_manifest_sha:
            raise ValueError(
                f"SHA-256 mismatch for {manifest_path.name} in {sha_file.name}"
            )

    artifacts = doc.get("artifacts")
    if not isinstance(artifacts, dict) or not artifacts:
        raise ValueError("Layer 1 manifest must contain a non-empty `artifacts` object")

    for pack_id, entry in artifacts.items():
        target = common.get_target(pack_id)
        if not isinstance(entry, dict):
            raise ValueError(f"manifest artifact {pack_id!r} must be an object")
        expected_filename = layer1_archive_name(revision, pack_id)
        if entry.get("filename") != expected_filename:
            raise ValueError(
                f"manifest artifact {pack_id!r} filename mismatch: {entry.get('filename')!r}"
            )
        if entry.get("abi_lane") != target.abi_lane or entry.get("target_triple") != target.target_triple:
            raise ValueError(f"manifest artifact {pack_id!r} target/abi_lane mismatch")
        if entry.get("extract_subdir") != layer1_extract_subdir(revision):
            raise ValueError(f"manifest artifact {pack_id!r} extract_subdir mismatch")
        if "url" in entry and entry["url"] is not None:
            url_val = entry["url"]
            if not isinstance(url_val, str):
                raise ValueError(f"manifest artifact {pack_id!r} url must be a string")
            common.validate_pack_download_url(url_val, expected_filename=expected_filename)

        expected_sha = str(entry.get("sha256", ""))
        if recorded_sha is not None and recorded_sha.get(expected_filename) != expected_sha:
            raise ValueError(
                f"SHA-256 mismatch between manifest and {sha_file.name} for {expected_filename}"
            )

        archive_path = archives_dir / expected_filename
        verified = verify_layer1_archive(
            archive_path,
            pack_id=pack_id,
            revision=revision,
            expected_sha256=expected_sha,
            rustc_version=rustc_version,
        )
        if entry.get("size_bytes") != verified["size_bytes"]:
            raise ValueError(f"size_bytes mismatch for {expected_filename}")
        if entry.get("uncompressed_bytes") != verified["uncompressed_bytes"]:
            raise ValueError(f"uncompressed_bytes mismatch for {expected_filename}")
        if entry.get("file_count") != verified["file_count"]:
            raise ValueError(f"file_count mismatch for {expected_filename}")

    return doc


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_stage = sub.add_parser("build-stage", help="Build and stage a Layer 1 tree for a pack target")
    p_stage.add_argument("--pack-id", required=True, choices=sorted(common.PACK_TARGETS))
    p_stage.add_argument("--revision", required=True)
    p_stage.add_argument("--stage-dir", type=Path, required=True)

    p_pack = sub.add_parser("pack", help="Audit and deterministically pack a staged Layer 1 tree")
    p_pack.add_argument("--pack-id", required=True, choices=sorted(common.PACK_TARGETS))
    p_pack.add_argument("--revision", required=True)
    p_pack.add_argument("--stage-dir", type=Path, required=True)
    p_pack.add_argument("--output-dir", type=Path, required=True)
    p_pack.add_argument("--zstd-level", type=int, default=common.DEFAULT_ZSTD_LEVEL)

    p_manifest = sub.add_parser("manifest", help="Verify Layer 1 archives and emit manifest + .sha256")
    p_manifest.add_argument("--revision", required=True)
    p_manifest.add_argument("--output-dir", type=Path, required=True)
    p_manifest.add_argument("--base-url", default=None)
    p_manifest.add_argument("--require-all-targets", action="store_true")
    p_manifest.add_argument("archives", nargs="+", type=Path)

    p_verify = sub.add_parser("verify", help="Verify a Layer 1 archive or manifest + archive directory")
    group = p_verify.add_mutually_exclusive_group(required=True)
    group.add_argument("--archive", type=Path)
    group.add_argument("--manifest", type=Path)
    p_verify.add_argument("--pack-id", choices=sorted(common.PACK_TARGETS), default=None)
    p_verify.add_argument("--revision", default=None)
    p_verify.add_argument("--sha256", default=None)
    p_verify.add_argument("--dir", type=Path, default=None, help="Directory holding archives for --manifest")
    p_verify.add_argument("--skip-rustc-pin-check", action="store_true")

    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        if args.command == "build-stage":
            staged = build_stage_layer1(
                pack_id=args.pack_id,
                revision=args.revision,
                stage_dir=args.stage_dir,
            )
            print(json.dumps({"staged": str(staged), "pack_id": args.pack_id, "revision": args.revision}))
            return 0
        if args.command == "pack":
            result = pack_layer1(
                args.stage_dir,
                pack_id=args.pack_id,
                revision=args.revision,
                output_dir=args.output_dir,
                zstd_level=args.zstd_level,
            )
            print(json.dumps(result, indent=2))
            return 0
        if args.command == "manifest":
            manifest_path, sha_path, doc = build_layer1_manifest(
                args.revision,
                args.archives,
                output_dir=args.output_dir,
                base_url=args.base_url,
                require_all_targets=args.require_all_targets,
            )
            print(
                json.dumps(
                    {
                        "manifest": str(manifest_path),
                        "sha256_file": str(sha_path),
                        "artifact_count": len(doc["artifacts"]),
                    },
                    indent=2,
                )
            )
            return 0
        if args.command == "verify":
            if args.archive is not None:
                pack_id = args.pack_id
                revision = args.revision
                if pack_id is None or revision is None:
                    match = LAYER1_ARCHIVE_RE.fullmatch(args.archive.name)
                    if match is None:
                        raise ValueError(
                            "pass --pack-id and --revision when archive name does not match "
                            "aot-engine-<rev>-<pack_id>.tar.zst"
                        )
                    revision = revision or match.group(1)
                    pack_id = pack_id or match.group(2)
                result = verify_layer1_archive(
                    args.archive,
                    pack_id=pack_id,
                    revision=revision,
                    expected_sha256=args.sha256,
                )
                print(json.dumps({"verified": True, "artifact": result}, indent=2))
                return 0
            archives_dir = args.dir if args.dir is not None else args.manifest.parent
            doc = verify_layer1_manifest(
                args.manifest,
                archives_dir,
                expected_revision=args.revision,
                check_rustc_pin=not args.skip_rustc_pin_check,
            )
            print(
                json.dumps(
                    {
                        "verified": True,
                        "revision": doc["revision"],
                        "artifacts": sorted(doc["artifacts"].keys()),
                    },
                    indent=2,
                )
            )
            return 0
    except (OSError, ValueError, RuntimeError) as err:
        print(f"package-aot-layer1: FAIL: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
