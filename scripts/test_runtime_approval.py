"""Main owns approval decisions, even when the candidate edits the verifier."""
import json
import os
from pathlib import Path
import subprocess
import sys
import time
import unittest
from unittest.mock import patch

import runtime_receipt as receipt
import runtime_screen as screen
import test_runtime_receipt as fixtures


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

    def test_decision_loaded_files(self):
        root = screen.ROOT
        code = """
from pathlib import Path
import sys
sys.path.insert(0, 'scripts')
import runtime_screen, runtime_main
for m in sys.modules.copy().values():
    f = getattr(m, '__file__', None)
    if f and Path(f).is_relative_to(Path.cwd()):
        print(Path(f).relative_to(Path.cwd()))
"""
        loaded = subprocess.check_output([sys.executable, "-I", "-B", "-c", code], cwd=root, text=True)
        self.assertEqual(set(loaded.splitlines()), receipt.PYTHON_RUNNER)
        for path in (root / receipt.GUARD_FILE, screen.POLICY, screen.paired.CRITERIA_PATH, *screen.paired.SCORER_PATHS):
            self.assertIn(str(path.relative_to(root)), receipt.PROTECTED)
        sources = {str(p.relative_to(root)) for p in (root / "tools/stage-d/src").rglob("*.rs")}
        self.assertEqual(sources, {p for p in receipt.BUILD_RUNNER if p.startswith("tools/stage-d/src/")})
        for path in receipt.PROTECTED - {"tools/stage-d/build.rs"}:
            self.assertTrue((root / path).is_file(), path)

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
