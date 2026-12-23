"""Private proof of a complete, passing runtime screen. No replay on verification."""
from __future__ import annotations

import hashlib
import hmac
import json
from pathlib import Path
import re
import secrets
import subprocess
import sys

from runtime_scope import content, git, restored_main, runtime_commits

MAX_BATCH = 4
SHORT = 1500
FULL_CAP = 1500
INDEX_COUNT = 341
INDEX_SHA = "5e7df47a9feba64ebbb39440b1564c9e740b3528f7600c26431fbb7c63302ea7"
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


def inventory(data: bytes) -> list[str]:
    if digest(data) != INDEX_SHA:
        raise ValueError("CoS decision required for changed authorized index")
    keys = sorted(entry["sha256"] for entry in json.loads(data)["entries"])
    if len(keys) != INDEX_COUNT or len(set(keys)) != INDEX_COUNT:
        raise ValueError("CoS decision required for changed input count")
    return keys


def guard_union(keys: list[str], base: str, head: str) -> list[str]:
    panel = set()
    for sha in (base, head):
        spec = json.loads(git("show", f"{sha}:{GUARD_FILE}"))
        panel.update(select_guards(keys, sha, spec))
    return sorted(panel)


def check_runner(base: str, head: str) -> None:
    protected = ("tools/stage-d", "tools/corpus-ledger", "scripts/probe-at-main.sh",
                 "scripts/cargo-slot.sh", "scripts/runtime_*.py")
    if git("diff", "--name-only", "-z", base, head, "--", *protected):
        raise ValueError("CoS decision required for a runner, scorer, policy or criteria change")


def evidence_key(base: str, head: str) -> str:
    return f"{content(base)}-{content(head)}"


def alias(base: str, head: str) -> Path:
    return HOME / f"screen-{evidence_key(base, head)}"


def attempts(base: str, head: str) -> Path:
    return HOME / f"failed-{evidence_key(base, head)}.jsonl"


def path_for(base: str, head: str) -> Path:
    return HOME / f"{base}-{head}.json"


def eligible(base: str, head: str) -> bool:
    changes = runtime_commits(base, head)
    if not changes:
        return False
    if len(changes) > MAX_BATCH:
        raise ValueError(f"split the {len(changes)} runtime commits into batches of at most {MAX_BATCH}")
    if git("rev-list", "--merges", f"{base}..{head}"):
        raise ValueError("linear runtime train required")
    fork = git("merge-base", base, head).decode().strip()
    if fork != base and runtime_commits(fork, base):
        raise ValueError("runtime base has moved")
    return True


def binding(base: str, head: str, out: Path) -> dict:
    # The train checks from trusted main, even when the candidate updates the panel.
    def source(path: str) -> str:
        return digest(git("show", f"{head}:{path}"))

    check_runner(base, head)
    scorer = {Path(p).name: source(p) for p in SCORER_FILES}
    binaries = {arm: file_hash(out / "build/bin/stage-d" / sha / "fn64-stage-d")
                for arm, sha in (("control", base), ("candidate", head))}
    return {"schema": 3, "content": evidence_key(base, head), "shell_exercised": False,
            "full_cap_secs": FULL_CAP, "index_count": INDEX_COUNT,
            "base_guards": digest(git("show", f"{base}:{GUARD_FILE}")),
            "base": base, "head": head, "run": out.name, "binaries": binaries,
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
    base, head = identity["base"], identity["head"]
    keys = inventory(INDEX.read_bytes())
    guards = guard_union(keys, base, head)
    history = attempts(base, head)
    failures = [json.loads(line) for line in history.read_text().splitlines()] if history.exists() else []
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
    return {**identity, "failed_attempts": failures, "report": report, "diffs": evidence, "result": "pass",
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
    tmp.write_text(json.dumps([identity["base"], identity["head"]]))
    tmp.replace(alias(identity["base"], identity["head"]))


def authenticated(base: str, head: str) -> dict:
    signed = json.loads(path_for(base, head).read_bytes())
    doc = signed["proof"]
    if not hmac.compare_digest(mac(doc), signed["mac"]):
        raise ValueError("invalid receipt signature")
    if doc["base"] != base or doc["head"] != head or doc["schema"] != 3:
        raise ValueError("wrong receipt identity")
    return doc


def verify(base: str, head: str) -> None:
    if not eligible(base, head):
        return
    check_runner(base, head)
    pointer = alias(base, head)
    if not pointer.exists():
        # A stale branch pointing behind main is never a revert.
        if git("merge-base", base, head).decode().strip() == base:
            restored = restored_main(base, head)
            if restored:
                print(f"runtime revert {base}..{head} restores main {restored}", file=sys.stderr)
                return
        raise ValueError("missing receipt")
    old_base, old_head = json.loads(pointer.read_bytes())
    if not all(re.fullmatch("[0-9a-f]{40,64}", sha) for sha in (old_base, old_head)):
        raise ValueError("invalid receipt pointer")
    if (base, head) != (old_base, old_head):
        if (path_for(base, head).exists()
                or evidence_key(old_base, old_head) != evidence_key(base, head)
                or git("merge-base", old_base, base).decode().strip() != old_base
                or runtime_commits(old_base, base)
                or (old_base == base and not git("diff", "--name-only", old_head, head))):
            raise ValueError("receipt does not cover this main and tip")
        base, head = old_base, old_head
    doc = authenticated(base, head)
    out = HOME / doc["run"]
    expected = proof(binding(base, head, out), out)
    if not hmac.compare_digest(mac(expected), mac(doc)):
        raise ValueError("stale screen evidence")


if __name__ == "__main__":
    from runtime_scope import commit

    try:
        base_ref, head_ref = sys.argv[1:]
        verify(commit(base_ref), commit(head_ref))
    except Exception as exc:
        reason = str(exc) if type(exc) is ValueError else type(exc).__name__
        sys.exit(f"land: no valid runtime screen receipt ({reason}). Split a failed train, "
                 "sync main and run python3 scripts/runtime_screen.py on the final tip.")
