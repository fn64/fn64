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
REAL_SUBPROCESS_RUN = subprocess.run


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
        self.assertEqual(self.invoke("--write-baseline", "--bootstrap"), 0)

    def simulate(self, cmd, **kwargs):
        if cmd[0] == "git":
            return REAL_SUBPROCESS_RUN(cmd, **kwargs)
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

    def test_watch_rechecks_unchanged_head_at_hd_picture_change_expiry(self):
        t, head, tree, meta = self.engine_fixture()
        orig_simulate = self.simulate

        def hd_upgrade_sim(cmd, **kwargs):
            res = orig_simulate(cmd, **kwargs)
            if cmd[1] == "--flagship":
                rep = json.loads(cmd[5].read_text())
                if len(cmd) == 7:
                    rep["hd_picture_hashes"] = ["e" * 64] * 5
                elif gate.digest(cmd[2]) == self.rom:
                    rep["hd_picture_hashes"] = ["d" * 64] * 5
                cmd[5].write_text(json.dumps(rep))
            return res

        with patch.object(self, "simulate", hd_upgrade_sim):
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-hd-picture-change", "1478", "widescreen"),
                0,
            )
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
            self.assertEqual(monitor.state()["waiver_expiry"], card["hd_picture_changes"][0]["expires"])
            self.assertEqual(monitor.once(), "unchanged")
            rerun.assert_not_called()
            with patch.object(time, "time", return_value=card["hd_picture_changes"][0]["expires"]):
                self.assertFalse(t.train_receipt(tree, head))
                self.assertEqual(monitor.once(), "red")
                rerun.assert_called_once_with(head)

    def test_watch_rechecks_unchanged_head_at_simulation_picture_change_expiry(self):
        t, head, tree, meta = self.engine_fixture()
        orig_simulate = self.simulate

        def sim_timing_fix(cmd, **kwargs):
            res = orig_simulate(cmd, **kwargs)
            if cmd[1] == "--flagship" and gate.digest(cmd[2]) == self.rom:
                rep = json.loads(cmd[5].read_text())
                rep["pictures"] = ["c" * 64] * 5
                rep["hd_picture_hashes"] = (["e" * 64] * 5) if len(cmd) == 7 else (["d" * 64] * 5)
                cmd[5].write_text(json.dumps(rep))
            return res

        with patch.object(self, "simulate", sim_timing_fix):
            self.assertEqual(
                self.invoke(
                    "--receipt", str(self.receipt),
                    "--allow-simulation-picture-change", "1518", "AI IRQ timing",
                ),
                0,
            )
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
            self.assertEqual(monitor.state()["waiver_expiry"], card["simulation_picture_changes"][0]["expires"])
            self.assertEqual(monitor.once(), "unchanged")
            rerun.assert_not_called()
            with patch.object(time, "time", return_value=card["simulation_picture_changes"][0]["expires"]):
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

    def test_build_identity_binds_artifacts_and_shard_backend(self):
        work = self.root / "build-id"
        sysroot = work / "sysroot"
        (sysroot / "bin").mkdir(parents=True)
        (sysroot / "bin" / "rustc").write_bytes(b"rustc-v1")
        libdir = work / "libdir"
        libdir.mkdir()
        (libdir / "libstd.rlib").write_bytes(b"std-v1")
        tools_bin = work / "tools-bin"
        tools_bin.mkdir()
        for tool in ("clang", "cc", "ld"):
            p = tools_bin / tool
            p.write_bytes(f"{tool}-v1".encode())
            p.chmod(0o755)
        sdk = work / "sdk"
        (sdk / "System/Library/CoreServices").mkdir(parents=True)
        (sdk / "SDKSettings.json").write_text('{"Version":"15.0"}')
        (sdk / "System/Library/CoreServices/SystemVersion.plist").write_text("15.0")
        binary = work / "fn64-discover"
        binary.write_bytes(b"discover-v1")
        artifact = work / "libk10.rlib"
        artifact.write_bytes(b"k10-artifact-v1")
        link_dir = work / "native-links"
        link_dir.mkdir()
        linked_lib = link_dir / "libhelper.a"
        linked_lib.write_bytes(b"helper-v1")
        host_jsonl = work / "host.jsonl"
        host_jsonl.write_text("\n".join([
            json.dumps({
                "reason": "compiler-artifact",
                "package_id": "fn64-k10-probe 0.1.0",
                "features": ["default"],
                "profile": {"opt_level": "3"},
                "filenames": [str(artifact)],
            }),
            json.dumps({
                "reason": "build-script-executed",
                "linked_paths": [f"native={link_dir}"],
            }),
        ]) + "\n")

        def fake_query(cmd, **kwargs):
            if cmd == ("rustc", "--print", "sysroot"):
                return str(sysroot) + "\n"
            if cmd == ("rustc", "--print", "target-libdir"):
                return str(libdir) + "\n"
            if cmd == ("rustc", "-vV"):
                return "rustc 1.100.0\n"
            if cmd[:2] == ("xcrun", "--find"):
                return str(tools_bin / cmd[2]) + "\n"
            if cmd == ("xcrun", "--show-sdk-path"):
                return str(sdk) + "\n"
            raise AssertionError(f"unexpected query: {cmd}")

        base_env = {"PATH": str(tools_bin)}
        with (patch.dict(os.environ, base_env, clear=True),
              patch.object(subprocess, "check_output", side_effect=fake_query)):
            id1 = gate.build_identity(binary, host_jsonl)
            self.assertTrue(gate.hex_id(id1, 64))
            self.assertEqual(gate.build_identity(binary, host_jsonl), id1)

            # Mutating one compiler artifact MUST change the digest.
            artifact.write_bytes(b"k10-artifact-v2-mutated")
            id_art = gate.build_identity(binary, host_jsonl)
            self.assertNotEqual(id_art, id1)
            artifact.write_bytes(b"k10-artifact-v1")
            self.assertEqual(gate.build_identity(binary, host_jsonl), id1)

            # Mutating one linked native archive MUST change the digest.
            linked_lib.write_bytes(b"helper-v2-mutated")
            self.assertNotEqual(gate.build_identity(binary, host_jsonl), id1)
            linked_lib.write_bytes(b"helper-v1")

        # Changing FN64_SHARD_BACKEND MUST change the digest.
        with (patch.dict(os.environ, {**base_env, "FN64_SHARD_BACKEND": "c"}, clear=True),
              patch.object(subprocess, "check_output", side_effect=fake_query)):
            id_c = gate.build_identity(binary, host_jsonl)
        with (patch.dict(os.environ, {**base_env, "FN64_SHARD_BACKEND": "rust"}, clear=True),
              patch.object(subprocess, "check_output", side_effect=fake_query)):
            id_rust = gate.build_identity(binary, host_jsonl)
        self.assertEqual(len({id1, id_c, id_rust}), 3)

        # PGO flags disable driver cache reuse.
        with (patch.dict(os.environ, {**base_env, "RUSTFLAGS": "-Cprofile-use=/tmp/pgo"}, clear=True),
              patch.object(subprocess, "check_output", side_effect=fake_query)):
            self.assertIsNone(gate.build_identity(binary, host_jsonl))

    def test_pack_must_change_4x_picture_and_cannot_be_waived(self):
        orig_simulate = self.simulate

        def same_hd_pack(cmd, **kwargs):
            res = orig_simulate(cmd, **kwargs)
            if cmd[1] == "--flagship" and len(cmd) == 7:
                rep = json.loads(cmd[5].read_text())
                rep["pack_overrides"] = 5
                rep["hd_picture_hashes"] = list(self.record["hd_picture_hashes"])
                cmd[5].write_text(json.dumps(rep))
            return res

        with patch.object(self, "simulate", same_hd_pack):
            self.assertEqual(self.invoke(), 1)
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-regression", "123", "tracked"),
                1,
            )
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-hd-picture-change", "123", "tracked"),
                1,
            )
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-simulation-picture-change", "123", "tracked"),
                1,
            )
        self.assertFalse(self.policy.read()["waivers"])
        self.assertFalse(self.policy.read().get("hd_picture_changes"))
        self.assertFalse(self.policy.read().get("simulation_picture_changes"))

    def test_allow_hd_picture_change_grants_only_4x_hd_pictures(self):
        # Unsigned run refuses --allow-hd-picture-change.
        self.assertEqual(self.invoke("--allow-hd-picture-change", "1478", "widescreen"), 2)

        orig_simulate = self.simulate

        def hd_upgrade_sim(cmd, **kwargs):
            res = orig_simulate(cmd, **kwargs)
            if cmd[1] == "--flagship":
                rep = json.loads(cmd[5].read_text())
                if len(cmd) == 7:
                    rep["hd_picture_hashes"] = ["e" * 64] * 5
                elif gate.digest(cmd[2]) == self.rom:
                    rep["hd_picture_hashes"] = ["d" * 64] * 5
                cmd[5].write_text(json.dumps(rep))
            return res

        args = ("--receipt", str(self.receipt), "--allow-hd-picture-change")
        with patch.object(self, "simulate", hd_upgrade_sim):
            # Without the grant, 4x HD picture change fails.
            self.assertEqual(self.invoke("--receipt", str(self.receipt)), 1)
            # --allow-regression cannot waive 4x HD picture changes.
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-regression", "1478", "widescreen"),
                1,
            )
            # Invalid card numbers or blank reasons fail with exit 2.
            self.assertEqual(self.invoke(*args, "0", "widescreen"), 2)
            self.assertEqual(self.invoke(*args, "1478", "   "), 2)
            # Valid grant admits ONLY the exact observed 4x HD picture hashes.
            self.assertEqual(self.invoke(*args, "#1478", "widescreen skyboxes"), 0)
            card = json.loads(self.receipt.read_bytes())
            self.assertTrue(train.valid_flagship(card, self.head, "run", self.policy))
            self.assertEqual(len(card["hd_picture_changes"]), 1)
            self.assertEqual(card["hd_picture_changes"][0]["card"], "1478")
            self.assertEqual(card["waivers"], [])
            expected_hashes = {
                "scene 1 HD picture mismatch": ["d" * 64] * 5,
                "scene 1 + pack HD picture mismatch": ["e" * 64] * 5,
            }
            self.assertEqual(card["hd_picture_hashes"], expected_hashes)
            self.assertEqual(card["hd_picture_changes"][0]["hd_picture_hashes"], expected_hashes)
            # Tampered MAC or mismatched receipt hashes must fail validation.
            self.assertFalse(train.valid_flagship(dict(card, mac="0" * 64), self.head, "run", self.policy))
            bad_hash_receipt = self.policy.sign(dict(
                card,
                hd_picture_hashes={**expected_hashes, "scene 1 HD picture mismatch": ["7" * 64] * 5},
            ))
            self.assertFalse(train.valid_flagship(bad_hash_receipt, self.head, "run", self.policy))
            # Restack producing the SAME approved HD hashes passes; expiry revokes it.
            source = self.head
            self.head = "f" * 40
            self.record.update(engine_sha=self.head)
            self.policy.restack(source, self.head)
            self.assertEqual(self.invoke("--receipt", str(self.receipt)), 0)
            restacked = json.loads(self.receipt.read_bytes())
            self.assertTrue(train.valid_flagship(restacked, self.head, "run", self.policy))
            with patch.object(time, "time", return_value=card["hd_picture_changes"][0]["expires"]):
                self.assertEqual(self.invoke("--receipt", str(self.receipt)), 1)
                self.assertFalse(train.valid_flagship(restacked, self.head, "run", self.policy))

        # Restack/descendant changing an approved scene's 4x HD hash to a DIFFERENT unapproved
        # hash (`7...` instead of `d...`) MUST FAIL loudly even within 7 days!
        def drifted_hd_sim(cmd, **kwargs):
            res = orig_simulate(cmd, **kwargs)
            if cmd[1] == "--flagship":
                rep = json.loads(cmd[5].read_text())
                if len(cmd) == 7:
                    rep["hd_picture_hashes"] = ["e" * 64] * 5
                elif gate.digest(cmd[2]) == self.rom:
                    rep["hd_picture_hashes"] = ["7" * 64] * 5
                cmd[5].write_text(json.dumps(rep))
            return res

        with patch.object(self, "simulate", drifted_hd_sim):
            self.assertEqual(self.invoke("--receipt", str(self.receipt)), 1)
            self.assertEqual(self.invoke(*args, "1478", "widescreen skyboxes"), 1)

        with patch.object(self, "simulate", hd_upgrade_sim):
            # Expanding to an ungranted scene under the same card MUST fail.
            self.head = source
            self.record.update(engine_sha=self.head)
            with patch.dict(self.record, hd_picture_hashes=["9" * 64] * 5):
                self.assertEqual(self.invoke(*args, "1478", "widescreen skyboxes"), 1)

            # NEVER waives 1x picture mismatch, native drop, missing HD, crash, or unwaived metrics.
            for bad in (
                dict(pictures=["c" * 64] * 5),
                dict(native_instructions=0),
                dict(play_native_share=0.1),
                dict(hd_picture_hashes=[None] * 5),
                dict(ws_fields=2),
            ):
                with self.subTest(bad=bad), patch.dict(self.record, bad):
                    self.assertEqual(self.invoke(*args, "1479", "cannot waive"), 1)
            for self.status in ("hang", -6, 1):
                self.assertEqual(self.invoke(*args, "1479", "cannot waive"), 1)
            self.status = 0
            self.assertNotIn("1479", self.policy.read().get("hd_picture_changes", {}))

            # Combined --allow-hd-picture-change + --allow-regression admits both classes when both authorized.
            with patch.dict(self.record, ws_fields=2):
                self.assertEqual(
                    self.invoke(
                        "--receipt", str(self.receipt),
                        "--allow-hd-picture-change", "1478", "widescreen skyboxes",
                        "--allow-regression", "1480", "tracked ws metric",
                    ),
                    0,
                )
                both = json.loads(self.receipt.read_bytes())
                self.assertTrue(train.valid_flagship(both, self.head, "run", self.policy))

    def test_allow_simulation_picture_change_grants_pinned_1x_and_4x_pictures(self):
        # Unsigned run and --write-baseline refuse --allow-simulation-picture-change.
        self.assertEqual(self.invoke("--allow-simulation-picture-change", "1518", "AI IRQ timing"), 2)
        self.assertEqual(
            self.invoke("--write-baseline", "--advance", "bad", "--allow-simulation-picture-change", "1518", "AI IRQ timing"),
            2,
        )

        orig_simulate = self.simulate
        scene2_rom = gate.digest(self.root / "fixture-0")

        def sim_change(cmd, **kwargs):
            res = orig_simulate(cmd, **kwargs)
            if cmd[1] == "--flagship" and gate.digest(cmd[2]) == self.rom:
                rep = json.loads(cmd[5].read_text())
                rep["pictures"] = ["c" * 64] * 5
                rep["hd_picture_hashes"] = (["e" * 64] * 5) if len(cmd) == 7 else (["d" * 64] * 5)
                cmd[5].write_text(json.dumps(rep))
            return res

        args = ("--receipt", str(self.receipt), "--allow-simulation-picture-change")
        with patch.object(self, "simulate", sim_change):
            # Unsigned run with picture mismatch MUST fail (exit 1).
            self.assertEqual(self.invoke(), 1)
            # Without the grant, 1x+4x simulation picture change fails.
            self.assertEqual(self.invoke("--receipt", str(self.receipt)), 1)
            # --allow-regression and --allow-hd-picture-change MUST STILL reject 1x picture changes.
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-regression", "1518", "AI IRQ timing"),
                1,
            )
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-hd-picture-change", "1518", "AI IRQ timing"),
                1,
            )
            self.assertFalse(self.policy.read().get("hd_picture_changes"))
            # Invalid card numbers or blank reasons fail with exit 2.
            for bad_card in ("0", "#00", "x", "1-2"):
                self.assertEqual(self.invoke(*args, bad_card, "AI IRQ timing"), 2)
            self.assertEqual(self.invoke(*args, "1518", "   "), 2)
            # Valid grant admits ONLY the exact observed 1x + 4x hashes per changed scene (stock & pack).
            self.assertEqual(self.invoke(*args, "#1518", "AI IRQ timing"), 0)
            card = json.loads(self.receipt.read_bytes())
            self.assertTrue(train.valid_flagship(card, self.head, "run", self.policy))
            self.assertEqual(len(card["simulation_picture_changes"]), 1)
            self.assertEqual(card["simulation_picture_changes"][0]["card"], "1518")
            self.assertEqual(card["simulation_picture_changes"][0]["kind"], "simulation_picture_change")
            self.assertEqual(card["waivers"], [])
            self.assertNotIn("hd_picture_changes", card)
            expected_hashes = {
                "scene 1": {
                    "picture_hashes": ["c" * 64] * 5,
                    "hd_picture_hashes": ["d" * 64] * 5,
                },
                "scene 1 + pack": {
                    "picture_hashes": ["c" * 64] * 5,
                    "hd_picture_hashes": ["e" * 64] * 5,
                },
            }
            self.assertEqual(card["simulation_picture_hashes"], expected_hashes)
            self.assertEqual(card["simulation_picture_changes"][0]["simulation_picture_hashes"], expected_hashes)
            # Conflicting reason for the same card number is refused (exit 2).
            self.assertEqual(self.invoke(*args, "1518", "different reason"), 2)
            # Tampered MAC or mutated 1x/4x hashes in receipt must fail validation.
            self.assertFalse(train.valid_flagship(dict(card, mac="0" * 64), self.head, "run", self.policy))
            bad_1x_receipt = self.policy.sign(dict(
                card,
                simulation_picture_hashes={
                    **expected_hashes,
                    "scene 1": {"picture_hashes": ["9" * 64] * 5, "hd_picture_hashes": ["d" * 64] * 5},
                },
            ))
            self.assertFalse(train.valid_flagship(bad_1x_receipt, self.head, "run", self.policy))
            bad_4x_receipt = self.policy.sign(dict(
                card,
                simulation_picture_hashes={
                    **expected_hashes,
                    "scene 1": {"picture_hashes": ["c" * 64] * 5, "hd_picture_hashes": ["7" * 64] * 5},
                },
            ))
            self.assertFalse(train.valid_flagship(bad_4x_receipt, self.head, "run", self.policy))
            # Restack producing the SAME approved 1x + 4x hashes passes in train/watch; expiry revokes it.
            source = self.head
            self.head = "f" * 40
            self.record.update(engine_sha=self.head)
            self.policy.restack(source, self.head)
            for mode in ("train", "watch"):
                with patch.dict(os.environ, FN64_GATE_CLASS=mode):
                    self.assertEqual(self.invoke("--receipt", str(self.receipt)), 0)
                    restacked = json.loads(self.receipt.read_bytes())
                    self.assertTrue(train.valid_flagship(restacked, self.head, "run", self.policy))
            with patch.object(time, "time", return_value=card["simulation_picture_changes"][0]["expires"]):
                self.assertEqual(self.invoke("--receipt", str(self.receipt)), 1)
                self.assertFalse(train.valid_flagship(restacked, self.head, "run", self.policy))

        # Mutated 1x hash, mutated 4x stock hash, mutated 4x pack hash, or unexpected 4x revert on a
        # descendant MUST ALL FAIL loudly even within 7 days!
        for label, stock_1x, stock_4x, pack_1x, pack_4x in (
            ("drifted_1x_stock", ["9" * 64] * 5, ["d" * 64] * 5, ["c" * 64] * 5, ["e" * 64] * 5),
            ("drifted_4x_stock", ["c" * 64] * 5, ["7" * 64] * 5, ["c" * 64] * 5, ["e" * 64] * 5),
            ("drifted_1x_pack", ["c" * 64] * 5, ["d" * 64] * 5, ["9" * 64] * 5, ["e" * 64] * 5),
            ("drifted_4x_pack", ["c" * 64] * 5, ["d" * 64] * 5, ["c" * 64] * 5, ["7" * 64] * 5),
            ("reverted_4x_stock", ["c" * 64] * 5, ["a" * 64] * 5, ["c" * 64] * 5, ["e" * 64] * 5),
        ):
            def drifted_sim(cmd, s1=stock_1x, s4=stock_4x, p1=pack_1x, p4=pack_4x, **kwargs):
                res = orig_simulate(cmd, **kwargs)
                if cmd[1] == "--flagship" and gate.digest(cmd[2]) == self.rom:
                    rep = json.loads(cmd[5].read_text())
                    rep["pictures"] = list(p1 if len(cmd) == 7 else s1)
                    rep["hd_picture_hashes"] = list(p4 if len(cmd) == 7 else s4)
                    cmd[5].write_text(json.dumps(rep))
                return res

            with self.subTest(drift=label), patch.object(self, "simulate", drifted_sim):
                self.assertEqual(self.invoke("--receipt", str(self.receipt)), 1)
                self.assertEqual(self.invoke(*args, "1518", "AI IRQ timing"), 1)

        with patch.object(self, "simulate", sim_change):
            # Expanding to an ungranted scene under the same card MUST fail.
            self.head = source
            self.record.update(engine_sha=self.head)
            with patch.dict(self.record, pictures=["8" * 64] * 5):
                self.assertEqual(self.invoke(*args, "1518", "AI IRQ timing"), 1)

            # NEVER waives real failures: native/play share, zero native, missing HD, new refusals,
            # HD/WS drops, HD/SD switches, unwaived host-cost regressions, crashes, hangs, or 0 pictures!
            for bad in (
                dict(native_instructions=0),
                dict(play_native_instructions=0),
                dict(non_idle_native_share=0.1),
                dict(play_native_share=0.1),
                dict(hd_picture_hashes=[None] * 5),
                dict(refusal_reasons={"draw": 1}),
                dict(hd_fields=4),
                dict(ws_fields=2),
                dict(hd_sd_switches=1),
                dict(instructions_per_field=102.01),
            ):
                with self.subTest(bad=bad), patch.dict(self.record, bad):
                    self.assertEqual(self.invoke(*args, "1519", "cannot waive"), 1)
            with patch.dict(self.record, pictures=[]):
                self.assertEqual(self.invoke(*args, "1519", "zero pictures"), 3)
            for self.status in ("hang", -6, 1):
                self.assertEqual(self.invoke(*args, "1519", "cannot waive"), 1)
            self.status = 0
            self.assertNotIn("1519", self.policy.read().get("simulation_picture_changes", {}))

            # Combined --allow-simulation-picture-change + --allow-regression admits both classes.
            with patch.dict(self.record, instructions_per_field=105):
                self.assertEqual(
                    self.invoke(
                        "--receipt", str(self.receipt),
                        "--allow-simulation-picture-change", "1518", "AI IRQ timing",
                        "--allow-regression", "1520", "tracked host cost",
                    ),
                    0,
                )
                both = json.loads(self.receipt.read_bytes())
                self.assertTrue(train.valid_flagship(both, self.head, "run", self.policy))
                self.assertEqual(both["waivers"][0]["card"], "1520")
                self.assertEqual(both["simulation_picture_changes"][0]["card"], "1518")

        # Mixed run: Scene 1 (1x+4x) AND Scene 2 (4x-only):
        # (1) On a head without an active simulation grant for Scene 1, --allow-hd-picture-change
        #     alone fails AND writes ZERO stray hd_picture_changes grants.
        # (2) When Scene 1 has active simulation grant 1518 and Scene 2 gets an HD grant,
        #     a stacked tip passes with NO --allow-* flags and carries both grant classes cleanly.
        def mixed_sim(cmd, **kwargs):
            res = sim_change(cmd, **kwargs)
            if cmd[1] == "--flagship" and gate.digest(cmd[2]) == scene2_rom:
                rep = json.loads(cmd[5].read_text())
                rep["hd_picture_hashes"] = ["6" * 64] * 5
                cmd[5].write_text(json.dumps(rep))
            return res

        with patch.object(self, "simulate", mixed_sim):
            self.head = "9" * 40
            self.record.update(engine_sha=self.head)
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-hd-picture-change", "1521", "stray"),
                1,
            )
            self.assertNotIn("1521", self.policy.read().get("hd_picture_changes", {}))
            self.head = source
            self.record.update(engine_sha=self.head)
            self.assertEqual(
                self.invoke(
                    "--receipt", str(self.receipt),
                    "--allow-hd-picture-change", "1522", "scene 2 4x",
                ),
                0,
            )
            stacked = json.loads(self.receipt.read_bytes())
            self.assertTrue(train.valid_flagship(stacked, self.head, "run", self.policy))
            self.assertEqual(stacked["hd_picture_changes"][0]["card"], "1522")
            self.assertEqual(stacked["simulation_picture_changes"][0]["card"], "1518")
            # Subsequent run with NO --allow-* flags reuses both active grants cleanly.
            self.assertEqual(self.invoke("--receipt", str(self.receipt)), 0)
            reused = json.loads(self.receipt.read_bytes())
            self.assertTrue(train.valid_flagship(reused, self.head, "run", self.policy))

    def test_failed_receipt_publication_never_persists_grants(self):
        orig_simulate = self.simulate

        def sim_change(cmd, **kwargs):
            res = orig_simulate(cmd, **kwargs)
            if cmd[1] == "--flagship" and gate.digest(cmd[2]) == self.rom:
                rep = json.loads(cmd[5].read_text())
                rep["pictures"] = ["c" * 64] * 5
                rep["hd_picture_hashes"] = (["e" * 64] * 5) if len(cmd) == 7 else (["d" * 64] * 5)
                cmd[5].write_text(json.dumps(rep))
            return res

        before_state = self.policy.read()
        with patch.object(self, "simulate", sim_change), patch.dict(self.record, ws_fields=2):
            # 1. Missing FN64_GATE_RUN_ID fails with exit 2 and leaves ledger untouched.
            with (patch.dict(os.environ, GITHUB_ACTIONS="false", FN64_GATE_RUN_ID=""),
                  patch.object(sys, "platform", "darwin"),
                  patch.object(gate, "build", return_value="fixture"),
                  patch.object(gate, "build_identity", return_value="fixture"),
                  patch.object(subprocess, "check_output", side_effect=[self.head, b""]),
                  patch.object(subprocess, "run", side_effect=self.simulate),
                  contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO())):
                rc = gate.main([
                    "--panel", str(self.panel),
                    "--receipt", str(self.receipt),
                    "--allow-simulation-picture-change", "1530", "AI IRQ timing",
                    "--allow-regression", "1531", "tracked ws",
                ])
            self.assertEqual(rc, 2)
            self.assertEqual(self.policy.read(), before_state)

            # 2. Receipt-write OSError (target path is a directory) fails with exit 2 and leaves ledger untouched.
            bad_receipt = self.root / "receipt-dir"
            bad_receipt.mkdir()
            self.assertEqual(
                self.invoke(
                    "--receipt", str(bad_receipt),
                    "--allow-simulation-picture-change", "1530", "AI IRQ timing",
                    "--allow-regression", "1531", "tracked ws",
                ),
                2,
            )
            self.assertEqual(self.policy.read(), before_state)

    def test_overlapping_simulation_grants_select_only_matching_hash_and_expiry(self):
        orig_simulate = self.simulate

        def make_sim(pic_hex, stock_hd_hex, pack_hd_hex):
            def _sim(cmd, **kwargs):
                res = orig_simulate(cmd, **kwargs)
                if cmd[1] == "--flagship" and gate.digest(cmd[2]) == self.rom:
                    rep = json.loads(cmd[5].read_text())
                    rep["pictures"] = [pic_hex * 64] * 5
                    rep["hd_picture_hashes"] = ([pack_hd_hex * 64] * 5) if len(cmd) == 7 else ([stock_hd_hex * 64] * 5)
                    cmd[5].write_text(json.dumps(rep))
                return res
            return _sim

        t0 = int(time.time())
        with patch.object(time, "time", return_value=t0), patch.object(self, "simulate", make_sim("c", "d", "e")):
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-simulation-picture-change", "1540", "first timing"),
                0,
            )
        card1 = json.loads(self.receipt.read_bytes())
        self.assertEqual([g["card"] for g in card1["simulation_picture_changes"]], ["1540"])
        exp1 = card1["simulation_picture_changes"][0]["expires"]

        # Issue a second overlapping grant on the same scene for a DIFFERENT hash pair at t0 + 3600.
        with patch.object(time, "time", return_value=t0 + 3600), patch.object(self, "simulate", make_sim("8", "9", "7")):
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-simulation-picture-change", "1541", "second timing"),
                0,
            )
        card2 = json.loads(self.receipt.read_bytes())
        # Must include ONLY matching grant 1541 (never mismatched 1540) and carry 1541's later expiry.
        self.assertEqual([g["card"] for g in card2["simulation_picture_changes"]], ["1541"])
        exp2 = card2["simulation_picture_changes"][0]["expires"]
        self.assertEqual(exp2, exp1 + 3600)
        with patch.object(time, "time", return_value=t0 + 3600):
            self.assertTrue(train.valid_flagship(card2, self.head, "run", self.policy))
            # Forcing both overlapping grants into one receipt MUST fail validation.
            conflicting = self.policy.sign(dict(
                card2,
                simulation_picture_changes=[card1["simulation_picture_changes"][0], card2["simulation_picture_changes"][0]],
            ))
            self.assertFalse(train.valid_flagship(conflicting, self.head, "run", self.policy))
        # After exp1 passes (while exp2 is still active), card2 remains valid and card1 expires!
        with patch.object(time, "time", return_value=exp1):
            self.assertFalse(train.valid_flagship(card1, self.head, "run", self.policy))
            self.assertTrue(train.valid_flagship(card2, self.head, "run", self.policy))

    def test_mixed_replay_routes_hd_conflict_to_exact_simulation_grant(self):
        # Reproduces the R2 cross-scene HD-conflict replay bug:
        # - Older HD grant 1560 covers {scene 2 HD: 4..., scene 3 HD: 5...}
        # - Newer HD grant 1561 covers {scene 3 HD: 6...}
        # - Active simulation grant 1562 covers {scene 2: (base 1x, 4...)}
        # Replaying {scene 2 HD: 4..., scene 3 HD: 6...} with no --allow-* flags must route
        # scene 2 to simulation grant 1562 and scene 3 to HD grant 1561 and pass valid_flagship.
        orig_simulate = self.simulate
        scene2_rom = gate.digest(self.root / "fixture-0")
        scene3_rom = gate.digest(self.root / "fixture-1")

        def make_hd_sim(s2_hex=None, s3_hex=None):
            def _sim(cmd, **kwargs):
                res = orig_simulate(cmd, **kwargs)
                if cmd[1] == "--flagship":
                    rom_sha = gate.digest(cmd[2])
                    rep = json.loads(cmd[5].read_text())
                    if s2_hex and rom_sha == scene2_rom:
                        rep["hd_picture_hashes"] = [s2_hex * 64] * 5
                    elif s3_hex and rom_sha == scene3_rom:
                        rep["hd_picture_hashes"] = [s3_hex * 64] * 5
                    cmd[5].write_text(json.dumps(rep))
                return res
            return _sim

        with patch.object(self, "simulate", make_hd_sim(s2_hex="4")):
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-simulation-picture-change", "1562", "scene 2 sim"),
                0,
            )
        self.assertIn("1562", self.policy.read()["simulation_picture_changes"])
        with patch.object(self, "simulate", make_hd_sim(s2_hex="4", s3_hex="5")):
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-hd-picture-change", "1560", "old pair"),
                0,
            )
        with patch.object(self, "simulate", make_hd_sim(s3_hex="6")):
            self.assertEqual(
                self.invoke("--receipt", str(self.receipt), "--allow-hd-picture-change", "1561", "new scene 3"),
                0,
            )
        with patch.object(self, "simulate", make_hd_sim(s2_hex="4", s3_hex="6")):
            self.assertEqual(self.invoke("--receipt", str(self.receipt)), 0)
            replayed = json.loads(self.receipt.read_bytes())
            self.assertTrue(train.valid_flagship(replayed, self.head, "run", self.policy))
            self.assertEqual([g["card"] for g in replayed["hd_picture_changes"]], ["1561"])
            self.assertEqual([g["card"] for g in replayed["simulation_picture_changes"]], ["1562"])

    def test_concurrent_baseline_advance_blocks_stale_grant_authorization(self):
        # Concurrency interleaving closed: Thread 1 reads baseline A before scene execution;
        # Thread 2 advances `.flagship.json` to baseline B while scenes execute; Thread 1
        # then calls authorize_all() under lock and must reject with PolicyMismatch (exit 3)
        # without persisting any grant stamped with baseline B.
        t, head, _tree, _meta = self.engine_fixture()
        subprocess.check_call(["git", "update-ref", train.MAIN_REF, head], cwd=self.root)
        state0 = self.policy.read()
        measured = threading.Barrier(2, timeout=5)
        advanced = threading.Barrier(2, timeout=5)
        orig_simulate = self.simulate
        signaled = {"done": False}
        adv_err = []

        def sim_with_barrier(cmd, **kwargs):
            res = orig_simulate(cmd, **kwargs)
            if cmd[1] == "--flagship" and gate.digest(cmd[2]) == self.rom:
                rep = json.loads(cmd[5].read_text())
                rep["pictures"] = ["c" * 64] * 5
                rep["hd_picture_hashes"] = (["e" * 64] * 5) if len(cmd) == 7 else (["d" * 64] * 5)
                cmd[5].write_text(json.dumps(rep))
                if len(cmd) == 6 and not signaled["done"]:
                    signaled["done"] = True
                    measured.wait()
                    advanced.wait()
            return res

        def advance_worker():
            try:
                measured.wait()
                self.policy.pin(state0["panel_sha256"], "9" * 64, head=head, reason="concurrent advance")
            except BaseException as exc:
                adv_err.append(exc)
            finally:
                advanced.wait()

        worker = threading.Thread(target=advance_worker)
        worker.start()
        try:
            with patch.object(self, "simulate", sim_with_barrier):
                rc = self.invoke(
                    "--receipt", str(self.receipt),
                    "--allow-simulation-picture-change", "1550", "stale baseline grant",
                )
        finally:
            worker.join(timeout=5)
        self.assertEqual(adv_err, [])
        self.assertEqual(rc, 3)
        self.assertFalse(self.receipt.exists())
        self.assertFalse(self.policy.read().get("simulation_picture_changes"))

    def test_pre_push_flagship_check_blocks_expired_waiver_before_push(self):
        # Removing Train.land()'s final pre-push flagship guard would let this push
        # advance origin/main after the waiver expires between gated() and push().
        work = self.root / "pre-push-repo"
        bare = self.root / "pre-push-origin.git"
        git_env = {
            **os.environ,
            "GIT_AUTHOR_NAME": "Test",
            "GIT_AUTHOR_EMAIL": "t@example.invalid",
            "GIT_COMMITTER_NAME": "Test",
            "GIT_COMMITTER_EMAIL": "t@example.invalid",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_CONFIG_NOSYSTEM": "1",
        }

        def git(cwd, *args):
            return subprocess.check_output(["git", *args], cwd=cwd, env=git_env, text=True).strip()

        git(self.root, "init", "-q", "--bare", "-b", "main", str(bare))
        git(self.root, "clone", "-q", str(bare), str(work))
        (work / "README.md").write_text("base\n")
        git(work, "add", ".")
        git(work, "commit", "-qm", "base")
        git(work, "push", "-q", "origin", "main")
        base_main = git(work, "rev-parse", "origin/main")

        code = work / "crates/fn64-audio/src/lib.rs"
        code.parent.mkdir(parents=True)
        code.write_text("pub fn x() {}\n")
        git(work, "add", "crates")
        git(work, "commit", "-qm", "engine change")
        head = git(work, "rev-parse", "HEAD")
        tree = git(work, "rev-parse", "HEAD^{tree}")

        t = train.Train(work, gate="true")
        state = self.policy.read()
        self.policy = t.flagship_policy()
        self.policy.pin(state["panel_sha256"], state["baseline_sha256"])
        self.head = head
        self.record.update(engine_sha=head, ws_fields=2)
        self.assertEqual(
            self.invoke("--receipt", str(self.receipt), "--allow-regression", "999", "expiring waiver"),
            0,
        )
        card = json.loads(self.receipt.read_bytes())
        expires = card["waivers"][0]["expires"]
        log_file = self.root / "gate.log"
        log_file.write_text("ok\n")
        meta = dict(head=head, steps=1, run_id="run", log=str(log_file), holder="test", flagship=card)
        t.record_receipt(tree, meta)
        key = t.enqueue("test", head, os.getpid())
        entries, ejected = t.claim(key)
        self.assertEqual(len(entries), 1)

        # Advance time to waiver expiry immediately after gated() succeeds, right before push().
        now = [expires - 10]
        orig_gated = t.gated

        def expire_after_gate(tip, receipts=True):
            ok = orig_gated(tip, receipts=receipts)
            now[0] = expires
            return ok

        with (patch.object(train.time, "time", side_effect=lambda: now[0]),
              patch.object(t, "gated", side_effect=expire_after_gate),
              patch.object(t, "push", wraps=t.push) as push_spy):
            with self.assertRaisesRegex(RuntimeError, "missing or expired flagship evidence at push"):
                t.land(entries, ejected)
            push_spy.assert_not_called()
        self.assertEqual(git(work, "rev-parse", "refs/remotes/origin/main"), base_main)
        self.assertEqual(git(bare, "rev-parse", "refs/heads/main"), base_main)

    def test_write_baseline_advance_requires_origin_main_and_audits(self):
        t, head, _tree, _meta = self.engine_fixture()
        # Start from a fresh policy/baseline directory bound to the real git repo in self.root.
        fresh = self.root / "fresh-panel"
        fresh.mkdir()
        (fresh / "private-input").write_bytes(b"fixture")
        (fresh / "pads").write_text(json.dumps([[1, 0, 0]] * 5))
        s = dict(rom="private-input", script="pads", pins=[1, 2, 3, 4, 5])
        scenes = {self.rom: dict(s, pack="private-input")}
        for i in range(5):
            path = fresh / f"fixture-{i}"
            path.write_text(str(i))
            scenes[gate.digest(path)] = dict(s, rom=path.name)
        self.panel = fresh / "panel.json"
        self.panel.write_text(json.dumps(dict(schema="fn64.flagship.v1", scenes=scenes)))
        policy_dir = fresh / "policy-state"
        policy_dir.mkdir()
        self.policy = train.FlagshipPolicy(policy_dir, self.root, t.receipt_key())
        self.enterContext(patch.object(gate, "CANONICAL", self.panel))

        # 1. Initial bootstrap on an unmerged branch commit fails without --bootstrap.
        self.assertEqual(self.invoke("--write-baseline"), 2)
        self.assertFalse((fresh / "baseline.json").exists())
        # Initial bootstrap succeeds with --bootstrap when absent and logs an audit entry.
        self.assertEqual(self.invoke("--write-baseline", "--bootstrap"), 0)
        self.assertTrue((fresh / "baseline.json").is_file())
        first_sha = gate.digest(fresh / "baseline.json")

        # 2. Once pinned: bare --write-baseline, --bootstrap, and --advance off origin/main ALL fail.
        self.assertEqual(self.invoke("--write-baseline"), 2)
        self.assertEqual(self.invoke("--write-baseline", "--bootstrap"), 2)
        self.assertEqual(self.invoke("--write-baseline", "--advance", "unmerged branch"), 2)
        self.assertEqual(self.invoke("--write-baseline", "--advance", "   "), 2)
        # Even archiving baseline.json cannot bypass origin/main reachability once policy is pinned.
        saved_baseline = (fresh / "baseline.json").read_bytes()
        (fresh / "baseline.json").unlink()
        self.assertEqual(self.invoke("--write-baseline", "--bootstrap"), 2)
        self.assertEqual(self.invoke("--write-baseline", "--advance", "still unmerged"), 2)
        (fresh / "baseline.json").write_bytes(saved_baseline)

        # 3. Advance origin/main to include HEAD; dirty checkout and bare --write-baseline
        # (even if baseline.json was deleted externally while policy is pinned) still fail.
        subprocess.check_call(["git", "update-ref", train.MAIN_REF, head], cwd=self.root)
        saved_baseline = (fresh / "baseline.json").read_bytes()
        (fresh / "baseline.json").unlink()
        self.assertEqual(self.invoke("--write-baseline"), 2)
        self.assertFalse((fresh / "baseline.json").exists())
        (fresh / "baseline.json").write_bytes(saved_baseline)
        with (patch.dict(os.environ, GITHUB_ACTIONS="false", FN64_GATE_RUN_ID="run"),
              patch.object(sys, "platform", "darwin"),
              patch.object(subprocess, "check_output", side_effect=[head, b" M dirty.rs\n"]),
              contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO())):
            self.assertEqual(
                gate.main(["--panel", str(self.panel), "--write-baseline", "--advance", "dirty"]),
                3,
            )

        # 4. Clean commit reachable from origin/main advances baseline, archives prior copy,
        # retires prior-baseline simulation-picture-change grants, and audits.
        orig_simulate = self.simulate

        def sim_prior_grant(cmd, **kwargs):
            res = orig_simulate(cmd, **kwargs)
            if cmd[1] == "--flagship" and gate.digest(cmd[2]) == self.rom:
                rep = json.loads(cmd[5].read_text())
                rep["pictures"] = ["c" * 64] * 5
                rep["hd_picture_hashes"] = (["e" * 64] * 5) if len(cmd) == 7 else (["d" * 64] * 5)
                cmd[5].write_text(json.dumps(rep))
            return res

        with patch.object(self, "simulate", sim_prior_grant):
            self.assertEqual(
                self.invoke(
                    "--receipt", str(self.receipt),
                    "--allow-simulation-picture-change", "1518", "AI IRQ timing",
                ),
                0,
            )
        prior_receipt = json.loads(self.receipt.read_bytes())
        self.assertTrue(train.valid_flagship(prior_receipt, self.head, "run", self.policy))
        self.assertEqual(len(list(self.policy.active_simulation_picture_changes(self.policy.read(), self.head))), 1)

        self.record.update(hd_picture_hashes=["f" * 64] * 5)
        self.assertEqual(self.invoke("--write-baseline", "--advance", "advance for #1518"), 0)
        new_sha = gate.digest(fresh / "baseline.json")
        self.assertNotEqual(new_sha, first_sha)
        # Advancing baseline automatically retires prior simulation-picture-change grants.
        self.assertFalse(train.valid_flagship(prior_receipt, self.head, "run", self.policy))
        self.assertEqual(list(self.policy.active_simulation_picture_changes(self.policy.read(), self.head)), [])
        with patch.object(self, "simulate", sim_prior_grant):
            self.assertEqual(self.invoke("--receipt", str(self.receipt)), 1)
            self.assertEqual(
                self.invoke(
                    "--receipt", str(self.receipt),
                    "--allow-simulation-picture-change", "1518", "AI IRQ timing",
                ),
                2,
            )
        archives = list((fresh / "baseline-archive").glob("baseline-*.json"))
        self.assertEqual(len(archives), 1)
        self.assertEqual(gate.digest(archives[0]), first_sha)
        updates = [json.loads(line) for line in (fresh / "baseline-updates.jsonl").read_text().splitlines() if line.strip()]
        self.assertEqual([u["action"] for u in updates], ["bootstrap", "advance"])
        self.assertEqual(updates[1]["previous_baseline_sha256"], first_sha)
        self.assertEqual(updates[1]["baseline_sha256"], new_sha)
        self.assertEqual(updates[1]["archived_baseline"], archives[0].name)
        self.assertEqual(updates[1]["reason"], "advance for #1518")
        self.assertTrue(updates[1]["on_origin_main"])
        policy_audit = [json.loads(line) for line in self.policy.audit_path.read_text().splitlines() if line.strip()]
        self.assertEqual([r["action"] for r in policy_audit], ["bootstrap", "advance"])
        self.assertTrue(all(self.policy.authentic(r) for r in policy_audit))

    def test_build_dynamic_only_builds_k10_probe(self):
        scratch = self.root / "build-dyn"
        scratch.mkdir()
        seen_cmds = []

        def fake_run(cmd, stdout=None, **kwargs):
            seen_cmds.append(cmd)
            if "--k10" in cmd:
                stdout.write((json.dumps({
                    "reason": "compiler-artifact",
                    "target": {"name": "fn64-k10-probe"},
                    "executable": "/tmp/fake-k10-probe",
                }) + "\n").encode())
            return subprocess.CompletedProcess(cmd, 0)

        with patch.object(subprocess, "run", side_effect=fake_run):
            binary = gate.build(scratch, engine_mode="dynamic")
        self.assertEqual(binary, "/tmp/fake-k10-probe")
        self.assertEqual(len(seen_cmds), 1)
        self.assertIn("--k10", seen_cmds[0])
        self.assertFalse((scratch / "discover.jsonl").exists())

    def test_dynamic_mode_fails_fast_until_k10_probe_seam_lands(self):
        self.assertFalse(gate.DYNAMIC_PROBE_FLAGSHIP_SUPPORTED)
        for hosted in ("false", "true"):
            with (self.subTest(hosted=hosted),
                  patch.dict(os.environ, GITHUB_ACTIONS=hosted),
                  patch.object(gate, "build", side_effect=AssertionError("must fail before building")),
                  patch.object(subprocess, "run", side_effect=AssertionError("must fail before running")),
                  contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO())):
                rc = gate.main(["--panel", str(self.panel), "--engine-mode", "dynamic"])
            self.assertEqual(rc, 2)

    def test_dynamic_mode_runs_single_probe_without_aot_build_and_enforces_pins_and_receipts(self):
        # Cross-mode check first (with dynamic readiness enabled): running --engine-mode dynamic
        # against the existing native baseline MUST fail with exit 3 (Invalid).
        with patch.object(gate, "DYNAMIC_PROBE_FLAGSHIP_SUPPORTED", True):
            self.assertEqual(self.invoke("--engine-mode", "dynamic"), 3)

        # Native mode preserves legacy unstamped reports while rejecting contradictory lane stamps.
        for bad_native in (dict(engine_mode="dynamic"), dict(execution_lane="dynamic"), dict(execution_lane=None)):
            with self.subTest(bad_native=bad_native), patch.dict(self.record, bad_native):
                self.assertEqual(self.invoke(), 3)

        # Fresh dynamic-mode panel + policy + dynamic baseline bootstrap.
        dyn_dir = self.root / "dyn-panel"
        dyn_dir.mkdir()
        (dyn_dir / "private-input").write_bytes(b"fixture")
        (dyn_dir / "pads").write_text(json.dumps([[1, 0, 0]] * 5))
        s = dict(rom="private-input", script="pads", pins=[1, 2, 3, 4, 5])
        scenes = {self.rom: dict(s, pack="private-input")}
        for i in range(5):
            path = dyn_dir / f"fixture-{i}"
            path.write_text(str(i))
            scenes[gate.digest(path)] = dict(s, rom=path.name)
        dyn_panel = dyn_dir / "panel.json"
        dyn_panel.write_text(json.dumps(dict(schema="fn64.flagship.v1", scenes=scenes)))
        dyn_policy_dir = dyn_dir / "policy"
        dyn_policy_dir.mkdir()
        dyn_policy = train.FlagshipPolicy(dyn_policy_dir, dyn_dir, b"fixture")
        dyn_receipt = dyn_dir / "receipt.json"
        dyn_record = dict(
            self.record,
            engine_mode="dynamic",
            execution_lane="dynamic",
            native_instructions=0,
            non_idle_native_share=0.0,
            play_native_instructions=0,
            play_native_share=0.0,
        )
        seen_cmds = []

        def dyn_sim(cmd, **kwargs):
            if cmd[0] == "git":
                return REAL_SUBPROCESS_RUN(cmd, **kwargs)
            seen_cmds.append(cmd)
            self.assertNotEqual(cmd[1], "build-aot-probe", "dynamic mode must never run per-ROM AOT builds")
            self.assertEqual(cmd[0], "k10-probe-bin")
            self.assertEqual(cmd[1], "--flagship")
            rec = dict(dyn_record, rom_sha256=gate.digest(cmd[2]))
            if len(cmd) == 7:
                rec.update(pack_overrides=1, hd_picture_hashes=["b" * 64] * 5)
            cmd[5].write_text(json.dumps(rec))
            cmd[5].with_suffix(".png").write_bytes(b"fixture")
            return subprocess.CompletedProcess(cmd, self.status)

        def invoke_dyn(*args):
            with (patch.object(gate, "DYNAMIC_PROBE_FLAGSHIP_SUPPORTED", True),
                  patch.object(gate, "policy_for_checkout", side_effect=lambda: dyn_policy),
                  patch.object(gate, "CANONICAL", dyn_panel),
                  patch.dict(os.environ, GITHUB_ACTIONS="false", FN64_GATE_RUN_ID="run", FN64_FLAGSHIP_PANEL=""),
                  patch.object(sys, "platform", "darwin"),
                  patch.object(gate, "build", return_value="k10-probe-bin") as build_mock,
                  patch.object(gate, "build_identity", side_effect=AssertionError("dynamic mode should not hash native build_identity")),
                  patch.object(subprocess, "check_output", side_effect=[self.head, b""]),
                  patch.object(subprocess, "run", side_effect=dyn_sim),
                  contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO())):
                rc = gate.main(["--panel", str(dyn_panel), *args])
            return rc, build_mock

        rc_boot, build_mock = invoke_dyn("--engine-mode", "dynamic", "--write-baseline", "--bootstrap")
        self.assertEqual(rc_boot, 0)
        build_mock.assert_called_once()
        self.assertEqual(build_mock.call_args.kwargs.get("engine_mode"), "dynamic")
        self.assertEqual(len(seen_cmds), 7)  # 6 stock scenes + 1 pack scene, zero build-aot-probe
        base_doc = json.loads((dyn_dir / "baseline.json").read_bytes())
        self.assertEqual(base_doc["engine_mode"], "dynamic")

        # Clean dynamic receipt passes valid_flagship with native_instructions == 0 / play_native_share == 0.
        rc_ok, _ = invoke_dyn("--engine-mode", "dynamic", "--receipt", str(dyn_receipt))
        self.assertEqual(rc_ok, 0)
        card = json.loads(dyn_receipt.read_bytes())
        self.assertEqual(card["engine_mode"], "dynamic")
        self.assertTrue(train.valid_flagship(card, self.head, "run", dyn_policy))

        # Running --engine-mode native against the dynamic baseline MUST fail with exit 3.
        with (patch.object(gate, "policy_for_checkout", side_effect=lambda: dyn_policy),
              patch.object(gate, "CANONICAL", dyn_panel),
              patch.dict(os.environ, GITHUB_ACTIONS="false", FN64_GATE_RUN_ID="run", FN64_FLAGSHIP_PANEL=""),
              patch.object(sys, "platform", "darwin"),
              contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO())):
            self.assertEqual(gate.main(["--panel", str(dyn_panel), "--engine-mode", "native"]), 3)

        # Dynamic mode STILL fails loudly on every 1x/4x pin, HD/WS, switch, refusal, and host-cost regression.
        for change in (
            dict(pictures=["c" * 64] + dyn_record["pictures"][1:]),
            dict(hd_picture_hashes=["d" * 64] * 5),
            dict(hd_picture_hashes=[None] * 5),
            dict(ws_fields=0),
            dict(hd_fields=4),
            dict(refusal_reasons={"draw": 1}),
            dict(hd_sd_switches=1),
            dict(instructions_per_field=102.01),
        ):
            with self.subTest(dyn_regression=change), patch.dict(dyn_record, change):
                rc_reg, _ = invoke_dyn("--engine-mode", "dynamic")
                self.assertEqual(rc_reg, 1)

        # Non-zero native execution, missing dynamic producer stamps, or contradictory lane stamps
        # MUST fail as Invalid (exit 3, unwaivable).
        for bad in (
            dict(native_instructions=10),
            dict(play_native_instructions=5),
            dict(play_native_share=0.1),
            dict(engine_mode="native"),
            dict(execution_lane="native-overlays"),
            dict(execution_lane=None),
        ):
            with self.subTest(dyn_invalid=bad), patch.dict(dyn_record, bad):
                rc_inv, _ = invoke_dyn("--engine-mode", "dynamic", "--receipt", str(dyn_receipt), "--allow-regression", "999", "no")
                self.assertEqual(rc_inv, 3)
        for missing_key in ("engine_mode", "execution_lane"):
            with self.subTest(dyn_missing=missing_key):
                saved = dyn_record.pop(missing_key)
                try:
                    rc_miss, _ = invoke_dyn("--engine-mode", "dynamic")
                    self.assertEqual(rc_miss, 3)
                finally:
                    dyn_record[missing_key] = saved

        # Signed --allow-simulation-picture-change works cleanly in dynamic mode too.
        with patch.dict(dyn_record, pictures=["c" * 64] * 5, hd_picture_hashes=["d" * 64] * 5):
            rc_sim, _ = invoke_dyn(
                "--engine-mode", "dynamic", "--receipt", str(dyn_receipt),
                "--allow-simulation-picture-change", "1526", "dynamic timing",
            )
            self.assertEqual(rc_sim, 0)
            sim_card = json.loads(dyn_receipt.read_bytes())
            self.assertTrue(train.valid_flagship(sim_card, self.head, "run", dyn_policy))


if __name__ == "__main__":
    unittest.main()
