"""Data loaders, #455 blind-ROM exclusions, allowlisted sanitizers, and cluster extractors
for tools/cluster-packet.py."""
from __future__ import annotations

import hashlib
import json
import os
import re
import shlex
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

TOOLS_DIR = Path(__file__).resolve().parent
PM_STATE = Path.home() / ".local/state/pm"
DEFAULT_NIGHTLY_HOME = Path(os.environ.get("FN64_NIGHTLY_HOME", PM_STATE / "fn64-corpus-audit/nightly"))
DEFAULT_LEDGER_DIR = Path(os.environ.get("FN64_LEDGER_DIR", PM_STATE / "fn64-corpus-ledger"))
DEFAULT_INDEX = Path(os.environ.get("FN64_LEDGER_INDEX", PM_STATE / "fn64-corpus-audit/wave2/authorized-index-usa-full.json"))
DEFAULT_EXCLUSIONS = Path(os.environ.get("FN64_BLIND_EXCLUSIONS", PM_STATE / "fn64-corpus-audit/697/scout-paths.json"))
DEFAULT_CANARIES = PM_STATE / "fn64-corpus-audit/canaries-v1.json"
DEFAULT_TITLE_DENYLIST = Path(
    os.environ.get("FN64_TITLE_DENYLIST", PM_STATE / "fn64-corpus-audit/clean-room/title-denylist.json")
)

HEX64 = re.compile(r"^[0-9a-f]{64}$")
HEX12_RE = re.compile(r"(?<![A-Za-z0-9])[0-9a-fA-F]{12,}(?![A-Za-z0-9])|_[0-9a-fA-F]{12,}")
ROM_EXT_RE = re.compile(r"\.(?:z64|v64|n64|ndd|rom)\b", re.IGNORECASE)
REPO_SITE_RE = re.compile(r"(?:^|[/\\])((?:crates|tools)/[A-Za-z0-9_./-]+)(?::(\d+))?(?::\d+)?$")

FAST_REP_SECS = 10.0
MIN_BLIND_EXCLUSIONS = 4

UNKNOWN_DIAGNOSTIC = "unknown-diagnostic"

# Closed allowlist of public Stage A categories and sub-breakdown keys.
ALLOWED_STAGE_A_SIGNATURES = frozenset({
    "N unsupported destination(s) block a full-game gate",
    "sharding bank <BANK>: MissingArchitecturalDelayWord { pc: <N> }",
    "recovering complete overlay load recipes: NoUniqueAdmittedTable { admitted: <N> }",
    "composing snapshot banks: AmbiguousOsCreateThreadBinding",
    "stage-a:timeout",
    UNKNOWN_DIAGNOSTIC,
})

ALLOWED_UNSUPPORTED_REASONS = frozenset({
    "in_exact_owner",
    "in_proven_block",
    "open_indirect_site",
    "bounded_indirect_site",
    "mapped_not_proven_code",
    "proven_code_no_owner",
    "into_proven_data",
    "outside_all_mappings",
    UNKNOWN_DIAGNOSTIC,
})

ALLOWED_STAGE_A_SUB_KEYS = frozenset({
    "n=1",
    "n=2-5",
    "n=6-20",
    "n=21+",
    "boot",
    "recovered_overlay",
    "other",
    "by_reason",
})

# Closed allowlist of Stage D blockers & sub-breakdown buckets (tools/stage-d/stage_d.py).
ALLOWED_STAGE_D_BLOCKERS = frozenset({
    "late_input_ignored",
    "static_screen",
    "audio_silent",
    "input_ignored",
    "stalled",
    "stalled_black",
    "polling_stopped",
    "never_polled",
    "no_delivered_input",
    "nondeterministic",
    "late_response",
    "short_run",
    "timeout",
    "probe_timeout",
    "probe_missing",
    "control_missing",
    "no_record",
})

ALLOWED_STAGE_D_SUB_BUCKETS = frozenset({
    "no_divergence",
    "responds",
    "late_response",
    "nondeterministic",
    "no_delivered_input",
    "muted_run_failed",
    "ai_active",
    "ai_inactive",
    "early_crash",
    "late_crash",
    "unknown",
})

# Closed allowlist of AOT parity statuses (tools/corpus-ledger/nightly_aot_parity.py).
ALLOWED_AOT_PARITY_STATUSES = frozenset({
    "aot_crash",
    "dynamic_crash",
    "counter_mismatch",
    "frame_divergence",
    "build_refused",
    "build_error",
    "missing_replay",
    "aot_timeout",
    "dynamic_timeout",
    "timeout",
})

ALLOWED_PUBLIC_SUB_KEYS = ALLOWED_STAGE_A_SUB_KEYS | ALLOWED_STAGE_D_SUB_BUCKETS | ALLOWED_UNSUPPORTED_REASONS

