import contextlib
import io
import json
import os
import re
import sqlite3
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TOOL = Path(__file__).resolve().parent
sys.path.insert(0, str(TOOL))
sys.path.insert(0, str(TOOL.parent / "corpus-reel"))

import full  # noqa: E402  (corpus-reel driver; shares the signature normalizer)
import ledger  # noqa: E402
import normalize  # noqa: E402
import signature as sig  # noqa: E402
import store  # noqa: E402
import views  # noqa: E402

ROMS = [f"{i:x}" * 64 for i in range(1, 6)]  # synthetic, not ROM hashes
ROMS = [r[:64] for r in ROMS]


def git_sha(rev: str) -> str:
    return subprocess.run(["git", "-C", str(TOOL), "rev-parse", rev], capture_output=True, text=True, check=True).stdout.strip()


class SignatureTests(unittest.TestCase):
    def test_reel_and_ledger_share_one_panic_signature(self):
        cap = {"crash": {"location": "/Users/a/wt/crates/fn64-abi/src/x.rs:10:5", "message": "bad 0x1c at 12\nmore"}}
        self.assertEqual(full.crash_signature(cap), sig.panic_signature(cap["crash"]["location"], cap["crash"]["message"]))
        self.assertEqual(full.crash_signature(cap), "crates/fn64-abi/src/x.rs:10 | bad NxN at N")

    def test_crate_relative_sweep_location_gets_crates_prefix(self):
        self.assertEqual(sig.panic_site("fn64-abi/src/task_dispatch/a.rs:969:33"), "crates/fn64-abi/src/task_dispatch/a.rs:969")
        self.assertEqual(sig.panic_site("/abs/crates/fn64-abi/src/task_dispatch/a.rs:969:33"), "crates/fn64-abi/src/task_dispatch/a.rs:969")

    def test_refusal_and_boot_capture_collapse_numbers_and_banks(self):
        self.assertEqual(sig.refusal_signature("gate_rom_recompile: FAILED: 5 unsupported destination(s) block a full-game gate"),
                         "refuse:N unsupported destination(s) block a full-game gate")
        a = sig.boot_capture_signature("boot-capture: faulted at guest PC 0x80283674: outside RDRAM at (bank:8153347116CAB43F, pc=0x80283674)")
        b = sig.boot_capture_signature("boot-capture: faulted at guest PC 0x80000010: outside RDRAM at (bank:AAAA347116CAB43F, pc=0x1)")
        self.assertEqual(a, b)

    def test_signal_names(self):
        self.assertEqual(sig.signal_signature(-6), "signal:SIGABRT")
        self.assertEqual(sig.signal_signature(101), "exit:101")


