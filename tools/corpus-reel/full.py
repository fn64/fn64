#!/usr/bin/env python3
"""Full-corpus reel run: every ROM in the index, ordered, resumable, incremental.

Order: Stage C candidates, then an attract-only baseline for each ROM that
survived, then Stage B candidates (classes come from the sweep JSONL). ROMs that
do not reach live VI in the sweep are left to the boot lanes and listed in
deferred.json. Outputs land in <root>/full-<commit>/. Re-running with the same commit
skips ROMs that already have a record. After every ROM the gallery, summary and
progress.json are rewritten. New distinct crash signatures are filed as GitHub
issues (de-duplicated by panic site and normalized message).

    full.py --sweep S.jsonl --index I.json [--root DIR] [--cap-secs 120] [--no-issues]
"""
import argparse
import collections
import concurrent.futures
import hashlib
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

import reel

C_OUTCOMES = {"live_vi_gfx", "live_vi_gfx_audio"}
B_OUTCOMES = {"live_vi_uniform"}
FIELDS = 1800
WALL_BACKSTOP_FACTOR = 10  # a hung capture that burns no CPU is still killed

# Signatures already filed from the 10-ROM POC (rom_id -> issue number).
SEED_ISSUES = {
    "17ce077343c6": 271,
    "ca15f99191e7": 272,
    "8ea70445136f": 273,
    "0b5d9904cf45": 274,
    "4ab4c9529f97": 275,
}
REPO_SLUG = "fn64/fn64"
TOOLING_ISSUES = {309}  # reel tooling artifacts (wall-backstop kill), closed as not emulator bugs


def reaches_live_vi(row: dict) -> bool:
    """Stage B and C candidates. The rest (panics, no VI interrupts) belong to the boot lanes."""
    outcome = str(row["outcome"])
    return outcome in C_OUTCOMES or (outcome in B_OUTCOMES and row.get("vi_irqs", 0) > 0)


def classify_sweep(outcome: str) -> str:
    if outcome in C_OUTCOMES:
        return "C"
    if outcome in B_OUTCOMES:
        return "B"
    return "crash"


def all_roms(sweep_rows: list[dict], index_entries: list[dict]) -> list[dict]:
    by_sha = {e["sha256"]: e for e in index_entries}
    order = {"C": 0, "B": 1, "crash": 2}
    roms = []
    for row in sweep_rows:
        entry = by_sha.get(row["sha256"])
        if entry is None or not reaches_live_vi(row):
            continue
        roms.append(
            {
                "rom_id": row["sha256"][:12],
                "sha256": row["sha256"],
                "cart_id": entry.get("cart_id"),
                "path": entry["path"],
                "selected_as": classify_sweep(str(row["outcome"])),
                "sweep_outcome": row["outcome"],
                "save_retry": row.get("save_retry"),
            }
        )
    roms.sort(key=lambda r: (order[r["selected_as"]], r["sha256"]))
    return roms


# --- crash signatures -------------------------------------------------------

def crash_signature(capture: dict) -> str | None:
    """Dedupe key: panic file plus normalized message. No line number, so a
    refactor that shifts lines does not refile the same bug."""
    crash = capture.get("crash")
    if not crash:
        return None
    where = re.sub(r":\d+(:\d+)?$", "", reel.normalize_location(crash.get("location") or ""))
    message = (crash.get("message") or "").splitlines()[0] if crash.get("message") else ""
    message = re.sub(r"\b[0-9a-f]{32,}\b", "H", message)
    message = re.sub(r"0x[0-9a-fA-F]+", "0xN", message)
    message = re.sub(r"\d+", "N", message)
    return f"{where} | {message[:160]}"


def legacy_to_signature(key: str) -> str:
    """Converts a `file:line | message` key from an earlier run to the line-free form."""
    return re.sub(r"^(.*?):\d+ \| ", r"\1 | ", key)


def reason_id(signature: str) -> str:
    return "R-" + hashlib.sha256(signature.encode("utf-8")).hexdigest()[:8]


def crash_site(capture: dict) -> str:
    return reel.normalize_location((capture.get("crash") or {}).get("location") or "unknown")


