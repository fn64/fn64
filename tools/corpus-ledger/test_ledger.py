import contextlib
import io
import json
import os
import re
import socket
import sqlite3
import stat
import subprocess
import sys
import hashlib
import tempfile
import threading
import unittest
import unittest.mock
from unittest import mock
from pathlib import Path

TOOL = Path(__file__).resolve().parent
sys.path.insert(0, str(TOOL))
sys.path.insert(0, str(TOOL.parent / "corpus-reel"))

import full  # noqa: E402  (corpus-reel driver; shares the signature normalizer)
import ledger  # noqa: E402
import normalize  # noqa: E402
import reconcile  # noqa: E402
import romkey  # noqa: E402
import signature as sig  # noqa: E402
import store  # noqa: E402
import views  # noqa: E402

ROMS = [f"{i:x}" * 64 for i in range(1, 6)]  # synthetic, not ROM hashes
ROMS = [r[:64] for r in ROMS]


def git_sha(rev: str) -> str:
    return subprocess.run(["git", "-C", str(TOOL), "rev-parse", rev], capture_output=True, text=True, check=True).stdout.strip()


_OLD_ROOTS = re.compile(r"^.*?(?:^|/)((?:crates|tools|vendor|examples)/.*)$|^.*?/\.cargo/registry/src/[^/]+/(.*)$|^.*?/rustc/[0-9a-f]+/(.*)$")


def _old_reel_normalize_location(location: str) -> str:
    """tools/corpus-reel reel.normalize_location as of f63312ec, before the
    shared normalizer: the frozen oracle for the reel's issue keys."""
    loc = (location or "").replace("\\", "/")
    m = _OLD_ROOTS.match(loc)
    if m:
        return next(g for g in m.groups() if g)
    return loc.rsplit("/", 1)[-1] if "/" in loc else loc


def _old_reel_crash_signature(capture: dict) -> str:
    """tools/corpus-reel full.crash_signature as of f99d143d (line-free keys)."""
    crash = capture["crash"]
    where = re.sub(r":\d+(:\d+)?$", "", _old_reel_normalize_location(crash.get("location") or ""))
    message = (crash.get("message") or "").splitlines()[0] if crash.get("message") else ""
    message = re.sub(r"\b[0-9a-f]{32,}\b", "H", message)
    message = re.sub(r"0x[0-9a-fA-F]+", "0xN", message)
    message = re.sub(r"\d+", "N", message)
    return f"{where} | {message[:160]}"


class SignatureTests(unittest.TestCase):
    CRASHES = [
        {"location": "/Users/a/wt/crates/fn64-abi/src/x.rs:10:5", "message": "bad 0x1c at 12\nmore"},
        {"location": "fn64-abi/src/task_dispatch/a.rs:969:33", "message": "panic 1"},
        {"location": "C:\\b\\crates\\fn64-abi\\src\\y.rs:3:1", "message": "h " + "ab" * 20},
        {"location": "/h/.cargo/registry/src/index-1/wgpu-0.1/src/lib.rs:7:2", "message": ""},
        {"location": "/rustc/0123abcd/library/core/src/panicking.rs:1:1", "message": "x"},
        {"location": "", "message": "no location"},
        {"location": "main.rs:4:4", "message": "y" * 300},
        {"location": "/abs/elsewhere/z.rs:2:2", "message": None},
    ]

    def test_reel_issue_keys_are_byte_identical_to_the_pre_ledger_reel(self):
        for crash in self.CRASHES:
            cap = {"crash": crash}
            self.assertEqual(full.crash_signature(cap), _old_reel_crash_signature(cap), crash)
            self.assertEqual(full.reel.normalize_location(crash["location"]), _old_reel_normalize_location(crash["location"]))

    def test_ledger_reads_crate_relative_sweep_locations_under_crates(self):
        self.assertEqual(sig.panic_site("fn64-abi/src/task_dispatch/a.rs:969:33", crate_relative=True), "crates/fn64-abi/src/task_dispatch/a.rs:969")
        self.assertEqual(sig.panic_site("/abs/crates/fn64-abi/src/task_dispatch/a.rs:969:33", crate_relative=True), "crates/fn64-abi/src/task_dispatch/a.rs:969")
        self.assertEqual(sig.panic_site("fn64-abi/src/task_dispatch/a.rs:969:33"), "a.rs:969")
        row = normalize.runtime_result(ROMS[0], {"rc": 101, "outcome": "panic:fn64-abi/src/a.rs:1:2"}, "sweep-60f")
        self.assertTrue(row.signature.startswith("crates/fn64-abi/src/a.rs:1 | "), row.signature)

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
        self.assertIs(views.metric(row, "B", "sweep-60f"), False)
        self.assertIs(views.metric(row, "rc0", "sweep-60f"), False)
        gate = {c: getattr(normalize.gate_result(ROMS[0], {"rc": 1, "err_class": "X"}), c) for c in store.RESULT_COLUMNS}
        self.assertIsNone(views.metric(gate, "B", "aot-gate"))

    def test_vi_counter_from_diag_still_classifies_the_stall(self):
        res = normalize.runtime_result(ROMS[0], {"sha256": ROMS[0], "rc": 0, "blank": True, "diag": ["vi_irqs=0 pi_dma=0"]}, "sweep-180f")
        self.assertEqual(res.signature, "stall:no-vi/no-pi")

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


