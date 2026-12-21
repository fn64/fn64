#!/usr/bin/env python3
"""Stage 0 Cluster Factory bundler: turns nightly artifacts + ledger.sqlite into
strictly private (0600) cluster repro packets and a sanitized public ranking table.

Bundle mode:
    python3 tools/cluster-packet.py --night 2026-12-20 --lane all --min-cluster 5 --reps 3 \
        [--enrich-stage-a] --out ~/.local/state/pm/fn64-corpus-audit/packets/2026-12-20

Repro mode:
    python3 tools/cluster-packet.py repro <packet.json> [--slot rep1 | --all-reps] [--dry-run]

Privacy & clean-room invariants:
  - Output directory is 0700; every packet JSON, replay trace, and ranking file inside is 0600.
  - Fails closed unless a valid #455 blind-ROM manifest (>=4 distinct ROMs) is loaded in ALL modes.
  - Resolves all #455 blind ROM identities (raw sha256, aliased rom_key, canonical paths) BEFORE
    counting, selecting representatives, or executing repros, and validates all repro argv/env.
  - ranking-public.md uses strictly allowlisted public categories, repo-relative sites, and relative
    packet filenames — ZERO ROM titles, filenames, cart IDs, 12+ hex hashes, or absolute paths.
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

ABS_PATH_RE = re.compile(
    r"(?:^|[\s`\"'(])(?:/(?:Users|Volumes|home|var|tmp|private|opt|etc|mnt|root)/|~/|[A-Za-z]:\\)"
)
HEX12_RE = re.compile(r"(?<![A-Za-z0-9])[0-9a-fA-F]{12,}(?![A-Za-z0-9])|_[0-9a-fA-F]{12,}|0x[0-9a-fA-F]{8,}")
ROM_EXT_RE = re.compile(r"\.(?:z64|v64|n64|ndd|rom)\b", re.IGNORECASE)
REGION_TAG_RE = re.compile(
    r"\((?:USA|Europe|Japan|World|En(?:,[A-Za-z]{2})*|Rev\s*[A-Za-z0-9]+|Beta|Proto|Unl)\b|\[!\]",
    re.IGNORECASE,
)
STEM_STRIP_TAGS_RE = re.compile(r"\s*[\(\[][^\)\]]*[\)\]]")
NON_ALNUM_RE = re.compile(r"[^a-z0-9]")
TOKEN_RE = re.compile(r"[A-Za-z0-9]+")
CAMEL_RE = re.compile(r"(?<=[a-z])(?=[A-Z])")
CLUSTER_ID_RE = re.compile(r"^(?:stage-a|stage-d|aot-parity)\.[a-z0-9._-]+$")
REL_PKT_RE = re.compile(r"^[a-z0-9._-]+\.json$")
PATH_FLAGS = frozenset({
    "--rom", "--replay", "--field-replay", "--aot-bin", "--dynamic-bin",
    "--discover-bin", "--k10-artifacts", "--out-dir", "--policy",
})
ROM_PATH_FLAGS = frozenset({"--rom"})
REPLAY_PATH_FLAGS = frozenset({"--replay", "--field-replay"})
ROM_ENV_KEYS = frozenset({"FN64_DISCOVER_ROM"})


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


def _word_boundary_match(text: str, needle_norm: str) -> bool:
    if len(needle_norm) < 4:
        return False
    chars: list[str] = []
    starts: set[int] = set()
    ends: set[int] = set()
    for tok in TOKEN_RE.finditer(text):
        for part in CAMEL_RE.split(tok.group()):
            starts.add(len(chars))
            chars.extend(part.lower())
            ends.add(len(chars))
    joined = "".join(chars)
    pos = joined.find(needle_norm)
    while pos != -1:
        if pos in starts and (pos + len(needle_norm)) in ends:
            return True
        pos = joined.find(needle_norm, pos + 1)
    return False


def _load_title_denylist(denylist_path: Path | None) -> tuple[list[str], list[str]]:
    """Fail-closed loader for title-denylist.json: rejects missing, unreadable, malformed JSON,
    wrong schema, invalid entries, or empty title lists."""
    path = denylist_path if denylist_path is not None else S.DEFAULT_TITLE_DENYLIST
    if not path.is_file():
        raise RuntimeError(f"title denylist not found: {path}")
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as err:
        raise RuntimeError(f"unreadable or malformed title denylist {path}: {err}") from None
    if not isinstance(doc, dict) or doc.get("schema") != "fn64.title-denylist.v1":
        raise RuntimeError(f"malformed title denylist {path}: expected fn64.title-denylist.v1 JSON object")
    raw_names = doc.get("names")
    if not isinstance(raw_names, list):
        raise RuntimeError(f"malformed title denylist {path}: 'names' must be a list")
    names: list[str] = []
    seen_names: set[str] = set()
    for n in raw_names:
        if not isinstance(n, str) or not n.strip():
            raise RuntimeError(f"malformed title denylist {path}: invalid entry in 'names'")
        norm = NON_ALNUM_RE.sub("", n.lower())
        if not norm:
            raise RuntimeError(f"malformed title denylist {path}: entry in 'names' normalizes to empty")
        if norm not in seen_names:
            seen_names.add(norm)
            names.append(norm)
    raw_cart_ids = doc.get("cart_ids")
    if raw_cart_ids is not None and not isinstance(raw_cart_ids, list):
        raise RuntimeError(f"malformed title denylist {path}: 'cart_ids' must be a list")
    cart_ids: list[str] = []
    for c in (raw_cart_ids or []):
        if not isinstance(c, str) or not re.fullmatch(r"[A-Za-z0-9]{4}", c):
            raise RuntimeError(f"malformed title denylist {path}: invalid entry in 'cart_ids'")
        cart_ids.append(c)
    if not names:
        raise RuntimeError(f"empty title denylist {path}: 'names' must be non-empty")
    return names, cart_ids


def _check_title_denylist(text: str, denylist_path: Path | None) -> None:
    names, cart_ids = _load_title_denylist(denylist_path)
    chars: list[str] = []
    starts: set[int] = set()
    ends: set[int] = set()
    for tok in TOKEN_RE.finditer(text):
        for part in CAMEL_RE.split(tok.group()):
            starts.add(len(chars))
            chars.extend(part.lower())
            ends.add(len(chars))
    joined = "".join(chars)
    pat = re.compile("|".join(re.escape(n) for n in sorted(names, key=len, reverse=True)))
    for m in pat.finditer(joined):
        if m.start() in starts and m.end() in ends:
            raise RuntimeError("sanitization violation: denylisted retail title appeared in ranking-public.md")
    if cart_ids:
        cid_pat = re.compile(r"(?<![A-Za-z0-9])(?:" + "|".join(map(re.escape, cart_ids)) + r")(?![A-Za-z0-9])", re.I)
        if cid_pat.search(text):
            raise RuntimeError("sanitization violation: denylisted cart ID appeared in ranking-public.md")


def _validate_public_table_and_breakdowns(text: str) -> None:
    """Verify any rendered ranking table rows and sub-breakdown lines strictly adhere to allowlists."""
    for line in text.splitlines():
        s = line.strip()
        if s.startswith("|") and s.endswith("|"):
            cells = [c.strip() for c in s.strip("|").split("|")]
            if len(cells) != 7 or not cells[0].isdigit():
                continue
            cid = cells[1].strip("`")
            lane = cells[2].strip("`")
            sig = cells[4].strip("`").replace("\\|", "|")
            sites_cell = cells[5]
            pkt_cell = cells[6].strip("`")
            if not CLUSTER_ID_RE.fullmatch(cid):
                raise RuntimeError("sanitization violation: non-allowlisted cluster ID in ranking-public.md")
            if lane not in ("stage-a", "stage-d", "aot-parity"):
                raise RuntimeError("sanitization violation: unknown lane in ranking-public.md")
            if not S.is_allowed_public_signature(sig):
                raise RuntimeError("sanitization violation: non-allowlisted signature in ranking-public.md")
            if sites_cell != "-":
                for raw_site in sites_cell.split(","):
                    site = raw_site.strip().strip("`")
                    if S.sanitize_repo_site(site) != site:
                        raise RuntimeError("sanitization violation: non-repo-relative site in ranking-public.md")
            if not REL_PKT_RE.fullmatch(pkt_cell):
                raise RuntimeError("sanitization violation: non-relative packet reference in ranking-public.md")
        elif "sub-breakdown `" in s:
            m = re.search(r"sub-breakdown `(\{.*\})`$", s)
            if not m:
                raise RuntimeError("sanitization violation: malformed sub-breakdown in ranking-public.md")
            try:
                sub = json.loads(m.group(1))
            except ValueError:
                raise RuntimeError("sanitization violation: invalid sub-breakdown JSON in ranking-public.md") from None
            if not isinstance(sub, dict):
                raise RuntimeError("sanitization violation: non-object sub-breakdown in ranking-public.md")
            for k, v in sub.items():
                if k == "by_reason" and isinstance(v, dict):
                    for rk in v:
                        if rk not in S.ALLOWED_UNSUPPORTED_REASONS:
                            raise RuntimeError("sanitization violation: non-allowlisted reason key in ranking-public.md")
                elif k not in S.ALLOWED_PUBLIC_SUB_KEYS:
                    raise RuntimeError("sanitization violation: non-allowlisted sub-breakdown key in ranking-public.md")


def assert_public_sanitized(
    text: str,
    index: dict[str, dict[str, Any]],
    *,
    denylist_path: Path | None = None,
) -> None:
    """Fail closed if any 12+ hex hash, absolute path, ROM extension/tag, indexed/unindexed title,
    raw ROM stem, cart ID, or non-allowlisted diagnostic leaks into ranking-public.md."""
    if HEX12_RE.search(text):
        raise RuntimeError("sanitization violation: 12+ hex hash appeared in ranking-public.md")
    if ABS_PATH_RE.search(text):
        raise RuntimeError("sanitization violation: absolute filesystem path appeared in ranking-public.md")
    if ROM_EXT_RE.search(text):
        raise RuntimeError("sanitization violation: ROM filename extension appeared in ranking-public.md")
    if REGION_TAG_RE.search(text):
        raise RuntimeError("sanitization violation: ROM region/dump tag appeared in ranking-public.md")

    _validate_public_table_and_breakdowns(text)
    _check_title_denylist(text, denylist_path)

    low = text.lower()
    rom_dirs: set[str] = set()
    for entry in index.values():
        p = str(entry.get("path") or "")
        if p:
            if p.lower() in low:
                raise RuntimeError("sanitization violation: raw ROM path appeared in ranking-public.md")
            rom_dirs.add(str(Path(p).parent).lower())
            name = Path(p).name.lower()
            if len(name) >= 4 and name in low:
                raise RuntimeError("sanitization violation: ROM filename appeared in ranking-public.md")
            stem = Path(p).stem
            stem_low = stem.lower()
            if len(stem_low) >= 6 and stem_low in low:
                raise RuntimeError("sanitization violation: ROM title stem appeared in ranking-public.md")
            base_stem = STEM_STRIP_TAGS_RE.sub("", stem).strip()
            for candidate in (stem, base_stem):
                norm = NON_ALNUM_RE.sub("", candidate.lower())
                if len(norm) >= 6 and norm in NON_ALNUM_RE.sub("", low):
                    if _word_boundary_match(text, norm):
                        raise RuntimeError("sanitization violation: ROM title stem appeared in ranking-public.md")
                elif len(norm) >= 4 and _word_boundary_match(text, norm):
                    raise RuntimeError("sanitization violation: ROM stem token appeared in ranking-public.md")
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
) -> str:
    short_sha = fn64_sha[:10] if fn64_sha and fn64_sha != "unknown" else "unknown"
    lines = [
        f"# Cluster Factory Stage 0 Ranking ({night})",
        "",
        f"- **fn64_sha:** `{short_sha}`",
        f"- **Lane filter:** `{lane}` · **Min cluster floor:** `>= {min_cluster}` distinct ROMs",
        "- **Privacy:** Aggregate counts, allowlisted signatures, repo-relative `file:line` sites, and relative packet filenames only. Zero ROM titles, filenames, cart IDs, 12+ hex hashes, or absolute paths.",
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
        raw_sig = str(pkt.get("signature") or S.UNKNOWN_DIAGNOSTIC)
        safe_sig = raw_sig if S.is_allowed_public_signature(raw_sig) else S.UNKNOWN_DIAGNOSTIC
        sig = safe_sig.replace("|", "\\|")
        safe_sites = [s for s in (S.sanitize_repo_site(x) for x in pkt.get("suspected_sites") or []) if s]
        sites = ", ".join(f"`{s}`" for s in safe_sites[:3]) or "-"
        pkt_rel = f"{pkt['cluster_id']}.json"
        lines.append(
            f"| {rank} | `{pkt['cluster_id']}` | `{pkt['lane']}` | {pkt['roms_affected']} "
            f"| `{sig}` | {sites} | `{pkt_rel}` |"
        )
    lines.append("")
    for pkt in packets:
        safe_sub = S.sanitize_sub_breakdown(pkt.get("sub_breakdown") or {})
        if safe_sub:
            summary = json.dumps(safe_sub, sort_keys=True)
            lines.append(f"- **`{pkt['cluster_id']}`** ({pkt['roms_affected']} ROMs): sub-breakdown `{summary}`")
    return "\n".join(lines) + "\n"


def _validate_repro_target(
    lane: str,
    rep: dict[str, Any],
    *,
    aliases: dict[str, str],
    blind_keys: set[str],
    blind_paths: set[str],
) -> str | None:
    """Validate representative metadata, replay path, argv, and env against expanded #455 exclusions.
    Returns an error reason string if refused, or None if safe to execute."""
    blind_prefixes = {k[:12] for k in blind_keys if len(k) >= 12}

    sha = str(rep.get("sha256") or "").lower()
    rom_key = str(rep.get("rom_key") or "").lower()
    rom_path = rep.get("rom_path")
    if not S.HEX64.fullmatch(sha):
        return "unresolved representative (missing valid sha256)"
    if rom_key and not S.HEX64.fullmatch(rom_key):
        return "malformed representative rom_key"
    resolved_keys = {sha, aliases.get(sha, sha)}
    if rom_key:
        resolved_keys.update((rom_key, aliases.get(rom_key, rom_key)))
    if resolved_keys & blind_keys:
        return "#455 blind ROM sha/alias in packet"

    if reason := S.verify_rom_on_disk(rom_path, sha, aliases, blind_keys, blind_paths):
        return reason

    def check_string_for_blind_sha(val: str) -> bool:
        low = val.lower()
        for m in re.finditer(r"[0-9a-f]{64}", low):
            h = m.group(0)
            if h in blind_keys or aliases.get(h, h) in blind_keys:
                return True
        return False

    def check_path_candidate(val: str, *, is_rom: bool = False, is_replay: bool = False) -> str | None:
        if not val or val.strip() == "<missing-rom-path>":
            return "unresolved path placeholder in repro arguments/env" if is_rom else None
        if check_string_for_blind_sha(val):
            return "#455 blind ROM sha referenced in repro arguments/env"
        cpaths = S.canonical_paths(val)
        if cpaths & blind_paths or any(bp in val for bp in blind_paths if len(bp) >= 6):
            return "#455 blind ROM path referenced in repro arguments/env"
        if is_rom or ROM_EXT_RE.search(val):
            if reason := S.verify_rom_on_disk(val, sha, aliases, blind_keys, blind_paths):
                return f"{reason} (referenced in repro arguments/env)"
        if is_replay or "/runs/" in val or "/aot-parity/" in val or "pads-600f.json" in val:
            parts = Path(os.path.expanduser(val)).parts
            for part in parts:
                pl = part.lower()
                for pref in blind_prefixes:
                    if pl == pref or pl.startswith(f"{pref}-") or pl.startswith(f"{pref}."):
                        return "#455 blind ROM replay path referenced in repro arguments/env"
        return None

    replay_path = rep.get("replay_path")
    if replay_path is not None:
        if not isinstance(replay_path, str) or not replay_path.strip():
            return "malformed replay_path in representative"
        if reason := check_path_candidate(replay_path, is_replay=True):
            return reason

    argv = rep.get("repro_argv")
    if not isinstance(argv, list) or not argv or not all(isinstance(a, str) for a in argv):
        return f"slot {rep.get('slot')} missing valid repro_argv"

    expect_flag: str | None = None
    for idx, arg in enumerate(argv):
        if expect_flag is not None:
            is_rom = expect_flag in ROM_PATH_FLAGS
            is_replay = expect_flag in REPLAY_PATH_FLAGS
            if reason := check_path_candidate(arg, is_rom=is_rom, is_replay=is_replay):
                return reason
            expect_flag = None
            continue
        if arg in PATH_FLAGS:
            expect_flag = arg
            continue
        if "=" in arg and arg.startswith("-"):
            flag_name, flag_val = arg.split("=", 1)
            if flag_name in PATH_FLAGS:
                if reason := check_path_candidate(
                    flag_val,
                    is_rom=(flag_name in ROM_PATH_FLAGS),
                    is_replay=(flag_name in REPLAY_PATH_FLAGS),
                ):
                    return reason
                continue
        if idx > 0 and not arg.startswith("-"):
            # Positional argument: validate against blind paths, ROM hashes, and replay prefixes.
            if reason := check_path_candidate(arg, is_rom=bool(ROM_EXT_RE.search(arg))):
                return reason
        elif check_string_for_blind_sha(arg):
            return "#455 blind ROM sha referenced in repro_argv"

    env_extra = rep.get("repro_env") or {}
    if not isinstance(env_extra, dict):
        return "malformed repro_env"
    for k, v in env_extra.items():
        ks, vs = str(k), str(v)
        if reason := check_path_candidate(vs, is_rom=(ks in ROM_ENV_KEYS or "ROM" in ks.upper())):
            return reason

    if lane == "aot-parity":
        if not replay_path:
            return "aot-parity representative missing replay_path"
        if "compare" not in argv or "--replay" not in argv or "--aot-bin" not in argv or "--dynamic-bin" not in argv:
            return "aot-parity repro must invoke two-arm parity comparison runner with --replay, --aot-bin, and --dynamic-bin"

    return None


def bundle(args: argparse.Namespace) -> int:
    nightly_home = Path(args.nightly_home).expanduser()
    night_dir = nightly_home / args.night
    if not night_dir.is_dir():
        print(f"cluster-packet: night directory not found: {night_dir}", file=sys.stderr)
        return 2
    ledger_dir = Path(args.ledger_dir).expanduser()
    index_path = Path(args.index).expanduser()
    excl_path = Path(args.exclusions).expanduser()
    denylist_path = Path(args.title_denylist).expanduser()

    try:
        _load_title_denylist(denylist_path)
        blind_keys, blind_paths, aliases, index, full_index = S.resolve_exclusion_context(
            excl_path, ledger_dir, index_path
        )
    except RuntimeError as err:
        print(f"cluster-packet: {err}", file=sys.stderr)
        return 2

    out_dir = private_dir(Path(args.out or (nightly_home.parent / "packets" / args.night)).expanduser())

    sha = night_sha(night_dir)
    bins = S.resolve_cached_binaries(night_dir, sha, {
        "fn64-discover": args.discover_bin,
        "stage-d": args.stage_d_bin,
        "k10-probe": args.k10_bin,
    })
    stage_a_timings = S.load_stage_a_timings(ledger_dir, aliases)

    raw_packets: list[dict[str, Any]] = []
    try:
        if args.lane in ("all", "stage-a"):
            raw_packets.extend(S.extract_stage_a_clusters(
                night_dir, index, aliases, blind_keys, bins, args.reps, args.enrich_stage_a,
                blind_paths=blind_paths, stage_a_timings=stage_a_timings,
            ))
        if args.lane in ("all", "stage-d"):
            raw_packets.extend(S.extract_stage_d_clusters(
                night_dir, index, aliases, blind_keys, bins, args.reps,
                blind_paths=blind_paths,
            ))
        if args.lane in ("all", "aot-parity"):
            raw_packets.extend(S.extract_aot_parity_clusters(
                night_dir, index, aliases, blind_keys, bins, args.reps,
                blind_paths=blind_paths, out_dir=out_dir, fn64_sha=sha,
            ))

        eligible = [p for p in raw_packets if p["roms_affected"] >= args.min_cluster and p.get("representatives")]
        eligible.sort(key=lambda p: (-p["roms_affected"], p["lane"], p["cluster_id"]))

        # Final belt-and-suspenders guard: verify ALL representatives before writing any packet.
        for pkt in eligible:
            for rep in pkt["representatives"]:
                if reason := _validate_repro_target(
                    pkt["lane"], rep, aliases=aliases, blind_keys=blind_keys, blind_paths=blind_paths
                ):
                    raise RuntimeError(f"FATAL: representative failed safety guard before serialization: {reason}")

        generated_at = datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")
        canary_file = str(Path(args.canaries).expanduser())
        pending_docs: list[tuple[Path, dict[str, Any]]] = []
        for pkt in eligible:
            pkt_path = out_dir / f"{pkt['cluster_id']}.json"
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
            pending_docs.append((pkt_path, doc))

        written = [doc for _, doc in pending_docs]
        ranking_md = render_ranking_public(
            night=args.night, fn64_sha=sha, lane=args.lane,
            min_cluster=args.min_cluster, packets=written,
        )
        assert_public_sanitized(ranking_md, full_index, denylist_path=denylist_path)
    except RuntimeError as err:
        print(f"cluster-packet: {err}", file=sys.stderr)
        return 2

    for pkt_path, doc in pending_docs:
        write_private(pkt_path, json.dumps(doc, indent=2, sort_keys=True) + "\n")
    write_private(out_dir / "ranking-public.md", ranking_md)
    print(f"cluster-packet: wrote {len(written)} packet(s) and ranking-public.md to {out_dir}")
    return 0


def run_repro(args: argparse.Namespace) -> int:
    pkt_path = Path(args.packet).expanduser()
    if not pkt_path.is_file():
        print(f"cluster-packet repro: packet not found: {pkt_path}", file=sys.stderr)
        return 2
    try:
        doc = json.loads(pkt_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as err:
        print(f"cluster-packet repro: unreadable packet {pkt_path}: {err}", file=sys.stderr)
        return 2
    if not isinstance(doc, dict) or doc.get("schema") != PACKET_SCHEMA:
        print(f"cluster-packet repro: unexpected schema {doc.get('schema') if isinstance(doc, dict) else type(doc).__name__!r}",
              file=sys.stderr)
        return 2

    excl_path = Path(args.exclusions).expanduser()
    ledger_dir = Path(args.ledger_dir).expanduser()
    index_path = Path(args.index).expanduser()
    try:
        blind_keys, blind_paths, aliases, _index, _full_index = S.resolve_exclusion_context(
            excl_path, ledger_dir, index_path
        )
    except RuntimeError as err:
        print(f"cluster-packet repro: {err}", file=sys.stderr)
        return 2

    reps = doc.get("representatives") or []
    if args.all_reps:
        chosen = list(reps)
    else:
        chosen = [r for r in reps if r.get("slot") == args.slot]
    if not chosen:
        print(f"cluster-packet repro: no representative matches slot={args.slot!r}", file=sys.stderr)
        return 2

    lane = str(doc.get("lane") or "")
    worst_rc = 0
    for rep in chosen:
        if reason := _validate_repro_target(
            lane, rep, aliases=aliases, blind_keys=blind_keys, blind_paths=blind_paths
        ):
            print(f"cluster-packet repro: REFUSED: {reason}", file=sys.stderr)
            return 2
        rom_path = rep.get("rom_path")
        argv = rep["repro_argv"]
        env_extra = rep.get("repro_env") or {}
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
    ap.add_argument("--exclusions", "--blind-manifest", dest="exclusions", default=str(S.DEFAULT_EXCLUSIONS))
    ap.add_argument("--title-denylist", default=str(S.DEFAULT_TITLE_DENYLIST))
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
    ap.add_argument("--exclusions", "--blind-manifest", dest="exclusions", default=str(S.DEFAULT_EXCLUSIONS))
    ap.add_argument("--ledger-dir", default=str(S.DEFAULT_LEDGER_DIR))
    ap.add_argument("--index", default=str(S.DEFAULT_INDEX))
    return ap


def main(argv: list[str] | None = None) -> int:
    argv = list(sys.argv[1:] if argv is None else argv)
    if argv and argv[0] == "repro":
        return run_repro(build_repro_parser().parse_args(argv[1:]))
    return bundle(build_bundle_parser().parse_args(argv))


if __name__ == "__main__":
    raise SystemExit(main())
