"""Compare two committed builds with the nightly inventory and paired Stage D."""
from __future__ import annotations

import argparse
from contextlib import contextmanager
import fcntl
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import traceback

import runtime_budget as budget
import runtime_cache as cache
import runtime_receipt as receipt
from runtime_scope import commit, git

ROOT = Path(__file__).resolve().parents[1]
sys.path += [str(ROOT / "tools" / name) for name in ("corpus-ledger", "stage-d")]
import nightly
import paired
import stage_d

HOME = receipt.HOME
POLICY = ROOT / receipt.POLICY_FILE
GUARDS = ROOT / receipt.GUARD_FILE
SHORT = receipt.SHORT
LOAD_CEILING = 20.0
TOO_LATE = "screen deferred: start after 14:00Z with enough time to finish before the 06:00Z nightly"


CANCEL = threading.Event()
# Only one foreground screen runs per process, including diagnosis and retries.
active_attempt: tuple[Path, str] | None = None


def check_stop() -> None:
    if CANCEL.is_set():
        raise InterruptedError("screen stopped")


def refuse(reason: str):
    raise ValueError(reason)


def guards(keys: list[str], head: str, path: Path) -> list[str]:
    return receipt.select_guards(keys, head, json.loads(path.read_bytes()))


def check_abandoned(scratch: Path) -> None:
    if scratch.is_symlink() or not scratch.is_dir():
        refuse("unsafe screen-build path")
    paired.check_private(scratch.lstat())
    try:
        scan = subprocess.run(["lsof", "-nP", "-t", "+D", str(scratch)],
                              capture_output=True, timeout=60)
    except (OSError, subprocess.TimeoutExpired):
        refuse("cannot check screen-build for open files")
    if scan.returncode != 1 or scan.stdout or scan.stderr:
        refuse("screen-build has open files or the ownership scan was inconclusive")


def build(sha: str, out: Path) -> Path:
    dest = out / "build/bin/stage-d" / sha / "fn64-stage-d"
    if dest.exists():  # Same-commit benchmark.
        return dest
    # Under the screen lock, give each build the same physical source and target
    # paths. Never reuse Cargo fingerprints across backdated git archives.
    scratch = receipt.HOME / "screen-build"
    with (receipt.HOME / "build-owner.lock").open("a") as owner:
        # A killed screen can leave its probe running before Cargo opens
        # the export. The probe inherits this lock across that gap.
        try:
            fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            refuse("active build still owns screen-build")
        if scratch.exists() or scratch.is_symlink():
            check_abandoned(scratch)
            archive = Path(tempfile.mkdtemp(dir=receipt.HOME, prefix="abandoned-"))
            scratch.rename(archive / scratch.name)
            print(f"quarantined interrupted build in {archive}", file=sys.stderr)
        scratch.mkdir(mode=0o700)
        cmd = ["bash", "scripts/probe-at-main.sh", "--no-fetch", "--ref", sha, "--tool", "stage-d"]
        check_stop()
        with tempfile.TemporaryFile(mode="w+") as output, subprocess.Popen(
                cmd, cwd=ROOT, env={**os.environ, "FN64_TOOL_CACHE": str(scratch), "FN64_SCREEN_BUILD": "1"},
                stdout=output, pass_fds=(owner.fileno(),), start_new_session=True) as proc:
            if stage_d.wait_process(proc, CANCEL):
                raise subprocess.CalledProcessError(proc.returncode, cmd)
            output.seek(0)
            binary = output.read()
        dest.parent.mkdir(parents=True, exist_ok=True)
        Path(binary.strip()).resolve(strict=True).replace(dest)
        shutil.rmtree(scratch)
        return dest


def inputs(index: dict, keys: list[str]) -> dict:
    result = {}
    for number, key in enumerate(keys):
        path = str(Path(index[key]["path"]).resolve(strict=True))
        data = paired.read_input(path)
        if paired.sha256(data) != key:
            refuse("index content mismatch")
        # The census keys raw files. Stage D binds normalized byte order.
        result[f"rom-{number:04}"] = (path, paired.normalized_rom_sha256(data))
    return result


class Stopped(Exception):
    """A completed pair has already disqualified this screen."""


