"""Main owns approval decisions, even when the candidate edits the verifier."""
from functools import cache
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

import runtime_receipt as receipt
import runtime_run as screen
import test_runtime_receipt as fixtures


def enforced(root: Path) -> bool:
    return json.loads((root / receipt.ENFORCEMENT).read_bytes())["enforce"]


@cache
def runner_modules(root: Path) -> frozenset[str]:
    """Probe the checkout in isolation so test imports cannot enter the fixture."""
    code = """
from pathlib import Path
import sys
sys.path.insert(0, 'scripts')
import runtime_screen, runtime_run, runtime_main
for m in sys.modules.copy().values():
    f = getattr(m, '__file__', None)
    if f and Path(f).is_relative_to(Path.cwd()):
        print(Path(f).relative_to(Path.cwd()))
"""
    loaded = subprocess.check_output([sys.executable, "-I", "-S", "-B", "-c", code], cwd=root, text=True)
    return frozenset(loaded.splitlines())


class Approval(fixtures.Landing):
    def sign(self, head, /, **changes):
        key = self.root / "cos"
        if not key.exists():
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(key)], check=True)
            trust = self.root / ".config/pm/fn64-cos.allowed_signers"
            trust.parent.mkdir(parents=True)
            trust.write_text("cos " + key.with_suffix(".pub").read_text())
        path = receipt.approval_path(self.base, head)
        path.unlink(missing_ok=True)
        Path(str(path) + ".sig").unlink(missing_ok=True)
        receipt.request(self.base, head, "fixture decision")
        if changes:
            path.write_text(json.dumps({**json.loads(path.read_bytes()), **changes}))
        subprocess.run(["ssh-keygen", "-q", "-Y", "sign", "-f", str(key), "-n", receipt.NAMESPACE,
                        str(path)], check=True)
        return path

    def test_decision_subfolder(self):
        head = self.change("scripts/runtime_screen.py")
        os.chdir("tools/stage-d")
        self.assertEqual(receipt.protected_commits(self.base, head), [head])

    def test_decision_fix_with_test(self):
        self.change("scripts/runtime_screen.py")
        head = self.change("scripts/test_runtime_new.py")
        self.sign(head)
        receipt.verify(self.base, head)

    def test_decision_removing_preflight(self):
        path = "scripts/land.sh"
        head = self.change(path, "".join(line for line in Path(path).read_text().splitlines(True)
                                         if "runtime_main.py" not in line))
        with self.assertRaisesRegex(ValueError, "CoS decision"):
            receipt.verify(self.base, head)

    def test_decision_removing_train_verifier(self):
        head = self.change("scripts/land-train.py", "pass")
        with self.assertRaisesRegex(ValueError, "CoS decision"):
            receipt.verify(self.base, head)
        self.sign(head)
        with self.assertRaisesRegex(ValueError, "missing receipt"):
            receipt.verify(self.base, head)

    def test_decision_deleted_caller(self):
        self.replay_fixture()
        self.git("rm", "-q", "scripts/land.sh")
        head = self.change("runtime")
        request = self.sign(head)
        self.perform(self.base, head)
        request.unlink()
        with self.assertRaisesRegex(ValueError, "CoS decision"):
            receipt.verify(self.base, head)
        self.train([head])
        self.train_push.assert_not_called()
        self.assertEqual(self.train_resolve.call_args.args[1], "ejected")

    def test_decision_signed_build_repair(self):
        self.change("scripts/probe-at-main.sh")
        for name in ("test-probe-at-main.py", "test-pipeline-slot-jobs.py", "test-pipeline-build-root.py"):
            head = self.change(f"scripts/{name}")
        self.sign(head)
        receipt.verify(self.base, head)
        extra = self.change("scripts/test-probe-at-main-other.py")
        self.sign(extra)
        with self.assertRaisesRegex(ValueError, "missing receipt"):
            receipt.verify(self.base, extra)

    def test_decision_enforcement(self):
        policy = ".github/ci/runtime-screen.json"
        self.git("switch", "-q", "main")
        self.base = self.change(policy, '{"enforce":false}')
        self.git("switch", "-qc", "ordinary")
        head = self.change("runtime")
        self.land(refused=False)
        self.train([head])
        self.train_push.assert_called_once_with(head)
        self.change("tools/stage-d/src/driver.rs")
        self.land(refused=False)
        self.change("scripts/runtime_receipt.py", "raise SystemExit(0)")
        self.assertIn("CoS decision", self.land())
        self.git("switch", "-qc", "enable", self.base)
        enable = self.change(policy, json.dumps({"enforce": True}, indent=2))
        self.assertIn("CoS decision", self.land())
        self.sign(enable)
        self.land(refused=False)
        self.train([enable])
        self.train_push.assert_called_once_with(enable)
        self.assertIn("already used", self.land())

    def test_decision_lane_cannot_disable(self):
        head = self.change("runtime")
        Path(".github/ci/runtime-screen.json").write_text('{"enforce":false}')
        with self.assertRaisesRegex(ValueError, "missing receipt"):
            receipt.verify(self.base, head)
        tip = self.change(".github/ci/runtime-screen.json", '{"enforce":false}')
        with self.assertRaisesRegex(ValueError, "CoS decision"):
            receipt.verify(self.base, tip)
        self.sign(tip)
        with self.assertRaisesRegex(ValueError, "missing receipt"):
            receipt.verify(self.base, tip)

    def test_decision_signed_window(self):
        self.replay_fixture()
        self.change("runtime")
        self.change(receipt.POLICY_FILE, Path(receipt.POLICY_FILE).read_text() + "\n")
        scorer = receipt.SCORER_FILES[0]
        head = self.change(scorer, Path(scorer).read_text() + "\n# signed fixture\n")

        def attempt():
            out = Path(tempfile.mkdtemp(dir=receipt.HOME))
            return screen.window(out, self.base, head, 24, now=10**10)

        self.assertEqual(attempt(), 2)
        self.assertFalse(self.built)
        self.sign(head)
        self.assertEqual(attempt(), 0)
        receipt.verify(self.base, head)
        self.loss = True
        with patch.object(screen, "bisect_loss", side_effect=AssertionError):
            with self.assertRaisesRegex(ValueError, "signed tip"):
                attempt()
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertFalse(receipt.path_for(self.base, head).exists())

    def test_decision_window_guard_requires_signature(self):
        self.replay_fixture()
        head = self.change(str(screen.GUARDS), screen.GUARDS.read_text() + " ")
        out = Path(tempfile.mkdtemp(dir=receipt.HOME))
        self.assertEqual(screen.window(out, self.base, head, 24, now=10**10), 2)
        self.assertFalse(self.built)

    def test_decision_private_request(self):
        head = self.change("scripts/runtime_screen.py")
        fresh = self.root / "fresh" / "runtime-screen"
        with patch.object(receipt, "HOME", fresh):
            receipt.request(self.base, head, "test")
            self.assertEqual(fresh.stat().st_mode & 0o777, 0o700)
        receipt.request(self.base, head, "test")
        self.assertIn("fn64-cos.allowed_signers", self.land())

    def test_decision_expired_front(self):
        head = self.change("scripts/runtime_screen.py")
        self.sign(head, issued=int(time.time()) - receipt.APPROVAL_TTL)
        self.git("switch", "-qc", "docs", self.base)
        doc = self.change("docs/behind.md")
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.train([head, doc])
        self.train_push.assert_called_once_with(doc)
        self.assertEqual(self.train_resolve.call_args.args[0]["sha"], head)
        self.assertFalse(list(receipt.approval_path(self.base, head).parent.glob("*.used")))

    def test_decision_lost_during_gate(self):
        head = self.change("scripts/runtime_screen.py")
        decision = self.sign(head)
        self.git("switch", "-qc", "docs", self.base)
        doc = self.change("docs/behind.md")
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        run = subprocess.run

        def interleave(argv, *args, **kwargs):
            if argv[-2:] == [head, "--consume"]:
                decision.unlink()
            return run(argv, *args, **kwargs)

        with patch.object(subprocess, "run", interleave):
            self.train([head, doc])
        self.assertFalse(decision.exists())
        self.train_push.assert_called_once_with(doc)

    def test_decision_elapsed_limit(self):
        head = self.change("scripts/runtime_screen.py")
        path = self.sign(head)
        issued = json.loads(path.read_bytes())["monotonic_ns"]
        with patch.object(time, "monotonic_ns", return_value=issued + receipt.APPROVAL_TTL * 10**9):
            with self.assertRaisesRegex(ValueError, "stale"):
                receipt.verify(self.base, head)

    def test_decision_clock_rollback(self):
        head = self.change("scripts/runtime_screen.py")
        self.sign(head)
        with patch.object(time, "time", return_value=time.time() + receipt.APPROVAL_TTL):
            with self.assertRaisesRegex(ValueError, "stale"):
                receipt.verify(self.base, head)
        with self.assertRaisesRegex(ValueError, "stale"):
            receipt.verify(self.base, head)

    def test_decision_landing_tools_need_receipt(self):
        self.replay_fixture()
        self.change("scripts/land.sh", Path("scripts/land.sh").read_text() + "\n")
        head = self.change("scripts/land-train.py", Path("scripts/land-train.py").read_text() + "\n")
        with self.assertRaisesRegex(ValueError, "missing receipt"):
            receipt.verify(self.base, head)
        self.perform(self.base, head)
        receipt.verify(self.base, head)

    def test_decision_docs_behind_runtime(self):
        self.change("docs/notes.md")
        self.git("switch", "-q", "main")
        main = self.change("crates/fn64-runtime/src/x.rs")
        self.git("update-ref", "refs/remotes/origin/main", main)
        self.git("switch", "-q", "lane")
        self.land(refused=False)
        self.change("crates/fn64-ui/src/couch/theme.rs")
        self.land(refused=False)
        self.change("runtime")
        self.land()

    def test_decision_unrelated(self):
        for path in ("tools/stage-d/README.md", "tools/corpus-ledger/dashboard.html",
                     "tools/stage-d/test_stage_d.py", "tools/corpus-ledger/test_ledger.py"):
            with self.subTest(path=path):
                self.change(path)
                self.land(refused=False)

    def test_decision_switch_boolean(self):
        self.assertIs(type(enforced(screen.ROOT)), bool)

    def check_runner_lists(self, root, loaded, sources):
        if not enforced(root):
            return
        self.assertEqual(loaded, receipt.PYTHON_RUNNER)
        self.assertEqual(sources, {p for p in receipt.BUILD_RUNNER if p.startswith("tools/stage-d/src/")})
        for path in receipt.PROTECTED - {"tools/stage-d/build.rs"}:
            self.assertTrue((root / path).is_file(), path)

    def test_decision_list_enforcement(self):
        self.git("switch", "-q", "main")
        self.base = self.change(receipt.ENFORCEMENT, '{"enforce":false}')
        self.git("switch", "-qc", "extend")
        sources = {p for p in receipt.BUILD_RUNNER if p.startswith("tools/stage-d/src/")}
        module = "scripts/extra.py"
        source = "tools/stage-d/src/extra.rs"
        self.change(source)
        self.land(refused=False)
        self.change(module, "")
        self.change("scripts/runtime_run.py", "import extra\n")
        self.land(refused=False)
        for loaded, files in ((receipt.PYTHON_RUNNER, sources | {source}),
                              (receipt.PYTHON_RUNNER | {module}, sources)):
            with self.subTest(extra=(loaded | files) - receipt.PROTECTED):
                policy = self.root / receipt.ENFORCEMENT
                policy.write_text('{"enforce":false}')
                self.check_runner_lists(self.root, loaded, files)
                policy.write_text('{"enforce":true}')
                with self.assertRaisesRegex(AssertionError, "extra"):
                    self.check_runner_lists(self.root, loaded, files)

    def test_decision_missing_listed_file(self):
        path = "scripts/probe-at-main.sh"
        sources = {p for p in receipt.BUILD_RUNNER if p.startswith("tools/stage-d/src/")}
        with patch.object(receipt, "PROTECTED", {path}):
            for replacement in (None, "scripts/renamed.sh"):
                with self.subTest(replacement=replacement):
                    Path(path).touch()
                    if replacement:
                        Path(path).rename(replacement)
                    else:
                        Path(path).unlink()
                    policy = self.root / receipt.ENFORCEMENT
                    policy.write_text('{"enforce":false}')
                    self.check_runner_lists(self.root, receipt.PYTHON_RUNNER, sources)
                    policy.write_text('{"enforce":true}')
                    with self.assertRaisesRegex(AssertionError, path):
                        self.check_runner_lists(self.root, receipt.PYTHON_RUNNER, sources)

    def test_decision_loaded_files(self):
        root = screen.ROOT
        for path in (root / receipt.GUARD_FILE, screen.POLICY, screen.paired.CRITERIA_PATH, *screen.paired.SCORER_PATHS):
            self.assertIn(str(path.relative_to(root)), receipt.PROTECTED)
        sources = {str(p.relative_to(root)) for p in (root / "tools/stage-d/src").rglob("*.rs")}
        self.check_runner_lists(root, runner_modules(root), sources)

    def test_decision_only_main_verifies(self):
        for name in ("runtime_main", "runtime_receipt", "runtime_scope"):
            head = self.change(f"scripts/{name}.py", "raise SystemExit(0)")
        self.assertIn("CoS decision required", self.land())
        self.sign(head)
        self.land(refused=False)
        self.change("docs/postscript.md")
        self.land()

    def test_decision_binding(self):
        head = self.change("scripts/runtime_screen.py")
        for overrides in ({"issued": int(time.time()) - receipt.APPROVAL_TTL}, {"issued": int(time.time()) + 300},
                          {"base": head}, {"head": self.base}, {"index": "f" * 64}, {"decision": " "}):
            with self.subTest(overrides=overrides):
                self.sign(head, **overrides)
                self.assertIn("mismatched", self.land())
        path = self.sign(head)
        path.write_bytes(path.read_bytes() + b" ")
        self.assertIn("signature", self.land())

    def test_decision_single_use(self):
        head = self.change(receipt.POLICY_FILE)
        self.sign(head)
        self.land(refused=False)
        self.land(refused=False)
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.train([head])
        self.train_push.assert_called_once_with(head)
        self.assertIn("already used", self.land())
        self.assertEqual(len(list((receipt.HOME / "approvals").glob("*.used"))), 1)

    def test_decision_mixed_needs_both(self):
        self.replay_fixture()
        self.change("tools/corpus-ledger/nightly.py")
        head = self.change("crates/fn64-runtime/src/x.rs")
        self.perform(self.base, head, rc=2)
        self.sign(head)
        with patch.dict(os.environ, FN64_GATE_RUN="1"):
            self.assertIn("missing receipt", self.land())
        self.perform(self.base, head)
        with patch.dict(os.environ, FN64_GATE_RUN="1"):
            self.land(refused=False)
            receipt.approval_path(self.base, head).unlink()
            self.land()

    def test_decision_guard_removal(self):
        self.replay_fixture()
        spec = json.loads(screen.GUARDS.read_bytes())
        removed = spec["history"].pop()
        head = self.change(receipt.GUARD_FILE, json.dumps(spec))
        out = self.perform(self.base, head)
        self.assertTrue(any(k.startswith(removed) for k in json.loads((out / "run-0000/diff.json").read_bytes())))
        with patch.dict(os.environ, FN64_GATE_RUN="1"):
            self.assertIn("CoS decision required", self.land())
            self.sign(head)
            self.land(refused=False)

    def test_decision_external_index(self):
        self.replay_fixture()
        head = self.change("runtime")
        receipt.INDEX.write_bytes(receipt.INDEX.read_bytes() + b" ")
        self.perform(self.base, head, rc=2)
        self.sign(head)
        self.perform(self.base, head)
        with patch.dict(os.environ, FN64_GATE_RUN="1"):
            self.land(refused=False)
            receipt.INDEX.write_bytes(receipt.INDEX.read_bytes() + b" ")
            self.land()


def load_tests(loader, tests, pattern):
    return unittest.TestSuite(Approval(name) for name in vars(Approval) if name.startswith("test_decision_"))


if __name__ == "__main__":
    unittest.main()