def crash_progress(record: dict) -> int:
    """Field reached by a capture: the crash field if it crashed, else the fields run."""
    crash = record["capture"].get("crash")
    if crash and crash.get("field") is not None:
        return int(crash["field"])
    return int(record.get("vi_fields") or 0)


def selected_rerun(prev_dir: Path, results: set[str], min_frames: int, roms_by_id: dict[str, dict], max_frames: int | None = None) -> list[dict]:
    """ROMs from an earlier run whose play result is in `results`; timeouts must have reached `min_frames` and (if given) fewer than `max_frames`."""
    picked = []
    for rec_path in sorted((prev_dir / "roms").glob("*/play/record.json")):
        rec = json.loads(rec_path.read_text(encoding="utf-8"))
        if result_class(rec) not in results:
            continue
        if result_class(rec) == "timed_out" and not (min_frames <= rec["frames_captured"] and (max_frames is None or rec["frames_captured"] < max_frames)):
            continue
        rom = roms_by_id.get(rec["rom_id"])
        if rom is not None:
            picked.append(rom)
    return picked


def gh_close_issue(issue: int, body: str) -> tuple[bool, str]:
    """Comments, closes, then reads the state back; True only if GitHub reports CLOSED."""
    base = ["gh", "issue"]
    for step in (["comment", str(issue), "-R", REPO_SLUG, "--body", body], ["close", str(issue), "-R", REPO_SLUG]):
        res = subprocess.run(base + step, capture_output=True, text=True)
        if res.returncode != 0:
            return False, f"gh issue {step[0]} failed: {res.stderr.strip()[:200]}"
    view = subprocess.run(base + ["view", str(issue), "-R", REPO_SLUG, "--json", "state", "-q", ".state"], capture_output=True, text=True)
    state = view.stdout.strip()
    return state == "CLOSED", f"state after close: {state or view.stderr.strip()[:200]}"


def close_fixed(sigs: "Signatures", commit: str, prev_commit: str, rerun_ids: set[str], records: dict[str, dict], dry_run: bool) -> list[dict]:
    """Closes an issue only when every ROM that hit its signature was re-run and got past
    the field where it used to fail, without reproducing the signature, and GitHub
    confirms the close. Everything else is reported with the reason it stayed open."""
    report = []
    for sig, entry in sigs.data.items():
        prev_roms = entry.get("prev_roms") or []
        if not entry.get("issue") or not prev_roms:
            continue
        item = {"issue": entry["issue"], "reason_id": reason_id(sig), "closed": False}
        fail_at = entry.get("fail_fields") or {}
        if entry["roms"]:
            item["kept_open"] = f"{len(entry['roms'])} ROM(s) still reproduce it"
        elif not set(prev_roms) <= rerun_ids:
            item["kept_open"] = "not every ROM that hit it was re-run"
        else:
            stuck = [r for r in prev_roms if r not in records or fail_at.get(r) is None or crash_progress(records[r]) <= fail_at[r]]
            if stuck:
                item["kept_open"] = f"{len(stuck)} ROM(s) did not get past the old failure field"
        if "kept_open" in item:
            report.append(item)
            continue
        now = collections.Counter(result_class(records[i]) for i in prev_roms)
        body = (
            f"No ROM that hit this reason (`{reason_id(sig)}`) reproduces it on main `{commit[:10]}` (first seen on `{prev_commit[:10]}`). "
            f"Re-ran all {len(prev_roms)} ROM(s) that hit it; each ran past its old failure field: {dict(now)}. A ROM that fails elsewhere is tracked under its own reason. "
            f"This is verified at that sha, not bisected to a single fixing commit; `git log {prev_commit[:10]}..{commit[:10]} -- crates` lists the candidates. "
            "Closing; the corpus reel will refile if it returns."
        )
        item["rerun"] = dict(now)
        if dry_run:
            item["kept_open"] = "dry run"
        else:
            ok, detail = gh_close_issue(entry["issue"], body)
            item["closed"], item["detail"] = ok, detail
            if not ok:
                print(f"[close] FAILED to close #{entry['issue']}: {detail}", file=sys.stderr, flush=True)
        report.append(item)
    return report


