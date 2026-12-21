"""Unit tests for tools/cluster-packet.py and tools/cluster_packet_sources.py."""
from __future__ import annotations

import importlib.util
import json
import os
import sqlite3
import stat
import sys
import tempfile
import unittest
from pathlib import Path

TOOLS = Path(__file__).resolve().parent
sys.path.insert(0, str(TOOLS))


def _load_cluster_packet():
    spec = importlib.util.spec_from_file_location("cluster_packet", TOOLS / "cluster-packet.py")
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


CP = _load_cluster_packet()


def _sha(n: int) -> str:
    return f"{n:064x}"


class ClusterPacketTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.nightly_home = self.root / "nightly"
        self.night_dir = self.nightly_home / "2026-12-20"
        (self.night_dir / "stage-a").mkdir(parents=True)
        (self.night_dir / "stage-d").mkdir(parents=True)
        (self.night_dir / "aot-parity").mkdir(parents=True)
        self.ledger_dir = self.root / "ledger"
        self.ledger_dir.mkdir()
        self.out_dir = self.root / "packets"
        self.roms_dir = self.root / "private-roms"
        self.roms_dir.mkdir()

        # 4 blind ROMs + 12 normal ROMs (including 1 byte-order twin pair).
        self.blind = [_sha(100 + i) for i in range(4)]
        self.normal = [_sha(i) for i in range(1, 13)]
        self.twin_raw = _sha(999)

        entries = []
        for i, sha in enumerate(self.normal, 1):
            p = self.roms_dir / f"SecretGameTitle{i:02d}.z64"
            p.write_bytes(b"z" * (1000 * i))
            entries.append({"sha256": sha, "path": str(p), "cart_id": f"NX{i:02d}", "size": 1000 * i})
        twin_p = self.roms_dir / "SecretGameTitle01-v64.v64"
        twin_p.write_bytes(b"z" * 1000)
        entries.append({"sha256": self.twin_raw, "path": str(twin_p), "cart_id": "NX01", "size": 1000})
        for i, sha in enumerate(self.blind, 1):
            p = self.roms_dir / f"BlindHoldout{i}.z64"
            p.write_bytes(b"b" * 512)
            entries.append({"sha256": sha, "path": str(p), "cart_id": f"BL0{i}", "size": 512})

        self.index_path = self.root / "index.json"
        self.index_path.write_text(json.dumps({"entries": entries}))
        self.excl_path = self.root / "scout-paths.json"
        self.excl_path.write_text(json.dumps({
            "strict_exclusions_for_697": {
                "excluded_unseen_candidate_sha256": self.blind[:3],
                "quarantined_prefix_only_non_historical_sha256": self.blind[3:],
                "excluded_unseen_candidate_paths": [str(self.roms_dir / f"BlindHoldout{i}.z64") for i in range(1, 4)],
                "quarantined_prefix_only_non_historical_paths": [str(self.roms_dir / "BlindHoldout4.z64")],
            }
        }))

        # Ledger DB with rom_alias mapping twin_raw -> normal[0].
        conn = sqlite3.connect(self.ledger_dir / "ledger.sqlite")
        conn.execute("CREATE TABLE rom_alias (raw_sha256 TEXT PRIMARY KEY, rom_key TEXT NOT NULL)")
        conn.execute("INSERT INTO rom_alias VALUES (?, ?)", (self.twin_raw, self.normal[0]))
        conn.commit()
        conn.close()

        # Night state + fake discover script.
        self.fake_discover = self.root / "fake-discover"
        self.fake_discover.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "if sys.argv[1:] == ['gate-rom-recompile']:\n"
            "    sys.exit(0 if os.environ.get('MAKE_PASS') == '1' else 1)\n"
            "if sys.argv[1] == 'diagnose-cold-unsupported':\n"
            "    print(json.dumps({'schema': 'fn64.cold-unsupported-diagnostic.v1', 'selected_strategy': 'boot',\n"
            "                      'proven_bank_count': 1,\n"
            "                      'unsupported_destinations': [{'destination_va': 0x80200000, 'reason': 'outside_all_mappings', 'incoming': []}]}))\n"
            "    sys.exit(0)\n"
            "sys.exit(2)\n"
        )
        self.fake_discover.chmod(0o755)
        (self.night_dir / "state.json").write_text(json.dumps({
            "sha": "9a6c97623aa22d6ed134112d4ecef8e0a2789c7e",
            "binaries": {"stage-d": "/bin/true", "k10-probe": "/bin/true"},
        }))

        # Stage A: 6 normal + twin + 2 blind ROMs fail with unsupported destinations;
        # 5 normal ROMs fail with MissingArchitecturalDelayWord (3 boot, 2 recovered_overlay).
        sa_rows = []
        for idx, sha in enumerate(self.normal[:6], 1):
            sa_rows.append({
                "sha256": sha, "passed": False, "rc": 1,
                "unsupported_destinations": 7 - idx,  # normal[5] has 1 (smallest)
                "secs": 10.0 - idx, "emitted_code_bytes": 4096 * idx,
                "unsupported_destination_reasons": {"by_reason": {"outside_all_mappings": 7 - idx}},
                "err_tail": f"gate_rom_recompile: FAILED: {7 - idx} unsupported destination(s) block a full-game gate",
            })
        # Byte-order twin of normal[0]: must deduplicate into 6 distinct ROMs, not 7.
        sa_rows.append({
            "sha256": self.twin_raw, "passed": False, "rc": 1,
            "unsupported_destinations": 6, "secs": 12.0, "emitted_code_bytes": 4096,
            "err_tail": "gate_rom_recompile: FAILED: 6 unsupported destination(s) block a full-game gate",
        })
        # Blind ROMs with tiny secs/unsupported=1: MUST be filtered out!
        for bsha in self.blind[:2]:
            sa_rows.append({
                "sha256": bsha, "passed": False, "rc": 1,
                "unsupported_destinations": 1, "secs": 0.1, "emitted_code_bytes": 64,
                "err_tail": "gate_rom_recompile: FAILED: 1 unsupported destination(s) block a full-game gate",
            })
        for idx, sha in enumerate(self.normal[6:11], 1):
            bank = "boot" if idx <= 3 else f"recovered_overlay_{idx}"
            sa_rows.append({
                "sha256": sha, "passed": False, "rc": 1,
                "unsupported_destinations": 0, "secs": float(idx), "emitted_code_bytes": 1024 * idx,
                "err_tail": f"gate_rom_recompile: FAILED: sharding bank {bank}: bank {bank} shard 0 at 0x80001000: MissingArchitecturalDelayWord {{ pc: 2147487744 }}",
            })
        (self.night_dir / "stage-a" / "aot-gate.jsonl").write_text(
            "".join(json.dumps(r) + "\n" for r in sa_rows)
        )

        # Stage D: 6 normal + 1 blind fail with late_input_ignored; 5 fail with crash at same site.
        verdicts = {}
        for idx, sha in enumerate(self.normal[:6], 1):
            verdicts[sha] = {
                "d0": True, "d1": True, "d2": False, "blocker": "late_input_ignored",
                "d1_detail": {"divergence": 100 * idx},
                "probe_detail": {"verdict": "no_divergence" if idx <= 4 else "responds"},
            }
        verdicts[self.blind[2]] = {
            "d0": True, "d1": True, "d2": False, "blocker": "late_input_ignored",
            "d1_detail": {"divergence": 1}, "probe_detail": {"verdict": "no_divergence"},
        }
        for idx, sha in enumerate(self.normal[6:11], 1):
            verdicts[sha] = {
                "d0": False, "d1": True, "d2": False,
                "blocker": "late_crash:crates/fn64-abi/src/task_dispatch/rsp_commit/dispatch_lle.rs:307",
                "crash": {"site": "crates/fn64-abi/src/task_dispatch/rsp_commit/dispatch_lle.rs:307",
                          "message": "RSP task exceeded bound", "field": 500 * (6 - idx)},
            }
        (self.night_dir / "stage-d" / "verdicts.json").write_text(json.dumps(verdicts))

        # AOT parity: 5 normal ROMs with frame_divergence + 1 blind ROM.
        ap_rows = [
            {"sha256": sha, "parity_ok": False, "parity_status": "frame_divergence",
             "first_diff_field": 600 - 50 * i, "aot_ms_per_vi": 10.5, "dynamic_ms_per_vi": 18.2}
            for i, sha in enumerate(self.normal[:5], 1)
        ] + [{"sha256": self.blind[3], "parity_ok": False, "parity_status": "frame_divergence", "first_diff_field": 1}]
        (self.night_dir / "aot-parity" / "aot-600f.jsonl").write_text(
            "".join(json.dumps(r) + "\n" for r in ap_rows)
        )

    def tearDown(self):
        self.tmp.cleanup()

    def _base_argv(self, *extra: str) -> list[str]:
        return [
            "--night", "2026-12-20",
            "--nightly-home", str(self.nightly_home),
            "--ledger-dir", str(self.ledger_dir),
            "--index", str(self.index_path),
            "--exclusions", str(self.excl_path),
            "--discover-bin", str(self.fake_discover),
            "--out", str(self.out_dir),
            *extra,
        ]

    def test_bundles_packets_filters_blind_roms_enforces_perms_and_sanitizes_ranking(self):
        rc = CP.main(self._base_argv("--lane", "all", "--min-cluster", "5", "--reps", "3", "--enrich-stage-a"))
        self.assertEqual(rc, 0)
        self.assertEqual(stat.S_IMODE(self.out_dir.stat().st_mode), 0o700)

        ranking_path = self.out_dir / "ranking-public.md"
        self.assertTrue(ranking_path.is_file())
        self.assertEqual(stat.S_IMODE(ranking_path.stat().st_mode), 0o600)
        ranking = ranking_path.read_text(encoding="utf-8")
        # Zero titles, filenames, cart IDs, or ROM directory paths in ranking-public.md.
        self.assertNotIn("SecretGameTitle", ranking)
        self.assertNotIn("BlindHoldout", ranking)
        self.assertNotIn("NX01", ranking)
        self.assertNotIn("private-roms", ranking)

        # Verify expected packets and 0600 permissions.
        expected = {
            "stage-a.unsupported-destinations": 6,
            "stage-a.missing-delay-word": 5,
            "stage-d.late-input-ignored": 6,
            "stage-d.crash.fn64-abi-rsp-commit-dispatch-lle-rs-307": 5,
            "aot-parity.frame-divergence": 5,
        }
        pkt_files = sorted(p for p in self.out_dir.glob("*.json"))
        self.assertEqual(len(pkt_files), 5)
        blind_set = set(self.blind)
        for p in pkt_files:
            self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o600)
            doc = json.loads(p.read_text(encoding="utf-8"))
            self.assertEqual(doc["schema"], CP.PACKET_SCHEMA)
            self.assertEqual(len(doc["representatives"]), 3)
            for rep in doc["representatives"]:
                self.assertNotIn(rep["sha256"], blind_set)
                self.assertNotIn("BlindHoldout", rep.get("rom_path") or "")

        # Verify Stage A unsupported-destinations ordering (smallest unsupported first) + enrichment.
        sa_unsup = json.loads((self.out_dir / "stage-a.unsupported-destinations.json").read_text())
        self.assertEqual(sa_unsup["roms_affected"], expected["stage-a.unsupported-destinations"])
        self.assertEqual([r["sha256"] for r in sa_unsup["representatives"]], [self.normal[5], self.normal[4], self.normal[3]])
        self.assertEqual(sa_unsup["representatives"][0]["diagnostic_payload"]["cold_unsupported_diagnostic"]["unsupported_count"], 1)

        # Verify Stage A MissingArchitecturalDelayWord sub_breakdown.
        sa_delay = json.loads((self.out_dir / "stage-a.missing-delay-word.json").read_text())
        self.assertEqual(sa_delay["sub_breakdown"], {"boot": 3, "recovered_overlay": 2})

        # Verify Stage D crash ordering (earliest crash field first).
        sd_crash_file = next(p for p in pkt_files if p.name.startswith("stage-d.crash."))
        sd_crash = json.loads(sd_crash_file.read_text())
        self.assertEqual(sd_crash["roms_affected"], 5)
        self.assertEqual([r["sha256"] for r in sd_crash["representatives"]], [self.normal[10], self.normal[9], self.normal[8]])

        # Verify AOT parity ordering (earliest first_diff_field first).
        ap = json.loads((self.out_dir / "aot-parity.frame-divergence.json").read_text())
        self.assertEqual(ap["roms_affected"], 5)
        self.assertEqual([r["sha256"] for r in ap["representatives"]], [self.normal[4], self.normal[3], self.normal[2]])

    def test_repro_subcommand_runs_slot_and_all_reps_and_refuses_blind_rom(self):
        self.assertEqual(CP.main(self._base_argv("--lane", "stage-a", "--min-cluster", "5", "--reps", "2")), 0)
        pkt = self.out_dir / "stage-a.unsupported-destinations.json"
        # Dry run always succeeds.
        self.assertEqual(CP.main(["repro", str(pkt), "--slot", "rep1", "--dry-run", "--exclusions", str(self.excl_path)]), 0)
        # Failing repro returns non-zero; passing repro (after fix) returns 0.
        self.assertEqual(CP.main(["repro", str(pkt), "--slot", "rep1", "--exclusions", str(self.excl_path)]), 1)
        old = os.environ.get("MAKE_PASS")
        os.environ["MAKE_PASS"] = "1"
        try:
            self.assertEqual(CP.main(["repro", str(pkt), "--all-reps", "--exclusions", str(self.excl_path)]), 0)
        finally:
            if old is None:
                os.environ.pop("MAKE_PASS", None)
            else:
                os.environ["MAKE_PASS"] = old
        # Tampering a packet to inject a #455 blind ROM must be refused loudly.
        doc = json.loads(pkt.read_text())
        doc["representatives"][0]["sha256"] = self.blind[0]
        pkt.write_text(json.dumps(doc))
        self.assertEqual(CP.main(["repro", str(pkt), "--slot", "rep1", "--exclusions", str(self.excl_path)]), 2)

    def test_sanitizer_rejects_leaked_title_or_cart_id(self):
        index = json.loads(self.index_path.read_text())["entries"]
        index_map = {e["sha256"]: e for e in index if e["sha256"] not in self.blind}
        CP.assert_public_sanitized("# Clean ranking\n- stage-a.missing-delay-word: 7 ROMs\n", index_map)
        with self.assertRaises(RuntimeError):
            CP.assert_public_sanitized("Leaked SecretGameTitle01 here", index_map)
        with self.assertRaises(RuntimeError):
            CP.assert_public_sanitized("Leaked cart NX01 here", index_map)


if __name__ == "__main__":
    unittest.main()