class NormalizeTests(unittest.TestCase):
    def row(self, **kw):
        base = {"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "vi_fields": 60, "gfx_tasks": 0, "audio_tasks": 0, "blank": True}
        return {**base, **kw}

    def test_stall_classes_follow_the_census_vocabulary(self):
        cases = [
            (dict(vi_irqs=0, diag=["vi_irqs=0 pi_dma=0"]), "stall:no-vi/no-pi"),
            (dict(vi_irqs=0, diag=["vi_irqs=0 pi_dma=3"]), "stall:no-vi/pi"),
            (dict(gfx_tasks=4), "stall:gfx-uniform"),
            (dict(audio_tasks=4), "stall:audio-no-gfx"),
            (dict(diag=["pi_dma=0 rcp_started=0"]), "stall:no-pi"),
            (dict(diag=["pi_dma=9 rcp_started=0"]), "stall:pi-no-rsp-task"),
            (dict(blank=False), None),
        ]
        for kw, want in cases:
            self.assertEqual(normalize.runtime_result(ROMS[0], self.row(**kw), "sweep-60f").signature, want, kw)

    def test_blocked_queue_feeds_name_the_waiting_events(self):
        row = self.row(diag=["pi_dma=0"], census=[
            "census.events: [(7, RdramAddr(100)), (5, RdramAddr(200))]",
            "census.blocked_queue: addr=RdramAddr(100) cap=8 receivers=[BlockedReceiverEvidenceSnapshot { id: 3, priority: 70 }]",
            "census.blocked_queue: addr=RdramAddr(200) cap=8 receivers=[BlockedReceiverEvidenceSnapshot { id: 4026531840, priority: 150 }]",
        ])
        self.assertEqual(normalize.runtime_result(ROMS[0], row, "census-1800f").signature, "stall:no-pi waits:VI")

    def test_crash_without_counters_is_unmeasured_but_not_shown_in_that_run(self):
        res = normalize.runtime_result(ROMS[0], {"sha256": ROMS[0], "rc": -6, "panic_loc": "fn64-abi/src/a.rs:1:2", "panic_msg": "x"}, "sweep-60f")
        self.assertIsNone(res.vi_irqs)
        self.assertEqual(res.signature, "crates/fn64-abi/src/a.rs:1 | x")
        row = {c: getattr(res, c) for c in store.RESULT_COLUMNS}
        self.assertIs(views.metric(row, "B"), False)
        self.assertIs(views.metric(row, "rc0"), False)

    def test_timeout_wins_over_kill_signal(self):
        res = normalize.runtime_result(ROMS[0], self.row(rc=-15, timeout=True), "sweep-180f")
        self.assertEqual(res.signature, "timeout:wall")

    def test_gate_rows(self):
        ok = normalize.gate_result(ROMS[0], {"rc": 0, "err_class": None, "report": {"unsupported_destinations": 0}})
        bad = normalize.gate_result(ROMS[0], {"rc": 1, "err_class": "OutsideAllMappings"})
        cap = normalize.gate_result(ROMS[0], {"stage": "capture", "rc": 1})
        self.assertEqual((ok.stage_a, bad.stage_a, bad.signature, cap.stage_a), ("pass", "refuse", "refuse:OutsideAllMappings", "refuse"))

    def test_resolver_refuses_ambiguous_or_unknown_roms(self):
        resolve = normalize.make_resolver(ROMS + ["1" * 63 + "2"])
        self.assertEqual(resolve({"rom": ROMS[1][:12]}), ROMS[1])
        with self.assertRaises(normalize.SourceError):
            resolve({"rom": "1" * 12})
        with self.assertRaises(normalize.SourceError):
            resolve({"rc": 0})


class RecordTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.index = self.root / "index.json"
        self.index.write_text(json.dumps({"entries": [{"sha256": r, "path": f"/x/Title {i}.z64"} for i, r in enumerate(ROMS)]}))
        self.ldir = self.root / "ledger"
        self.sha_a, self.sha_b = git_sha("HEAD~1"), git_sha("HEAD")

    def tearDown(self):
        self.tmp.cleanup()

    def sweep(self, name, rows):
        p = self.root / name
        p.write_text("".join(json.dumps(r) + "\n" for r in rows))
        return p

    def cli(self, *argv):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            rc = ledger.main(["--dir", str(self.ldir), "--index", str(self.index), *argv])
        return rc, out.getvalue()

    def test_record_alerts_on_regression_and_stays_append_only(self):
        good = [{"sha256": r, "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False} for r in ROMS]
        worse = [dict(g) for g in good]
        worse[2] = {"sha256": ROMS[2], "rc": -6, "panic_loc": "fn64-render/src/lib.rs:4:2", "panic_msg": "boom 7"}
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("a.jsonl", good)))
        self.assertEqual(rc, 0, out)
        self.assertIn("0 regression", out)
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b, str(self.sweep("b.jsonl", worse)))
        self.assertEqual(rc, 0, out)
        self.assertIn(f"REGRESSION {ROMS[2][:12]}", out)
        regs = [json.loads(line) for line in (self.ldir / "regressions.jsonl").read_text().splitlines()]
        self.assertEqual([r["rom"] for r in regs], [ROMS[2]])
        self.assertEqual(set(regs[0]["dropped"]), {"rc0", "B", "C", "NU"})

        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b, str(self.root / "b.jsonl"))
        self.assertEqual(rc, 2)
        self.assertIn("already recorded as run 2", out)

        rc, out = self.cli("diff", self.sha_a[:8], self.sha_b[:8])
        self.assertIn("+0/-1", out)

        for name in ("ledger.sqlite", "ledger.html", "regressions.jsonl"):
            self.assertEqual(stat.S_IMODE((self.ldir / name).stat().st_mode), 0o600, name)
        self.assertEqual(stat.S_IMODE(self.ldir.stat().st_mode), 0o700)
        html = (self.ldir / "ledger.html").read_text()
        self.assertIn("Title 2", html)

        conn = sqlite3.connect(self.ldir / "ledger.sqlite")
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("UPDATE results SET rc=0")
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("DELETE FROM runs")

    def test_record_refuses_unknown_sha_unknown_kind_and_unknown_roms(self):
        src = self.sweep("a.jsonl", [{"sha256": ROMS[0], "rc": 0}])
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", "0" * 40, str(src))[0], 2)
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", str(src))[0], 2)
        with self.assertRaises(SystemExit):
            self.cli("record", "--kind", "sweep-61f", "--sha", self.sha_a, str(src))
        bad = self.sweep("bad.jsonl", [{"sha256": "f" * 64, "rc": 0}, {"rom": "abcd", "rc": 0}])
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(bad))
        self.assertEqual(rc, 2)
        self.assertIn("row 2", out)

    def test_truncated_sweep_message_shares_the_reel_issue_when_unique(self):
        conn = store.connect(self.ldir)
        long_msg = "execute_raw_dpc_task_batch: backend error: texture rectangle evaluates only TEXEL0 inputs in this path"
        store.set_signature_meta(conn, sig.panic_signature("crates/fn64-abi/src/t.rs:9:1", long_msg), 297, None, "reel")
        rows = [{"sha256": ROMS[0], "rc": -6, "panic_loc": "fn64-abi/src/t.rs:9:3", "panic_msg": long_msg[:60]}]
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("t.jsonl", rows)))
        self.assertEqual(rc, 0, out)
        rc, out = self.cli("sig", "297")
        self.assertIn("| execute_raw_dpc_task_batch: backend error: texture rectangle\n  issue #297", out)