def result_class(record: dict) -> str:
    cap = record["capture"]
    if cap.get("crash"):
        return "crashed"
    if cap.get("timed_out"):
        return "timed_out"
    return "survived" if record["frames_captured"] >= FIELDS else "short"


PUBLIC_FIELDS = ("rom", "reason_id", "signature", "site", "field", "frames_written", "stage")


def public_fields(record: dict, signature: str) -> dict:
    """The only values that may reach public GitHub text. Cart IDs, paths, titles and
    raw panic messages are not on this list; add a field here deliberately or not at all."""
    crash = record["capture"].get("crash") or {}
    return {
        "rom": record["rom_id"],
        "reason_id": reason_id(signature),
        "signature": signature,
        "site": crash_site(record["capture"]),
        "field": crash.get("field"),
        "frames_written": record["frames_captured"],
        "stage": record["stage_label"],
    }


def issue_body(record: dict, signature: str) -> str:
    p = public_fields(record, signature)
    return f"""Found by the corpus reel full run. New reason, first seen on this ROM; later ROMs with the same reason are only listed in the run's `signatures.json`.

| | |
|---|---|
| ROM | `{p['rom']}` (short sha256, USA) |
| Reason ID | `{p['reason_id']}` |
| Field | {p['field']} ({p['frames_written']} frames written) |
| Panic site | `{p['site']}` |
| Stage reached | {p['stage']} |

Signature (normalized, no line number): `{p['signature']}`

## Reproduce

Needs the ROM locally (none is checked in). The tool is `tools/corpus-reel/` on main.

```sh
python3 tools/corpus-reel/reel.py build
FN64_MPROTECT_BARRIER=1 FN64_ABSENT_N64DD=1 \\
  tools/corpus-reel/target/release/fn64-corpus-reel \\
  --rom <ROM> --out-dir <scratch dir> --fields 1800 \\
  --input tools/corpus-reel/input/standard.toml
```

The capture writes `capture.json` (crash block with location, message and field) even when the process panics. Panic-safety context: #270.
"""


def file_issue(record: dict, signature: str) -> int | None:
    title = " ".join(f"{signature.replace(' | ', ': ')}"[:110].split())
    try:
        out = subprocess.run(
            ["gh", "issue", "create", "-R", REPO_SLUG, "--title", title, "--body", issue_body(record, signature),
             "--label", "bug", "--label", "corpus-reel"],
            capture_output=True, text=True, check=True,
        ).stdout.strip().splitlines()[-1]
        return int(out.rsplit("/", 1)[1])
    except (subprocess.CalledProcessError, ValueError, IndexError, FileNotFoundError) as err:
        print(f"[issues] could not file {record['rom_id']}: {err}", file=sys.stderr, flush=True)
        return None


