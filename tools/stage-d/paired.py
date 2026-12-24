#!/usr/bin/env python3
"""Paired Stage D replays: one control arm, one candidate arm, one changed axis.

  paired.py ids                                      # criteria_id and scorer_id to pin
  paired.py check   --manifest NAME --allowlist NAME # opens nothing but those two files
  paired.py run     --manifest NAME --allowlist NAME # resumable; analyze runs at the end
  paired.py analyze --manifest NAME --allowlist NAME

NAME is a path relative to the private root. stdout and stderr carry aggregates
and fixed error codes only; per-ROM detail stays in the private run directory.
README.md documents both files and the summary.
"""

from __future__ import annotations

import argparse
import collections
import concurrent.futures
import enum
import fcntl
import hashlib
import json
import math
import os
import re
import stat
import sys
import tomllib
import traceback
from dataclasses import asdict, dataclass
from pathlib import Path, PurePosixPath

import save_manifest
import stage_d

PRIVATE_ROOT = Path.home() / ".local" / "state" / "pm" / "fn64-corpus-audit"
RUNS_DIR = "stage-d-paired"
MANIFEST_SCHEMA = "fn64.stage-d.paired-manifest.v1"
ALLOWLIST_SCHEMA = "fn64.stage-d.paired-allowlist.v1"
BINDING_SCHEMA = "fn64.stage-d.paired-binding.v1"
PANEL_SCHEMA = "fn64.stage-d.paired-panel.v1"
SUMMARY_SCHEMA = "fn64.stage-d.paired-summary.v1"
# The hardware axis changes the setup, not the runtime, so its result is never read as the other one.
HARDWARE_SUMMARY_SCHEMA = "fn64.stage-d.paired-hardware-summary.v1"
POLICY_SCHEMA = "fn64.stage-d.policy.v1"
CRITERIA_PATH = stage_d.HERE / "criteria.toml"
SCORER_PATHS = (Path(__file__).resolve(), stage_d.HERE / "stage_d.py")
CAP_SECS = 900
NICE = 10
MAX_PARALLEL = 6
MAX_LOAD_CEILING = 24.0
ARMS = ("control", "candidate")
HARDWARE = "hardware"
TIERS = ("d0", "d1", "d2")
# These change the runtime or skip the run pool without changing any identity.
SEALED_ENV = re.compile(r"(FN64|RECOMP)_")
ALLOWED_ENV = {"FN64_RUN_SLOT_CLI"}
SHA256 = re.compile(r"[0-9a-f]{64}")
ROM_ID = re.compile(r"rom-[0-9]{4}")
COHORT_ID = re.compile(r"cohort-[0-9]{2}")
RUN_ID = re.compile(r"run-[0-9]{4}")
BLOCKERS = {
    "crash", "late_crash", "probe_crash", "never_polled", "no_delivered_input", "stalled", "stalled_black",
    "input_ignored", "late_response", "late_input_ignored", "polling_stopped", "static_screen", "audio_silent",
}
EXIT_CONFIRMED, EXIT_REJECTED, EXIT_USAGE, EXIT_NOT_CONFIRMED, EXIT_INTERRUPTED = 0, 1, 2, 3, 130


class Code(enum.StrEnum):
    """Everything a rejection may say in public."""

    MANIFEST_INVALID = "manifest_invalid"
    ALLOWLIST_INVALID = "allowlist_invalid"
    COHORTS_OVERLAP = "cohorts_overlap"
    AXIS_UNCHANGED = "axis_unchanged"
    AXES_MIXED = "axes_mixed"
    CRITERIA_CHANGED = "criteria_changed"
    SCORER_CHANGED = "scorer_changed"
    ROM_NOT_ALLOWED = "rom_not_allowed"
    BINARY_NOT_ALLOWED = "binary_not_allowed"
    POLICY_NOT_ALLOWED = "policy_not_allowed"
    SAVE_MANIFEST_NOT_ALLOWED = "save_manifest_not_allowed"
    DUPLICATE_INPUT = "duplicate_input"
    PRIVATE_PATH_UNSAFE = "private_path_unsafe"
    INPUT_UNREADABLE = "input_unreadable"
    CONTENT_MISMATCH = "content_mismatch"
    POLICY_INVALID = "policy_invalid"
    SAVE_MANIFEST_INVALID = "save_manifest_invalid"
    SEED_MISMATCH = "seed_mismatch"
    ENVIRONMENT_NOT_CLEAN = "environment_not_clean"
    RUN_SLOT_REQUIRED = "run_slot_required"
    RUN_BUSY = "run_busy"
    NO_CAPTURES = "no_captures"
    DISPATCH_FAILED = "dispatch_failed"
    PANEL_MISMATCH = "panel_mismatch"
    CAPTURE_STALE = "capture_stale"
    CAPTURE_MALFORMED = "capture_malformed"
    INTERNAL_ERROR = "internal_error"


