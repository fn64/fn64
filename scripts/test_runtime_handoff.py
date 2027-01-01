"""Run the real handoff against a local origin with synthetic captures on main."""
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time
import unittest
from unittest.mock import patch

import runtime_receipt as receipt
import runtime_run as screen
import test_runtime_approval as fixtures


# These overrides are committed only in the temporary origin. The child uses
# its normal import path, Git worktrees, verifier and publication protocol.
FIXTURE = '''
import atexit

@atexit.register
def audit():
    files = [Path(m.__file__).resolve() for m in list(sys.modules.values()) if getattr(m, "__file__", None)]
    stage_d.write_json(HOME / "imports.json", {
        "loaded": sorted(str(f.relative_to(ROOT)) for f in files if f.is_relative_to(ROOT)),
        "isolated": sys.flags.isolated, "site": "site" in sys.modules, "bytecode": sys.dont_write_bytecode,
        "private": ROOT.stat().st_mode & 0o777, "head": commit("HEAD"),
    })

class SyntheticSlot(budget.ReplaySlot):
    def __init__(self, now=None):
        super().__init__(1797984000 + 15 * 3600)

budget.ReplaySlot = SyntheticSlot
budget.timings = lambda keys: (dict.fromkeys(keys, 1), dict.fromkeys(keys, 2), len(keys))
stage_d.run_slot_prefix = lambda: ["fixture"]
stage_d.STOP_GRACE_SECS = .25

paired.MAX_PARALLEL = 1
real_build = build

def build(sha, out):
    if (HOME / "stop-build").exists():
        return real_build(sha, out)
    binary = out / "build/bin/stage-d" / sha / "fn64-stage-d"
    binary.parent.mkdir(parents=True)
    binary.write_text(git("ls-tree", "-r", "--name-only", sha).decode() + sha)
    return binary

def capture(args, gate, path, dest, role, seconds, mute):
    files = args.binary.read_text().splitlines()
    if (HOME / "stop-capture").exists():
        os.getloadavg = lambda: (0, 0, 0)
        args.run_slot = [sys.executable, str(HOME / "pause.py")]
        return stage_d.capture(args, gate, path, dest / role, seconds, mute, False)
    if "kill" in files:
        os.kill(os.getpid(), 9)
    if "edit" in files:
        (ROOT / "scripts/runtime_budget.py").write_text("# changed mid-screen")
    n = seconds * stage_d.FPS
    stage_d.write_json(dest / role / "run.json", {
        "schema": stage_d.RUN_SCHEMA, "rom_sha256": receipt.file_hash(path), "policy_sha256": args.policy.name,
        "target_fields": n, "vi_fields": n, "timed_out": False, "cap_secs": args.cap_secs, "mute_from": None,
        "crash": None, "trace": {"frame": ["x"] * n, "polls": [0] * n, "flags": [2] * n,
        "holds": [], "gfx_tasks": int("bad" not in files), "audio_nonzero": [0] * seconds, "ai_buffers": [0] * seconds}})

stage_d.capture_role = capture
'''
RUN = "scripts/runtime_run.py"
START = "scripts/runtime_screen.py"
SHADOW = "scripts/traceback.py"
SENTINEL = 'raise AssertionError("loaded untrusted module")'
LATE = "2026-12-23T01:00:00Z"