class Signatures:
    def __init__(self, path: Path, file_issues: bool):
        self.path = path
        self.file_issues = file_issues
        self.data: dict[str, dict] = json.loads(path.read_text(encoding="utf-8")) if path.is_file() else {}

    def inherit(self, prev_path: Path, prev_records: dict[str, dict] | None = None) -> None:
        """Keeps issue numbers from an earlier run (re-keyed without line numbers; keys that
        collapse together share the lowest issue). Its ROM lists move to prev_roms and the
        field each ROM failed at is carried so a later close can check it was passed."""
        prev = json.loads(prev_path.read_text(encoding="utf-8"))
        for old_key, entry in prev.items():
            if entry.get("issue") in TOOLING_ISSUES:
                continue
            sig = legacy_to_signature(old_key)
            roms = sorted(set(entry.get("roms") or []) | set(entry.get("prev_roms", [])))
            fails = dict(entry.get("fail_fields") or {})
            for rom in roms:
                rec = (prev_records or {}).get(rom)
                if fails.get(rom) is None and rec and (rec["capture"].get("crash") or {}).get("field") is not None:
                    fails[rom] = rec["capture"]["crash"]["field"]
            cur = self.data.get(sig)
            if cur is None:
                self.data[sig] = {"issue": entry["issue"], "first_rom": entry.get("first_rom"), "count": 0, "roms": [], "prev_roms": roms, "fail_fields": fails}
                continue
            cur["prev_roms"] = sorted(set(cur["prev_roms"]) | set(roms))
            cur["fail_fields"].update({k: v for k, v in fails.items() if k not in cur["fail_fields"]})
            if entry.get("issue") and (cur["issue"] is None or entry["issue"] < cur["issue"]):
                cur.setdefault("also_issues", []).append(cur["issue"])
                cur["issue"] = entry["issue"]
            elif entry.get("issue") != cur["issue"]:
                cur.setdefault("also_issues", []).append(entry.get("issue"))
        self.save()

    def seed_from_poc(self, poc_root: Path) -> None:
        for rom_id, issue in SEED_ISSUES.items():
            cap_path = poc_root / "roms" / rom_id / "play/capture.json"
            if not cap_path.is_file():
                continue
            sig = crash_signature(json.loads(cap_path.read_text(encoding="utf-8")))
            if sig and sig not in self.data:
                self.data[sig] = {"issue": issue, "first_rom": rom_id, "count": 0, "roms": [], "seeded": True}
        self.save()

    def observe(self, record: dict) -> None:
        sig = crash_signature(record["capture"])
        if sig is None:
            return
        entry = self.data.get(sig)
        if entry is None:
            issue = file_issue(record, sig) if self.file_issues else None
            entry = self.data[sig] = {"issue": issue, "first_rom": record["rom_id"], "count": 0, "roms": []}
            print(f"[issues] new signature on {record['rom_id']}: issue #{issue}", flush=True)
        if record["rom_id"] not in entry["roms"]:
            entry["roms"].append(record["rom_id"])
            entry["count"] = len(entry["roms"])
        entry["reason_id"] = reason_id(sig)
        entry.setdefault("fail_fields", {})[record["rom_id"]] = (record["capture"].get("crash") or {}).get("field")
        self.save()

    def retry_unfiled(self, records: dict[str, dict]) -> None:
        for sig, entry in self.data.items():
            if entry["issue"] is None and self.file_issues:
                entry["issue"] = file_issue(records[entry["first_rom"]], sig)
        self.save()

    def save(self) -> None:
        reel.write_private(self.path, json.dumps(self.data, indent=2, sort_keys=True))


# --- progress -----------------------------------------------------------------

def load_play_records(out: Path) -> dict[str, dict]:
    return {p.parent.parent.name: json.loads(p.read_text(encoding="utf-8")) for p in sorted((out / "roms").glob("*/play/record.json"))}


def input_moved_counts(out: Path, survivors: list[str]) -> dict:
    moved = same = early = missing = 0
    for rom_id in survivors:
        cmp = reel.compare_variants(out, rom_id)
        if cmp is None:
            missing += 1
        elif cmp["first_divergent_field"] is None:
            same += 1
        elif cmp["first_divergent_field"] < (cmp["input_first_nonneutral_field"] or 0):
            early += 1
        else:
            moved += 1
    return {"moved_past_attract": moved, "identical_to_attract": same, "diverged_before_input": early, "no_attract_run": missing}


def write_progress(out: Path, total: int, phase: str, sigs: Signatures) -> dict:
    records = load_play_records(out)
    counts = collections.Counter(result_class(r) for r in records.values())
    by_class = collections.defaultdict(collections.Counter)
    for r in records.values():
        by_class[r["selected_as"]][result_class(r)] += 1
    survivors = [i for i, r in records.items() if r["selected_as"] == "C" and result_class(r) == "survived"]
    progress = {
        "phase": phase,
        "done": len(records),
        "total": total,
        "results": dict(counts),
        "by_class": {k: dict(v) for k, v in by_class.items()},
        "input": input_moved_counts(out, survivors),
        "signatures": {sig: {"issue": e["issue"], "count": e["count"]} for sig, e in sigs.data.items()},
        "updated_unix": int(time.time()),
    }
    reel.write_private(out / "progress.json", json.dumps(progress, indent=2))
    return progress


