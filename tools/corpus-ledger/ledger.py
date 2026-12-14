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
import store  # noqa: E402
import views  # noqa: E402

REPO = TOOL_DIR.parent.parent
PM_STATE = Path.home() / ".local/state/pm"
DEFAULT_INDEX = PM_STATE / "fn64-corpus-audit/wave2/authorized-index-usa-full.json"
OWNERS = TOOL_DIR / "owners.json"
LEGACY = TOOL_DIR / "legacy-sources.json"


class LedgerError(Exception):
    pass


def now_iso() -> str:
    return datetime.now(timezone.utc).replace(microsecond=0).isoformat()


def ledger_dir(args) -> Path:
    return Path(args.dir or os.environ.get("FN64_LEDGER_DIR") or store.DEFAULT_DIR)


def load_index(path: Path) -> list[dict]:
    if not path.is_file():
        raise LedgerError(f"ROM index not found: {path} (pass --index)")
    return json.loads(path.read_text(encoding="utf-8"))["entries"]


def titles_of(index: list[dict]) -> dict[str, str]:
    """Display titles come from the private index's file names."""
    return {e["sha256"]: Path(e.get("path") or "").stem for e in index}


# --- git -------------------------------------------------------------------

def git(*argv: str) -> str | None:
    proc = subprocess.run(["git", "-C", str(REPO), *argv], capture_output=True, text=True)
    return proc.stdout.strip() if proc.returncode == 0 else None


def resolve_sha(prefix: str) -> tuple[str, int]:
    full = git("rev-parse", "--verify", "--quiet", f"{prefix}^{{commit}}")
    if not full:
        raise LedgerError(f"fn64 sha {prefix!r} is not a commit in {REPO} (fetch it, or pass --sha-unverified)")
    return full, int(git("show", "-s", "--format=%ct", full) or 0)


# --- owners and issues -------------------------------------------------------

def owner_rules() -> list[tuple[re.Pattern, str]]:
    data = json.loads(OWNERS.read_text(encoding="utf-8"))
    return [(re.compile(r["match"]), r["lane"]) for r in data["rules"]]


def owner_for(signature: str, rules) -> str | None:
    return next((lane for pat, lane in rules if pat.search(signature)), None)


def import_reel_signatures(conn, path: Path) -> int:
    data = json.loads(path.read_text(encoding="utf-8"))
    n = 0
    for sig, entry in data.items():
        if entry.get("issue"):
            store.set_signature_meta(conn, sig, int(entry["issue"]), None, f"reel:{path.parent.name}")
            n += 1
    return n


def link_issue_prefixes(conn) -> None:
    """A probe that truncates panic messages yields a prefix of the reel's
    signature. Share the issue number only when exactly one filed signature
    at the same site is compatible."""
    filed = [(r["signature"], r["issue"]) for r in conn.execute("SELECT signature, issue FROM signature_meta WHERE issue IS NOT NULL")]
    by_site: dict[str, list[tuple[str, str, int]]] = {}
    for sig, issue in filed:
        if " | " in sig:
            site, msg = sig.split(" | ", 1)
            by_site.setdefault(site, []).append((sig, msg, issue))
    known = {s for s, _ in filed}
    for (sig,) in conn.execute("SELECT DISTINCT signature FROM results WHERE signature_class='panic'"):
        if sig in known or " | " not in sig:
            continue
        site, msg = sig.split(" | ", 1)
        hits = {issue for _, fmsg, issue in by_site.get(site, []) if fmsg and msg and (fmsg.startswith(msg) or msg.startswith(fmsg))}
        if len(hits) == 1:
            store.set_signature_meta(conn, sig, hits.pop(), None, "prefix-of-filed")


def state_with_owners(conn) -> views.State:
    state = views.load_state(conn)
    rules = owner_rules()
    sigs = {row["signature"] for res in state.results.values() for row in res.values() if row["signature"]}
    for sig in sigs:
        meta = state.sig_meta.setdefault(sig, {"signature": sig, "issue": None, "owner_lane": None, "source": "rules"})
        if not meta.get("owner_lane"):
            meta["owner_lane"] = owner_for(sig, rules)
    return state


# --- record ----------------------------------------------------------------------