SUSPECTED_SITES: dict[str, list[str]] = {
    "stage-a.unsupported-destinations": [
        "crates/fn64-discover/src/commands/gate_rom_recompile.rs:379",
        "crates/fn64-discover-core/src/closure.rs:1188",
        "crates/fn64-discover-core/src/pi_dma/boot_wrappers.rs",
    ],
    "stage-a.missing-delay-word": [
        "crates/fn64-discover-core/src/block_pack/mod.rs:1311",
        "crates/fn64-discover/src/commands/gate_rom_recompile.rs:1422",
        "crates/fn64-cpu-runtime-codegen/src/emit/mod.rs:732",
    ],
    "stage-a.no-unique-admitted-table": [
        "crates/fn64-discover/src/commands/gate_rom_recompile.rs:1033",
        "crates/fn64-discover-core/src/overlay_recipe.rs:245",
    ],
    "stage-a.ambiguous-os-create-thread": ["crates/fn64-discover-core/src/snapshot/mod.rs:414"],
    "stage-d.late-input-ignored": [
        "tools/stage-d/policy/explore.toml:25",
        "tools/stage-d/stage_d.py:165",
        "tools/stage-d/criteria.toml:14",
    ],
    "stage-d.static-screen": ["tools/stage-d/criteria.toml:25", "tools/stage-d/stage_d.py:141"],
    "stage-d.audio-silent": ["crates/fn64-audio/src/lib.rs", "crates/fn64-abi/src/task_dispatch/lifecycle.rs"],
    "stage-d.input-ignored": ["tools/stage-d/policy/explore.toml:25", "crates/fn64-runtime/src/device/fabric.rs"],
    "stage-d.stalled-black": ["crates/fn64-abi/src/task_dispatch/lifecycle.rs"],
}


def canonical_paths(raw: str) -> set[str]:
    """Both realpath and abspath forms of a path, so symlinks and non-existent paths match."""
    if not raw or not isinstance(raw, str):
        return set()
    expanded = os.path.expanduser(raw)
    return {os.path.realpath(expanded), os.path.abspath(expanded)}


def sanitize_repo_site(site: str | None) -> str | None:
    """Allow only repo-relative `crates/...` or `tools/...` locations (optional `:line`)."""
    if not site or not isinstance(site, str):
        return None
    cleaned = site.strip().replace("\\", "/")
    m = REPO_SITE_RE.search(cleaned)
    if not m:
        return None
    rel, line = m.group(1), m.group(2)
    parts = rel.split("/")
    if not parts or parts[0] not in ("crates", "tools") or ".." in parts or "." in parts:
        return None
    if HEX12_RE.search(rel) or ROM_EXT_RE.search(rel):
        return None
    return f"{rel}:{line}" if line else rel


def is_allowed_public_signature(sig: str) -> bool:
    """Verify a signature is strictly from the closed public allowlist."""
    if not isinstance(sig, str) or not sig:
        return False
    if sig in ALLOWED_STAGE_A_SIGNATURES:
        return True
    if sig.startswith("stage-d:"):
        tail = sig[len("stage-d:"):]
        return tail in ALLOWED_STAGE_D_BLOCKERS or tail == UNKNOWN_DIAGNOSTIC
    if sig.startswith("stage-d crash at "):
        site = sig[len("stage-d crash at "):]
        return site == UNKNOWN_DIAGNOSTIC or sanitize_repo_site(site) == site
    if sig.startswith("aot-600f:"):
        tail = sig[len("aot-600f:"):]
        return tail in ALLOWED_AOT_PARITY_STATUSES or tail == UNKNOWN_DIAGNOSTIC
    if sig.startswith("aot-600f crash at "):
        site = sig[len("aot-600f crash at "):]
        return site == UNKNOWN_DIAGNOSTIC or sanitize_repo_site(site) == site
    return False


def sanitize_sub_breakdown(sub: dict[str, Any]) -> dict[str, Any]:
    """Filter sub-breakdown keys strictly through the closed public allowlist."""
    out: dict[str, Any] = {}
    for k, v in (sub or {}).items():
        if k == "by_reason" and isinstance(v, dict):
            reasons: dict[str, int] = {}
            for rk, rv in v.items():
                norm_k = rk if rk in ALLOWED_UNSUPPORTED_REASONS else UNKNOWN_DIAGNOSTIC
                reasons[norm_k] = reasons.get(norm_k, 0) + int(rv)
            if reasons:
                out["by_reason"] = dict(sorted(reasons.items()))
        elif k in ALLOWED_PUBLIC_SUB_KEYS and isinstance(v, int) and not isinstance(v, bool):
            out[k] = v
    return dict(sorted(out.items()))


def load_blind_exclusions(path: Path, *, require_min_four: bool = True) -> tuple[set[str], set[str]]:
    """Load #455 sealed blind ROM SHA-256s and canonical paths. Always fails closed when
    missing, unreadable, malformed, or containing fewer than 4 distinct ROM entries."""
    if not path.is_file():
        raise RuntimeError(f"blind-ROM exclusion manifest not found: {path}")
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as err:
        raise RuntimeError(f"unreadable blind-ROM exclusion manifest {path}: {err}") from None
    if not isinstance(doc, dict):
        raise RuntimeError(f"malformed blind-ROM exclusion manifest {path}: expected JSON object")

    if "strict_exclusions_for_697" in doc:
        block = doc["strict_exclusions_for_697"]
        if not isinstance(block, dict):
            raise RuntimeError(
                f"malformed blind-ROM exclusion manifest {path}: strict_exclusions_for_697 must be an object"
            )
        source = block
    else:
        source = doc

    shas: set[str] = set()
    paths: set[str] = set()
    sha_keys = (
        "excluded_unseen_candidate_sha256",
        "quarantined_prefix_only_non_historical_sha256",
        "excluded_sha256",
    )
    path_keys = (
        "excluded_unseen_candidate_paths",
        "quarantined_prefix_only_non_historical_paths",
        "excluded_paths",
    )
    for key in sha_keys:
        if key not in source or source[key] is None:
            continue
        vals = source[key]
        if not isinstance(vals, list):
            raise RuntimeError(f"malformed blind-ROM exclusion manifest {path}: {key} must be a list")
        for x in vals:
            if not isinstance(x, str) or not HEX64.fullmatch(x.lower()):
                raise RuntimeError(f"malformed blind-ROM exclusion manifest {path}: invalid sha256 entry in {key}")
            shas.add(x.lower())
    for key in path_keys:
        if key not in source or source[key] is None:
            continue
        vals = source[key]
        if not isinstance(vals, list):
            raise RuntimeError(f"malformed blind-ROM exclusion manifest {path}: {key} must be a list")
        for x in vals:
            if not isinstance(x, str) or not x.strip():
                raise RuntimeError(f"malformed blind-ROM exclusion manifest {path}: invalid path entry in {key}")
            paths.update(canonical_paths(x))

    if require_min_four and len(shas) < MIN_BLIND_EXCLUSIONS:
        raise RuntimeError(
            f"blind-ROM exclusion manifest {path} has {len(shas)} distinct ROM SHA-256 entries; "
            f"expected >= {MIN_BLIND_EXCLUSIONS}"
        )
    return shas, paths


