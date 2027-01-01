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
import threading
import time
import tomllib
import unittest
from unittest.mock import patch


def load(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gate = load("flagship-card")
train = load("land-train")
watch = load("main-watch")
affected = load("pipeline-affected")
light = load("gate-light")


class Gate(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.panel = self.root / "panel.json"
        self.receipt = self.root / "receipt.json"
        self.policy = train.FlagshipPolicy(self.root, self.root, b"fixture")
        self.enterContext(patch.object(gate, "policy_for_checkout", side_effect=lambda: self.policy))
        self.enterContext(patch.object(gate, "CANONICAL", self.panel))
        self.enterContext(patch.dict(os.environ, FN64_FLAGSHIP_PANEL=""))
        self.rom = hashlib.sha256(b"fixture").hexdigest()
        self.head = "a" * 40
        (self.root / "private-input").write_bytes(b"fixture")
        (self.root / "pads").write_text(json.dumps([[1, 0, 0]] * 5))
        s = dict(rom="private-input", script="pads", pins=[1, 2, 3, 4, 5])
        scenes = {self.rom: dict(s, pack="private-input")}
        for i in range(5):
            path = self.root / f"fixture-{i}"
            path.write_text(str(i))
            scenes[gate.digest(path)] = dict(s, rom=path.name)
        self.panel.write_text(json.dumps(dict(schema="fn64.flagship.v1", scenes=scenes)))
        self.record = dict(engine_sha=self.head, dirty="false", rom_sha256=self.rom, pins=s["pins"],
                           script_sha256=gate.digest(self.root / "pads"), native_instructions=100,
                           non_idle_native_share=.8, play_native_instructions=60, play_native_share=.9,
                           instructions_per_field=100, hd_fields=5, ws_fields=3, hd_sd_switches=0,
                           refusal_reasons={}, hd_picture_hashes=["a" * 64] * 5, pictures=["b" * 64] * 5, pack_overrides=0)
        self.status = 0
        self.assertEqual(self.invoke("--write-baseline"), 0)

    def simulate(self, cmd, **kwargs):
        if cmd[1] == "build-aot-probe":
            stamp = dict(fn64_sha=self.head, dirty="false", rom_sha256=gate.digest(cmd[3]))
            return subprocess.CompletedProcess(cmd, 0, json.dumps(stamp).encode())
        self.assertEqual(cmd[1], "--flagship")
        if self.status == "hang":
            raise subprocess.TimeoutExpired(cmd, 1)
        record = dict(self.record, rom_sha256=gate.digest(cmd[2]))
        if len(cmd) == 7:
            record.update(pack_overrides=1, hd_picture_hashes=["b" * 64] * 5)
        cmd[5].write_text(json.dumps(record))
        cmd[5].with_suffix(".png").write_bytes(b"fixture")
        return subprocess.CompletedProcess(cmd, self.status)

    def invoke(self, *args, hosted=False):
        with (patch.dict(os.environ, GITHUB_ACTIONS="true" if hosted else "false", FN64_GATE_RUN_ID="run"),
              patch.object(sys, "platform", "darwin"),
              patch.object(gate, "build", return_value="fixture"),
              patch.object(gate, "build_identity", return_value="fixture"),
              patch.object(subprocess, "check_output", side_effect=[self.head, b""]),
              patch.object(subprocess, "run", side_effect=self.simulate),
              contextlib.redirect_stdout(io.StringIO()) as stdout, contextlib.redirect_stderr(io.StringIO()) as stderr):
            rc = gate.main(["--panel", str(self.panel), *args])
        for private in (self.rom, "private-input", str(self.root)):
            self.assertNotIn(private, stdout.getvalue() + stderr.getvalue())
        return rc

    def test_pack_overlaps_stock_without_sharing_reports(self):
        rendezvous = threading.Barrier(2, timeout=5)
        simulate = self.simulate

        def concurrent(cmd, **kwargs):
            if cmd[1] == "--flagship" and gate.digest(cmd[2]) == self.rom:
                rendezvous.wait()
            return simulate(cmd, **kwargs)

        with patch.object(self, "simulate", concurrent):
            self.assertEqual(self.invoke(), 0)

    def test_driver_reuse_requires_signed_exact_inputs_and_executable(self):
        entry, driver = self.root / "entry", self.root / "driver"
        inputs = dict(fn64_sha=self.head, dirty="false", rom_sha256=self.rom, build="compiler")
        driver.write_bytes(b"fixture")
        gate.publish_driver(entry, driver, inputs, self.policy)
        driver.unlink()
        self.assertTrue(gate.restore_driver(entry, driver, inputs, self.policy))
        self.assertEqual(driver.read_bytes(), b"fixture")
        driver.unlink()
        for key in inputs:
            self.assertFalse(gate.restore_driver(entry, driver, dict(inputs, **{key: "changed"}), self.policy))
        entry.write_bytes(b"changed")
        self.assertFalse(gate.restore_driver(entry, driver, inputs, self.policy))
        self.assertFalse(driver.exists())
        stamp = entry.with_suffix(".json")
        stamp.write_text(json.dumps(dict(json.loads(stamp.read_bytes()), driver_sha256=gate.digest(entry))))
        self.assertFalse(gate.restore_driver(entry, driver, inputs, self.policy))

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
                self.assertEqual(self.invoke("--receipt", str(self.receipt), "--allow-regression", "123", "why"), 3)
        (self.root / "pads").write_bytes(b"[]")
        self.assertEqual(self.invoke(), 2)
        self.panel.unlink()
        self.assertEqual(self.invoke(), 2)
        self.assertEqual(self.invoke(hosted=True), 0)
        self.assertEqual(self.invoke("--receipt", str(self.receipt), hosted=True), 2)

    def test_waiver_is_fixed_and_signed(self):
        self.record.update(ws_fields=2)
        args = ("--receipt", str(self.receipt), "--allow-regression")
        for bad in ("0", "#00", "x", "1-2"):
            self.assertEqual(self.invoke(*args, bad, "tracked"), 2)
        for number in ("#123", "0123", "123"):
            self.assertEqual(self.invoke(*args, number, "tracked"), 0)
            card = json.loads(self.receipt.read_bytes())
            self.assertTrue(train.valid_flagship(card, self.head, "run", self.policy))
            self.assertFalse(train.valid_flagship(card, self.head, "other", self.policy))
            self.assertNotIn(self.rom, self.receipt.read_text())
            self.assertEqual(list(self.policy.read()["waivers"]), ["123"])
            expires = card["waivers"][0]["expires"]
        with patch.dict(self.record, ws_fields=1):
            self.assertEqual(self.invoke(*args, "123", "tracked"), 1)
        with patch.object(time, "time", return_value=expires):
            self.assertFalse(train.valid_flagship(card, self.head, "run", self.policy))
            for number in ("123", "#00123"):
                self.assertNotEqual(self.invoke(*args, number, "tracked"), 0)
        ledger = self.policy.read()
        ledger["waivers"]["123"]["expires"] += 86400
        self.policy.path.write_text(json.dumps(ledger))
        self.assertFalse(train.valid_flagship(card, self.head, "run", self.policy))
        self.assertEqual(self.invoke(*args, "123", "tracked"), 2)
        self.policy.path.unlink()
        self.assertEqual(self.invoke(*args, "123", "tracked"), 2)
        with self.assertRaises(FileExistsError):
            self.policy.pin("panel", "baseline")

    def test_never_waive_play_or_native(self):
        args = ("--receipt", str(self.receipt), "--allow-regression", "1", "tracked")
        for change in (dict(native_instructions=0), dict(play_native_instructions=0),
                       dict(pictures=["c" * 64] * 5), dict(hd_picture_hashes=["d" * 64] * 5),
                       dict(hd_picture_hashes=[None] * 5), dict(play_native_share=.1)):
            with patch.dict(self.record, change):
                self.assertEqual(self.invoke(*args), 1)
        for self.status in ("hang", -6, 1):
            self.assertEqual(self.invoke(*args), 1)
        self.assertFalse(self.policy.read()["waivers"])

    def test_panel_pins(self):
        args = ("--receipt", str(self.receipt))
        self.assertEqual(self.invoke(*args), 0)
        signed = json.loads(self.receipt.read_bytes())
        for change in (dict(scenes=1), dict(packs=0), dict(panel_sha256="f" * 64), dict(baseline_sha256="f" * 64)):
            fake = self.policy.sign(dict(signed, **change))
            self.assertFalse(train.valid_flagship(fake, self.head, "run", self.policy))
        with patch.dict(os.environ, FN64_FLAGSHIP_PANEL=str(self.panel)):
            self.assertEqual(self.invoke(*args), 2)
        panel = json.loads(self.panel.read_bytes())
        panel["scenes"] = {self.rom: panel["scenes"][self.rom]}
        self.panel.write_text(json.dumps(panel))
        self.assertEqual(self.invoke(*args), 2)

    def test_restack_and_watch_expiry(self):
        self.record.update(ws_fields=2)
        args = ("--receipt", str(self.receipt))
        self.assertEqual(self.invoke(*args, "--allow-regression", "123", "tracked"), 0)
        source = self.head
        self.head = "e" * 40
        self.record.update(engine_sha=self.head)
        self.policy.restack(source, self.head)
        for mode in ("train", "watch"):
            with patch.dict(os.environ, FN64_GATE_CLASS=mode):
                self.assertEqual(self.invoke(*args), 0)
                signed = json.loads(self.receipt.read_bytes())
                self.assertTrue(train.valid_flagship(signed, self.head, "run", self.policy))
                with patch.object(time, "time", return_value=signed["waivers"][0]["expires"]):
                    self.assertEqual(self.invoke(*args), 1)
                    self.assertFalse(train.valid_flagship(signed, self.head, "run", self.policy))

    def test_dependency_closure(self):
        # The light CI lane runs without Cargo. Traverse normal, optional, target
        # and build path dependencies directly, including workspace inheritance.
        workspace = tomllib.loads((gate.ROOT / "Cargo.toml").read_text())["workspace"]
        queue = [gate.ROOT / "crates/fn64-shell", gate.ROOT / "tools/k10-probe"]
        seen = set()
        while queue:
            crate = queue.pop()
            if crate in seen:
                continue
            seen.add(crate)
            path = (crate / "Cargo.toml").relative_to(gate.ROOT).as_posix()
            self.assertTrue(train.flagship_paths([path]), path)
            manifest = tomllib.loads((gate.ROOT / path).read_text())
            for block in [manifest, *manifest.get("target", {}).values()]:
                for kind in ("dependencies", "build-dependencies"):
                    for name, spec in block.get(kind, {}).items():
                        base = crate
                        if isinstance(spec, dict) and spec.get("workspace"):
                            spec = workspace["dependencies"][name]
                            base = gate.ROOT
                        if isinstance(spec, dict) and "path" in spec:
                            queue.append((base / spec["path"]).resolve())
        self.assertIn(gate.ROOT / "crates/fn64-relay-local", seen)
        for path in ("tools/corpus-reel/src/boot.rs", "scripts/build-aot-gate.sh", "scripts/flagship-card.py"):
            self.assertTrue(train.flagship_paths([path]))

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

    def engine_fixture(self):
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
        state = self.policy.read()
        self.policy = t.flagship_policy()
        self.policy.pin(state["panel_sha256"], state["baseline_sha256"])
        self.head = head
        self.record.update(engine_sha=head)
        meta = dict(head=head, steps=1, run_id="run", log=str(self.root / "pads"), holder="test")
        return t, head, tree, meta

    def test_watch_rechecks_unchanged_head_at_expiry(self):
        t, head, tree, meta = self.engine_fixture()
        self.record.update(ws_fields=2)
        self.assertEqual(self.invoke("--receipt", str(self.receipt), "--allow-regression", "123", "tracked"), 0)
        card = json.loads(self.receipt.read_bytes())
        t.record_receipt(tree, dict(meta, flagship=card))
        t.record_receipt(tree, dict(meta, flagship=card, train=True))
        monitor = watch.Watch(self.root, has_receipt=lambda tip: t.landable(tip, require_exhaustive=True))
        with (patch.object(monitor, "fetch_main", return_value=head),
              patch.object(monitor, "run_gate", return_value=(False, [], "test")) as rerun,
              patch.object(monitor, "diagnose", return_value="red"),
              patch.object(watch, "log")):
            self.assertTrue(t.train_receipt(tree, head))
            self.assertEqual(monitor.once(), "green")
            self.assertEqual(monitor.once(), "unchanged")
            rerun.assert_not_called()
            with patch.object(time, "time", return_value=card["waivers"][0]["expires"]):
                self.assertFalse(t.train_receipt(tree, head))
                self.assertEqual(monitor.once(), "red")
                rerun.assert_called_once_with(head)

    def test_real_receipt(self):
        t, head, tree, meta = self.engine_fixture()
        with self.assertRaises(SystemExit):
            t.record_receipt(tree, meta)
        (t.train_receipts / tree).touch()
        self.assertFalse(t.train_receipt(tree, head))
        self.assertIsNone(t.landable(head))
        self.assertEqual(self.invoke("--receipt", str(self.receipt)), 0)
        meta["flagship"] = json.loads(self.receipt.read_bytes())
        for change in (dict(scenes=1), dict(panel_sha256="a" * 64), dict(baseline_sha256="f" * 64)):
            bad = self.policy.sign(dict(meta["flagship"], **change))
            with self.assertRaises(SystemExit):
                t.record_receipt(tree, dict(meta, flagship=bad))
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