class Reject(Exception):
    """`detail` may name a ROM or a path, so it goes to the private run directory only."""

    def __init__(self, code: Code, detail: str = ""):
        super().__init__(code.value)
        self.code = code
        self.detail = detail


class State(enum.StrEnum):
    SCORED = "scored"
    TIMEOUT = "timeout"
    ABORTED = "aborted"
    MISSING = "missing"
    UNSTABLE = "unstable"
    REJECTED = "rejected"  # hardware axis only: the declared save device cannot be modeled


@dataclass(frozen=True)
class Arm:
    binary_sha: str
    policy_id: str
    save_manifest_id: str | None = None


@dataclass(frozen=True)
class Plan:
    run_id: str
    axis: str
    seed: int
    criteria_id: str
    scorer_id: str
    arms: dict[str, Arm]
    cohorts: dict[str, list[str]]

    def identity(self, arm: str) -> dict:
        """What the arm ran. Only the hardware axis names a save manifest, null for its neutral
        control, so its captures and those of the other axes never stand in for each other."""
        out = asdict(self.arms[arm])
        if self.axis != HARDWARE:
            del out["save_manifest_id"]
        return out

    def states(self) -> list[State]:
        return [s for s in State if s is not State.REJECTED or self.axis == HARDWARE]

    def pairs(self) -> list[tuple[str, str]]:
        return [(cohort, rom) for cohort, roms in self.cohorts.items() for rom in roms]


@dataclass(frozen=True)
class Allowlist:
    roms: dict[str, tuple[str, str]]
    binaries: dict[str, str]
    policies: dict[str, str]
    save_manifests: dict[str, str]


@dataclass(frozen=True)
class Observation:
    state: State
    verdict: dict
    save_resolution: str | None = None

    def row(self) -> dict:
        out = asdict(self)
        if self.save_resolution is None:
            del out["save_resolution"]
        return out


# ---------------------------------------------------------------- private files


def check_private(st: os.stat_result) -> None:
    if st.st_uid != os.geteuid() or stat.S_IMODE(st.st_mode) & 0o077:
        raise Reject(Code.PRIVATE_PATH_UNSAFE, "wrong owner, or readable by others")