def source_digest(path: Path) -> str:
    if path.is_file() and path.name == "verdicts.json":
        path = path.parent
    h = hashlib.sha256()
    if path.is_dir():
        for p in sorted(path.glob("roms/*/play/record.json")) + sorted(path.glob("verdicts.json")):
            h.update(p.relative_to(path).as_posix().encode())
            h.update(p.read_bytes())
    else:
        h.update(path.read_bytes())
    return h.hexdigest()


def started_at_of(path: Path) -> str:
    target = path / "verdicts.json" if (path / "verdicts.json").is_file() else path
    return datetime.fromtimestamp(target.stat().st_mtime, timezone.utc).replace(microsecond=0).isoformat()


def record_run(conn, *, source: Path, kind: str, sha: str | None, confidence: str, scope: str, label: str,
               knobs: str | None, owner_lane: str | None, host: str | None, started_at: str | None,
               sha_note: str | None, resolver, display_source: str) -> int:
    results, recorded_commits = normalize.load_source(source, kind, resolver)
    full, commit_time = (None, None)
    if sha:
        full, commit_time = resolve_sha(sha)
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
        source_file=display_source, source_digest=source_digest(source), recorded_at=now_iso(), sha_note=sha_note,
        knobs=knobs, host=host, started_at=started_at or started_at_of(source), owner_lane=owner_lane, commit_time=commit_time,
    )
    run_id = store.insert_run(conn, run, results)
    if kind == "reel" and (source / "signatures.json").is_file():
        import_reel_signatures(conn, source / "signatures.json")
    link_issue_prefixes(conn)
    return run_id


def alert(conn, ldir: Path, run_id: int, titles: dict[str, str], write: bool) -> list[dict]:
    state = views.load_state(conn)
    regs = views.regressions_vs_previous(state, run_id)
    for r in regs:
        line = (f"REGRESSION {r['rom'][:12]} {titles.get(r['rom'], '')!s:.40} dropped {', '.join(r['dropped'])} "
                f"(run #{r['prev_run_id']} @{(r['prev_fn64_sha'] or '?')[:8]} -> #{r['run_id']} @{(r['fn64_sha'] or '?')[:8]}); "
                f"now: {r['signature'] or 'no signature'}")
        print(line)
        if write:
            store.append_private(ldir / "regressions.jsonl", json.dumps({**r, "detected_at": now_iso()}, sort_keys=True))
    return regs


def render(conn, ldir: Path, index: list[dict]) -> Path:
    out = ldir / "ledger.html"
    views.render_html(state_with_owners(conn), index, titles_of(index), out, now_iso())
    return out


def cmd_record(args) -> None:
    ldir = ledger_dir(args)
    index = load_index(Path(args.index))
    conn = store.connect(ldir)
    src = Path(args.source).resolve()
    if args.sha is None and args.kind not in ("reel",):
        raise LedgerError("--sha is required (the fn64 commit the run measured)")
    if args.sha_unverified:
        raise LedgerError("--sha-unverified is not supported yet: fetch the commit so the ledger can order it")
    if args.kind == "stage-d" and src.is_file():
        src = src.parent
    run_id = record_run(
        conn, source=src, kind=args.kind, sha=args.sha, confidence="recorded", scope=args.scope,
        label=args.label or src.name, knobs=args.knobs, owner_lane=args.lane, host=args.host or socket.gethostname(),
        started_at=args.started_at, sha_note=None, resolver=normalize.make_resolver(e["sha256"] for e in index),
        display_source=str(src).replace(str(Path.home()), "~"),
    )
    run = views.load_state(conn).run(run_id)
    print(f"recorded run #{run_id}: {run['kind']} @{run['fn64_sha'][:10]} {run['rom_count']} ROMs ({run['label']})")
    regs = alert(conn, ldir, run_id, titles_of(index), write=True)
    print(f"{len(regs)} regression(s) vs the previous {args.kind} run" + (f"; logged to {ldir / 'regressions.jsonl'}" if regs else ""))
    if not args.no_html:
        print(f"dashboard: {render(conn, ldir, index)}")


