#!/usr/bin/env python3
"""Stage 0 Cluster Factory bundler: turns nightly artifacts + ledger.sqlite into
strictly private (0600) cluster repro packets and a sanitized public ranking table.

Bundle mode:
    python3 tools/cluster-packet.py --night 2026-12-20 --lane all --min-cluster 5 --reps 3 \
        [--enrich-stage-a] --out ~/.local/state/pm/fn64-corpus-audit/packets/2026-12-20

Repro mode:
    python3 tools/cluster-packet.py repro <packet.json> [--slot rep1 | --all-reps] [--dry-run]

Privacy & clean-room invariants:
  - Output directory is 0700; every packet JSON and ranking file inside is 0600.
  - Strictly filters out the 4 sealed blind ROMs (#455) by raw sha256, normalized rom_key,
    and resolved path before counting, selecting representatives, or executing repros.
  - ranking-public.md contains ZERO ROM titles, filenames, cart IDs, or raw ROM paths.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import cluster_packet_sources as S  # noqa: E402

PACKET_SCHEMA = "fn64.cluster-packet.v1"
LANES = ("all", "stage-a", "stage-d", "aot-parity")


def private_dir(path: Path) -> Path:
    path.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(path, 0o700)
    return path


def write_private(path: Path, text: str) -> None:
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.", suffix=".tmp")
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(text)
        os.replace(tmp, path)
    except BaseException:
        Path(tmp).unlink(missing_ok=True)
        raise


def night_sha(night_dir: Path) -> str:
    state = night_dir / "state.json"
    if state.is_file():
        sha = json.loads(state.read_text(encoding="utf-8")).get("sha")
        if isinstance(sha, str) and sha:
            return sha
    return "unknown"


def assert_public_sanitized(text: str, index: dict[str, dict[str, Any]]) -> None:
    """Fail closed if any ROM filename, stem, cart ID, or raw ROM path leaks into ranking-public.md."""
    low = text.lower()
    rom_dirs: set[str] = set()
    for entry in index.values():
        p = str(entry.get("path") or "")
        if p:
            if p.lower() in low:
                raise RuntimeError("sanitization violation: raw ROM path appeared in ranking-public.md")
            rom_dirs.add(str(Path(p).parent).lower())
            name = Path(p).name.lower()
            if len(name) >= 5 and name in low:
                raise RuntimeError("sanitization violation: ROM filename appeared in ranking-public.md")
            stem = Path(p).stem.lower()
            if len(stem) >= 6 and stem in low:
                raise RuntimeError("sanitization violation: ROM title stem appeared in ranking-public.md")
        cid = str(entry.get("cart_id") or "")
        if re.fullmatch(r"[A-Za-z0-9]{4}", cid):
            if re.search(rf"(?<![A-Za-z0-9]){re.escape(cid)}(?![A-Za-z0-9])", text):
                raise RuntimeError("sanitization violation: cart ID appeared in ranking-public.md")
    for d in rom_dirs:
        if len(d) >= 8 and d in low:
            raise RuntimeError("sanitization violation: ROM directory path appeared in ranking-public.md")


def render_ranking_public(
    *,
    night: str,
    fn64_sha: str,
    lane: str,
    min_cluster: int,
    packets: list[dict[str, Any]],
    out_dir: Path,
) -> str:
    lines = [
        f"# Cluster Factory Stage 0 Ranking ({night})",
        "",
        f"- **fn64_sha:** `{fn64_sha[:12]}`",
        f"- **Lane filter:** `{lane}` · **Min cluster floor:** `>= {min_cluster}` distinct ROMs",
        "- **Privacy:** Aggregate counts, normalized signatures, suspected `file:line` sites, and private packet paths only. Zero ROM titles, filenames, cart IDs, or raw ROM paths.",
        "",
    ]
    if not packets:
        lines.append(f"No clusters met the `>= {min_cluster}` distinct-ROM floor.")
        return "\n".join(lines) + "\n"
    lines += [
        "| # | Cluster ID | Lane | ROMs | Normalized Signature | Suspected Sites | Private Packet |",
        "|---:|---|---|---:|---|---|---|",
    ]
    for rank, pkt in enumerate(packets, 1):
        sig = pkt["signature"].replace("|", "\\|")
        sites = ", ".join(f"`{s}`" for s in pkt["suspected_sites"][:3]) or "-"
        pkt_path = str(out_dir / f"{pkt['cluster_id']}.json")
        lines.append(
            f"| {rank} | `{pkt['cluster_id']}` | `{pkt['lane']}` | {pkt['roms_affected']} "
            f"| `{sig}` | {sites} | `{pkt_path}` |"
        )
    lines.append("")
    for pkt in packets:
        if pkt.get("sub_breakdown"):
            summary = json.dumps(pkt["sub_breakdown"], sort_keys=True)
            lines.append(f"- **`{pkt['cluster_id']}`** ({pkt['roms_affected']} ROMs): sub-breakdown `{summary}`")
    return "\n".join(lines) + "\n"


def bundle(args: argparse.Namespace) -> int:
    nightly_home = Path(args.nightly_home).expanduser()
    night_dir = nightly_home / args.night
    if not night_dir.is_dir():
        print(f"cluster-packet: night directory not found: {night_dir}", file=sys.stderr)
        return 2
    ledger_dir = Path(args.ledger_dir).expanduser()
    index_path = Path(args.index).expanduser()
    excl_path = Path(args.exclusions).expanduser()
    out_dir = private_dir(Path(args.out or (nightly_home.parent / "packets" / args.night)).expanduser())

    require_four = excl_path == S.DEFAULT_EXCLUSIONS and excl_path.is_file()
    blind_shas, blind_paths = S.load_blind_exclusions(excl_path, require_min_four=require_four)
    aliases = S.load_aliases(ledger_dir)
    blind_keys = S.expand_blind_keys(blind_shas, aliases)
    index = S.load_index(index_path, blind_keys, blind_paths)
    sha = night_sha(night_dir)
    bins = S.resolve_cached_binaries(night_dir, sha, {
        "fn64-discover": args.discover_bin,
        "stage-d": args.stage_d_bin,
        "k10-probe": args.k10_bin,
    })

    raw_packets: list[dict[str, Any]] = []
    if args.lane in ("all", "stage-a"):
        raw_packets.extend(S.extract_stage_a_clusters(
            night_dir, index, aliases, blind_keys, bins, args.reps, args.enrich_stage_a
        ))
    if args.lane in ("all", "stage-d"):
        raw_packets.extend(S.extract_stage_d_clusters(
            night_dir, index, aliases, blind_keys, bins, args.reps
        ))
    if args.lane in ("all", "aot-parity"):
        raw_packets.extend(S.extract_aot_parity_clusters(
            night_dir, index, aliases, blind_keys, bins, args.reps
        ))

    eligible = [p for p in raw_packets if p["roms_affected"] >= args.min_cluster]
    eligible.sort(key=lambda p: (-p["roms_affected"], p["lane"], p["cluster_id"]))

    generated_at = datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")
    canary_file = str(Path(args.canaries).expanduser())
    written: list[dict[str, Any]] = []
    for pkt in eligible:
        pkt_path = out_dir / f"{pkt['cluster_id']}.json"
        # Final belt-and-suspenders guard: no blind ROM ever enters a written packet.
        for rep in pkt["representatives"]:
            if rep["sha256"] in blind_keys or rep.get("rom_key") in blind_keys:
                raise RuntimeError("FATAL: #455 blind ROM reached packet serializer")
            if rep.get("rom_path") and os.path.realpath(rep["rom_path"]) in blind_paths:
                raise RuntimeError("FATAL: #455 blind ROM path reached packet serializer")
        doc = {
            "schema": PACKET_SCHEMA,
            "generated_at": generated_at,
            "night": args.night,
            "fn64_sha": sha,
            "cluster_id": pkt["cluster_id"],
            "lane": pkt["lane"],
            "roms_affected": pkt["roms_affected"],
            "signature": pkt["signature"],
            "suspected_sites": pkt["suspected_sites"],
            "sub_breakdown": pkt["sub_breakdown"],
            "representatives": pkt["representatives"],
            "one_command_repro": f"python3 tools/cluster-packet.py repro {pkt_path} --slot rep1",
            "canary_file": canary_file,
        }
        write_private(pkt_path, json.dumps(doc, indent=2, sort_keys=True) + "\n")
        written.append(doc)

    ranking_md = render_ranking_public(
        night=args.night, fn64_sha=sha, lane=args.lane,
        min_cluster=args.min_cluster, packets=written, out_dir=out_dir,
    )
    assert_public_sanitized(ranking_md, index)
    write_private(out_dir / "ranking-public.md", ranking_md)
    print(f"cluster-packet: wrote {len(written)} packet(s) and ranking-public.md to {out_dir}")
    return 0


def run_repro(args: argparse.Namespace) -> int:
    pkt_path = Path(args.packet).expanduser()
    if not pkt_path.is_file():
        print(f"cluster-packet repro: packet not found: {pkt_path}", file=sys.stderr)
        return 2
    doc = json.loads(pkt_path.read_text(encoding="utf-8"))
    if doc.get("schema") != PACKET_SCHEMA:
        print(f"cluster-packet repro: unexpected schema {doc.get('schema')!r}", file=sys.stderr)
        return 2

    excl_path = Path(args.exclusions).expanduser()
    require_four = excl_path == S.DEFAULT_EXCLUSIONS and excl_path.is_file()
    blind_shas, blind_paths = S.load_blind_exclusions(excl_path, require_min_four=require_four)

    reps = doc.get("representatives") or []
    if args.all_reps:
        chosen = list(reps)
    else:
        chosen = [r for r in reps if r.get("slot") == args.slot]
    if not chosen:
        print(f"cluster-packet repro: no representative matches slot={args.slot!r}", file=sys.stderr)
        return 2

    worst_rc = 0
    for rep in chosen:
        sha = str(rep.get("sha256") or "").lower()
        rom_key = str(rep.get("rom_key") or "").lower()
        rom_path = rep.get("rom_path")
        if sha in blind_shas or rom_key in blind_shas or (rom_path and os.path.realpath(rom_path) in blind_paths):
            print("cluster-packet repro: REFUSED: #455 blind ROM in packet", file=sys.stderr)
            return 2
        argv = rep.get("repro_argv")
        env_extra = rep.get("repro_env") or {}
        if not isinstance(argv, list) or not argv:
            print(f"cluster-packet repro: slot {rep.get('slot')} missing repro_argv", file=sys.stderr)
            return 2
        if args.dry_run:
            safe_argv = [a.replace(rom_path, "<rom>") if rom_path else a for a in argv]
            print(f"[dry-run] {doc['cluster_id']} {rep['slot']}: {' '.join(safe_argv)}")
            continue
        t0 = time.monotonic()
        env = {**os.environ, **{str(k): str(v) for k, v in env_extra.items()}}
        try:
            proc = subprocess.run(argv, env=env, capture_output=True, text=True,
                                  errors="replace", timeout=args.timeout)
            rc = proc.returncode
            out = (proc.stdout + proc.stderr)
        except subprocess.TimeoutExpired:
            rc = 124
            out = f"timeout after {args.timeout}s"
        elapsed = round(time.monotonic() - t0, 2)
        if rom_path:
            out = out.replace(rom_path, "<rom>")
        tail = " | ".join(out.strip().splitlines()[-3:])[:300]
        print(f"{doc['cluster_id']} {rep['slot']}: rc={rc} elapsed={elapsed}s" + (f" tail={tail}" if tail else ""))
        if rc != 0 and worst_rc == 0:
            worst_rc = rc
    return worst_rc


def build_bundle_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--night", required=True, help="night directory name, e.g. 2026-12-20")
    ap.add_argument("--lane", choices=LANES, default="all")
    ap.add_argument("--min-cluster", type=int, default=5, help="minimum distinct ROMs per cluster")
    ap.add_argument("--reps", type=int, default=3, help="representatives per cluster")
    ap.add_argument("--enrich-stage-a", action="store_true",
                    help="invoke cached fn64-discover diagnose-cold-unsupported on selected Stage A reps")
    ap.add_argument("--out", help="private output directory (default: <audit>/packets/<night>)")
    ap.add_argument("--nightly-home", default=str(S.DEFAULT_NIGHTLY_HOME))
    ap.add_argument("--ledger-dir", default=str(S.DEFAULT_LEDGER_DIR))
    ap.add_argument("--index", default=str(S.DEFAULT_INDEX))
    ap.add_argument("--exclusions", default=str(S.DEFAULT_EXCLUSIONS))
    ap.add_argument("--canaries", default=str(S.DEFAULT_CANARIES))
    ap.add_argument("--discover-bin", default=None)
    ap.add_argument("--stage-d-bin", default=None)
    ap.add_argument("--k10-bin", default=None)
    return ap


def build_repro_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(prog="cluster-packet.py repro", description="Run a representative from a private cluster packet.")
    ap.add_argument("packet", help="path to private fn64.cluster-packet.v1 JSON file")
    grp = ap.add_mutually_exclusive_group()
    grp.add_argument("--slot", default="rep1", help="representative slot to run (default: rep1)")
    grp.add_argument("--all-reps", action="store_true", help="run every representative in the packet")
    ap.add_argument("--dry-run", action="store_true", help="validate and print scrubbed command without executing")
    ap.add_argument("--timeout", type=int, default=180, help="per-representative timeout in seconds")
    ap.add_argument("--exclusions", default=str(S.DEFAULT_EXCLUSIONS))
    return ap


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "repro":
        return run_repro(build_repro_parser().parse_args(argv[1:]))
    return bundle(build_bundle_parser().parse_args(argv))


if __name__ == "__main__":
    raise SystemExit(main())
