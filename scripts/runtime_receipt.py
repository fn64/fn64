"""Private proof of a complete, passing runtime screen. No replay on verification."""
from __future__ import annotations

import hashlib
import hmac
import json
from pathlib import Path
import re
import secrets
import subprocess

from runtime_scope import git, runtime_commits

MAX_BATCH = 4
SHORT = 1500
SHORT_SAMPLE = 3
FULL_SAMPLE = 1
HOME = Path.home() / ".local/state/pm/fn64-corpus-audit/runtime-screen"
INDEX = HOME.parent / "wave2/authorized-index-usa-full.json"
GUARD_FILE = ".github/ci/runtime-guards.json"
POLICY_FILE = "tools/stage-d/policy/explore.toml"
CRITERIA_FILE = "tools/stage-d/criteria.toml"
SCORER_FILES = ("tools/stage-d/paired.py", "tools/stage-d/stage_d.py")


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def file_hash(path: Path) -> str:
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def select_guards(keys: list[str], head: str, spec: dict) -> list[str]:
    history, variety, count = spec["history"], spec["variety"], spec["rotate"]
    if not history or set(variety) != {"microcode", "audio", "save", "kernel"} or not all(variety.values()):
        raise ValueError("incomplete guard specification")
    prefixes = set(history)
    for group in variety.values():
        prefixes.update(group.values())
    fixed = set()
    for prefix in prefixes:
        hits = [k for k in keys if k.startswith(prefix)]
        if not re.fullmatch("[0-9a-f]{12}", prefix) or len(hits) != 1:
            raise ValueError("missing or ambiguous guard")
        fixed.update(hits)
    pool = sorted(set(keys) - fixed, key=lambda k: digest((head + k).encode()))
    if type(count) is not int or not 0 < count <= len(pool):
        raise ValueError("invalid guard rotation")
    return sorted(fixed.union(pool[:count]))


def path_for(base: str, head: str) -> Path:
    return HOME / f"{base}-{head}.json"


def eligible(base: str, head: str) -> bool:
    changes = runtime_commits(base, head)
    if not changes:
        return False
    if len(changes) > MAX_BATCH:
        raise ValueError(f"split the {len(changes)} runtime commits into batches of at most {MAX_BATCH}")
    subprocess.run(["git", "merge-base", "--is-ancestor", base, head], check=True)
    return True


def binding(base: str, head: str, out: Path) -> dict:
    # The train checks from trusted main, even when the candidate updates the panel.
    def source(path: str) -> str:
        return digest(git("show", f"{head}:{path}"))

    scorer = {Path(p).name: source(p) for p in SCORER_FILES}
    binaries = {arm: file_hash(out / "build/bin/stage-d" / sha / "fn64-stage-d")
                for arm, sha in (("control", base), ("candidate", head))}
    return {"schema": 2, "base": base, "head": head, "run": out.name, "binaries": binaries,
            "index": file_hash(INDEX), "guards": source(GUARD_FILE), "short_fields": SHORT,
            "policy": source(POLICY_FILE), "criteria": source(CRITERIA_FILE),
            "scorer": digest(json.dumps(scorer, sort_keys=True).encode())}


def mac(doc: dict) -> str:
    key = (HOME / ".key").read_bytes()
    if len(key) != 32:
        raise ValueError("invalid receipt key")
    return hmac.digest(key, json.dumps(doc, sort_keys=True).encode(), "sha256").hex()


def proof(identity: dict, out: Path) -> dict:
    report = json.loads((out / "report.json").read_bytes())
    phases = report["phases"]
    if report.get("stopped") is not False or set(phases) != {str(SHORT), "full"}:
        raise ValueError("incomplete screen")
    index = json.loads(INDEX.read_bytes())
    keys = sorted(entry["sha256"] for entry in index["entries"])
    spec = json.loads(git("show", f"{identity['head']}:{GUARD_FILE}"))
    guards = select_guards(keys, identity["head"], spec)
    evidence = {}
    for label, phase in phases.items():
        name = f"run-{SHORT:04}" if label != "full" else "run-0000"
        if phase.get("stopped") is not False or phase["losses"] != 0 or phase["incomplete"] != 0 or phase["count"] <= 0:
            raise ValueError("screen did not pass")
        data = (out / name / "diff.json").read_bytes()
        rows = json.loads(data)
        expected = keys if label != "full" else guards
        if (sorted(rows) != expected or phase["count"] != len(expected)
                or any(row["losses"] != [] or row["incomplete"] != [] for row in rows.values())):
            raise ValueError("panel incomplete or failed")
        sources = [row["base"] for row in rows.values()]
        hits = sources.count("cache") + sources.count("sample")
        required = min(hits, FULL_SAMPLE if label == "full" else SHORT_SAMPLE)
        if (set(sources) - {"fresh", "cache", "sample"} or sources.count("sample") != required
                or phase["resampled"] != required or phase["reused"] != hits - required):
            raise ValueError("incomplete cache resample")
        evidence[label] = digest(data)
    return {**identity, "report": report, "diffs": evidence, "result": "pass",
            "candidate_manifest": file_hash(out / "candidate.json"), "inputs": file_hash(out / "inputs.json")}


def issue(identity: dict, out: Path) -> None:
    # Only the screen holding the exclusive foreground lock issues receipts.
    if not (HOME / ".key").exists():
        with (HOME / ".key").open("xb") as key:
            key.write(secrets.token_bytes(32))
    doc = proof(identity, out)
    dest = path_for(identity["base"], identity["head"])
    tmp = out / "receipt.tmp"
    tmp.write_text(json.dumps({"proof": doc, "mac": mac(doc)}, sort_keys=True))
    tmp.replace(dest)


def authenticated(base: str, head: str) -> dict:
    signed = json.loads(path_for(base, head).read_bytes())
    doc = signed["proof"]
    if not hmac.compare_digest(mac(doc), signed["mac"]):
        raise ValueError("invalid receipt signature")
    if doc["base"] != base or doc["head"] != head or doc["schema"] != 2:
        raise ValueError("wrong receipt identity")
    return doc


def verify(base: str, head: str) -> None:
    if not eligible(base, head):
        return
    doc = authenticated(base, head)
    out = HOME / doc["run"]
    expected = proof(binding(base, head, out), out)
    if not hmac.compare_digest(mac(expected), mac(doc)):
        raise ValueError("stale screen evidence")


if __name__ == "__main__":
    from runtime_scope import commit
    import sys

    try:
        base_ref, head_ref = sys.argv[1:]
        verify(commit(base_ref), commit(head_ref))
    except Exception as exc:
        reason = str(exc) if type(exc) is ValueError else type(exc).__name__
        sys.exit(f"land: no valid runtime screen receipt ({reason}). Split a failed train, "
                 "sync main and run python3 scripts/runtime_screen.py on the final tip.")