def cmd_ingest_legacy(args) -> None:
    ldir = ledger_dir(args)
    index = load_index(Path(args.index))
    root = Path(args.root)
    manifest = json.loads(LEGACY.read_text(encoding="utf-8"))
    idx_rows = normalize.read_jsonl(root / manifest["idx_map"])
    resolver = normalize.make_resolver((e["sha256"] for e in index), {r["idx"]: r["sha256"] for r in idx_rows})
    conn = store.connect(ldir)
    sources = []
    for s in manifest["sources"]:
        path = root / s["path"]
        if not path.exists():
            print(f"MISSING {s['path']}")
            continue
        sources.append((started_at_of(path), s, path))
    added = dup = 0
    for started, s, path in sorted(sources, key=lambda t: t[0]):
        try:
            run_id = record_run(
                conn, source=path, kind=s["kind"], sha=s.get("sha"), confidence=s["confidence"], scope=s["scope"],
                label=s["label"], knobs=s.get("knobs"), owner_lane=s.get("lane"), host=None, started_at=started,
                sha_note=s.get("note"), resolver=resolver, display_source=s["path"],
            )
        except store.DuplicateRun as err:
            dup += 1
            print(f"skip {s['path']}: {err}")
            continue
        if s.get("signatures"):
            import_reel_signatures(conn, root / s["signatures"])
        added += 1
        print(f"run #{run_id:3d} {s['kind']:12s} @{(s.get('sha') or '?'):10s} {s['confidence']:10s} {s['path']}")
    link_issue_prefixes(conn)
    print(f"{added} runs added, {dup} already present, {len(manifest['skipped'])} sources skipped by the manifest")
    print(f"dashboard: {render(conn, ldir, index)}")


def cmd_render(args) -> None:
    ldir = ledger_dir(args)
    print(render(store.connect(ldir), ldir, load_index(Path(args.index))))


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
    state = views.load_state(conn)
    ra, rb = pick_runs(state, args.a, args.kind), pick_runs(state, args.b, args.kind)
    pairs = [(x, y) for x in ra for y in rb if x["kind"] == y["kind"]]
    if not pairs:
        raise LedgerError("the two shas share no run kind; pass #run ids")
    pref = [p for p in pairs if p[0]["scope"] == p[1]["scope"] == "main"] or pairs
    x, y = max(pref, key=lambda p: len(set(state.results[p[0]["run_id"]]) & set(state.results[p[1]["run_id"]])))
    titles = titles_of(load_index(Path(args.index))) if args.titles else {}
    common = set(state.results[x["run_id"]]) & set(state.results[y["run_id"]])
    print(f"{views.run_name(x)}  ->  {views.run_name(y)}   ({len(common)} ROMs in both)")
    for m, d in views.diff_runs(state, x["run_id"], y["run_id"]).items():
        flag = "  REGRESSION" if d["down"] else ""
        print(f"  {views.METRIC_LABEL[m]:30s} {d['a']:4d} -> {d['b']:4d}   +{len(d['up'])}/-{len(d['down'])}   (of {d['n']}){flag}")
        if args.list:
            for rom in d["down"]:
                print(f"      - {rom[:12]} {titles.get(rom, '')}")
            for rom in d["up"]:
                print(f"      + {rom[:12]} {titles.get(rom, '')}")


def cmd_sig(args) -> None:
    conn = store.connect(ledger_dir(args))
    state = state_with_owners(conn)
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
    titles = titles_of(index)
    state = views.load_state(conn)
    q = args.query.lower()
    hits = sorted({e["sha256"] for e in index if e["sha256"].startswith(q) or q in titles[e["sha256"]].lower()})
    if len(hits) != 1:
        raise LedgerError(f"{len(hits)} ROMs match {args.query!r}" + (": " + " ".join(h[:12] for h in hits[:20]) if hits else ""))
    rom = hits[0]
    print(f"{rom[:12]}  {titles[rom]}")
    for run in sorted(state.runs, key=lambda r: state.order[r["run_id"]]):
        row = state.results[run["run_id"]].get(rom)
        if row is None:
            continue
        marks = " ".join(f"{m}={'-' if (v := views.metric(row, m, run['kind'])) is None else ('Y' if v else 'n')}" for m in ("rc0", "A", "B", "C", "NU"))
        d = f" D={row['d_tier']}" if row["d_tier"] else ""
        cand = " [candidate]" if run["scope"] == "candidate" else ""
        print(f"  #{run['run_id']:<3d} @{(run['fn64_sha'] or '?')[:8]} {run['kind']:12s} {marks}{d}  {row['signature'] or ''}  ({run['label']}{cand})")