def load_aliases(ledger_dir: Path) -> dict[str, str]:
    """Read-only raw_sha256 -> normalized rom_key map from ledger.sqlite."""
    db = ledger_dir / "ledger.sqlite"
    if not db.is_file():
        return {}
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        return {
            str(r[0]).lower(): str(r[1]).lower()
            for r in conn.execute("SELECT raw_sha256, rom_key FROM rom_alias")
            if r[0] and r[1]
        }
    except sqlite3.Error:
        return {}
    finally:
        conn.close()


def load_stage_a_timings(ledger_dir: Path, aliases: dict[str, str]) -> dict[str, float]:
    """Read-only latest Stage A `cpu_s` timings from ledger.sqlite for fallback when reused rows omit `secs`."""
    db = ledger_dir / "ledger.sqlite"
    if not db.is_file():
        return {}
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        rows = conn.execute(
            "SELECT x.rom_sha256, x.cpu_s FROM results x JOIN runs r USING (run_id) "
            "WHERE r.kind='aot-gate' AND x.cpu_s IS NOT NULL AND x.cpu_s > 0 "
            "ORDER BY r.run_id ASC"
        ).fetchall()
    except sqlite3.Error:
        return {}
    finally:
        conn.close()
    timings: dict[str, float] = {}
    for raw_sha, cpu_s in rows:
        sha = str(raw_sha or "").lower()
        if not sha:
            continue
        sec = float(cpu_s)
        timings[sha] = sec
        timings[aliases.get(sha, sha)] = sec
    return timings


def expand_blind_keys(blind_shas: set[str], aliases: dict[str, str]) -> set[str]:
    out = {s.lower() for s in blind_shas}
    changed = True
    while changed:
        changed = False
        for raw, key in aliases.items():
            r, k = raw.lower(), key.lower()
            if r in out or k in out:
                if r not in out:
                    out.add(r)
                    changed = True
                if k not in out:
                    out.add(k)
                    changed = True
    return out


def _read_raw_index_entries(path: Path) -> list[dict[str, Any]]:
    if not path.is_file():
        return []
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return []
    entries = doc.get("entries") if isinstance(doc, dict) else None
    return [e for e in (entries or []) if isinstance(e, dict)]


def resolve_exclusion_context(
    excl_path: Path,
    ledger_dir: Path,
    index_path: Path,
) -> tuple[set[str], set[str], dict[str, str], dict[str, dict[str, Any]], dict[str, dict[str, Any]]]:
    """Fail-closed load + fixpoint alias/path expansion of #455 blind ROMs BEFORE any clustering or repro.

    Returns:
      - blind_keys: expanded set of all excluded raw SHA-256s and aliased rom_keys
      - blind_paths: expanded set of canonical (realpath + abspath) excluded ROM paths
      - aliases: raw_sha256 -> rom_key map
      - safe_index: non-excluded, path-resolved index entries keyed by lowercase sha256
      - full_index: all index entries (including excluded ones) for public-sanitization checks
    """
    blind_shas, blind_paths = load_blind_exclusions(excl_path, require_min_four=True)
    aliases = load_aliases(ledger_dir)
    raw_entries = _read_raw_index_entries(index_path)

    blind_keys = expand_blind_keys(blind_shas, aliases)
    expanded_paths = set(blind_paths)

    # Fixpoint expansion across aliases and index entries: any match on sha, rom_key, or canonical path
    # excludes the entire equivalence class (raw sha, aliased rom_key, and all twin paths).
    changed = True
    while changed:
        changed = False
        for e in raw_entries:
            sha = str(e.get("sha256") or "").lower()
            if not HEX64.fullmatch(sha):
                continue
            rom_key = aliases.get(sha, sha)
            rom_path = str(e.get("path") or "")
            cpaths = canonical_paths(rom_path) if rom_path else set()
            if sha in blind_keys or rom_key in blind_keys or bool(cpaths & expanded_paths):
                if sha not in blind_keys:
                    blind_keys.add(sha)
                    changed = True
                if rom_key not in blind_keys:
                    blind_keys.add(rom_key)
                    changed = True
                if not cpaths.issubset(expanded_paths):
                    expanded_paths.update(cpaths)
                    changed = True
        new_keys = expand_blind_keys(blind_keys, aliases)
        if len(new_keys) != len(blind_keys):
            blind_keys = new_keys
            changed = True

    safe_index: dict[str, dict[str, Any]] = {}
    full_index: dict[str, dict[str, Any]] = {}
    for e in raw_entries:
        sha = str(e.get("sha256") or "").lower()
        if not HEX64.fullmatch(sha):
            continue
        full_index[sha] = e
        rom_key = aliases.get(sha, sha)
        rom_path = str(e.get("path") or "")
        if not rom_path:
            continue
        cpaths = canonical_paths(rom_path)
        if sha in blind_keys or rom_key in blind_keys or bool(cpaths & expanded_paths):
            continue
        safe_index[sha] = e

    return blind_keys, expanded_paths, aliases, safe_index, full_index


