"""Data loaders, #455 blind-ROM exclusions, and cluster extractors for tools/cluster-packet.py."""
from __future__ import annotations

import json
import os
import re
import shlex
import sqlite3
import subprocess
from pathlib import Path
from typing import Any

PM_STATE = Path.home() / ".local/state/pm"
DEFAULT_NIGHTLY_HOME = Path(os.environ.get("FN64_NIGHTLY_HOME", PM_STATE / "fn64-corpus-audit/nightly"))
DEFAULT_LEDGER_DIR = Path(os.environ.get("FN64_LEDGER_DIR", PM_STATE / "fn64-corpus-ledger"))
DEFAULT_INDEX = Path(os.environ.get("FN64_LEDGER_INDEX", PM_STATE / "fn64-corpus-audit/wave2/authorized-index-usa-full.json"))
DEFAULT_EXCLUSIONS = Path(os.environ.get("FN64_BLIND_EXCLUSIONS", PM_STATE / "fn64-corpus-audit/697/scout-paths.json"))
DEFAULT_CANARIES = PM_STATE / "fn64-corpus-audit/canaries-v1.json"

HEX64 = re.compile(r"^[0-9a-f]{64}$")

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


def load_blind_exclusions(path: Path, *, require_min_four: bool = False) -> tuple[set[str], set[str]]:
    """Load #455 sealed blind ROM SHA-256s and resolved paths. Fails closed on parse errors."""
    if not path.is_file():
        if require_min_four:
            raise RuntimeError(f"blind-ROM exclusion manifest not found: {path}")
        return set(), set()
    try:
        doc = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as err:
        raise RuntimeError(f"unreadable blind-ROM exclusion manifest {path}: {err}") from None
    shas: set[str] = set()
    paths: set[str] = set()
    block = doc.get("strict_exclusions_for_697") if isinstance(doc, dict) else None
    source = block if isinstance(block, dict) else (doc if isinstance(doc, dict) else {})
    for key in ("excluded_unseen_candidate_sha256", "quarantined_prefix_only_non_historical_sha256", "excluded_sha256"):
        shas.update(x.lower() for x in (source.get(key) or []) if isinstance(x, str) and HEX64.match(x.lower()))
    for key in ("excluded_unseen_candidate_paths", "quarantined_prefix_only_non_historical_paths", "excluded_paths"):
        paths.update(os.path.realpath(x) for x in (source.get(key) or []) if isinstance(x, str) and x)
    if require_min_four and len(shas) < 4:
        raise RuntimeError(f"expected >=4 #455 blind-ROM exclusions in {path}, got {len(shas)}")
    return shas, paths


def load_aliases(ledger_dir: Path) -> dict[str, str]:
    """Read-only raw_sha256 -> normalized rom_key map from ledger.sqlite."""
    db = ledger_dir / "ledger.sqlite"
    if not db.is_file():
        return {}
    conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        return {r[0]: r[1] for r in conn.execute("SELECT raw_sha256, rom_key FROM rom_alias")}
    except sqlite3.Error:
        return {}
    finally:
        conn.close()


def expand_blind_keys(blind_shas: set[str], aliases: dict[str, str]) -> set[str]:
    out = set(blind_shas)
    for raw, key in aliases.items():
        if raw in blind_shas or key in blind_shas:
            out.update((raw, key))
    return out


def load_index(path: Path, blind_shas: set[str], blind_paths: set[str]) -> dict[str, dict[str, Any]]:
    if not path.is_file():
        return {}
    out: dict[str, dict[str, Any]] = {}
    for e in json.loads(path.read_text(encoding="utf-8")).get("entries") or []:
        sha, rom_path = str(e.get("sha256") or "").lower(), str(e.get("path") or "")
        if sha and sha not in blind_shas and (not rom_path or os.path.realpath(rom_path) not in blind_paths):
            out[sha] = e
    return out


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
                msgs = Path(wd) / "tools" / sha[:12] / "discover.jsonl" if wd else None
                if msgs and msgs.is_file():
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
    err = str(row.get("err_tail") or "")
    unsup = row.get("unsupported_destinations") or 0
    if "unsupported destination(s) block a full-game gate" in err or (unsup > 0 and not err):
        bucket = "n=1" if unsup == 1 else "n=2-5" if unsup <= 5 else "n=6-20" if unsup <= 20 else "n=21+"
        return "stage-a.unsupported-destinations", "N unsupported destination(s) block a full-game gate", bucket
    if "MissingArchitecturalDelayWord" in err:
        m = re.search(r"sharding bank ([a-zA-Z0-9_]+)", err)
        bank = m.group(1) if m else "other"
        bucket = "boot" if bank == "boot" else ("recovered_overlay" if bank.startswith("recovered_overlay") else bank)
        return "stage-a.missing-delay-word", "sharding bank <BANK>: MissingArchitecturalDelayWord { pc: <N> }", bucket
    if "NoUniqueAdmittedTable" in err:
        return ("stage-a.no-unique-admitted-table",
                "recovering complete overlay load recipes: NoUniqueAdmittedTable { admitted: <N> }", None)
    if "semantic osCreateThread matches" in err or "AmbiguousOsCreateThreadBinding" in err:
        return "stage-a.ambiguous-os-create-thread", "composing snapshot banks: AmbiguousOsCreateThreadBinding", None
    clean = re.sub(r"^gate_rom_recompile:\s*FAILED:\s*", "", err.strip().splitlines()[0] if err.strip() else "unknown")
    norm = re.sub(r"0x[0-9a-fA-F]+", "0xN", re.sub(r"\d+", "<N>", clean))[:120]
    return f"stage-a.{_slug(norm)}", norm, None


