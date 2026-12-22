#!/usr/bin/env python3
"""fn64 corpus ledger: one store of every ROM's stage status and failure
signature at every fn64 sha measured, plus a static dashboard.

Lanes call `record` after every corpus run:

    ledger.py record --kind sweep-60f --sha <fn64 sha> results.jsonl

Queries:

    ledger.py diff <shaA|#run> <shaB|#run> [--kind K] [--list]
    ledger.py sig <issue number | signature text>
    ledger.py rom <sha prefix | title text>
    ledger.py funnel

The store, dashboard and regression log live under
~/.local/state/pm/fn64-corpus-ledger/ (override: FN64_LEDGER_DIR). Nothing
here holds a ROM title, hash or path; those come from the private index.
"""
from __future__ import annotations

import argparse
import fcntl
import functools
import hashlib
import json
import os
import re
import socket
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

TOOL_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(TOOL_DIR))

import normalize  # noqa: E402
import romkey  # noqa: E402
import signature  # noqa: E402
import store  # noqa: E402
import views  # noqa: E402

# A copy of the tool outside git (the nightly runs one exported at its sha) names the clone.
REPO = Path(os.environ.get("FN64_LEDGER_REPO") or TOOL_DIR.parent.parent)
PM_STATE = Path.home() / ".local/state/pm"
DEFAULT_INDEX = PM_STATE / "fn64-corpus-audit/wave2/authorized-index-usa-full.json"
DEFAULT_SUMMARY = PM_STATE / "fn64-corpus-audit/wave2/latest-summary.json"
DEFAULT_COHORT_DIR = PM_STATE / "fn64-corpus-audit/cohort"
OWNERS = TOOL_DIR / "owners.json"
LEGACY = TOOL_DIR / "legacy-sources.json"


class LedgerError(Exception):
    pass


class StageASummaryPending(LedgerError):
    """The board is available but the cold reference cannot be published yet."""


def now_iso() -> str:
    return datetime.now(timezone.utc).replace(microsecond=0).isoformat()


def ledger_dir(args) -> Path:
    return Path(args.dir or os.environ.get("FN64_LEDGER_DIR") or store.DEFAULT_DIR)


def load_index(path: Path) -> list[dict]:
    if not path.is_file():
        raise LedgerError(f"ROM index not found: {path} (pass --index)")
    return json.loads(path.read_text(encoding="utf-8"))["entries"]


def known_roms(conn, index: list[dict]) -> set[str]:
    """What a row may name: an index key, or the normalized key an index key aliases to."""
    keys = {e["sha256"] for e in index}
    return keys | {r[1] for r in conn.execute("SELECT raw_sha256, rom_key FROM rom_alias") if r[0] in keys}


def warn_unaliased(conn, index: list[dict]) -> None:
    have = {r[0] for r in conn.execute("SELECT raw_sha256 FROM rom_alias")}
    missing = sum(e["sha256"] not in have for e in index)
    if missing:
        print(f"WARNING: {missing} index ROMs have no normalized key yet; byte-order twins count twice "
              f"until you run `ledger.py alias --compute`", file=sys.stderr)


# --- git -------------------------------------------------------------------

GIT_TIMEOUT_S = 120


def git(*argv: str) -> str | None:
    try:
        proc = subprocess.run(["git", "-C", str(REPO), *argv], capture_output=True, text=True, timeout=GIT_TIMEOUT_S)
    except subprocess.TimeoutExpired:
        return None
    return proc.stdout.strip() if proc.returncode == 0 else None


def resolve_sha(prefix: str) -> tuple[str, int]:
    full = git("rev-parse", "--verify", "--quiet", f"{prefix}^{{commit}}")
    if not full:
        raise LedgerError(f"fn64 sha {prefix!r} is not a commit in {REPO}; fetch it there and record again")
    return full, int(git("show", "-s", "--format=%ct", full) or 0)


# The ref a candidate's base is read from: the main commit its tree was built on.
MAIN_REFS = ("origin/main", "main")


@functools.cache
def contains(change: str, sha: str | None) -> bool | None:
    """Is `change` in `sha`'s history? None when git cannot tell (no sha, or one
    this clone lacks)."""
    if not sha:
        return None
    try:
        rc = subprocess.run(["git", "-C", str(REPO), "merge-base", "--is-ancestor", change, sha],
                            capture_output=True, timeout=GIT_TIMEOUT_S).returncode
    except subprocess.TimeoutExpired:
        return None
    return {0: True, 1: False}.get(rc)


ISSUE_IN_SUBJECT = re.compile(r"#(\d+)(?!\d)")


def issue_landings() -> dict[int, str]:
    """Issue number -> the newest main commit whose subject names it (`(#279)`). Bodies are not read:
    evidence text cites issues a commit does not change."""
    ref = next((r for r in MAIN_REFS if git("rev-parse", "--verify", "--quiet", r)), None)
    log = git("log", "--format=%H%x09%s", ref) if ref else None
    out: dict[int, str] = {}
    for line in (log or "").splitlines():
        sha, _, subject = line.partition("\t")
        for n in ISSUE_IN_SUBJECT.findall(subject):
            out.setdefault(int(n), sha)
    return out


def candidate_base(sha: str | None) -> str | None:
    for ref in MAIN_REFS:
        if sha and (base := git("merge-base", sha, ref)):
            return base
    return None


# --- owners and issues -------------------------------------------------------

def owner_rules() -> list[tuple[re.Pattern, str]]:
    data = json.loads(OWNERS.read_text(encoding="utf-8"))
    return [(re.compile(r["match"]), r["lane"]) for r in data["rules"]]


def owner_for(signature: str, rules) -> str | None:
    return next((lane for pat, lane in rules if pat.search(signature)), None)


def read_reel_issues(snap: normalize.Snapshot) -> dict[str, int]:
    """Issue numbers from a reel pass's signatures.json, validated before
    anything is written."""
    if not snap.has("signatures.json"):
        return {}
    try:
        data = snap.json("signatures.json")
        raw = {sig: entry.get("issue") for sig, entry in data.items()}
    except (normalize.SourceError, AttributeError) as err:
        raise LedgerError(f"{snap.root}/signatures.json: unreadable ({err}); fix it before recording") from err
    bad = sorted(repr(i) for i in raw.values()
                 if i is not None and (isinstance(i, bool) or not isinstance(i, int) or not 0 < i < store.MAX_ISSUE))
    if bad:
        raise LedgerError(f"{snap.root}/signatures.json: issue {bad[0]} is not a GitHub issue number")
    return {sig: i for sig, i in raw.items() if i is not None}


PREFIX_SOURCE = "prefix-of-filed"
LINE_FREE_SOURCE = "line-free-of-filed"


def link_issue_prefixes(conn) -> None:
    """A probe that truncates panic messages yields a prefix of the reel's
    signature, and reel passes from f99d143d on key a crash without its line
    (signature.line_free). A ledger signature shares an issue number only when
    exactly one filed signature, at its site or its line-free site, carries
    the same message or one it is a prefix of. A combiner refusal split by its
    selector (signature.selector_signature) matches by its unsplit message, so
    each split keeps the filed issue until one is filed for it. Inferred links are recomputed
    from filed ones each time (inside the caller's write_txn), so they never
    seed further links, drop out when a second filed signature matches, and
    never overwrite a filed or manual issue."""
    conn.execute("UPDATE signature_meta SET issue=NULL WHERE source IN (?, ?)", (PREFIX_SOURCE, LINE_FREE_SOURCE))
    filed = [(r["signature"], r["issue"]) for r in conn.execute("SELECT signature, issue FROM signature_meta WHERE issue IS NOT NULL").fetchall()]
    by_site: dict[str, list[tuple[str, str, int]]] = {}
    for sig, issue in filed:
        if " | " in sig:
            site, msg = sig.split(" | ", 1)
            # A selector's own filing names only that selector, so it seeds no prefix links.
            if signature.without_selector(msg) == msg:
                by_site.setdefault(site, []).append((sig, msg, issue))
    known = {s for s, _ in filed}
    for (sig,) in conn.execute("SELECT signature FROM results WHERE signature_class='panic' UNION SELECT signature FROM resign").fetchall():
        if sig in known or " | " not in sig:
            continue
        site, msg = sig.split(" | ", 1)
        free_site = signature.line_free(sig).split(" | ", 1)[0]
        msg = signature.without_selector(msg)
        hits = [(issue, PREFIX_SOURCE) for _, fmsg, issue in by_site.get(site, []) if msg and fmsg.startswith(msg)]
        if free_site != site:
            hits += [(issue, LINE_FREE_SOURCE) for _, fmsg, issue in by_site.get(free_site, []) if msg and fmsg.startswith(msg)]
        if len(hits) == 1:
            store.set_signature_meta(conn, sig, hits[0][0], None, hits[0][1])


def state_of(conn, index: list[dict]) -> views.State:
    return views.load_state(conn, [e["sha256"] for e in index])


def state_with_owners(conn, index: list[dict]) -> views.State:
    state = state_of(conn, index)
    rules = owner_rules()
    sigs = {row["signature"] for res in state.results.values() for row in res.values() if row["signature"]}
    for sig in sigs:
        meta = state.sig_meta.setdefault(sig, {"signature": sig, "issue": None, "owner_lane": None, "source": "rules"})
        if not meta.get("owner_lane"):
            meta["owner_lane"] = owner_for(sig, rules)
    return state


# --- record ----------------------------------------------------------------------