def load_index(path: Path, blind_shas: set[str], blind_paths: set[str]) -> dict[str, dict[str, Any]]:
    out: dict[str, dict[str, Any]] = {}
    for e in _read_raw_index_entries(path):
        sha, rom_path = str(e.get("sha256") or "").lower(), str(e.get("path") or "")
        if not HEX64.fullmatch(sha) or not rom_path:
            continue
        if sha not in blind_shas and not (canonical_paths(rom_path) & blind_paths):
            out[sha] = e
    return out


def verify_rom_on_disk(
    rom_path: str | None,
    expected_sha: str,
    aliases: dict[str, str],
    blind_keys: set[str],
    blind_paths: set[str],
) -> str | None:
    """Fail-closed on-disk ROM validation: file must exist, be readable, not match #455
    exclusions by path or content hash, and match the representative's recorded sha256."""
    if not isinstance(rom_path, str) or not rom_path.strip() or rom_path.strip() == "<missing-rom-path>":
        return "unresolved representative (missing rom_path)"
    if canonical_paths(rom_path) & blind_paths:
        return "#455 blind ROM path"
    p = Path(os.path.expanduser(rom_path))
    if not p.is_file():
        return "target ROM file missing on disk"
    try:
        with p.open("rb") as fh:
            disk_sha = hashlib.file_digest(fh, "sha256").hexdigest().lower()
    except OSError:
        return "target ROM file unreadable on disk"
    if disk_sha in blind_keys or aliases.get(disk_sha, disk_sha) in blind_keys:
        return "#455 blind ROM content hash on disk"
    exp = (expected_sha or "").lower()
    if not HEX64.fullmatch(exp):
        return "unresolved representative (missing valid sha256)"
    if disk_sha != exp:
        return "target ROM on-disk SHA-256 does not match representative sha256"
    return None


def _resolve_verified_member(
    sha: str,
    row_path: str | None,
    index: dict[str, dict[str, Any]],
    aliases: dict[str, str],
    blind_keys: set[str],
    blind_paths: set[str],
) -> tuple[str, str, str] | None:
    """Resolve and verify a non-blind, index-backed ROM before clustering/counting.
    Returns (sha, rom_key, rom_path) or None if excluded or unresolved."""
    sha = (sha or "").lower()
    if not HEX64.fullmatch(sha):
        return None
    rom_key = aliases.get(sha, sha)
    if sha in blind_keys or rom_key in blind_keys:
        return None
    if row_path and (canonical_paths(row_path) & blind_paths):
        return None
    entry = index.get(sha)
    if not isinstance(entry, dict):
        return None
    rom_path = str(entry.get("path") or "")
    if not rom_path or (canonical_paths(rom_path) & blind_paths):
        return None
    return sha, rom_key, rom_path


def resolve_cached_binaries(night_dir: Path, sha: str, overrides: dict[str, str | None]) -> dict[str, str]:
    bins: dict[str, str] = {}
    state_file = night_dir / "state.json"
    if state_file.is_file():
        for k, v in (json.loads(state_file.read_text(encoding="utf-8")).get("binaries") or {}).items():
            if isinstance(v, str) and v:
                bins[k] = v
    queue_file = night_dir.parent / "queue.json"
    if queue_file.is_file() and sha:
        try:
            for job in json.loads(queue_file.read_text(encoding="utf-8")).get("jobs") or []:
                wd = job.get("work_dir")
                if not wd:
                    continue
                if job.get("kind") in ("aot-parity", "perf"):
                    bins.setdefault("aot-work-dir", str(wd))
                    k10_msgs = Path(wd) / "tools" / sha[:12] / "k10.jsonl"
                    if k10_msgs.is_file():
                        bins.setdefault("k10-artifacts", str(k10_msgs))
                msgs = Path(wd) / "tools" / sha[:12] / "discover.jsonl"
                if msgs.is_file():
                    bins.setdefault("discover-artifacts", str(msgs))
                    for line in msgs.read_text(encoding="utf-8").splitlines():
                        m = json.loads(line) if line.strip() else {}
                        if m.get("executable") and m.get("target", {}).get("name") == "fn64-discover":
                            bins.setdefault("fn64-discover", m["executable"])
                            break
        except (OSError, ValueError):
            pass
    for key, val in overrides.items():
        if val:
            bins[key] = val
    return bins


def _slug(text: str, limit: int = 44) -> str:
    return re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")[:limit].rstrip("-") or "unknown"


def _site_slug(site: str) -> str:
    """Collision-free slug keeping crate, immediate parent dir, filename, and line."""
    parts = [p for p in site.replace("\\", "/").split("/") if p]
    crate = parts[1] if len(parts) > 1 and parts[0] in ("crates", "tools") else ""
    tail = parts[-1] if parts else site
    parent = parts[-2] if len(parts) >= 3 and parts[-2] not in ("src", crate) else ""
    return _slug("-".join(p for p in (crate, parent, tail) if p), limit=60)


def _scrub(text: str, rom_path: str | None) -> str:
    return text.replace(rom_path, "<rom>") if rom_path and text else text


