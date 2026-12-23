"""Private proof of a complete, passing runtime screen. No replay on verification."""
from __future__ import annotations

from collections.abc import Callable
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import secrets
import stat
import subprocess
import sys
import time

from runtime_scope import affects_execution, content, git, restored_main, runtime_commits

IDENTICAL = "identical binary and replay inputs"
SHORT = 1500
FULL_CAP = 1500
INDEX_COUNT = 341
INDEX_SHA = "5e7df47a9feba64ebbb39440b1564c9e740b3528f7600c26431fbb7c63302ea7"
SHORT_SAMPLE = 3
FULL_SAMPLE = 1
HOME = Path.home() / ".local/state/pm/fn64-corpus-audit/runtime-screen"
INDEX = HOME.parent / "wave2/authorized-index-usa-full.json"
ENFORCEMENT = ".github/ci/runtime-screen.json"
LANDING_POLICY = {ENFORCEMENT, "scripts/runtime_main.py", "scripts/runtime_receipt.py", "scripts/runtime_scope.py"}
GUARD_FILE = ".github/ci/runtime-guards.json"
POLICY_FILE = "tools/stage-d/policy/explore.toml"
CRITERIA_FILE = "tools/stage-d/criteria.toml"
SCORER_FILES = ("tools/stage-d/paired.py", "tools/stage-d/stage_d.py")


# Keep the decision boundary at the files used for replay, including the
# actual Stage D build. Runtime dependencies still require a normal receipt.
PYTHON_RUNNER = {
    *SCORER_FILES, "tools/stage-d/save_manifest.py", "tools/corpus-ledger/nightly.py",
    "scripts/runtime_budget.py", "scripts/runtime_cache.py", "scripts/runtime_scope.py", "scripts/runtime_screen.py",
    "scripts/runtime_receipt.py", "scripts/runtime_main.py", "scripts/runtime_run.py",
}
BUILD_RUNNER = {
    "scripts/probe-at-main.sh", "scripts/with-file-lock.py", "scripts/cargo-slot.sh",
    "scripts/pipeline-slot.sh", "scripts/pipeline-slot-jobs.sh", "scripts/pipeline-build-root.sh",
    "tools/stage-d/Cargo.toml", "tools/stage-d/Cargo.lock", "tools/stage-d/build.rs",
    "tools/stage-d/src/accessory.rs", "tools/stage-d/src/compare_inputs.rs", "tools/stage-d/src/rcp_trace.rs",
    "tools/stage-d/src/driver/recovery.rs", "tools/stage-d/src/driver/recovery_tests.rs",
    "tools/stage-d/src/main.rs", "tools/stage-d/src/driver.rs",
    "tools/stage-d/src/save_manifest.rs", "tools/stage-d/src/saves.rs",
}
PROTECTED = LANDING_POLICY | PYTHON_RUNNER | BUILD_RUNNER | {GUARD_FILE, POLICY_FILE, CRITERIA_FILE}
APPROVAL_TTL = 24 * 60 * 60
NAMESPACE = "fn64-runtime-cos"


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


def inventory(data: bytes, approved_index: str | None = None) -> list[str]:
    if digest(data) != (approved_index or INDEX_SHA):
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


def changed_files(base: str, head: str) -> set[str]:
    paths = git("diff", "--name-only", "-z", "--no-renames", f"{base}...{head}")
    return {p.decode(errors="surrogateescape") for p in paths.split(b"\0") if p}


def approval_path(base: str, head: str) -> Path:
    return HOME / "approvals" / f"{base}-{head}.json"


def request(base: str, head: str, decision: str) -> None:
    if not decision.strip():
        raise ValueError("name the CoS decision")
    doc = {"base": base, "head": head, "index": file_hash(INDEX),
           "issued": int(time.time()), "monotonic_ns": time.monotonic_ns(), "decision": decision}
    path = approval_path(base, head)
    for directory in (HOME, path.parent):
        directory.mkdir(parents=True, mode=0o700, exist_ok=True)
        info = directory.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o700:
            raise ValueError(f"private directory must be owned by this user and mode 700: {directory}")
    with path.open("x") as f:
        print(json.dumps(doc, sort_keys=True), file=f)
    print(path)