class ManifestAndPrivacyTests(unittest.TestCase):
    def test_legacy_manifest_is_well_formed(self):
        data = json.loads((TOOL / "legacy-sources.json").read_text())
        paths = [s["path"] for s in data["sources"]] + [s["path"] for s in data["skipped"]]
        self.assertEqual(len(paths), len(set(paths)))
        for s in data["sources"]:
            self.assertIn(s["kind"], store.KINDS, s)
            self.assertIn(s["scope"], store.SCOPES, s)
            self.assertIn(s["confidence"], store.SHA_CONFIDENCE, s)
            self.assertEqual(s["sha"] is None, s["confidence"] == "unknown", s)

    def test_owner_rules_compile(self):
        rules = ledger.owner_rules()
        self.assertEqual(ledger.owner_for("refuse:OutsideAllMappings", rules), "Lane 3 (#721/#765 Stage A)")
        self.assertEqual(ledger.owner_for("stall:no-vi/no-pi", rules), "Lane 4 (early boot)")

    def test_tool_files_hold_no_rom_hashes(self):
        for p in TOOL.iterdir():
            if p.is_file() and p.suffix in (".py", ".json", ".html", ".md"):
                text = p.read_text(encoding="utf-8")
                if p.name == "test_ledger.py":
                    continue
                self.assertIsNone(re.search(r"\b[0-9a-f]{64}\b", text), p.name)


if __name__ == "__main__":
    unittest.main()