def _format_cmd(argv: list[str], env: dict[str, str]) -> str:
    prefix = " ".join(f"{k}={shlex.quote(v)}" for k, v in sorted(env.items()))
    return f"{prefix} {' '.join(shlex.quote(a) for a in argv)}".strip()


def _classify_stage_a(row: dict[str, Any]) -> tuple[str, str, str | None]:
    """Classify Stage A failure into strictly allowlisted public categories only."""
    err = str(row.get("err_tail") or "")
    unsup = row.get("unsupported_destinations") or 0
    if row.get("timeout") or row.get("rc") == -15:
        return "stage-a.timeout", "stage-a:timeout", None
    if "unsupported destination(s) block a full-game gate" in err or (unsup > 0 and not err):
        bucket = "n=1" if unsup == 1 else "n=2-5" if unsup <= 5 else "n=6-20" if unsup <= 20 else "n=21+"
        return "stage-a.unsupported-destinations", "N unsupported destination(s) block a full-game gate", bucket
    if "MissingArchitecturalDelayWord" in err:
        m = re.search(r"sharding bank ([a-zA-Z0-9_]+)", err)
        bank = m.group(1) if m else "other"
        bucket = "boot" if bank == "boot" else ("recovered_overlay" if bank.startswith("recovered_overlay") else "other")
        return "stage-a.missing-delay-word", "sharding bank <BANK>: MissingArchitecturalDelayWord { pc: <N> }", bucket
    if "NoUniqueAdmittedTable" in err:
        return ("stage-a.no-unique-admitted-table",
                "recovering complete overlay load recipes: NoUniqueAdmittedTable { admitted: <N> }", None)
    if "semantic osCreateThread matches" in err or "AmbiguousOsCreateThreadBinding" in err:
        return "stage-a.ambiguous-os-create-thread", "composing snapshot banks: AmbiguousOsCreateThreadBinding", None
    return f"stage-a.{UNKNOWN_DIAGNOSTIC}", UNKNOWN_DIAGNOSTIC, None


def _run_diagnose_cold_unsupported(discover: str, rom_path: str) -> dict[str, Any]:
    try:
        p = subprocess.run([discover, "diagnose-cold-unsupported", rom_path], capture_output=True, text=True, timeout=60)
        if p.returncode == 0:
            for line in p.stdout.splitlines():
                if line.strip().startswith("{"):
                    doc = json.loads(line)
                    reasons: dict[str, int] = {}
                    for d in doc.get("unsupported_destinations") or []:
                        r = str(d.get("reason") or UNKNOWN_DIAGNOSTIC)
                        norm_r = r if r in ALLOWED_UNSUPPORTED_REASONS else UNKNOWN_DIAGNOSTIC
                        reasons[norm_r] = reasons.get(norm_r, 0) + 1
                    return {
                        "selected_strategy": doc.get("selected_strategy"),
                        "proven_bank_count": doc.get("proven_bank_count"),
                        "reason_counts": dict(sorted(reasons.items())),
                        "unsupported_count": len(doc.get("unsupported_destinations") or []),
                    }
        return {"error": f"exit {p.returncode}"}
    except (OSError, ValueError, subprocess.TimeoutExpired) as err:
        return {"error": str(err)[:160]}


def _effective_stage_a_secs(
    row: dict[str, Any],
    sha: str,
    rom_key: str,
    cached_timings: dict[str, float] | None,
) -> float | None:
    for field in ("secs", "cpu_s", "elapsed"):
        val = row.get(field)
        if isinstance(val, (int, float)) and not isinstance(val, bool) and val >= 0:
            return float(val)
    if cached_timings:
        if sha in cached_timings:
            return cached_timings[sha]
        if rom_key in cached_timings:
            return cached_timings[rom_key]
    return None


def _stage_a_sort_key(row: dict[str, Any], effective_secs: float | None, sha: str) -> tuple:
    """Prefer reps that genuinely run in <10s, then smallest unsupported count / fastest runtime."""
    unsup = int(row.get("unsupported_destinations") or 0)
    code_bytes = int(row.get("emitted_code_bytes") or 10**12)
    if effective_secs is not None and effective_secs < FAST_REP_SECS:
        return (0, unsup, effective_secs, code_bytes, sha)
    if effective_secs is not None:
        return (1, effective_secs, unsup, code_bytes, sha)
    return (2, unsup, 1e9, code_bytes, sha)