class Handoff(fixtures.Approval):
    def setUp(self):
        super().setUp()
        del os.environ["FN64_GATE_RUN"]
        # Match FIXTURE's child override so in-process screen.replay_context() never depends on host build-slot.mjs.
        self.enterContext(patch.object(screen.stage_d, "run_slot_prefix", return_value=["fixture"]))
        os.environ["GIT_COMMITTER_DATE"] = "2026-12-22T15:00:00Z"
        self.git("switch", "-q", "main")
        self.copy_runner(screen.ROOT)
        self.git("add", "scripts", "tools")
        self.base = self.change(RUN, Path(RUN).read_text() + FIXTURE)
        self.git("switch", "-qc", "reviewed")

    def copy_runner(self, root: Path):
        loaded = fixtures.runner_modules(root)
        extra = loaded - receipt.PYTHON_RUNNER
        if extra and not fixtures.enforced(root):
            # Only the disposable issuer and its in-process verifier get the draft inventory.
            verifier = Path("scripts/runtime_receipt.py")
            update = f"PYTHON_RUNNER.update({sorted(extra)!r})\n"
            verifier.write_text(verifier.read_text().replace("PROTECTED = ", update + "PROTECTED = ", 1))
            self.enterContext(patch.object(receipt, "PYTHON_RUNNER", receipt.PYTHON_RUNNER | extra))
            self.enterContext(patch.object(receipt, "PROTECTED", receipt.PROTECTED | extra))
        for path in receipt.PROTECTED | loaded:
            if not Path(path).exists() and (root / path).is_file():
                Path(path).parent.mkdir(exist_ok=True, parents=True)
                shutil.copy2(root / path, path)

    def launch(self, *args, cwd=".", piped=False, direct=False, expect=0):
        lane = self.git("rev-parse", "HEAD")
        before = self.git("worktree", "list", "--porcelain")
        Path("README.md").write_text("local edits")
        Path("untracked").write_text("local file")
        cmd = [sys.executable, str(self.root / (RUN if direct else START))]
        data = None
        if piped:
            cmd = [sys.executable, "-I", "-S", "-"]
            data = self.git("show", f"main:{START}")
        result = subprocess.run([*cmd, *(args or ("--window-hours", "24"))], cwd=cwd,
                                input=data, capture_output=True, text=True, timeout=30)
        log = result.stdout + result.stderr
        self.assertEqual(result.returncode, expect, log[-1500:])
        self.assertEqual(self.git("rev-parse", "HEAD"), lane)
        self.assertEqual(self.git("worktree", "list", "--porcelain"), before)
        self.assertEqual(Path("README.md").read_text(), "local edits")
        self.assertEqual(Path("untracked").read_text(), "local file")
        return log

    def test_cli_starts(self):
        tip = self.change("bad")
        os.environ["GIT_COMMITTER_DATE"] = LATE
        self.change(RUN, SENTINEL)
        self.git("worktree", "add", "-q", "--detach", "other", tip)
        for cwd in (".", "scripts", "tools/stage-d", "other", "piped"):
            with self.subTest(cwd=cwd):
                log = self.launch(cwd="." if cwd == "piped" else cwd, piped=cwd == "piped", expect=1)
                self.assertIn("runtime loss", log)
                self.assertFalse(receipt.path_for(self.base, tip).exists())

    def test_cli_explicit(self):
        tip = self.change("bad")
        original = Path(RUN).read_text()
        self.change(RUN, SENTINEL)
        self.assertIn("CoS decision", self.launch("--head", "HEAD", expect=2))
        self.assertIn("runtime loss", self.launch("--head", tip, expect=1))
        self.change(RUN, original)
        self.assertIn("runtime loss", self.launch("--head", "HEAD", expect=1))

    def test_cli_suffix_files(self):
        tip = self.change("bad")
        os.environ["GIT_COMMITTER_DATE"] = LATE
        for path in ("docs/late.md", SHADOW, *receipt.SCORER_FILES, "tools/corpus-ledger/nightly.py",
                     "scripts/runtime_scope.py", "scripts/runtime_cache.py", "scripts/runtime_budget.py",
                     "scripts/runtime_main.py", receipt.GUARD_FILE, receipt.CRITERIA_FILE, "scripts/probe-at-main.sh"):
            self.change(path, SENTINEL)
        self.git("mv", RUN, "scripts/old_run.py")
        self.git("commit", "-qm", "rename")
        os.environ["GIT_COMMITTER_DATE"] = "2026-12-22T15:30:00Z"
        self.change(RUN, SENTINEL)
        self.git("update-index", "--chmod=+x", RUN)
        self.git("commit", "-qm", "mode")
        self.assertIn("runtime loss", self.launch(expect=1))
        self.assertFalse(receipt.path_for(self.base, tip).exists())

    def test_cli_cache_scope(self):
        tip = self.change("good")
        self.launch()
        doc = receipt.authenticated(self.base, tip)
        context = json.loads((receipt.HOME / doc["run"] / "candidate.json").read_bytes())["context"]
        self.assertIsNotNone(screen.cache.previous(tip, context))
        for path in sorted(receipt.PROTECTED):
            with self.subTest(path=path):
                self.git("read-tree", self.base)
                self.git("update-index", "--add", "--cacheinfo", "100644",
                         self.git("rev-parse", "HEAD:good"), path)
                changed = receipt.runner_hash(self.git("write-tree"))
                self.assertNotEqual(changed, context["runner"])
                self.assertIsNone(screen.cache.previous(tip, {**context, "runner": changed}))
        self.git("read-tree", "HEAD")
        doc["schema"] = 3
        receipt.path_for(self.base, tip).write_text(json.dumps({"proof": doc, "mac": receipt.mac(doc)}))
        with self.assertRaisesRegex(ValueError, "wrong receipt identity"):
            receipt.authenticated(self.base, tip)
        self.assertIsNone(screen.cache.previous(tip, context))

    def test_cli_issuer_location(self):
        self.change("good")
        self.git("worktree", "add", "-q", "--detach", "other", self.base)
        self.git("worktree", "add", "-q", "--detach", "issuer", "HEAD")
        with patch.object(receipt, "__file__", str(self.root / "issuer/scripts/runtime_receipt.py")):
            os.chdir("other")
            with self.assertRaisesRegex(ValueError, "unmodified main"):
                receipt.check_issuer(self.base)

    def test_cli_signed(self):
        self.change("good")
        self.change(receipt.POLICY_FILE, "invalid candidate policy")
        self.change(receipt.CRITERIA_FILE, "invalid candidate criteria")
        self.change(receipt.SCORER_FILES[0], SENTINEL)
        head = self.change(RUN, SENTINEL)
        self.sign(head)
        self.launch()
        receipt.verify(self.base, head)
        doc = receipt.authenticated(self.base, head)
        self.assertEqual(doc["runner"], receipt.runner_hash(self.base))
        self.assertNotEqual(doc["runner"], receipt.runner_hash(head))
        self.assertIsNone(screen.cache.previous(head, screen.replay_context(head)))
        bad = self.change("bad")
        self.sign(bad)
        self.assertIn("runtime loss", self.launch(expect=2))
        self.assertFalse(receipt.path_for(self.base, bad).exists())

    def test_cli_manual_when_off(self):
        self.git("switch", "-q", "main")
        self.base = self.change(".github/ci/runtime-screen.json", '{"enforce":false}')
        self.git("switch", "-qc", "manual")
        head = self.change("good")
        self.launch()
        self.assertEqual(receipt.authenticated(self.base, head)["result"], "pass")

    def test_cli_unprotected_import(self):
        self.git("switch", "-q", "main")
        self.base = self.change("scripts/paired.py", Path(receipt.SCORER_FILES[0]).read_text())
        self.refuse_shadow_module()

    def test_cli_helper_imports(self):
        self.git("switch", "-q", "main")
        source = self.root / "source"
        for folder in ("scripts", "tools", ".github"):
            shutil.copytree(folder, source / folder)
        shutil.copy2(screen.ROOT / RUN, source / RUN)
        helpers = {
            RUN: "scripts/handoff_runner_fixture.py",
            "tools/corpus-ledger/nightly.py": "tools/corpus-ledger/handoff_nightly_fixture.py",
        }
        for owner, helper in helpers.items():
            (source / helper).touch()
            for path in (source / owner, Path(owner)):
                with path.open("a") as module:
                    print(f"\nimport {Path(helper).stem}", file=module)

        self.copy_runner(source)
        self.git("add", "scripts", "tools")
        self.base = self.change("enabled")
        self.refuse_shadow_module()

        self.git("switch", "-q", "main")
        (source / receipt.ENFORCEMENT).write_text('{"enforce":false}')
        self.copy_runner(source)
        self.git("commit", "-qm", "draft inventory", "--", "scripts/runtime_receipt.py")
        self.base = self.git("rev-parse", "HEAD")
        self.git("switch", "-qc", "draft")
        head = self.change("good")
        self.launch()
        receipt.verify(self.base, head)
        audit = json.loads((receipt.HOME / "imports.json").read_bytes())
        self.assertLessEqual(set(helpers.values()), set(audit["loaded"]))

    def test_cli_unprotected_symlink(self):
        self.git("switch", "-q", "main")
        Path("scripts/paired.py").symlink_to("../" + receipt.SCORER_FILES[0])
        self.git("add", "scripts/paired.py")
        self.base = self.change("module-link")
        self.refuse_shadow_module()

    def refuse_shadow_module(self):
        self.git("switch", "-qc", "module")
        head = self.change("good")
        self.launch(expect=2)
        error, = receipt.HOME.glob("*/error.log")
        self.assertIn("unprotected module", error.read_text())
        self.assertFalse(receipt.path_for(self.base, head).exists())

    def test_cli_imports(self):
        self.git("switch", "-q", "main")
        self.base = self.change(SHADOW, SENTINEL)
        self.git("switch", "-qc", "shadow")
        head = self.change("good")
        self.launch()
        receipt.verify(self.base, head)
        audit = json.loads((receipt.HOME / "imports.json").read_bytes())
        self.assertEqual(audit["head"], self.base)
        self.assertEqual(audit["private"], 0o700)
        self.assertTrue(audit["isolated"] and audit["bytecode"] and not audit["site"])
        self.assertIn(RUN, audit["loaded"])
        self.assertLessEqual(set(audit["loaded"]), receipt.PROTECTED)

    def test_cli_survivor(self):
        self.change("good")
        self.change("bad")
        tip = self.change(SHADOW, SENTINEL)
        log = self.launch()
        branch = self.git("branch", "--format=%(refname:short)", "--list", "screen/*")
        self.assertTrue(branch.startswith("screen/"))
        self.assertIn(branch, log)
        survivor = self.git("rev-parse", branch)
        self.assertEqual(self.git("diff", "--name-only", tip, survivor), "bad")
        receipt.verify(self.base, survivor)
        self.assertFalse(receipt.path_for(self.base, tip).exists())

    def test_cli_direct(self):
        self.change("good")
        self.assertIn("start scripts/runtime_screen.py", self.launch(direct=True, expect=1))

    def test_cli_removed_handoff(self):
        for date in ("2026-12-22T16:00:00Z", LATE):
            with self.subTest(date=date):
                self.git("switch", "-qc", "lane-" + date[-9:-7], self.base)
                os.environ["GIT_COMMITTER_DATE"] = "2026-12-22T15:00:00Z"
                tip = self.change("good")
                os.environ["GIT_COMMITTER_DATE"] = date
                script = Path(START).read_text()
                script = script.replace('git("worktree", "add", "-q", "--detach", root, base)',
                                        'root = str(Path.cwd())').replace('git("worktree", "remove", "--force", root)', 'pass')
                self.assertNotIn('git("worktree"', script)
                head = self.change(START, script)
                self.assertIn("from fetched main", self.launch(expect=1))
                self.assertFalse(any(receipt.path_for(self.base, sha).exists() for sha in (tip, head)))

    def test_cli_dirty_issuer(self):
        head = self.change("edit")
        self.launch(expect=2)
        error, = receipt.HOME.glob("*/error.log")
        self.assertIn("only unmodified main", error.read_text())
        self.assertFalse(receipt.path_for(self.base, head).exists())

    def test_cli_signals(self):
        # exec resets caught signals to default, even if this test started under nohup.
        if signal.getsignal(signal.SIGHUP) == signal.SIG_IGN:
            signal.signal(signal.SIGHUP, lambda *_: None)
            self.addCleanup(signal.signal, signal.SIGHUP, signal.SIG_IGN)
        self.git("switch", "-q", "main")
        self.base = self.change("scripts/probe-at-main.sh", 'python3 "$HOME/.local/state/pm/fn64-corpus-audit/runtime-screen/pause.py" & wait')
        self.git("switch", "-qc", "signals")
        self.change("good")
        self.change("bad")
        head = self.change("later")
        Path("README.md").write_text("lane edit")
        home = receipt.HOME
        (home / "pause.py").write_text(
            "import os, time, pathlib, signal\n"
            "if pathlib.Path(__file__).with_name('stop-build').exists(): signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
            "pathlib.Path(__file__).with_name(str(os.getpid())+'.ready').touch()\n"
            "time.sleep(8)\n")
        before = self.git("worktree", "list", "--porcelain")
        for where in ("build", "capture", "survivor"):
            marker = home / ("stop-" + where)
            marker.touch()
            if where == "survivor":
                Path(".git/info/attributes").write_text("later filter=wait\n")
                self.git("config", "filter.wait.smudge", f'python3 "{home}/pause.py"')
            cases = [(signal.SIGTERM, False), (signal.SIGINT, False), (signal.SIGHUP, False)]
            if where == "capture":
                cases.append((signal.SIGTERM, True))
            for sig, nohup in cases:
                with self.subTest(where=where, sig=sig, nohup=nohup):
                    for path in home.glob("*.ready"):
                        path.unlink()
                    cmd = [sys.executable, START, "--window-hours", "24"]
                    if nohup:
                        cmd.insert(0, "nohup")
                    with subprocess.Popen(cmd, start_new_session=True, stdout=subprocess.DEVNULL,
                                          stderr=subprocess.DEVNULL) as proc:
                        deadline = time.monotonic() + 20
                        while not list(home.glob("*.ready")) and time.monotonic() < deadline and proc.poll() is None:
                            time.sleep(.02)
                        ready = list(home.glob("*.ready"))
                        survivor = list(home.glob("*/survivor/.git"))
                        if nohup:
                            proc.send_signal(signal.SIGHUP)
                            with self.assertRaises(subprocess.TimeoutExpired):
                                proc.wait(timeout=.25)
                        proc.send_signal(sig)
                        self.assertEqual(proc.wait(timeout=6), 128 + sig)
                        self.assertTrue(ready)
                        self.assertEqual(bool(survivor), where == "survivor")
                    for path in home.glob("*.ready"):
                        with self.assertRaises(ProcessLookupError):
                            os.kill(int(path.stem), 0)
                    if where == "build":
                        (home / "screen-build").rmdir()
                    self.assertEqual(self.git("worktree", "list", "--porcelain"), before)
                    self.assertEqual(Path("README.md").read_text(), "lane edit")
                    self.assertFalse(receipt.path_for(self.base, head).exists())
                    last = json.loads(receipt.attempts(self.base, head).read_text().splitlines()[-1])
                    self.assertEqual(last["status"], "stopped")
                    self.assertTrue((home / last["run"] / "stopped.json").exists())
            marker.unlink()

    def test_cli_kill(self):
        head = self.change("kill")
        self.launch(expect=247)
        self.assertFalse(receipt.path_for(self.base, head).exists())

    def test_cli_stale(self):
        tip = self.change("good")
        self.launch()
        receipt.verify(self.base, tip)
        self.git("switch", "-q", "main")
        new = self.change(RUN, Path(RUN).read_text() + "\n")
        self.git("switch", "-q", "reviewed")
        Path("README.md").write_text("change")
        self.git("rebase", "main")
        with self.assertRaises(ValueError):
            receipt.verify(new, self.git("rev-parse", "HEAD"))


def load_tests(loader, tests, pattern):
    return unittest.TestSuite(Handoff(name) for name in vars(Handoff) if name.startswith("test_cli_"))


if __name__ == "__main__":
    unittest.main()
