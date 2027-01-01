#!/usr/bin/env python3
"""Exercise the private gate with generated fixtures and no game assets."""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch


def load(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gate = load("flagship-card")
train = load("land-train")
affected = load("pipeline-affected")
light = load("gate-light")


class Gate(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.panel = self.root / "panel.json"
        self.receipt = self.root / "receipt.json"
        self.rom = hashlib.sha256(b"fixture").hexdigest()
        self.head = "a" * 40
        (self.root / "private-input").write_bytes(b"fixture")
        (self.root / "pads").write_text(json.dumps([[1, 0, 0]] * 5))
        s = dict(rom="private-input", script="pads", pins=[1, 2, 3, 4, 5])
        self.panel.write_text(json.dumps(dict(schema="fn64.flagship.v1", scenes={self.rom: s})))
        self.record = dict(engine_sha=self.head, dirty="false", rom_sha256=self.rom, pins=s["pins"],
                           script_sha256=gate.digest(self.root / "pads"), native_instructions=100,
                           non_idle_native_share=.8, play_native_instructions=60, play_native_share=.9,
                           instructions_per_field=100, hd_fields=5, ws_fields=3, hd_sd_switches=0,
                           refusal_reasons={}, pictures=["b" * 64] * 5, pack_overrides=0)
        self.status = 0
        self.assertEqual(self.invoke("--write-baseline"), 0)

    def simulate(self, cmd, **kwargs):
        if cmd[1] == "build-aot-probe":
            stamp = dict(fn64_sha=self.head, dirty="false", rom_sha256=self.rom)
            return subprocess.CompletedProcess(cmd, 0, json.dumps(stamp).encode())
        self.assertEqual(cmd[1], "--flagship")
        if self.status == "hang":
            raise subprocess.TimeoutExpired(cmd, 1)
        cmd[5].write_text(json.dumps(self.record))
        cmd[5].with_suffix(".png").write_bytes(b"fixture")
        return subprocess.CompletedProcess(cmd, self.status)

    def invoke(self, *args, hosted=False):
        with (patch.dict(os.environ, GITHUB_ACTIONS="true" if hosted else "false", FN64_GATE_RUN_ID="run"),
              patch.object(sys, "platform", "darwin"),
              patch.object(gate, "build", return_value="fixture"),
              patch.object(subprocess, "check_output", side_effect=[self.head, b""]),
              patch.object(subprocess, "run", side_effect=self.simulate),
              contextlib.redirect_stdout(io.StringIO()) as stdout, contextlib.redirect_stderr(io.StringIO()) as stderr):
            rc = gate.main(["--panel", str(self.panel), *args])
        for private in (self.rom, "private-input", str(self.root)):
            self.assertNotIn(private, stdout.getvalue() + stderr.getvalue())
        return rc

    def test_contract(self):
        self.assertEqual(self.invoke(), 0)
        for change in (dict(native_instructions=0), dict(play_native_instructions=0),
                       dict(pictures=["c" * 64] + self.record["pictures"][1:]),
                       dict(non_idle_native_share=.789), dict(play_native_share=.889),
                       dict(ws_fields=0), dict(hd_fields=4), dict(refusal_reasons={"draw": 1}),
                       dict(hd_sd_switches=1), dict(instructions_per_field=102.01)):
            with self.subTest(change=change), patch.dict(self.record, change):
                self.assertEqual(self.invoke(), 1)
        with patch.dict(self.record, non_idle_native_share=.79, instructions_per_field=102):
            self.assertEqual(self.invoke(), 0)
        for self.status in ("hang", -6, 1):
            self.assertEqual(self.invoke(), 1)

    def test_setup_and_invalid(self):
        self.assertEqual(self.invoke("--write-baseline"), 2)
        for bad in (dict(engine_sha="unstamped"), dict(engine_sha="0" * 40), dict(dirty="true"),
                    dict(pictures=[]), dict(instructions_per_field=float("nan")), dict(native_instructions=True)):
            with self.subTest(bad=bad), patch.dict(self.record, bad):
                self.assertEqual(self.invoke("--allow-regression", "123", "why"), 3)
        (self.root / "pads").write_bytes(b"[]")
        self.assertEqual(self.invoke(), 2)
        self.panel.unlink()
        self.assertEqual(self.invoke(), 2)
        self.assertEqual(self.invoke(hosted=True), 0)
        self.assertEqual(self.invoke("--receipt", str(self.receipt), hosted=True), 2)

    def test_waiver_is_fixed_and_signed(self):
        self.record.update(ws_fields=0)
        args = ("--receipt", str(self.receipt), "--allow-regression", "123", "tracked")
        self.assertEqual(self.invoke(*args), 0)
        card = json.loads(self.receipt.read_bytes())
        self.assertTrue(train.valid_flagship(card, self.head, "run"))
        self.assertFalse(train.valid_flagship(card, self.head, "other"))
        self.assertNotIn(self.rom, self.receipt.read_text())
        expires = card["waiver"]["expires"]
        with patch.object(time, "time", return_value=expires):
            self.assertFalse(train.valid_flagship(card, self.head, "run"))
            self.assertNotEqual(self.invoke(*args), 0)

    def test_scope(self):
        cmd = "python3 scripts/flagship-card.py"
        for crate in ("abi", "session", "recomp", "cpu-runtime", "render-wgpu", "audio", "shell", "app", "ui"):
            self.assertTrue(train.flagship_paths([f"crates/fn64-{crate}/src/main.rs"]))
        self.assertFalse(train.flagship_paths(["docs/CI.md", "scripts/example.py", "tools/stage-d/src/main.rs"]))
        self.assertIsNone(affected.rewrite(cmd, {"mode": "non-rust"}))
        self.assertIsNone(affected.rewrite(cmd, {"mode": "full", "flagship": False}))
        self.assertEqual(affected.rewrite(cmd, {"mode": "affected", "flagship": True}), cmd)
        self.assertEqual(affected.rewrite(cmd, {"mode": "full"}), cmd)
        for exhaustive in (False, True):
            self.assertEqual(light.decide_command(cmd, {"exhaustive": exhaustive}, family="flagship")[0], "run")

    def test_real_receipt(self):
        def git(*args):
            return subprocess.check_output(["git", "-c", "user.name=Test", "-c", "user.email=t@example.invalid",
                                            "-c", "commit.gpgsign=false", *args], cwd=self.root, text=True).strip()
        git("init", "-q")
        git("commit", "--allow-empty", "-qm", "base")
        git("update-ref", train.MAIN_REF, "HEAD")
        code = self.root / "crates/fn64-audio/src/lib.rs"
        code.parent.mkdir(parents=True)
        code.touch()
        git("add", "crates")
        git("commit", "-qm", "change")
        head, tree = git("rev-parse", "HEAD"), git("rev-parse", "HEAD^{tree}")
        t = train.Train(self.root)
        meta = dict(head=head, steps=1, run_id="run", log=str(self.root / "pads"), holder="test")
        with self.assertRaises(SystemExit):
            t.record_receipt(tree, meta)
        (t.train_receipts / tree).touch()
        self.assertFalse(t.train_receipt(tree, head))
        self.assertIsNone(t.landable(head))
        self.assertEqual(self.invoke("--receipt", str(self.receipt)), 0)
        meta["flagship"] = dict(json.loads(self.receipt.read_bytes()), engine_sha=head)
        t.record_receipt(tree, dict(meta, train=True))
        self.assertTrue(t.train_receipt(tree, head))
        self.assertIsNone(t.landable(head))
        t.record_receipt(tree, meta)
        self.assertTrue(t.landable(head))
        path = t.receipts / tree
        doc = json.loads(path.read_bytes())
        doc["flagship"]["exit"] = 1
        path.write_text(json.dumps(doc))
        self.assertIsNone(t.landable(head))
        del doc["flagship"]
        doc["mac"] = t.receipt_mac(t.receipt_key(), doc)
        path.write_text(json.dumps(doc))
        self.assertIsNone(t.landable(head))

    def test_no_private_literals(self):
        for path in (Path(gate.__file__), gate.ROOT / "tools/k10-probe/src/flagship.rs"):
            self.assertIsNone(re.search(r"/Users/|[0-9a-f]{64}|\.(z64|n64|v64|rtz)\b", path.read_text()))


if __name__ == "__main__":
    unittest.main()