def _run_diagnose_cold_unsupported(discover: str, rom_path: str) -> dict[str, Any]:
    try:
        p = subprocess.run([discover, "diagnose-cold-unsupported", rom_path], capture_output=True, text=True, timeout=60)
        if p.returncode == 0:
            for line in p.stdout.splitlines():
                if line.strip().startswith("{"):
                    doc = json.loads(line)
                    reasons: dict[str, int] = {}
                    for d in doc.get("unsupported_destinations") or []:
                        r = str(d.get("reason") or "unknown")
                        reasons[r] = reasons.get(r, 0) + 1
                    return {
                        "selected_strategy": doc.get("selected_strategy"),
                        "proven_bank_count": doc.get("proven_bank_count"),
                        "reason_counts": dict(sorted(reasons.items())),
                        "unsupported_count": len(doc.get("unsupported_destinations") or []),
                    }
        return {"error": f"exit {p.returncode}"}
    except (OSError, ValueError, subprocess.TimeoutExpired) as err:
        return {"error": str(err)[:160]}


def extract_stage_a_clusters(
    night_dir: Path, index: dict[str, dict[str, Any]], aliases: dict[str, str],
    blind_keys: set[str], bins: dict[str, str], reps_limit: int, enrich: bool,
) -> list[dict[str, Any]]:
    path = night_dir / "stage-a" / "aot-gate.jsonl"
    if not path.is_file():
        return []
    groups: dict[str, dict[str, Any]] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        row = json.loads(line)
        if row.get("passed") or (row.get("rc") == 0 and not row.get("timeout")):
            continue
        sha = str(row.get("sha256") or "").lower()
        rom_key = aliases.get(sha, sha)
        if not sha or sha in blind_keys or rom_key in blind_keys:
            continue
        cid, sig, sub = _classify_stage_a(row)
        g = groups.setdefault(cid, {
            "cluster_id": cid, "lane": "stage-a", "signature": sig,
            "suspected_sites": list(SUSPECTED_SITES.get(cid, [])), "by_key": {},
        })
        sort_key = (int(row.get("unsupported_destinations") or 0),
                    float(row["secs"]) if row.get("secs") is not None else 1e9,
                    int(row.get("emitted_code_bytes") or 10**12), sha)
        if rom_key not in g["by_key"] or sort_key < g["by_key"][rom_key][0]:
            g["by_key"][rom_key] = (sort_key, sha, row, sub)

    discover, artifacts = bins.get("fn64-discover", "fn64-discover"), bins.get("discover-artifacts")
    packets: list[dict[str, Any]] = []
    for g in groups.values():
        members = sorted(g["by_key"].values(), key=lambda x: x[0])
        sub_counts: dict[str, Any] = {}
        reason_counts: dict[str, int] = {}
        for _, _, row, sub in members:
            if sub:
                sub_counts[sub] = sub_counts.get(sub, 0) + 1
            for rk, rv in ((row.get("unsupported_destination_reasons") or {}).get("by_reason") or {}).items():
                reason_counts[rk] = reason_counts.get(rk, 0) + int(rv)
        if reason_counts:
            sub_counts["by_reason"] = dict(sorted(reason_counts.items()))
        reps = []
        for idx_num, (_, sha, row, _) in enumerate(members[:reps_limit], 1):
            rom_path = index.get(sha, {}).get("path")
            env = {"FN64_DISCOVER_ROM": rom_path or "<missing-rom-path>", "FN64_RECOMPILE_JOBS": "2"}
            if artifacts:
                env["FN64_CARGO_ARTIFACTS"] = artifacts
            argv = [discover, "gate-rom-recompile"]
            diag: dict[str, Any] = {
                k: row.get(k) for k in ("unsupported_destinations", "banks", "dynamic_mips_destinations")
            }
            if row.get("unsupported_destination_reasons"):
                diag["unsupported_destination_reasons"] = row["unsupported_destination_reasons"]
            if enrich and g["cluster_id"] == "stage-a.unsupported-destinations" and rom_path and Path(discover).is_file():
                diag["cold_unsupported_diagnostic"] = _run_diagnose_cold_unsupported(discover, rom_path)
            reps.append({
                "slot": f"rep{idx_num}", "sha256": sha, "rom_key": aliases.get(sha, sha), "rom_path": rom_path,
                "baseline_secs": row.get("secs"), "exact_error": _scrub(str(row.get("err_tail") or ""), rom_path),
                "diagnostic_payload": diag, "repro_argv": argv, "repro_env": env, "repro_cmd": _format_cmd(argv, env),
            })
        packets.append({
            "cluster_id": g["cluster_id"], "lane": "stage-a", "roms_affected": len(members),
            "signature": g["signature"], "suspected_sites": g["suspected_sites"],
            "sub_breakdown": sub_counts, "representatives": reps,
        })
    return packets