def approval(base: str, head: str, index: str) -> tuple[Path, bytes]:
    path = approval_path(base, head)
    signers = Path.home() / ".config/pm/fn64-cos.allowed_signers"
    if not path.is_file():
        raise ValueError("CoS decision required for runner, policy, scorer, criteria, guards or index")
    data = path.read_bytes()
    doc = json.loads(data)
    expired = path.parent / f"{digest(data)}.expired"
    if type(doc.get("issued")) is not int or type(doc.get("monotonic_ns")) is not int:
        raise ValueError("stale or mismatched CoS approval")
    age = time.time() - doc["issued"]
    elapsed = time.monotonic_ns() - doc["monotonic_ns"]
    if age >= APPROVAL_TTL or elapsed >= APPROVAL_TTL * 1_000_000_000:
        expired.touch()
    if (doc["base"] != base or doc["head"] != head or doc["index"] != index
            or age < 0 or elapsed < 0 or expired.exists()
            or not isinstance(doc["decision"], str) or not doc["decision"].strip()):
        raise ValueError("stale or mismatched CoS approval")
    used = path.parent / f"{digest(data)}.used"
    if used.exists():
        raise ValueError("CoS approval already used")
    if not signers.is_file():
        raise ValueError(f"missing CoS trust file: {signers}")
    result = subprocess.run(["ssh-keygen", "-Y", "verify", "-f", str(signers), "-I", "cos",
                             "-n", NAMESPACE, "-s", str(path) + ".sig"], input=data, capture_output=True)
    if result.returncode:
        raise ValueError("invalid CoS signature")
    keys = inventory(INDEX.read_bytes(), index)
    guard_union(keys, base, head)
    return used, data


def landing_edit(base: str, head: str, paths: set[str]) -> bool:
    # Sign changes to the two verifier calls without signing every train edit.
    for path in paths & {"scripts/land.sh", "scripts/land-train.py"}:
        if not git("ls-tree", "--full-tree", head, "--", path):
            return True
        old, new = (git("show", f"{sha}:{path}").split(b"# runtime gate") for sha in (base, head))
        if len(old) != 3 or len(new) != 3 or old[1] != new[1]:
            return True
    return False


def signed_window(base: str, head: str) -> bool:
    return bool(protected_commits(base, head)) or landing_edit(base, head, changed_files(base, head))


def protected_commits(base: str, head: str) -> list[str]:
    paths = [f":(top){path}" for path in sorted(PROTECTED)]
    return git("rev-list", "--full-history", f"{base}..{head}", "--", *paths).decode().splitlines()


def runner_hash(base: str) -> str:
    return digest(git("ls-tree", "-rz", "--full-tree", base, "--", *sorted(PROTECTED)))


def screen_index(base: str, head: str, *, window=False) -> str:
    # A guard experiment can measure the union before review. Landing it
    # still requires a decision, including when only the panel changed.
    index = file_hash(INDEX)
    paths = changed_files(base, head)
    if (index != INDEX_SHA or paths & (PROTECTED - {GUARD_FILE}) or landing_edit(base, head, paths)
            or (window and protected_commits(base, head))):
        approval(base, head, index)
    return index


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
    if git("rev-list", "--merges", f"{base}..{head}"):
        raise ValueError("linear runtime train required")
    fork = git("merge-base", base, head).decode().strip()
    if fork != base and runtime_commits(fork, base):
        raise ValueError("runtime base has moved")
    return True


def binding(base: str, head: str, out: Path) -> dict:
    # The train checks from trusted main, even when the candidate updates the panel.
    def source(path: str) -> str:
        return digest(git("show", f"{base}:{path}"))

    scorer = {Path(p).name: source(p) for p in SCORER_FILES}
    binaries = {arm: file_hash(out / "build/bin/stage-d" / sha / "fn64-stage-d")
                for arm, sha in (("control", base), ("candidate", head))}
    return {"schema": 4, "runner": runner_hash(base), "content": evidence_key(base, head), "shell_exercised": False,
            "full_cap_secs": FULL_CAP, "index_count": INDEX_COUNT,
            "base_guards": digest(git("show", f"{base}:{GUARD_FILE}")),
            "base": base, "head": head, "run": out.name, "binaries": binaries,
            "index": file_hash(INDEX), "guards": digest(git("show", f"{head}:{GUARD_FILE}")), "short_fields": SHORT,
            "policy": source(POLICY_FILE), "criteria": source(CRITERIA_FILE),
            "scorer": digest(json.dumps(scorer, sort_keys=True).encode())}


def identical(identity: dict) -> bool:
    binaries = identity["binaries"]
    return (binaries["control"] == binaries["candidate"] != digest(b"")
            and identity["index"] == INDEX_SHA
            and not changed_files(identity["base"], identity["head"]) & PROTECTED)


def mac(doc: dict) -> str:
    key = (HOME / ".key").read_bytes()
    if len(key) != 32:
        raise ValueError("invalid receipt key")
    return hmac.digest(key, json.dumps(doc, sort_keys=True).encode(), "sha256").hex()


def proof(identity: dict, out: Path, approved_index: str | None = None) -> dict:
    report = json.loads((out / "report.json").read_bytes())
    phases = report["phases"]
    skip = "skip" in report
    if skip and (report["skip"] != IDENTICAL or not identical(identity)):
        raise ValueError("unproven replay identity")
    if report.get("stopped") is not False or set(phases) != (set() if skip else {str(SHORT), "full"}):
        raise ValueError("incomplete screen")
    base, head = identity["base"], identity["head"]
    keys = inventory(INDEX.read_bytes(), approved_index)
    guards = guard_union(keys, base, head)
    if skip:
        inputs = json.loads((out / "inputs.json").read_bytes())
        if (inputs["keys"] != keys or sorted(inputs["guards"]) != guards
                or len(inputs["roms"]) != len(keys) or not inputs["context"]):
            raise ValueError("incomplete identity inputs")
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