class ConcurrentRecordTests(unittest.TestCase):
    def test_second_writer_sees_the_first_writers_run_as_a_duplicate(self):
        # Forces: writer B starts its duplicate check while writer A's insert of the same
        # source is uncommitted, then A commits. B must refuse, not insert a second copy.
        with tempfile.TemporaryDirectory() as tmp:
            ldir = Path(tmp)
            run = store.Run(fn64_sha="a" * 40, sha_confidence="recorded", kind="sweep-60f", scope="main",
                            label="x", source_file="x.jsonl", source_digest="d" * 64, recorded_at="t")
            results = [store.Result(rom_sha256=ROMS[0], rc=0)]
            a = store.connect(ldir)
            a.execute("BEGIN IMMEDIATE")
            a.execute("INSERT INTO runs (fn64_sha,sha_confidence,kind,scope,label,source_file,source_digest,recorded_at,rom_count)"
                      " VALUES (?,?,?,?,?,?,?,?,0)", ("a" * 40, "recorded", "sweep-60f", "main", "x", "x.jsonl", "d" * 64, "t"))
            b_waiting = threading.Event()
            outcome = []

            def writer_b():
                b = store.connect(ldir)
                b.set_trace_callback(lambda sql: b_waiting.set() if sql.lstrip().upper().startswith(("BEGIN IMMEDIATE", "INSERT INTO RUNS")) else None)
                try:
                    with store.write_txn(b):
                        outcome.append(store.insert_run(b, run, results))
                except store.DuplicateRun as e:
                    outcome.append(e)

            t = threading.Thread(target=writer_b)
            t.start()
            self.assertTrue(b_waiting.wait(10))
            a.commit()
            t.join(30)
            self.assertIsInstance(outcome[0], store.DuplicateRun)
            self.assertEqual(a.execute("SELECT COUNT(*) FROM runs").fetchone()[0], 1)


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

    def index_rows(self):
        return [e["sha256"] for e in json.loads(self.index.read_text())["entries"]]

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
        rc, out = self.cli("record", "--kind", "census-600f", "--sha", self.sha_a, str(self.sweep("a.jsonl", good)))
        self.assertEqual(rc, 0, out)
        self.assertIn("0 regression", out)
        rc, out = self.cli("record", "--kind", "census-600f", "--sha", self.sha_b, str(self.sweep("b.jsonl", worse)))
        self.assertEqual(rc, 0, out)
        self.assertIn(f"REGRESSION {ROMS[2][:12]}", out)
        regs = [json.loads(line) for line in (self.ldir / "regressions.jsonl").read_text().splitlines()]
        self.assertEqual([r["rom"] for r in regs], [ROMS[2]])
        self.assertEqual(regs[0]["regression"], "stage NU -> none")

        rc, out = self.cli("record", "--kind", "census-600f", "--sha", self.sha_b, str(self.root / "b.jsonl"))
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

    def test_candidate_runs_never_become_the_regression_baseline(self):
        dead = [{"sha256": r, "rc": 0, "vi_irqs": 0, "blank": True} for r in ROMS]
        live = [{"sha256": r, "rc": 0, "vi_irqs": 60, "blank": False} for r in ROMS]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("m1.jsonl", dead)))[0], 0)
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b, "--scope", "candidate", str(self.sweep("c.jsonl", live)))
        self.assertIn("0 regression", out)
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b, str(self.sweep("m2.jsonl", dead)))
        self.assertEqual(rc, 0, out)
        self.assertIn("0 regression", out)

    def test_a_candidate_is_compared_only_with_main_runs_at_its_base(self):
        dead = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 0, "blank": True}]
        live = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False}]
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_a, str(self.sweep("m1.jsonl", dead)))[0], 0)
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b, str(self.sweep("m2.jsonl", live)))[0], 0)
        # Built on sha_a: main run #2 at sha_b is a different base, so its live row is no baseline.
        rc, out = self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b, "--scope", "candidate",
                           "--base", self.sha_a, str(self.sweep("c1.jsonl", dead)))
        self.assertEqual(rc, 0, out)
        self.assertIn(f"compared with main census-600f run(s) at its base {self.sha_a[:10]}: #1", out)
        self.assertIn("0 regression", out)
        rc, out = self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b, "--scope", "candidate",
                           "--base", self.sha_b, str(self.sweep("c2.jsonl", dead + [{"sha256": ROMS[3], "rc": 0}])))
        self.assertEqual(rc, 0, out)
        self.assertIn(f"REGRESSION {ROMS[0][:12]}", out)
        other = git_sha("HEAD~2")
        rc, out = self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b, "--scope", "candidate",
                           "--base", other, str(self.sweep("c3.jsonl", dead + [{"sha256": ROMS[1], "rc": 0}])))
        self.assertIn(f"no main census-600f run at its base {other[:10]}; no regression check", out)
        rc, out = self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b, "--base", self.sha_a,
                           str(self.sweep("m3.jsonl", live + [{"sha256": ROMS[2], "rc": 0}])))
        self.assertEqual(rc, 2, out)
        self.assertIn("--base is for a candidate run", out)

        # A flag logged under the old rule (candidate #3 against main #2) is retracted by recheck.
        log = self.ldir / "regressions.jsonl"
        store.append_private(log, json.dumps({"rom": ROMS[0], "run_id": 3, "regression": "stage NU -> none", "rule": "stage-reached"}))
        rc, out = self.cli("--no-summary", "recheck", "--run", "3", "--base", self.sha_a, "--reason", "same-base rule")
        self.assertEqual(rc, 0, out)
        self.assertIn("run #3: 1 logged regression(s) retracted, 0 found now", out)
        rc, out = self.cli("--no-summary", "recheck", "--run", "4", "--base", self.sha_b, "--reason", "same-base rule")
        self.assertIn("run #4: 0 logged regression(s) retracted, 1 found now", out)
        live_logged = ledger.logged_regressions(log)
        self.assertEqual(sorted(k[0] for k in live_logged), [4])
        # Logged against a baseline other than the one the rule now picks: retracted and logged again.
        store.append_private(log, json.dumps({"rom": ROMS[0], "run_id": 4, "regression": "stage NU -> none", "prev_run_id": 1}))
        rc, out = self.cli("--no-summary", "recheck", "--run", "4", "--base", self.sha_b, "--reason", "baseline")
        self.assertIn("run #4: 1 logged regression(s) retracted, 1 found now", out)
        self.assertEqual([r["prev_run_id"] for r in ledger.logged_regressions(log).values()], [2])
        # Withdrawn by hand: the stored rows still read as a regression, and recheck leaves it withdrawn.
        rc, out = self.cli("--no-summary", "retract", "--run", "4", "--rom", ROMS[0][:12], "--reason", "measurement artifact")
        self.assertEqual(rc, 0, out)
        self.assertIn(f"retracted run #4 {ROMS[0][:12]} stage NU -> none", out)
        self.assertIn("no logged, unretracted regression", self.cli("--no-summary", "retract", "--run", "4", "--rom", ROMS[0][:12], "--reason", "x")[1])
        rc, out = self.cli("--no-summary", "recheck", "--run", "4", "--base", self.sha_b, "--reason", "after retract")
        self.assertIn("run #4: 0 logged regression(s) retracted, 0 found now", out)
        self.assertIn(f"withdrawn by hand, not logged again: {ROMS[0][:12]} stage NU -> none", out)
        self.assertNotIn("REGRESSION", out)
        self.assertEqual(ledger.logged_regressions(log), {})
        self.assertEqual([json.loads(l)["retracted"] for l in log.read_text().splitlines() if "retracted" in l],
                         ["recheck: same-base rule", "recheck: baseline", "measurement artifact"])

    def test_stage_drops_across_an_input_boundary_with_a_press_are_not_regressions(self):
        boundary = {"change": self.sha_b, "issue": 1, "why": "input reaches the game"}
        with mock.patch.object(views, "INPUT_BOUNDARIES", (boundary,)):
            pre = {"fn64_sha": self.sha_a, "flags": "--fields 600 --press-a-at 60", "knobs": None}
            post = {"fn64_sha": self.sha_b, "flags": None, "knobs": "pace-60hz press-a@60"}
            quiet = {"fn64_sha": self.sha_b, "flags": "--fields 600 (no --press-a-at)", "knobs": "press A off"}
            self.assertIs(views.input_boundary(pre, post, ledger.contains), boundary)
            self.assertIs(views.input_boundary({**pre, "flags": None}, post, ledger.contains), boundary)
            # Past the change without a press, both sides measured no input.
            self.assertIsNone(views.input_boundary(pre, quiet, ledger.contains))
            self.assertIsNone(views.input_boundary(post, post, ledger.contains))
            self.assertIsNone(views.input_boundary({**pre, "fn64_sha": None}, post, ledger.contains))
            self.assertTrue(views.input_dependent("stage NU -> C", "census-600f"))
            self.assertTrue(views.input_dependent("stage D2 -> D1", "stage-d"))
            self.assertFalse(views.input_dependent("stage B -> none", "census-600f"))
            self.assertFalse(views.input_dependent("stage NU -> none", "census-600f"))
            self.assertFalse(views.input_dependent("fields 1800 -> 37 at stage B", "census-600f"))

            shown = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False},
                     {"sha256": ROMS[1], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False}]
            later = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": True},
                     {"sha256": ROMS[1], "rc": 0, "vi_irqs": 0, "gfx_tasks": 0, "blank": True}]
            self.assertEqual(self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_a,
                                      "--knobs", "press-a@60", str(self.sweep("p1.jsonl", shown)))[0], 0)
            rc, out = self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b,
                               "--knobs", "press-a@60", str(self.sweep("p2.jsonl", later)))
            self.assertEqual(rc, 0, out)
            self.assertIn(f"input boundary, not compared: {ROMS[0][:12]} stage NU -> C (run #1 -> #2 straddle "
                          f"{self.sha_b[:9]} (#1): input reaches the game)", out)
            self.assertNotIn(f"REGRESSION {ROMS[0][:12]}", out)
            self.assertIn(f"REGRESSION {ROMS[1][:12]}", out)
            # A flag logged before the rule knew the boundary is retracted by recheck.
            log = self.ldir / "regressions.jsonl"
            store.append_private(log, json.dumps({"rom": ROMS[0], "run_id": 2, "regression": "stage NU -> C", "prev_run_id": 1}))
            rc, out = self.cli("--no-summary", "recheck", "--run", "2", "--reason", "input boundary")
            self.assertIn("run #2: 1 logged regression(s) retracted, 1 found now", out)
            self.assertEqual(sorted(k[1] for k in ledger.logged_regressions(log)), [ROMS[1]])
            # Without a press past the change, the same drop is a regression.
            rc, out = self.cli("--no-summary", "record", "--kind", "census-1800f", "--sha", self.sha_a,
                               "--knobs", "press-a@60", str(self.sweep("q1.jsonl", shown[:1])))
            rc, out = self.cli("--no-summary", "record", "--kind", "census-1800f", "--sha", self.sha_b,
                               str(self.sweep("q2.jsonl", later[:1])))
            self.assertIn(f"REGRESSION {ROMS[0][:12]}", out)

    def test_a_stage_a_row_compares_only_with_an_earlier_row_at_its_gate_input(self):
        cold_pass = [{"sha256": ROMS[1], "rc": 0, "gate_input": "cold"}]
        capture_pass = [{"sha256": ROMS[0], "rc": 0, "gate_input": "capture"},
                        {"sha256": ROMS[1], "rc": 0, "gate_input": "capture"},
                        {"sha256": ROMS[2], "rc": 0}]
        cold_refuse = [{"sha256": r, "rc": 1, "gate_input": "cold"} for r in ROMS[:3]]
        for name, rows, sha in (("c0.jsonl", cold_pass, self.sha_a), ("c1.jsonl", capture_pass, self.sha_a)):
            self.assertEqual(self.cli("--no-summary", "record", "--kind", "aot-gate", "--sha", sha, str(self.sweep(name, rows)))[0], 0)
        rc, out = self.cli("--no-summary", "record", "--kind", "aot-gate", "--sha", self.sha_b, str(self.sweep("c2.jsonl", cold_refuse)))
        self.assertEqual(rc, 0, out)
        # Only a capture pass before: not compared.
        self.assertIn(f"gate input changed, not compared: {ROMS[0][:12]} stage A -> none (run #2 capture -> #3 cold)", out)
        self.assertNotIn(f"REGRESSION {ROMS[0][:12]}", out)
        # A cold pass before the capture one: compared with it.
        self.assertIn(f"gate input changed, not compared: {ROMS[1][:12]} stage A -> none (run #2 capture -> #3 cold)", out)
        self.assertIn(f"REGRESSION {ROMS[1][:12]}", out)
        self.assertIn("(run #1 @", out)
        # A row recorded before gate rows carried gate_input still compares.
        self.assertIn(f"REGRESSION {ROMS[2][:12]}", out)
        self.assertNotIn(f"not compared: {ROMS[2][:12]}", out)

    def test_nu_is_ever_reached_where_the_row_carries_first_nonuniform_field(self):
        hook = "panic_counters: vi_irqs=40 gfx_tasks=9 blank=true first_nonuniform_field=12"
        self.assertIs(normalize._non_uniform({"blank": True, "first_nonuniform_field": 39}), True)
        self.assertIs(normalize._non_uniform({"blank": False, "first_nonuniform_field": -1}), False)
        self.assertIs(normalize._non_uniform({"panic_counters": [hook]}), True)
        self.assertIs(normalize._non_uniform({"blank": False}), True)
        self.assertIsNone(normalize.nu_ever({"blank": False}))
        # A row stored under the last-frame reading counts as ever reached.
        stored = {"raw": json.dumps({"blank": True, "first_nonuniform_field": 39}), "non_uniform": 0}
        self.assertEqual((views._nu_reading(stored)["non_uniform"], views._nu_reading(stored)["nu_basis"]), (1, "ever"))
        self.assertEqual(views._nu_reading({"raw": None, "non_uniform": 1})["nu_basis"], "fallback")
        self.assertIsNone(views._nu_reading({"raw": None, "non_uniform": None})["nu_basis"])

        shown = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False, "first_nonuniform_field": 30},
                 {"sha256": ROMS[1], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False}]
        # Both crash during a fade: the last frame is uniform.
        faded = [{"sha256": ROMS[0], "rc": 101, "vi_irqs": 50, "gfx_tasks": 3, "blank": True, "first_nonuniform_field": 30},
                 {"sha256": ROMS[1], "rc": 101, "vi_irqs": 50, "gfx_tasks": 3, "blank": True}]
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_a, str(self.sweep("n1.jsonl", shown)))[0], 0)
        rc, out = self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b, str(self.sweep("n2.jsonl", faded)))
        self.assertEqual(rc, 0, out)
        self.assertNotIn(f"REGRESSION {ROMS[0][:12]}", out)
        self.assertIn(f"REGRESSION {ROMS[1][:12]}", out)
        board = views.scoreboard(ledger.state_of(store.connect(self.ldir), []), [{"sha256": r} for r in ROMS[:2]])
        self.assertEqual((board["rows"]["stage_c_nonuniform"], board["rows"]["stage_c_nonuniform_fallback"]), (1, 0))

    def test_a_multiline_record_json_is_one_row(self):
        rec = {"schema": "fn64.k10-probe.run.v1", "rom_sha256": ROMS[0], "outcome": "completed", "timed_out": False,
               "vi_irqs": 60, "vi_fields": 60, "gfx_tasks": 28, "audio_tasks": 63, "blank": False,
               "first_nonuniform_field": 5, "elapsed_secs": 2.5, "fields_per_second": 24.0, "requested": {"fields": 60}}
        src = self.root / "record.json"
        src.write_text(json.dumps(rec, indent=2))
        rc, out = self.cli("--no-summary", "record", "--kind", "aot-60f", "--sha", self.sha_a, "--scope", "candidate", str(src))
        self.assertEqual(rc, 0, out)
        row = store.connect(self.ldir).execute("SELECT rc, vi_irqs, non_uniform, cpu_s, fields_per_sec FROM results").fetchone()
        self.assertEqual(tuple(row), (0, 60, 1, 2.5, 24.0))
        self.assertEqual(len(normalize.parse_jsonl("x", json.dumps([rec, rec]))), 2)
        with self.assertRaisesRegex(normalize.SourceError, "x:2: not JSON"):
            normalize.parse_jsonl("x", json.dumps(rec) + "\n{broken\n")

    def test_600_fields_is_the_canonical_horizon_and_60f_only_warns(self):
        shown = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False, "first_nonuniform_field": 9}]
        lost = [{"sha256": ROMS[0], "rc": 101, "vi_irqs": 60, "gfx_tasks": 0, "blank": True, "first_nonuniform_field": -1}]
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("e1.jsonl", shown)))[0], 0)
        rc, out = self.cli("--no-summary", "record", "--kind", "sweep-60f", "--sha", self.sha_b, str(self.sweep("e2.jsonl", lost)))
        self.assertEqual(rc, 0, out)
        self.assertIn(f"EARLY WARNING {ROMS[0][:12]} stage NU -> B", out)
        self.assertNotIn("REGRESSION", out)
        self.assertFalse((self.ldir / "regressions.jsonl").exists() and (self.ldir / "regressions.jsonl").read_text().strip())
        self.assertEqual(len((self.ldir / "early-warnings.jsonl").read_text().splitlines()), 1)
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b, str(self.sweep("e3.jsonl", shown)))[0], 0)
        board = views.scoreboard(ledger.state_of(store.connect(self.ldir), []), [{"sha256": ROMS[0]}])
        self.assertEqual((board["rows"]["stage_c_rendered_gfx"], board["rows"]["stage_c_nonuniform"]), (1, 1))
        self.assertEqual((board["rows"]["stage_c_rendered_gfx_60f"], board["rows"]["stage_c_nonuniform_60f"]), (0, 0))
        # An A/B arm at the same sha logs no regressions; only a candidate can be one.
        rc, out = self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b, "--scope", "candidate",
                           "--base", self.sha_b, "--ab-arm", str(self.sweep("e4.jsonl", lost)))
        self.assertEqual(rc, 0, out)
        self.assertIn("A/B arm: no regression check", out)
        self.assertNotIn("REGRESSION", out)
        self.assertIn("--ab-arm is for a candidate run", self.cli("--no-summary", "record", "--kind", "census-600f", "--sha",
                                                                   self.sha_b, "--ab-arm", str(self.sweep("e5.jsonl", lost)))[1])

    def test_perf_rows_compare_ms_per_vi_and_a_v8_ledger_takes_them(self):
        old = self.old_store("56c73e965")
        old.connect(self.ldir).close()

        def perf(name, ms, **extra):
            row = {"sha256": ROMS[0], "rank": 2, "rc": 0, "outcome": "completed", "vi_fields": 600, "ms_per_vi": ms,
                   "hotspots": [{"frame": "f", "share": 0.5}], **extra}
            return self.cli("--no-summary", "record", "--kind", "perf-aot", "--mode", "aot", "--sha", self.sha_b,
                            str(self.sweep(name, [row])))

        rc, out = perf("p1.jsonl", 10.0)
        self.assertEqual(rc, 0, out)
        conn = store.connect(self.ldir)
        self.assertEqual([tuple(r) for r in conn.execute("SELECT ms_per_vi, exec_mode FROM results JOIN runs USING (run_id)")], [(10.0, "aot")])
        rc, out = perf("p2.jsonl", 10.5)
        self.assertNotIn("REGRESSION", out)
        rc, out = perf("p3.jsonl", 11.1)
        self.assertIn("perf 10.50 -> 11.10 ms/VI (+5.7%) (run #2", out)
        rc, out = perf("p4.jsonl", None, rc=101, outcome="failed", panic_loc="fn64-abi/src/a.rs:1:2", panic_msg="boom")
        self.assertEqual(rc, 0, out)
        self.assertIn("perf 11.10 ms/VI -> failed (", out, out)
        self.assertIn("needs ms_per_vi > 0", perf("p5.jsonl", 0)[1])
        self.assertIn("contradicts", self.cli("--no-summary", "record", "--kind", "perf-aot", "--mode", "dynamic", "--sha",
                                              self.sha_b, str(self.sweep("p6.jsonl", [{"sha256": ROMS[0], "rc": 0}])))[1])
        trend = views.perf_trend(ledger.state_of(store.connect(self.ldir), []))
        self.assertEqual(trend["roms"][ROMS[0]]["ms"], [10.0, 10.5, 11.1, None])
        # A writer still on the v8 store inserts into the upgraded ledger.
        conn = old.connect(self.ldir)
        run = old.Run(fn64_sha=self.sha_a, sha_confidence="recorded", kind="sweep-60f", scope="main", label="v8",
                      source_file="v8", source_digest="v8", recorded_at="t")
        with old.write_txn(conn):
            old.insert_run(conn, run, [old.Result(rom_sha256=ROMS[0], rc=0, vi_irqs=5)])
        self.assertEqual(store.connect(self.ldir).execute("PRAGMA user_version").fetchone()[0], store.SCHEMA_VERSION)

    def test_complete_identity_keys_results_and_reuse_takes_only_comparable_main_rows(self):
        ident = lambda base, **over: json.dumps({"base": base, "horizon_fields": 600, "timeout_s": 120, "knobs": ["--fields", "600"],
                                                 "instrumentation": ["diag-census"], "env": {"FN64_NO_AUDIO": "1"},
                                                 "schema": "t.v1", **over})
        desc = lambda base, **over: ["--mode", "dynamic", "--binary", "b" * 64, "--flags=", "--policy", "press-a-60",
                                     "--seed", "none", "--identity", ident(base, **over)]
        rows = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 600, "gfx_tasks": 4, "elapsed": 9.5},
                {"sha256": ROMS[1], "rc": 0, "vi_irqs": 30, "timeout": True},
                {"sha256": ROMS[2], "rc": 101, "vi_irqs": 0, "panic_loc": "fn64-abi/src/a.rs:1:2", "panic_msg": "x"}]
        rc, out = self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b, *desc(self.sha_b),
                           str(self.sweep("i1.jsonl", rows)))
        self.assertEqual(rc, 0, out)
        self.assertIn("results keyed", out)
        # The same description recorded as a candidate is never main evidence.
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b, "--scope", "candidate",
                                  "--base", self.sha_b, *desc(self.sha_b), str(self.sweep("i2.jsonl", rows[1:2])))[0], 0)

        def reuse(*argv):
            rc, out = self.cli("reuse", "--kind", "census-600f", "--sha", self.sha_b, "--json", *argv)
            self.assertEqual(rc, 0, out)
            # stderr shares `out`: a GC'd connection's ResourceWarning can land there.
            return json.loads(next(line for line in out.splitlines() if line.startswith("{")))

        got = reuse(*desc(self.sha_b))
        self.assertEqual([r["rom"] for r in got["reused"]], [ROMS[0], ROMS[2]])
        self.assertEqual(sorted(got["missing"]), sorted(set(ROMS) - {ROMS[0], ROMS[2]}))
        row = got["reused"][0]["row"]
        self.assertNotIn("elapsed", row)
        self.assertEqual((row["reused_from"]["run_id"], row["vi_irqs"]), (1, 600))
        # Any other horizon, instrumentation or binary keys differently, and so does another commit.
        for argv in (desc(self.sha_b, horizon_fields=1800), desc(self.sha_b, instrumentation=[]),
                     [*desc(self.sha_b)[:2], "--binary", "c" * 64, *desc(self.sha_b)[4:]]):
            self.assertEqual(reuse(*argv)["reused"], [])
        rc, out = self.cli("reuse", "--kind", "census-600f", "--sha", self.sha_a, *desc(self.sha_a))
        self.assertIn("0 of", out)
        # Incomplete or inconsistent identities are refused.
        self.assertIn("is not the main run's own commit", self.cli("--no-summary", "record", "--kind", "census-600f", "--sha",
                                                                   self.sha_b, *desc(self.sha_a), str(self.sweep("i3.jsonl", rows[:1])))[1])
        bad = json.loads(ident(self.sha_b))
        del bad["env"]
        self.assertIn("identity needs exactly", self.cli("reuse", "--kind", "census-600f", "--sha", self.sha_b,
                                                         *desc(self.sha_b)[:-1], json.dumps(bad))[1])
        rc, out = self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b, str(self.sweep("i4.jsonl", rows[:1])))
        self.assertIn("results unkeyed (no --identity), so never reused", out)

    def test_the_headline_counts_only_census_host_runs_with_the_canonical_settings(self):
        import nightly

        policy, settings = nightly.canonical_census()
        desc = lambda **over: ["--mode", "dynamic", "--binary", "b" * 64, "--flags=", "--policy", policy, "--seed", "none",
                               "--identity", json.dumps({**settings, "base": self.sha_b, **over})]
        lit = [{"sha256": r, "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False, "first_nonuniform_field": 9} for r in ROMS[:2]]
        dark = [{"sha256": r, "rc": 0, "vi_irqs": 60, "gfx_tasks": 0, "blank": True} for r in ROMS[:2]]

        def record(name, rows, *argv):
            rc, out = self.cli("--no-summary", "record", "--kind", "census-600f", *argv, str(self.sweep(name, rows)))
            self.assertEqual(rc, 0, out)
            return out

        record("h1.jsonl", dark, "--sha", self.sha_a)
        self.assertIn("0 regression", record("off.jsonl", lit, "--sha", self.sha_b, "--host", "elsewhere"))
        # The census host's canonical run is never compared with the other host's lit rows.
        self.assertIn("0 regression", record("h2.jsonl", dark, "--sha", self.sha_b, *desc()))
        record("t40.jsonl", [{**r, "elapsed": 7.5} for r in lit], "--sha", self.sha_b, *desc(timeout_s=40))
        board = views.scoreboard(ledger.state_of(store.connect(self.ldir), []), [{"sha256": r} for r in ROMS[:2]])
        self.assertEqual((board["distinct"]["stage_c_rendered_gfx"], board["distinct"]["runs"]), (0, [3]))
        self.assertEqual([(e["run_id"], e["reason"]) for e in board["evidence_only"]],
                         [(2, "recorded on elsewhere, not the census host"),
                          (4, "census settings differ from the nightly's canonical census")])
        rc, out = self.cli("--no-summary", "scoreboard")
        self.assertIn("evidence only, not counted: 2 main run(s); #2 census-600f (recorded on elsewhere", out)
        # The other host's runs are the census host when its name is listed.
        with mock.patch.dict(os.environ, {"FN64_LEDGER_HOME_HOSTS": f"{socket.gethostname()}, elsewhere"}):
            board = views.scoreboard(ledger.state_of(store.connect(self.ldir), []), [{"sha256": r} for r in ROMS[:2]])
        self.assertEqual([e["run_id"] for e in board["evidence_only"]], [4])

    def test_stage_d_dir_and_its_verdicts_are_one_source(self):
        d = self.root / "sd"
        d.mkdir()
        (d / "verdicts.json").write_text(json.dumps({ROMS[0]: {"d0": True, "d1": False, "d2": False, "blocker": "input_ignored"}}))
        self.assertEqual(self.cli("record", "--kind", "stage-d", "--sha", self.sha_a, str(d))[0], 0)
        rc, out = self.cli("record", "--kind", "stage-d", "--sha", self.sha_a, str(d / "verdicts.json"))
        self.assertEqual(rc, 2)
        self.assertIn("already recorded", out)

    def test_reel_without_a_recorded_commit_needs_sha(self):
        rec = self.root / "full-x/roms/abc/play"
        rec.mkdir(parents=True)
        (rec / "record.json").write_text(json.dumps({"rom_sha256": ROMS[0], "capture": {"vi_fields": 10, "vi_interrupts": 10}}))
        rc, out = self.cli("record", "--kind", "reel", str(self.root / "full-x"))
        self.assertEqual(rc, 2)
        self.assertIn("names no fn64 commit", out)
        self.assertFalse(store.runs(store.connect(self.ldir)))

    def test_sig_lists_roms_blocked_by_a_refusal(self):
        rows = [{"sha256": ROMS[0], "rc": 1, "err_class": "OutsideAllMappings"}]
        self.assertEqual(self.cli("record", "--kind", "aot-gate", "--sha", self.sha_a, str(self.sweep("g.jsonl", rows)))[0], 0)
        rc, out = self.cli("sig", "refuse:Outside")
        self.assertIn("now: " + ROMS[0][:12], out)

    def test_record_refuses_unknown_sha_unknown_kind_and_unknown_roms(self):
        src = self.sweep("a.jsonl", [{"sha256": ROMS[0], "rc": 0}])
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", "0" * 40, str(src))[0], 2)
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", str(src))[0], 2)
        with self.assertRaises(SystemExit):
            self.cli("record", "--kind", "sweep-61f", "--sha", self.sha_a, str(src))
        bad = self.sweep("bad.jsonl", [{"sha256": ROMS[0], "rc": 0}, {"rom": "abcd", "rc": 0}])
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(bad))
        self.assertEqual(rc, 2)
        self.assertIn("row 2", out)
        unknown = self.sweep("unknown.jsonl", [{"sha256": "f" * 64, "rc": 0}])
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(unknown))
        self.assertEqual(rc, 2)
        self.assertIn("not in the ROM index", out)

    def test_truncated_sweep_message_shares_the_reel_issue_when_unique(self):
        conn = store.connect(self.ldir)
        long_msg = "execute_raw_dpc_task_batch: backend error: texture rectangle evaluates only TEXEL0 inputs in this path"
        with store.write_txn(conn):
            store.set_signature_meta(conn, sig.panic_signature("crates/fn64-abi/src/t.rs:9:1", long_msg), 297, None, "reel")
        rows = [{"sha256": ROMS[0], "rc": -6, "panic_loc": "fn64-abi/src/t.rs:9:3", "panic_msg": long_msg[:60]}]
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("t.jsonl", rows)))
        self.assertEqual(rc, 0, out)
        rc, out = self.cli("sig", "297")
        self.assertIn("| execute_raw_dpc_task_batch: backend error: texture rectangle\n  issue #297", out)


    # --- adversarial-review regressions ---------------------------------------------------

    def run_ids(self):
        return [r["run_id"] for r in store.runs(store.connect(self.ldir))]

    def test_panic_without_exit_code_is_a_crash_that_drops_stages(self):
        live = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False}]
        for i, outcome in enumerate(("panic:fn64-abi/src/a.rs:1:2", "sigbus")):
            self.ldir = self.root / f"ledger-{i}"
            self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("l.jsonl", live)))[0], 0)
            rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b, str(self.sweep(f"p{i}.jsonl", [{"sha256": ROMS[0], "outcome": outcome}])))
            self.assertEqual(rc, 0, out)
            self.assertIn("stage NU -> none", out)

    def test_uniform_row_without_exit_code_is_not_a_clean_stall(self):
        self.assertIsNone(normalize.runtime_result(ROMS[0], {"vi_irqs": 3, "blank": True}, "sweep-60f").signature)
        self.assertEqual(normalize.runtime_result(ROMS[0], {"rc": 0, "vi_irqs": 3, "blank": True}, "sweep-60f").signature, "stall:vi-no-rsp-task")

    def test_late_upload_of_an_older_measurement_at_one_sha_does_not_win(self):
        live = self.sweep("new.jsonl", [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "blank": False}])
        dead = self.sweep("old.jsonl", [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 0, "blank": True}])
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--started-at", "2026-12-01T13:00:00+00:00", str(live))[0], 0)
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--started-at", "2026-12-01T12:00:00.900+00:00", str(dead))
        self.assertEqual(rc, 0, out)
        self.assertIn("0 regression", out)
        late = self.sweep("late.jsonl", [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 0, "blank": True, "n": 2}])
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--started-at", "2026-12-01T13:00:00.100+00:00", str(late))
        self.assertEqual(rc, 0, out)
        live2 = self.sweep("new2.jsonl", [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "blank": False, "n": 3}])
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--started-at", "2026-12-01T13:00:00.900+00:00", str(live2))
        self.assertEqual(rc, 0, out)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        self.assertIs(views.latest_matrix(state, [ROMS[0]])[ROMS[0]]["stages"]["B"][0], True)

    def test_stage_c_counts_raw_kick_gfx_starts_and_keeps_old_rows(self):
        def starts(gfx, audio):
            return {"shim": {"gfx": 0, "audio": 0, "other": 0}, "raw_kick": {"gfx": gfx, "audio": audio, "other": 0}}
        rows = [
            {"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "gfx_tasks": 0},
            {"sha256": ROMS[1], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3},
            {"sha256": ROMS[2], "rc": 0, "vi_irqs": 60, "gfx_tasks": 0, "rsp_task_starts": starts(5, 0)},
            {"sha256": ROMS[3], "rc": 0, "vi_irqs": 60, "gfx_tasks": 0, "rsp_task_starts": starts(0, 4)},
            {"sha256": ROMS[4], "rc": 0, "vi_irqs": 60},
        ]
        rc, out = self.cli("record", "--kind", "census-600f", "--sha", self.sha_a, str(self.sweep("k.jsonl", rows)))
        self.assertEqual(rc, 0, out)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        matrix = views.latest_matrix(state, ROMS)
        self.assertEqual([matrix[r]["stages"].get("C", (None,))[0] for r in ROMS], [False, True, True, False, None])
        bad = self.sweep("bad.jsonl", [{"sha256": ROMS[0], "rc": 0, "rsp_task_starts": {"shim": {"gfx": 1}}}])
        rc, out = self.cli("record", "--kind", "census-600f", "--sha", self.sha_b, str(bad))
        self.assertNotEqual(rc, 0)
        self.assertIn("rsp_task_starts", out)

    def test_diff_reports_stage_d_tier_drops(self):
        for name, sha, tier in (("d1", self.sha_a, {"d0": True, "d1": True, "d2": True}), ("d2", self.sha_b, {"d0": True, "d1": True, "d2": False})):
            d = self.root / name
            d.mkdir()
            (d / "verdicts.json").write_text(json.dumps({ROMS[0]: tier}))
            self.assertEqual(self.cli("record", "--kind", "stage-d", "--sha", sha, str(d))[0], 0)
        rc, out = self.cli("diff", self.sha_a[:8], self.sha_b[:8], "--kind", "stage-d")
        self.assertRegex(out, r"Stage D tier.*\+0/-1")

    def test_stage_d_refuses_a_file_other_than_verdicts(self):
        d = self.root / "sd"
        d.mkdir()
        (d / "verdicts.json").write_text(json.dumps({ROMS[0]: {"d0": True}}))
        (d / "summary.json").write_text("{}")
        rc, out = self.cli("record", "--kind", "stage-d", "--sha", self.sha_a, str(d / "summary.json"))
        self.assertEqual(rc, 2)
        self.assertIn("not summary.json", out)

    def test_inferred_issue_links_never_chain_and_drop_when_ambiguous(self):
        conn = store.connect(self.ldir)
        site = "crates/fn64-abi/src/t.rs:9"
        with store.write_txn(conn):
            store.set_signature_meta(conn, f"{site} | bad state alpha", 1, None, "reel")
        rows = [{"sha256": ROMS[0], "rc": -6, "panic_loc": f"{site}:1", "panic_msg": "bad state"},
                {"sha256": ROMS[1], "rc": -6, "panic_loc": f"{site}:1", "panic_msg": "bad state beta"}]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("i.jsonl", rows)))[0], 0)
        meta = lambda s: conn.execute("SELECT issue FROM signature_meta WHERE signature=?", (s,)).fetchone()
        self.assertEqual(meta(f"{site} | bad state")[0], 1)
        self.assertIn(meta(f"{site} | bad state beta"), (None, (None,)))
        with store.write_txn(conn):
            store.set_signature_meta(conn, f"{site} | bad state gamma", 2, None, "reel")
            ledger.link_issue_prefixes(conn)
        self.assertIsNone(meta(f"{site} | bad state")[0])

    def test_insert_or_replace_cannot_rewrite_history(self):
        src = self.sweep("a.jsonl", [{"sha256": ROMS[0], "rc": 0}])
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(src))[0], 0)
        conn = sqlite3.connect(self.ldir / "ledger.sqlite")
        run_id = conn.execute("SELECT run_id FROM runs").fetchone()[0]
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("INSERT OR REPLACE INTO results(run_id, rom_sha256, rc) VALUES (?,?,9)", (run_id, ROMS[0]))
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("INSERT OR REPLACE INTO runs SELECT * FROM runs")
        self.assertEqual(conn.execute("SELECT rc FROM results").fetchone()[0], 0)

    def test_malformed_reel_signatures_refuse_before_anything_is_recorded(self):
        rec = self.root / "full-y/roms/abc/play"
        rec.mkdir(parents=True)
        (rec / "record.json").write_text(json.dumps({"rom_sha256": ROMS[0], "fn64_commit": self.sha_a, "capture": {"vi_fields": 10}}))
        (self.root / "full-y/signatures.json").write_text('{"x": {"issue": 3')
        rc, out = self.cli("record", "--kind", "reel", str(self.root / "full-y"))
        self.assertEqual(rc, 2, out)
        self.assertFalse(self.run_ids())
        (self.root / "full-y/signatures.json").write_text('{"x | y": {"issue": 3}}')
        self.assertEqual(self.cli("record", "--kind", "reel", str(self.root / "full-y"))[0], 0)

    def test_rows_and_digest_come_from_one_read_of_the_source(self):
        original = json.dumps({"sha256": ROMS[0], "rc": 0}) + "\n"
        src = self.sweep("w.jsonl", [{"sha256": ROMS[0], "rc": 0}])
        real = normalize.load_source

        def racing(snap, kind, resolver):
            src.write_text(json.dumps({"sha256": ROMS[1], "rc": 101}) + "\n")
            return real(snap, kind, resolver)

        normalize.load_source = racing
        try:
            rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(src))
        finally:
            normalize.load_source = real
        self.assertEqual(rc, 0, out)
        conn = store.connect(self.ldir)
        self.assertEqual(conn.execute("SELECT source_digest FROM runs").fetchone()[0], hashlib.sha256(original.encode()).hexdigest())
        self.assertEqual([tuple(r) for r in conn.execute("SELECT rom_sha256, rc FROM results")], [(ROMS[0], 0)])

    def test_regression_log_mode_is_repaired(self):
        self.ldir.mkdir(mode=0o700)
        log = self.ldir / "regressions.jsonl"
        log.write_text("")
        log.chmod(0o644)
        store.append_private(log, "{}")
        self.assertEqual(stat.S_IMODE(log.stat().st_mode), 0o600)

    def test_snapshot_never_sees_results_of_a_run_it_did_not_load(self):
        # Forces: a second writer commits a new run between load_state's runs and results reads.
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("a.jsonl", [{"sha256": ROMS[0], "rc": 0}])))[0], 0)
        reader = store.connect(self.ldir)
        writer = sqlite3.connect(self.ldir / "ledger.sqlite", timeout=0.1)
        run = store.Run(fn64_sha=self.sha_b, sha_confidence="recorded", kind="sweep-60f", scope="main", label="w",
                        source_file="w", source_digest="e" * 64, recorded_at="t")

        attempts = []

        def write():
            with store.write_txn(writer):
                store.insert_run(writer, run, [store.Result(rom_sha256=ROMS[1], rc=0)])

        def interleave(sql):
            if sql.lstrip().startswith("SELECT * FROM results"):
                reader.set_trace_callback(None)
                try:
                    write()
                    attempts.append("committed")
                except sqlite3.OperationalError as err:
                    attempts.append(str(err))

        reader.set_trace_callback(interleave)
        state = views.load_state(reader, self.index_rows())
        self.assertEqual(attempts, ["database is locked"])
        self.assertEqual(sorted(state.results), sorted(state.order))
        write()
        self.assertEqual(len(views.load_state(reader, self.index_rows()).runs), 2)

    # --- re-check regressions ---------------------------------------------------------------

    def test_bad_start_time_is_refused_before_anything_is_written(self):
        src = self.sweep("a.jsonl", [{"sha256": ROMS[0], "rc": 0}])
        for bad in ("mistyped", "2026-12-01T12:00:00"):
            rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--started-at", bad, str(src))
            self.assertEqual(rc, 2, out)
        self.assertFalse(self.run_ids())
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(src))[0], 0)

    def test_a_failure_after_insert_leaves_nothing_and_retry_works(self):
        src = self.sweep("a.jsonl", [{"sha256": ROMS[0], "rc": 0}])
        real = ledger.link_issue_prefixes

        def boom(conn):
            raise sqlite3.OperationalError("database is locked")

        ledger.link_issue_prefixes = boom
        try:
            with self.assertRaises(sqlite3.OperationalError):
                self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(src))
        finally:
            ledger.link_issue_prefixes = real
        self.assertFalse(self.run_ids())
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(src))[0], 0)

    def test_inferred_links_never_overwrite_a_manual_issue_or_count_one_issue_twice(self):
        conn = store.connect(self.ldir)
        site = "crates/fn64-abi/src/t.rs:9"
        with store.write_txn(conn):
            store.set_signature_meta(conn, f"{site} | bad state alpha", 1, None, "reel")
            store.set_signature_meta(conn, f"{site} | bad state", 77, None, "manual")
            store.set_signature_meta(conn, f"{site} | other one", 5, None, "reel")
            store.set_signature_meta(conn, f"{site} | other two", 5, None, "reel")
        rows = [{"sha256": ROMS[0], "rc": -6, "panic_loc": f"{site}:1", "panic_msg": "bad state"},
                {"sha256": ROMS[1], "rc": -6, "panic_loc": f"{site}:1", "panic_msg": "other"}]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("i.jsonl", rows)))[0], 0)
        meta = lambda s: conn.execute("SELECT issue FROM signature_meta WHERE signature=?", (s,)).fetchone()
        self.assertEqual(meta(f"{site} | bad state")[0], 77)
        self.assertIn(meta(f"{site} | other"), (None, (None,)))

    def test_rowid_collisions_cannot_replace_rows_from_a_plain_connection(self):
        src = self.sweep("a.jsonl", [{"sha256": ROMS[0], "rc": 0}])
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(src))[0], 0)
        conn = sqlite3.connect(self.ldir / "ledger.sqlite")
        conn.execute("INSERT INTO rom_alias VALUES (?,?,?,?)", (ROMS[0], ROMS[0], "t", "t"))
        conn.commit()
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("INSERT OR REPLACE INTO results(rowid, run_id, rom_sha256, rc) VALUES (1, 99, ?, 9)", (ROMS[1],))
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("INSERT OR REPLACE INTO rom_alias(rowid, raw_sha256, rom_key, source, recorded_at) VALUES (1, ?, ?, 't', 't')", (ROMS[1], ROMS[1]))
        self.assertEqual(conn.execute("SELECT rom_sha256, rc FROM results").fetchall(), [(ROMS[0], 0)])
        self.assertEqual(conn.execute("SELECT raw_sha256 FROM rom_alias").fetchall(), [(ROMS[0],)])

    def test_reel_and_stage_d_rows_must_name_index_roms(self):
        rec = self.root / "full-z/roms/abc/play"
        rec.mkdir(parents=True)
        (rec / "record.json").write_text(json.dumps({"rom_sha256": "f" * 64, "fn64_commit": self.sha_a, "capture": {}}))
        rc, out = self.cli("record", "--kind", "reel", str(self.root / "full-z"))
        self.assertEqual(rc, 2)
        self.assertIn("not in the ROM index", out)
        d = self.root / "sd"
        d.mkdir()
        (d / "verdicts.json").write_text(json.dumps({"f" * 64: {"d0": True}}))
        rc, out = self.cli("record", "--kind", "stage-d", "--sha", self.sha_a, str(d))
        self.assertEqual(rc, 2)
        self.assertFalse(self.run_ids())

    def test_reel_rows_keep_the_reels_issue_key(self):
        rec = self.root / "full-r/roms/abc/play"
        rec.mkdir(parents=True)
        crash = {"location": "fn64-abi/src/task_dispatch/a.rs:969:33", "message": "panic 1"}
        (rec / "record.json").write_text(json.dumps({"rom_sha256": ROMS[0], "fn64_commit": self.sha_a, "capture": {"crash": crash}}))
        key = full.crash_signature({"crash": crash})
        self.assertEqual(key, "a.rs | panic N")
        (self.root / "full-r/signatures.json").write_text(json.dumps({key: {"issue": 42, "roms": ["abc"]}}))
        self.assertEqual(self.cli("record", "--kind", "reel", str(self.root / "full-r"))[0], 0)
        rc, out = self.cli("sig", "42")
        self.assertIn("issue #42", out)
        conn = store.connect(self.ldir)
        stored = conn.execute("SELECT signature FROM results").fetchone()[0]
        self.assertEqual((stored, sig.line_free(stored)), ("a.rs:969 | panic N", key))
        meta = conn.execute("SELECT issue, source FROM signature_meta WHERE signature=?", (stored,)).fetchone()
        self.assertEqual((meta["issue"], meta["source"]), (42, ledger.LINE_FREE_SOURCE))

    def test_a_line_free_reel_key_links_only_when_one_issue_matches(self):
        rec = self.root / "full-l/roms"
        for rom, line, msg in ((ROMS[0], 10, "boom"), (ROMS[1], 20, "boom"), (ROMS[2], 30, "other")):
            (rec / rom[:4] / "play").mkdir(parents=True)
            (rec / rom[:4] / "play/record.json").write_text(json.dumps(
                {"rom_sha256": rom, "fn64_commit": self.sha_a, "capture": {"crash": {"location": f"/w/crates/fn64-abi/src/q.rs:{line}:1", "message": msg}}}))
        (self.root / "full-l/signatures.json").write_text(json.dumps({
            "crates/fn64-abi/src/q.rs | boom": {"issue": 5}, "crates/fn64-abi/src/q.rs:30 | other": {"issue": 6}}))
        self.assertEqual(self.cli("record", "--kind", "reel", str(self.root / "full-l"))[0], 0)
        conn = store.connect(self.ldir)
        got = {r["signature"]: (r["issue"], r["source"]) for r in conn.execute("SELECT * FROM signature_meta WHERE issue IS NOT NULL")}
        self.assertEqual(got["crates/fn64-abi/src/q.rs:10 | boom"], (5, ledger.LINE_FREE_SOURCE))
        self.assertEqual(got["crates/fn64-abi/src/q.rs:20 | boom"], (5, ledger.LINE_FREE_SOURCE))
        self.assertEqual(got["crates/fn64-abi/src/q.rs:30 | other"], (6, "reel:full-l"))
        self.assertEqual(self.cli("issue", "crates/fn64-abi/src/q.rs:10 | boom", "#9")[0], 0)
        got = {r["signature"]: (r["issue"], r["source"]) for r in conn.execute("SELECT * FROM signature_meta WHERE issue IS NOT NULL")}
        self.assertEqual(got["crates/fn64-abi/src/q.rs:10 | boom"], (9, "manual"))
        self.assertEqual(got["crates/fn64-abi/src/q.rs:20 | boom"], (5, ledger.LINE_FREE_SOURCE))
        self.assertNotEqual(self.cli("issue", "crates/fn64-abi/src/q.rs | boom", "#9")[0], 0)

    def test_out_of_range_reel_issue_is_refused_before_anything_is_written(self):
        rec = self.root / "full-o/roms/abc/play"
        rec.mkdir(parents=True)
        (rec / "record.json").write_text(json.dumps({"rom_sha256": ROMS[0], "fn64_commit": self.sha_a, "capture": {}}))
        (self.root / "full-o/signatures.json").write_text(json.dumps({"x | y": {"issue": 2 ** 63}}))
        rc, out = self.cli("record", "--kind", "reel", str(self.root / "full-o"))
        self.assertEqual(rc, 2, out)
        self.assertIn("is not a GitHub issue number", out)
        self.assertFalse(self.run_ids())

    # --- byte-order twins ------------------------------------------------------------------

    def rom_image(self, seed: int) -> bytes:
        body = bytes((seed * 7 + i) % 251 for i in range(4096 - 4))
        return (0x80371240).to_bytes(4, "big") + body

    def write_roms(self):
        z = self.rom_image(1)
        n64 = bytearray(len(z)); n64[0::4], n64[1::4], n64[2::4], n64[3::4] = z[3::4], z[2::4], z[1::4], z[0::4]
        lone = self.rom_image(2)
        v64 = bytearray(len(lone)); v64[0::2], v64[1::2] = lone[1::2], lone[0::2]
        files = {"Twin A.z64": z, "Twin A alt.n64": bytes(n64), "Lone B.v64": bytes(v64)}
        entries = []
        for name, data in files.items():
            (self.root / name).write_bytes(data)
            entries.append({"sha256": hashlib.sha256(data).hexdigest(), "path": str(self.root / name)})
        self.index.write_text(json.dumps({"entries": entries}))
        return entries, hashlib.sha256(z).hexdigest(), hashlib.sha256(lone).hexdigest()

    def test_romkey_matches_rom_rs_normalization(self):
        entries, twin_key, lone_key = self.write_roms()
        keys = [romkey.normalized_sha256(Path(e["path"]))[0] for e in entries]
        self.assertEqual(keys, [twin_key, twin_key, lone_key])
        (self.root / "bad.z64").write_bytes(b"\0" * 64)
        with self.assertRaises(romkey.RomKeyError):
            romkey.normalized_sha256(self.root / "bad.z64")

    def test_twins_collapse_to_one_rom_and_both_counts_show(self):
        entries, twin_key, lone_key = self.write_roms()
        rows = [{"sha256": e["sha256"], "rc": 0, "vi_irqs": 5, "blank": False} for e in entries]
        self.assertEqual(self.cli("record", "--kind", "census-600f", "--sha", self.sha_a, str(self.sweep("t.jsonl", rows)))[0], 0)
        rc, out = self.cli("alias", "--compute")
        self.assertEqual(rc, 0, out)
        self.assertIn("3 rows are 2 distinct ROMs", out)
        rc, out = self.cli("funnel")
        self.assertRegex(out, r"distinct ROMs \(of 2\), then \[index rows \(of 3\)\]")
        self.assertRegex(out, r"\s+0\s+0\s+0\s+2\s+0\s+0\s+\[\s*0\s+0\s+0\s+3\s+0\s+0\]")
        later = [{"sha256": lone_key, "rc": 0, "vi_irqs": 0, "blank": True}, {"sha256": entries[1]["sha256"], "rc": 0, "vi_irqs": 0, "blank": True}]
        rc, out = self.cli("record", "--kind", "census-600f", "--sha", self.sha_b, str(self.sweep("u.jsonl", later)))
        self.assertEqual(rc, 0, out)
        self.assertEqual(out.count("REGRESSION"), 2, out)
        rc, out = self.cli("rom", "Lone")
        self.assertIn("index files", out)
        rc, out = self.cli("rom", "alt")
        self.assertEqual(rc, 0, out)
        self.assertIn("index files", out)
        conflict = self.root / "conflict.json"
        conflict.write_text(json.dumps({entries[2]["sha256"]: twin_key}))
        rc, out = self.cli("alias", str(conflict))
        self.assertEqual(rc, 2)
        self.assertIn("already alias a different ROM key", out)


    def test_lone_swapped_rom_under_either_key_is_one_index_row(self):
        entries, twin_key, lone_key = self.write_roms()
        self.assertEqual(self.cli("alias", "--compute")[0], 0)
        lone_raw = entries[2]["sha256"]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a,
                                  str(self.sweep("r.jsonl", [{"sha256": lone_raw, "rc": 0, "vi_irqs": 5, "blank": False}])))[0], 0)
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b,
                                  str(self.sweep("n.jsonl", [{"sha256": lone_key, "rc": 0, "vi_irqs": 5, "blank": False}])))[0], 0)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        self.assertEqual(views.funnel(state.raw, 3)[-1]["B"], 1)
        rc, out = self.cli("diff", self.sha_a[:8], self.sha_b[:8])
        self.assertIn("(1 ROMs in both; 1 index rows)", out)

    def test_twin_disagreement_includes_stage_d_tier(self):
        entries, twin_key, _ = self.write_roms()
        self.assertEqual(self.cli("alias", "--compute")[0], 0)
        d = self.root / "sd"
        d.mkdir()
        (d / "verdicts.json").write_text(json.dumps({entries[0]["sha256"]: {"d0": True, "d1": True, "d2": True},
                                                     entries[1]["sha256"]: {"d0": True, "d1": True, "d2": False}}))
        self.assertEqual(self.cli("record", "--kind", "stage-d", "--sha", self.sha_a, str(d))[0], 0)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        self.assertEqual([x["metrics"] for x in state.twin_disagreements], [["D tier"]])

    def test_alias_refuses_stale_files_strays_and_chains(self):
        entries, twin_key, lone_key = self.write_roms()
        Path(entries[2]["path"]).write_bytes(self.rom_image(9))
        rc, out = self.cli("alias", "--compute")
        self.assertEqual(rc, 2, out)
        self.assertIn("no longer match", out)
        stray = self.root / "stray.json"
        stray.write_text(json.dumps({"e" * 64: twin_key}))
        rc, out = self.cli("alias", str(stray))
        self.assertIn("not in the ROM index", out)
        chain = self.root / "chain.json"
        chain.write_text(json.dumps({entries[1]["sha256"]: twin_key, twin_key: entries[2]["sha256"]}))
        rc, out = self.cli("alias", str(chain))
        self.assertIn("would chain", out)
        self.assertFalse(store.connect(self.ldir).execute("SELECT 1 FROM rom_alias").fetchall())

    def test_empty_funnel_uses_the_distinct_denominator(self):
        self.write_roms()
        self.assertEqual(self.cli("alias", "--compute")[0], 0)
        rc, out = self.cli("funnel")
        self.assertIn("distinct ROMs (of 2)", out)

    # --- re-check 2 regressions -------------------------------------------------------------

    def reel_dir(self, name, issue):
        rec = self.root / f"{name}/roms/abc/play"
        rec.mkdir(parents=True)
        crash = {"location": "fn64-abi/src/r.rs:5:1", "message": "boom"}
        (rec / "record.json").write_text(json.dumps({"rom_sha256": ROMS[0], "fn64_commit": self.sha_a, "capture": {"crash": crash}}))
        key = full.crash_signature({"crash": crash})
        (self.root / f"{name}/signatures.json").write_text(json.dumps({key: {"issue": issue}}))
        return self.root / name, key

    def reel_records(self, name, gens=(1, 1)):
        d = self.root / name
        for rom, gen in zip(("aa", "bb"), gens):
            (d / f"roms/{rom}/play").mkdir(parents=True, exist_ok=True)
            (d / f"roms/{rom}/play/record.json").write_text(json.dumps({"rom": rom, "gen": gen}))
        return d

    def mutate_after_first_read(self, mutate, after_second=None):
        real = normalize._read_stamped
        calls = []

        def read(path, stamp, source):
            try:
                data = real(path, stamp, source)
            finally:
                calls.append(path)
                if len(calls) == 2 and after_second:
                    after_second()
            if len(calls) == 1:
                mutate()
            return data
        return mock.patch.object(normalize, "_read_stamped", read)

    def test_directory_snapshot_refuses_a_file_replaced_mid_read(self):
        d = self.reel_records("full-g")
        target = d / "roms/bb/play/record.json"

        def replace():
            tmp = target.with_suffix(".new")
            tmp.write_text(json.dumps({"rom": "bb", "gen": 2}))
            os.replace(tmp, target)
        with self.mutate_after_first_read(replace):
            with self.assertRaisesRegex(normalize.SourceError, "changed while it was read"):
                normalize.Snapshot.read(d, "reel")
        self.assertEqual(normalize.Snapshot.read(d, "reel").json("roms/bb/play/record.json")["gen"], 2)

    def test_snapshot_refuses_a_same_size_rewrite_that_restores_the_mtime(self):
        d = self.reel_records("full-h")
        files = [d / "roms/aa/play/record.json", d / "roms/bb/play/record.json"]

        def rewrite():
            for f in files:
                st = f.stat()
                f.write_text(f.read_text().replace('"gen": 1', '"gen": 2'))
                os.utime(f, ns=(st.st_atime_ns, st.st_mtime_ns))
        with self.mutate_after_first_read(rewrite):
            with self.assertRaisesRegex(normalize.SourceError, "changed while it was read"):
                normalize.Snapshot.read(d, "reel")

    def test_snapshot_refuses_a_directory_swapped_during_the_read(self):
        d = self.reel_records("full-s")
        other = self.reel_records("full-other", gens=(2, 2))
        parked = self.root / "full-s.parked"

        def swap():
            os.rename(d, parked)
            os.rename(other, d)

        def restore():
            os.rename(d, other)
            os.rename(parked, d)
        try:
            with self.mutate_after_first_read(swap, restore):
                with self.assertRaisesRegex(normalize.SourceError, "changed while it was read"):
                    normalize.Snapshot.read(d, "reel")
        finally:
            if parked.exists():
                os.rename(d, other)
                os.rename(parked, d)

    def test_the_start_time_is_the_stamp_that_was_validated(self):
        src = self.sweep("st.jsonl", [{"sha256": ROMS[0], "rc": 0}])
        os.utime(src, ns=(1_800_000_000_123_456_789, 1_800_000_000_123_456_789))
        snap = normalize.Snapshot.read(src, "sweep-60f")
        self.assertEqual(snap.mtime_ns, 1_800_000_000_123_456_789)
        d = self.reel_records("full-t")
        root_mtime = d.stat().st_mtime_ns
        self.assertEqual(normalize.Snapshot.read(d, "reel").mtime_ns, root_mtime)

    def test_row_counts_come_from_the_index_not_alias_coverage(self):
        entries, twin_key, _ = self.write_roms()
        only = self.root / "partial.json"
        only.write_text(json.dumps({entries[1]["sha256"]: twin_key}))
        self.assertEqual(self.cli("alias", str(only))[0], 0)
        rows = [{"sha256": e["sha256"], "rc": 0, "vi_irqs": 5, "blank": False} for e in entries[:2]]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("p.jsonl", rows)))[0], 0)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        self.assertEqual(views.funnel(state.raw, 3)[-1]["B"], 2)
        self.assertEqual(views.funnel(state, 2)[-1]["B"], 1)

    def test_swapped_twins_without_an_index_key_are_two_rows_not_three(self):
        z = self.rom_image(3)
        v64 = bytearray(len(z)); v64[0::2], v64[1::2] = z[1::2], z[0::2]
        n64 = bytearray(len(z)); n64[0::4], n64[1::4], n64[2::4], n64[3::4] = z[3::4], z[2::4], z[1::4], z[0::4]
        entries = []
        for name, data in (("Pair.v64", bytes(v64)), ("Pair.n64", bytes(n64))):
            (self.root / name).write_bytes(data)
            entries.append({"sha256": hashlib.sha256(data).hexdigest(), "path": str(self.root / name)})
        self.index.write_text(json.dumps({"entries": entries}))
        self.assertEqual(self.cli("alias", "--compute")[0], 0)
        key = hashlib.sha256(z).hexdigest()
        rows = [{"sha256": k, "rc": 0, "vi_irqs": 5, "blank": False} for k in (entries[0]["sha256"], entries[1]["sha256"], key)]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("s.jsonl", rows)))[0], 0)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        self.assertEqual(views.funnel(state.raw, 2)[-1]["B"], 2)
        self.assertEqual(sorted(state.raw.results[1]), sorted(e["sha256"] for e in entries))
        self.assertEqual((state.run(1)["rom_count"], reconcile._rows(state.raw, state.run(1))), (3, 2))
        self.assertEqual(views.funnel(state, 1)[-1]["B"], 1)

    def test_completing_the_aliases_never_moves_a_stored_result(self):
        z = self.rom_image(4)
        v64 = bytearray(len(z)); v64[0::2], v64[1::2] = z[1::2], z[0::2]
        n64 = bytearray(len(z)); n64[0::4], n64[1::4], n64[2::4], n64[3::4] = z[3::4], z[2::4], z[1::4], z[0::4]
        entries = []
        for name, data in (("Pair2.v64", bytes(v64)), ("Pair2.n64", bytes(n64))):
            (self.root / name).write_bytes(data)
            entries.append({"sha256": hashlib.sha256(data).hexdigest(), "path": str(self.root / name)})
        self.index.write_text(json.dumps({"entries": entries}))
        key = hashlib.sha256(z).hexdigest()
        low, high = sorted(e["sha256"] for e in entries)
        part = self.root / "high-only.json"
        part.write_text(json.dumps({high: key}))
        self.assertEqual(self.cli("alias", str(part))[0], 0)
        rows = [{"sha256": k, "rc": 0, "vi_irqs": 5, "blank": False} for k in (high, key)]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("hk.jsonl", rows)))[0], 0)

        def counts():
            state = views.load_state(store.connect(self.ldir), self.index_rows())
            return (len(state.raw.results[1]), views.funnel(state.raw, 2)[-1]["B"], views.funnel(state, 1)[-1]["B"], state.unattributed)
        before = counts()
        self.assertEqual(before, (1, 1, 1, []))
        self.assertEqual(self.cli("alias", "--compute")[0], 0)
        self.assertEqual(counts(), before)

    def test_ledger_signatures_carry_no_absolute_path_and_reel_keys_do_not_move(self):
        header = "thread 'main' (7) panicked at /Users/someone/wt/crates/fn64-abi/src/si/mod.rs:225:9:"
        named = "failed to open /Volumes/Ext/roms/Some Title (U) [!], v2.z64: no such file"
        self.assertEqual(sig.panic_signature("fn64-abi/src/si/mod.rs:225:9", header, crate_relative=True),
                         "crates/fn64-abi/src/si/mod.rs:225 | thread 'main' (N) panicked at crates/fnN-abi/src/si/mod.rs:N:N:")
        self.assertEqual(sig.panic_signature("fn64-abi/src/a.rs:1:1", named, crate_relative=True),
                         "crates/fn64-abi/src/a.rs:1 | failed to open <path>")
        self.assertEqual(sig.refusal_signature("gate_rom_recompile: FAILED: cannot read /home/u/My Rom (E).bin"), "refuse:cannot read <path>")
        self.assertEqual(sig.panic_signature("fn64-abi/src/a.rs:1:1", "ratio 3/4 in bank a/b", crate_relative=True),
                         "crates/fn64-abi/src/a.rs:1 | ratio N/N in bank a/b")
        crash = {"location": "/Users/someone/wt/crates/fn64-abi/src/si/mod.rs:225:9", "message": header}
        self.assertEqual(full.crash_signature({"crash": crash}), _old_reel_crash_signature({"crash": crash}))
        rows = [{"sha256": ROMS[0], "rc": -6, "panic_loc": "fn64-abi/src/si/mod.rs:225:9", "panic_msg": header}]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("p.jsonl", rows)))[0], 0)
        stored = store.connect(self.ldir).execute("SELECT signature FROM results").fetchone()[0]
        self.assertNotIn("/Users", stored)

    def test_path_scrub_leaves_no_file_name_text(self):
        cases = {
            "open '/Volumes/Ext/roms/It's A Title.z64' failed": "open '<path>",
            "read /Volumes/roms/Title: Part 2.z64:E12 bad header": "read <path>",
            "read /Volumes/roms/tools/Title.z64 failed": "read <path>",
            "panicked at /w/crates/fn64-abi/src/a.rs:3:4: cannot open /Volumes/roms/T T.z64: permission denied":
                "panicked at crates/fn64-abi/src/a.rs:3:4: cannot open <path>: permission denied",
            "failed to open /Volumes/Ext/roms/Some Title (U) [!], v2.z64: No such file or directory (os error 2)":
                "failed to open <path>: No such file or directory (os error 2)",
            "panicked at /fn64-generated/shard.rs:12:3: | control transfer has no admit":
                "panicked at shard.rs:12:3: | control transfer has no admit",
            "ratio 3/4 in bank a/b": "ratio 3/4 in bank a/b",
        }
        for message, want in cases.items():
            self.assertEqual(sig.scrub_paths(message), want, message)
            self.assertNotIn("Title", sig.refusal_signature(message))
        self.assertNotEqual(sig.refusal_signature("open /r/A.z64: permission denied"),
                            sig.refusal_signature("open /r/A.z64: no such file or directory"))

    def test_rows_recorded_before_index_row_keep_their_counts_and_show_as_a_gap(self):
        old = self.old_store("afbf43c4")
        z = self.rom_image(5)
        v64 = bytearray(len(z)); v64[0::2], v64[1::2] = z[1::2], z[0::2]
        (self.root / "Only.v64").write_bytes(bytes(v64))
        b = hashlib.sha256(bytes(v64)).hexdigest()
        key = hashlib.sha256(z).hexdigest()
        self.index.write_text(json.dumps({"entries": [{"sha256": b, "path": str(self.root / "Only.v64")}]}))
        conn = old.connect(self.ldir)
        old.add_aliases(conn, {b: key}, {b}, "t", "t")
        for i, rom in enumerate((b, key)):
            run = old.Run(fn64_sha=self.sha_a, sha_confidence="recorded", kind="sweep-60f", scope="main", label=f"r{i}",
                          source_file=f"f{i}", source_digest=f"d{i}", recorded_at="t", started_at=f"2026-01-0{i + 1}T00:00:00+00:00")
            with old.write_txn(conn):
                old.insert_run(conn, run, [old.Result(rom_sha256=rom, rc=0, vi_irqs=5, gfx_tasks=1, non_uniform=True)])
        conn.close()
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        self.assertEqual([len(state.raw.results[r]) for r in (1, 2)], [1, 1])
        self.assertEqual(set(state.raw.results[1]), set(state.raw.results[2]))
        self.assertEqual(views.funnel(state.raw, 1)[-1]["B"], 1)
        self.assertEqual(state.unattributed, [(2, key)])
        rows = reconcile.run(state, json.loads(self.index.read_text())["entries"], self.root)
        gap = next(r for r in rows if r["check"].startswith("results under a non-index key"))
        self.assertEqual((gap["ledger"], gap["match"]), (1, False))

    def test_reconcile_never_certifies_missing_evidence_or_a_stray_run(self):
        pm = self.root / "pm"
        (pm / "fn64-corpus-audit/wave2").mkdir(parents=True)
        (pm / "fn64-corpus-audit/wave2/latest-summary.json").write_text(json.dumps({"stage_a_passed": 0, "stage_b_live_vi": 0}))
        (pm / "fn64-stage-d/sample").mkdir(parents=True)
        (pm / "fn64-stage-d/sample/summary.json").write_text(json.dumps({"roms": 1, "d0_survived": 0, "d1_input_responsive": 0, "d2_sustained_play": 0}))
        other = self.root / "elsewhere"
        other.mkdir()
        (other / "verdicts.json").write_text(json.dumps({ROMS[0]: {"d0": False}}))
        self.assertEqual(self.cli("record", "--kind", "stage-d", "--sha", self.sha_a, "--scope", "candidate", str(other))[0], 0)
        index = json.loads(self.index.read_text())["entries"]
        rows = {r["check"]: r for r in reconcile.run(views.load_state(store.connect(self.ldir), self.index_rows()), index, pm)}
        for name in ("Stage A passed (latest main, cumulative)", "Stage B live VI (latest main)",
                     "Stage D source (verdicts.json) and its main run present"):
            self.assertFalse(rows[name]["match"], name)
        self.assertNotIn("Stage D ROMs measured", rows)

    def test_reconcile_picks_the_main_run_with_the_most_index_rows(self):
        entries, twin_key, lone_key = self.write_roms()
        self.assertEqual(self.cli("alias", "--compute")[0], 0)
        twin_low = entries[0]["sha256"]
        both = [{"sha256": k, "rc": 0} for k in (twin_low, twin_key)] if twin_low != twin_key else [{"sha256": twin_low, "rc": 0}]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("one.jsonl", both + [{"sha256": entries[1]["sha256"], "rc": 0}])))[0], 0)
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("two.jsonl", [{"sha256": e["sha256"], "rc": 0} for e in entries])))[0], 0)
        big = [{"sha256": e["sha256"], "rc": 0} for e in entries]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--scope", "candidate",
                                  str(self.sweep("cand.jsonl", big + [{"sha256": lone_key, "rc": 1}])))[0], 0)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        self.assertEqual(reconcile._run(state.raw, self.sha_a[:8], "sweep-60f")["label"], "two.jsonl")

    def test_legacy_ingest_stores_the_validated_start_time(self):
        src = self.sweep("legacy.jsonl", [{"sha256": ROMS[0], "rc": 0}])
        os.utime(src, ns=(1_800_000_000_500_000_000,) * 2)
        idx = self.root / "idx.jsonl"
        idx.write_text(json.dumps({"idx": 0, "sha256": ROMS[0]}) + "\n")
        manifest = self.root / "legacy.json"
        manifest.write_text(json.dumps({"idx_map": "idx.jsonl", "skipped": [], "sources": [
            {"path": "legacy.jsonl", "kind": "sweep-60f", "sha": self.sha_a, "confidence": "recorded", "scope": "main", "label": "l"}]}))
        real = ledger.started_at_of
        with mock.patch.object(ledger, "LEGACY", manifest), \
                mock.patch.object(ledger, "started_at_of", lambda p: "2000-01-01T00:00:00+00:00" if p == src else real(p)):
            rc, out = self.cli("ingest-legacy", "--root", str(self.root))
        self.assertEqual(rc, 0, out)
        started = store.runs(store.connect(self.ldir))[0]["started_at"]
        self.assertEqual(started, ledger.iso_of_ns(1_800_000_000_500_000_000))

    def test_a_regression_is_a_lower_stage_or_fewer_fields_at_the_same_stage(self):
        def row(rom, **kw):
            return {"sha256": rom, **kw}
        clean_no_gfx = dict(rc=0, vi_irqs=1800, vi_fields=1800, gfx_tasks=0, blank=True)
        before = [row(ROMS[0], **clean_no_gfx), row(ROMS[1], **clean_no_gfx), row(ROMS[2], **clean_no_gfx),
                  row(ROMS[3], rc=0, vi_irqs=60, vi_fields=1800, gfx_tasks=4, blank=False),
                  row(ROMS[4], **clean_no_gfx)]
        refusal = dict(rc=-6, panic_loc="fn64-render/src/r.rs:1:1", panic_msg="known renderer refusal")
        after = [row(ROMS[0], vi_irqs=400, vi_fields=400, gfx_tasks=3, blank=True, **refusal),
                 row(ROMS[1], vi_irqs=400, vi_fields=400, gfx_tasks=0, blank=True, **refusal),
                 row(ROMS[2], rc=0, vi_irqs=400, vi_fields=400, gfx_tasks=0, blank=True, timed_out=True),
                 row(ROMS[3], rc=0, vi_irqs=60, vi_fields=1800, gfx_tasks=4, blank=True),
                 row(ROMS[4], rc=0, vi_irqs=400, vi_fields=400, gfx_tasks=0, blank=True)]
        self.assertEqual(self.cli("record", "--kind", "census-1800f", "--sha", self.sha_a, str(self.sweep("c1.jsonl", before)))[0], 0)
        rc, out = self.cli("record", "--kind", "census-1800f", "--sha", self.sha_b, str(self.sweep("c2.jsonl", after)))
        self.assertEqual(rc, 0, out)
        regs = {json.loads(line)["rom"]: json.loads(line) for line in (self.ldir / "regressions.jsonl").read_text().splitlines()}
        self.assertNotIn(ROMS[0], regs)
        self.assertEqual(regs[ROMS[1]]["regression"], "fields 1800 -> 400 at stage B")
        self.assertNotIn(ROMS[2], regs)
        self.assertEqual(regs[ROMS[3]]["regression"], "stage NU -> C")
        self.assertNotIn(ROMS[4], regs)
        rc, out = self.cli("diff", self.sha_a[:8], self.sha_b[:8], "--kind", "census-1800f")
        self.assertIn("stage regressions (highest stage reached fell, or fewer fields at the same stage): 2", out)
        self.assertNotIn("REGRESSION", out)

        gate = self.cli("record", "--kind", "aot-gate", "--sha", self.sha_a, str(self.sweep("g1.jsonl", [row(ROMS[0], rc=0)])))
        self.assertEqual(gate[0], 0)
        rc, out = self.cli("record", "--kind", "aot-gate", "--sha", self.sha_b, str(self.sweep("g2.jsonl", [row(ROMS[0], rc=1, err_class="X")])))
        self.assertIn("stage A -> none", out)
        for i, tier in enumerate(({"d0": True, "d1": True}, {"d0": True})):
            d = self.root / f"sd{i}"
            d.mkdir()
            (d / "verdicts.json").write_text(json.dumps({ROMS[0]: tier}))
            rc, out = self.cli("record", "--kind", "stage-d", "--sha", (self.sha_a, self.sha_b)[i], str(d))
        self.assertIn("stage D1 -> D0", out)

    def test_a_gate_row_whose_report_is_a_path_reads_the_row(self):
        rows = [{"sha256": ROMS[0], "rc": 0, "unsupported_destinations": 0, "report": "lane7/transfers/x/report.json"},
                {"sha256": ROMS[1], "rc": 0, "unsupported_destinations": 2, "report": "lane7/transfers/y/report.json"}]
        rc, out = self.cli("record", "--kind", "aot-gate", "--sha", self.sha_a, "--no-html", str(self.sweep("m.jsonl", rows)))
        self.assertEqual(rc, 0, out)
        got = {r["rom_sha256"]: r["stage_a"] for r in store.connect(self.ldir).execute("SELECT rom_sha256, stage_a FROM results")}
        self.assertEqual((got[ROMS[0]], got[ROMS[1]]), ("pass", "refuse"))

    def test_aot_field_kinds_are_their_own_series(self):
        live = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 5, "gfx_tasks": 2, "blank": False}]
        dead = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 0, "gfx_tasks": 0, "blank": True}]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--no-html", str(self.sweep("s.jsonl", live)))[0], 0)
        rc, out = self.cli("record", "--kind", "aot-60f", "--sha", self.sha_b, "--no-html", str(self.sweep("a1.jsonl", dead)))
        self.assertEqual(rc, 0, out)
        self.assertNotIn("REGRESSION", out)
        rc, out = self.cli("record", "--kind", "aot-600f", "--sha", self.sha_b, "--no-html", str(self.sweep("a6.jsonl", live)))
        self.assertEqual(rc, 0, out)
        rc, out = self.cli("record", "--kind", "aot-600f", "--sha", self.sha_b, "--no-html", str(self.sweep("a7.jsonl", dead)))
        self.assertIn("REGRESSION", out)
        runs = store.runs(store.connect(self.ldir))
        self.assertEqual([r["exec_mode"] for r in runs], [None, "aot", "aot", "aot"])
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        self.assertIs(views.latest_matrix(state, list(ROMS))[ROMS[0]]["stages"]["B"][0], True)
        rc, out = self.cli("diff", f"#{runs[0]['run_id']}", f"#{runs[1]['run_id']}")
        self.assertNotEqual(rc, 0)
        rc, out = self.cli("record", "--kind", "aot-60f", "--sha", self.sha_a, "--mode", "dynamic", "--no-html",
                           str(self.sweep("a8.jsonl", [{"sha256": ROMS[1], "rc": 0}])))
        self.assertNotEqual(rc, 0)
        self.assertIn("contradicts", out)

    def test_scrub_ignores_rs_and_error_text_inside_a_file_name(self):
        for message, want in {
            "open /vault/cache.rs/PRIVATE.z64: Permission denied": "refuse:open <path>: Permission denied",
            "open /vault/a.rs PRIVATE.z64: Permission denied": "refuse:open <path>: Permission denied",
            "open /vault/data: Permission denied PRIVATE.z64: No such file or directory": "refuse:open <path>: No such file or directory",
            "open /vault/a.rs:1x PRIVATE.z64: Permission denied": "refuse:open <path>: Permission denied",
            "open /vault/a.rs:1:2x.z64: Permission denied": "refuse:open <path>: Permission denied",
        }.items():
            self.assertEqual(sig.refusal_signature(message), want, message)

    def test_reconcile_binds_sources_to_their_exact_directory_and_needs_measurements(self):
        pm = self.root / "pm"
        sample = pm / "fn64-stage-d/sample"
        sample.mkdir(parents=True)
        (sample / "verdicts.json").write_text(json.dumps({ROMS[0]: {"d0": True}}))
        (sample / "summary.json").write_text(json.dumps({"roms": 1, "d0_survived": 1, "d1_input_responsive": 0, "d2_sustained_play": 0}))
        backup = pm / "backup-fn64-stage-d/sample"
        backup.mkdir(parents=True)
        (backup / "verdicts.json").write_text(json.dumps({ROMS[1]: {"d0": True}}))
        self.assertEqual(self.cli("record", "--kind", "stage-d", "--sha", self.sha_a, str(backup))[0], 0)
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("rc.jsonl", [{"sha256": ROMS[0], "rc": 0}])))[0], 0)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        index = json.loads(self.index.read_text())["entries"]
        rows = {r["check"]: r for r in reconcile.run(state, index, pm)}
        self.assertFalse(rows["Stage D source (verdicts.json) and its main run present"]["match"])
        self.assertNotIn("Stage D ROMs measured", rows)
        self.assertEqual(self.cli("record", "--kind", "stage-d", "--sha", self.sha_a, str(sample))[0], 0)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        rows = {r["check"]: r for r in reconcile.run(state, index, pm)}
        self.assertTrue(rows["Stage D source (verdicts.json) and its main run present"]["match"])
        self.assertTrue(rows["Stage D ROMs measured"]["match"])
        sweep = next(r for r in state.runs if r["kind"] == "sweep-60f")
        self.assertEqual([reconcile._metric_count(state, sweep, m) for m in ("rc0", "B", "C", "NU")], [1, None, None, None])

    def test_stage_d_crash_at_fewer_fields_in_one_tier_regresses(self):
        for i, (sha, verdict) in enumerate(((self.sha_a, {"d0": True, "d1": True, "fields": 1800}),
                                            (self.sha_b, {"d0": True, "d1": True, "fields": 400,
                                                          "crash": {"site": "fn64-abi/src/t.rs:9:1", "message": "late"}}))):
            d = self.root / f"sdc{i}"
            d.mkdir()
            (d / "verdicts.json").write_text(json.dumps({ROMS[0]: verdict}))
            rc, out = self.cli("record", "--kind", "stage-d", "--sha", sha, str(d))
            self.assertEqual(rc, 0, out)
        self.assertIn("fields 1800 -> 400 at stage D1", out)

    def test_an_unmeasured_rung_is_not_a_stage_drop(self):
        before = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "vi_fields": 60, "gfx_tasks": 4, "blank": False},
                  {"sha256": ROMS[1], "rc": 0, "vi_irqs": 60, "vi_fields": 60, "gfx_tasks": 4, "blank": True}]
        after = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "vi_fields": 60, "gfx_tasks": 4},
                 {"sha256": ROMS[1], "rc": 0, "vi_irqs": 60, "vi_fields": 60}]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("u1.jsonl", before)))[0], 0)
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b, str(self.sweep("u2.jsonl", after)))
        self.assertIn("0 regression", out)
        for i, (sha, verdict) in enumerate(((self.sha_a, {"d0": True, "d1": True}), (self.sha_b, {"blocker": "no_record"}))):
            d = self.root / f"sdn{i}"
            d.mkdir()
            (d / "verdicts.json").write_text(json.dumps({ROMS[2]: verdict}))
            rc, out = self.cli("record", "--kind", "stage-d", "--sha", sha, str(d))
        self.assertIn("0 regression", out)

    def test_private_writes_are_0600_whatever_was_there_before(self):
        self.ldir.mkdir(mode=0o700)
        target = self.ldir / "scoreboard.json"
        target.write_text("old")
        os.chmod(target, 0o644)
        stale = self.ldir / f".scoreboard.json.{os.getpid()}.tmp"
        stale.write_text("stale")
        os.chmod(stale, 0o644)
        store.write_private(target, "new")
        self.assertEqual((target.read_text(), stat.S_IMODE(target.stat().st_mode)), ("new", 0o600))
        self.assertEqual(sorted(p.name for p in self.ldir.iterdir() if p.name.startswith(".scoreboard")), [stale.name])

    def test_alias_keys_with_a_trailing_newline_are_refused(self):
        entries, twin_key, _ = self.write_roms()
        bad = self.root / "nl.json"
        bad.write_text(json.dumps({entries[1]["sha256"]: twin_key + "\n"}))
        rc, out = self.cli("alias", str(bad))
        self.assertEqual(rc, 2, out)
        self.assertIn("not lowercase 64-hex", out)
        self.assertFalse(store.connect(self.ldir).execute("SELECT 1 FROM rom_alias").fetchall())
        self.assertIsNone(normalize.HEX64.fullmatch(twin_key + "\n"))

    def test_runs_in_one_second_keep_their_order_when_recorded_out_of_order(self):
        early = self.sweep("early.jsonl", [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 0, "blank": True}])
        late = self.sweep("late.jsonl", [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 9, "blank": False}])
        base = 1_800_000_000 * 10**9
        os.utime(early, ns=(base + 200_000_000, base + 200_000_000))
        os.utime(late, ns=(base + 700_000_000, base + 700_000_000))
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(late))[0], 0)
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(early))[0], 0)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        self.assertEqual(views.latest_matrix(state, [])[ROMS[0]]["stages"]["B"][0], True)
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--started-at", "", str(self.sweep("x.jsonl", [{"sha256": ROMS[1], "rc": 0}])))
        self.assertEqual(rc, 2, out)
        self.assertIn("--started-at is empty", out)

    def test_a_manual_issue_outranks_the_reel_and_survives_relinks(self):
        src, key = self.reel_dir("full-m", None)
        self.assertEqual(self.cli("record", "--kind", "reel", str(src))[0], 0)
        key = "r.rs:5 | boom"
        self.assertEqual(self.cli("issue", key, "#7")[0], 0)
        src2, _ = self.reel_dir("full-m2", 42)
        (src2 / "roms/abc/play/record.json").write_text(json.dumps({"rom_sha256": ROMS[1], "fn64_commit": self.sha_b,
                                                                    "capture": {"crash": {"location": "fn64-abi/src/r.rs:5:1", "message": "boom"}}}))
        self.assertEqual(self.cli("record", "--kind", "reel", str(src2))[0], 0)
        meta = store.connect(self.ldir).execute("SELECT issue, source FROM signature_meta WHERE signature=?", (key,)).fetchone()
        self.assertEqual((meta["issue"], meta["source"]), (7, "manual"))

        long_msg = "a manual issue on a long panic message that a sweep probe truncates"
        site = "fn64-abi/src/m.rs:3:1"
        full_sig = sig.panic_signature(site, long_msg, crate_relative=True)
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a,
                                  str(self.sweep("f.jsonl", [{"sha256": ROMS[2], "rc": -6, "panic_loc": site, "panic_msg": long_msg}])))[0], 0)
        self.assertEqual(self.cli("issue", full_sig, "88")[0], 0)
        for i in range(2):
            rows = [{"sha256": ROMS[3 + i], "rc": -6, "panic_loc": site, "panic_msg": long_msg[:30]}]
            self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b, str(self.sweep(f"t{i}.jsonl", rows)))[0], 0)
        conn = store.connect(self.ldir)
        got = {r["signature"]: (r["issue"], r["source"]) for r in conn.execute("SELECT * FROM signature_meta WHERE issue IS NOT NULL")}
        self.assertEqual(got[full_sig], (88, "manual"))
        self.assertIn((88, ledger.PREFIX_SOURCE), got.values())

    def test_verdicts_json_is_a_stage_d_spelling_only_for_stage_d(self):
        d = self.root / "vj"
        d.mkdir()
        body = json.dumps({"sha256": ROMS[0], "rc": 0}) + "\n"
        (d / "verdicts.json").write_text(body)
        self.assertEqual(normalize.Snapshot.read(d / "verdicts.json", "sweep-60f").digest(), hashlib.sha256(body.encode()).hexdigest())
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(d / "verdicts.json"))
        self.assertEqual(rc, 0, out)
        sd = self.root / "sdv"
        sd.mkdir()
        (sd / "verdicts.json").write_text(json.dumps({ROMS[1]: {"d0": True}}))
        self.assertEqual(normalize.Snapshot.read(sd / "verdicts.json", "stage-d").digest(), normalize.Snapshot.read(sd, "stage-d").digest())
        rec = self.root / "full-f/roms/abc/play"
        rec.mkdir(parents=True)
        (rec / "record.json").write_text(json.dumps({"rom_sha256": ROMS[0], "fn64_commit": self.sha_a, "capture": {}}))
        (self.root / "full-f/verdicts.json").write_text("{}")
        rc, out = self.cli("record", "--kind", "reel", str(self.root / "full-f/verdicts.json"))
        self.assertEqual(rc, 2, out)
        self.assertIn("not a file", out)

    def test_reel_issue_values_must_be_issue_numbers(self):
        for i, value in enumerate((True, 1.9, 0, "12", -3)):
            src, _ = self.reel_dir(f"full-v{i}", value)
            rc, out = self.cli("record", "--kind", "reel", str(src))
            self.assertEqual(rc, 2, (value, out))
            self.assertIn("is not a GitHub issue number", out)
        self.assertFalse(self.run_ids())

    def test_reconcile_reports_missing_summary_fields_as_gaps(self):
        pm = self.root / "pm"
        (pm / "fn64-corpus-audit/wave2").mkdir(parents=True)
        (pm / "fn64-corpus-audit/wave2/latest-summary.json").write_text(json.dumps({"history": [{"label": "#721d"}]}))
        index = json.loads(self.index.read_text())["entries"]
        rows = reconcile.run(views.load_state(store.connect(self.ldir), self.index_rows()), index, pm, pm / "fn64-corpus-audit/wave2/latest-summary.json")
        stage_a = next(r for r in rows if r["check"].startswith("Stage A passed"))
        self.assertEqual((stage_a["claimed"], stage_a["match"]), (None, False))
        (pm / "fn64-corpus-audit/wave2/latest-summary.json").unlink()
        rows = reconcile.run(views.load_state(store.connect(self.ldir), self.index_rows()), index, pm, pm / "fn64-corpus-audit/wave2/latest-summary.json")
        present = next(r for r in rows if r["check"] == "latest-summary.json present")
        self.assertEqual((present["ledger"], present["match"]), (None, False))

    def test_no_rowid_can_replace_a_row_even_without_recursive_triggers(self):
        entries, twin_key, lone_key = self.write_roms()
        self.assertEqual(self.cli("alias", "--compute")[0], 0)
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a,
                                  str(self.sweep("r.jsonl", [{"sha256": e["sha256"], "rc": 0} for e in entries])))[0], 0)
        plain = sqlite3.connect(self.ldir / "ledger.sqlite")
        self.assertEqual(plain.execute("PRAGMA recursive_triggers").fetchone()[0], 0)
        before = [plain.execute(f"SELECT rowid, * FROM {t} ORDER BY rowid").fetchall() for t in ("runs", "results", "rom_alias")]
        for rowid in (-2, -1, 0, 1):
            for verb in ("INSERT", "INSERT OR REPLACE"):
                with self.assertRaises(sqlite3.DatabaseError, msg=(verb, rowid, "rom_alias")):
                    plain.execute(f"{verb} INTO rom_alias(rowid, raw_sha256, rom_key, source, recorded_at) VALUES (?, ?, ?, 't', 't')",
                                  (rowid, "e" * 64, lone_key))
                with self.assertRaises(sqlite3.DatabaseError, msg=(verb, rowid, "results")):
                    plain.execute(f"{verb} INTO results(rowid, run_id, rom_sha256) VALUES (?, 1, ?)", (rowid, "e" * 64))
                with self.assertRaises(sqlite3.DatabaseError, msg=(verb, rowid, "runs")):
                    plain.execute(f"{verb} INTO runs(run_id, sha_confidence, kind, scope, label, recorded_at, source_file, source_digest, rom_count) "
                                  "VALUES (?, 'unknown', 'diag', 'main', 'x', 't', 'f', ?, 0)", (rowid, f"d{rowid}{verb}"))
        plain.rollback()
        after = [plain.execute(f"SELECT rowid, * FROM {t} ORDER BY rowid").fetchall() for t in ("runs", "results", "rom_alias")]
        self.assertEqual(before, after)
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b,
                                  str(self.sweep("s.jsonl", [{"sha256": entries[0]["sha256"], "rc": 0}])))[0], 0)

    def old_store(self, rev):
        # A pinned rev must be on main's history: a rebase that rewrites it
        # leaves a commit a fresh CI clone does not have.
        on_head = subprocess.run(["git", "-C", str(TOOL), "merge-base", "--is-ancestor", rev, "HEAD"], capture_output=True)
        self.assertEqual(on_head.returncode, 0, f"{rev} is not an ancestor of HEAD; pin the commit main carries")
        src = subprocess.run(["git", "-C", str(TOOL), "show", f"{rev}:tools/corpus-ledger/store.py"],
                             capture_output=True, text=True, check=True).stdout
        mod = self.root / f"store_{rev}"
        mod.mkdir()
        (mod / f"store_{rev}.py").write_text(src)
        sys.path.insert(0, str(mod))
        try:
            return __import__(f"store_{rev}")
        finally:
            sys.path.remove(str(mod))

    def test_an_older_ledger_gets_the_current_guards_and_index_row_column(self):
        old = self.old_store("403b26e3").connect(self.ldir)
        old.close()
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a,
                                  str(self.sweep("u.jsonl", [{"sha256": ROMS[0], "rc": 0}])))[0], 0)
        conn = store.connect(self.ldir)
        self.assertEqual(conn.execute("PRAGMA user_version").fetchone()[0], store.SCHEMA_VERSION)
        self.assertIn("index_row", {r[1] for r in conn.execute("PRAGMA table_info(results)")})
        sql = {r[0]: r[1] for r in conn.execute("SELECT name, sql FROM sqlite_master WHERE type='trigger'")}
        for name, definition in store.GUARDS.items():
            self.assertEqual(sql[name], definition)
        plain = sqlite3.connect(self.ldir / "ledger.sqlite")
        with self.assertRaises(sqlite3.DatabaseError):
            plain.execute("INSERT INTO rom_alias(rowid, raw_sha256, rom_key, source, recorded_at) VALUES (-1, ?, ?, 't', 't')", (ROMS[1], ROMS[2]))

    def test_an_older_ledger_holding_a_nonpositive_rowid_is_refused_loudly(self):
        old = self.old_store("403b26e3").connect(self.ldir)
        old.execute("INSERT INTO rom_alias(rowid, raw_sha256, rom_key, source, recorded_at) VALUES (-1, ?, ?, 't', 't')", (ROMS[0], ROMS[1]))
        old.commit()
        old.close()
        rc, out = self.cli("funnel")
        self.assertEqual(rc, 2, out)
        self.assertIn("rom_alias hold rows with rowid <= 0", out)

    def test_record_reports_rows_and_distinct_roms_and_search_sees_twin_titles(self):
        entries, _, _ = self.write_roms()
        self.assertEqual(self.cli("alias", "--compute")[0], 0)
        rows = [{"sha256": e["sha256"], "rc": 0, "vi_irqs": 5, "blank": False} for e in entries]
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("w.jsonl", rows)))
        self.assertIn("3 index rows, 2 distinct ROMs", out)
        html = (self.ldir / "ledger.html").read_text()
        self.assertIn('"alt":["Twin A alt"]', html)
    # --- same-build chain and scoreboard ----------------------------------------------------

    def binary(self, name, data=b"fn64 build"):
        b = self.root / name
        b.write_bytes(data)
        return b

    def test_build_and_run_keys_need_every_part(self):
        exe = self.binary("fn64-aot")
        rows = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 5}]
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--mode", "aot", "--binary", str(exe),
                           "--flags", "", "--policy", "idle", "--seed", "none", str(self.sweep("k1.jsonl", rows)))
        self.assertEqual(rc, 0, out)
        self.assertNotIn("build unknown", out)
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--mode", "aot",
                           "--binary", hashlib.sha256(b"fn64 build").hexdigest(), "--flags", "", "--policy", "mash",
                           str(self.sweep("k2.jsonl", rows + [{"sha256": ROMS[1], "rc": 0}])))
        self.assertEqual(rc, 0, out)
        self.assertIn("run key unknown (not recorded: seed)", out)
        runs = store.runs(store.connect(self.ldir))
        self.assertEqual(runs[0]["build_key"], runs[1]["build_key"])
        self.assertIsNotNone(runs[0]["run_key"])
        self.assertIsNone(runs[1]["run_key"])
        self.assertEqual(runs[0]["binary_sha256"], hashlib.sha256(b"fn64 build").hexdigest())
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--binary", hashlib.sha256(b"x").hexdigest() + "\n",
                           str(self.sweep("k3.jsonl", [{"sha256": ROMS[2], "rc": 0}])))
        self.assertEqual(rc, 2, out)
        with self.assertRaises(ValueError):
            store.Run(fn64_sha=self.sha_a, sha_confidence="recorded", kind="sweep-60f", scope="main", label="x",
                      started_at="t", recorded_at="t", source_file="f", source_digest="d", exec_mode="jit")

    def test_a_version_3_ledger_gains_the_raw_kick_columns(self):
        self.old_store("8623266e1").connect(self.ldir).close()
        self.assert_migrates_to_current()

    def test_a_version_7_ledger_gains_gate_input(self):
        self.old_store("34aaa4e2d").connect(self.ldir).close()
        self.assert_migrates_to_current()

    def test_a_version_6_ledger_gains_the_rekind_guard(self):
        self.old_store("d731b19a0").connect(self.ldir).close()
        self.assert_migrates_to_current()

    def test_a_version_4_ledger_gains_counters_from(self):
        self.old_store("c6afd41b4").connect(self.ldir).close()
        self.assert_migrates_to_current()

    def assert_migrates_to_current(self):
        rows = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 1, "gfx_tasks": 0,
                 "rsp_task_starts": {"raw_kick": {"gfx": 2, "audio": 0, "other": 0}}}]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("v3.jsonl", rows)))[0], 0)
        conn = store.connect(self.ldir)
        self.assertEqual(conn.execute("PRAGMA user_version").fetchone()[0], store.SCHEMA_VERSION)
        self.assertEqual(conn.execute("SELECT raw_kick_gfx FROM results").fetchall()[0][0], 2)
        self.assertTrue(set(store.RESULT_ADDED_COLUMNS) <= {r[1] for r in conn.execute("PRAGMA table_info(results)")})
        triggers = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='trigger'")}
        self.assertTrue(set(store.GUARDS) <= triggers, set(store.GUARDS) - triggers)

    def test_a_ledger_from_before_build_columns_migrates_in_place(self):
        old = self.old_store("afbf43c4").connect(self.ldir)
        old.close()
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a,
                                  str(self.sweep("m.jsonl", [{"sha256": ROMS[0], "rc": 0}])))[0], 0)
        conn = store.connect(self.ldir)
        cols = {r[1] for r in conn.execute("PRAGMA table_info(runs)")}
        self.assertTrue(set(store.BUILD_COLUMNS) <= cols)
        self.assertIsNone(store.runs(conn)[0]["build_key"])
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("UPDATE runs SET build_key='x'")

    def test_chain_binds_a_image_and_d_at_one_commit_and_labels_earlier_gates(self):
        exe = self.binary("aot")
        build = ["--mode", "aot", "--binary", str(exe), "--flags", ""]
        gate = [{"sha256": r, "rc": 0} for r in ROMS[:3]]
        self.assertEqual(self.cli("record", "--kind", "aot-gate", "--sha", self.sha_a, str(self.sweep("g.jsonl", gate)))[0], 0)
        img = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 5, "gfx_tasks": 2, "blank": False},
               {"sha256": ROMS[1], "rc": 0, "vi_irqs": 5, "gfx_tasks": 0, "blank": True},
               {"sha256": ROMS[3], "rc": 0, "vi_irqs": 5, "gfx_tasks": 2, "blank": False}]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, *build, str(self.sweep("i.jsonl", img)))[0], 0)
        d = self.root / "sd"
        d.mkdir()
        (d / "verdicts.json").write_text(json.dumps({ROMS[0]: {"d0": True, "d1": True, "d2": False}, ROMS[3]: {"d0": True}}))
        self.assertEqual(self.cli("record", "--kind", "stage-d", "--sha", self.sha_a, *build, str(d))[0], 0)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        c = views.chain(state, self.sha_a, views.index_keys(state, json.loads(self.index.read_text())["entries"]))
        self.assertEqual(c["reached"], {"A": 3, "image": 1, "D0": 1, "D1": 1, "D2": 0})
        self.assertEqual(c["unmeasured"]["A"], 2)
        self.assertEqual(c["standalone"]["image"], 2)
        self.assertEqual(c["standalone_measured"]["D0"], 2)
        self.assertEqual(c["d_builds"], {"same": 1, "different": 0, "unknown": 0})
        self.assertIs(c["per_rom"][ROMS[0]]["same_build"], True)
        self.assertEqual(views.chain(state, self.sha_a, list(ROMS), "dynamic")["standalone_measured"]["image"], 0)

        later = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 5, "gfx_tasks": 2, "blank": False}]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b, str(self.sweep("l.jsonl", later)))[0], 0)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        c = views.chain(state, self.sha_b, list(ROMS))
        self.assertEqual(c["reached"]["A"], 0)
        self.assertEqual(c["earlier_a"]["reached"]["image"], 1)
        self.assertEqual([g["fn64_sha"] for g in c["earlier_a"]["gate_runs"]], [self.sha_a])
        rc, out = self.cli("chain", self.sha_b[:8])
        self.assertEqual(rc, 0, out)
        self.assertIn("NOT the same build", out)

    def test_a_no_record_stage_d_verdict_is_unmeasured_in_chain_matrix_and_scoreboard(self):
        for i, verdict in enumerate(({"d0": True, "d1": True}, {"blocker": "no_record"})):
            d = self.root / f"nr{i}"
            d.mkdir()
            (d / "verdicts.json").write_text(json.dumps({ROMS[0]: verdict, ROMS[1]: {"blocker": "no_record"}}))
            self.assertEqual(self.cli("record", "--kind", "stage-d", "--sha", self.sha_a, "--no-html", str(d))[0], 0)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        self.assertEqual(views.latest_matrix(state, list(ROMS))[ROMS[0]]["stages"]["D"][0], "D1")
        self.assertNotIn("no_record", views.latest_matrix(state, list(ROMS))[ROMS[0]]["signature"] or "")
        self.assertNotIn("D", views.latest_matrix(state, list(ROMS))[ROMS[1]]["stages"])
        c = views.chain(state, self.sha_a, list(ROMS))
        self.assertEqual((c["per_rom"][ROMS[0]]["tier"], c["per_rom"][ROMS[1]]["tier"]), ("D1", None))
        self.assertEqual(c["standalone_measured"]["D0"], 1)
        board = views.scoreboard(state, json.loads(self.index.read_text())["entries"])
        self.assertEqual((board["distinct"]["stage_d_measured"], board["distinct"]["stage_d1_input_responsive"]), (1, 1))

    def record_stage_a(self, name, roms, passes, *, revision=None, policy=None, lane="cold", **source):
        from nightly_stage_a import STAGE_A_POLICY, stage_a_identity

        revision = revision or self.sha_a
        identity = stage_a_identity(revision)
        if lane == "capture":
            identity["knobs"] = ["gate-rom-recompile", "capture-profile=test"]
        rows = [dict({"sha256": rom, "fn64_sha": revision, "gate_input": lane,
                      "schema": identity["schema"], "rc": 0 if rom in passes else 1,
                      "unsupported_destinations": 0 if rom in passes else 1,
                      "rustc_compiles": True, "harness_runs": True, "runner_sha256": "d" * 64,
                      "boot_capture_rsp_modeled_tasks": 0}, **source) for rom in roms]
        rc, out = self.cli("--no-summary", "record", "--kind", "aot-gate", "--mode", "aot",
                           "--sha", revision, "--binary", "e" * 64, "--flags=test", "--seed", "none",
                           "--policy", policy or STAGE_A_POLICY, "--identity", json.dumps(identity),
                           "--no-html", str(self.sweep(name, rows)))
        self.assertEqual(rc, 0, out)

    def test_stage_a_columns_do_not_mix_policy_revision_or_normalized_twins(self):
        capture = {"lane": "capture", "receipt_fn64_sha": self.sha_a, "receipt_sha256": "c" * 64}
        self.record_stage_a("cold.jsonl", ROMS, ROMS[:2])
        aliases = self.root / "aliases.json"
        aliases.write_text(json.dumps({ROMS[3]: ROMS[2]}))
        rc, out = self.cli("--no-summary", "alias", str(aliases))
        self.assertEqual(rc, 0, out)
        self.record_stage_a("assisted.jsonl", [ROMS[0], ROMS[3], ROMS[4]], [ROMS[0], ROMS[3]],
                            policy="capture-v1", boot_capture_rsp_modeled_tasks=2, **capture)
        self.record_stage_a("older-assist.jsonl", [ROMS[4]], [ROMS[4]], revision=self.sha_b,
                            policy="capture-v1", **{**capture, "receipt_fn64_sha": self.sha_b})
        self.assertEqual(self.cli("--no-summary", "scoreboard")[0], 0)
        board = json.loads((self.ldir / "scoreboard.json").read_text())
        self.assertTrue(board["stage_a_reference"]["complete"])
        d = board["distinct"]
        self.assertEqual([d[k] for k in ("stage_a_passed", "stage_a_assisted_tested", "stage_a_assisted_passed",
                                         "stage_a_assisted_modeled", "stage_a_union_passed")], [2, 3, 2, 2, 3])
        self.record_stage_a("assist-policy-change.jsonl", ROMS[0:1], ROMS[0:1],
                            policy="capture-v2", **{**capture, "receipt_sha256": None})
        self.assertEqual(self.cli("--no-summary", "scoreboard")[0], 0)
        d = json.loads((self.ldir / "scoreboard.json").read_text())["distinct"]
        self.assertEqual([d[k] for k in ("stage_a_passed", "stage_a_assisted_tested", "stage_a_union_passed")], [2, 0, 2])

    def test_stage_a_migration_binds_review_and_keeps_drop_guards(self):
        import hashlib

        self.record_stage_a("cold.jsonl", ROMS, ROMS[:3])
        summary = self.root / "summary.json"
        hand = {"stage_a_passed": 5, "stage_a_distinct": {"passed": 5},
                "stage_a_provenance": {"cold": 2, "boot_captured": 3}, "stage_b_live_vi": 1}
        summary.write_text(json.dumps(hand))
        args = ("--summary", str(summary), "scoreboard")
        self.assertIn("reviewed one-time migration", self.cli(*args, "--allow-drop")[1])
        board = json.loads((self.ldir / "scoreboard.json").read_text())
        manifest = self.root / "migration.json"
        def review():
            manifest.write_text(json.dumps({
                "summary_sha256": hashlib.sha256(summary.read_bytes()).hexdigest(),
                "cold_fingerprint": board["stage_a_reference"]["fingerprint"],
                "historical_audit": {"cold_rows": 3, "assisted_rows": 2, "stale_candidate_rows": 1, "verified_cold_rows": 2},
            }))
        review()
        migrate = (*args, "--migrate-stage-a", str(manifest))
        self.assertIn("would lower stage_b_live_vi", self.cli(*migrate)[1])
        self.assertEqual(json.loads(summary.read_text()), hand)
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "sweep-60f", "--sha", self.sha_a,
                                  "--no-html", str(self.sweep("b.jsonl", [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 1}])))[0], 0)
        summary.write_text(json.dumps(hand) + "\n")
        self.assertIn("fingerprints", self.cli(*migrate)[1])
        review()
        rc, out = self.cli(*migrate)
        self.assertEqual(rc, 0, out)
        migrated = json.loads(summary.read_text())
        self.assertEqual(migrated["stage_a_passed"], 3)
        saved = migrated["ledger"]["stage_a_migration"]["saved_claim"]
        self.assertEqual(saved, {k: hand[k] for k in ("stage_a_passed", "stage_a_distinct", "stage_a_provenance")})
        self.assertEqual(self.cli(*args)[0], 0)
        migrated = json.loads(summary.read_text())
        self.assertEqual(migrated["ledger"]["stage_a_migration"]["saved_claim"], saved)
        self.assertIn("one-time", self.cli(*migrate)[1])
        self.record_stage_a("partial.jsonl", ROMS[:1], [], revision=self.sha_b)
        self.assertIn("complete cold coverage", self.cli(*args, "--allow-drop")[1])
        self.record_stage_a("drop.jsonl", ROMS, ROMS[1:3], revision=self.sha_b)
        self.assertIn("would lower stage_a_passed 3 -> 2", self.cli(*args)[1])
        self.assertEqual(json.loads(summary.read_text()), migrated)
        summary.write_text(json.dumps(hand))
        review()
        self.assertIn("fingerprints", self.cli(*migrate)[1])
        self.assertEqual(json.loads(summary.read_text()), hand)

    def test_scoreboard_owns_only_its_fields_and_never_lowers_a_pass_count(self):
        sweep = [{"sha256": r, "rc": 0, "vi_irqs": 5, "gfx_tasks": 1, "blank": False} for r in ROMS[:4]]
        summary = self.root / "latest-summary.json"
        hand = {"stage_a_passed": 999, "stage_a_distinct": {"passed": 1, "total": 9, "note": "lane note"},
                "stage_a_provenance": {"cold": 1}, "stage_c_rendered_gfx": 170, "stage_d_playable": 7,
                "status_summary": {"headline": "hand", "other": 1}, "ledger": {"other": "keep", "stage_a_basis": "cold-v1"}}
        summary.write_text(json.dumps(hand))
        self.record_stage_a("g.jsonl", ROMS, ROMS[:2])
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--no-html", str(self.sweep("s.jsonl", sweep)))[0], 0)
        rc, out = self.cli("--summary", str(summary), "scoreboard")
        self.assertNotEqual(rc, 0)
        self.assertIn("stage_a_passed 999 -> 2", out)
        self.assertEqual(json.loads(summary.read_text()), hand)
        rc, out = self.cli("--summary", str(summary), "record", "--kind", "diag", "--sha", self.sha_a, str(self.sweep("d.jsonl", [{"sha256": ROMS[0], "rc": 0}])))
        self.assertEqual(rc, 0, out)
        self.assertIn("WARNING: latest-summary.json is stale", out)
        self.assertIn("stage_a_passed 999 -> 2", out)
        self.assertEqual(json.loads(summary.read_text()), hand)

        rc, out = self.cli("--summary", str(summary), "scoreboard", "--allow-drop")
        self.assertEqual(rc, 0, out)
        data = json.loads(summary.read_text())
        self.assertEqual((data["stage_a_passed"], data["stage_a_total"], data["stage_b_live_vi"]), (2, 5, 4))
        # The note is regenerated: a hand-kept split in it went stale.
        self.assertNotIn("rows", data["ledger"]["headline"])
        self.assertEqual(data["ledger"]["headline"].count("2/5"), 1)
        self.assertEqual(data["stage_a_distinct"], {"passed": 2, "total": 5, "note": "5 distinct ROMs by "
                                                    "normalized-byte-order sha256 (written by ledger scoreboard)"})
        for k in ("stage_a_provenance", "stage_d_playable", "status_summary"):
            self.assertEqual(data[k], hand[k], k)
        # Stage C is ledger-owned at the 600-field horizon: no census-600f run yet, so 0; the 60f column is only a warning.
        self.assertEqual((data["stage_c_rendered_gfx"], data["stage_c_nonuniform"]), (0, 0))
        self.assertIn("census-600f", data["stage_c_definition"])
        self.assertGreater(data["ledger"]["rows"]["stage_c_rendered_gfx_60f"], 0)
        self.assertEqual(data["ledger"]["other"], "keep")
        self.assertEqual(set(data["ledger"]["owned_fields"]), set(ledger.SUMMARY_OWNED))
        self.assertEqual(stat.S_IMODE(summary.stat().st_mode), 0o600)
        board = json.loads((self.ldir / "scoreboard.json").read_text())
        self.assertEqual(board["distinct"]["total"], 5)
        rows = reconcile.run(views.load_state(store.connect(self.ldir), self.index_rows()), json.loads(self.index.read_text())["entries"],
                             self.root, summary)
        self.assertFalse([r for r in rows if r["check"].startswith(("Stage A passed", "Stage B live"))])

    def test_panic_hook_blank_flag_is_the_non_uniform_stage(self):
        crash = {"rc": 128, "panic_loc": "fn64-runtime/src/a.rs:1:2", "panic_msg": "boom", "counters_from": "panic_hook"}
        lit = "vi_fields=488 vi_irqs=488 blank=false unique_presents=450 gfx_tasks=227 first_gfx_field=38 first_nonuniform_field=39"
        dark = "vi_fields=34 vi_irqs=34 blank=true unique_presents=0 gfx_tasks=0 first_gfx_field=-1 first_nonuniform_field=-1"
        self.assertIs(normalize.runtime_result(ROMS[0], {**crash, "panic_counters": lit}, "census-600f").non_uniform, True)
        self.assertIs(normalize.runtime_result(ROMS[0], {**crash, "panic_counters": [dark]}, "census-600f").non_uniform, False)
        self.assertIsNone(normalize.runtime_result(ROMS[0], crash, "census-600f").non_uniform)

    def test_stage_b_counts_panic_hook_rows_and_the_summary_says_so_once(self):
        def crash(rom, **extra):
            return {"sha256": rom, "rc": 134, "panic_loc": "fn64-abi/src/a.rs:1:2", "panic_msg": "boom", **extra}
        rows = [
            {"sha256": ROMS[0], "rc": 0, "vi_irqs": 5, "blank": False},
            crash(ROMS[1], counters_from="panic_hook", panic_counters="vi_irqs=40 gfx_tasks=2"),
            crash(ROMS[2], counters_from="panic_hook", panic_counters="vi_irqs=0"),
            crash(ROMS[3]),
        ]
        summary = self.root / "latest-summary.json"
        summary.write_text(json.dumps({"stage_b_live_vi": 0}))
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--no-html", str(self.sweep("p.jsonl", rows)))[0], 0)
        matrix = views.latest_matrix(views.load_state(store.connect(self.ldir), self.index_rows()), ROMS)
        self.assertEqual([matrix[r]["stages"].get("B", (None,))[0] for r in ROMS], [True, True, False, False, None])
        rc, out = self.cli("--summary", str(summary), "scoreboard")
        self.assertEqual(rc, 0, out)
        self.assertIn("= clean 1 + crashed after boot 1", out)
        data = json.loads(summary.read_text())
        self.assertEqual(data["stage_b_live_vi"], 2)
        self.assertEqual([data["ledger"]["rows"][k] for k in ("stage_b_clean", "stage_b_crashed_after_boot", "stage_b_other")], [1, 1, 0])
        note = data["ledger"][ledger.PANIC_HOOK_NOTE]
        self.assertEqual(note["note"], "B now counts ROMs that boot and later crash (measurement fix, not runtime progress)")
        self.assertEqual(note["delta"], "+1 rows (+1 distinct) in stage_b_live_vi")

        later = [crash(ROMS[3], counters_from="panic_hook", panic_counters=["vi_irqs=9"])]
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b, "--no-html", str(self.sweep("q.jsonl", later)))[0], 0)
        self.assertEqual(self.cli("--summary", str(summary), "scoreboard")[0], 0)
        data = json.loads(summary.read_text())
        self.assertEqual((data["stage_b_live_vi"], data["ledger"]["rows"]["stage_b_crashed_after_boot"]), (3, 2))
        self.assertEqual(data["ledger"][ledger.PANIC_HOOK_NOTE], note)

        bad = self.sweep("bad.jsonl", [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 1, "counters_from": "panic_hook"}])
        rc, out = self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_b, "--no-html", str(bad))
        self.assertNotEqual(rc, 0)
        self.assertIn("exited 0", out)

    def test_lead_2c_hooked_rows_split_b_even_when_recorded_without_the_column(self):
        # The shape of Lead 2C's first panic-hook sweep (ledger run #104), ROM key synthetic.
        hooked = {"sha256": ROMS[0], "fn64_sha": self.sha_a, "rc": 128, "vi_fields": 34, "vi_irqs": 34, "blank": True,
                  "unique_presents": 0, "gfx_tasks": 0, "audio_tasks": 4, "first_gfx_field": -1,
                  "first_nonuniform_field": -1, "counters_from": "panic_hook", "diag": [], "census": [],
                  "panic_loc": "fn64-abi/src/task_dispatch/rsp_commit/task_batch.rs:505:45",
                  "panic_msg": "plan_raw_dpc_task_batch: render-wgpu/raw-dpc-task-batch-plan backend error: raw-DPC plan decode failed"}
        done = {"sha256": ROMS[1], "fn64_sha": self.sha_a, "rc": 0, "vi_fields": 60, "vi_irqs": 42, "blank": True,
                "gfx_tasks": 0, "audio_tasks": 13, "counters_from": "done", "diag": ["diag: vi_irqs=42 pi_dma=47"]}
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--no-html",
                                  str(self.sweep("h.jsonl", [hooked, done])))[0], 0)
        board = views.scoreboard(views.load_state(store.connect(self.ldir), self.index_rows()), json.loads(self.index.read_text())["entries"])
        self.assertEqual([board["rows"][k] for k in ("stage_b_live_vi", "stage_b_clean", "stage_b_crashed_after_boot", "stage_b_other")],
                         [2, 1, 1, 0])
        stored = normalize.runtime_result(ROMS[0], hooked, "sweep-60f")
        stored.raw, stored.counters_from = normalize._raw(hooked), None
        self.assertEqual(views.counters_from({c: getattr(stored, c) for c in store.RESULT_COLUMNS}), store.PANIC_HOOK)

    RAW_DPC_HEAD = "plan_raw_dpc_task_batch: render-wgpu/raw-dpc-task-batch-plan backend error: raw-DPC plan decode failed: "
    RAW_DPC_LOC = ("workload " + "ab" * 32 + " stream " + "cd" * 32 + " (index 0) chunk 0 source byte offset 0x1c9940 "
                   "stream byte offset 0x2d0 wire opcode 0xf4: ")

    def raw_dpc_crash(self, rom, reason=None, **extra):
        msg = self.RAW_DPC_HEAD + self.RAW_DPC_LOC + (f"state-invalid command: {reason}" if reason else "")
        return {"sha256": rom, "rc": 128, "panic_loc": "fn64-abi/src/task_dispatch/rsp_commit/task_batch.rs:505:45",
                "panic_msg": msg if reason else msg[:300], **extra}

    def test_one_raw_dpc_site_signs_each_refusal_reason_apart(self):
        rows = [self.raw_dpc_crash(ROMS[0], "LoadTile source bounds are inverted"),
                self.raw_dpc_crash(ROMS[1], "SetColorImage address is not 64-byte aligned"),
                self.raw_dpc_crash(ROMS[2], "LoadTile source bounds are inverted"),
                self.raw_dpc_crash(ROMS[3]),
                self.raw_dpc_crash(ROMS[4], raw_dpc_detail="state-invalid command: color image lies outside installed RDRAM")]
        sigs = [normalize.runtime_result(r["sha256"], r, "sweep-60f").signature for r in rows]
        site = "crates/fn64-abi/src/task_dispatch/rsp_commit/task_batch.rs:505 | " + self.RAW_DPC_HEAD
        self.assertEqual(sigs, [site + "state-invalid command: LoadTile source bounds are inverted",
                                site + "state-invalid command: SetColorImage address is not N-byte aligned",
                                site + "state-invalid command: LoadTile source bounds are inverted",
                                site + sig.REASON_UNKNOWN,
                                site + "state-invalid command: color image lies outside installed RDRAM"])
        self.assertNotEqual(sigs[0], sigs[1])

    def test_a_cut_raw_dpc_row_is_not_linked_to_the_one_filed_reason(self):
        filed = sig.panic_signature("crates/fn64-abi/src/task_dispatch/rsp_commit/task_batch.rs:505:45",
                                          self.RAW_DPC_HEAD + self.RAW_DPC_LOC + "state-invalid command: LoadTile source bounds are inverted")
        self.assertEqual(self.cli("record", "--kind", "sweep-60f", "--sha", self.sha_a, "--no-html",
                                  str(self.sweep("c.jsonl", [self.raw_dpc_crash(ROMS[0])])))[0], 0)
        conn = store.connect(self.ldir)
        with store.write_txn(conn):
            store.set_signature_meta(conn, filed, 273, None, "reel:test")
            ledger.link_issue_prefixes(conn)
        unknown = conn.execute("SELECT signature FROM results").fetchone()[0]
        self.assertTrue(unknown.endswith(sig.REASON_UNKNOWN))
        self.assertIsNone(conn.execute("SELECT issue FROM signature_meta WHERE signature=?", (unknown,)).fetchone())

    def test_a_signal_build_slot_names_signs_the_crash_and_stored_exit_128_becomes_unknown_signal(self):
        rows = [{"sha256": ROMS[0], "rc": 139, "signal": "SIGSEGV"}, {"sha256": ROMS[1], "rc": 134, "signal": "SIGABRT"},
                {"sha256": ROMS[2], "rc": 128}, {"sha256": ROMS[3], "rc": 1},
                {"sha256": ROMS[4], "rc": 128, "panic_msg": "raw triangle exceeds a bound", "counters_from": "panic_hook"}]
        # A panic hook that recorded no site exits 128 itself: no signal.
        self.assertEqual([normalize.runtime_result(r["sha256"], r, "census-600f").signature for r in rows],
                         ["signal:SIGSEGV", "signal:SIGABRT", "signal:unknown", "exit:1", "exit:128"])
        with self.assertRaisesRegex(normalize.SourceError, "not a signal name"):
            normalize.runtime_result(ROMS[0], {"sha256": ROMS[0], "rc": 139, "signal": "segv"}, "census-600f")
        # Rows recorded before: rc 128 was signed exit:128. resign re-reads them from the stored rc.
        results = []
        for row in rows[2:]:
            res = normalize.runtime_result(row["sha256"], row, "census-600f")
            res.signature, res.signature_class, res.raw = f"exit:{row['rc']}", "exit", normalize._raw(row)
            results.append(res)
        conn = store.connect(self.ldir)
        with store.write_txn(conn):
            run_id = store.insert_run(conn, store.Run(fn64_sha=self.sha_a, sha_confidence="recorded", kind="census-600f", scope="main",
                                                      label="old", started_at="2026-12-01T00:00:00+00:00", recorded_at="t",
                                                      source_file="f", source_digest="d"), results)
        # An earlier pass also re-signed the panic row; this one undoes that.
        with store.write_txn(conn):
            store.add_resigns(conn, [(run_id, ROMS[4], "signal:unknown", "stored-rc")], "t0")
        rc, out = self.cli("--no-summary", "resign")
        self.assertEqual(rc, 0, out)
        self.assertIn("2 results re-signed", out)
        state = views.load_state(conn, self.index_rows())
        got = {rom: (row["signature"], row["signature_class"]) for rom, row in state.results[run_id].items()}
        self.assertEqual(got, {ROMS[2]: ("signal:unknown", "signal"), ROMS[3]: ("exit:1", "exit"),
                               ROMS[4]: ("exit:128", "exit")})
        self.assertIn("0 results re-signed", self.cli("--no-summary", "resign")[1])

    def test_build_slot_signal_line_in_runtime_and_stage_d_rows_and_resign(self):
        line = "build-slot: child killed by signal:SIGSEGV (exit 139)"
        rt_row = {"sha256": ROMS[0], "rc": 139, "stderr_tail": f"foo\n{line}"}
        rt_res = normalize.runtime_result(ROMS[0], rt_row, "census-600f")
        self.assertEqual(rt_res.signature, "signal:SIGSEGV")
        self.assertEqual(sig.signature_class(rt_res.signature), "signal")

        # Mismatched exit code, negative rc, panic-hook exit 128, or unrelated metadata never adopt the line.
        self.assertEqual(normalize.runtime_result(ROMS[0], {"sha256": ROMS[0], "rc": 1, "stderr_tail": line}, "census-600f").signature, "exit:1")
        self.assertEqual(normalize.runtime_result(ROMS[0], {"sha256": ROMS[0], "rc": -6, "stderr_tail": line}, "census-600f").signature, "signal:SIGABRT")
        self.assertEqual(normalize.runtime_result(ROMS[0], {"sha256": ROMS[0], "rc": 128, "panic_msg": "x", "stderr_tail": line}, "census-600f").signature, "exit:128")
        self.assertEqual(normalize.runtime_result(ROMS[0], {"sha256": ROMS[0], "rc": 139, "note": line}, "census-600f").signature, "exit:139")
        self.assertEqual(sig.exit_crash_signature("exit:--1", line), "exit:--1")
        self.assertEqual(sig.exit_crash_signature("exit:\u00b2", line), "exit:\u00b2")

        d = self.root / "sd-build-slot"
        d.mkdir()
        (d / "verdicts.json").write_text(json.dumps({
            ROMS[0]: {"d0": False, "d1": False, "d2": False, "fields": 12,
                      "crash": {"location": "exit:139", "message": f"stderr | {line}"}},
            ROMS[1]: {"d0": False, "d1": False, "d2": False, "fields": 12,
                      "crash": {"location": "exit:128", "message": ""}},
            ROMS[2]: {"d0": False, "d1": False, "d2": False, "fields": 12,
                      "crash": {"location": "exit:1", "message": f"nonzero | {line}"}},
        }))
        sd_results = {r.rom_sha256: r for r in normalize.stage_d_results(normalize.Snapshot.read(d, "stage-d"))}
        self.assertEqual((sd_results[ROMS[0]].signature, sd_results[ROMS[0]].signature_class, sd_results[ROMS[0]].panic_site),
                         ("signal:SIGSEGV", "signal", None))
        self.assertEqual((sd_results[ROMS[1]].signature, sd_results[ROMS[1]].signature_class, sd_results[ROMS[1]].panic_site),
                         ("signal:unknown", "signal", None))
        self.assertEqual((sd_results[ROMS[2]].signature, sd_results[ROMS[2]].signature_class, sd_results[ROMS[2]].panic_site),
                         ("exit:1", "exit", None))

        # Historical rows (runtime exit:139 and Stage D exit:139 | ... with rc=None, signature_class="exit") re-sign cleanly.
        old_rt = store.Result(rom_sha256=ROMS[0], rc=139, signature="exit:139", signature_class="exit",
                              raw=normalize._raw(rt_row))
        old_sd = store.Result(rom_sha256=ROMS[1], d_tier="none",
                              signature="exit:139 | stderr | build-slot: child killed by signal:SIGSEGV (exit N)",
                              signature_class="exit", panic_site="exit:139",
                              raw=json.dumps({"crash": {"location": "exit:139", "message": f"stderr | {line}"}}))
        conn = store.connect(self.ldir)
        with store.write_txn(conn):
            rt_run = store.insert_run(conn, store.Run(fn64_sha=self.sha_a, sha_confidence="recorded", kind="census-600f", scope="main",
                                                      label="old-rt", started_at="2026-12-01T00:00:00+00:00", recorded_at="t",
                                                      source_file="f1", source_digest="d1"), [old_rt])
            sd_run = store.insert_run(conn, store.Run(fn64_sha=self.sha_a, sha_confidence="recorded", kind="stage-d", scope="main",
                                                      label="old-sd", started_at="2026-12-01T00:01:00+00:00", recorded_at="t",
                                                      source_file="f2", source_digest="d2"), [old_sd])
        rc, out = self.cli("--no-summary", "resign")
        self.assertEqual(rc, 0, out)
        self.assertIn("2 results re-signed", out)
        state = views.load_state(conn, self.index_rows())
        self.assertEqual((state.results[rt_run][ROMS[0]]["signature"], state.results[rt_run][ROMS[0]]["signature_class"]),
                         ("signal:SIGSEGV", "signal"))
        self.assertEqual((state.results[sd_run][ROMS[1]]["signature"], state.results[sd_run][ROMS[1]]["signature_class"]),
                         ("signal:SIGSEGV", "signal"))
        self.assertIn("0 results re-signed", self.cli("--no-summary", "resign")[1])

    def test_an_unsupported_guest_instruction_signs_with_its_word_and_pc_and_resigns_old_rows(self):
        fault = ("unified catalog stopped on non-architectural guest fault after 841 instructions: CpuFault { at: "
                 "ExecutionKey { bank: BankId(37), pc: GuestPc(2148101984) }, kind: UnsupportedInstruction { word: 1260286579 } }; "
                 "current CP0 status=0x0400ff00")
        cop2 = "cpu:unsupported-instruction COP2 word=0x4b1e7273 pc=0x80096f60"
        self.assertEqual(sig.panic_signature("fn64-abi/src/recompiled/execution.rs:1184:5", fault, crate_relative=True), cop2)
        self.assertEqual(sig.unsupported_instruction_signature(fault.replace("1260286579", str(0x04700498))),
                         "cpu:unsupported-instruction REGIMM word=0x04700498 pc=0x80096f60")
        self.assertIsNone(sig.unsupported_instruction_signature("a CpuFault of another kind"))
        row = {"sha256": ROMS[0], "rc": 101, "vi_irqs": 4, "panic_loc": "crates/fn64-abi/src/recompiled/execution.rs:1184:5",
               "panic_msg": fault}
        res = normalize.runtime_result(ROMS[0], row, "census-600f")
        self.assertEqual((res.signature, sig.signature_class(res.signature)), (cop2, "panic"))
        self.assertEqual(ledger.owner_for(cop2, ledger.owner_rules()), "Lane 9 (boot crashes)")
        # A row recorded before carries the collapsed text; resign reads its word and PC back from the stored raw.
        res.signature = "crates/fn64-abi/src/recompiled/execution.rs:1184 | unified catalog stopped on N"
        res.signature_class, res.raw = "panic", normalize._raw(row)
        conn = store.connect(self.ldir)
        with store.write_txn(conn):
            run_id = store.insert_run(conn, store.Run(fn64_sha=self.sha_a, sha_confidence="recorded", kind="census-600f", scope="main",
                                                      label="old", started_at="2026-12-01T00:00:00+00:00", recorded_at="t",
                                                      source_file="f", source_digest="d"), [res])
        rc, out = self.cli("--no-summary", "resign")
        self.assertEqual(rc, 0, out)
        self.assertIn("1 results re-signed", out)
        state = views.load_state(conn, self.index_rows())
        self.assertEqual(state.results[run_id][ROMS[0]]["signature"], cop2)

    def test_resign_reads_stored_text_and_a_lane_reasons_file_and_appends_only(self):
        site = "fn64-abi/src/task_dispatch/rsp_commit/task_batch.rs:505:45"
        full = self.raw_dpc_crash(ROMS[0], "TMEM load exceeds the bounded resource-plan access count")
        cut = self.raw_dpc_crash(ROMS[1])
        old_sig = sig.panic_signature(site, full["panic_msg"], crate_relative=True)
        results = []
        for row in (full, cut):
            res = normalize.runtime_result(row["sha256"], row, "sweep-60f")
            res.signature, res.raw = old_sig, normalize._raw(row)
            res.signature_class = "panic"
            results.append(res)
        conn = store.connect(self.ldir)
        with store.write_txn(conn):
            run_id = store.insert_run(conn, store.Run(fn64_sha=self.sha_a, sha_confidence="recorded", kind="sweep-60f", scope="main",
                                                      label="pre-reason", started_at="2026-12-01T00:00:00+00:00", recorded_at="t",
                                                      source_file="f", source_digest="d"), results)
        rc, out = self.cli("--no-summary", "resign")
        self.assertEqual(rc, 0, out)
        self.assertIn("2 results re-signed", out)
        reasons = self.root / "reasons.txt"
        reasons.write_text(f"{ROMS[1][:12]} stream byte offset 0x90 wire opcode 0xff: state-invalid command: SetColorImage address is not 64-byte aligned\n")
        rc, out = self.cli("--no-summary", "resign", "--run", str(run_id), "--reasons", str(reasons))
        self.assertEqual(rc, 0, out)
        # A garbage-collected test connection can print a ResourceWarning first.
        self.assertIn("0 results re-signed", self.cli("--no-summary", "resign")[1].splitlines())
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        got = {rom: row["signature"].split(" | ", 1)[1].rsplit(": ", 1)[1] for rom, row in state.results[run_id].items()}
        self.assertEqual(got, {ROMS[0]: "TMEM load exceeds the bounded resource-plan access count",
                               ROMS[1]: "SetColorImage address is not N-byte aligned"})
        sig1 = state.results[run_id][ROMS[1]]["signature"]
        self.assertEqual(self.cli("--no-summary", "issue", sig1, "373")[0], 0)
        self.assertIn("issue #373", self.cli("--no-summary", "sig", "373")[1])
        with self.assertRaises(sqlite3.DatabaseError):
            store.connect(self.ldir).execute("UPDATE resign SET signature='x'")

    COMBINER_SITE = "fn64-abi/src/task_dispatch/rsp_commit/task_batch.rs:969:5"
    COMBINER_HEAD = ("execute_raw_dpc_task_batch: render-wgpu/raw-dpc-execute backend error: triangle combiner admission "
                     "evaluates only TEXEL0/TEXEL1/PRIMITIVE/ENVIRONMENT/SHADE/ONE/ZERO color inputs (plus *_ALPHA, "
                     "PRIM_LOD_FRAC, LOD_FRACTION where a per-pixel LOD stage runs, and COMBINED outside a two-cycle "
                     "program's first cycle); ")

    def combiner_crash(self, rom, selects=None, **extra):
        msg = self.COMBINER_HEAD + (f"slot D selects {selects}" if selects else "")
        return {"sha256": rom, "rc": 128, "panic_loc": self.COMBINER_SITE, "panic_msg": msg if selects else msg[:240], **extra}

    def test_a_combiner_refusal_signs_its_selector_from_the_text_or_the_field(self):
        rows = [self.combiner_crash(ROMS[0], "Shade"), self.combiner_crash(ROMS[1], "Texel0"),
                self.combiner_crash(ROMS[2]), self.combiner_crash(ROMS[3], combiner_selector="color slot D selects Shade")]
        sigs = [normalize.runtime_result(r["sha256"], r, "sweep-60f").signature for r in rows]
        cut = sig.panic_signature(self.COMBINER_SITE, self.COMBINER_HEAD, crate_relative=True)
        self.assertEqual(sigs, [cut + " [color slot D selects Shade]", cut + " [color slot D selects Texel0]",
                                cut, cut + " [color slot D selects Shade]"])
        self.assertEqual(sig.combiner_selector(self.COMBINER_HEAD.replace("color inputs", "alpha inputs") + "slot B selects Shade"),
                         "alpha slot B selects Shade")
        for bad in ("Shade", "color slot E selects Shade", 7):
            with self.assertRaises(normalize.SourceError, msg=repr(bad)):
                normalize.runtime_result(ROMS[4], self.combiner_crash(ROMS[4], combiner_selector=bad), "sweep-60f")

    def test_selector_splits_keep_the_filed_issue_until_one_is_filed_and_resign_reads_the_field(self):
        cut = sig.panic_signature(self.COMBINER_SITE, self.COMBINER_HEAD, crate_relative=True)
        old = self.combiner_crash(ROMS[2], combiner_selector="color slot D selects Shade")
        res = normalize.runtime_result(old["sha256"], old, "sweep-60f")
        res.signature, res.raw, res.signature_class = cut, normalize._raw(old), "panic"
        conn = store.connect(self.ldir)
        with store.write_txn(conn):
            run_id = store.insert_run(conn, store.Run(fn64_sha=self.sha_a, sha_confidence="recorded", kind="sweep-60f", scope="main",
                                                      label="pre-selector", started_at="2026-12-01T00:00:00+00:00", recorded_at="t",
                                                      source_file="f", source_digest="d"), [res])
            store.set_signature_meta(conn, cut, 358, None, "reel:test")
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "sweep-60f", "--sha", self.sha_a, "--no-html",
                                  str(self.sweep("s.jsonl", [self.combiner_crash(ROMS[0], "Shade"),
                                                             self.combiner_crash(ROMS[1], "Texel0")])))[0], 0)
        rc, out = self.cli("--no-summary", "resign")
        self.assertEqual(rc, 0, out)
        self.assertIn("1 results re-signed", out)
        shade, texel = cut + " [color slot D selects Shade]", cut + " [color slot D selects Texel0]"
        issue = lambda s: store.connect(self.ldir).execute("SELECT issue FROM signature_meta WHERE signature=?", (s,)).fetchone()[0]
        self.assertEqual((issue(shade), issue(texel)), (358, 358))
        self.assertEqual(self.cli("--no-summary", "issue", shade, "999")[0], 0)
        self.assertEqual((issue(shade), issue(texel)), (999, 358))
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        self.assertEqual(state.results[run_id][ROMS[2]]["signature"], shade)

    def test_record_refuses_a_capture_row_under_a_runtime_kind(self):
        row = {"sha256": ROMS[0], "rc": 1, "mode": "capture-plain", "no_bank": True, "running": ["0x80000400"]}
        rc, out = self.cli("--no-summary", "record", "--kind", "diag", "--sha", self.sha_a, str(self.sweep("cap.jsonl", [row])))
        self.assertEqual(rc, 2, out)
        self.assertIn("mode 'capture-plain' is not a runtime exec mode", out)
        self.assertIn("--kind boot-capture", out)
        self.assertEqual(store.runs(store.connect(self.ldir)), [])
        rc, out = self.cli("--no-summary", "record", "--kind", "boot-capture", "--sha", self.sha_a, str(self.root / "cap.jsonl"))
        self.assertEqual(rc, 0, out)

    def test_rekind_moves_a_misrecorded_run_and_retracts_its_regressions(self):
        good = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False}]
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "diag", "--sha", self.sha_a, str(self.sweep("a.jsonl", good)))[0], 0)
        # A capture row from before record checked mode: rc is the capture tool's.
        rc, out = self.cli("--no-summary", "record", "--kind", "diag", "--scope", "candidate", "--sha", self.sha_b, "--base", self.sha_a,
                           str(self.sweep("cap.jsonl", [{"sha256": ROMS[0], "rc": 1}])))
        self.assertIn(f"REGRESSION {ROMS[0][:12]}", out)
        log = self.ldir / "regressions.jsonl"
        self.assertEqual([json.loads(line)["regression"] for line in log.read_text().splitlines()], ["stage NU -> none"])

        rc, out = self.cli("--no-summary", "rekind", "--run", "2", "--kind", "boot-capture", "--reason", "capture-only diagnostic")
        self.assertEqual(rc, 0, out)
        self.assertIn("run #2: diag -> boot-capture; 1 logged regression(s) retracted", out)
        lines = [json.loads(line) for line in log.read_text().splitlines()]
        self.assertEqual(len(lines), 2)
        self.assertEqual(lines[1]["retracted"], "run #2 re-kinded diag -> boot-capture: capture-only diagnostic")
        conn = store.connect(self.ldir)
        self.assertEqual(store.runs(conn)[1]["kind"], "diag")
        state = views.load_state(conn, self.index_rows())
        self.assertEqual((state.run(2)["kind"], state.run(2)["recorded_kind"]), ("boot-capture", "diag"))
        self.assertEqual(views.regressions_vs_previous(state, 2), [])

        self.assertIn("already boot-capture", self.cli("--no-summary", "rekind", "--run", "2", "--kind", "boot-capture", "--reason", "x")[1])
        self.assertIn("no run #9", self.cli("--no-summary", "rekind", "--run", "9", "--kind", "diag", "--reason", "x")[1])
        self.assertEqual(self.cli("--no-summary", "rekind", "--run", "2", "--kind", "diag", "--reason", " ")[0], 2)
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("UPDATE rekind SET kind='diag'")
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("DELETE FROM rekind")

    def test_rescope_takes_an_old_commit_sweep_out_of_main_and_rechecks_its_regressions(self):
        good = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False}]
        bad = [{"sha256": ROMS[0], "rc": 1, "vi_irqs": 0, "gfx_tasks": 0}]
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "diag", "--sha", self.sha_a, str(self.sweep("a.jsonl", good)))[0], 0)
        rc, out = self.cli("--no-summary", "record", "--kind", "diag", "--sha", self.sha_b, str(self.sweep("b.jsonl", bad)))
        self.assertIn(f"REGRESSION {ROMS[0][:12]}", out)
        rc, out = self.cli("--no-summary", "rescope", "--run", "2", "--scope", "candidate", "--reason", "old-commit lane sweep")
        self.assertEqual(rc, 0, out)
        self.assertIn("run #2: main -> candidate; 1 logged regression(s) retracted", out)
        conn = store.connect(self.ldir)
        self.assertEqual(store.runs(conn)[1]["scope"], "main")
        state = views.load_state(conn, self.index_rows())
        self.assertEqual((state.run(2)["scope"], state.run(2)["recorded_scope"]), ("candidate", "main"))
        self.assertEqual([r["run_id"] for r in state.main_runs()], [1])
        self.assertIn("already candidate", self.cli("--no-summary", "rescope", "--run", "2", "--scope", "candidate", "--reason", "x")[1])
        self.assertIn("no run #9", self.cli("--no-summary", "rescope", "--run", "9", "--scope", "main", "--reason", "x")[1])
        self.assertEqual(self.cli("--no-summary", "rescope", "--run", "1", "--scope", "candidate", "--reason", " ")[0], 2)
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("UPDATE rescope SET scope='main'")
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("DELETE FROM rescope")

    def test_impact_freshness_greys_entries_measured_before_a_landing_on_their_issue(self):
        import impact
        repo = self.root / "repo"
        repo.mkdir()
        env = {**os.environ, "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t", "GIT_COMMITTER_NAME": "t",
               "GIT_COMMITTER_EMAIL": "t@t"}

        def commit(msg):
            subprocess.run(["git", "-C", str(repo), "commit", "-q", "--allow-empty", "-m", msg], check=True, env=env)
            return subprocess.run(["git", "-C", str(repo), "rev-parse", "HEAD"], capture_output=True, text=True,
                                  check=True).stdout.strip()
        subprocess.run(["git", "-C", str(repo), "init", "-q", "-b", "main"], check=True)
        measured = commit("render: a first try (#27)")
        fix = commit("render: retire state-only packets (#7)\n\nEvidence cites #8 and #279.")
        later = commit("docs: unrelated")
        with mock.patch.object(ledger, "REPO", repo):
            ledger.contains.cache_clear()
            landed = ledger.issue_landings()
            self.assertEqual(landed, {7: fix, 27: measured})
            doc = {"queue": [
                {"issue": 7, "measured_sha": measured}, {"issue": 7, "measured_sha": later},
                {"issue": 27, "measured_sha": measured}, {"issue": None, "measured_sha": measured},
                {"issue": 7, "measured_sha": None}, {"issue": 8, "measured_sha": measured}]}
            impact.freshness(doc, landed.get, ledger.contains)
            ledger.contains.cache_clear()
        self.assertEqual([(e["landed_sha"], e["stale"]) for e in doc["queue"]],
                         [(fix, True), (fix, False), (measured, False), (None, None), (fix, None), (None, None)])
        entry = {"rank": 1, "weighted_reach": 3, "roms": 1, "by_block": {"boot": 1, "draw": 0, "late": 0, "aot": 0, "watch": 0},
                 "owner": "Lane 2", "issue": 7, "last_moved_sha": measured, "signature": "a | b"}
        lines = impact.top_lines({"queue": [{**entry, **doc["queue"][0]}, {**entry, **doc["queue"][1], "rank": 2}]})
        self.assertIn(f"| _1_ | _3_ | _1_ | _1/0/0/0/0_ | _Lane 2_ | _#7 STALE ({fix[:10]} landed)_ | _{measured[:10]}_ "
                      f"| _{measured[:10]}_ | `a \\| b` |", lines)
        self.assertIn(f"| 2 | 3 | 1 | 1/0/0/0/0 | Lane 2 | #7 | {later[:10]} | {measured[:10]} | `a \\| b` |", lines)

    def test_impact_queue_ranks_signatures_by_weighted_reach_with_one_owner_each(self):
        # ROM 0, 1: no VI (boot); ROM 2: VI but a uniform picture (draw); ROM 3: a picture, Stage D
        # stops at D1 (late); ROM 4: D2 and clean, but Stage A refuses it.
        census = [{"sha256": ROMS[i], "rc": 0, "vi_irqs": 0, "gfx_tasks": 0, "blank": True} for i in (0, 1)]
        census += [{"sha256": ROMS[2], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": True}]
        census += [{"sha256": ROMS[i], "rc": 0, "vi_irqs": 60, "gfx_tasks": 3, "blank": False} for i in (3, 4)]
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "census-600f", "--sha", self.sha_b,
                                  str(self.sweep("c.jsonl", census)))[0], 0)
        d = self.root / "sd"
        d.mkdir()
        (d / "verdicts.json").write_text(json.dumps({
            ROMS[3]: {"d0": True, "d1": True, "d2": False, "blocker": "late_input_ignored"},
            ROMS[4]: {"d0": True, "d1": True, "d2": True}}))
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "stage-d", "--sha", self.sha_b, str(d))[0], 0)
        gate = [{"sha256": ROMS[4], "rc": 1, "unsupported_destinations": 2, "err_class": "OutsideAllMappings"}]
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "aot-gate", "--sha", self.sha_b,
                                  str(self.sweep("g.jsonl", gate)))[0], 0)
        cohorts = self.root / "cohort"
        cohorts.mkdir()
        (cohorts / "cohort-1.json").write_text(json.dumps({"schema": "fn64.corpus-cohort.v1", "name": "cohort-1", "roms": [
            {"rom": ROMS[3][:12], "checks": {"boots": True, "full_speed": False, "saves_persist": None}},
            {"rom": ROMS[4], "checks": {"boots": True, "full_speed": None}, "vi_rate_pct": 100.0}]}))
        out = self.root / "impact.json"
        rc, text = self.cli("--no-summary", "impact", "--out", str(out), "--cohort-dir", str(cohorts))
        self.assertEqual(rc, 0, text)
        doc = json.loads(out.read_text())
        q = [(e["signature"].split(" ")[0], e["weighted_reach"], e["roms"], e["sinks"]) for e in doc["queue"]]
        # perf is cohort-only, reach 1, and ROM 3 has another blocker: it sinks.
        self.assertEqual(q, [("stall:no-vi", 6, 2, False), ("stall:gfx-uniform", 2, 1, False),
                             ("refuse:OutsideAllMappings", 1, 1, False), ("stage-d:late_input_ignored", 1, 1, False),
                             ("perf:aot-p95", 1, 1, True)])
        owners = {e["signature"].split(" ")[0]: e["owner"] for e in doc["queue"]}
        self.assertEqual(owners["stall:no-vi"], "Lane 4 (early boot)")
        self.assertEqual(owners["perf:aot-p95"], "Lane 11 (mechanical perf)")
        self.assertTrue(all(isinstance(e["owner"], str) for e in doc["queue"]))
        self.assertEqual(doc["queue"][0]["last_moved_sha"], self.sha_b)
        self.assertEqual((doc["queue"][0]["measured_sha"], doc["queue"][0]["stale"]), (self.sha_b, None))
        perf = next(e for e in doc["queue"] if e["signature"] == "perf:aot-p95")
        self.assertEqual((perf["measured_sha"], perf["measured_run"]), (None, None))
        self.assertEqual(doc["queue"][0]["by_block"], {"boot": 2, "draw": 0, "late": 0, "aot": 0, "watch": 0})
        self.assertEqual({c["rom_sha12"]: c["blocking_signatures"] for c in doc["cohort"]},
                         {ROMS[3][:12]: ["stage-d:late_input_ignored", "perf:aot-p95"],
                          ROMS[4][:12]: ["refuse:OutsideAllMappings"]})
        self.assertIn("| 1 | 6 | 2 | 2/0/0/0/0 | Lane 4 (early boot) | unfiled |", text)
        self.assertEqual({c["rom_sha12"]: c["unmeasured_checks"] for c in doc["cohort"]},
                         {ROMS[3][:12]: ["saves_persist"], ROMS[4][:12]: []})
        self.assertEqual((doc["schema"], doc["generated_at"][:2]), ("fn64.corpus-impact-queue.v1", "20"))
        (cohorts / "cohort-2.json").write_text(json.dumps({"schema": "fn64.cohort.v1", "name": "old", "roms": []}))
        rc, text = self.cli("--no-summary", "impact", "--cohort-dir", str(cohorts))
        self.assertNotEqual(rc, 0)
        self.assertIn("is not fn64.corpus-cohort.v1", text)
        (cohorts / "cohort-2.json").write_text(json.dumps({"schema": "fn64.corpus-cohort.v1", "name": "c2", "roms": [{"rom": "abc"}]}))
        self.assertIn("neither a 12- nor a 64-hex", self.cli("--no-summary", "impact", "--cohort-dir", str(cohorts))[1])
        (cohorts / "cohort-2.json").unlink()
        # Once the refusal is gone, the slow run is ROM 4's last blocker and ranks by reach again.
        (cohorts / "cohort-1.json").write_text(json.dumps({"schema": "fn64.corpus-cohort.v1", "name": "cohort-1", "roms": [
            {"rom": ROMS[4][:12], "checks": {"full_speed": None}, "vi_rate_pct": 87.5}]}))
        self.assertEqual(self.cli("--no-summary", "rescope", "--run", "3", "--scope", "candidate", "--reason", "test")[0], 0)
        self.cli("--no-summary", "impact", "--out", str(out), "--cohort-dir", str(cohorts))
        doc = json.loads(out.read_text())
        self.assertEqual([(e["signature"].split(" ")[0], e["sinks"]) for e in doc["queue"]],
                         [("stall:no-vi", False), ("stall:gfx-uniform", False), ("perf:aot-p95", False),
                          ("stage-d:late_input_ignored", False)])

    def test_only_scoreboard_writes_the_owned_fields(self):
        summary = self.root / "latest-summary.json"
        hand = {"stage_a_passed": 0, "stage_b_live_vi": 0, "ledger": {"other": "keep"}}
        summary.write_text(json.dumps(hand))
        before = summary.read_bytes()
        rows = [{"sha256": r, "rc": 0, "vi_irqs": 5} for r in ROMS[:3]]
        rc, out = self.cli("--summary", str(summary), "record", "--kind", "sweep-60f", "--sha", self.sha_a, str(self.sweep("r.jsonl", rows)))
        self.assertEqual(rc, 0, out)
        self.assertEqual(summary.read_bytes(), before)
        self.assertIn("stage_b_live_vi 0 -> 3", out)
        self.assertIn("scoreboard` to update it", out)
        self.assertEqual(self.cli("--summary", str(summary), "render")[0], 0)
        self.assertEqual(summary.read_bytes(), before)
        rc, out = self.cli("--summary", str(summary), "scoreboard")
        self.assertEqual(rc, 0, out)
        self.assertEqual(json.loads(summary.read_text())["stage_b_live_vi"], 3)
        rc, out = self.cli("--summary", str(summary), "render")
        self.assertNotIn("is stale", out)

    def test_gate_input_is_recorded_and_attributed_as_historical_evidence(self):
        bad = [{"sha256": ROMS[0], "rc": 0, "gate_input": "warm"}]
        rc, out = self.cli("--no-summary", "record", "--kind", "aot-gate", "--sha", self.sha_a, str(self.sweep("bad.jsonl", bad)))
        self.assertEqual(rc, 2, out)
        self.assertIn("gate_input 'warm' is not one of cold, capture", out)
        old = [{"sha256": r, "rc": 0} for r in ROMS[:3]]
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "aot-gate", "--sha", self.sha_a, str(self.sweep("old.jsonl", old)))[0], 0)
        new = [{"sha256": ROMS[3], "rc": 0, "gate_input": "capture"}]
        self.assertEqual(self.cli("--no-summary", "record", "--kind", "aot-gate", "--sha", self.sha_b, str(self.sweep("new.jsonl", new)))[0], 0)
        conn = store.connect(self.ldir)
        self.assertEqual(conn.execute("SELECT gate_input FROM results WHERE run_id=2").fetchone()[0], "capture")

        summary = self.root / "latest-summary.json"
        summary.write_text(json.dumps({"stage_a_provenance": {"cold": 9, "boot_captured": 9, "source": "lane"}}))
        rc, out = self.cli("--summary", str(summary), "scoreboard")
        self.assertEqual(rc, 0, out)
        self.assertIn("cold tested 0/5; assisted 0/0 tested", out)
        self.assertNotIn("stage_a_passed", json.loads(summary.read_text()))
        self.assertEqual(json.loads(summary.read_text())["stage_a_provenance"], {"cold": 9, "boot_captured": 9, "source": "lane"})

        attrs = self.root / "attr.txt"
        for text, err in ((f"2 * cold\n", "recorded gate_input capture, not cold"),
                          (f"1 {ROMS[0][:8]} cold\n", "12+ hex characters"),
                          (f"1 {'f' * 12} cold\n", "names 0 ROMs of run #1"),
                          ("1 * hot\n", "'hot' is not one of cold, capture"),
                          ("9 * cold\n", "no run #9")):
            attrs.write_text(text)
            rc, out = self.cli("--no-summary", "gate-input", str(attrs))
            self.assertEqual(rc, 2, (text, out))
            self.assertIn(err, out)
        self.assertEqual(conn.execute("SELECT count(*) FROM gate_input_attr").fetchone()[0], 0)

        attrs.write_text(f"# run 1 gated cold except one replayed receipt\n1 * cold\n1 {ROMS[1][:12]} capture\n")
        rc, out = self.cli("--no-summary", "gate-input", str(attrs))
        self.assertEqual(rc, 0, out)
        self.assertIn("2 attributions added (0 already held)", out)
        self.assertIn("0 attributions added (2 already held)", self.cli("--no-summary", "gate-input", str(attrs))[1])
        rc, out = self.cli("--summary", str(summary), "scoreboard")
        self.assertEqual(rc, 0, out)
        self.assertIn("cold tested 0/5; assisted 0/0 tested", out)
        data = json.loads(summary.read_text())
        self.assertEqual(data["stage_a_provenance"], {"cold": 9, "boot_captured": 9, "source": "lane"})
        self.assertNotIn("stage_a_provenance.cold", data["ledger"]["owned_fields"])
        with self.assertRaises(sqlite3.DatabaseError):
            conn.execute("UPDATE gate_input_attr SET gate_input='capture'")

    def test_the_scoreboard_refuses_a_summary_edited_while_it_ran(self):
        self.assertEqual(self.cli("record", "--kind", "aot-gate", "--sha", self.sha_a, "--no-html",
                                  str(self.sweep("g.jsonl", [{"sha256": ROMS[0], "rc": 0}])))[0], 0)
        summary = self.root / "latest-summary.json"
        summary.write_text(json.dumps({"stage_a_passed": 0, "other": 1}))
        real = Path.read_bytes
        calls = []

        def read_bytes(path, *a, **k):
            text = real(path, *a, **k)
            if path == summary:
                calls.append(1)
                if len(calls) == 2:
                    summary.write_text(json.dumps({"stage_a_passed": 0, "other": 2}))
                    return real(path, *a, **k)
            return text

        with unittest.mock.patch.object(Path, "read_bytes", read_bytes):
            rc, out = self.cli("--summary", str(summary), "scoreboard")
        self.assertNotEqual(rc, 0)
        self.assertIn("changed while the scoreboard was computed", out)
        self.assertEqual(json.loads(summary.read_text())["other"], 2)

    def test_chain_counts_only_runs_that_measured_the_exact_tree(self):
        good = [{"sha256": ROMS[0], "rc": 0, "vi_irqs": 5, "gfx_tasks": 2, "blank": False}]
        with store.write_txn(conn := store.connect(self.ldir)):
            for kind, conf, rows in (("aot-gate", "landed-pr", [{"sha256": ROMS[0], "rc": 0}]), ("sweep-60f", "mtime-main", good)):
                results = normalize.from_rows(rows, kind, normalize.make_resolver(set(ROMS)))
                store.insert_run(conn, store.Run(fn64_sha=self.sha_a, sha_confidence=conf, kind=kind, scope="main", label=kind,
                                                 started_at="2026-01-01T00:00:00+00:00", recorded_at="t", source_file=kind,
                                                 source_digest=kind * 3), results)
        state = views.load_state(store.connect(self.ldir), self.index_rows())
        c = views.chain(state, self.sha_a, list(ROMS))
        self.assertEqual((c["reached"]["A"], c["standalone_measured"]["image"]), (0, 0))
        self.assertEqual(c["runs"], [])

    def test_a_reel_whose_records_only_partly_name_a_commit_is_refused(self):
        for rom, commit in (("aa", self.sha_a), ("bb", None)):
            d = self.root / f"full-p/roms/{rom}/play"
            d.mkdir(parents=True)
            rec = {"rom_sha256": ROMS[0] if rom == "aa" else ROMS[1], "capture": {"vi_fields": 1}}
            if commit:
                rec["fn64_commit"] = commit
            (d / "record.json").write_text(json.dumps(rec))
        rc, out = self.cli("record", "--kind", "reel", str(self.root / "full-p"))
        self.assertNotEqual(rc, 0)
        self.assertIn("some records name no fn64 commit", out)

    def test_a_policy_is_known_only_when_every_measured_rom_records_it(self):
        def stage_d(name, verdicts, sidecars):
            d = self.root / name
            d.mkdir()
            (d / "verdicts.json").write_text(json.dumps(verdicts))
            for rom, policy in sidecars.items():
                (d / f"runs/{rom[:12]}/driven").mkdir(parents=True)
                (d / f"runs/{rom[:12]}/driven/run.json").write_text(json.dumps({"policy_sha256": policy}))
            return d
        build = ["--mode", "aot", "--binary", hashlib.sha256(b"b").hexdigest(), "--flags", "", "--seed", "none"]
        cases = (("p1", {ROMS[0]: {"d0": True}}, {ROMS[1]: "pol"}),
                 ("p2", {ROMS[0]: {"d0": True}, ROMS[1]: {"d0": True}}, {ROMS[0]: "pol"}),
                 ("p3", {ROMS[0]: {"d0": True, "d1": True}, ROMS[1]: {"d0": True}}, {ROMS[0]: "pol", ROMS[1]: "pol"}),
                 ("p4", {ROMS[2]: {"blocker": "no_record"}}, {ROMS[2]: "pol"}))
        for name, verdicts, sidecars in cases:
            rc, out = self.cli("record", "--kind", "stage-d", "--sha", self.sha_a, "--no-html", *build, str(stage_d(name, verdicts, sidecars)))
            self.assertEqual(rc, 0, out)
        runs = store.runs(store.connect(self.ldir))
        self.assertEqual([r["policy"] for r in runs], [None, None, "pol", None])
        self.assertEqual([r["run_key"] is None for r in runs], [True, True, False, True])
        with self.assertRaises(ValueError):
            store.Run(fn64_sha=self.sha_a, sha_confidence="recorded", kind="sweep-60f", scope="main", label="x",
                      started_at="t", recorded_at="t", source_file="f", source_digest="d", policy=" ", seed="none")

    def test_aggregate_exports_carry_no_run_labels(self):
        label = "/Users/someone/roms/Some Title (U).z64"
        self.assertEqual(self.cli("record", "--kind", "aot-gate", "--sha", self.sha_a, "--label", label,
                                  str(self.sweep("g.jsonl", [{"sha256": ROMS[0], "rc": 0}])))[0], 0)
        summary = self.root / "latest-summary.json"
        summary.write_text("{}")
        self.assertEqual(self.cli("--summary", str(summary), "scoreboard")[0], 0)
        rc, out = self.cli("chain", self.sha_a[:8], "--json")
        for text in ((self.ldir / "scoreboard.json").read_text(), summary.read_text(), out):
            self.assertNotIn("Some Title", text)
            self.assertNotIn("/Users/", text)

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

    def test_stage_d_reusable_requires_validated_complete_verdict_and_preserves_snaps(self):
        d = self.root / "sd-reuse-strict"
        d.mkdir()
        verdicts = {
            # Complete D2 verdict with snaps -> reusable & snaps preserved in raw.
            ROMS[0]: {
                "d0": True, "d1": True, "d2": True, "fields": 10800, "timed_out": False,
                "crash": None, "snaps": ["snap-01800.png", "snap-03600.png"],
            },
            # Complete D1 verdict with non-crash blocker -> reusable.
            ROMS[1]: {
                "d0": True, "d1": True, "d2": False, "fields": 10800, "timed_out": False,
                "crash": None, "blocker": "late_input_ignored", "snaps": ["snap-01800.png"],
                "probe_detail": {"verdict": "no_divergence"},
            },
            # Empty verdict dict (previously defaulted to tier "none") -> NOT reusable!
            ROMS[2]: {},
            # Crash verdict -> NOT reusable!
            ROMS[3]: {
                "d0": False, "d1": True, "d2": False, "fields": 5000, "timed_out": False,
                "blocker": "late_crash:crates/fn64-abi/src/a.rs:10",
                "crash": {"site": "crates/fn64-abi/src/a.rs:10", "message": "boom", "field": 5000},
            },
            # Short run -> NOT reusable!
            ROMS[4]: {
                "d0": False, "d1": True, "d2": False, "fields": 4000, "timed_out": False,
                "crash": None, "blocker": "short_run",
            },
        }
        (d / "verdicts.json").write_text(json.dumps(verdicts))
        ident = json.dumps({
            "base": self.sha_b, "horizon_fields": 10800, "timeout_s": 900,
            "knobs": ["policy_sha256=p"], "instrumentation": ["diag-census"],
            "env": {}, "schema": "fn64.stage-d.run.v1",
        })
        desc = ["--mode", "dynamic", "--binary", "b" * 64, "--flags=", "--policy", "p" * 64,
                "--seed", "1", "--identity", ident]
        rc, out = self.cli("--no-summary", "record", "--kind", "stage-d", "--sha", self.sha_b, *desc, str(d))
        self.assertEqual(rc, 0, out)
        rc, out = self.cli("reuse", "--kind", "stage-d", "--sha", self.sha_b, "--json", *desc)
        self.assertEqual(rc, 0, out)
        got = json.loads(next(line for line in out.splitlines() if line.startswith("{")))
        self.assertEqual([r["rom"] for r in got["reused"]], [ROMS[0], ROMS[1]])
        self.assertEqual(got["reused"][0]["row"]["snaps"], ["snap-01800.png", "snap-03600.png"])

        # Additional rejected Stage D edge cases directly on views.reusable.
        for bad_raw, blocker in (
            ({"d0": True, "d1": True, "d2": False, "fields": 10800, "timed_out": False, "crash": None, "blocker": "probe_crash:crates/a.rs:1"}, "probe_crash:crates/a.rs:1"),
            ({"d0": True, "d1": False, "d2": False, "fields": 10800, "timed_out": False, "crash": None, "blocker": "crash:crates/a.rs:1"}, "crash:crates/a.rs:1"),
            ({"d0": True, "d1": False, "d2": False, "fields": 10800, "timed_out": True, "crash": None, "blocker": "timeout"}, "timeout"),
            ({"d0": True, "d1": True, "d2": True, "fields": 0, "timed_out": False, "crash": None}, None),
            ({"d0": True, "d1": True, "d2": False, "fields": 10800, "timed_out": False, "crash": None}, None),
        ):
            row = {
                "result_key": "k", "timed_out": int(bool(bad_raw.get("timed_out"))), "signature": None,
                "signature_class": None, "d_tier": "D1", "d_blocker": blocker, "raw": json.dumps(bad_raw), "rc": None,
            }
            self.assertFalse(views.reusable(row, "stage-d"), (bad_raw, blocker))

    def test_aot_600f_reusable_rejects_timed_out_and_divergent_parity_rows(self):
        base_row = {
            "result_key": "k", "timed_out": 0, "signature": None, "signature_class": None,
            "rc": 0, "vi_irqs": 600, "vi_fields": 600, "gfx_tasks": 8, "raw_kick_gfx": None,
            "non_uniform": 1, "audio_nonzero": 1, "d_tier": None, "d_blocker": None,
        }
        good_raw = {
            "parity_ok": True, "parity_status": "pass", "parity_counters_match": True,
            "parity_checkpoints_match": True, "aot_complete": True, "dynamic_complete": True,
            "aot_timed_out": False, "dynamic_timed_out": False, "timed_out": False,
            "aot_outcome": "completed", "dynamic_outcome": "completed", "outcome": "completed",
            "aot_rc": 0, "dynamic_rc": 0,
        }
        self.assertTrue(views.reusable({**base_row, "raw": json.dumps(good_raw)}, "aot-600f"))
        for mut in (
            {"parity_ok": False, "parity_status": "frame_divergence", "parity_checkpoints_match": False},
            {"parity_ok": False, "parity_status": "dynamic_timeout", "dynamic_timed_out": True, "timed_out": True},
            {"parity_ok": False, "parity_status": "aot_timeout", "aot_timed_out": True, "timed_out": True},
            {"dynamic_complete": False},
            {"aot_complete": False},
            {"aot_rc": 1},
            {"dynamic_rc": 1},
            {"aot_rc": False},
            {"dynamic_rc": False},
            {"aot_outcome": "failed"},
            {"dynamic_outcome": "failed"},
            {"parity_ok": False, "parity_status": "missing_replay"},
        ):
            self.assertFalse(views.reusable({**base_row, "raw": json.dumps({**good_raw, **mut})}, "aot-600f"), mut)
        # Finding #7: fail closed when any required arm-completeness, outcome, rc, or timeout field is omitted.
        for required_key in (
            "aot_complete",
            "dynamic_complete",
            "aot_outcome",
            "dynamic_outcome",
            "aot_rc",
            "dynamic_rc",
            "timed_out",
            "aot_timed_out",
            "dynamic_timed_out",
            "parity_ok",
            "parity_status",
            "parity_counters_match",
            "parity_checkpoints_match",
        ):
            missing = dict(good_raw)
            del missing[required_key]
            self.assertFalse(
                views.reusable({**base_row, "raw": json.dumps(missing)}, "aot-600f"),
                f"missing {required_key} must fail closed",
            )
        self.assertFalse(views.reusable({**base_row, "rc": 1, "raw": json.dumps(good_raw)}, "aot-600f"))
        # Unconditionally fail closed when ALL parity evidence keys are absent (legacy/empty raw rows).
        for missing_all in (
            None,
            "",
            "{}",
            json.dumps({"sha256": ROMS[0], "rc": 0, "vi_irqs": 600, "vi_fields": 600, "gfx_tasks": 8}),
        ):
            self.assertFalse(
                views.reusable({**base_row, "raw": missing_all}, "aot-600f"),
                f"aot-600f row without parity evidence must fail closed: {missing_all!r}",
            )

    def test_tool_files_hold_no_rom_hashes(self):
        for p in TOOL.iterdir():
            if p.is_file() and p.suffix in (".py", ".json", ".html", ".md"):
                text = p.read_text(encoding="utf-8")
                if p.name == "test_ledger.py":
                    continue
                self.assertIsNone(re.search(r"\b[0-9a-f]{64}\b", text), p.name)


if __name__ == "__main__":
    # CI runs this file directly. Discovery loads the projection suite separately.
    from test_unique_index import UniqueIndexTests

    unittest.main()
