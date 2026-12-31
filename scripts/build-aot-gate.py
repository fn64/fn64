#!/usr/bin/env python3
"""Emit Cargo JSON messages for fn64-discover, K10 field probe, or desktop shell lib.

Cross-platform Python counterpart to scripts/build-aot-gate.sh with zero bash
dependency (designed for Windows x86_64 MSVC and Unix hosts alike).

Usage:
  python3 scripts/build-aot-gate.py [--k10 [--turn-check] | --shell]
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent
UNIT_SEP = "\x1f"
UNRESOLVED_BUILD_DIR_TOKENS = (
    "{workspace-root}",
    "{workspace-path-hash}",
    "{cargo-cache-home}",
)


def parse_mode(argv: list[str]) -> tuple[str, list[str]]:
    if not argv:
        return "Cargo.toml", ["-p", "fn64-discover", "--bin", "fn64-discover"]
    if argv == ["--k10"]:
        return "tools/k10-probe/Cargo.toml", ["--lib", "--bin", "fn64-k10-probe"]
    if argv == ["--k10", "--turn-check"]:
        return (
            "tools/k10-probe/Cargo.toml",
            ["--lib", "--bin", "fn64-k10-probe", "--features", "turn-check"],
        )
    if argv == ["--shell"]:
        return "crates/fn64-shell/play/Cargo.toml", ["--lib"]
    raise ValueError(
        "usage: scripts/build-aot-gate.py [--k10 [--turn-check]|--shell]"
    )


def git_revision_state(root: Path) -> tuple[str | None, bool | None]:
    head = subprocess.run(
        ["git", "rev-parse", "--verify", "HEAD"],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )
    if head.returncode != 0:
        return None, None
    revision = head.stdout.strip()
    status = subprocess.run(
        ["git", "status", "--porcelain"],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
    )
    return revision, bool(status.stdout.strip())


def physical_directory(path: Path) -> Path:
    path.mkdir(parents=True, exist_ok=True)
    return path.resolve()


def resolve_target_dir(root: Path, manifest: str, env: dict[str, str]) -> Path:
    configured = env.get("CARGO_TARGET_DIR") or env.get("CARGO_BUILD_TARGET_DIR")
    if configured:
        return physical_directory(Path(configured))
    meta = subprocess.run(
        [
            "cargo",
            "metadata",
            "--manifest-path",
            manifest,
            "--locked",
            "--no-deps",
            "--format-version=1",
        ],
        cwd=root,
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    target = json.loads(meta.stdout)["target_directory"]
    return physical_directory(Path(target))


def initial_rustflags(env: dict[str, str]) -> list[str]:
    if "CARGO_ENCODED_RUSTFLAGS" in env:
        raw = env["CARGO_ENCODED_RUSTFLAGS"]
        return raw.split(UNIT_SEP) if raw else []
    rustflags = env.get("RUSTFLAGS", "")
    if not rustflags.strip():
        return []
    return rustflags.split()


def build_gate_environment(
    root: Path,
    manifest: str,
    base_env: dict[str, str],
    *,
    revision: str | None,
    dirty: bool | None,
    target_dir: Path,
) -> dict[str, str]:
    env = dict(base_env)
    root_phys = root.resolve()
    target_phys = physical_directory(target_dir)
    env["CARGO_TARGET_DIR"] = str(target_phys)

    build_phys = target_phys
    raw_build_dir = env.get("CARGO_BUILD_BUILD_DIR", "")
    if raw_build_dir:
        if any(token in raw_build_dir for token in UNRESOLVED_BUILD_DIR_TOKENS):
            raise ValueError(
                "build-aot-gate: set CARGO_BUILD_BUILD_DIR to a resolved path for stable remapping"
            )
        build_phys = physical_directory(Path(raw_build_dir))
        env["CARGO_BUILD_BUILD_DIR"] = str(build_phys)

    if revision is not None and dirty is not None:
        env["FN64_BUILD_SHA"] = revision
        env["FN64_BUILD_DIRTY"] = "true" if dirty else "false"

    flags = initial_rustflags(env)
    flags.append(f"--remap-path-prefix={root_phys}=/fn64")
    flags.append(f"--remap-path-prefix={target_phys}=/fn64/target")
    if build_phys != target_phys:
        flags.append(f"--remap-path-prefix={build_phys}=/fn64/target")

    if manifest == "tools/k10-probe/Cargo.toml":
        flags.append("-Cembed-bitcode=yes")
    elif manifest == "crates/fn64-shell/play/Cargo.toml":
        flags.append("-Cembed-bitcode=no")
    else:
        env["CARGO_PROFILE_RELEASE_LTO"] = "off"

    encoded = UNIT_SEP.join(flags)
    is_pgo = "profile-generate" in encoded or "profile-use" in encoded
    if env.get("FN64_BUILD_DIRTY") == "false" and not is_pgo:
        env["FN64_AOT_CACHE_REVISION"] = env.get("FN64_BUILD_SHA", "")
    else:
        env["FN64_AOT_CACHE_REVISION"] = ""

    env["CARGO_ENCODED_RUSTFLAGS"] = encoded
    # Cargo ignores RUSTFLAGS when CARGO_ENCODED_RUSTFLAGS is set, but dropping
    # it avoids stale copies leaking into nested scripts.
    env.pop("RUSTFLAGS", None)
    return env


def build_command(manifest: str, targets: list[str]) -> list[str]:
    return [
        "cargo",
        "build",
        "--locked",
        "--release",
        "--manifest-path",
        manifest,
        *targets,
        "--message-format=json-render-diagnostics",
    ]


def main(argv: list[str]) -> int:
    try:
        manifest, targets = parse_mode(argv)
    except ValueError as err:
        print(str(err), file=sys.stderr)
        return 2

    base_env = dict(os.environ)
    revision, dirty = git_revision_state(ROOT)
    try:
        target_dir = resolve_target_dir(ROOT, manifest, base_env)
        env = build_gate_environment(
            ROOT,
            manifest,
            base_env,
            revision=revision,
            dirty=dirty,
            target_dir=target_dir,
        )
    except ValueError as err:
        print(str(err), file=sys.stderr)
        return 2

    cmd = build_command(manifest, targets)
    result = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
    return result.returncode


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