def refresh_views(out: Path, total: int, phase: str, sigs: Signatures, tput: "Throughput") -> dict:
    progress = write_progress(out, total, phase, sigs)
    summary = reel.build_summary(out)
    summary["parallelism"] = tput.summary()
    reel.write_private(out / "summary.json", json.dumps(summary, indent=2))
    reel.build_gallery(out, summary)
    return progress


# --- run -------------------------------------------------------------------------

TICK_SECS = 5.0


def load_allows_start(ceiling: float) -> bool:
    load = reel.load1()
    return True if load is None else load < ceiling


def widen_policy(load: float, now: float, quiet_since: float | None, limit: int, args) -> tuple[float | None, int]:
    """Returns the new (quiet_since, parallelism limit) after one tick."""
    if load >= args.load_ceiling:
        return None, args.base_parallel
    if load < args.widen_load:
        quiet_since = now if quiet_since is None else quiet_since
        if now - quiet_since >= args.widen_secs:
            return quiet_since, args.max_parallel
        return quiet_since, limit
    return None, limit


class Throughput:
    """Samples how many captures run at each scheduler tick."""

    def __init__(self, path: Path):
        self.path = path
        self.started = time.time()

    def sample(self, running: int, load: float | None, limit: int | None = None) -> None:
        line = json.dumps({"t": int(time.time()), "running": running, "load1": load, "limit": limit})
        fd = os.open(self.path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        with os.fdopen(fd, "a") as handle:
            handle.write(line + "\n")

    def summary(self) -> dict:
        if not self.path.is_file():
            return {}
        rows = [json.loads(line) for line in self.path.read_text().splitlines() if line.strip()]
        if not rows:
            return {}
        hist = collections.Counter(r["running"] for r in rows)
        loads = [r["load1"] for r in rows if r["load1"] is not None]
        return {
            "samples": len(rows),
            "tick_secs": TICK_SECS,
            "mean_running": sum(r["running"] for r in rows) / len(rows),
            "max_running": max(hist),
            "ticks_at_running": dict(sorted(hist.items())),
            "mean_load1": sum(loads) / len(loads) if loads else None,
            "max_load1": max(loads) if loads else None,
            "first_unix": rows[0]["t"],
            "last_unix": rows[-1]["t"],
        }


def run_batch(jobs: list[tuple[dict, str]], out: Path, args, git: dict, total: int, phase: str, sigs: Signatures, tput: Throughput) -> None:
    """Adaptive pool. A new capture starts only on a tick where the 1-minute
    load average is under the ceiling, one start per tick, up to the current
    parallelism limit: `base_parallel`, widened to `max_parallel` once the load
    has stayed under `widen_load` for `widen_secs`, and dropped back when the
    load reaches the ceiling. Running captures are never killed for load."""
    todo = collections.deque(
        (rom, variant) for rom, variant in jobs if not (out / "roms" / rom["rom_id"] / variant / "record.json").is_file()
    )
    print(f"[{phase}] {len(jobs)} jobs, {len(jobs) - len(todo)} already done", flush=True)
    adaptive = reel.load1() is not None
    limit = args.base_parallel if adaptive else args.fixed_parallel
    quiet_since: float | None = None
    running: dict[concurrent.futures.Future, tuple[dict, str]] = {}
    next_tick = 0.0
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(args.max_parallel, limit)) as pool:
        while todo or running:
            for fut in [f for f in running if f.done()]:
                rom, variant = running.pop(fut)
                rec = fut.result()
                if variant == "play":
                    sigs.observe(rec)
                progress = refresh_views(out, total, phase, sigs, tput)
                print(
                    f"[{phase}] {rom['rom_id']}/{variant} {rec['stage']} frames={rec['frames_captured']} "
                    f"{result_class(rec)} wall={rec['driver_wall_secs']}s load={rec['load']['load1_start']}->{rec['load']['load1_end']} "
                    f"done={progress['done']}/{total}",
                    flush=True,
                )
            now = time.monotonic()
            if now >= next_tick:
                next_tick = now + TICK_SECS
                load = reel.load1()
                if adaptive and load is not None:
                    quiet_since, limit = widen_policy(load, now, quiet_since, limit, args)
                tput.sample(len(running), load, limit)
                may_start = len(running) < args.min_parallel or load_allows_start(args.load_ceiling)
                if todo and len(running) < limit and may_start:
                    rom, variant = todo.popleft()
                    fut = pool.submit(reel.capture_one, rom, variant, out, FIELDS, git, args.cap_secs)
                    running[fut] = (rom, variant)
            time.sleep(1.0)