def open_private(root: Path, name: str, *, directory: bool = False, create: bool = False) -> int:
    """Open `name` under `root` one component at a time, following no symlink."""
    parts = name.split("/")
    if any(p in ("", ".", "..") for p in parts) or "\0" in name:
        raise Reject(Code.PRIVATE_PATH_UNSAFE, "not a plain relative path")
    dir_flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    fd = None
    try:
        fd = os.open(root, dir_flags)
        check_private(os.fstat(fd))
        for i, part in enumerate(parts):
            is_dir = directory or i < len(parts) - 1
            if is_dir and create:
                try:
                    os.mkdir(part, 0o700, dir_fd=fd)
                except FileExistsError:
                    pass
            child = os.open(part, dir_flags if is_dir else os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
            os.close(fd)
            fd = child
            st = os.fstat(fd)
            check_private(st)
            if not is_dir and not stat.S_ISREG(st.st_mode):
                raise Reject(Code.PRIVATE_PATH_UNSAFE, "not a regular file")
        opened, fd = fd, None
        return opened
    except OSError as e:
        raise Reject(Code.PRIVATE_PATH_UNSAFE, str(e)) from None
    finally:
        if fd is not None:
            os.close(fd)


def read_private_json(root: Path, name: str, invalid: Code):
    def unique(pairs):
        if len({k for k, _ in pairs}) != len(pairs):
            raise ValueError("duplicate key")
        return dict(pairs)

    with os.fdopen(open_private(root, name), "rb") as f:
        try:
            return json.loads(f.read(), object_pairs_hook=unique)
        except ValueError as e:
            raise Reject(invalid, str(e)) from None


def check_private_tree(top: Path) -> None:
    """stage_d.capture opens by path, so nothing already here may redirect it."""
    def fail(e: OSError):
        raise Reject(Code.PRIVATE_PATH_UNSAFE, str(e))

    for base, dirs, files in os.walk(top, onerror=fail):
        for name in dirs + files:
            st = os.lstat(os.path.join(base, name))
            if not (stat.S_ISDIR(st.st_mode) or stat.S_ISREG(st.st_mode)):
                raise Reject(Code.PRIVATE_PATH_UNSAFE, f"{base}/{name}: not a plain file or directory")
            check_private(st)


def read_input(path: str) -> bytes:
    """An allowlisted file. The allowlist holds canonical paths, so a symlink
    anywhere in one means the path no longer says what was vetted."""
    try:
        if os.path.realpath(path, strict=True) != path:
            raise Reject(Code.INPUT_UNREADABLE, f"{path}: not a canonical path")
        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as f:
            if not stat.S_ISREG(os.fstat(f.fileno()).st_mode):
                raise Reject(Code.INPUT_UNREADABLE, f"{path}: not a regular file")
            return f.read()
    except OSError as e:
        raise Reject(Code.INPUT_UNREADABLE, str(e)) from None


# ---------------------------------------------------------------- identities


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def scorer_id() -> str:
    return sha256(json.dumps({p.name: sha256(p.read_bytes()) for p in SCORER_PATHS}, sort_keys=True).encode())


def frozen_criteria(plan: Plan) -> dict:
    data = CRITERIA_PATH.read_bytes()
    if sha256(data) != plan.criteria_id:
        raise Reject(Code.CRITERIA_CHANGED)
    if scorer_id() != plan.scorer_id:
        raise Reject(Code.SCORER_CHANGED)
    return tomllib.loads(data.decode())


def normalized_rom(data: bytes) -> bytes:
    try:
        return save_manifest.normalize_rom(data)
    except save_manifest.SourceError as e:
        raise Reject(Code.CONTENT_MISMATCH, str(e)) from None


def normalized_rom_sha256(data: bytes) -> str:
    """The digest run.json carries."""
    return sha256(normalized_rom(data))


def check_policy(data: bytes, plan: Plan) -> None:
    try:
        policy = tomllib.loads(data.decode())
    except ValueError as e:
        raise Reject(Code.POLICY_INVALID, str(e)) from None
    if policy.get("schema") != POLICY_SCHEMA or type(policy.get("seed")) is not int:
        raise Reject(Code.POLICY_INVALID)
    if policy["seed"] != plan.seed:
        raise Reject(Code.SEED_MISMATCH)


def parse_save_manifest(data: bytes) -> save_manifest.Manifest:
    try:
        return save_manifest.Manifest(data)
    except save_manifest.SourceError as e:
        raise Reject(Code.SAVE_MANIFEST_INVALID, str(e)) from None


# ---------------------------------------------------------------- manifest and allowlist


def require(ok: bool, code: Code, detail: str = "") -> None:
    if not ok:
        raise Reject(code, detail)


def matches(pattern: re.Pattern, value) -> bool:
    return isinstance(value, str) and pattern.fullmatch(value) is not None


def has_keys(value, keys: set[str]) -> bool:
    return isinstance(value, dict) and set(value) == keys


def parse_manifest(doc) -> Plan:
    bad = Code.MANIFEST_INVALID
    require(has_keys(doc, {"schema", "run_id", "axis", "seed", "criteria_id", "scorer_id", "arms", "cohorts"}), bad)
    require(doc["schema"] == MANIFEST_SCHEMA and matches(RUN_ID, doc["run_id"]), bad)
    require(doc["axis"] in ("binary", "policy", HARDWARE) and type(doc["seed"]) is int and doc["seed"] >= 0, bad)
    require(matches(SHA256, doc["criteria_id"]) and matches(SHA256, doc["scorer_id"]), bad)
    require(has_keys(doc["arms"], set(ARMS)), bad)
    hardware = doc["axis"] == HARDWARE
    for arm in doc["arms"].values():
        require(has_keys(arm, {"binary_sha", "policy_id"} | ({"save_manifest_id"} if hardware else set())), bad)
        require(all(matches(SHA256, v) for k, v in arm.items() if k != "save_manifest_id" or v is not None), bad)
    # The hardware axis measures a manifest against the neutral profile, not against another manifest.
    require(not hardware or doc["arms"]["control"]["save_manifest_id"] is None, bad)
    cohorts = doc["cohorts"]
    require(isinstance(cohorts, dict) and bool(cohorts), bad)
    for cohort, roms in cohorts.items():
        require(matches(COHORT_ID, cohort) and isinstance(roms, list) and bool(roms), bad)
        require(all(matches(ROM_ID, r) for r in roms), bad)
    everyone = [r for roms in cohorts.values() for r in roms]
    require(len(set(everyone)) == len(everyone), Code.COHORTS_OVERLAP)

    arms = {name: Arm(**doc["arms"][name]) for name in ARMS}
    control, candidate = arms["control"], arms["candidate"]
    changed = {axis for axis, same in (("binary", control.binary_sha == candidate.binary_sha),
                                       ("policy", control.policy_id == candidate.policy_id),
                                       (HARDWARE, control.save_manifest_id == candidate.save_manifest_id))
               if not same}
    require(doc["axis"] in changed, Code.AXIS_UNCHANGED)
    require(changed == {doc["axis"]}, Code.AXES_MIXED)
    return Plan(doc["run_id"], doc["axis"], doc["seed"], doc["criteria_id"], doc["scorer_id"], arms,
                {c: sorted(cohorts[c]) for c in sorted(cohorts)})


def parse_allowlist(doc) -> Allowlist:
    bad = Code.ALLOWLIST_INVALID

    def vetted_path(p) -> bool:
        return isinstance(p, str) and p.startswith("/") and "\0" not in p and ".." not in PurePosixPath(p).parts

    keys = {"schema", "roms", "binaries", "policies"}
    require(has_keys(doc, keys) or has_keys(doc, keys | {"save_manifests"}), bad)
    save_manifests = doc.get("save_manifests", {})
    require(doc["schema"] == ALLOWLIST_SCHEMA and isinstance(save_manifests, dict), bad)
    require(all(isinstance(doc[k], dict) for k in ("roms", "binaries", "policies")), bad)
    for rom, entry in doc["roms"].items():
        require(matches(ROM_ID, rom) and has_keys(entry, {"path", "sha256"}), bad)
        require(vetted_path(entry["path"]) and matches(SHA256, entry["sha256"]), bad)
    for table in (doc["binaries"], doc["policies"], save_manifests):
        require(all(matches(SHA256, k) and vetted_path(p) for k, p in table.items()), bad)
    return Allowlist({r: (e["path"], e["sha256"]) for r, e in doc["roms"].items()}, doc["binaries"], doc["policies"],
                     save_manifests)


def check_membership(plan: Plan, allow: Allowlist) -> None:
    """Every input the plan names is vetted. Runs before any of them is touched."""
    roms = [rom for _, rom in plan.pairs()]
    require(all(r in allow.roms for r in roms), Code.ROM_NOT_ALLOWED)
    for arm in plan.arms.values():
        require(arm.binary_sha in allow.binaries, Code.BINARY_NOT_ALLOWED)
        require(arm.policy_id in allow.policies, Code.POLICY_NOT_ALLOWED)
        require(arm.save_manifest_id is None or arm.save_manifest_id in allow.save_manifests,
                Code.SAVE_MANIFEST_NOT_ALLOWED)
    # One image under two IDs would count twice and could sit in two cohorts.
    require(len({allow.roms[r][1] for r in roms}) == len(roms), Code.DUPLICATE_INPUT)


# ---------------------------------------------------------------- captures


def is_count(value) -> bool:
    return type(value) is int and value >= 0


def is_abort(run: dict) -> bool:
    """stage_d.capture wrote this record because the probe wrote none. A killed
    wrapper looks the same as a SIGBUS, so it is no evidence about either arm."""
    return "trace" not in run and bool(run.get("crash")) and run["crash"]["location"].startswith("exit:")


def well_formed(run, *, target: int, may_stop_early: bool) -> bool:
    if not isinstance(run, dict) or run.get("schema") != stage_d.RUN_SCHEMA:
        return False
    crash = run.get("crash")
    if crash is not None and not (
        isinstance(crash, dict) and isinstance(crash.get("location"), str) and isinstance(crash.get("message"), str)
    ):
        return False
    if stage_d.SAVE_REJECTED in run:
        return "trace" not in run and crash is None and isinstance(run[stage_d.SAVE_REJECTED], str)
    if "trace" not in run:
        return crash is not None or (run.get("timed_out") is True and run.get("wall_timeout") is True)
    t, stopped = run["trace"], run.get("stopped_at_divergence")
    if not isinstance(t, dict) or type(run.get("timed_out")) is not bool:
        return False
    if not all(isinstance(t.get(k), list) for k in ("frame", "flags", "polls", "holds", "ai_buffers", "audio_nonzero")):
        return False
    fields = len(t["frame"])
    if not (len(t["flags"]) == len(t["polls"]) == fields == run.get("vi_fields") and fields <= target):
        return False
    if not len(t["ai_buffers"]) == len(t["audio_nonzero"]) == fields // stage_d.FPS:
        return False
    if not all(isinstance(f, str) for f in t["frame"]):
        return False
    if not all(is_count(v) for k in ("flags", "polls", "ai_buffers", "audio_nonzero") for v in t[k]):
        return False
    for h in t["holds"]:
        if not (isinstance(h, dict) and all(is_count(h.get(k)) for k in ("from", "to", "buttons", "reads"))
                and isinstance(h.get("stick"), list) and [type(v) for v in h["stick"]] == [int, int]):
            return False
    if stopped is not None and not (may_stop_early and is_count(stopped) and stopped < fields):
        return False
    return crash is not None or run["timed_out"] or stopped is not None or fields == target


def unexplained_divergence(driven: dict, muted: dict) -> bool:
    """Do the two replays differ before the first press only one of them got?

    `stage_d.verdict` cannot answer this: it skips the comparison when the
    driven run ended early, and `responds` when the muted run did or when no
    press followed the mute."""
    presses = stage_d.delivered_presses(driven, muted["mute_from"])
    end = presses[0].field if presses else None
    return stage_d.first_divergence(driven["trace"]["frame"], muted["trace"]["frame"], 0, end) is not None


class Captures:
    """The records of one plan. The run directory carries a panel binding, and
    each capture directory a binding of what was launched into it. Both are
    written before dispatch."""

    def __init__(self, plan: Plan, allow: Allowlist, crit: dict, run_dir: Path):
        self.plan, self.allow, self.crit, self.run_dir = plan, allow, crit, run_dir
        self.save_manifests: dict[str, save_manifest.Manifest] = {}
        self.expected_saves: dict[tuple[str, str], save_manifest.Expected] = {}

    def panel(self) -> dict:
        return {"schema": PANEL_SCHEMA, "cohorts": {c: {rom: self.allow.roms[rom][1] for rom in roms}
                                                    for c, roms in self.plan.cohorts.items()}}

    def check_panel(self, *, must_exist: bool) -> None:
        """Dropping or regrouping ROMs after seeing their results would choose
        the answer, so a run ID keeps the panel it first dispatched."""
        try:
            bound = stage_d.load_json(self.run_dir / "panel.json")
        except ValueError as e:
            raise Reject(Code.PANEL_MISMATCH, str(e)) from None
        if bound is None:
            require(not (self.run_dir / "captures").exists(), Code.PANEL_MISMATCH, "captures without a panel")
            require(not must_exist, Code.NO_CAPTURES)
            return
        require(bound == self.panel(), Code.PANEL_MISMATCH, "bound to another panel; use a new run_id")

    def bind_panel(self) -> None:
        stage_d.write_json(self.run_dir / "panel.json", self.panel())

    def pin(self, sha: str) -> Path:
        return self.run_dir / "pins" / sha

    def pin_inputs(self) -> None:
        """Copy both arms' binaries, policies and save manifests here, so rebuilding or editing
        a source during a long run cannot change what later captures use."""
        for arm in self.plan.arms.values():
            for sha, source, mode in ((arm.binary_sha, self.allow.binaries, 0o700),
                                      (arm.policy_id, self.allow.policies, 0o600),
                                      (arm.save_manifest_id, self.allow.save_manifests, 0o600)):
                if sha is None or self.pin(sha).exists():
                    continue
                data = read_input(source[sha])
                require(sha256(data) == sha, Code.CONTENT_MISMATCH, source[sha])
                tmp = self.run_dir / "pins" / "incoming"
                tmp.write_bytes(data)
                tmp.chmod(mode)
                tmp.replace(self.pin(sha))

    def check_pins(self) -> None:
        for arm in self.plan.arms.values():
            for sha in filter(None, (arm.binary_sha, arm.policy_id, arm.save_manifest_id)):
                require(self.pin(sha).is_file(), Code.NO_CAPTURES)
                require(sha256(self.pin(sha).read_bytes()) == sha, Code.CONTENT_MISMATCH, str(self.pin(sha)))
            check_policy(self.pin(arm.policy_id).read_bytes(), self.plan)
            if arm.save_manifest_id is not None:
                self.save_manifests[arm.save_manifest_id] = parse_save_manifest(
                    self.pin(arm.save_manifest_id).read_bytes())

    def check_roms(self) -> None:
        for _, rom in self.plan.pairs():
            path, sha = self.allow.roms[rom]
            data = normalized_rom(read_input(path))
            require(sha256(data) == sha, Code.CONTENT_MISMATCH, rom)
            for manifest_id, manifest in self.save_manifests.items():
                try:
                    self.expected_saves[manifest_id, rom] = manifest.expect(data)
                except save_manifest.SourceError as e:
                    raise Reject(Code.CONTENT_MISMATCH, f"{rom}: {e}") from None

    def root(self, arm: str, rom: str) -> Path:
        return self.run_dir / "captures" / arm / rom

    def binding(self, arm: str, rom: str, role: str, seconds: int, mute_from_s: int | None) -> dict:
        return self.plan.identity(arm) | {
            "schema": BINDING_SCHEMA, "arm": arm, "role": role, "rom_sha256": self.allow.roms[rom][1],
            "seconds": seconds, "mute_from_s": mute_from_s, "cap_secs": CAP_SECS,
        }

    def load(self, arm: str, rom: str, role: str, seconds: int, mute_from_s: int | None) -> dict | None:
        where = self.root(arm, rom) / role
        try:
            run = stage_d.load_run(where / "run.json")
            binding = stage_d.load_json(where / "binding.json")
        except ValueError as e:
            raise Reject(Code.CAPTURE_MALFORMED, f"{where}: {e}") from None
        expected = self.binding(arm, rom, role, seconds, mute_from_s)
        if binding != expected and not (binding is None and run is None):
            raise Reject(Code.CAPTURE_STALE, f"{where}: bound to other inputs")
        if run is None:
            return None
        target = seconds * stage_d.FPS
        if not well_formed(run, target=target, may_stop_early=role == "control"):
            raise Reject(Code.CAPTURE_MALFORMED, str(where))
        if "trace" in run:
            mute = None if mute_from_s is None else mute_from_s * stage_d.FPS
            # A crash during boot is recorded before the probe knows the ROM digest.
            roms = {expected["rom_sha256"]} | ({None} if run["crash"] else set())
            if (run.get("policy_sha256") != expected["policy_id"] or run.get("rom_sha256") not in roms
                    or run.get("target_fields") != target or run.get("mute_from") != mute
                    or run.get("cap_secs") != CAP_SECS):
                raise Reject(Code.CAPTURE_STALE, f"{where}: record names other inputs")
        manifest_id = self.plan.arms[arm].save_manifest_id
        if not stage_d.save_binding_matches(run, manifest_id and self.expected_saves[manifest_id, rom]):
            raise Reject(Code.CAPTURE_STALE, f"{where}: record has another save binding")
        return run

    def replay(self, args, gate: stage_d.Gate, arm: str, rom: str) -> None:
        """Capture what this arm of this ROM still lacks."""
        pins = self.plan.arms[arm]
        args = argparse.Namespace(**vars(args), binary=self.pin(pins.binary_sha), policy=self.pin(pins.policy_id),
                                  save_manifest=pins.save_manifest_id and self.pin(pins.save_manifest_id))
        root = self.root(arm, rom)

        def run_role(role, seconds, mute_from_s):
            have = self.load(arm, rom, role, seconds, mute_from_s)
            if have is not None and not is_abort(have):
                return have
            (root / role).mkdir(parents=True, exist_ok=True)
            (root / role / "run.json").unlink(missing_ok=True)
            stage_d.write_json(root / role / "binding.json", self.binding(arm, rom, role, seconds, mute_from_s))
            try:
                stage_d.capture_role(args, gate, Path(self.allow.roms[rom][0]), root, role, seconds, mute_from_s)
            except ValueError as e:
                raise Reject(Code.CAPTURE_MALFORMED, f"{root / role}: {e}") from None
            except OSError as e:
                raise Reject(Code.DISPATCH_FAILED, str(e)) from None
            return self.load(arm, rom, role, seconds, mute_from_s)

        stage_d.replay(self.crit, run_role)

    def observe(self, arm: str, rom: str) -> Observation:
        records = stage_d.replay(self.crit, lambda *role: self.load(arm, rom, *role))
        require(stage_d.same_save_binding(records), Code.CAPTURE_STALE, f"{self.root(arm, rom)}: roles disagree")
        verdict = stage_d.verdict(*records, self.crit)
        present = [r for r in records if r is not None]
        driven, *muted = records
        if any(stage_d.SAVE_REJECTED in r for r in present):
            state = State.REJECTED
        elif any(r.get("timed_out") for r in present):
            state = State.TIMEOUT
        elif any(is_abort(r) for r in present):
            state = State.ABORTED
        elif verdict.get("blocker") in ("no_record", "control_missing", "probe_missing"):
            state = State.MISSING
        elif any(unexplained_divergence(driven, r) for r in muted if r and "trace" in r):
            state = State.UNSTABLE
        else:
            state = State.SCORED
        return Observation(state, verdict, stage_d.save_resolution(driven))


# ---------------------------------------------------------------- summary


def blocker_class(verdict: dict) -> str:
    """The blocker without its crash site, which can hold a host path."""
    name = verdict["blocker"].split(":", 1)[0]
    if name not in BLOCKERS:
        raise Reject(Code.INTERNAL_ERROR, f"unclassified blocker {name}")
    return name


def compare(plan: Plan, rows: list[dict[str, Observation]]) -> dict:
    """Aggregates over one group of pairs. Tiers count matched pairs only, so
    an arm cannot look better or worse because the other one timed out."""
    matched = [row for row in rows if all(row[arm].state is State.SCORED for arm in ARMS)]
    out: dict = {}
    for arm in plan.arms:
        states = collections.Counter(row[arm].state for row in rows)
        verdicts = [row[arm].verdict for row in matched]
        out[arm] = {
            "identity": plan.identity(arm) | {"criteria_id": plan.criteria_id, "scorer_id": plan.scorer_id},
            "seed": plan.seed,
            "coverage": {"planned": len(rows), "matched": len(matched)} | {s.value: states[s] for s in plan.states()},
            "tiers": {t: sum(v[t] for v in verdicts) for t in TIERS},
            "blockers": dict(collections.Counter(blocker_class(v) for v in verdicts if not v["d2"])),
        }
        if plan.arms[arm].save_manifest_id is not None:
            resolved = collections.Counter(row[arm].save_resolution for row in rows)
            out[arm]["save_resolution"] = {r: resolved[r] for r in ("declared", "unresolved", "rejected")}
    moves = [{t: row["candidate"].verdict[t] - row["control"].verdict[t] for t in TIERS} for row in matched]
    lost = sum(any(d < 0 for d in m.values()) for m in moves)
    return out | {
        "delta": {t: {"net": sum(m[t] for m in moves), "gained": sum(m[t] > 0 for m in moves),
                      "lost": sum(m[t] < 0 for m in moves)} for t in TIERS},
        "pairs_with_loss": lost,
        "pairs_with_gain": sum(any(d > 0 for d in m.values()) for m in moves),
        "pairs_unresolved": len(rows) - len(matched),
        "zero_loss_confirmed": lost == 0 and len(matched) == len(rows),
    }


def summarize(plan: Plan, observed: dict[tuple[str, str], dict[str, Observation]]) -> dict:
    return {
        "schema": HARDWARE_SUMMARY_SCHEMA if plan.axis == HARDWARE else SUMMARY_SCHEMA,
        "run_id": plan.run_id,
        "axis": plan.axis,
        "cap_secs": CAP_SECS,
        "overall": compare(plan, list(observed.values())),
        "cohorts": {c: compare(plan, [row for (cohort, _), row in observed.items() if cohort == c])
                    for c in plan.cohorts},
    }


# ---------------------------------------------------------------- commands


def cmd_run(args, captures: Captures) -> None:
    if any(SEALED_ENV.match(k) and k not in ALLOWED_ENV for k in os.environ):
        raise Reject(Code.ENVIRONMENT_NOT_CLEAN)
    try:
        slot = stage_d.run_slot_prefix()
    except SystemExit:
        slot = []
    require(bool(slot), Code.RUN_SLOT_REQUIRED)
    (captures.run_dir / "pins").mkdir(exist_ok=True)
    captures.pin_inputs()
    captures.check_pins()
    captures.check_roms()
    captures.bind_panel()

    capture_args = argparse.Namespace(cap_secs=CAP_SECS, nice=NICE, ffmpeg=None, diag_census=False, quiet=True,
                                      run_slot=slot)
    gate = stage_d.Gate(args.max_parallel, args.load_ceiling)
    pool = concurrent.futures.ThreadPoolExecutor(args.max_parallel)
    try:
        jobs = [pool.submit(captures.replay, capture_args, gate, arm, rom)
                for _, rom in captures.plan.pairs() for arm in ARMS]
        for done, job in enumerate(concurrent.futures.as_completed(jobs), 1):
            job.result()
            print(f"paired: {done}/{len(jobs)} arm replays finished", file=sys.stderr, flush=True)
    finally:
        pool.shutdown(wait=True, cancel_futures=True)


def cmd_analyze(captures: Captures) -> int:
    captures.check_pins()
    plan = captures.plan
    if plan.axis == HARDWARE and not captures.expected_saves:
        captures.check_roms()  # the expected bindings come from the ROM headers
    observed = {(c, rom): {arm: captures.observe(arm, rom) for arm in ARMS} for c, rom in plan.pairs()}
    summary = summarize(plan, observed)
    stage_d.write_json(captures.run_dir / "rows.json", [
        {"cohort": c, "rom": rom} | {arm: o.row() for arm, o in row.items()} for (c, rom), row in observed.items()
    ])
    stage_d.write_json(captures.run_dir / "summary.json", summary)
    print(json.dumps(summary, indent=1, sort_keys=True))
    return EXIT_CONFIRMED if summary["overall"]["zero_loss_confirmed"] else EXIT_NOT_CONFIRMED


def in_run_dir(args, plan: Plan, allow: Allowlist, crit: dict, root: Path) -> int:
    name = f"{RUNS_DIR}/{plan.run_id}"
    run_dir = root / name
    require(args.cmd == "run" or os.path.lexists(run_dir), Code.NO_CAPTURES)
    os.close(open_private(root, name, directory=True, create=args.cmd == "run"))
    check_private_tree(run_dir)
    with open(run_dir / "lock", "wb") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise Reject(Code.RUN_BUSY) from None
        # A rejected run must not leave an earlier result looking current.
        for old in ("summary.json", "rows.json", "rejected.json"):
            (run_dir / old).unlink(missing_ok=True)
        captures = Captures(plan, allow, crit, run_dir)
        try:
            captures.check_panel(must_exist=args.cmd == "analyze")
            if args.cmd == "run":
                cmd_run(args, captures)
            return cmd_analyze(captures)
        except Exception as e:
            code, detail = (e.code, e.detail) if isinstance(e, Reject) else (Code.INTERNAL_ERROR, traceback.format_exc())
            stage_d.write_json(run_dir / "rejected.json", {"code": code, "detail": detail})
            raise Reject(code) from None


def execute(args, root: Path) -> int:
    if args.cmd == "ids":
        print(json.dumps({"criteria_id": sha256(CRITERIA_PATH.read_bytes()), "scorer_id": scorer_id()}, indent=1))
        return 0
    plan = parse_manifest(read_private_json(root, args.manifest, Code.MANIFEST_INVALID))
    crit = frozen_criteria(plan)
    allow = parse_allowlist(read_private_json(root, args.allowlist, Code.ALLOWLIST_INVALID))
    check_membership(plan, allow)
    if args.cmd == "check":
        print(json.dumps({"axis": plan.axis, "cohorts": {c: len(r) for c, r in plan.cohorts.items()}}, indent=1))
        return 0
    return in_run_dir(args, plan, allow, crit, root)


class Parser(argparse.ArgumentParser):
    def error(self, message):
        # argparse quotes the offending argument, which may be a private path.
        self.exit(EXIT_USAGE, "paired: usage error; see --help\n")


def load_ceiling(text: str) -> float:
    value = float(text)
    if not (math.isfinite(value) and 0 < value <= MAX_LOAD_CEILING):
        raise ValueError
    return value


def main(argv: list[str] | None = None, root: Path = PRIVATE_ROOT) -> int:
    ap = Parser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter, allow_abbrev=False)
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("ids")
    for name in ("check", "run", "analyze"):
        p = sub.add_parser(name, allow_abbrev=False)
        p.add_argument("--manifest", required=True)
        p.add_argument("--allowlist", required=True)
        if name == "run":
            p.add_argument("--max-parallel", type=int, default=MAX_PARALLEL, choices=range(1, MAX_PARALLEL + 1))
            p.add_argument("--load-ceiling", type=load_ceiling, default=20.0, help=f"at most {MAX_LOAD_CEILING:g}")
    args = ap.parse_args(argv)
    # The probe inherits this, so everything it writes is private from the start.
    umask = os.umask(0o077)
    try:
        return execute(args, root)
    except KeyboardInterrupt:
        print("paired: interrupted; run again to resume", file=sys.stderr)
        return EXIT_INTERRUPTED
    except Exception as e:
        code = e.code if isinstance(e, Reject) else Code.INTERNAL_ERROR
        print(f"paired: rejected: {code}", file=sys.stderr)
        return EXIT_REJECTED
    finally:
        os.umask(umask)


if __name__ == "__main__":
    sys.exit(main())