def extract_stage_a_clusters(
    night_dir: Path,
    index: dict[str, dict[str, Any]],
    aliases: dict[str, str],
    blind_keys: set[str],
    bins: dict[str, str],
    reps_limit: int,
    enrich: bool,
    *,
    blind_paths: set[str] | None = None,
    stage_a_timings: dict[str, float] | None = None,
) -> list[dict[str, Any]]:
    path = night_dir / "stage-a" / "aot-gate.jsonl"
    if not path.is_file():
        return []
    bpaths = blind_paths or set()
    groups: dict[str, dict[str, Any]] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        row = json.loads(line)
        if row.get("passed") or (row.get("rc") == 0 and not row.get("timeout")):
            continue
        verified = _resolve_verified_member(
            str(row.get("sha256") or ""),
            row.get("path") or row.get("rom_path"),
            index, aliases, blind_keys, bpaths,
        )
        if verified is None:
            continue
        sha, rom_key, rom_path = verified
        cid, sig, sub = _classify_stage_a(row)
        sites = [s for s in (sanitize_repo_site(x) for x in SUSPECTED_SITES.get(cid, [])) if s]
        g = groups.setdefault(cid, {
            "cluster_id": cid, "lane": "stage-a", "signature": sig,
            "suspected_sites": sites, "by_key": {},
        })
        eff_secs = _effective_stage_a_secs(row, sha, rom_key, stage_a_timings)
        sort_key = _stage_a_sort_key(row, eff_secs, sha)
        if rom_key not in g["by_key"] or sort_key < g["by_key"][rom_key][0]:
            g["by_key"][rom_key] = (sort_key, sha, rom_key, rom_path, eff_secs, row, sub)

    discover, artifacts = bins.get("fn64-discover", "fn64-discover"), bins.get("discover-artifacts")
    packets: list[dict[str, Any]] = []
    for g in groups.values():
        members = sorted(g["by_key"].values(), key=lambda x: x[0])
        sub_counts: dict[str, Any] = {}
        reason_counts: dict[str, int] = {}
        for _, _, _, _, _, row, sub in members:
            if sub and sub in ALLOWED_STAGE_A_SUB_KEYS:
                sub_counts[sub] = sub_counts.get(sub, 0) + 1
            for rk, rv in ((row.get("unsupported_destination_reasons") or {}).get("by_reason") or {}).items():
                norm_rk = rk if rk in ALLOWED_UNSUPPORTED_REASONS else UNKNOWN_DIAGNOSTIC
                reason_counts[norm_rk] = reason_counts.get(norm_rk, 0) + int(rv)
        if reason_counts:
            sub_counts["by_reason"] = dict(sorted(reason_counts.items()))
        reps = []
        for idx_num, (_, sha, rom_key, rom_path, eff_secs, row, _) in enumerate(members[:reps_limit], 1):
            env = {"FN64_DISCOVER_ROM": rom_path, "FN64_RECOMPILE_JOBS": "2"}
            if artifacts:
                env["FN64_CARGO_ARTIFACTS"] = artifacts
            argv = [discover, "gate-rom-recompile"]
            diag: dict[str, Any] = {
                k: row.get(k) for k in ("unsupported_destinations", "banks", "dynamic_mips_destinations")
            }
            if row.get("unsupported_destination_reasons"):
                diag["unsupported_destination_reasons"] = row["unsupported_destination_reasons"]
            if enrich and g["cluster_id"] == "stage-a.unsupported-destinations" and Path(discover).is_file():
                if reason := verify_rom_on_disk(rom_path, sha, aliases, blind_keys, bpaths):
                    raise RuntimeError(f"FATAL: refusing Stage A enrichment for {sha[:12]}: {reason}")
                diag["cold_unsupported_diagnostic"] = _run_diagnose_cold_unsupported(discover, rom_path)
            reps.append({
                "slot": f"rep{idx_num}", "sha256": sha, "rom_key": rom_key, "rom_path": rom_path,
                "baseline_secs": eff_secs, "exact_error": _scrub(str(row.get("err_tail") or ""), rom_path),
                "diagnostic_payload": diag, "repro_argv": argv, "repro_env": env, "repro_cmd": _format_cmd(argv, env),
            })
        packets.append({
            "cluster_id": g["cluster_id"], "lane": "stage-a", "roms_affected": len(members),
            "signature": g["signature"], "suspected_sites": g["suspected_sites"],
            "sub_breakdown": sanitize_sub_breakdown(sub_counts), "representatives": reps,
        })
    return packets


def _stage_d_sub_bucket(blocker: str, v: dict[str, Any]) -> str | None:
    if blocker == "late_input_ignored":
        verdict = str((v.get("probe_detail") or {}).get("verdict") or "unknown")
        return verdict if verdict in ALLOWED_STAGE_D_SUB_BUCKETS else "unknown"
    if blocker == "audio_silent" and (ai := (v.get("late") or {}).get("ai_fraction")) is not None:
        return "ai_active" if ai >= 0.5 else "ai_inactive"
    return None