def short_prefix(run: dict) -> dict | None:
    """Recover the driven window only when the probe observed its exact boundary."""
    trace = run.get("trace", {})
    marker = trace.get("at_1500")
    if (SHORT != 1500 or paired.CAP_SECS != 900 or not isinstance(marker, dict)
            or not paired.is_count(marker.get("gfx_tasks")) or run.get("timed_out")
            or run.get("vi_fields", 0) <= SHORT or run.get("mute_from") is not None):
        return None
    fields = dict(trace)
    for name in ("frame", "flags", "polls"):
        fields[name] = trace[name][:SHORT]
    for name in ("ai_buffers", "audio_nonzero", "si_dma"):
        if name in trace:
            fields[name] = trace[name][:SHORT // stage_d.FPS]
    holds = [dict(h) for h in trace["holds"] if h["from"] < SHORT]
    if holds:
        if not paired.is_count(marker.get("hold_reads")):
            return None
        holds[-1]["reads"] = marker["hold_reads"]
    rates = [r for r in trace.get("ai_rate_changes", []) if r[0] < SHORT]
    fields.update(holds=holds, gfx_tasks=marker["gfx_tasks"])
    if "ai_rate_changes" in fields:
        fields["ai_rate_changes"] = rates
    row = {k: v for k, v in run.items() if k not in ("wall_secs", "emulation_secs")}
    if "ai_rate_hz" in row:
        row["ai_rate_hz"] = (rates[-1][1] or None) if rates else None
    row.update(target_fields=SHORT, vi_fields=SHORT, trace=fields, cap_secs=paired.CAP_SECS, crash=None)
    return row if paired.well_formed(row, target=SHORT, may_stop_early=False) else None


def wait_budget(slot: budget.ReplaySlot) -> int:
    check_stop()
    # The slot CLI can wait twice. Preserve the full capture wall allowance.
    seconds = int(slot.remaining()) - stage_d.capture_wall_secs(paired.CAP_SECS)
    if seconds <= 2:
        raise budget.DeadlineReached()
    return min(stage_d.RUN_SLOT_WAIT_SECS, (seconds - 1) // 2)


class ScreenCaptures(paired.Captures):
    def __init__(self, plan, allow, crit, dest, *, keys, fields, prior, benchmark, prefixes, slot):
        super().__init__(plan, allow, crit, dest)
        self.slot = slot
        self.fields = fields
        self.prefixes = prefixes
        self.derived = 0
        self.keys = dict(zip(allow.roms, keys, strict=True))
        self.prior = prior
        self.benchmark = benchmark
        binary = plan.arms["control"].binary_sha
        self.hits = {rom for rom, key in self.keys.items()
                     if cache.matches(prior, binary, plan.run_id, key, allow.roms[rom][1])}
        self.sample = cache.sample(sorted(self.hits), fields)
        self.lock = threading.Lock()
        self.stop = threading.Event()
        self.pending: dict[str, dict[str, dict]] = {}
        self.rows = {}
        self.candidate = {}
        self.wall = {arm: {} for arm in paired.ARMS}

    def load(self, *args):
        # paired.replay calls load before starting each additional muted role.
        if self.stop.is_set():
            raise Stopped()
        row = super().load(*args)
        if self.slot and row is None:
            wait_budget(self.slot)
        return row

    def replay(self, args, gate, arm, rom):
        check_stop()
        if self.stop.is_set():
            raise Stopped()
        if self.slot:
            self.slot.require()
            args = argparse.Namespace(**vars(args), wait_budget=lambda: wait_budget(self.slot), cancel=CANCEL)
        key = self.keys[rom]
        reused = arm == "control" and rom in self.hits
        prior = None
        if reused:
            try:
                prior = cache.read(self.prior, self.plan.run_id, key)
            except (OSError, ValueError):
                self.reject_cache(key, "cached capture corrupt")
        fresh = not reused or rom in self.sample
        if fresh:
            if self.fields:
                self.short(args, gate, arm, rom)
            else:
                super().replay(args, gate, arm, rom)
            result = records(self, arm, rom, self.fields)
            if reused and cache.guest_result(result) != cache.guest_result(prior):
                self.reject_cache(key, "base resample disagrees")
        else:
            result = prior
        with self.lock:
            if self.stop.is_set():
                raise Stopped()
            if fresh:
                if not self.fields and self.prefixes is not None:
                    self.prefixes[arm, key] = result["driven"]
                for role, run in result.items():
                    if role != "tiers":
                        times = self.wall[arm]
                        times[role] = times.get(role, 0) + run.get("wall_secs", 0)
            pair = self.pending.setdefault(rom, {})
            pair[arm] = result
            if len(pair) == 2:
                self.finish(rom, key, self.pending.pop(rom))

    def reject_cache(self, key, reason):
        with self.lock:
            self.stop.set()
            cache.pointer(self.prior["head"]).unlink(missing_ok=True)
            stage_d.write_json(self.run_dir / "rejected.json", {"key": key, "reason": reason})
        refuse(reason)

    def finish(self, rom, key, pair):
        row = compare(pair["control"], pair["candidate"])
        row["base"] = "sample" if rom in self.sample else "cache" if rom in self.hits else "fresh"
        self.rows[key] = row
        path, normalized = self.allow.roms[rom]
        self.candidate[key] = cache.describe(rom, normalized, pair["candidate"])
        if row["losses"] or row["incomplete"]:
            print(key[:12], self.plan.run_id, *row["losses"], *row["incomplete"], flush=True)
            out = self.run_dir.parent
            if not (out / "first.json").exists():
                stage_d.write_json(out / "first.json", {"key": key, "panel": self.plan.run_id, "rom": rom, **row})
                data = paired.read_input(path)
                if paired.sha256(data) != key:
                    refuse("failure input changed")
                (out / "first.input").write_bytes(data)
            if not self.benchmark:
                self.stop.set()
                raise Stopped()

    def short(self, args, gate, arm, rom):
        seconds = self.fields // stage_d.FPS
        pins = self.plan.arms[arm]
        args = argparse.Namespace(**vars(args), binary=self.pin(pins.binary_sha), policy=self.pin(pins.policy_id))
        root = self.root(arm, rom)
        (root / "driven").mkdir(parents=True)
        stage_d.write_json(root / "driven/binding.json", self.binding(arm, rom, "driven", seconds, None))
        if self.prefixes is not None:
            derived = short_prefix(self.prefixes.get((arm, self.keys[rom]), {}))
            if derived is not None:
                stage_d.write_json(root / "driven/run.json", derived)
                with self.lock:
                    self.derived += 1
                return
        if self.slot:
            wait_budget(self.slot)
        stage_d.capture_role(args, gate, Path(self.allow.roms[rom][0]), root, "driven", seconds, None)


def short_holds(a: dict, b: dict) -> list[str]:
    # A final five seconds without activity is a review hold, never a Stage D verdict.
    tail = 5 * stage_d.FPS
    if any(len(t.get("frame", [])) != SHORT for t in (a, b)):
        return []

    def active(t):
        audio = t.get("audio_nonzero", [])
        return {"graphics": len(set(t["frame"][-tail:])) > 1 and any(f & 2 for f in t["flags"][-tail:]),
                "polls": any(t["polls"][-tail:]),
                "audio": len(audio) >= 6 and audio[-1] > audio[-6]}

    left, right = active(a), active(b)
    return [f"cos:{channel}-stopped" for channel in left if left[channel] and not right[channel]]


def compare(before: dict, after: dict) -> dict:
    losses, divergences, incomplete = [], {}, []
    for role in ("driven", "control", "probe"):
        left, right = before.get(role), after.get(role)
        for arm, record in zip(paired.ARMS, (left, right)):
            if record and (paired.is_abort(record) or record.get("timed_out") or stage_d.SAVE_REJECTED in record):
                incomplete.append(f"{arm}/{role}")
        if right and right.get("crash") and (
                not left or not left.get("crash") or right.get("vi_fields", 0) < left.get("vi_fields", 0)):
            losses.append(f"{role}:crash")
        if not (left and right):
            continue
        a, b = left.get("trace", {}), right.get("trace", {})
        if role == "driven":
            for name, present in (
                ("graphics", lambda t: t.get("gfx_tasks", 0) > 0),
                ("nonblank", lambda t: any(f & 2 for f in t.get("flags", []))),
                ("polls", lambda t: any(t.get("polls", []))),
            ):
                if present(a) and not present(b):
                    losses.append(name)
            if "tiers" not in before and not losses:
                holds = short_holds(a, b)
                if holds:
                    losses.extend(holds)
                    incomplete.append("CoS decision required")
        for channel in sorted(a.keys() | b.keys()):
            x, y = a.get(channel), b.get(channel)
            if x != y:
                first = stage_d.first_divergence(x, y) if isinstance(x, list) and isinstance(y, list) else None
                if first is None and isinstance(x, list) and isinstance(y, list):
                    first = min(len(x), len(y))
                divergences[f"{role}/{channel}"] = first
    for tier in paired.TIERS:
        if before.get("tiers", {}).get(tier) and not after["tiers"][tier]:
            losses.append(tier)
    return {"losses": losses, "divergences": divergences, "incomplete": incomplete}


def records(captures: paired.Captures, arm: str, rom: str, fields: int | None) -> dict:
    result = {}

    def load(role, seconds, mute):
        row = captures.load(arm, rom, role, seconds, mute)
        if row is None:
            refuse("missing capture")
        if "trace" in row and not paired.is_count(row["trace"].get("gfx_tasks")):
            refuse("missing graphics count")
        result[role] = row
        return row

    if fields:
        load("driven", fields // stage_d.FPS, None)
    else:
        runs = stage_d.replay(captures.crit, load)
        verdict = stage_d.verdict(*runs, captures.crit)
        result["tiers"] = {t: verdict[t] for t in paired.TIERS}
    return result


@contextmanager
def capture_settings(fields: int | None):
    # This foreground process owns paired until cmd_run has joined all workers.
    old_env, old_cap = dict(os.environ), paired.CAP_SECS
    clean = cache.capture_env()
    try:
        os.environ.clear()
        os.environ.update(clean)
        if fields is None:
            paired.CAP_SECS = receipt.FULL_CAP
        yield
    finally:
        paired.CAP_SECS = old_cap
        os.environ.clear()
        os.environ.update(old_env)


def panel(out: Path, keys: list[str], roms: dict, binaries: dict, fields: int | None, *,
          prior=None, benchmark=False, manifest=None, prefixes=None, slot: budget.ReplaySlot | None = None) -> dict:
    start = time.monotonic()
    name = f"run-{fields or 0:04}"
    dest = out / name
    dest.mkdir()
    policy = POLICY.read_bytes()
    policy_id = paired.sha256(policy)
    pins = {arm: paired.Arm(nightly.file_sha256(binary), policy_id) for arm, binary in binaries.items()}
    plan = paired.Plan(name, "binary", tomllib.loads(policy.decode())["seed"],
                       nightly.file_sha256(paired.CRITERIA_PATH), paired.scorer_id(), pins,
                       {"cohort-00": list(roms)})
    allow = paired.Allowlist(roms, {pins[a].binary_sha: str(binaries[a]) for a in paired.ARMS},
                            {policy_id: str(POLICY)}, {})
    paired.check_membership(plan, allow)
    captures = ScreenCaptures(plan, allow, paired.frozen_criteria(plan), dest, keys=keys, fields=fields,
                              prior=prior, benchmark=benchmark, prefixes=prefixes, slot=slot)
    try:
        with capture_settings(fields):
            args = argparse.Namespace(max_parallel=paired.MAX_PARALLEL, load_ceiling=LOAD_CEILING)
            paired.cmd_run(args, captures)
    except budget.DeadlineReached:
        stage_d.write_json(dest / "diff.json", captures.rows)
        raise
    except Stopped:
        if not captures.stop.is_set() or (dest / "rejected.json").exists():
            refuse("base evidence rejected")
    captures.check_pins()
    rows = captures.rows
    if not captures.stop.is_set() and set(rows) != set(keys):
        refuse("missing pair")
    if manifest is not None:
        manifest["panels"][name] = captures.candidate
    stage_d.write_json(dest / "diff.json", rows)
    return {"count": len(rows), "prefixes": captures.derived, "seconds": round(time.monotonic() - start, 2), "arm_wall_s": captures.wall,
            "stopped": captures.stop.is_set(), "reused": sum(r["base"] == "cache" for r in rows.values()),
            "resampled": sum(r["base"] == "sample" for r in rows.values()),
            **{k: sum(bool(r[k]) for r in rows.values()) for k in ("losses", "incomplete", "divergences")}}


def replay_context(base: str = "HEAD") -> dict:
    return {"runner": receipt.runner_hash(base),
            "policy": nightly.file_sha256(POLICY), "scorer": paired.scorer_id(),
            "criteria": nightly.file_sha256(paired.CRITERIA_PATH), "save_manifest_id": None,
            "hardware": "neutral", "environment": cache.environment(stage_d.run_slot_prefix()),
            "full_cap": receipt.FULL_CAP, "cap_secs": paired.CAP_SECS, "nice": paired.NICE, "fps": stage_d.FPS, "short": SHORT,
            "workers": paired.MAX_PARALLEL, "load_ceiling": LOAD_CEILING}


def screen(out: Path, base: str, head: str, guard_path: Path, benchmark: bool, *, windowed=False,
           slot: budget.ReplaySlot | None = None) -> int:
    global active_attempt
    active_attempt = out, head
    check_stop()
    if not benchmark:
        receipt.path_for(base, head).unlink(missing_ok=True)
        receipt.alias(base, head).unlink(missing_ok=True)
        cache.pointer(head).unlink(missing_ok=True)
    status = 2
    try:
        try:
            approved_index = None
            if not benchmark:
                approved_index = receipt.screen_index(base, head, window=windowed)
            index_bytes = nightly.DEFAULT_INDEX.read_bytes()
            keys = receipt.inventory(index_bytes, approved_index)
        except ValueError as error:
            print(error, file=sys.stderr)
            return status
        diagnose = windowed and not receipt.signed_window(base, head) and approved_index == receipt.INDEX_SHA
        status = run_screen(out, base, head, guard_path, benchmark, index_bytes, keys, slot=slot, diagnose=diagnose)
        return status
    except budget.DeadlineReached:
        return deferred(out)
    finally:
        if status and not benchmark and not CANCEL.is_set():
            failure = {"base": base, "head": head, "run": out.name, "status": status}
            with receipt.attempts(base, head).open("a") as log:
                print(json.dumps(failure), file=log)


def deferred(out: Path) -> int:
    stage_d.write_json(out / "deadline.json", {"stopped": True, "reason": TOO_LATE})
    print(TOO_LATE, file=sys.stderr)
    return 2


def run_screen(out: Path, base: str, head: str, guard_path: Path, benchmark: bool,
               index_bytes: bytes, keys: list[str], *, slot: budget.ReplaySlot | None = None,
               diagnose=False) -> int:
    start = time.monotonic()
    if any(paired.SEALED_ENV.match(k) and k not in paired.ALLOWED_ENV for k in os.environ):
        refuse("unclean replay environment")
    index = nightly.coverage_index(index_bytes, refuse)
    if keys != sorted(index):
        refuse("census mismatch")
    if benchmark:
        # Historical commits predate the panel. Apply today's spec to both rotations.
        fixed = sorted(set(guards(keys, base, guard_path)) | set(guards(keys, head, guard_path)))
    else:
        fixed = receipt.guard_union(keys, base, head)
    spec = json.loads(guard_path.read_bytes() if benchmark else git("show", f"{head}:{receipt.GUARD_FILE}"))
    order = dict.fromkeys(spec.get("priority", []) + spec["history"])
    priority = {k: i for i, k in enumerate(order)}
    fixed.sort(key=lambda k: priority.get(k[:12], len(priority)))
    if slot is not None:
        short, full, _ = budget.timings(keys)
        count = int(git("rev-list", "--count", f"{base}..{head}"))
        plan = budget.cold_plan(short, full, fixed, count, benchmark=benchmark)
        if not slot.admit(plan, diagnose=diagnose):
            print(TOO_LATE, file=sys.stderr)
            return 2
    roms = inputs(index, keys)
    by_key = dict(zip(keys, roms, strict=True))
    context = replay_context("HEAD" if benchmark else base)
    prior = None if benchmark else cache.previous(base, context)
    control = cache.copy_binary(prior, out) if prior else None
    if control is None:
        prior = None
        if slot:
            slot.require(plan.ordinary)
        control = build(base, out)
    if slot:
        slot.require(plan.replay + budget.BUILD)
    binaries = {"control": control, "candidate": build(head, out)}
    manifest = {"context": context, "head": head, "binary": nightly.file_sha256(binaries["candidate"]),
                "panels": {}}
    stage_d.write_json(out / "inputs.json", {"base": base, "head": head, "keys": keys, "guards": fixed,
                                             "roms": roms, "context": context, "reused_from": prior and prior["source"].name,
                                             "binaries": {k: str(v) for k, v in binaries.items()}})
    if not benchmark:
        identity = receipt.binding(base, head, out)
        if prior and prior["binary"] != identity["binaries"]["control"]:
            refuse("cached base changed before replay")
        if (identity["index"] != paired.sha256(index_bytes) or identity["runner"] != context["runner"]
                or identity["criteria"] != nightly.file_sha256(paired.CRITERIA_PATH)
                or identity["scorer"] != paired.scorer_id()):
            refuse("inventory, guards or scorer changed during setup")
    skip = not benchmark and receipt.identical(identity)
    if skip:
        # Re-read every input after both builds before accepting the shortcut.
        skip = (inputs(index, keys) == roms and replay_context(base) == context
                and nightly.file_sha256(POLICY) == identity["policy"]
                and {k: nightly.file_sha256(v) for k, v in binaries.items()} == identity["binaries"])
    phases = {}
    windows = [nightly.CENSUS_FIELDS, SHORT, None] if benchmark else [None, SHORT]
    prefixes = None if benchmark else {}
    if not skip and not benchmark:
        costs = cache.estimates(keys, prior)
        fixed.sort(key=lambda k: -costs[k][1])
        keys = sorted(keys, key=lambda k: -costs[k][0])
    for i, n in enumerate([] if skip else windows):
        if slot:
            slot.require(sum(plan.phases[i:]))
        label = str(n) if n else "full"
        cohort = keys if n else fixed
        selected = {by_key[k]: roms[by_key[k]] for k in cohort}
        phase = panel(out, cohort, selected, binaries, n, prior=prior, benchmark=benchmark,
                      manifest=manifest, prefixes=prefixes, slot=slot)
        phases[label] = phase
        print(label, phase, flush=True)
        if phase["stopped"]:
            break
    if slot:
        slot.require()
    report = {"phases": phases, "seconds": round(time.monotonic() - start, 2), "stopped": any(p["stopped"] for p in phases.values())}
    if skip:
        report["skip"] = receipt.IDENTICAL
        print(receipt.IDENTICAL, flush=True)
    stage_d.write_json(out / "report.json", report)
    print(f"total {report['seconds']}s", flush=True)
    if any(p["incomplete"] for p in phases.values()):
        return 2
    if any(p["losses"] for p in phases.values()):
        print("runtime loss: withhold this tip", file=sys.stderr)
        return 1
    if report["stopped"]:
        return 2
    if not benchmark:
        if receipt.binding(base, head, out) != identity:
            refuse("source or inputs changed during screen")
        for phase in manifest["panels"]:
            pins = out / phase / "pins"
            for sha in [identity["policy"], *identity["binaries"].values()]:
                if nightly.file_sha256(pins / sha) != sha:
                    refuse("screen pin mismatch")
        if replay_context(base) != context:
            refuse("replay context changed")
        stage_d.write_json(out / "candidate.json", manifest)

        def before_publish():
            if slot:
                slot.require()
            check_stop()

        receipt.issue(identity, out, identity["index"], before_publish=before_publish)
        if skip:
            return 0
        pointer = out / "base.tmp"
        pointer.write_text(json.dumps([base, head]))
        pointer.replace(cache.pointer(head))
    return 0


def closed_tip(base: str, head: str, cutoff: int) -> str:
    # Preserve dependency order even when committer dates are out of order.
    tip = base
    for line in git("log", "--reverse", "--format=%H %ct", f"{base}..{head}").decode().splitlines():
        sha, timestamp = line.split()
        if int(timestamp) >= cutoff:
            break
        tip = sha
    return tip


def bisect_loss(out: Path, base: str, head: str, slot: budget.ReplaySlot | None = None) -> str:
    failure = json.loads((out / "first.json").read_bytes())
    if failure["incomplete"] or not failure["losses"]:
        refuse("cannot bisect inconclusive evidence")
    key, name = failure["key"], failure["panel"]
    fields = {f"run-{SHORT:04}": SHORT, "run-0000": None}[name]
    witness = failure["losses"][0]
    source = out / "first.input"
    if paired.sha256(source.read_bytes()) != key:
        refuse("loss witness changed")
    roms = {"rom-0000": (str(source), paired.normalized_rom_sha256(source.read_bytes()))}
    original = json.loads((out / "inputs.json").read_bytes())
    control = Path(original["binaries"]["control"])
    steps = out / "bisect"
    steps.mkdir()

    binaries = {base: control, head: Path(original["binaries"]["candidate"])}

    def losses(sha: str, folder: Path) -> list[str]:
        if slot:
            slot.require(budget.BUILD if sha not in binaries else 0)
        dest = folder / sha
        dest.mkdir(parents=True)
        if sha not in binaries:
            binaries[sha] = build(sha, dest)
        candidate = binaries[sha]
        if replay_context(base) != original["context"]:
            refuse("replay context changed during bisect")
        result = panel(dest, [key], roms, {"control": control, "candidate": candidate}, fields, slot=slot)
        if slot:
            slot.require()
        if result["incomplete"]:
            refuse("inconclusive bisect step")
        row = json.loads((dest / name / "diff.json").read_bytes())[key]
        return row["losses"]

    if witness not in losses(head, steps):
        refuse("loss did not reproduce")
    revisions = [base, *git("rev-list", "--reverse", f"{base}..{head}").decode().splitlines()]
    lo, hi = 0, len(revisions) - 1
    while hi - lo > 1:
        mid = (lo + hi) // 2
        if witness in losses(revisions[mid], steps):
            hi = mid
        else:
            lo = mid
    parent, culprit = revisions[lo], revisions[hi]
    if receipt.file_hash(binaries[parent]) == receipt.file_hash(binaries[culprit]):
        refuse("identical boundary binaries: cannot attribute the loss")
    before = losses(parent, out / "boundary")
    after = losses(culprit, out / "boundary")
    if before or witness not in after:
        refuse("unstable boundary: parent must pass and culprit must repeat the loss")
    stage_d.write_json(out / "ejection.json", {"commit": culprit, "parent": parent,
                                              "head": head, "key": key, "panel": name, "loss": witness})
    print(f"eject {culprit} for {key[:12]} {witness}", flush=True)
    return culprit


def window(out: Path, base: str, head: str, hours: int, *, now=None) -> int:
    slot = budget.ReplaySlot(now)
    width = hours * 3600
    cutoff = int(slot.start) // width * width
    tip = closed_tip(base, head, cutoff)
    stage_d.write_json(out / "window.json", {"hours": hours, "cutoff": cutoff, "base": base,
                                             "reviewed": head, "tip": tip})
    if not receipt.eligible(base, tip):
        if receipt.eligible(base, head):
            print("no closed runtime window: runtime commits remain after the cutoff. "
                  "A rebase resets committer dates. Wait for the next window or screen HEAD explicitly.",
                  file=sys.stderr)
            return 2
        print("no closed runtime window")
        return 0
    if not slot.fits(budget.ORDINARY):
        print(TOO_LATE, file=sys.stderr)
        return 2
    ejections = []
    while True:
        rc = screen(out, base, tip, GUARDS, False, windowed=True, slot=slot)
        if rc != 1:
            if not rc:
                print(f"screened window tip {tip}")
            return rc
        if receipt.signed_window(base, tip) or receipt.file_hash(receipt.INDEX) != receipt.INDEX_SHA:
            refuse("loss on a signed tip: review the failure and obtain approval for any replacement")
        if not slot.can_diagnose(json.loads((out / "first.json").read_bytes())["key"]):
            print(TOO_LATE, file=sys.stderr)
            return 2
        try:
            culprit = bisect_loss(out, base, tip, slot)
        except budget.DeadlineReached:
            return deferred(out)
        ejections.append({"base": base, "run": out.name, "status": rc,
                          **json.loads((out / "ejection.json").read_bytes())})
        rest = git("rev-list", "--reverse", f"{culprit}..{tip}").decode().splitlines()
        branch, tree = f"screen/{out.name}-retry", str(out / "survivor")
        check_stop()
        # Keep registration and cleanup out of the interrupted cherry-pick group.
        subprocess.run(["git", "-c", "core.hooksPath=/dev/null", "worktree", "add", "-q", "-b", branch,
                        tree, f"{culprit}^"], check=True, start_new_session=True)
        try:
            check_stop()
            if rest:
                git("-C", tree, "-c", "core.hooksPath=/dev/null", "cherry-pick", *rest)
            tip = commit(f"refs/heads/{branch}")
        finally:
            subprocess.run(["git", "worktree", "remove", "--force", tree], check=True, start_new_session=True)
        print(f"survivor branch {branch} at {tip}", flush=True)
        if not receipt.eligible(base, tip):
            print("no runtime changes remain")
            return 1
        # A different survivor tree has a separate signed failure history.
        with receipt.attempts(base, tip).open("a") as log:
            for failure in ejections:
                print(json.dumps(failure), file=log)
        out = Path(tempfile.mkdtemp(dir=receipt.HOME, prefix=tip[:12] + "-"))
        print(f"re-screen {tip} in {out}", flush=True)


def main() -> int:
    global active_attempt
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", default="refs/remotes/origin/main")
    parser.add_argument("--head", default="HEAD")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--benchmark", action="store_true")
    mode.add_argument("--window-hours", type=int, choices=(12, 24),
                      help="screen the closed UTC window, bisect losses and create a survivor branch")
    args = parser.parse_args()
    os.umask(0o077)
    base, head = commit(args.base), commit(args.head)
    if not args.benchmark:
        if commit("HEAD") != base or commit("refs/remotes/origin/main") != base:
            sys.exit("start scripts/runtime_screen.py from fetched main")
        try:
            if not receipt.eligible(base, head):
                print("runtime screen skipped")
                return 0
        except ValueError as error:
            sys.exit(str(error))
        if git("merge-base", base, head).decode().strip() != base:
            sys.exit("sync main before screening")
    HOME.mkdir(parents=True, exist_ok=True)
    paired.check_private(HOME.lstat())
    with (HOME / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        active_attempt = None
        CANCEL.clear()
        out = Path(tempfile.mkdtemp(dir=HOME, prefix=head[:12] + "-"))
        previous = signal.signal(signal.SIGTERM, lambda *_: CANCEL.set())
        print(f"runtime screen: {out}", flush=True)
        try:
            if args.window_hours:
                status = window(out, base, head, args.window_hours)
            else:
                status = screen(out, base, head, GUARDS, args.benchmark, slot=budget.ReplaySlot())
        except Exception as exc:
            if not CANCEL.is_set():
                (out / "error.log").write_text(traceback.format_exc() + getattr(exc, "detail", ""))
                print(f"runtime screen incomplete ({type(exc).__name__}), see private error.log", file=sys.stderr)
            status = 2
        finally:
            signal.signal(signal.SIGTERM, previous)
        if CANCEL.is_set():
            folder, tip = active_attempt or (out, head)
            stopped = {"base": base, "head": tip, "run": folder.name, "status": "stopped"}
            stage_d.write_json(folder / "stopped.json", stopped)
            if not args.benchmark and active_attempt:
                receipt.path_for(base, tip).unlink(missing_ok=True)
                receipt.alias(base, tip).unlink(missing_ok=True)
                cache.pointer(tip).unlink(missing_ok=True)
                with receipt.attempts(base, tip).open("a") as log:
                    print(json.dumps(stopped), file=log)
            return 143
        return status


if __name__ == "__main__":
    sys.exit("start scripts/runtime_screen.py")
