"""Reuse only the authenticated candidate of a complete screen as a new control."""
from __future__ import annotations

import json
import os
from pathlib import Path
import platform
import re
import secrets
import shutil
import subprocess
import sys

import runtime_receipt as receipt
from runtime_scope import content


def fingerprint(value: object) -> str:
    return receipt.digest(json.dumps(value, sort_keys=True, separators=(",", ":")).encode())


def capture_env() -> dict[str, str]:
    node = shutil.which("node")
    path = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
    if node:
        path.insert(0, str(Path(node).resolve().parent))
    env = {"HOME": str(Path.home()), "LANG": "C", "LC_ALL": "C", "TZ": "UTC", "PATH": os.pathsep.join(path)}
    if "FN64_RUN_SLOT_CLI" in os.environ:
        env["FN64_RUN_SLOT_CLI"] = str(Path(os.environ["FN64_RUN_SLOT_CLI"]).resolve())
    return env


def environment(slot: list[str]) -> str:
    tools = {arg: receipt.file_hash(Path(arg)) for arg in slot if os.path.isabs(arg) and Path(arg).is_file()}
    return fingerprint([capture_env(), platform.uname(), platform.mac_ver(), sys.version, slot, tools])


def pointer(head: str) -> Path:
    return receipt.HOME / f"base-{content(head)}"


def previous(base: str, context: dict) -> dict | None:
    try:
        parent, measured = json.loads(pointer(base).read_bytes())
        if not all(re.fullmatch("[0-9a-f]{40,64}", sha) for sha in (parent, measured)):
            return None
        if content(measured) != content(base):
            return None
        proof = receipt.authenticated(parent, measured)
        if proof["result"] != "pass":
            return None
        source = receipt.HOME / proof["run"]
        data = (source / "candidate.json").read_bytes()
        if receipt.digest(data) != proof["candidate_manifest"]:
            return None
        manifest = json.loads(data)
        if (manifest["head"] != measured or manifest["context"] != context
                or manifest["binary"] != proof["binaries"]["candidate"]):
            return None
        return manifest | {"source": source, "base": base}
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError):
        return None


def copy_binary(cache: dict, out: Path) -> Path | None:
    relative = Path("build/bin/stage-d") / cache["head"] / "fn64-stage-d"
    source = cache["source"] / relative
    if not source.is_file() or receipt.file_hash(source) != cache["binary"]:
        return None
    target = out / "build/bin/stage-d" / cache["base"] / "fn64-stage-d"
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, target)
    if receipt.file_hash(target) != cache["binary"]:
        raise ValueError("base binary changed during copy")
    return target


def describe(rom: str, normalized: str, records: dict) -> dict:
    return {"rom": rom, "normalized": normalized, "roles": sorted(records.keys() - {"tiers"}),
            "tiers": records.get("tiers"), "digest": fingerprint(records)}


def matches(cache: dict | None, binary: str, panel: str, key: str, normalized: str) -> bool:
    if not cache or cache["binary"] != binary:
        return False
    row = cache["panels"].get(panel, {}).get(key)
    return bool(row and row["normalized"] == normalized)


def read(cache: dict, panel: str, key: str) -> dict:
    row = cache["panels"][panel][key]
    root = cache["source"] / panel / "captures/candidate" / row["rom"]
    records = {role: json.loads((root / role / "run.json").read_bytes()) for role in row["roles"]}
    if row["tiers"] is not None:
        records["tiers"] = row["tiers"]
    if fingerprint(records) != row["digest"]:
        raise ValueError("cached base evidence changed")
    return records


def sample(hits: list[str], fields: int | None) -> set[str]:
    count = receipt.SHORT_SAMPLE if fields else receipt.FULL_SAMPLE
    return set(secrets.SystemRandom().sample(hits, min(len(hits), count)))


def guest_result(records: dict) -> str:
    return fingerprint({role: {k: v for k, v in row.items() if k not in ("wall_secs", "emulation_secs")}
                        for role, row in records.items()})