def extract_stage_d_clusters(
    night_dir: Path,
    index: dict[str, dict[str, Any]],
    aliases: dict[str, str],
    blind_keys: set[str],
    bins: dict[str, str],
    reps_limit: int,
    *,
    blind_paths: set[str] | None = None,
) -> list[dict[str, Any]]:
    path = night_dir / "stage-d" / "verdicts.json"
    if not path.is_file():
        return []
    verdicts = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(verdicts, dict):
        return []
    bpaths = blind_paths or set()
    groups: dict[str, dict[str, Any]] = {}
    for raw_sha, v in verdicts.items():
        if not isinstance(v, dict) or v.get("d2"):
            continue
        verified = _resolve_verified_member(
            raw_sha,
            v.get("path") or v.get("rom_path"),
            index, aliases, blind_keys, bpaths,
        )
        if verified is None:
            continue
        sha, rom_key, rom_path = verified
        blocker = str(v.get("blocker") or "")
        crash = v.get("crash") if isinstance(v.get("crash"), dict) else None
        if blocker.startswith(("crash:", "late_crash:", "probe_crash:")) or crash is not None:
            raw_site = crash.get("site") if crash else (blocker.split(":", 1)[1] if ":" in blocker else None)
            clean_site = sanitize_repo_site(str(raw_site) if raw_site else None)
            if clean_site:
                cid = f"stage-d.crash.{_site_slug(clean_site)}"
                sig = f"stage-d crash at {clean_site}"
                sites = [clean_site]
            else:
                cid = f"stage-d.crash.{UNKNOWN_DIAGNOSTIC}"
                sig = f"stage-d crash at {UNKNOWN_DIAGNOSTIC}"
                sites = []
            sub = "late_crash" if blocker.startswith("late_") else "early_crash"
            sort_key = (int(crash["field"]) if crash and isinstance(crash.get("field"), int) else 10**9,
                        int(index.get(sha, {}).get("size") or 10**12), sha)
        elif blocker in ALLOWED_STAGE_D_BLOCKERS:
            cid = f"stage-d.{_slug(blocker)}"
            sig = f"stage-d:{blocker}"
            sites = [s for s in (sanitize_repo_site(x) for x in SUSPECTED_SITES.get(cid, [])) if s]
            sub = _stage_d_sub_bucket(blocker, v)
            d1_div = (v.get("d1_detail") or {}).get("divergence")
            sort_key = (int(d1_div) if isinstance(d1_div, int) else 10**9,
                        int(index.get(sha, {}).get("size") or 10**12), sha)
        else:
            cid = f"stage-d.{UNKNOWN_DIAGNOSTIC}"
            sig = f"stage-d:{UNKNOWN_DIAGNOSTIC}"
            sites, sub = [], None
            sort_key = (10**9, int(index.get(sha, {}).get("size") or 10**12), sha)
        g = groups.setdefault(cid, {
            "cluster_id": cid, "lane": "stage-d", "signature": sig, "suspected_sites": sites, "by_key": {},
        })
        if rom_key not in g["by_key"] or sort_key < g["by_key"][rom_key][0]:
            g["by_key"][rom_key] = (sort_key, sha, rom_key, rom_path, v, sub)

    sd_bin, policy_path = bins.get("stage-d", "fn64-stage-d"), str(night_dir / "src/tools/stage-d/policy/explore.toml")
    packets: list[dict[str, Any]] = []
    for g in groups.values():
        members = sorted(g["by_key"].values(), key=lambda x: x[0])
        sub_counts: dict[str, int] = {}
        for _, _, _, _, _, sub in members:
            if sub and sub in ALLOWED_STAGE_D_SUB_BUCKETS:
                sub_counts[sub] = sub_counts.get(sub, 0) + 1
        reps = []
        for idx_num, (_, sha, rom_key, rom_path, v, _) in enumerate(members[:reps_limit], 1):
            crash = v.get("crash") if isinstance(v.get("crash"), dict) else None
            secs = min(180, max(5, (crash["field"] // 60) + 5)) if crash and isinstance(crash.get("field"), int) and crash["field"] > 0 else 180
            argv = [sd_bin, "--rom", rom_path,
                    "--out-dir", f"/tmp/fn64-repro-{g['cluster_id']}-rep{idx_num}",
                    "--policy", policy_path, "--seconds", str(secs), "--timeout-secs", "120"]
            exact = (f"{crash.get('site')}: {crash.get('message', '')} (field={crash.get('field')})"
                     if crash else f"blocker={v.get('blocker')} d0={v.get('d0')} d1={v.get('d1')} d2_failed={v.get('d2_failed')}")
            reps.append({
                "slot": f"rep{idx_num}", "sha256": sha, "rom_key": rom_key, "rom_path": rom_path,
                "baseline_secs": secs, "exact_error": _scrub(exact, rom_path),
                "diagnostic_payload": {k: v.get(k) for k in ("blocker", "d0", "d1", "fields", "late", "probe_detail", "crash")},
                "repro_argv": argv, "repro_env": {}, "repro_cmd": _format_cmd(argv, {}),
            })
        packets.append({
            "cluster_id": g["cluster_id"], "lane": "stage-d", "roms_affected": len(members),
            "signature": g["signature"], "suspected_sites": g["suspected_sites"],
            "sub_breakdown": sanitize_sub_breakdown(sub_counts), "representatives": reps,
        })
    return packets


def _write_private_json(path: Path, doc: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    os.chmod(path.parent, 0o700)
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.", suffix=".tmp")
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(json.dumps(doc, sort_keys=True) + "\n")
        os.replace(tmp, path)
    except BaseException:
        Path(tmp).unlink(missing_ok=True)
        raise


def _resolve_aot_parity_replay(
    night_dir: Path,
    sha: str,
    row: dict[str, Any],
    out_dir: Path | None,
) -> Path | None:
    """Resolve and ensure a private (0600) replay trace path for an aot-parity representative."""
    candidates: list[Path] = []
    if isinstance(row.get("replay_path"), str) and row["replay_path"]:
        candidates.append(Path(os.path.expanduser(row["replay_path"])))
    candidates.append(night_dir / "aot-parity" / sha[:12] / "pads-600f.json")
    for cand in candidates:
        if cand.is_file():
            try:
                pads = json.loads(cand.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                continue
            if isinstance(pads, list) and len(pads) >= 600:
                if out_dir is not None:
                    dst = out_dir / ".replays" / f"{sha[:12]}-pads-600f.json"
                    _write_private_json(dst, pads)
                    return dst
                os.chmod(cand, 0o600)
                return cand
    driven = night_dir / "stage-d" / "runs" / sha[:12] / "driven" / "run.json"
    if driven.is_file():
        try:
            doc = json.loads(driven.read_text(encoding="utf-8"))
            holds = (doc.get("trace") or {}).get("holds")
            if isinstance(holds, list) and holds:
                pads = [[0, 0, 0] for _ in range(600)]
                for h in holds:
                    for f in range(max(0, int(h["from"])), min(600, int(h["to"]))):
                        pads[f] = [int(h["buttons"]), int(h["stick"][0]), int(h["stick"][1])]
                base_dir = out_dir / ".replays" if out_dir is not None else (night_dir / "aot-parity" / sha[:12])
                dst = base_dir / (f"{sha[:12]}-pads-600f.json" if out_dir is not None else "pads-600f.json")
                _write_private_json(dst, pads)
                return dst
        except (OSError, ValueError, KeyError, TypeError):
            pass
    return None


def extract_aot_parity_clusters(
    night_dir: Path,
    index: dict[str, dict[str, Any]],
    aliases: dict[str, str],
    blind_keys: set[str],
    bins: dict[str, str],
    reps_limit: int,
    *,
    blind_paths: set[str] | None = None,
    out_dir: Path | None = None,
    fn64_sha: str = "",
) -> list[dict[str, Any]]:
    path = night_dir / "aot-parity" / "aot-600f.jsonl"
    if not path.is_file():
        return []
    bpaths = blind_paths or set()
    groups: dict[str, dict[str, Any]] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        row = json.loads(line)
        if row.get("parity_ok"):
            continue
        verified = _resolve_verified_member(
            str(row.get("sha256") or ""),
            row.get("path") or row.get("rom_path"),
            index, aliases, blind_keys, bpaths,
        )
        if verified is None:
            continue
        sha, rom_key, rom_path = verified
        status = str(row.get("parity_status") or "")
        loc = row.get("panic_loc")
        if status == "aot_crash" and loc:
            clean_site = sanitize_repo_site(re.sub(r":\d+$", "", str(loc)))
            if clean_site:
                cid = f"aot-parity.crash.{_site_slug(clean_site)}"
                sig = f"aot-600f crash at {clean_site}"
                sites = [clean_site]
            else:
                cid = f"aot-parity.crash.{UNKNOWN_DIAGNOSTIC}"
                sig = f"aot-600f crash at {UNKNOWN_DIAGNOSTIC}"
                sites = []
        elif status in ALLOWED_AOT_PARITY_STATUSES:
            cid, sig, sites = f"aot-parity.{_slug(status)}", f"aot-600f:{status}", []
        else:
            cid, sig, sites = f"aot-parity.{UNKNOWN_DIAGNOSTIC}", f"aot-600f:{UNKNOWN_DIAGNOSTIC}", []
        g = groups.setdefault(cid, {
            "cluster_id": cid, "lane": "aot-parity", "signature": sig, "suspected_sites": sites, "by_key": {},
        })
        sort_key = (int(row["first_diff_field"]) if isinstance(row.get("first_diff_field"), int) else 10**9,
                    int(index.get(sha, {}).get("size") or 10**12), sha)
        if rom_key not in g["by_key"] or sort_key < g["by_key"][rom_key][0]:
            g["by_key"][rom_key] = (sort_key, sha, rom_key, rom_path, row)

    compare_script = str(TOOLS_DIR / "corpus-ledger" / "nightly_aot_parity.py")
    k10_default = bins.get("k10-probe", "fn64-k10-probe")
    work_dir = bins.get("aot-work-dir")
    discover_bin = bins.get("fn64-discover")
    k10_artifacts = bins.get("k10-artifacts")

    packets: list[dict[str, Any]] = []
    for g in groups.values():
        members = sorted(g["by_key"].values(), key=lambda x: x[0])
        reps = []
        for _, sha, rom_key, rom_path, row in members:
            if len(reps) >= reps_limit:
                break
            replay_path = _resolve_aot_parity_replay(night_dir, sha, row, out_dir)
            if replay_path is None:
                continue
            dyn_bin = str(row.get("dynamic_binary") or k10_default)
            aot_bin = row.get("aot_binary")
            if not aot_bin and work_dir and fn64_sha:
                aot_bin = str(Path(work_dir) / "bin" / fn64_sha[:12] / f"parity-{sha[:12]}")
            if not aot_bin:
                aot_bin = str(night_dir / "aot-parity" / sha[:12] / f"parity-{sha[:12]}")
            preset = str(row.get("preset") or "play-o3-thin")
            argv = [
                sys.executable, compare_script, "compare",
                "--rom", rom_path,
                "--replay", str(replay_path),
                "--dynamic-bin", dyn_bin,
                "--aot-bin", str(aot_bin),
                "--fields", "600",
                "--timeout-secs", "120",
            ]
            if discover_bin and k10_artifacts:
                argv.extend([
                    "--discover-bin", str(discover_bin),
                    "--k10-artifacts", str(k10_artifacts),
                    "--preset", preset,
                ])
            env = {"FN64_ABSENT_N64DD": "1", "FN64_MPROTECT_BARRIER": "1"}
            err_txt = str(row.get("panic_msg") or row.get("err_tail") or row.get("parity_status") or "")
            slot_num = len(reps) + 1
            reps.append({
                "slot": f"rep{slot_num}", "sha256": sha, "rom_key": rom_key, "rom_path": rom_path,
                "replay_path": str(replay_path), "aot_binary": str(aot_bin), "dynamic_binary": dyn_bin,
                "baseline_secs": None, "exact_error": _scrub(err_txt, rom_path),
                "diagnostic_payload": {k: row.get(k) for k in ("parity_status", "first_diff_field", "aot_checkpoints",
                                                               "dynamic_checkpoints", "aot_ms_per_vi", "dynamic_ms_per_vi")},
                "repro_argv": argv, "repro_env": env, "repro_cmd": _format_cmd(argv, env),
            })
        if not reps:
            continue
        packets.append({
            "cluster_id": g["cluster_id"], "lane": "aot-parity", "roms_affected": len(members),
            "signature": g["signature"], "suspected_sites": g["suspected_sites"],
            "sub_breakdown": {}, "representatives": reps,
        })
    return packets
