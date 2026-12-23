"""Synthetic regression probes for the landing screen and the merge train."""
import json
import os
import runpy
import subprocess
import unittest
from unittest.mock import Mock, patch

import test_runtime_receipt as fixtures
import runtime_receipt as receipt
import runtime_screen as screen
from runtime_screen import stage_d


class Review(fixtures.Landing):
    def intercept(self, modify):
        self.replay_fixture()
        capture = stage_d.capture_role

        def one(args, gate, path, dest, role, seconds, mute):
            capture(args, gate, path, dest, role, seconds, mute)
            output = dest / role / "run.json"
            data = json.loads(output.read_bytes())
            modify(data, path.name, dest.parent.name == "candidate")
            stage_d.write_json(output, data)

        self.enterContext(patch.object(stage_d, "capture_role", one))

    def crashes(self, old, new):
        def crash(data, name, candidate):
            at = new if candidate else old
            if name != "sample-5" or at is None or at >= data["target_fields"]:
                return
            for channel in ("flags", "frame", "polls", "audio_nonzero", "ai_buffers"):
                n = at if channel in ("flags", "frame", "polls") else at // 60
                data["trace"][channel] = data["trace"][channel][:n]
            data.update(vi_fields=at, crash={"location": f"synthetic:{at}", "message": "boom"})

        self.intercept(crash)

    def test_review_pinned_timeout(self):
        def budget(data, name, candidate):
            if data["target_fields"] == 10800 and data["cap_secs"] < 1136:
                data["timed_out"] = True

        self.intercept(budget)
        head = self.change("runtime")
        out = self.perform(self.base, head)
        self.assertEqual(screen.paired.CAP_SECS, 900)
        self.assertTrue((out / "run-0000/diff.json").exists())
        receipt.verify(self.base, head)

    def test_review_crash_regressions(self):
        self.crashes(1400, 60)
        self.perform(self.base, self.change("runtime"), rc=1)

    def test_review_crash_each_role(self):
        def crash(n):
            return {"vi_fields": n, "crash": {"location": "same"}}
        for role in ("driven", "control", "probe"):
            for old, new in [(7899, 2700), (7259, 2700), (9958, 2700), (1212, 30)]:
                with self.subTest(role=role, old=old):
                    self.assertTrue(screen.compare({role: crash(old)}, {role: crash(new)})["losses"])
                    self.assertFalse(screen.compare({role: crash(new)}, {role: crash(old)})["losses"])

    def test_review_guard_union(self):
        five = receipt.file_hash(receipt.HOME / "sample-5")
        spec = json.loads(screen.GUARDS.read_bytes())
        self.git("switch", "-q", "main")
        self.base = self.change(receipt.GUARD_FILE, json.dumps({**spec, "history": spec["history"] + [five[:12]]}))
        self.git("switch", "-qc", "drop")
        self.crashes(None, 3000)
        keys = sorted(e["sha256"] for e in json.loads(receipt.INDEX.read_bytes())["entries"])
        for n in range(50):
            head = self.change(receipt.GUARD_FILE, json.dumps(spec) + " " * n)
            if five not in receipt.select_guards(keys, head, spec):
                break
            self.git("switch", "-qc", f"retry{n}", self.base)
        self.assertNotIn(five, receipt.select_guards(keys, head, spec))
        self.perform(self.base, head, rc=1)

    def test_review_positive_controls(self):
        self.crashes(None, 60)
        self.perform(self.base, self.change("runtime"), rc=1)

    def test_review_late_control(self):
        self.crashes(None, 3000)
        spec = json.loads(screen.GUARDS.read_bytes())
        spec["history"].append(receipt.file_hash(receipt.HOME / "sample-5")[:12])
        self.perform(self.base, self.change(receipt.GUARD_FILE, json.dumps(spec)), rc=1)

    def test_review_shrunk_index(self):
        self.crashes(None, 600)
        entries = json.loads(receipt.INDEX.read_bytes())["entries"]
        receipt.INDEX.write_text(json.dumps({"entries": entries[:-1]}))
        self.perform(self.base, self.change("runtime"), rc=2)

    def test_review_cos_signal_holds(self):
        trace = {"frame": list(map(str, range(1500))), "flags": [3] * 1500, "polls": [1] * 1500,
                 "gfx_tasks": 700, "audio_nonzero": list(range(25))}
        for channel, stopped in (("polls", [1] + [0] * 1499), ("audio_nonzero", [0] * 25),
                                 ("frame", ["x"] * 1500)):
            after = {**trace, channel: stopped}
            if channel == "frame":
                after.update(flags=[2] * 1500, gfx_tasks=1)
            with self.subTest(channel=channel):
                diff = screen.compare({"driven": {"trace": trace}}, {"driven": {"trace": after}})
                self.assertTrue(any("cos" in reason for reason in diff["losses"]))

    def test_review_hud(self):
        self.change("crates/fn64-shell/src/hud_anchor.rs")
        self.land()

    def train(self, heads):
        cls = runpy.run_path(str(screen.ROOT / "scripts/land-train.py"))["Train"]
        train = cls(self.root)
        train.fetch_main = Mock(return_value=self.git("rev-parse", "main"))
        train.gated = Mock(return_value=True)
        train.push = Mock(return_value=True)
        train.record_landed = Mock()
        train.resolve = Mock()
        self.train_push = train.push
        self.train_gate = train.gated
        train.land([{"key": sha, "sha": sha, "holder": sha[:6]} for sha in heads], [])

    def test_review_ours(self):
        self.git("switch", "-q", "main")
        self.change("crates/fn64-runtime/src/timing.rs", "fixed")
        self.git("switch", "-q", "lane")
        self.change("docs/notes.md")
        self.git("merge", "-q", "-s", "ours", "-m", "sync", "main")
        head = self.git("rev-parse", "HEAD")
        with self.subTest(preflight=True):
            self.land()
        self.train([head])
        self.train_push.assert_not_called()

    def test_review_mixed_queue(self):
        self.replay_fixture()
        rt = self.change("runtime")
        self.perform(self.base, rt)
        self.git("switch", "-qc", "docs", self.base)
        doc = self.change("docs/note.md")
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        for heads in ([rt, doc], [doc, rt], [rt], [doc]):
            with self.subTest(heads=heads):
                self.train(heads)
                self.train_push.assert_called_once()

    def test_review_warm_docs(self):
        self.replay_fixture()
        rt = self.change("runtime")
        self.perform(self.base, rt)
        doc = self.change("docs/note.md")
        with patch.dict(os.environ, PWD="/different/worktree"):
            self.assertIsNotNone(screen.cache.previous(rt, screen.replay_context()))
            self.assertIsNotNone(screen.cache.previous(doc, screen.replay_context()))

        next_head = self.change("runtime", "next")
        self.perform(doc, next_head)
        self.assertEqual(self.built, [self.base, rt, next_head])
        receipt.verify(doc, next_head)

    def test_review_revert_by_content(self):
        self.git("switch", "-q", "main")
        prior = self.change("runtime", "old")
        self.change("docs/notes.md")
        self.change("runtime", "new")
        self.git("switch", "-qc", "restore")
        self.change("runtime", "old")
        self.assertIn("restores main", self.land(refused=False))
        self.change("runtime", "different")
        self.git("commit", "--amend", "-qm", f"Revert {prior}")
        self.land()

    def test_review_docs_alias_and_runtime_invalidation(self):
        self.replay_fixture()
        rt = self.change("runtime")
        self.perform(self.base, rt)
        self.git("switch", "-q", "main")
        doc = self.change("docs/notes.md")
        receipt.verify(doc, rt)
        changed = self.change("other")
        with self.assertRaises(ValueError):
            receipt.verify(changed, rt)
        self.git("rm", "-q", "other")
        self.git("commit", "-qm", "removed")
        with self.assertRaises(ValueError):
            receipt.verify(self.git("rev-parse", "HEAD"), rt)

    def test_review_identity_and_history(self):
        self.replay_fixture()
        head = self.change("runtime")
        self.perform(self.base, head)
        doc = self.change("docs/notes.md")
        receipt.verify(self.base, doc)
        self.loss = True
        bad = self.perform(self.base, doc, rc=1)
        with self.assertRaises(ValueError):
            receipt.verify(self.base, head)
        self.loss = False
        self.perform(self.base, doc)
        proof = receipt.authenticated(self.base, doc)
        self.assertEqual([row["run"] for row in proof["failed_attempts"]], [bad.name])
        self.assertIs(proof["shell_exercised"], False)
        self.assertEqual(proof["full_cap_secs"], 1500)

    def test_review_protected(self):
        self.replay_fixture()
        for i, path in enumerate([receipt.POLICY_FILE, receipt.CRITERIA_FILE, *receipt.SCORER_FILES,
                                  "scripts/runtime_screen.py", "tools/corpus-ledger/nightly.py"]):
            with self.subTest(path=path):
                self.git("switch", "-qc", f"protected{i}", self.base)
                head = self.change(path)
                self.perform(self.base, head, rc=2)
                with self.assertRaisesRegex(ValueError, "CoS decision"):
                    receipt.verify(self.base, head)
        self.assertEqual(self.built, [])
        with self.assertRaises(ValueError):
            receipt.inventory(receipt.INDEX.read_bytes() + b" ")
        with patch.object(receipt, "INDEX_COUNT", 7), self.assertRaises(ValueError):
            receipt.inventory(receipt.INDEX.read_bytes())

    def test_review_longest_prefix(self):
        self.replay_fixture()
        rt = self.change("runtime")
        self.perform(self.base, rt)
        doc = self.change("docs/notes.md")
        extra = self.change("other")
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        with self.assertRaises(subprocess.CalledProcessError):
            self.train([rt, doc, extra])
        self.train_push.assert_called_once_with(doc)
        self.assertIn(unittest.mock.call(doc), self.train_gate.call_args_list)

    def test_review_clean_capture_env(self):
        with patch.dict(os.environ, PWD="/different/worktree", SCREEN_ENV_TEST="value"):
            with screen.capture_settings(None):
                self.assertNotIn("PWD", os.environ)
                self.assertNotIn("SCREEN_ENV_TEST", os.environ)
                self.assertEqual(os.environ["LC_ALL"], "C")
            self.assertIn("SCREEN_ENV_TEST", os.environ)


def load_tests(loader, tests, pattern):
    return unittest.TestSuite(Review(name) for name in vars(Review) if name.startswith("test_review_"))


if __name__ == "__main__":
    unittest.main()