def attribute_index_rows(conn, results: list, index_rows: frozenset[str]) -> None:
    """Fix, for a result written under a ROM key that is not an index entry,
    the index row it counts as: the lowest index row whose alias is that key,
    among the aliases recorded now. Stored with the result, so aliases added
    later never move it. Runs inside the caller's write_txn."""
    preimages: dict[str, list[str]] = {}
    for raw, key in conn.execute("SELECT raw_sha256, rom_key FROM rom_alias"):
        if raw in index_rows:
            preimages.setdefault(key, []).append(raw)
    for r in results:
        if r.rom_sha256 not in index_rows:
            rows = preimages.get(r.rom_sha256)
            if not rows:
                raise LedgerError(f"ROM {r.rom_sha256[:12]} is neither an index row nor the key of one")
            r.index_row = min(rows)


def iso_of_ns(ns: int) -> str:
    """Microsecond UTC time: whole seconds would tie runs written in one second."""
    secs, rem = divmod(ns, 1_000_000_000)
    return datetime.fromtimestamp(secs, timezone.utc).replace(microsecond=rem // 1000).isoformat()


def started_at_of(path: Path) -> str:
    if path.is_file() and path.name == "verdicts.json":
        path = path.parent
    target = path / "verdicts.json" if (path / "verdicts.json").is_file() else path
    return iso_of_ns(target.stat().st_mtime_ns)


def parse_started(text: str) -> str:
    """An ISO-8601 time with a zone, normalized to UTC; refused before anything is written."""
    if not text.strip():
        raise LedgerError("--started-at is empty; omit it to use the source's mtime")
    try:
        t = datetime.fromisoformat(text)
    except ValueError:
        raise LedgerError(f"--started-at {text!r} is not an ISO-8601 time") from None
    if t.tzinfo is None:
        raise LedgerError(f"--started-at {text!r} needs a zone (e.g. +00:00)")
    return t.astimezone(timezone.utc).isoformat()


def record_run(conn, *, source: Path, kind: str, sha: str | None, confidence: str, scope: str, label: str,
               knobs: str | None, owner_lane: str | None, host: str | None, started_at: str | None,
               sha_note: str | None, resolver, display_source: str, index_rows: frozenset[str],
               build: dict | None = None) -> int:
    snap = normalize.Snapshot.read(source, kind)
    results, recorded_commits = normalize.load_source(snap, kind, resolver)
    build = dict(build or {})
    per_rom = normalize.source_policies(snap, kind)
    if per_rom is not None:
        named = set(per_rom.values()) - {None}
        if len(named) > 1:
            raise LedgerError(f"{source} mixes {len(named)} input policies; record each policy's ROMs separately")
        if named and build.get("policy") not in (None, *named):
            raise LedgerError(f"--policy {build['policy']} disagrees with the policy the source records ({next(iter(named))[:12]})")
        if build.get("policy") is None and named and None not in per_rom.values():
            build["policy"] = next(iter(named))
        # A policy some measured ROMs do not record stays unknown unless --policy names it.
    reel_issues = read_reel_issues(snap) if kind == "reel" else {}
    started = parse_started(started_at) if started_at is not None else iso_of_ns(snap.mtime_ns)
    full, commit_time = (None, None)
    if sha:
        full, commit_time = resolve_sha(sha)
    if None in recorded_commits and len(recorded_commits) > 1:
        raise LedgerError(f"{source}: some records name no fn64 commit; a run is one commit, so fix or split the source")
    recorded_commits = recorded_commits - {None}
    if recorded_commits:
        if len(recorded_commits) > 1:
            raise LedgerError(f"{source} mixes fn64 commits: {sorted(c[:10] for c in recorded_commits)}")
        rec = next(iter(recorded_commits))
        if full and rec != full:
            raise LedgerError(f"--sha {sha} disagrees with the commit the source records ({rec[:10]})")
        if not full:
            full, commit_time = resolve_sha(rec)
            confidence = "recorded"
    if full is None and confidence != "unknown":
        raise LedgerError(f"{source} names no fn64 commit; pass --sha")
    run = store.Run(
        fn64_sha=full, sha_confidence=confidence if full else "unknown", kind=kind, scope=scope, label=label,
        source_file=display_source, source_digest=snap.digest(), recorded_at=now_iso(), sha_note=sha_note,
        knobs=knobs, host=host, started_at=started, owner_lane=owner_lane, commit_time=commit_time, **build,
    )
    # One transaction: a run never lands without its issue links, so a failure
    # leaves nothing behind and the same source can be recorded again.
    with store.write_txn(conn):
        attribute_index_rows(conn, results, index_rows)
        run_id = store.insert_run(conn, run, results)
        for sig, issue in reel_issues.items():
            store.set_signature_meta(conn, sig, issue, None, f"reel:{source.name}")
        link_issue_prefixes(conn)
    return run_id


def alert(conn, ldir: Path, run_id: int, index: list[dict], write: bool, base: str | None = None,
          withdrawn: frozenset = frozenset()) -> list[dict]:
    """`base` is a candidate run's main commit; None reads it from git. Keys in
    `withdrawn` (run_id, rom, regression) were retracted by hand and are left out."""
    state = state_of(conn, index)
    titles = views.key_titles(state, index)
    run = state.run(run_id)
    if run["scope"] != "main":
        base = base or candidate_base(run["fn64_sha"])
        at_base = [r["run_id"] for r in state.runs if r["kind"] == run["kind"] and r["scope"] == "main" and base and r["fn64_sha"] == base]
        if not base:
            print(f"candidate run #{run_id}: its main base is unknown (not a commit in {REPO}?); no regression check")
        elif not at_base:
            print(f"candidate run #{run_id}: no main {run['kind']} run at its base {base[:10]}; no regression check")
        else:
            print(f"candidate run #{run_id}: compared with main {run['kind']} run(s) at its base {base[:10]}: "
                  + ", ".join(f"#{r}" for r in at_base))
    crossed: list[dict] = []
    regs = views.regressions_vs_previous(state, run_id, base, contains=contains, held=crossed)
    for r in crossed:
        if "gate_input" in r:
            print(f"gate input changed, not compared: {r['rom'][:12]} {r['regression']} (run #{r['prev_run_id']} "
                  f"{r['gate_input'][0]} -> #{r['run_id']} {r['gate_input'][1]})")
            continue
        b = r["boundary"]
        print(f"input boundary, not compared: {r['rom'][:12]} {r['regression']} (run #{r['prev_run_id']} -> "
              f"#{r['run_id']} straddle {b['change'][:9]} (#{b['issue']}): {b['why']})")
    held = [r for r in regs if (r["run_id"], r["rom"], r["regression"]) in withdrawn]
    regs = [r for r in regs if r not in held]
    for r in held:
        print(f"withdrawn by hand, not logged again: {r['rom'][:12]} {r['regression']}")
    if run["kind"] in views.EARLY_WARNING_KINDS:
        # Short of the canonical horizon: a drop here is a warning to confirm
        # at 600 fields, never a regression, so it goes to its own log.
        for r in regs:
            print(f"EARLY WARNING {r['rom'][:12]} {r['regression']} (run #{r['prev_run_id']} -> #{r['run_id']}, "
                  f"{run['kind']}; not a regression until census-600f shows it); now: {r['signature'] or 'no signature'}")
            if write:
                store.append_private(ldir / "early-warnings.jsonl", json.dumps({**r, "detected_at": now_iso()}, sort_keys=True))
        return []
    for r in regs:
        line = (f"REGRESSION {r['rom'][:12]} {titles.get(r['rom'], '')!s:.40} {r['regression']} "
                f"(run #{r['prev_run_id']} @{(r['prev_fn64_sha'] or '?')[:8]} -> #{r['run_id']} @{(r['fn64_sha'] or '?')[:8]}); "
                f"now: {r['signature'] or 'no signature'}")
        print(line)
        if write:
            store.append_private(ldir / "regressions.jsonl", json.dumps({**r, "detected_at": now_iso()}, sort_keys=True))
    return regs


# Fields the ledger owns in latest-summary.json, on the basis each already
# had: stage_a_passed/total, stage_b_live_vi and the Stage C counts count index
# rows, and stage_a_distinct's passed/total count distinct ROMs. Stage C reads
# census-600f, the canonical horizon (it was a lane's union over named
# sweeps). stage_d_* (Lead 2C), stage_c_audio, the headline and every other
# field stay with the lanes that write them.
SUMMARY_OWNED = ("stage_a_passed", "stage_a_total", "stage_a_distinct.passed", "stage_a_distinct.total",
                 "stage_a_distinct.note", "stage_b_live_vi", "stage_c_rendered_gfx", "stage_c_nonuniform",
                 "stage_c_definition")
STAGE_C_DEFINITION = ("latest main-scope census-600f result per index row (600 fields is the canonical horizon): "
                      "rendered_gfx = gfx_tasks > 0 or a raw-kick gfx start; nonuniform = ever presented a non-uniform "
                      "image; sweep-60f is an early-warning column only (ledger.rows.*_60f)")
# Pass counts the ledger never lowers on its own: a drop means a lane's
# evidence is not recorded yet (record it first) or a real regression
# (pass --allow-drop once it is understood).
SUMMARY_NO_DROP = ("stage_a_passed", "stage_a_distinct.passed", "stage_b_live_vi")


def summary_target(args) -> Path | None:
    """latest-summary.json to keep in step: --summary, else the audit's file but
    only for the default ledger, so a scratch or test ledger never writes it."""
    if getattr(args, "no_summary", False):
        return None
    if getattr(args, "summary", None):
        return Path(args.summary)
    if ledger_dir(args) == store.DEFAULT_DIR and DEFAULT_SUMMARY.is_file():
        return DEFAULT_SUMMARY
    return None


def _field(data: dict, dotted: str):
    for part in dotted.split("."):
        data = data.get(part) if isinstance(data, dict) else None
    return data


PANIC_HOOK_NOTE = "stage_b_panic_hook_note"


def distinct_note(board: dict) -> str:
    """Only numbers the ledger computes: a hand-kept split in this note went stale."""
    d, r = board["distinct"], board["rows"]
    prefix = f"{r['total']} index rows dedupe to " if r["total"] != d["total"] else ""
    return (f"{prefix}{d['total']} distinct ROMs by normalized-byte-order sha256 "
            "(written by ledger scoreboard)")


def owned_values(board: dict) -> dict:
    d, r = board["distinct"], board["rows"]
    values = {"stage_b_live_vi": r["stage_b_live_vi"],
              "stage_c_rendered_gfx": r["stage_c_rendered_gfx"], "stage_c_nonuniform": r["stage_c_nonuniform"],
              "stage_c_definition": STAGE_C_DEFINITION}
    if board["stage_a_reference"]["complete"]:
        values.update({"stage_a_passed": r["stage_a_passed"], "stage_a_total": r["total"],
                       "stage_a_distinct.passed": d["stage_a_passed"], "stage_a_distinct.total": d["total"],
                       "stage_a_distinct.note": distinct_note(board)})
    return values


def warn_if_stale(path: Path, board: dict) -> None:
    """`scoreboard` is the summary's one writer; every other command only says
    when the owned fields no longer match the ledger."""
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as err:
        print(f"WARNING: {path} unreadable ({err}); the ledger did not check it", file=sys.stderr)
        return
    stale = [f"{k} {_field(data, k)} -> {v}" for k, v in owned_values(board).items() if _field(data, k) != v]
    if stale:
        target = "" if path == DEFAULT_SUMMARY else f" --summary {path}"
        print(f"WARNING: {path.name} is stale ({', '.join(stale)}); "
              f"run `ledger.py{target} scoreboard` to update it", file=sys.stderr)


def stage_a_migration(data: dict, summary_bytes: bytes, board: dict, manifest: dict) -> dict:
    """Bind the one-time change of counting basis to independently reviewed snapshots."""
    reference = board["stage_a_reference"]
    if (not isinstance(manifest, dict)
            or set(manifest) != {"summary_sha256", "cold_fingerprint", "historical_audit"}
            or manifest["summary_sha256"] != hashlib.sha256(summary_bytes).hexdigest()
            or manifest["cold_fingerprint"] != reference["fingerprint"] or not reference["complete"]):
        raise LedgerError("Stage A migration needs the reviewed summary and complete cold reference fingerprints")
    audit = manifest["historical_audit"]
    fields = {"cold_rows", "assisted_rows", "stale_candidate_rows", "verified_cold_rows"}
    if (not isinstance(audit, dict) or set(audit) != fields
            or any(type(v) is not int or v < 0 for v in audit.values())
            or audit["cold_rows"] + audit["assisted_rows"] != data.get("stage_a_passed")
            or audit["verified_cold_rows"] + audit["stale_candidate_rows"] != audit["cold_rows"]):
        raise LedgerError("Stage A migration historical audit does not reconcile to the saved claim")
    if (board["rows"]["stage_a_passed"] < audit["verified_cold_rows"]
            or type(_field(data, "stage_a_distinct.passed")) is not int):
        raise LedgerError("Stage A migration requires the saved distinct claim and at least the verified cold row count")
    return {"saved_claim": {k: data[k] for k in ("stage_a_passed", "stage_a_total", "stage_a_distinct",
                                                  "stage_a_provenance", "headline", "status_summary") if k in data},
            "historical_audit": audit, "cold_reference": reference,
            "previous_ledger": {k: data["ledger"][k] for k in ("rows", "distinct", "headline", "generated_at", "runs")
                                if isinstance(data.get("ledger"), dict) and k in data["ledger"]},
            "cold_rows": board["rows"]["stage_a_passed"], "cold_distinct": board["distinct"]["stage_a_passed"]}


def update_summary(path: Path, board: dict, ldir: Path, generated_at: str, allow_drop: bool = False, migration: dict | None = None) -> None:
    """Rewrite only the fields the ledger owns; every other field, and any
    unknown key under "ledger", stays as the lanes wrote it. The first rewrite
    keeps the file it found beside the ledger. Refuses to lower a pass count
    unless allow_drop, and refuses to replace a file that changed meanwhile."""
    original = path.read_bytes()
    data = json.loads(original)
    d, r = board["distinct"], board["rows"]
    new = owned_values(board)
    ledger_block = data.get("ledger") if isinstance(data.get("ledger"), dict) else {}
    complete = board["stage_a_reference"]["complete"]
    established = ledger_block.get("stage_a_basis") == "cold-v1"
    has_old_claim = any(type(_field(data, k)) is int and _field(data, k) > 0 for k in SUMMARY_NO_DROP[:2])
    pending = None
    if not complete and (has_old_claim or established or migration is not None):
        pending = "Stage A summary requires complete cold coverage"
        if migration is not None:
            raise LedgerError(pending)
    if migration is not None:
        if established or not has_old_claim or allow_drop or "stage_a_migration" in ledger_block:
            raise LedgerError("Stage A migration is one-time and cannot be combined with --allow-drop")
        ledger_block = {**ledger_block, "stage_a_migration": stage_a_migration(data, original, board, migration)}
    elif has_old_claim and not established and complete:
        pending = "Stage A summary has a historical claim; use the reviewed one-time migration"
    guarded = ("stage_b_live_vi",) if migration is not None or pending else SUMMARY_NO_DROP
    drops = [f"{k} {_field(data, k)} -> {new[k]}" for k in guarded
             if k in new and isinstance(_field(data, k), int) and new[k] < _field(data, k)]
    if drops and not allow_drop:
        raise LedgerError("the ledger would lower " + ", ".join(drops) + " in " + str(path) +
                          "; record the evidence behind the current numbers first, or pass --allow-drop")
    if pending:
        raise StageASummaryPending(pending)
    first = not (isinstance(data.get("ledger"), dict) and data["ledger"].get("owned_fields"))
    backup = ldir / "latest-summary.before-ledger.json"
    if first and not backup.exists():
        store.write_private(backup, original.decode("utf-8"))
    for k, v in new.items():
        if "." in k:
            head, tail = k.split(".", 1)
            # The migration record retains the original nested claim.
            previous = data[head] if isinstance(data.get(head), dict) else {}
            data[head] = {**previous, tail: v}
        else:
            data[k] = v
    crashed = (f", {r['stage_b_crashed_after_boot']} of them booted and later crashed"
               if r["stage_b_crashed_after_boot"] else "")
    split = r["total"] != d["total"]
    cold = f"Cold Stage A {r['stage_a_passed']}/{r['total']}"
    if split:
        cold += f" rows, {d['stage_a_passed']}/{d['total']} distinct"
    if not complete:
        cold = "Cold Stage A coverage incomplete"
    unit = " rows" if split else ""
    headline = (f"{cold}. Stage B {r['stage_b_live_vi']}/{r['total']}{unit} vi_irqs>0{crashed} (latest main 60f). "
                f"Corpus ledger {generated_at}.")
    if r["stage_b_crashed_after_boot"] and PANIC_HOOK_NOTE not in ledger_block:
        # Written once, by the first scoreboard that counts panic-hook rows, so
        # the step in stage_b_live_vi it causes stays explained.
        ledger_block = {**ledger_block, PANIC_HOOK_NOTE: {
            "note": "B now counts ROMs that boot and later crash (measurement fix, not runtime progress)",
            "delta": f"+{r['stage_b_crashed_after_boot']} rows (+{d['stage_b_crashed_after_boot']} distinct) in stage_b_live_vi",
            "first_counted": generated_at}}
    if complete:
        ledger_block = {**ledger_block, "stage_a_basis": "cold-v1"}
    data["ledger"] = {**ledger_block, "stage_a_reference": board["stage_a_reference"], "generated_at": generated_at, "owned_fields": list(new), "headline": headline,
                      "basis": "rows = index rows; distinct = normalized-byte-order sha256",
                      "distinct": {k: v for k, v in d.items() if k != "runs"}, "rows": {k: v for k, v in r.items() if k != "runs"},
                      "definitions": board["definitions"], "runs": board["runs"], "doc": "docs/CORPUS-LEDGER.md#scoreboard"}
    # Lanes edit this file by hand and by script without a lock: re-read just
    # before replacing it, so an edit made meanwhile is refused, not reverted.
    # A write landing between this check and the replace is still possible.
    if path.read_bytes() != original:
        raise LedgerError(f"{path} changed while the scoreboard was computed; run `ledger.py scoreboard` again")
    store.write_private(path, json.dumps(data, indent=2) + "\n")


def render(conn, ldir: Path, index: list[dict], summary: Path | None = None, allow_drop: bool = False, strict: bool = False, migration: dict | None = None) -> Path:
    """Writes the summary's owned fields only when strict (`scoreboard`); otherwise warns if they are stale."""
    # Snapshot and write under one lock: two lanes recording at once otherwise
    # race, and the one holding the older snapshot can write last.
    out = ldir / "ledger.html"
    lock = os.open(ldir / ".render.lock", os.O_WRONLY | os.O_CREAT, 0o600)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        state = state_with_owners(conn, index)
        generated = now_iso()
        views.render_html(state, index, views.key_titles(state, index), out, generated)
        board = views.scoreboard(state, index)
        store.write_private(ldir / "scoreboard.json", json.dumps({"generated_at": generated, **board}, indent=2) + "\n")
        if summary is not None and strict:
            update_summary(summary, board, ldir, generated, allow_drop, migration)
        elif summary is not None:
            warn_if_stale(summary, board)
    finally:
        os.close(lock)
    return out


def build_args(args) -> dict:
    """--mode/--binary/--flags/--policy/--seed as Run fields; --binary takes the
    executable's path (hashed here) or its sha256."""
    binary = args.binary
    if binary is not None and not store.HEX64.fullmatch(binary):
        path = Path(binary)
        if not path.is_file():
            raise LedgerError(f"--binary {binary}: not a file or a sha256")
        h = hashlib.sha256()
        with path.open("rb") as f:
            while chunk := f.read(1 << 20):
                h.update(chunk)
        binary = h.hexdigest()
    identity = args.identity
    if identity is not None and not identity.lstrip().startswith("{"):
        identity = Path(identity).read_text()
    return {"exec_mode": args.mode, "binary_sha256": binary, "flags": args.flags, "policy": args.policy, "seed": args.seed,
            "identity": identity}


def cmd_record(args) -> None:
    ldir = ledger_dir(args)
    index = load_index(Path(args.index))
    conn = store.connect(ldir)
    src = Path(args.source).resolve()
    if args.sha is None and args.kind not in ("reel",):
        raise LedgerError("--sha is required (the fn64 commit the run measured)")
    if args.base and args.scope == "main":
        raise LedgerError("--base is for a candidate run; a main run is compared with the main run before it")
    if args.ab_arm and args.scope != "candidate":
        raise LedgerError("--ab-arm is for a candidate run: an arm never becomes the latest main result")
    if args.kind == "stage-d" and src.is_file():
        if src.name != "verdicts.json":
            raise LedgerError(f"a stage-d source is its output directory or that directory's verdicts.json, not {src.name}")
        src = src.parent
    build = build_args(args)
    if build["identity"] is not None and args.scope == "candidate":
        base = resolve_sha(args.base)[0] if args.base else candidate_base(resolve_sha(args.sha)[0])
        if store.parse_identity(build["identity"])["base"] != base:
            raise LedgerError(f"--identity base is not the candidate's main base {(base or 'unknown')[:10]}")
    run_id = record_run(
        conn, source=src, kind=args.kind, sha=args.sha, confidence="recorded", scope=args.scope,
        label=args.label or src.name, knobs=args.knobs, owner_lane=args.lane, host=args.host or socket.gethostname(),
        started_at=args.started_at, sha_note=None, resolver=normalize.make_resolver(known_roms(conn, index)),
        display_source=str(src).replace(str(Path.home()), "~"), index_rows=frozenset(e["sha256"] for e in index),
        build=build,
    )
    state = state_of(conn, index)
    run = state.run(run_id)
    print(f"recorded run #{run_id}: {run['kind']} @{run['fn64_sha'][:10]} {len(state.raw.results[run_id])} index rows, "
          f"{len(state.results[run_id])} distinct ROMs ({run['label']})")
    unknown = [c for c in ("exec_mode", "binary_sha256", "flags", "policy", "seed") if run[c] is None]
    print(f"build {run['build_key'][:12] if run['build_key'] else 'unknown'}, run key {run['run_key'][:12] if run['run_key'] else 'unknown'}"
          + (f" (not recorded: {', '.join(unknown)})" if unknown else "")
          + ("; results keyed" if run["run_key"] and run["identity"] else
             "; results unkeyed" + ("" if run["identity"] else " (no --identity)") + ", so never reused"))
    if args.ab_arm:
        # An A/B arm differs from main by its own flags: its drops are the A/B, not regressions.
        regs = []
        print(f"A/B arm: no regression check; `ledger.py diff` against the default run at {run['fn64_sha'][:10]} compares it")
    else:
        regs = alert(conn, ldir, run_id, index, write=True, base=resolve_sha(args.base)[0] if args.base else None)
    warn_unaliased(conn, index)
    print(f"{len(regs)} regression(s) vs the previous {args.kind} run" + (f"; logged to {ldir / 'regressions.jsonl'}" if regs else ""))
    if not args.no_html:
        print(f"dashboard: {render(conn, ldir, index, summary_target(args))}")


def cmd_reuse(args) -> None:
    """Which ROMs a run described by these options can take from main, and the
    rows to take; the rest it must run."""
    index = load_index(Path(args.index))
    conn = store.connect(ledger_dir(args))
    full = resolve_sha(args.sha)[0]
    try:
        probe = store.Run(fn64_sha=full, sha_confidence="recorded", kind=args.kind, scope="main", label="reuse",
                          source_file="", source_digest="", recorded_at="", **build_args(args))
    except ValueError as err:
        raise LedgerError(str(err)) from None
    if probe.run_key is None or probe.identity is None:
        missing = [c for c in ("exec_mode", "binary_sha256", "flags", "policy", "seed", "identity") if getattr(probe, c) is None]
        raise LedgerError(f"reuse needs a complete description; missing: {', '.join(missing)}")
    roms = [line.strip() for line in Path(args.roms).read_text().splitlines() if line.strip()] if args.roms \
        else sorted(e["sha256"] for e in index)
    keys = {rom: store.result_key(probe.run_key, probe.identity, rom) for rom in roms}
    try:
        found = views.reuse_lookup(state_of(conn, index), args.kind, keys)
    finally:
        conn.close()
    out = {"run_key": probe.run_key, "identity": json.loads(probe.identity),
           "reused": [{"rom": rom, **{"row": views.reused_row(run, row)}} for rom, (run, row) in sorted(found.items())],
           "missing": [rom for rom in roms if rom not in found]}
    if args.json:
        print(json.dumps(out, sort_keys=True))
        return
    print(f"run key {probe.run_key[:12]}: {len(found)} of {len(roms)} ROMs reusable from main"
          + (f" (runs {', '.join(sorted({f'#{r['run_id']}' for r, _ in found.values()}))})" if found else "")
          + f"; {len(out['missing'])} to run")


def cmd_ingest_legacy(args) -> None:
    ldir = ledger_dir(args)
    index = load_index(Path(args.index))
    root = Path(args.root)
    manifest = json.loads(LEGACY.read_text(encoding="utf-8"))
    idx_rows = normalize.read_jsonl(root / manifest["idx_map"])
    conn = store.connect(ldir)
    resolver = normalize.make_resolver(known_roms(conn, index), {r["idx"]: r["sha256"] for r in idx_rows})
    sources = []
    for s in manifest["sources"]:
        path = root / s["path"]
        if not path.exists():
            print(f"MISSING {s['path']}")
            continue
        sources.append((started_at_of(path), s, path))
    added = dup = 0
    # The stat here only orders the sources; each run's start time is its validated snapshot stamp.
    for _, s, path in sorted(sources, key=lambda t: t[0]):
        try:
            run_id = record_run(
                conn, source=path, kind=s["kind"], sha=s.get("sha"), confidence=s["confidence"], scope=s["scope"],
                label=s["label"], knobs=s.get("knobs"), owner_lane=s.get("lane"), host=None, started_at=None,
                sha_note=s.get("note"), resolver=resolver, display_source=s["path"],
                index_rows=frozenset(e["sha256"] for e in index),
            )
        except store.DuplicateRun as err:
            dup += 1
            print(f"skip {s['path']}: {err}")
            continue
        added += 1
        print(f"run #{run_id:3d} {s['kind']:12s} @{(s.get('sha') or '?'):10s} {s['confidence']:10s} {s['path']}")
    warn_unaliased(conn, index)
    print(f"{added} runs added, {dup} already present, {len(manifest['skipped'])} sources skipped by the manifest")
    print(f"dashboard: {render(conn, ldir, index, summary_target(args))}")


def cmd_render(args) -> None:
    ldir = ledger_dir(args)
    print(render(store.connect(ldir), ldir, load_index(Path(args.index)), summary_target(args)))


# --- queries -----------------------------------------------------------------------

def pick_runs(state: views.State, ref: str, kind: str | None) -> list:
    if ref.startswith("#"):
        return [state.run(int(ref[1:]))]
    hits = [r for r in state.runs if r["fn64_sha"] and r["fn64_sha"].startswith(ref.lower())]
    if kind:
        hits = [r for r in hits if r["kind"] == kind]
    if not hits:
        raise LedgerError(f"no run at fn64 sha {ref}" + (f" of kind {kind}" if kind else ""))
    return hits


def cmd_diff(args) -> None:
    conn = store.connect(ledger_dir(args))
    index = load_index(Path(args.index))
    state = state_of(conn, index)
    ra, rb = pick_runs(state, args.a, args.kind), pick_runs(state, args.b, args.kind)
    pairs = [(x, y) for x in ra for y in rb if x["kind"] == y["kind"]]
    if not pairs:
        raise LedgerError("the two shas share no run kind; pass #run ids")
    pref = [p for p in pairs if p[0]["scope"] == p[1]["scope"] == "main"] or pairs
    x, y = max(pref, key=lambda p: len(set(state.results[p[0]["run_id"]]) & set(state.results[p[1]["run_id"]])))
    titles = views.key_titles(state, index) if args.titles else {}
    common = set(state.results[x["run_id"]]) & set(state.results[y["run_id"]])
    rows_common = set(state.raw.results[x["run_id"]]) & set(state.raw.results[y["run_id"]])
    print(f"{views.run_name(x)}  ->  {views.run_name(y)}   ({len(common)} ROMs in both; {len(rows_common)} index rows)")
    by_rows = views.diff_runs(state.raw, x["run_id"], y["run_id"])
    for m, d in views.diff_runs(state, x["run_id"], y["run_id"]).items():
        flag = "  (down)" if d["down"] else ""
        r = by_rows.get(m)
        rows_note = f"   [rows: {r['a']} -> {r['b']} +{len(r['up'])}/-{len(r['down'])}]" if r and (r["a"], r["b"], len(r["up"]), len(r["down"])) != (d["a"], d["b"], len(d["up"]), len(d["down"])) else ""
        print(f"  {views.METRIC_LABEL[m]:30s} {d['a']:4d} -> {d['b']:4d}   +{len(d['up'])}/-{len(d['down'])}   (of {d['n']}){flag}{rows_note}")
        if args.list:
            for rom in d["down"]:
                print(f"      - {rom[:12]} {titles.get(rom, '')}")
            for rom in d["up"]:
                print(f"      + {rom[:12]} {titles.get(rom, '')}")
    regs = views.stage_regressions(state, x["run_id"], y["run_id"])
    print(f"  stage regressions (highest stage reached fell, or fewer fields at the same stage): {len(regs)}")
    for r in regs:
        print(f"      ! {r['rom'][:12]} {titles.get(r['rom'], '')} {r['regression']}")


def cmd_sig(args) -> None:
    conn = store.connect(ledger_dir(args))
    state = state_with_owners(conn, load_index(Path(args.index)))
    matrix = views.latest_matrix(state, [])
    table = views.signature_table(state, matrix)
    q = args.query.lstrip("#")
    if q.isdigit():
        rows = [e for e in table if e["issue"] == int(q)]
    else:
        rows = [e for e in table if q.lower() in e["signature"].lower()]
    for e in [{**e, "owner": state.sig_meta.get(e["signature"], {}).get("owner_lane")} for e in rows]:
        roms = sorted(rom for rom, c in matrix.items() if e["signature"] in (c["signature"], c["refusal"]))
        print(f"{e['signature']}\n  issue {('#' + str(e['issue'])) if e['issue'] else '-'}  owner {e['owner'] or '-'}  "
              f"ROMs at latest main {e['now']}  ever {e['ever']}  first @{(e['first'] or '?')[:8]} (run #{e['first_run']})  "
              f"last @{(e['last'] or '?')[:8]} (run #{e['last_run']})")
        if roms:
            print("  now: " + " ".join(r[:12] for r in roms))
    if not rows:
        print("no matching signature")


def cmd_rom(args) -> None:
    conn = store.connect(ledger_dir(args))
    index = load_index(Path(args.index))
    state = state_of(conn, index)
    titles = views.key_titles(state, index)
    q = args.query.lower()
    hits = sorted({state.key_of(e["sha256"]) for e in index
                   if e["sha256"].startswith(q) or state.key_of(e["sha256"]).startswith(q) or q in Path(e.get("path") or "").stem.lower()}
                  | {key for raw, key in state.aliases.items() if raw.startswith(q) and key in titles})
    if len(hits) != 1:
        raise LedgerError(f"{len(hits)} ROMs match {args.query!r}" + (": " + " ".join(h[:12] for h in hits[:20]) if hits else ""))
    rom = hits[0]
    files = sorted(e["sha256"] for e in index if state.key_of(e["sha256"]) == rom)
    print(f"{rom[:12]}  {titles[rom]}" + (f"  (index files: {' '.join(f[:12] for f in files)})" if files != [rom] else ""))
    for run in sorted(state.runs, key=lambda r: state.order[r["run_id"]]):
        row = state.results[run["run_id"]].get(rom)
        if row is None:
            continue
        marks = " ".join(f"{m}={'-' if (v := views.metric(row, m, run['kind'])) is None else ('Y' if v else 'n')}" for m in ("rc0", "A", "B", "C", "NU"))
        d = f" D={row['d_tier']}" if row["d_tier"] else ""
        cand = " [candidate]" if run["scope"] == "candidate" else ""
        cand += f" [as {row['rom_sha256'][:12]}]" if row["rom_sha256"] != rom else ""
        print(f"  #{run['run_id']:<3d} @{(run['fn64_sha'] or '?')[:8]} {run['kind']:12s} {marks}{d}  {row['signature'] or ''}  ({run['label']}{cand})")


def impact_queue(conn, index: list[dict], cohort_dir: Path | None) -> dict:
    import impact

    state = state_with_owners(conn, index)
    rules = owner_rules()
    cohorts = impact.read_cohorts(cohort_dir) if cohort_dir else []
    doc = impact.build(state, views.index_keys(state, index), lambda sig: owner_for(sig, rules), cohorts)
    landed = issue_landings()
    return {"generated_at": now_iso(), **impact.freshness(doc, landed.get, contains)}


def cmd_impact(args) -> None:
    """One ranked list of failure signatures for every lane: weighted reach, owner, status."""
    conn = store.connect(ledger_dir(args))
    doc = impact_queue(conn, load_index(Path(args.index)), Path(args.cohort_dir) if args.cohort_dir else None)
    if args.out:
        store.write_private(Path(args.out), json.dumps(doc, indent=1, sort_keys=True))
    print("\n".join(__import__("impact").top_lines(doc, args.top)))
    if args.out:
        print(f"impact queue: {args.out}")


def cmd_funnel(args) -> None:
    conn = store.connect(ledger_dir(args))
    index = load_index(Path(args.index))
    state = state_of(conn, index)
    funnel = views.funnel_both(state, index)
    total = len(views.index_keys(state, index))
    split = total != len(index)
    suffix = f", then [index rows (of {len(index)})]" if split else ""
    print(f"distinct ROMs (of {total}){suffix}")
    columns = "   [rows: A    B    C   NU D1+ D2]" if split else ""
    print(f"{'fn64 sha':10s} {'A':>4s} {'B':>4s} {'C':>4s} {'NU':>4s} {'D1+':>4s} {'D2':>3s}{columns}  last run")
    for f in funnel:
        r = f["rows"]
        counts = (f"   [      {r['A']:3d} {r['B']:4d} {r['C']:4d} {r['NU']:4d} {r['D1']:3d} {r['D2']:2d}]"
                  if split else "")
        print(f"{(f['sha'] or '?')[:8]:10s} {f['A']:4d} {f['B']:4d} {f['C']:4d} {f['NU']:4d} {f['D1']:4d} {f['D2']:3d}"
              f"{counts}  #{f['run_id']} {f['kind']} {f['label']}")
    warn_unaliased(conn, index)


def cmd_annotate(args) -> None:
    conn = store.connect(ledger_dir(args))
    known = conn.execute("SELECT 1 FROM results WHERE signature=? UNION ALL SELECT 1 FROM resign WHERE signature=? LIMIT 1",
                         (args.signature, args.signature)).fetchone()
    if not known:
        raise LedgerError("no result carries that exact signature (copy it from `ledger sig`)")
    try:
        with store.write_txn(conn):
            if args.cmd == "issue":
                store.set_signature_meta(conn, args.signature, int(args.value.lstrip("#")), None, "manual")
            else:
                store.set_signature_meta(conn, args.signature, None, args.value, "manual")
            link_issue_prefixes(conn)
    except ValueError as err:
        raise LedgerError(str(err)) from err
    print("ok")


_WIRE_OPCODE = re.compile(r"wire opcode 0x[0-9a-fA-F]+: ")


def resigns_from_reasons(conn, run_id: int, path: Path) -> list[tuple[int, str, str, str]]:
    """A lane's per-ROM reasons for one run whose stored rows were cut before
    them: lines of `<ROM sha256 prefix> <text>`, the text holding the refusal
    after its raw-DPC location (`... wire opcode 0x..: <detail>`, or the
    detail alone)."""
    rows = {r["rom_sha256"]: r["signature"] for r in conn.execute("SELECT rom_sha256, signature FROM results WHERE run_id=?", (run_id,))}
    if not rows:
        raise LedgerError(f"run #{run_id} holds no results")
    out = []
    for n, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if not line.strip():
            continue
        prefix, _, text = line.strip().partition(" ")
        hits = [rom for rom in rows if len(prefix) >= 12 and rom.startswith(prefix.lower())]
        if len(hits) != 1:
            raise LedgerError(f"{path.name}:{n}: {prefix[:12]} names {len(hits)} ROMs of run #{run_id}, not one")
        m = _WIRE_OPCODE.search(text)
        detail = (text[m.end():] if m else text).strip()
        new = signature.command_signature(rows[hits[0]], [], detail)
        if not detail or new == rows[hits[0]]:
            raise LedgerError(f"{path.name}:{n}: no reason, or run #{run_id}'s row for {prefix[:12]} carries no raw-DPC location")
        out.append((run_id, hits[0], new, f"reasons:{path.name}"))
    return out


def cmd_resign(args) -> None:
    """Re-sign stored results the signing rule now reads differently: from
    each row's own stored text, or for one run from a lane's reasons file.
    Appends to `resign`; a result whose latest signature already matches is
    left alone."""
    conn = store.connect(ledger_dir(args))
    index = load_index(Path(args.index))
    current = {(r["run_id"], r["rom_sha256"]): r["signature"]
               for r in conn.execute("SELECT run_id, rom_sha256, signature FROM resign ORDER BY resign_id")}
    if args.reasons:
        if args.run is None:
            raise LedgerError("--reasons needs --run")
        todo = resigns_from_reasons(conn, args.run, Path(args.reasons))
    else:
        todo = []
        for r in conn.execute("SELECT run_id, rom_sha256, signature, raw FROM results WHERE signature_class='panic'"):
            raw = json.loads(r["raw"]) if r["raw"] else None
            texts = list(normalize.strings(raw))
            selector = raw.get(normalize.COMBINER_SELECTOR) if isinstance(raw, dict) else None
            new = signature.unsupported_instruction_signature("\n".join(texts)) \
                or signature.selector_signature(signature.command_signature(r["signature"], texts), texts, selector)
            # Stored text cut before the reason never undoes a reason a lane supplied.
            unknown = new.endswith(signature.REASON_UNKNOWN) and (r["run_id"], r["rom_sha256"]) in current
            if new != r["signature"] and not unknown:
                todo.append((r["run_id"], r["rom_sha256"], new, "stored-text"))
        # Before pm 9d3c654a, build-slot's exit 128 meant a child killed by an unnamed signal. A row
        # whose own panic hook exited 128 keeps exit:128, and an earlier re-sign that missed it is undone.
        # Historical Stage D exit crashes (rc=None, signature_class='exit') also re-sign from raw crash text.
        for r in conn.execute("SELECT run_id, rom_sha256, signature, rc, raw FROM results WHERE signature_class IN ('exit', 'signal')"):
            raw = json.loads(r["raw"]) if r["raw"] else {}
            raw = raw if isinstance(raw, dict) else {}
            if r["rc"] is not None and r["signature"].startswith("exit:"):
                name = raw.get("signal") if isinstance(raw.get("signal"), str) else normalize.build_slot_signal_from_row(raw, r["rc"])
                new = signature.signal_signature(r["rc"], name, panicked=normalize.panicked_without_site(raw))
                todo.append((r["run_id"], r["rom_sha256"], new, "stored-rc"))
            elif r["rc"] is None and isinstance(raw.get("crash"), dict):
                crash = raw["crash"]
                loc = crash.get("site") or crash.get("location") or ""
                if exit_sig := signature.exit_crash_signature(loc, normalize.strings(crash)):
                    todo.append((r["run_id"], r["rom_sha256"], exit_sig, "stored-text"))
    stored = {(r["run_id"], r["rom_sha256"]): r["signature"] for r in conn.execute("SELECT run_id, rom_sha256, signature FROM results")}
    todo = [t for t in todo if current.get(t[:2], stored[t[:2]]) != t[2]]
    with store.write_txn(conn):
        store.add_resigns(conn, todo, now_iso())
        link_issue_prefixes(conn)
    print(f"{len(todo)} results re-signed")
    print(f"dashboard: {render(conn, ledger_dir(args), index, summary_target(args))}")


def cmd_rekind(args) -> None:
    """Give a stored run the kind it should have been recorded under. Appends
    to `rekind`; retracts the regressions record logged for the run under its
    old kind and logs any it shows under the new one."""
    ldir = ledger_dir(args)
    conn = store.connect(ldir)
    index = load_index(Path(args.index))
    if not args.reason.strip():
        raise LedgerError("--reason must say why the recorded kind was wrong")
    try:
        old = state_of(conn, index).run(args.run)["kind"]
    except StopIteration:
        raise LedgerError(f"no run #{args.run}") from None
    if old == args.kind:
        raise LedgerError(f"run #{args.run} is already {old}")
    with store.write_txn(conn):
        store.add_rekind(conn, args.run, args.kind, args.reason.strip(), now_iso())
    retracted, regs = recheck_regressions(conn, ldir, args.run, index, f"run #{args.run} re-kinded {old} -> {args.kind}: {args.reason.strip()}")
    print(f"run #{args.run}: {old} -> {args.kind}; {retracted} logged regression(s) retracted")
    print(f"{len(regs)} regression(s) vs the previous {args.kind} run")
    print(f"dashboard: {render(conn, ldir, index, summary_target(args))}")


def cmd_rescope(args) -> None:
    """Give stored runs the scope they should have been recorded under (a lane's
    sweep at an old commit recorded as main). Appends to `rescope`; brings each
    run's logged regressions in line with its new scope."""
    ldir = ledger_dir(args)
    conn = store.connect(ldir)
    index = load_index(Path(args.index))
    reason = args.reason.strip()
    if not reason:
        raise LedgerError("--reason must say why the recorded scope was wrong")
    state = state_of(conn, index)
    known = {r["run_id"]: r for r in state.runs}
    if missing := [n for n in args.run if n not in known]:
        raise LedgerError(f"no run #{missing[0]}")
    if same := [n for n in args.run if known[n]["scope"] == args.scope]:
        raise LedgerError(f"run #{same[0]} is already {args.scope}")
    with store.write_txn(conn):
        for n in args.run:
            store.add_rescope(conn, n, args.scope, reason, now_iso())
    for n in args.run:
        # A candidate's base is the main commit it measured: the run's own sha was on main.
        base = known[n]["fn64_sha"] if args.scope == "candidate" else None
        retracted, regs = recheck_regressions(conn, ldir, n, index, f"run #{n} re-scoped {known[n]['scope']} -> {args.scope}: {reason}", base=base)
        print(f"run #{n}: {known[n]['scope']} -> {args.scope}; {retracted} logged regression(s) retracted, {len(regs)} now")
    print(f"dashboard: {render(conn, ldir, index, summary_target(args))}")


def logged_regressions(log: Path, manual: set | None = None) -> dict[tuple[int, str, str], dict]:
    """Regressions logged and not retracted since, keyed (run_id, rom, regression).
    `manual`, if given, receives the keys whose latest line is a retraction made
    by hand (`ledger retract`)."""
    live: dict[tuple[int, str, str], dict] = {}
    by_hand: set[tuple[int, str, str]] = set()
    for line in log.read_text().splitlines() if log.exists() else []:
        r = json.loads(line)
        key = (r["run_id"], r["rom"], r["regression"])
        if "retracted" in r:
            live.pop(key, None)
            (by_hand.add if r.get("manual") else by_hand.discard)(key)
        else:
            live[key] = r
            by_hand.discard(key)
    if manual is not None:
        manual |= by_hand
    return live


def recheck_regressions(conn, ldir: Path, run_id: int, index: list[dict], why: str,
                        base: str | None = None) -> tuple[int, list[dict]]:
    """Bring regressions.jsonl in line with what the current rule finds for
    `run_id`: retract each logged regression it no longer finds, and log the
    ones it finds that are not logged. Returns (retracted, current)."""
    log = ldir / "regressions.jsonl"
    by_hand: set[tuple[int, str, str]] = set()
    logged = {k: r for k, r in logged_regressions(log, by_hand).items() if k[0] == run_id}
    # A retraction made by hand outranks the rule: the stored rows it was
    # made against still read the same, so the rule would log it again.
    regs = alert(conn, ldir, run_id, index, write=False, base=base, withdrawn=frozenset(by_hand))
    now = {(r["run_id"], r["rom"], r["regression"]): r for r in regs}
    # A logged regression against another baseline than the rule now picks is
    # retracted and logged again, so each live line names its real baseline.
    stale = {k: r for k, r in logged.items() if k not in now or now[k]["prev_run_id"] != r.get("prev_run_id")}
    for r in stale.values():
        store.append_private(log, json.dumps({
            "rom": r["rom"], "run_id": r["run_id"], "regression": r["regression"], "rule": r.get("rule"),
            "prev_run_id": r.get("prev_run_id"), "retracted": why, "detected_at": now_iso()}, sort_keys=True))
    for k, r in now.items():
        if k not in logged or k in stale:
            store.append_private(log, json.dumps({**r, "detected_at": now_iso()}, sort_keys=True))
    return len(stale), regs


def cmd_retract(args) -> None:
    """Withdraw logged regressions the rule cannot see are wrong (the stored
    rows still read that way). `recheck` never logs them again."""
    ldir = ledger_dir(args)
    if not args.reason.strip():
        raise LedgerError("--reason must say why the regression is not one")
    prefix = args.rom.lower()
    if len(prefix) < 12 or not all(c in "0123456789abcdef" for c in prefix):
        raise LedgerError("--rom must be 12+ hex characters of the ROM's sha256")
    log = ldir / "regressions.jsonl"
    hits = [r for (run, rom, reg), r in logged_regressions(log).items()
            if run == args.run and rom.startswith(prefix) and args.regression in (None, reg)]
    if not hits:
        raise LedgerError(f"no logged, unretracted regression for run #{args.run} ROM {prefix}"
                          + (f" reading {args.regression!r}" if args.regression else ""))
    for r in hits:
        store.append_private(log, json.dumps({
            "rom": r["rom"], "run_id": r["run_id"], "regression": r["regression"], "rule": r.get("rule"),
            "prev_run_id": r.get("prev_run_id"), "retracted": args.reason.strip(), "manual": True,
            "detected_at": now_iso()}, sort_keys=True))
        print(f"retracted run #{r['run_id']} {r['rom'][:12]} {r['regression']}")


def cmd_recheck(args) -> None:
    """Re-run the regression rule for runs with logged regressions (or the
    runs named) and retract what it no longer finds."""
    ldir = ledger_dir(args)
    conn = store.connect(ldir)
    index = load_index(Path(args.index))
    if not args.reason.strip():
        raise LedgerError("--reason must say why the logged regressions are rechecked")
    runs = args.run or sorted({k[0] for k in logged_regressions(ldir / "regressions.jsonl")})
    base = resolve_sha(args.base)[0] if args.base else None
    if base and len(runs) != 1:
        raise LedgerError("--base names one candidate's base; pass it with exactly one --run")
    state = state_of(conn, index)
    for run_id in runs:
        try:
            state.run(run_id)
        except StopIteration:
            raise LedgerError(f"no run #{run_id}") from None
    for run_id in runs:
        retracted, regs = recheck_regressions(conn, ldir, run_id, index, f"recheck: {args.reason.strip()}", base)
        print(f"run #{run_id}: {retracted} logged regression(s) retracted, {len(regs)} found now")


def gate_inputs_from_file(conn, state, path: Path) -> list[tuple[int, str | None, str]]:
    """Lines of `<run_id> <ROM sha256 prefix, 12+ characters | *> <cold|capture>`."""
    out = []
    for n, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        parts = line.split()
        if len(parts) != 3 or not parts[0].isdigit():
            raise LedgerError(f"{path.name}:{n}: expected `<run_id> <ROM prefix | *> <cold|capture>`")
        run_id, target, value = int(parts[0]), parts[1].lower(), parts[2]
        if value not in store.GATE_INPUTS:
            raise LedgerError(f"{path.name}:{n}: {value!r} is not one of {', '.join(store.GATE_INPUTS)}")
        try:
            kind = state.run(run_id)["kind"]
        except StopIteration:
            raise LedgerError(f"{path.name}:{n}: no run #{run_id}") from None
        if kind != "aot-gate":
            raise LedgerError(f"{path.name}:{n}: run #{run_id} is {kind}, not aot-gate")
        stored = {r["rom_sha256"]: r["gate_input"] for r in conn.execute("SELECT rom_sha256, gate_input FROM results WHERE run_id=?", (run_id,))}
        if target == "*":
            roms = list(stored)
        else:
            if len(target) < 12 or not all(c in "0123456789abcdef" for c in target):
                raise LedgerError(f"{path.name}:{n}: ROM prefix must be 12+ hex characters or *")
            roms = [rom for rom in stored if rom.startswith(target)]
            if len(roms) != 1:
                raise LedgerError(f"{path.name}:{n}: {target} names {len(roms)} ROMs of run #{run_id}, not one")
        clash = [rom for rom in roms if stored[rom] not in (None, value)]
        if clash:
            raise LedgerError(f"{path.name}:{n}: run #{run_id} ROM {clash[0][:12]} recorded gate_input {stored[clash[0]]}, not {value}")
        out.append((run_id, None if target == "*" else roms[0], value))
    return out


def cmd_gate_input(args) -> None:
    """Attribute what stored aot-gate results compiled from, for runs recorded
    before gate rows carried gate_input. Appends to `gate_input_attr`."""
    conn = store.connect(ledger_dir(args))
    index = load_index(Path(args.index))
    path = Path(args.file)
    attrs = gate_inputs_from_file(conn, state_of(conn, index), path)
    current = {(r["run_id"], r["rom_sha256"]): r["gate_input"]
               for r in conn.execute("SELECT run_id, rom_sha256, gate_input FROM gate_input_attr ORDER BY attr_id")}
    todo = [a for a in attrs if current.get(a[:2]) != a[2]]
    with store.write_txn(conn):
        store.add_gate_inputs(conn, todo, f"file:{path.name}", now_iso())
    print(f"{len(todo)} attributions added ({len(attrs) - len(todo)} already held)")
    print(f"dashboard: {render(conn, ledger_dir(args), index, summary_target(args))}")


def cmd_alias(args) -> None:
    """Key ROMs by their normalized-byte-order sha256 (rom.rs). --compute hashes
    the index's ROM files; a map file (raw sha256 -> normalized sha256, as
    another lane writes it) is checked against what is already recorded."""
    conn = store.connect(ledger_dir(args))
    index = load_index(Path(args.index))
    if args.compute == bool(args.map):
        raise LedgerError("pass exactly one of --compute or a map file")
    if args.compute:
        have = {r[0] for r in conn.execute("SELECT raw_sha256 FROM rom_alias")}
        todo = [e for e in index if e["sha256"] not in have] if not args.recheck else list(index)
        mapping, orders, unreadable, stale = {}, {}, 0, 0
        for e in todo:
            try:
                key, order, raw = romkey.normalized_sha256(Path(e["path"]))
            except (OSError, romkey.RomKeyError):
                unreadable += 1
                continue
            if e["sha256"] not in (raw, key):
                stale += 1
                continue
            mapping[e["sha256"]] = key
            orders[order] = orders.get(order, 0) + 1
        if unreadable or stale:
            raise LedgerError(f"{unreadable} index ROMs could not be read or normalized and {stale} no longer match "
                              f"their index sha256 (on disk or normalized); nothing recorded")
        source = "computed:rom.rs byte order"
        print(f"hashed {len(todo)} index ROMs ({', '.join(f'{n} {o}' for o, n in sorted(orders.items()))})")
    else:
        data = json.loads(Path(args.map).read_text(encoding="utf-8"))
        mapping = data.get("map", data) if isinstance(data, dict) else None
        if not isinstance(mapping, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in mapping.items()):
            raise LedgerError(f"{args.map}: expected a JSON object of raw sha256 -> normalized sha256 (optionally under \"map\")")
        source = f"map:{Path(args.map).name}"
    try:
        added, agreed = store.add_aliases(conn, mapping, {e["sha256"] for e in index}, source, now_iso())
    except store.AliasConflict as err:
        raise LedgerError(str(err)) from err
    aliases = {r[0]: r[1] for r in conn.execute("SELECT raw_sha256, rom_key FROM rom_alias")}
    keys = {aliases.get(e["sha256"], e["sha256"]) for e in index}
    print(f"{added} aliases added, {agreed} already recorded; the index's {len(index)} rows are {len(keys)} distinct ROMs")
    warn_unaliased(conn, index)
    print(f"dashboard: {render(conn, ledger_dir(args), index, summary_target(args))}")


def cmd_chain(args) -> None:
    conn = store.connect(ledger_dir(args))
    index = load_index(Path(args.index))
    state = state_of(conn, index)
    full, _ = resolve_sha(args.sha)
    c = views.chain(state, full, views.index_keys(state, index), args.mode)
    if args.json:
        print(json.dumps({k: v for k, v in c.items() if k != "per_rom" or args.list}, indent=2, sort_keys=True))
        return
    print(f"same-build chain @{full[:10]}  mode {args.mode or 'any'}  ({c['roms']} distinct ROMs)")
    print("  every link comes from a run of exactly this commit; unmeasured = no such run holds the ROM")
    labels = {"A": "A  gate pass", "image": "+ image (B, C, NU)", "D0": "+ D0 survived", "D1": "+ D1 input-responsive", "D2": "+ D2 sustained play"}
    print(f"  {'link':24s} {'chain':>5s}  {'unmeasured':>10s}   {'this link alone':>15s}")
    for step in views.CHAIN_STEPS:
        print(f"  {labels[step]:24s} {c['reached'][step]:5d}  {c['unmeasured'][step]:10d}   "
              f"{c['standalone'][step]:5d} of {c['standalone_measured'][step]} measured")
    e = c["earlier_a"]
    if e["gate_runs"]:
        shas = ", ".join(sorted({(g['fn64_sha'] or '?')[:8] for g in e["gate_runs"]}))
        print(f"  with A from an earlier commit's gate ({shas}; NOT the same build): "
              + ", ".join(f"{step} {e['reached'][step]}" for step in views.CHAIN_STEPS))
    b = c["d_builds"]
    print(f"  chains reaching D0: image and D on one recorded build {b['same']}, on two builds {b['different']}, build not recorded {b['unknown']}")
    for r in c["runs"]:
        print(f"    run #{r['run_id']} {r['kind']:12s} mode {r['exec_mode'] or 'unknown':8s} "
              f"build {(r['build_key'] or 'unknown')[:12]:12s} run key {(r['run_key'] or 'unknown')[:12]}")
    if not c["runs"]:
        print("    no run measured this commit")


def cmd_scoreboard(args) -> None:
    ldir = ledger_dir(args)
    conn = store.connect(ldir)
    index = load_index(Path(args.index))
    target = summary_target(args)
    migration = None
    if args.migrate_stage_a:
        if not args.summary or target is None or args.allow_drop:
            raise LedgerError("--migrate-stage-a requires an explicit --summary and excludes --allow-drop")
        try:
            migration = json.loads(Path(args.migrate_stage_a).read_text(encoding="utf-8"))
        except (OSError, ValueError):
            raise LedgerError("cannot read Stage A migration manifest") from None
        if not isinstance(migration, dict):
            raise LedgerError("Stage A migration manifest must be a JSON object")
    render(conn, ldir, index, target, args.allow_drop, strict=True, migration=migration)
    board = json.loads((ldir / "scoreboard.json").read_text(encoding="utf-8"))
    d, r = board["distinct"], board["rows"]
    show_rows = d["total"] != r["total"]

    def count(key: str) -> str:
        return f"{d[key]}" + (f" [{r[key]}]" if show_rows else "")

    for k in ("stage_a_passed", "stage_b_live_vi", "stage_c_rendered_gfx", "stage_c_nonuniform", "stage_d_measured",
              "stage_d1_input_responsive", "stage_d_playable"):
        row_count = f"   [{r[k]} of {r['total']} rows]" if show_rows else ""
        print(f"  {k:28s} {d[k]:4d} of {d['total']}{row_count}")
        if k == "stage_a_passed":
            print(f"    cold tested {d['stage_a_cold_tested']}/{d['total']}; "
                  f"assisted {d['stage_a_assisted_passed']}/{d['stage_a_assisted_tested']} tested "
                  f"({d['stage_a_assisted_modeled']} modeled, {d['stage_a_assisted_unmodeled']} zero modeled tasks); "
                  f"same-revision union {d['stage_a_union_passed']}/{d['total']}")
        if k == "stage_c_nonuniform":
            print(f"    early warning, sweep-60f: gfx {count('stage_c_rendered_gfx_60f')}, NU {count('stage_c_nonuniform_60f')}")
        if k == "stage_c_nonuniform" and (d["stage_c_nonuniform_fallback"] or r["stage_c_nonuniform_fallback"]):
            print(f"    of which read without first_nonuniform_field: {count('stage_c_nonuniform_fallback')}")
        if k == "stage_b_live_vi":
            other = f" + other {count('stage_b_other')}" if d["stage_b_other"] or r["stage_b_other"] else ""
            print(f"    = clean {count('stage_b_clean')} + crashed after boot {count('stage_b_crashed_after_boot')}{other}")
    if ev := board["evidence_only"]:
        print(f"  evidence only, not counted: {len(ev)} main run(s); " + "; ".join(
            f"#{e['run_id']} {e['kind']} ({e['reason']})" for e in ev))
    print(f"scoreboard: {ldir / 'scoreboard.json'}" + (f"; owned fields written to {target}" if target else "; latest-summary.json untouched"))


def cmd_reconcile(args) -> None:
    import reconcile

    conn = store.connect(ledger_dir(args))
    index = load_index(Path(args.index))
    summary = Path(args.summary) if args.summary else DEFAULT_SUMMARY
    rows = reconcile.run(state_of(conn, index), index, PM_STATE, summary)
    bad = [r for r in rows if not r["match"]]
    for r in rows:
        print(f"{'ok ' if r['match'] else 'GAP'} {r['check']:58s} claimed {r['claimed']!s:>7s}  ledger {r['ledger']!s:>7s}  ({r['source']})")
    print(f"{len(rows) - len(bad)}/{len(rows)} match")
    store.write_private(ledger_dir(args) / "reconciliation.json", json.dumps(rows, indent=1))


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--dir", help="ledger directory (default ~/.local/state/pm/fn64-corpus-ledger, or FN64_LEDGER_DIR)")
    ap.add_argument("--index", default=os.environ.get("FN64_LEDGER_INDEX", str(DEFAULT_INDEX)), help="private ROM index JSON")
    ap.add_argument("--summary", help="latest-summary.json whose headline fields the ledger owns "
                                      "(default: the audit's, for the default ledger only)")
    ap.add_argument("--no-summary", action="store_true", help="leave latest-summary.json alone")
    sub = ap.add_subparsers(dest="cmd", required=True)

    p = sub.add_parser("record", help="record one run (every lane calls this after a corpus run)")
    p.add_argument("source", help="results JSONL; a corpus-reel full-<sha> dir; or a stage-d output dir / verdicts.json")
    p.add_argument("--kind", required=True, choices=store.KINDS)
    p.add_argument("--sha", help="fn64 commit the run measured (required except for reel, which records it)")
    p.add_argument("--scope", default="main", choices=store.SCOPES, help="main = a commit on main; candidate = a PR/branch tree")
    p.add_argument("--base", help="candidate only: the main commit its tree was built on, when git cannot find it "
                                  "(default: its merge-base with origin/main)")
    p.add_argument("--ab-arm", action="store_true", help="candidate only: an A/B arm of a main run (its own flags at the "
                                                         "same sha); logs no regressions")
    p.add_argument("--label", help="short name for this run (default: the file name)")
    p.add_argument("--knobs", help="fields, timeouts, env, parallelism")
    p.add_argument("--lane", help="lane that produced the run")
    p.add_argument("--host", help="host that ran the lane (default: this host)")
    p.add_argument("--started-at", help="ISO time the run started (default: source mtime)")
    p.add_argument("--no-html", action="store_true", help="skip regenerating ledger.html")
    p.add_argument("--mode", choices=store.EXEC_MODES, help="how guest code ran: the dynamic runtime or an AOT binary")
    p.add_argument("--binary", help="the executable that ran (path, hashed here, or its sha256)")
    p.add_argument("--flags", help="its runtime flags, verbatim (\"\" = none); same string for the same flags")
    p.add_argument("--policy", help="input policy id (taken from the source when it records one)")
    p.add_argument("--seed", help="RNG seed, or \"none\" when the run has none")
    p.add_argument("--identity", help="the run identity (JSON, or a file holding it): base, horizon_fields, timeout_s, "
                                      "knobs, instrumentation, env, schema; with a complete run key it keys each result")
    p.set_defaults(func=cmd_record)

    p = sub.add_parser("reuse", help="main results a run described this way can reuse, and the ROMs it must run")
    p.add_argument("--kind", required=True, choices=store.KINDS)
    p.add_argument("--sha", required=True, help="the main commit the run measures")
    p.add_argument("--mode", choices=store.EXEC_MODES, required=True)
    p.add_argument("--binary", required=True, help="the executable (path, hashed here, or its sha256)")
    p.add_argument("--flags", required=True)
    p.add_argument("--policy", required=True)
    p.add_argument("--seed", required=True)
    p.add_argument("--identity", required=True, help="as for record")
    p.add_argument("--roms", help="file of ROM sha256s, one per line (default: every index ROM)")
    p.add_argument("--json", action="store_true", help="print the rows to reuse and the ROMs to run as JSON")
    p.set_defaults(func=cmd_reuse)

    p = sub.add_parser("ingest-legacy", help="ingest the outputs listed in legacy-sources.json")
    p.add_argument("--root", default=str(PM_STATE))
    p.set_defaults(func=cmd_ingest_legacy)

    sub.add_parser("render", help="regenerate ledger.html").set_defaults(func=cmd_render)

    p = sub.add_parser("diff", help="ROMs that moved per stage between two runs")
    p.add_argument("a")
    p.add_argument("b")
    p.add_argument("--kind", choices=store.KINDS)
    p.add_argument("--list", action="store_true", help="list the ROMs that moved")
    p.add_argument("--titles", action="store_true", help="print titles from the private index")
    p.set_defaults(func=cmd_diff)

    p = sub.add_parser("sig", help="a signature by issue number or text")
    p.add_argument("query")
    p.set_defaults(func=cmd_sig)

    p = sub.add_parser("rom", help="one ROM's history across runs")
    p.add_argument("query")
    p.set_defaults(func=cmd_rom)

    sub.add_parser("funnel", help="350 -> A -> B -> C -> D per main sha").set_defaults(func=cmd_funnel)
    p = sub.add_parser("impact", help="the impact queue: failure signatures ranked by weighted reach, one owner each")
    p.add_argument("--out", help="write the full queue as JSON (private)")
    p.add_argument("--top", type=int, default=15)
    p.add_argument("--cohort-dir", default=str(DEFAULT_COHORT_DIR), help="fn64.corpus-cohort.v1 files (cohort-*.json) to read")
    p.set_defaults(func=cmd_impact)

    p = sub.add_parser("resign", help="re-sign stored results from their stored text, or one run from a lane's reasons file")
    p.add_argument("--run", type=int, help="the run a --reasons file describes")
    p.add_argument("--reasons", help="lines of `<ROM sha256 prefix> <refusal text>` for --run")
    p.set_defaults(func=cmd_resign)

    p = sub.add_parser("gate-input", help="attribute cold or capture to stored aot-gate results from a lane's file")
    p.add_argument("file", help="lines of `<run_id> <ROM sha256 prefix | *> <cold|capture>`")
    p.set_defaults(func=cmd_gate_input)

    p = sub.add_parser("retract", help="withdraw a logged regression by hand; recheck never logs it again")
    p.add_argument("--run", type=int, required=True)
    p.add_argument("--rom", required=True, help="12+ hex characters of the ROM's sha256")
    p.add_argument("--regression", help="only the logged regression with this text (default: all for that ROM in the run)")
    p.add_argument("--reason", required=True, help="why it is not a regression")
    p.set_defaults(func=cmd_retract)

    p = sub.add_parser("recheck", help="re-run the regression rule for runs with logged regressions; retract what it no longer finds")
    p.add_argument("--run", type=int, action="append", help="only this run (repeatable); default: every run with a logged regression")
    p.add_argument("--base", help="a candidate run's main commit, when git cannot find it (one --run only)")
    p.add_argument("--reason", required=True, help="why the logged regressions are rechecked")
    p.set_defaults(func=cmd_recheck)

    p = sub.add_parser("rekind", help="give a stored run the kind it should have been recorded under")
    p.add_argument("--run", type=int, required=True)
    p.add_argument("--kind", choices=store.KINDS, required=True)
    p.add_argument("--reason", required=True, help="why the recorded kind was wrong")
    p.set_defaults(func=cmd_rekind)

    p = sub.add_parser("rescope", help="give stored runs the scope they should have been recorded under")
    p.add_argument("--run", type=int, action="append", required=True, help="a run id (repeatable)")
    p.add_argument("--scope", choices=store.SCOPES, required=True)
    p.add_argument("--reason", required=True, help="why the recorded scope was wrong")
    p.set_defaults(func=cmd_rescope)

    for name in ("issue", "owner"):
        p = sub.add_parser(name, help=f"set the {name} of a signature")
        p.add_argument("signature")
        p.add_argument("value")
        p.set_defaults(func=cmd_annotate)

    p = sub.add_parser("chain", help="same-build A -> image -> D counts at one fn64 commit")
    p.add_argument("sha")
    p.add_argument("--mode", choices=store.EXEC_MODES, help="only image and D runs recorded with this exec mode")
    p.add_argument("--json", action="store_true")
    p.add_argument("--list", action="store_true", help="with --json, include every ROM's chain")
    p.set_defaults(func=cmd_chain)

    p = sub.add_parser("scoreboard", help="regenerate scoreboard.json and latest-summary.json's ledger-owned fields")
    p.add_argument("--allow-drop", action="store_true", help="write owned pass counts even where they fall below the file's")
    p.add_argument("--migrate-stage-a", metavar="MANIFEST", help="apply a reviewed one-time cold reference migration")
    p.set_defaults(func=cmd_scoreboard)

    p = sub.add_parser("alias", help="key ROMs by normalized-byte-order sha256 (collapses .z64/.n64/.v64 twins)")
    p.add_argument("map", nargs="?", help="JSON map of raw sha256 -> normalized sha256 to import and cross-check")
    p.add_argument("--compute", action="store_true", help="hash the index's ROM files the way rom.rs normalizes them")
    p.add_argument("--recheck", action="store_true", help="with --compute, rehash every index ROM, not only new ones")
    p.set_defaults(func=cmd_alias)

    sub.add_parser("reconcile", help="compare ledger counts with latest-summary.json, the reel and Stage D summaries").set_defaults(func=cmd_reconcile)

    args = ap.parse_args(argv)
    try:
        args.func(args)
    except StageASummaryPending as err:
        print(f"scoreboard: {ledger_dir(args) / 'scoreboard.json'}")
        print(f"ledger: {err}", file=sys.stderr)
        return 3
    except (LedgerError, normalize.SourceError, store.DuplicateRun, store.StoreError, ValueError) as err:
        print(f"ledger: {err}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
