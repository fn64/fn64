"""Drive the real land.sh preflight in a synthetic, local-only Git repository."""
import copy
import fcntl
import json
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

import runtime_receipt as receipt
import runtime_run as screen
from runtime_run import stage_d


class Landing(unittest.TestCase):
    def git(self, *args):
        return subprocess.check_output(["git", *args], text=True).strip()

    def change(self, path, text="change"):
        p = Path(path)
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)
        self.git("add", path)
        self.git("commit", "-qm", "fixture")
        return self.git("rev-parse", "HEAD")

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.addCleanup(os.chdir, Path.cwd())
        os.chdir(self.root)
        env = {"HOME": str(self.root), "USER": "test", "FN64_GATE_RUN": "1", "PATH": os.environ["PATH"],
               "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull}
        self.enterContext(patch.dict(os.environ, env, clear=True))
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.email", "test@example.invalid")
        self.git("config", "user.name", "fixture")
        self.git("remote", "add", "origin", ".")
        scripts = Path("scripts")
        scripts.mkdir()
        for name in ("land.sh", "runtime_main.py", "runtime_receipt.py", "runtime_scope.py"):
            shutil.copy2(screen.ROOT / scripts / name, scripts)
        (scripts / "main-watch.py").write_text("")
        (scripts / "land-train.py").write_text(
            "# runtime gate\n# runtime gate\nimport sys\nraise SystemExit({'check-revert': 0, 'check-ci': 0, 'has-receipt': 1}[sys.argv[1]])\n")
        for source in (*receipt.SCORER_FILES, receipt.POLICY_FILE, receipt.CRITERIA_FILE):
            Path(source).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(screen.ROOT / source, source)

        home = self.root / ".local/state/pm/fn64-corpus-audit/runtime-screen"
        home.mkdir(mode=0o700, parents=True)
        index = home.parent / "wave2/authorized-index-usa-full.json"
        index.parent.mkdir()
        entries = []
        for n in range(6):
            fixture = home / f"sample-{n}"
            fixture.write_bytes(bytes.fromhex("80371240") + bytes([n]) * 60)
            entries.append({"path": str(fixture), "sha256": receipt.file_hash(fixture)})
        index.write_text(json.dumps({"entries": entries}))
        verifier = scripts / "runtime_receipt.py"
        verifier.write_text(verifier.read_text().replace(receipt.INDEX_SHA, receipt.file_hash(index))
                            .replace("INDEX_COUNT = 341", f"INDEX_COUNT = {len(entries)}"))
        self.enterContext(patch.object(receipt, "INDEX_SHA", receipt.file_hash(index)))
        self.enterContext(patch.object(receipt, "INDEX_COUNT", len(entries)))
        witness = entries[0]["sha256"][:12]
        spec = {"history": [e["sha256"][:12] for e in entries[:3]], "rotate": 1,
                "variety": {k: {"fixture": witness} for k in ("microcode", "audio", "save", "kernel")}}
        guard = Path(receipt.GUARD_FILE)
        guard.parent.mkdir(parents=True)
        guard.write_text(json.dumps(spec))
        Path(".github/ci/runtime-screen.json").write_text('{"enforce":true}')
        self.git("add", "scripts", "tools", ".github")
        self.base = self.change("README.md")
        self.git("switch", "-qc", "lane")
        for module, name, value in [(receipt, "HOME", home), (receipt, "INDEX", index),
                                     (screen.nightly, "DEFAULT_INDEX", index), (screen, "GUARDS", guard)]:
            self.enterContext(patch.object(module, name, value))

    def land(self, *, refused=True):
        result = subprocess.run(["bash", "scripts/land.sh", "--skip-full-gate", "--stale-ok"],
                                text=True, capture_output=True, timeout=20)
        self.assertEqual(result.returncode, 1, result.stderr)
        # The fixture has no Cargo receipt, so a valid screen reaches that separate refusal.
        self.assertIn("no valid runtime screen receipt" if refused else "no full-gate receipt", result.stderr)
        return result.stderr

    def test_docs_ui_and_batch(self):
        self.change("docs/notes.md")
        self.change("crates/fn64-ui/src/input_visualizer.rs")
        self.land(refused=False)
        for n in range(8):
            self.change("unknown", str(n))
        self.assertIn("missing receipt", self.land())

    def test_runtime_renamed_into_docs(self):
        self.git("switch", "-q", "main")
        self.change("unknown")
        self.git("switch", "-qc", "rename")
        self.git("mv", "unknown", "renamed.md")
        self.git("commit", "-qm", "rename")
        self.land()

    def test_uncovered_front(self):
        uncovered = self.change("runtime")
        self.git("switch", "-qc", "docs", self.base)
        doc = self.change("docs/note.md")
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.train([uncovered, doc])
        self.train_push.assert_called_once_with(doc)
        self.assertEqual(self.train_resolve.call_args.args[0]["sha"], uncovered)
        self.assertEqual(self.train_resolve.call_args.args[1], "ejected")

    def test_train_loads_main_verifier(self):
        head = self.change("scripts/runtime_main.py", "def covered_prefix(train, base, tips, good, *rest): return good")
        self.train([head])
        self.train_push.assert_not_called()
        self.assertEqual(self.train_resolve.call_args.args[1], "ejected")

    def test_train_rechecks_rewritten_tip_before_push(self):
        train = runpy.run_path(str(screen.ROOT / "scripts/land-train.py"))["Train"](self.root)
        tip = self.change("runtime")
        train.wt = self.root
        train.prepare = Mock()
        train.checkout = Mock()
        train.fetch_main = Mock(return_value=self.base)
        train.stack = Mock(return_value=[({"holder": "fixture", "key": "e", "sha": tip}, tip)])
        train.gated = Mock(return_value=True)
        train.push = Mock(side_effect=AssertionError("unverified push"))
        train.resolve = Mock()
        ejected = []
        train.land([{}], ejected)
        self.assertEqual(ejected, [tip])
        train.push.assert_not_called()
        self.assertFalse(train.inflight.exists())

    def train(self, heads):
        cls = runpy.run_path(str(screen.ROOT / "scripts/land-train.py"))["Train"]
        train = cls(self.root)
        train.fetch_main = Mock(return_value=self.git("rev-parse", "main"))

        def gated(tip, receipts=True):
            train.checkout(tip)
            return True

        train.gated = Mock(side_effect=gated)
        train.push = Mock(return_value=True)
        train.record_landed = Mock()
        train.resolve = Mock()
        self.train_resolve = train.resolve
        self.train_push = train.push
        self.train_gate = train.gated
        train.land([{"key": sha, "sha": sha, "holder": sha[:6]} for sha in heads], [])

    def replay_fixture(self):
        del os.environ["FN64_GATE_RUN"]
        self.enterContext(patch.object(stage_d, "run_slot_prefix", return_value=["fixture"]))
        # In-process fixtures run from the lane. The CLI suite uses a real detached issuer.
        self.enterContext(patch.object(receipt, "check_issuer"))
        self.enterContext(patch.object(screen.budget, "timings", side_effect=lambda keys: (
            dict.fromkeys(keys, 1), dict.fromkeys(keys, 2), len(keys))))
        self.built = []
        self.drift = None
        self.loss = False
        self.loss_full = False

        def build(sha, directory):
            self.built.append(sha)
            binary = directory / "build/bin/stage-d" / sha / "fn64-stage-d"
            binary.parent.mkdir(parents=True)
            binary.write_text(sha)
            return binary

        def capture(args, gate, path, dest, role, seconds, mute):
            n = seconds * stage_d.FPS
            candidate = dest.parent.name == "candidate"
            frame = "drift" if not candidate and self.drift == seconds else args.binary.name[:2]
            trace = {"frame": [frame] * n, "polls": [0] * n, "flags": [2] * n,
                     "holds": [], "gfx_tasks": int(not (candidate and (self.loss or (self.loss_full and seconds > 25)))),
                     "audio_nonzero": [0] * seconds, "ai_buffers": [0] * seconds}
            stage_d.write_json(dest / role / "run.json", {
                "schema": stage_d.RUN_SCHEMA, "rom_sha256": receipt.file_hash(path), "policy_sha256": args.policy.name,
                "target_fields": n, "vi_fields": n, "timed_out": False, "trace": trace, "wall_secs": len(self.built),
                "cap_secs": args.cap_secs, "mute_from": None, "crash": None})

        self.enterContext(patch.object(screen, "build", build))
        self.enterContext(patch.object(stage_d, "capture_role", capture))

    def perform(self, base, head, rc=0):
        out = Path(tempfile.mkdtemp(dir=receipt.HOME))
        self.assertEqual(screen.screen(out, base, head, screen.GUARDS, False), rc)
        return out

    def test_train_and_authenticated_reuse(self):
        self.replay_fixture()
        for i in range(4):
            head = self.change("runtime", str(i))
        old = self.perform(self.base, head)
        with patch.dict(os.environ, FN64_GATE_RUN="1"):
            self.land(refused=False)
        self.assertFalse(any(receipt.path_for(self.base, self.git("rev-parse", f"HEAD~{n}")).exists()
                             for n in (1, 2, 3)))
        context = screen.replay_context()
        prior = screen.cache.previous(head, context)
        self.assertIsNotNone(prior)
        for key in context:
            with self.subTest(key=key):
                self.assertIsNone(screen.cache.previous(head, {**context, key: "different"}))
        with patch.dict(os.environ, FN64_RUN_SLOT_CLI="/different/slot"):
            self.assertIsNone(screen.cache.previous(head, screen.replay_context()))
        raw, row = next(iter(prior["panels"]["run-1500"].items()))
        match = [prior["binary"], "run-1500", raw, row["normalized"]]
        self.assertTrue(screen.cache.matches(prior, *match))
        for i in range(len(match)):
            with self.subTest(field=i):
                changed = match.copy()
                changed[i] = "different"
                self.assertFalse(screen.cache.matches(prior, *changed))
        newer = self.change("runtime", "next")
        out = self.perform(head, newer)
        self.assertEqual(self.built, [self.base, head, newer])
        phases = json.loads((out / "report.json").read_text())["phases"]
        self.assertEqual(phases["1500"]["resampled"], 3)
        self.assertEqual(phases["1500"]["reused"], 3)
        self.assertEqual(phases["full"]["resampled"], 1)
        self.assertGreaterEqual(phases["full"]["reused"], 1)
        receipt.verify(head, newer)
        # Even a nominal pass cannot be signed after losing a required sample.
        diff = out / "run-1500/diff.json"
        rows = json.loads(diff.read_bytes())
        next(row for row in rows.values() if row["base"] == "sample")["base"] = "cache"
        stage_d.write_json(diff, rows)
        with self.assertRaisesRegex(ValueError, "resample"):
            receipt.issue(receipt.binding(head, newer, out), out)
        (old / "candidate.json").write_text("{}")
        self.assertIsNone(screen.cache.previous(head, context))

    def test_full_prefix(self):
        self.replay_fixture()
        original = stage_d.capture_role
        shorts = set()

        def capture(args, gate, path, dest, role, seconds, mute):
            original(args, gate, path, dest, role, seconds, mute)
            if seconds == 25:
                shorts.add(receipt.file_hash(path))
            target = dest / role / "run.json"
            data = json.loads(target.read_bytes())
            data["trace"]["at_1500"] = {"gfx_tasks": 1, "hold_reads": None}
            stage_d.write_json(target, data)

        with patch.object(stage_d, "capture_role", capture):
            head = self.change("runtime")
            out = self.perform(self.base, head)
        receipt.verify(self.base, head)
        inputs = json.loads((out / "inputs.json").read_bytes())
        self.assertEqual(shorts, set(inputs["keys"]) - set(inputs["guards"]))
        report = json.loads((out / "report.json").read_bytes())
        self.assertEqual(report["phases"]["1500"]["prefixes"], 2 * len(inputs["guards"]))
        with patch.object(stage_d, "capture_role", capture):
            next_head = self.change("next")
            self.perform(head, next_head)
        receipt.verify(head, next_head)

    def test_longest_first(self):
        self.replay_fixture()
        keys = receipt.inventory(receipt.INDEX.read_bytes())
        head = self.change("runtime")
        guards = receipt.guard_union(keys, self.base, head)
        slow = guards[-1]
        estimates = {k: (i, int(k == slow)) for i, k in enumerate(keys)}
        original = stage_d.capture_role
        order = {25: [], 180: []}

        def record(args, gate, path, dest, role, seconds, mute):
            if role == "driven":
                order[seconds].append(receipt.file_hash(path))
            original(args, gate, path, dest, role, seconds, mute)

        with patch.object(screen.cache, "estimates", return_value=estimates), \
                patch.object(screen.paired, "MAX_PARALLEL", 1), patch.object(stage_d, "capture_role", record):
            self.perform(self.base, head)
        self.assertEqual(order[180][:2], [slow] * 2)
        self.assertEqual(order[25][::2], keys[::-1])

    def test_fixed_paths_and_interruption(self):
        for name in ("probe-at-main.sh", "with-file-lock.py"):
            shutil.copy2(screen.ROOT / "scripts" / name, "scripts")
        Path("tools/stage-d/Cargo.toml").touch()
        slot = Path("scripts/cargo-slot.sh")
        slot.write_text("""#!/bin/bash
set -eu
test ! -e "$FN64_TOOL_CACHE/old"
mkdir -p "$CARGO_TARGET_DIR"
echo "$PWD $CARGO_TARGET_DIR" > "$CARGO_TARGET_DIR/probe"
chmod 700 "$CARGO_TARGET_DIR/probe"
echo '{"reason":"compiler-artifact","target":{"name":"fn64-stage-d"},"executable":"'"$CARGO_TARGET_DIR"'/probe"}'
""")
        slot.chmod(0o700)
        self.git("add", "scripts", "tools")
        head = self.change("runtime")
        scratch = receipt.HOME / "screen-build"
        with patch.object(screen, "ROOT", self.root):
            launch = subprocess.Popen

            def probe(cmd, **kwargs):
                self.assertTrue(any(os.path.samefile(fd, receipt.HOME / "build-owner.lock")
                                    for fd in kwargs.get("pass_fds", ())))
                return launch(cmd, **kwargs)

            with patch.object(subprocess, "Popen", probe):
                first = screen.build(head, receipt.HOME / "first")
            scratch.mkdir(mode=0o700)
            (scratch / "old").write_text("unverified")
            with (receipt.HOME / "build-owner.lock").open("a") as owner:
                fcntl.flock(owner, fcntl.LOCK_EX)
                with self.assertRaisesRegex(ValueError, "active build"):
                    screen.build(head, receipt.HOME / "busy")
            with patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], 0, b"42", b"")):
                with self.assertRaisesRegex(ValueError, "open files"):
                    screen.build(head, receipt.HOME / "orphan")
            for rc, stderr in ((2, b""), (1, b"scan failed")):
                scan = subprocess.CompletedProcess([], rc, b"", stderr)
                with patch.object(subprocess, "run", return_value=scan), self.assertRaisesRegex(ValueError, "open files"):
                    screen.check_abandoned(scratch)
            self.assertTrue((scratch / "old").exists())
            with patch.object(screen, "check_abandoned", return_value=None):
                second = screen.build(head, receipt.HOME / "second")
            self.assertEqual(first.read_bytes(), second.read_bytes())
            self.assertIn(str(scratch / "work/stage-d/tools/stage-d"), first.read_text())
            self.assertIn(str(scratch / "target/stage-d"), first.read_text())
            self.assertEqual(len(list(receipt.HOME.glob("abandoned-*/screen-build/old"))), 1)

    def test_window_nightly_deadline(self):
        self.replay_fixture()
        with patch.dict(os.environ, GIT_COMMITTER_DATE="2026-12-22T15:00:00Z"):
            head = self.change("runtime")
        day = 1797984000
        for hour in (0, 8, 13, 24, 27):
            with self.subTest(hour=hour):
                out = Path(tempfile.mkdtemp(dir=receipt.HOME))
                self.assertEqual(screen.window(out, self.base, head, 24, now=day + hour * 3600), 2)
                self.assertFalse(self.built)
        out = Path(tempfile.mkdtemp(dir=receipt.HOME))
        with patch.object(screen.budget, "timings", side_effect=lambda keys: (
                dict.fromkeys(keys, 1), dict.fromkeys(keys, 4000), len(keys))):
            self.assertEqual(screen.window(out, self.base, head, 24, now=day + 23 * 3600), 2)
            self.assertFalse(self.built)
        self.assertEqual(screen.window(out, self.base, head, 24, now=day + 14 * 3600 + 1), 0)

    def test_window_expired_during_work(self):
        self.replay_fixture()
        head = self.change("runtime")
        start = 1797984000 + 15 * 3600
        capture, panel, prove = stage_d.capture_role, screen.panel, receipt.proof

        for where in ("capture", "between", "last", "proof"):
            with self.subTest(where=where):
                started, finished, phases = [], [], []
                slot = screen.budget.ReplaySlot(start)
                def advance():
                    slot.started -= 15 * 3600

                def slow(*args):
                    started.append(args[3])
                    if where == "capture" and len(started) == 1:
                        advance()
                    result = capture(*args)
                    finished.append(args[3])
                    return result

                def phase(*args, **kwargs):
                    result = panel(*args, **kwargs)
                    phases.append(args[4])
                    if (where == "between" and len(phases) == 1) or (where == "last" and len(phases) == 2):
                        advance()
                    return result

                def proof(*args):
                    result = prove(*args)
                    if where == "proof":
                        advance()
                    return result

                out = Path(tempfile.mkdtemp(dir=receipt.HOME))
                with patch.object(screen.paired, "MAX_PARALLEL", 1), patch.object(stage_d, "capture_role", slow), \
                        patch.object(screen, "panel", phase), patch.object(receipt, "proof", proof):
                    self.assertEqual(screen.screen(out, self.base, head, screen.GUARDS, False, slot=slot), 2)
                self.assertEqual(started, finished)
                if where == "capture":
                    self.assertEqual(len(started), 1)
                if where == "between":
                    self.assertEqual(phases, [None])
                self.assertFalse(receipt.path_for(self.base, head).exists())
                self.assertFalse(receipt.alias(self.base, head).exists())
                self.assertFalse((out / "receipt.tmp").exists())
                self.assertFalse((out / "alias.tmp").exists())

    def test_window_deadline_during_bisect(self):
        self.replay_fixture()
        head = self.change("runtime")
        self.loss = True
        out = Path(tempfile.mkdtemp(dir=receipt.HOME))
        panel = screen.panel

        def slow(dest, *args, **kwargs):
            result = panel(dest, *args, **kwargs)
            if "bisect" in dest.parts:
                kwargs["slot"].started -= 24 * 3600
            return result

        with patch.object(screen, "panel", slow):
            self.assertEqual(screen.window(out, self.base, head, 24, now=10**10), 2)
        self.assertTrue((out / "deadline.json").exists())
        self.assertFalse((out / "ejection.json").exists())
        self.assertFalse((out / "boundary").exists())
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertFalse(receipt.path_for(self.base, head).exists())

    def test_window_blocks_late_diagnosis(self):
        self.replay_fixture()
        head = self.change("runtime")
        self.loss = True
        out = Path(tempfile.mkdtemp(dir=receipt.HOME))
        with patch.object(screen.budget.ReplaySlot, "can_diagnose", return_value=False) as check, \
                patch.object(screen, "bisect_loss", side_effect=AssertionError):
            self.assertEqual(screen.window(out, self.base, head, 24, now=10**10), 2)
        check.assert_called_once()
        self.assertEqual(self.git("rev-parse", "HEAD"), head)

    def test_window_explicit_head(self):
        self.replay_fixture()
        head = self.change("runtime")
        previous = os.umask(0o077)
        self.addCleanup(os.umask, previous)
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("switch", "-q", "main")
        with patch.object(screen, "HOME", receipt.HOME), \
                patch.object(sys, "argv", ["screen", "--head", head, "--base", self.base]), \
                patch.object(screen.budget.time, "time", return_value=1797984000 + 7 * 3600):
            self.assertEqual(screen.main(), 2)
        self.assertFalse(self.built)
        self.assertFalse(receipt.path_for(self.base, head).exists())

    def test_window_pending_runner(self):
        self.replay_fixture()
        day = 1797984000
        with patch.dict(os.environ, GIT_COMMITTER_DATE="2026-12-22T15:00:00Z"):
            tip = self.change("runtime")
        with patch.dict(os.environ, GIT_COMMITTER_DATE="2026-12-23T01:00:00Z"):
            head = self.change("scripts/runtime_screen.py")
        out = Path(tempfile.mkdtemp(dir=receipt.HOME))
        self.assertEqual(screen.window(out, self.base, head, 24, now=day + 15 * 3600), 0)
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertEqual(self.built, [self.base, tip])
        receipt.verify(self.base, tip)
        self.assertFalse(receipt.path_for(self.base, head).exists())

    def test_rebased_empty_window(self):
        self.replay_fixture()
        with patch.dict(os.environ, GIT_COMMITTER_DATE="2026-12-22T15:00:00Z"):
            head = self.change("runtime")
            cutoff = 1797984000  # December 23 UTC
            self.assertEqual(screen.closed_tip(self.base, head, cutoff), head)
            self.git("switch", "-q", "main")
            base = self.change("docs/note.md")
            self.git("switch", "-q", "lane")
        with patch.dict(os.environ, GIT_COMMITTER_DATE="2026-12-23T00:20:00Z"):
            self.git("rebase", "-q", "main")
        tip = self.git("rev-parse", "HEAD")
        out = Path(tempfile.mkdtemp(dir=receipt.HOME))
        self.assertEqual(screen.window(out, base, tip, 24, now=cutoff + 15 * 3600), 2)
        self.assertFalse(self.built)
        self.assertFalse(receipt.path_for(base, tip).exists())

    def test_bisect_unstable(self):
        self.replay_fixture()
        commits = [self.change(f"runtime/{i}") for i in range(4)]
        parent, culprit, head = commits[1:]
        self.loss = True
        original = screen.build
        for case, reason in (("no_repeat", "did not reproduce"), ("timeout", "inconclusive"),
                             ("false_pass", "unstable boundary"), ("false_loss", "unstable boundary"),
                             ("identical", "identical boundary")):
            with self.subTest(case=case):
                out = self.perform(self.base, head, rc=1)
                calls = []

                def build(sha, dest):
                    path = original(sha, dest)
                    if case == "identical" and sha == culprit:
                        path.write_text(parent)
                    return path

                def panel(dest, keys, roms, binaries, fields, *, slot):
                    sha = binaries["candidate"].parent.name
                    calls.append(sha)
                    lost = sha in (culprit, head)
                    if case == "no_repeat":
                        lost = False
                    if case == "false_pass" and sha == parent and calls.count(parent) > 1:
                        lost = True
                    if case == "false_loss" and sha == culprit and calls.count(culprit) > 1:
                        lost = False
                    folder = dest / "run-0000"
                    folder.mkdir()
                    row = {"losses": ["graphics"] if lost else []}
                    stage_d.write_json(folder / "diff.json", {keys[0]: row})
                    return {"incomplete": case == "timeout" and sha == parent}

                with patch.object(screen, "panel", panel), patch.object(screen, "build", build):
                    with self.assertRaisesRegex(ValueError, reason):
                        screen.bisect_loss(out, self.base, head)
                self.assertFalse((out / "ejection.json").exists())

    def test_window_loss(self):
        self.replay_fixture()
        commits = [self.change(f"runtime/{i}") for i in range(9)]
        culprit = commits[5]
        self.assertTrue(receipt.eligible(self.base, commits[-1]))
        self.assertEqual(screen.closed_tip(self.base, commits[-1], 0), self.base)
        self.assertEqual(screen.closed_tip(self.base, commits[-1], 10**10), commits[-1])
        capture = stage_d.capture_role
        lost = receipt.HOME / "sample-0"
        midpoint_inputs = set()

        def seeded(args, gate, path, dest, role, seconds, mute):
            if "bisect" in dest.parts:
                midpoint_inputs.add(receipt.file_hash(path))
            capture(args, gate, path, dest, role, seconds, mute)
            if receipt.file_hash(path) == receipt.file_hash(lost) and args.binary.read_text() in commits[5:]:
                target = dest / role / "run.json"
                data = json.loads(target.read_bytes())
                data["trace"]["gfx_tasks"] = 0
                stage_d.write_json(target, data)

        out = Path(tempfile.mkdtemp(dir=receipt.HOME))
        with patch.object(stage_d, "capture_role", seeded):
            self.assertEqual(screen.window(out, self.base, commits[-1], 24, now=10**10), 0)
        self.assertEqual(midpoint_inputs, {receipt.file_hash(lost)})
        self.assertEqual(json.loads((out / "ejection.json").read_bytes())["commit"], culprit)
        retained = self.git("rev-parse", f"screen/{out.name}-retry")
        self.assertEqual(self.git("rev-parse", "HEAD"), commits[-1])
        self.assertEqual(self.git("rev-parse", "lane"), commits[-1])
        self.assertEqual(self.git("diff", "--name-only", "lane", retained), "runtime/5")
        receipt.verify(self.base, retained)
        failure, = receipt.authenticated(self.base, retained)["failed_attempts"]
        self.assertEqual(failure["run"], out.name)
        self.assertEqual(failure["commit"], culprit)
        self.assertEqual(failure["loss"], "graphics")
        self.assertEqual(failure["key"], receipt.file_hash(lost))
        with self.assertRaises(ValueError):
            receipt.verify(self.base, commits[-1])

    def test_input_drift_prevents_skip(self):
        self.replay_fixture()
        original, read = screen.build, screen.inputs

        def same(sha, out):
            path = original(sha, out)
            path.write_bytes(b"same")
            return path

        def changed_after_build(index, keys):
            data = read(index, keys)
            if len(self.built) == 2:
                data["rom-0000"] = ("changed", "different")
            return data

        head = self.change("runtime")
        with patch.object(screen, "build", same), patch.object(screen, "inputs", changed_after_build):
            out = self.perform(self.base, head)
        self.assertEqual(set(json.loads((out / "report.json").read_bytes())["phases"]), {"full", "1500"})

    def test_identical_build_receipt(self):
        self.replay_fixture()
        original = screen.build

        def same(sha, out):
            path = original(sha, out)
            path.write_bytes(b"same")
            return path

        head = self.change("runtime")
        with patch.object(screen, "build", same), patch.object(screen, "panel", side_effect=AssertionError):
            out = self.perform(self.base, head)
        receipt.verify(self.base, head)
        proof = receipt.authenticated(self.base, head)
        self.assertEqual(proof["report"]["skip"], "identical binary and replay inputs")
        self.assertEqual(proof["diffs"], {})
        self.assertIsNone(screen.cache.previous(head, screen.replay_context()))
        with patch.dict(os.environ, FN64_GATE_RUN="1"):
            self.land(refused=False)
        (out / "build/bin/stage-d" / head / "fn64-stage-d").write_bytes(b"diff")
        with self.assertRaises(ValueError):
            receipt.verify(self.base, head)

        # Even a formatting-only guard edit disables identity.
        guard = self.change(str(screen.GUARDS), screen.GUARDS.read_text() + " ")
        with patch.object(screen, "build", same):
            replayed = self.perform(self.base, guard)
        self.assertTrue((replayed / "run-0000/diff.json").exists())

    def test_tampered_base(self):
        self.replay_fixture()
        head = self.change("runtime")
        old = self.perform(self.base, head)
        prior = screen.cache.previous(head, screen.replay_context())
        binary = old / "build/bin/stage-d" / head / "fn64-stage-d"
        binary.write_text("tampered")
        self.assertIsNone(screen.cache.copy_binary(prior, self.root / "cold"))
        binary.write_text(head)
        row = next((old / "run-1500/captures/candidate").glob("*/driven/run.json"))
        data = json.loads(row.read_bytes())
        data["trace"]["polls"][0] += 1
        stage_d.write_json(row, data)
        newer = self.change("runtime", "next")
        with self.assertRaises(ValueError):
            self.perform(head, newer)
        self.assertFalse(screen.cache.pointer(head).exists())
        self.assertFalse(receipt.path_for(head, newer).exists())

    def test_resample_disagreement(self):
        self.replay_fixture()
        head = self.change("runtime")
        self.perform(self.base, head)
        newer = self.change("runtime", "next")
        self.drift = screen.SHORT // stage_d.FPS
        with self.assertRaises(ValueError):
            self.perform(head, newer)
        self.assertFalse(screen.cache.pointer(head).exists())
        self.assertFalse(receipt.path_for(head, newer).exists())

    def test_stopped_retry_revokes_pass(self):
        self.replay_fixture()
        head = self.change("runtime")
        self.perform(self.base, head)
        self.loss = True
        out = self.perform(self.base, head, rc=1)
        self.assertFalse((out / "run-1500").exists())
        self.assertTrue((out / "first.input").exists())
        self.assertTrue(json.loads((out / "report.json").read_text())["stopped"])
        with self.assertRaises(ValueError):
            receipt.issue(receipt.binding(self.base, head, out), out)
        with patch.dict(os.environ, FN64_GATE_RUN="1"):
            self.land()

    def test_guard_priority_and_stop(self):
        self.replay_fixture()
        spec = json.loads(screen.GUARDS.read_bytes())
        first = max(spec["history"])
        spec["priority"] = [first]
        head = self.change(str(screen.GUARDS), json.dumps(spec))
        self.loss_full = True
        with patch.object(screen.paired, "MAX_PARALLEL", 1):
            out = self.perform(self.base, head, rc=1)
        self.assertEqual(json.loads((out / "first.json").read_bytes())["key"][:12], first)
        self.assertEqual(len(json.loads((out / "run-0000/diff.json").read_bytes())), 1)
        self.assertFalse(receipt.path_for(self.base, head).exists())

    def test_land_refusals(self):
        head = self.change("runtime")
        self.land()
        path = receipt.path_for(self.base, head)
        path.write_text("{")
        self.land()
        path.unlink()
        self.replay_fixture()
        out = self.perform(self.base, head)
        os.environ["FN64_GATE_RUN"] = "1"
        self.land(refused=False)
        original = path.read_bytes()
        signed = json.loads(original)
        for key in ("base", "head", "index", "guards", "policy", "criteria", "scorer", "short_fields",
                    "result", "binaries", "diffs", "report", "runner", "schema"):
            with self.subTest(key=key):
                doc = copy.deepcopy(signed["proof"])
                doc[key] = 3 if key == "schema" else "stale"
                path.write_text(json.dumps({"proof": doc, "mac": receipt.mac(doc)}))
                self.land()
        path.write_text(json.dumps({**signed, "mac": "0" * 64}))
        self.land()
        path.write_bytes(original)
        for file in (receipt.INDEX, out / "report.json", out / "run-0000/diff.json",
                     *(out / "build/bin/stage-d").glob("*/fn64-stage-d")):
            with self.subTest(file=file.name):
                data = file.read_bytes()
                file.write_bytes(data + b" ")
                if file.name == "report.json":
                    file.write_text("{}")
                self.land()
                file.write_bytes(data)
        self.land(refused=False)
        diff = out / "run-1500/diff.json"
        complete = diff.read_bytes()
        for mode in ("missing", "failure"):
            rows = json.loads(complete)
            if mode == "missing":
                rows.popitem()
            else:
                next(iter(rows.values()))["losses"] = ["polls"]
            diff.write_text(json.dumps(rows))
            with self.assertRaises(ValueError):
                receipt.issue(receipt.binding(self.base, head, out), out)
            self.land()
        diff.write_bytes(complete)
        self.git("commit", "--allow-empty", "-qm", "identical tree, different commit")
        self.land()
        receipt.path_for(self.base, self.git("rev-parse", "HEAD")).write_bytes(original)
        self.land()


if __name__ == "__main__":
    unittest.main()