def check_issuer(base: str) -> None:
    top = str(Path(__file__).resolve().parents[1])
    if (git("-C", top, "rev-parse", "HEAD").decode().strip() != base
            or git("-C", top, "status", "--porcelain", "--untracked-files=all")):
        raise ValueError("only unmodified main can issue a receipt")
    for module in list(sys.modules.values()):
        if source := getattr(module, "__file__", None):
            for path in (Path(source).absolute(), Path(source).resolve()):
                if path.is_relative_to(top) and str(path.relative_to(top)) not in PYTHON_RUNNER:
                    raise ValueError(f"unprotected module in runner: {path.relative_to(top)}")


def issue(identity: dict, out: Path, approved_index: str | None = None, *,
          before_publish: Callable[[], None] | None = None) -> None:
    # Only the screen holding the exclusive foreground lock issues receipts.
    if not (HOME / ".key").exists():
        with (HOME / ".key").open("xb") as key:
            key.write(secrets.token_bytes(32))
    doc = proof(identity, out, approved_index)
    dest = path_for(identity["base"], identity["head"])
    pointer = alias(identity["base"], identity["head"])
    tmp = out / "receipt.tmp"
    link = out / "alias.tmp"
    tmp.write_text(json.dumps({"proof": doc, "mac": mac(doc)}, sort_keys=True))
    try:
        link.write_text(json.dumps([identity["base"], identity["head"]]))
        check_issuer(identity["base"])
        if before_publish:
            before_publish()
        tmp.replace(dest)
        link.replace(pointer)
    finally:
        tmp.unlink(missing_ok=True)
        link.unlink(missing_ok=True)


def authenticated(base: str, head: str) -> dict:
    signed = json.loads(path_for(base, head).read_bytes())
    doc = signed["proof"]
    if not hmac.compare_digest(mac(doc), signed["mac"]):
        raise ValueError("invalid receipt signature")
    if doc["base"] != base or doc["head"] != head or doc["schema"] != 4:
        raise ValueError("wrong receipt identity")
    return doc


def verify(base: str, head: str, *, consume: bool = False) -> None:
    enforce = json.loads(git("show", f"{base}:{ENFORCEMENT}"))["enforce"]
    if type(enforce) is not bool:
        raise ValueError("invalid runtime enforcement policy on main")
    if enforce and not eligible(base, head):
        return
    paths = changed_files(base, head)
    if not enforce and not (paths & LANDING_POLICY or landing_edit(base, head, paths)):
        return
    index = file_hash(INDEX) if INDEX.exists() else INDEX_SHA
    permit = None
    if paths & PROTECTED or index != INDEX_SHA or landing_edit(base, head, paths):
        permit = approval(base, head, index)
    # A signed tooling edit cannot excuse any other execution change.
    if enforce and (not paths & PROTECTED or any(affects_execution(p) for p in paths - PROTECTED)):
        verify_replay(base, head, index, allow_restore=permit is None)
    if permit and consume:
        used, data = permit
        # The exclusive create is the final arbitration between racing trains.
        with used.open("xb") as log:
            log.write(data)
        print(f"land: consumed CoS approval {used.stem} for {base}..{head}", file=sys.stderr)


def verify_replay(base: str, head: str, index: str, *, allow_restore: bool) -> None:
    pointer = alias(base, head)
    if not pointer.exists():
        # A stale branch pointing behind main is never a revert.
        if allow_restore and git("merge-base", base, head).decode().strip() == base:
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
    expected = proof(binding(base, head, out), out, index)
    if not hmac.compare_digest(mac(expected), mac(doc)):
        raise ValueError("stale screen evidence")


if __name__ == "__main__":
    from runtime_scope import commit

    try:
        base_ref, head_ref, *args = sys.argv[1:]
        base, head = commit(base_ref), commit(head_ref)
        if args in (["--screen"], ["--screen-window"]):
            print(screen_index(base, head, window=args == ["--screen-window"]))
        elif len(args) == 2 and args[0] == "--request":
            request(base, head, args[1])
        elif args in ([], ["--consume"]):
            verify(base, head, consume=bool(args))
        else:
            raise ValueError("unknown verifier option")
    except Exception as exc:
        reason = str(exc) if type(exc) is ValueError else type(exc).__name__
        sys.exit(f"land: no valid runtime screen receipt ({reason}). "
                 "Sync main and run python3 scripts/runtime_screen.py on the final tip.")