def _stage_d_sub_bucket(blocker: str, v: dict[str, Any]) -> str | None:
    if blocker == "late_input_ignored":
        return str((v.get("probe_detail") or {}).get("verdict") or "unknown")
    if blocker == "audio_silent" and (ai := (v.get("late") or {}).get("ai_fraction")) is not None:
        return "ai_active" if ai >= 0.5 else "ai_inactive"
    return None


def extract_stage_d_clusters(
    night_dir: Path, index: dict[str, dict[str, Any]], aliases: dict[str, str],
    blind_keys: set[str], bins: dict[str, str], reps_limit: int,
) -> list[dict[str, Any]]:
    path = night_dir / "stage-d" / "verdicts.json"
    if not path.is_file():
        return []
    verdicts = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(verdicts, dict):
        return []
    groups: dict[str, dict[str, Any]] = {}
    for raw_sha, v in verdicts.items():
        if v.get("d2"):
            continue
        sha = raw_sha.lower()
        rom_key = aliases.get(sha, sha)
        if sha in blind_keys or rom_key in blind_keys:
            continue
        blocker = str(v.get("blocker") or "unknown")
        crash = v.get("crash") if isinstance(v.get("crash"), dict) else None
        if (blocker.startswith(("crash:", "late_crash:")) or crash is not None) and crash and crash.get("site"):
            site = str(crash["site"])
            cid, sig, sites = f"stage-d.crash.{_site_slug(site)}", f"stage-d crash at {site}", [site]
            sub = "late_crash" if blocker.startswith("late_") else "early_crash"
            sort_key = (int(crash["field"]) if crash.get("field") is not None else 10**9,
                        int(index.get(sha, {}).get("size") or 10**12), sha)
        else:
            cid, sig = f"stage-d.{_slug(blocker)}", f"stage-d:{blocker}"
            sites, sub = list(SUSPECTED_SITES.get(cid, [])), _stage_d_sub_bucket(blocker, v)
            d1_div = (v.get("d1_detail") or {}).get("divergence")
            sort_key = (int(d1_div) if d1_div is not None else 10**9,
                        int(index.get(sha, {}).get("size") or 10**12), sha)
        g = groups.setdefault(cid, {
            "cluster_id": cid, "lane": "stage-d", "signature": sig, "suspected_sites": sites, "by_key": {},
        })
        if rom_key not in g["by_key"] or sort_key < g["by_key"][rom_key][0]:
            g["by_key"][rom_key] = (sort_key, sha, v, sub)

    sd_bin, policy_path = bins.get("stage-d", "fn64-stage-d"), str(night_dir / "src/tools/stage-d/policy/explore.toml")
    packets: list[dict[str, Any]] = []
    for g in groups.values():
        members = sorted(g["by_key"].values(), key=lambda x: x[0])
        sub_counts: dict[str, int] = {}
        for _, _, _, sub in members:
            if sub:
                sub_counts[sub] = sub_counts.get(sub, 0) + 1
        reps = []
        for idx_num, (_, sha, v, _) in enumerate(members[:reps_limit], 1):
            rom_path = index.get(sha, {}).get("path")
            crash = v.get("crash") if isinstance(v.get("crash"), dict) else None
            secs = min(180, max(5, (crash["field"] // 60) + 5)) if crash and isinstance(crash.get("field"), int) and crash["field"] > 0 else 180
            argv = [sd_bin, "--rom", rom_path or "<missing-rom-path>",
                    "--out-dir", f"/tmp/fn64-repro-{g['cluster_id']}-rep{idx_num}",
                    "--policy", policy_path, "--seconds", str(secs), "--timeout-secs", "120"]
            exact = (f"{crash.get('site')}: {crash.get('message', '')} (field={crash.get('field')})"
                     if crash else f"blocker={v.get('blocker')} d0={v.get('d0')} d1={v.get('d1')} d2_failed={v.get('d2_failed')}")
            reps.append({
                "slot": f"rep{idx_num}", "sha256": sha, "rom_key": aliases.get(sha, sha), "rom_path": rom_path,
                "baseline_secs": secs, "exact_error": _scrub(exact, rom_path),
                "diagnostic_payload": {k: v.get(k) for k in ("blocker", "d0", "d1", "fields", "late", "probe_detail", "crash")},
                "repro_argv": argv, "repro_env": {}, "repro_cmd": _format_cmd(argv, {}),
            })
        packets.append({
            "cluster_id": g["cluster_id"], "lane": "stage-d", "roms_affected": len(members),
            "signature": g["signature"], "suspected_sites": g["suspected_sites"],
            "sub_breakdown": dict(sorted(sub_counts.items())), "representatives": reps,
        })
    return packets


def extract_aot_parity_clusters(
    night_dir: Path, index: dict[str, dict[str, Any]], aliases: dict[str, str],
    blind_keys: set[str], bins: dict[str, str], reps_limit: int,
) -> list[dict[str, Any]]:
    path = night_dir / "aot-parity" / "aot-600f.jsonl"
    if not path.is_file():
        return []
    groups: dict[str, dict[str, Any]] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        row = json.loads(line)
        if row.get("parity_ok"):
            continue
        sha = str(row.get("sha256") or "").lower()
        rom_key = aliases.get(sha, sha)
        if not sha or sha in blind_keys or rom_key in blind_keys:
            continue
        status, loc = str(row.get("parity_status") or "unknown"), row.get("panic_loc")
        if status == "aot_crash" and loc:
            site = re.sub(r":\d+$", "", str(loc))
            cid, sig, sites = f"aot-parity.crash.{_site_slug(site)}", f"aot-600f crash at {site}", [site]
        else:
            cid, sig, sites = f"aot-parity.{_slug(status)}", f"aot-600f:{status}", []
        g = groups.setdefault(cid, {
            "cluster_id": cid, "lane": "aot-parity", "signature": sig, "suspected_sites": sites, "by_key": {},
        })
        sort_key = (int(row["first_diff_field"]) if row.get("first_diff_field") is not None else 10**9,
                    int(index.get(sha, {}).get("size") or 10**12), sha)
        if rom_key not in g["by_key"] or sort_key < g["by_key"][rom_key][0]:
            g["by_key"][rom_key] = (sort_key, sha, row)

    k10 = bins.get("k10-probe", "fn64-k10-probe")
    packets: list[dict[str, Any]] = []
    for g in groups.values():
        members = sorted(g["by_key"].values(), key=lambda x: x[0])
        reps = []
        for idx_num, (_, sha, row) in enumerate(members[:reps_limit], 1):
            rom_path = index.get(sha, {}).get("path")
            argv = [k10, "--rom", rom_path or "<missing-rom-path>", "--fields", "600", "--timeout-secs", "120"]
            env = {"FN64_ABSENT_N64DD": "1", "FN64_MPROTECT_BARRIER": "1"}
            err_txt = str(row.get("panic_msg") or row.get("err_tail") or row.get("parity_status") or "")
            reps.append({
                "slot": f"rep{idx_num}", "sha256": sha, "rom_key": aliases.get(sha, sha), "rom_path": rom_path,
                "baseline_secs": None, "exact_error": _scrub(err_txt, rom_path),
                "diagnostic_payload": {k: row.get(k) for k in ("parity_status", "first_diff_field", "aot_checkpoints",
                                                               "dynamic_checkpoints", "aot_ms_per_vi", "dynamic_ms_per_vi")},
                "repro_argv": argv, "repro_env": env, "repro_cmd": _format_cmd(argv, env),
            })
        packets.append({
            "cluster_id": g["cluster_id"], "lane": "aot-parity", "roms_affected": len(members),
            "signature": g["signature"], "suspected_sites": g["suspected_sites"],
            "sub_breakdown": {}, "representatives": reps,
        })
    return packets