def cmd_funnel(args) -> None:
    conn = store.connect(ledger_dir(args))
    total = len(load_index(Path(args.index)))
    print(f"{'fn64 sha':10s} {'A':>4s} {'B':>4s} {'C':>4s} {'NU':>4s} {'D1+':>4s} {'D2':>3s}  last run (of {total})")
    for f in views.funnel(views.load_state(conn), total):
        print(f"{(f['sha'] or '?')[:8]:10s} {f['A']:4d} {f['B']:4d} {f['C']:4d} {f['NU']:4d} {f['D1']:4d} {f['D2']:3d}  #{f['run_id']} {f['kind']} {f['label']}")


def cmd_annotate(args) -> None:
    conn = store.connect(ledger_dir(args))
    known = conn.execute("SELECT 1 FROM results WHERE signature=? LIMIT 1", (args.signature,)).fetchone()
    if not known:
        raise LedgerError("no result carries that exact signature (copy it from `ledger sig`)")
    if args.cmd == "issue":
        store.set_signature_meta(conn, args.signature, int(args.value.lstrip("#")), None, "manual")
    else:
        store.set_signature_meta(conn, args.signature, None, args.value, "manual")
    print("ok")


def cmd_reconcile(args) -> None:
    import reconcile

    conn = store.connect(ledger_dir(args))
    index = load_index(Path(args.index))
    rows = reconcile.run(views.load_state(conn), len(index), PM_STATE)
    bad = [r for r in rows if not r["match"]]
    for r in rows:
        print(f"{'ok ' if r['match'] else 'GAP'} {r['check']:58s} claimed {r['claimed']!s:>7s}  ledger {r['ledger']!s:>7s}  ({r['source']})")
    print(f"{len(rows) - len(bad)}/{len(rows)} match")
    store.write_private(ledger_dir(args) / "reconciliation.json", json.dumps(rows, indent=1))


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--dir", help="ledger directory (default ~/.local/state/pm/fn64-corpus-ledger, or FN64_LEDGER_DIR)")
    ap.add_argument("--index", default=os.environ.get("FN64_LEDGER_INDEX", str(DEFAULT_INDEX)), help="private ROM index JSON")
    sub = ap.add_subparsers(dest="cmd", required=True)

    p = sub.add_parser("record", help="record one run (every lane calls this after a corpus run)")
    p.add_argument("source", help="results JSONL; a corpus-reel full-<sha> dir; or a stage-d output dir / verdicts.json")
    p.add_argument("--kind", required=True, choices=store.KINDS)
    p.add_argument("--sha", help="fn64 commit the run measured (required except for reel, which records it)")
    p.add_argument("--scope", default="main", choices=store.SCOPES, help="main = a commit on main; candidate = a PR/branch tree")
    p.add_argument("--label", help="short name for this run (default: the file name)")
    p.add_argument("--knobs", help="fields, timeouts, env, parallelism")
    p.add_argument("--lane", help="lane that produced the run")
    p.add_argument("--host")
    p.add_argument("--started-at", help="ISO time the run started (default: source mtime)")
    p.add_argument("--sha-unverified", action="store_true", help=argparse.SUPPRESS)
    p.add_argument("--no-html", action="store_true", help="skip regenerating ledger.html")
    p.set_defaults(func=cmd_record)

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

    for name in ("issue", "owner"):
        p = sub.add_parser(name, help=f"set the {name} of a signature")
        p.add_argument("signature")
        p.add_argument("value")
        p.set_defaults(func=cmd_annotate)

    sub.add_parser("reconcile", help="compare ledger counts with latest-summary.json, the reel and Stage D summaries").set_defaults(func=cmd_reconcile)

    args = ap.parse_args(argv)
    try:
        args.func(args)
    except (LedgerError, normalize.SourceError, store.DuplicateRun, ValueError) as err:
        print(f"ledger: {err}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