def build_bin(target_dir: Path) -> Path:
    """Builds the capture bin for the current checkout into its own target dir."""
    slot = reel.REPO / "scripts/cargo-slot.sh"
    cmd = [str(slot), "build", "--release", "--locked"] if slot.is_file() else ["cargo", "build", "--release", "--locked"]
    subprocess.run(cmd, cwd=reel.TOOL_DIR, check=True, env=dict(os.environ, CARGO_TARGET_DIR=str(target_dir)))
    return target_dir / "release" / reel.BIN.name


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--sweep", required=True)
    ap.add_argument("--index", required=True)
    ap.add_argument("--root", default=str(reel.DEFAULT_OUT.parent))
    ap.add_argument("--poc-dir", default=str(reel.DEFAULT_OUT))
    ap.add_argument("--cap-secs", type=int, default=120, help="per-ROM cap in whole-process CPU seconds (wall seconds where no process CPU clock exists)")
    ap.add_argument("--base-parallel", type=int, default=3, help="parallelism while the host is busy")
    ap.add_argument("--max-parallel", type=int, default=6, help="parallelism after the host has been quiet for --widen-secs")
    ap.add_argument("--widen-load", type=float, default=8.0, help="load average that counts as quiet")
    ap.add_argument("--widen-secs", type=int, default=600, help="how long the load must stay under --widen-load before widening")
    ap.add_argument("--nice", type=int, default=15, help="nice level for captures")
    ap.add_argument("--load-ceiling", type=float, default=12.0, help="start a capture only while the 1-minute load average is below this")
    ap.add_argument("--min-parallel", type=int, default=1, help="always keep at least this many captures running, even above the load ceiling (0 = strict ceiling)")
    ap.add_argument("--fixed-parallel", type=int, default=2, help="cap used where os.getloadavg is unavailable")
    ap.add_argument("--no-issues", action="store_true", help="do not file GitHub issues for new crash signatures")
    ap.add_argument("--only-from", help="re-run only ROMs selected from an earlier full-<commit> directory (see --only-results)")
    ap.add_argument("--only-results", default="crashed", help="comma list of crashed,timed_out,survived,short")
    ap.add_argument("--min-frames", type=int, default=0, help="with timed_out: only ROMs that reached this many fields before")
    ap.add_argument("--max-frames", type=int, default=None, help="with timed_out: only ROMs that reached fewer than this many fields before")
    ap.add_argument("--inherit-signatures", help="signatures.json of the earlier run; keeps issue numbers so nothing is refiled")
    ap.add_argument("--close-fixed", action="store_true", help="after a re-run, close issues whose signature no longer reproduces")
    ap.add_argument("--tag", default="", help="suffix for the output directory (e.g. rerun-180)")
    ap.add_argument("--bin-target-dir", help="build the capture bin at the current commit into this cargo target dir (keeps a running driver's binary untouched)")
    ap.add_argument("--limit", type=int, default=0, help="debug: only the first N ROMs of each class")
    ap.add_argument("--diag-census", action="store_true", help="arm the unmodeled-path census in every capture and keep it in record.json; output goes to its own -census directory")
    args = ap.parse_args()

    git = reel.git_info()
    # A census sweep never shares a directory with a plain one, so resume and
    # crash signatures only ever see records of one kind.
    suffix = (f"-{args.tag}" if args.tag else "") + ("-census" if args.diag_census else "")
    out = reel.private_dir(Path(args.root) / (f"full-{git['commit'][:10]}" + suffix))
    reel.private_dir(out / "roms")
    rows = [json.loads(line) for line in Path(args.sweep).read_text().splitlines() if line.strip()]
    index = json.loads(Path(args.index).read_text(encoding="utf-8"))["entries"]
    roms = all_roms(rows, index)
    kept = {r["sha256"] for r in roms}
    deferred = [r["sha256"][:12] for r in rows if r["sha256"] not in kept]
    prev_commit = ""
    if args.only_from:
        prev_dir = Path(args.only_from)
        prev_commit = json.loads(next((prev_dir / "roms").glob("*/play/record.json")).read_text(encoding="utf-8"))["fn64_commit"]
        roms = selected_rerun(prev_dir, set(args.only_results.split(",")), args.min_frames, {r["rom_id"]: r for r in roms}, args.max_frames)
        kept = {r["sha256"] for r in roms}
        deferred = []
    if args.bin_target_dir:
        reel.BIN = build_bin(Path(args.bin_target_dir))
    if args.limit:
        keep = collections.Counter()
        limited = []
        for r in roms:
            if keep[r["selected_as"]] < args.limit:
                keep[r["selected_as"]] += 1
                limited.append(r)
        roms = limited
    reel.write_private(out / "selection.json", json.dumps(roms, indent=2))
    reel.write_private(out / "deferred.json", json.dumps({"reason": "no live VI in the sweep", "rom_ids": sorted(deferred)}, indent=2))
    total = len(roms)
    print(f"{total} ROMs: {dict(collections.Counter(r['selected_as'] for r in roms))}; {len(deferred)} deferred; out={out.name}", flush=True)

    reel.NICE_LEVEL = args.nice
    reel.DIAG_CENSUS = args.diag_census
    reel.WALL_TIMEOUT_SECS = args.cap_secs * WALL_BACKSTOP_FACTOR
    tput = Throughput(out / "parallelism.jsonl")
    sigs = Signatures(out / "signatures.json", not args.no_issues)
    if args.inherit_signatures:
        sigs.inherit(Path(args.inherit_signatures), load_play_records(Path(args.only_from)) if args.only_from else None)
    else:
        sigs.seed_from_poc(Path(args.poc_dir))

    if args.only_from:
        run_batch([(r, "play") for r in roms], out, args, git, total, "rerun", sigs, tput)
        records = load_play_records(out)
        sigs.retry_unfiled(records)
        closed = close_fixed(sigs, git["commit"], prev_commit, {r["rom_id"] for r in roms}, records, not args.close_fixed)
        reel.write_private(out / "closed.json", json.dumps(closed, indent=2))
        progress = refresh_views(out, total, "done", sigs, tput)
        reel.write_private(out / "done.json", json.dumps(progress, indent=2))
        print(f"[done] rerun {json.dumps(progress['results'])}; closed {[c['issue'] for c in closed if c['closed']]}; kept open {[(c['issue'], c['kept_open']) for c in closed if not c['closed']]}", flush=True)
        return

    c_roms = [r for r in roms if r["selected_as"] == "C"]
    run_batch([(r, "play") for r in c_roms], out, args, git, total, "stage-C", sigs, tput)
    survivors = [r for r in c_roms if (rec := load_play_records(out).get(r["rom_id"])) and result_class(rec) == "survived"]
    run_batch([(r, "attract") for r in survivors], out, args, git, total, "stage-C-attract", sigs, tput)
    progress = refresh_views(out, total, "stage-C-done", sigs, tput)
    reel.write_private(out / "stageC-done.json", json.dumps(progress, indent=2))
    print("[stage-C-done] " + json.dumps(progress["results"]), flush=True)

    run_batch([(r, "play") for r in roms if r["selected_as"] == "B"], out, args, git, total, "stage-B", sigs, tput)

    sigs.retry_unfiled(load_play_records(out))
    progress = refresh_views(out, total, "done", sigs, tput)
    reel.write_private(out / "done.json", json.dumps(progress, indent=2))
    print("[done] " + json.dumps(progress["results"]), flush=True)


if __name__ == "__main__":
    main()
