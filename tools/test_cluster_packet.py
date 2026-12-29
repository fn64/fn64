"""Unit tests for tools/cluster-packet.py and tools/cluster_packet_sources.py."""
from __future__ import annotations

import hashlib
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
S = CP.S


def _sha(n: int) -> str:
    return f"{n:012x}" + ("0" * 52)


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

        # 4 blind ROMs + 12 normal ROMs (including 1 byte-order twin pair) with real content SHA-256s.
        def _make_rom(filename: str, payload: bytes) -> tuple[str, Path]:
            p = self.roms_dir / filename
            p.write_bytes(payload)
            return hashlib.sha256(payload).hexdigest(), p

        self.normal = []
        self.normal_paths = []
        entries = []
        for i in range(1, 13):
            payload = f"normal-{i:02d}:".encode() + (b"z" * (1000 * i))
            sha, p = _make_rom(f"SecretGameTitle{i:02d}.z64", payload)
            self.normal.append(sha)
            self.normal_paths.append(p)
            entries.append({"sha256": sha, "path": str(p), "cart_id": f"NX{i:02d}", "size": len(payload)})

        twin_payload = b"twin-v64:" + (b"z" * 1000)
        self.twin_raw, twin_p = _make_rom("SecretGameTitle01-v64.v64", twin_payload)
        entries.append({"sha256": self.twin_raw, "path": str(twin_p), "cart_id": "NX01", "size": len(twin_payload)})

        self.blind = []
        self.blind_paths = []
        for i in range(1, 5):
            payload = f"blind-{i:02d}:".encode() + (b"b" * 512)
            sha, p = _make_rom(f"BlindHoldout{i}.z64", payload)
            self.blind.append(sha)
            self.blind_paths.append(p)
            entries.append({"sha256": sha, "path": str(p), "cart_id": f"BL0{i}", "size": len(payload)})

        self.denylist_path = self.root / "title-denylist.json"
        self.denylist_path.write_text(json.dumps({
            "schema": "fn64.title-denylist.v1",
            "names": ["unindexedfantasytask"],
            "cart_ids": ["ZZ99"],
        }))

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

        # Fake discover script.
        self.fake_discover = self.root / "fake-discover"
        self.fake_discover.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "if os.environ.get('SPAWN_MARKER'):\n"
            "    open(os.environ['SPAWN_MARKER'], 'a').write('ran\\n')\n"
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

        # Fake Dynamic K10 + AOT parity probe scripts.
        self.fake_dyn = self.root / "fake-k10-probe"
        self.fake_dyn.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "opt = dict(zip(sys.argv[1::2], sys.argv[2::2]))\n"
            "if os.environ.get('PARITY_ARM_LOG'):\n"
            "    open(os.environ['PARITY_ARM_LOG'], 'a').write('dyn:' + opt['--field-replay'] + '\\n')\n"
            "n = int(opt['--fields'])\n"
            "pads = json.load(open(opt['--field-replay']))\n"
            "assert len(pads) >= n\n"
            "json.dump({'path': 'dynamic', 'outcome': 'completed', 'vi_fields': n, 'vi_irqs': n,\n"
            "           'gfx_tasks': 8, 'first_nonuniform_field': 4,\n"
            "           'frame_hashes': [f'f{i}' for i in range(n)],\n"
            "           'field_cpu_ns': [15_000_000] * n}, open(opt['--record'], 'w'))\n"
        )
        self.fake_dyn.chmod(0o755)

        self.fake_aot = self.root / "fake-aot-probe"
        self.fake_aot.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "opt = dict(zip(sys.argv[1::2], sys.argv[2::2]))\n"
            "if os.environ.get('PARITY_ARM_LOG'):\n"
            "    open(os.environ['PARITY_ARM_LOG'], 'a').write('aot:' + opt['--field-replay'] + '\\n')\n"
            "n = int(opt['--fields'])\n"
            "pads = json.load(open(opt['--field-replay']))\n"
            "assert len(pads) >= n\n"
            "hashes = [f'f{i}' for i in range(n)]\n"
            "if os.environ.get('MAKE_PARITY_PASS') != '1':\n"
            "    hashes[299] = 'DIFF'\n"
            "json.dump({'path': 'aot', 'outcome': 'completed', 'vi_fields': n, 'vi_irqs': n,\n"
            "           'gfx_tasks': 8, 'first_nonuniform_field': 4,\n"
            "           'frame_hashes': hashes,\n"
            "           'field_cpu_ns': [10_000_000] * n}, open(opt['--record'], 'w'))\n"
        )
        self.fake_aot.chmod(0o755)

        (self.night_dir / "state.json").write_text(json.dumps({
            "sha": "9a6c97623aa22d6ed134112d4ecef8e0a2789c7e",
            "binaries": {"stage-d": "/bin/true", "k10-probe": str(self.fake_dyn)},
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

        # AOT parity: 5 normal ROMs with frame_divergence + persisted replay pads + 1 blind ROM.
        ap_rows = []
        for i, sha in enumerate(self.normal[:5], 1):
            rdir = self.night_dir / "aot-parity" / sha[:12]
            rdir.mkdir(parents=True)
            pads_file = rdir / "pads-600f.json"
            pads_file.write_text(json.dumps([[4096 if f == 180 else 0, 0, 0] for f in range(600)]))
            os.chmod(pads_file, 0o600)
            ap_rows.append({
                "sha256": sha, "parity_ok": False, "parity_status": "frame_divergence",
                "first_diff_field": 600 - 50 * i, "aot_ms_per_vi": 10.5, "dynamic_ms_per_vi": 18.2,
                "replay_path": str(pads_file), "aot_binary": str(self.fake_aot),
                "dynamic_binary": str(self.fake_dyn),
            })
        ap_rows.append({"sha256": self.blind[3], "parity_ok": False, "parity_status": "frame_divergence", "first_diff_field": 1})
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
            "--title-denylist", str(self.denylist_path),
            "--discover-bin", str(self.fake_discover),
            "--out", str(self.out_dir),
            *extra,
        ]

    def _repro_argv(self, pkt: Path, *extra: str) -> list[str]:
        return [
            "repro", str(pkt),
            "--exclusions", str(self.excl_path),
            "--ledger-dir", str(self.ledger_dir),
            "--index", str(self.index_path),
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
        # Zero titles, filenames, cart IDs, absolute paths, or 12+ hex hashes in ranking-public.md.
        self.assertNotIn("SecretGameTitle", ranking)
        self.assertNotIn("BlindHoldout", ranking)
        self.assertNotIn("NX01", ranking)
        self.assertNotIn("private-roms", ranking)
        self.assertNotIn(str(self.out_dir), ranking)
        self.assertIn("`stage-a.unsupported-destinations.json`", ranking)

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

        # Verify AOT parity ordering (earliest first_diff_field first) and persisted 0600 replay path.
        ap = json.loads((self.out_dir / "aot-parity.frame-divergence.json").read_text())
        self.assertEqual(ap["roms_affected"], 5)
        self.assertEqual([r["sha256"] for r in ap["representatives"]], [self.normal[4], self.normal[3], self.normal[2]])
        for rep in ap["representatives"]:
            rp = Path(rep["replay_path"])
            self.assertTrue(rp.is_file())
            self.assertEqual(stat.S_IMODE(rp.stat().st_mode), 0o600)
            self.assertIn("compare", rep["repro_argv"])
            self.assertIn("--replay", rep["repro_argv"])
            self.assertIn("--aot-bin", rep["repro_argv"])
            self.assertIn("--dynamic-bin", rep["repro_argv"])

    def test_finding1_fail_closed_blind_manifest_in_all_modes(self):
        # First create one valid packet for repro tests.
        self.assertEqual(CP.main(self._base_argv("--lane", "stage-a", "--min-cluster", "5", "--reps", "2")), 0)
        pkt = self.out_dir / "stage-a.unsupported-destinations.json"

        missing = self.root / "does-not-exist.json"
        malformed = self.root / "bad.json"
        malformed.write_text("{not valid json")
        too_few = self.root / "only-three.json"
        too_few.write_text(json.dumps({"excluded_sha256": self.blind[:3]}))
        bad_entry = self.root / "bad-entry.json"
        bad_entry.write_text(json.dumps({"excluded_sha256": [*self.blind[:3], "not-a-sha"]}))

        for bad_manifest in (missing, malformed, too_few, bad_entry):
            with self.assertRaises(RuntimeError):
                S.load_blind_exclusions(bad_manifest)
            # Bundle mode fails closed with --blind-manifest override.
            rc_b = CP.main([
                "--night", "2026-12-20",
                "--nightly-home", str(self.nightly_home),
                "--ledger-dir", str(self.ledger_dir),
                "--index", str(self.index_path),
                "--blind-manifest", str(bad_manifest),
                "--title-denylist", str(self.denylist_path),
                "--out", str(self.root / "out-bad"),
            ])
            self.assertEqual(rc_b, 2, bad_manifest)
            # Repro mode fails closed with --blind-manifest override.
            rc_r = CP.main([
                "repro", str(pkt),
                "--slot", "rep1",
                "--blind-manifest", str(bad_manifest),
                "--ledger-dir", str(self.ledger_dir),
                "--index", str(self.index_path),
            ])
            self.assertEqual(rc_r, 2, bad_manifest)

    def test_finding2_alias_and_path_exclusion_before_grouping_and_in_repro_argv_env(self):
        # Add a 5th ROM excluded ONLY by symlinked path + an aliased twin of blind[0], plus an unresolved ROM.
        real_p = self.roms_dir / "HiddenByPath.z64"
        real_bytes = b"hidden-by-path:" + (b"h" * 512)
        real_p.write_bytes(real_bytes)
        blind_by_path_sha = hashlib.sha256(real_bytes).hexdigest()
        sym_p = self.roms_dir / "HiddenByPathLink.z64"
        os.symlink(real_p, sym_p)
        twin_p = self.roms_dir / "HiddenByPathTwin.v64"
        twin_bytes = b"hidden-by-path-twin:" + (b"h" * 512)
        twin_p.write_bytes(twin_bytes)
        blind_by_path_twin = hashlib.sha256(twin_bytes).hexdigest()
        alias_twin_p = self.roms_dir / "Blind0Twin.v64"
        alias_twin_bytes = b"blind-0-twin:" + (b"b" * 512)
        alias_twin_p.write_bytes(alias_twin_bytes)
        blind_alias_twin = hashlib.sha256(alias_twin_bytes).hexdigest()
        unresolved_sha = _sha(504)

        idx_doc = json.loads(self.index_path.read_text())
        idx_doc["entries"].extend([
            {"sha256": blind_by_path_sha, "path": str(real_p), "cart_id": "HP01", "size": 512},
            {"sha256": blind_by_path_twin, "path": str(twin_p), "cart_id": "HP01", "size": 512},
            {"sha256": blind_alias_twin, "path": str(alias_twin_p), "cart_id": "BL01", "size": 512},
        ])
        self.index_path.write_text(json.dumps(idx_doc))

        excl_doc = json.loads(self.excl_path.read_text())
        excl_doc["strict_exclusions_for_697"]["excluded_unseen_candidate_paths"].append(str(sym_p))
        self.excl_path.write_text(json.dumps(excl_doc))

        conn = sqlite3.connect(self.ledger_dir / "ledger.sqlite")
        conn.execute("INSERT INTO rom_alias VALUES (?, ?)", (blind_by_path_twin, blind_by_path_sha))
        conn.execute("INSERT INTO rom_alias VALUES (?, ?)", (blind_alias_twin, self.blind[0]))
        conn.commit()
        conn.close()

        # Append all 4 tricky rows to Stage A unsupported-destinations (should NOT change count 6!).
        sa_path = self.night_dir / "stage-a" / "aot-gate.jsonl"
        extra = [
            {"sha256": sha, "passed": False, "rc": 1, "unsupported_destinations": 1, "secs": 0.05,
             "err_tail": "gate_rom_recompile: FAILED: 1 unsupported destination(s) block a full-game gate"}
            for sha in (blind_by_path_sha, blind_by_path_twin, blind_alias_twin, unresolved_sha)
        ]
        sa_path.write_text(sa_path.read_text() + "".join(json.dumps(r) + "\n" for r in extra))

        self.assertEqual(CP.main(self._base_argv("--lane", "stage-a", "--min-cluster", "5", "--reps", "3")), 0)
        pkt_path = self.out_dir / "stage-a.unsupported-destinations.json"
        pkt = json.loads(pkt_path.read_text())
        self.assertEqual(pkt["roms_affected"], 6)
        self.assertEqual(pkt["sub_breakdown"]["n=1"], 1)

        # Now verify `repro` refuses tampered argv/env/alias BEFORE spawning subprocess!
        marker = self.root / "spawned.txt"
        old_marker = os.environ.get("SPAWN_MARKER")
        os.environ["SPAWN_MARKER"] = str(marker)
        try:
            base_doc = json.loads(pkt_path.read_text())
            attacks = [
                # Aliased twin of blind[0] in metadata
                lambda r: r.update({"sha256": blind_alias_twin, "rom_key": blind_alias_twin}),
                # Clean metadata, but FN64_DISCOVER_ROM points to blind ROM symlink
                lambda r: r["repro_env"].update({"FN64_DISCOVER_ROM": str(sym_p)}),
                # Clean metadata, but positional ROM path in repro_argv points to blind path
                lambda r: r["repro_argv"].append(str(self.roms_dir / "BlindHoldout1.z64")),
                # Clean metadata, but --replay points to a blind ROM's sha12 prefix dir
                lambda r: r["repro_argv"].extend(["--replay", f"/tmp/aot-parity/{self.blind[1][:12]}/pads-600f.json"]),
                # Unresolved placeholder rom_path
                lambda r: r.update({"rom_path": "<missing-rom-path>"}),
            ]
            for idx, mutate in enumerate(attacks):
                tampered = json.loads(json.dumps(base_doc))
                mutate(tampered["representatives"][0])
                tpath = self.root / f"tampered-{idx}.json"
                tpath.write_text(json.dumps(tampered))
                rc = CP.main(self._repro_argv(tpath, "--slot", "rep1"))
                self.assertEqual(rc, 2, f"attack {idx} must be refused")
            self.assertFalse(marker.exists(), "subprocess must NEVER be spawned when repro refuses target")
        finally:
            if old_marker is None:
                os.environ.pop("SPAWN_MARKER", None)
            else:
                os.environ["SPAWN_MARKER"] = old_marker

    def test_finding3_allowlisted_public_sanitization_and_assertions(self):
        # Inject free-form unknown errors, non-repo crash site, custom bank, and unknown reason keys.
        sa_path = self.night_dir / "stage-a" / "aot-gate.jsonl"
        weird_sa = [
            {"sha256": sha, "passed": False, "rc": 1, "unsupported_destinations": 0, "secs": 1.0,
             "err_tail": f"gate_rom_recompile: FAILED: weird crash in /Users/alice/MyGame (USA).z64 at 0xdeadbeef1234"}
            for sha in self.normal[:5]
        ]
        sa_path.write_text("".join(json.dumps(r) + "\n" for r in weird_sa))

        sd_path = self.night_dir / "stage-d" / "verdicts.json"
        weird_sd = {
            sha: {
                "d0": False, "d1": False, "d2": False,
                "blocker": "crash:/Users/alice/private/SecretGameTitle01.z64:99",
                "crash": {"site": "/Users/alice/private/SecretGameTitle01.z64:99", "message": "oops", "field": 10},
            }
            for sha in self.normal[:5]
        }
        sd_path.write_text(json.dumps(weird_sd))

        self.assertEqual(CP.main(self._base_argv("--lane", "all", "--min-cluster", "5", "--reps", "2")), 0)
        ranking = (self.out_dir / "ranking-public.md").read_text(encoding="utf-8")
        self.assertIn("`unknown-diagnostic`", ranking)
        self.assertIn("`stage-d crash at unknown-diagnostic`", ranking)
        self.assertNotIn("/Users/", ranking)
        self.assertNotIn("alice", ranking)
        self.assertNotIn("MyGame", ranking)
        self.assertNotIn("deadbeef1234", ranking)

        # Verify expanded assert_public_sanitized assertions.
        index = json.loads(self.index_path.read_text())["entries"]
        index_map = {e["sha256"]: e for e in index}
        denylist = self.root / "title-denylist.json"
        denylist.write_text(json.dumps({
            "schema": "fn64.title-denylist.v1",
            "names": ["unindexedfantasytask"],
            "cart_ids": ["ZZ99"],
        }))
        CP.assert_public_sanitized("# Clean ranking\n- stage-a.missing-delay-word: 7 ROMs\n", index_map, denylist_path=denylist)

        bad_samples = [
            "Leaked SecretGameTitle01 here",
            "Leaked cart NX01 here",
            "Leaked hash deadbeef1234 here",
            "Leaked path /Users/example/state/packet.json",
            "Leaked path /Volumes/External/roms/foo",
            "Leaked home ~/private/packet.json",
            "Leaked rom extension testrom.z64",
            "Leaked region tag Unknown Title (USA)",
            "Leaked denylisted Unindexed Fantasy Task here",
            "Leaked denylisted cart ZZ99 here",
            "| 1 | `stage-a.custom` | `stage-a` | 5 | `freeform leak` | `-` | `stage-a.custom.json` |",
            "| 1 | `stage-a.timeout` | `stage-a` | 5 | `stage-a:timeout` | `/abs/site.rs:1` | `stage-a.timeout.json` |",
            "| 1 | `stage-a.timeout` | `stage-a` | 5 | `stage-a:timeout` | `-` | `/tmp/stage-a.timeout.json` |",
        ]
        for sample in bad_samples:
            with self.assertRaises(RuntimeError, msg=f"expected rejection for: {sample}"):
                CP.assert_public_sanitized(sample, index_map, denylist_path=denylist)

    def test_finding9_aot_parity_repro_runs_both_arms_with_replay(self):
        self.assertEqual(CP.main(self._base_argv("--lane", "aot-parity", "--min-cluster", "5", "--reps", "2")), 0)
        pkt = self.out_dir / "aot-parity.frame-divergence.json"
        arm_log = self.root / "parity-arms.log"
        env_patch = {"PARITY_ARM_LOG": str(arm_log)}
        old = {k: os.environ.get(k) for k in ("PARITY_ARM_LOG", "MAKE_PARITY_PASS")}
        os.environ.update(env_patch)
        os.environ.pop("MAKE_PARITY_PASS", None)
        try:
            # Divergent AOT vs Dynamic -> non-zero exit code, BOTH arms ran with persisted replay.
            self.assertEqual(CP.main(self._repro_argv(pkt, "--slot", "rep1")), 1)
            lines = arm_log.read_text().splitlines()
            self.assertEqual(len(lines), 2)
            self.assertTrue(lines[0].startswith("dyn:"))
            self.assertTrue(lines[1].startswith("aot:"))
            self.assertEqual(lines[0].split(":", 1)[1], lines[1].split(":", 1)[1])

            # Passing AOT vs Dynamic -> exit code 0.
            arm_log.unlink()
            os.environ["MAKE_PARITY_PASS"] = "1"
            self.assertEqual(CP.main(self._repro_argv(pkt, "--slot", "rep1")), 0)
            self.assertEqual(len(arm_log.read_text().splitlines()), 2)

            # Tampering packet to run dynamic K10 alone without parity compare must be refused.
            doc = json.loads(pkt.read_text())
            doc["representatives"][0]["repro_argv"] = [str(self.fake_dyn), "--rom", doc["representatives"][0]["rom_path"]]
            bad_pkt = self.root / "bad-parity.json"
            bad_pkt.write_text(json.dumps(doc))
            self.assertEqual(CP.main(self._repro_argv(bad_pkt, "--slot", "rep1")), 2)
        finally:
            for k, v in old.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

    def test_finding10_stage_a_fastest_rep_prefers_under_10s_and_cached_ledger_timings(self):
        # Seed cached Stage A cpu_s timings in ledger.sqlite for reused rows that omit `secs`.
        conn = sqlite3.connect(self.ledger_dir / "ledger.sqlite")
        conn.execute("CREATE TABLE runs (run_id INTEGER PRIMARY KEY, kind TEXT NOT NULL)")
        conn.execute("CREATE TABLE results (run_id INTEGER NOT NULL, rom_sha256 TEXT NOT NULL, cpu_s REAL)")
        conn.execute("INSERT INTO runs VALUES (1, 'aot-gate')")
        # normal[0]: unsup=1 but slow (45s); normal[1]: unsup=3 but fast (1.5s); normal[2]: unsup=2 and fast (3.0s).
        timings = {
            self.normal[0]: 45.0,
            self.normal[1]: 1.5,
            self.normal[2]: 3.0,
            self.normal[3]: 8.0,
            self.normal[4]: 25.0,
        }
        for sha, secs in timings.items():
            conn.execute("INSERT INTO results VALUES (1, ?, ?)", (sha, secs))
        conn.commit()
        conn.close()

        # Reused Stage A rows omit `secs` completely!
        sa_rows = [
            {"sha256": self.normal[0], "passed": False, "rc": 1, "unsupported_destinations": 1,
             "err_tail": "gate_rom_recompile: FAILED: 1 unsupported destination(s) block a full-game gate"},
            {"sha256": self.normal[1], "passed": False, "rc": 1, "unsupported_destinations": 3,
             "err_tail": "gate_rom_recompile: FAILED: 3 unsupported destination(s) block a full-game gate"},
            {"sha256": self.normal[2], "passed": False, "rc": 1, "unsupported_destinations": 2,
             "err_tail": "gate_rom_recompile: FAILED: 2 unsupported destination(s) block a full-game gate"},
            {"sha256": self.normal[3], "passed": False, "rc": 1, "unsupported_destinations": 4,
             "err_tail": "gate_rom_recompile: FAILED: 4 unsupported destination(s) block a full-game gate"},
            {"sha256": self.normal[4], "passed": False, "rc": 1, "unsupported_destinations": 1,
             "err_tail": "gate_rom_recompile: FAILED: 1 unsupported destination(s) block a full-game gate"},
        ]
        (self.night_dir / "stage-a" / "aot-gate.jsonl").write_text("".join(json.dumps(r) + "\n" for r in sa_rows))

        self.assertEqual(CP.main(self._base_argv("--lane", "stage-a", "--min-cluster", "5", "--reps", "3")), 0)
        pkt = json.loads((self.out_dir / "stage-a.unsupported-destinations.json").read_text())
        # All 3 fast (<10s) ROMs MUST beat the 45s and 25s ROMs even though those had unsup=1;
        # among the <10s ROMs, smallest unsup wins: normal[2] (unsup=2, 3s), normal[1] (unsup=3, 1.5s), normal[3] (unsup=4, 8s).
        self.assertEqual(
            [r["sha256"] for r in pkt["representatives"]],
            [self.normal[2], self.normal[1], self.normal[3]],
        )
        self.assertEqual([r["baseline_secs"] for r in pkt["representatives"]], [3.0, 1.5, 8.0])

    def test_repro_subcommand_runs_slot_and_all_reps_and_refuses_blind_rom(self):
        self.assertEqual(CP.main(self._base_argv("--lane", "stage-a", "--min-cluster", "5", "--reps", "2")), 0)
        pkt = self.out_dir / "stage-a.unsupported-destinations.json"
        # Dry run always succeeds.
        self.assertEqual(CP.main(self._repro_argv(pkt, "--slot", "rep1", "--dry-run")), 0)
        # Failing repro returns non-zero; passing repro (after fix) returns 0.
        self.assertEqual(CP.main(self._repro_argv(pkt, "--slot", "rep1")), 1)
        old = os.environ.get("MAKE_PASS")
        os.environ["MAKE_PASS"] = "1"
        try:
            self.assertEqual(CP.main(self._repro_argv(pkt, "--all-reps")), 0)
        finally:
            if old is None:
                os.environ.pop("MAKE_PASS", None)
            else:
                os.environ["MAKE_PASS"] = old
        # Tampering a packet to inject a #455 blind ROM must be refused loudly.
        doc = json.loads(pkt.read_text())
        doc["representatives"][0]["sha256"] = self.blind[0]
        pkt.write_text(json.dumps(doc))
        self.assertEqual(CP.main(self._repro_argv(pkt, "--slot", "rep1")), 2)

    def test_r2_finding2_repro_and_enrichment_fail_closed_on_disk_sha(self):
        # Generate a valid Stage A packet first.
        self.assertEqual(CP.main(self._base_argv("--lane", "stage-a", "--min-cluster", "5", "--reps", "2")), 0)
        pkt = self.out_dir / "stage-a.unsupported-destinations.json"
        doc = json.loads(pkt.read_text())
        rep_rom = Path(doc["representatives"][0]["rom_path"])
        orig_bytes = rep_rom.read_bytes()

        marker = self.root / "r2-spawned.txt"
        old_marker = os.environ.get("SPAWN_MARKER")
        os.environ["SPAWN_MARKER"] = str(marker)
        try:
            # 1) On-disk content mismatch (swapped to different non-blind bytes) -> repro refuses.
            rep_rom.write_bytes(b"completely-different-rom-bytes")
            self.assertEqual(CP.main(self._repro_argv(pkt, "--slot", "rep1")), 2)

            # 2) On-disk content swapped to a #455 blind ROM's bytes -> repro refuses.
            rep_rom.write_bytes(self.blind_paths[0].read_bytes())
            self.assertEqual(CP.main(self._repro_argv(pkt, "--slot", "rep1")), 2)

            # 3) Target ROM missing on disk -> repro refuses.
            rep_rom.unlink()
            self.assertEqual(CP.main(self._repro_argv(pkt, "--slot", "rep1")), 2)

            # 4) Target ROM unreadable on disk -> repro refuses.
            rep_rom.write_bytes(orig_bytes)
            if os.geteuid() != 0:
                os.chmod(rep_rom, 0o000)
                try:
                    self.assertEqual(CP.main(self._repro_argv(pkt, "--slot", "rep1")), 2)
                finally:
                    os.chmod(rep_rom, 0o600)

            # 5) Clean rep_rom, but repro_env points to a different normal ROM (SHA mismatch) -> repro refuses.
            tampered = json.loads(json.dumps(doc))
            tampered["representatives"][0]["repro_env"]["FN64_DISCOVER_ROM"] = str(self.normal_paths[0])
            tpkt = self.root / "tampered-env-mismatch.json"
            tpkt.write_text(json.dumps(tampered))
            self.assertEqual(CP.main(self._repro_argv(tpkt, "--slot", "rep1")), 2)

            # 6) Bundle --enrich-stage-a MUST validate on-disk SHA against rep + #455 exclusions BEFORE invoking discover!
            # Case 6a: swapped to blind ROM bytes on disk.
            rep_rom.write_bytes(self.blind_paths[0].read_bytes())
            self.assertEqual(
                CP.main(self._base_argv("--lane", "stage-a", "--min-cluster", "5", "--reps", "2", "--enrich-stage-a",
                                        "--out", str(self.root / "out-enrich-blind"))),
                2,
            )
            # Case 6b: swapped to mismatched non-blind bytes on disk.
            rep_rom.write_bytes(b"wrong-content-for-enrichment")
            self.assertEqual(
                CP.main(self._base_argv("--lane", "stage-a", "--min-cluster", "5", "--reps", "2", "--enrich-stage-a",
                                        "--out", str(self.root / "out-enrich-mismatch"))),
                2,
            )
            # Case 6c: missing ROM file on disk.
            rep_rom.unlink()
            self.assertEqual(
                CP.main(self._base_argv("--lane", "stage-a", "--min-cluster", "5", "--reps", "2", "--enrich-stage-a",
                                        "--out", str(self.root / "out-enrich-missing"))),
                2,
            )
            self.assertFalse(marker.exists(), "discover/repro subprocess must NEVER run when on-disk ROM validation fails")
        finally:
            rep_rom.write_bytes(orig_bytes)
            os.chmod(rep_rom, 0o600)
            if old_marker is None:
                os.environ.pop("SPAWN_MARKER", None)
            else:
                os.environ["SPAWN_MARKER"] = old_marker

    def test_r2_finding3_title_denylist_fails_closed(self):
        index = json.loads(self.index_path.read_text())["entries"]
        index_map = {e["sha256"]: e for e in index}

        missing = self.root / "no-denylist.json"
        malformed = self.root / "bad-denylist.json"
        malformed.write_text("{not json")
        wrong_schema = self.root / "wrong-schema-denylist.json"
        wrong_schema.write_text(json.dumps({"schema": "wrong.v1", "names": ["foo"]}))
        empty_names = self.root / "empty-denylist.json"
        empty_names.write_text(json.dumps({"schema": "fn64.title-denylist.v1", "names": [], "cart_ids": ["ZZ99"]}))
        norm_empty_name = self.root / "norm-empty-denylist.json"
        norm_empty_name.write_text(json.dumps({"schema": "fn64.title-denylist.v1", "names": ["--- !!!"], "cart_ids": ["ZZ99"]}))
        unreadable = self.root / "unreadable-denylist.json"
        unreadable.write_text(json.dumps({"schema": "fn64.title-denylist.v1", "names": ["foo"]}))

        bad_lists = [missing, malformed, wrong_schema, empty_names, norm_empty_name]
        if os.geteuid() != 0:
            os.chmod(unreadable, 0o000)
            bad_lists.append(unreadable)
        try:
            for bad in bad_lists:
                with self.assertRaises(RuntimeError, msg=f"expected fail-closed RuntimeError for {bad}"):
                    CP.assert_public_sanitized("# Clean ranking\n", index_map, denylist_path=bad)
                rc = CP.main([
                    "--night", "2026-12-20",
                    "--nightly-home", str(self.nightly_home),
                    "--ledger-dir", str(self.ledger_dir),
                    "--index", str(self.index_path),
                    "--exclusions", str(self.excl_path),
                    "--title-denylist", str(bad),
                    "--discover-bin", str(self.fake_discover),
                    "--out", str(self.root / f"out-{bad.stem}"),
                ])
                self.assertEqual(rc, 2, f"bundle must exit 2 for bad denylist {bad}")
        finally:
            if unreadable.exists():
                os.chmod(unreadable, 0o600)

        # Unnormalized denylist entry ("Retail Title") must normalize to catch both "retailtitle" and "Retail Title".
        mixed_denylist = self.root / "mixed-denylist.json"
        mixed_denylist.write_text(json.dumps({
            "schema": "fn64.title-denylist.v1",
            "names": ["Retail Title"],
            "cart_ids": ["ZZ99"],
        }))
        for leaked in (
            "Leaked retailtitle here",
            "Leaked Retail Title here",
            "Leaked Retail-Title here",
        ):
            with self.assertRaises(RuntimeError, msg=f"expected normalized denylist to catch: {leaked}"):
                CP.assert_public_sanitized(leaked, index_map, denylist_path=mixed_denylist)
        CP.assert_public_sanitized("# Clean ranking without matches\n", index_map, denylist_path=mixed_denylist)


if __name__ == "__main__":
    unittest.main()
