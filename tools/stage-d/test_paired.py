"""Unit tests for paired.py: python3 -B tools/stage-d/test_paired.py

Everything is synthetic: the "ROMs" are a magic word and a JSON script, and the
"probe" is FAKE_PROBE below, which acts that script out."""

import contextlib
import hashlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import paired  # noqa: E402
import save_manifest  # noqa: E402
import stage_d  # noqa: E402

FAKE_PROBE = r'''#!%(python)s -IS
import hashlib, json, os, sys, tomllib
from pathlib import Path
BUILD = "%(build)s"
a = dict(zip(sys.argv[1::2], sys.argv[2::2]))
assert not any("title" in v for k, v in a.items() if k != "--rom")
rom, policy = Path(a["--rom"]).read_bytes(), Path(a["--policy"]).read_bytes()
script = json.loads(rom[0x40:])
save = script.get("save", "unresolved") if "--save-manifest" in a else None
if save == "none":
    print("declared none: title", file=sys.stderr)
    sys.exit(6)
act = (script.get("declared") if save == "declared" else None) or script.get(BUILD) or script[tomllib.loads(policy.decode())["name"]]
if act.startswith("probe-"):
    act = act[6:] if "--mute-from-s" in a and a["--mute-from-s"] != "0" else "d2"
act, _, noise = act.partition("@")  # "act@N": the late probe's frame N differs for no reason
out = Path(a["--out-dir"])
if act == "abort":
    sys.exit(9)
if act == "junk":
    (out / "run.json").write_text("{")
    sys.exit(0)
n = int(a["--seconds"]) * 60
mute = int(a["--mute-from-s"]) * 60 if "--mute-from-s" in a else None
holds = [dict(zip(("from", "to", "buttons", "stick", "reads"), (f, f + 6, 4096, [0, 0], 3)))
         for f in range(300, min(n, 6000) if act == "quiet" else n, 120)]
react = next((h["from"] for h in holds if mute is not None and h["from"] >= mute), n)
frame = [f"{f:%(hex)s}" if f < react else "frozen" for f in range(n)]
if act == "unstable" and mute is not None:
    frame[10] = "noise"
if noise and mute:
    frame[int(noise)] = "noise"
crash = timed_out = None
if act == "late-crash" and mute is None:
    frame, crash = frame[:7800], {"location": "crates/x/src/y.rs:7:1", "message": "title", "field": 7800}
if act == "late-probe-crash" and mute:
    frame, crash = frame[:6600], {"location": "crates/x/src/y.rs:7:1", "message": "title", "field": 6600}
if act == "crash":
    frame, crash = frame[:600], {"location": "/Users/someone/private/title.rs:7:1", "message": "title", "field": 600}
if act == "timeout":
    frame, timed_out = frame[:600], True
stopped = None
if "--stop-on-divergence-from" in a:
    ref = json.loads(Path(a["--stop-on-divergence-from"]).read_text())["trace"]["frame"]
    stopped = next((f for f in range(min(len(ref), len(frame))) if ref[f] != frame[f]), None)
    if stopped is not None:
        frame = frame[:stopped + 1]
if act == "short":
    frame = frame[:-60]
n = len(frame)
run = {"schema": "fn64.stage-d.run.v1", "cart_id": "title", "rom_sha256": hashlib.sha256(rom).hexdigest(),
       "policy_sha256": hashlib.sha256(policy).hexdigest(), "target_fields": int(a["--seconds"]) * 60,
       "vi_fields": n, "mute_from": mute, "timed_out": bool(timed_out), "stopped_at_divergence": stopped,
       "cap_secs": int(a["--timeout-secs"]), "crash": crash,
       "trace": {"frame": frame, "gfx_tasks": n, "flags": [3] * n, "polls": [int(act != "unread")] * n,
                 "holds": [h for h in holds if h["from"] < n],
                 "ai_buffers": list(range(n // 60)),
                 "audio_nonzero": [0 if act == "silent" else s for s in range(n // 60)]}}
if act == "wrong-policy":
    run["policy_sha256"] = "0" * 64
if save:
    manifest = Path(a["--save-manifest"]).read_bytes()
    run["save_binding"] = {
        "source_digest": json.loads(manifest)["source_digest"],
        "manifest_digest": hashlib.sha256(manifest).hexdigest(),
        "input_digest": run["rom_sha256"], "matched_tuple": [[90, 81, 49], 74, 0] if save == "declared" else None,
        "neutral_profile": "SramBanked", "resolution_state": save,
        "effective_profile": "Eeprom4k" if save == "declared" else "SramBanked"}
(out / "run.json").write_text(json.dumps(run))
'''
RUN_SLOT = ["sh", "-c", 'exec "$@"', "slot"]


def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def rom_image(script: dict, salt: int) -> bytes:
    body = json.dumps(script | {"salt": salt}).encode()
    # HardwareAxis's manifest lists regions J and N of this code.
    region = {"declared": b"J", "none": b"N"}.get(script.get("save"), b"U")
    return b"\x80\x37\x12\x40".ljust(0x3b, b"\0") + b"ZQ1" + region + b"\0" + body + b" " * (-len(body) % 4)


class Fixture(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        base = Path(tmp.name).resolve()
        self.root, self.src = base / "private", base / "title-corpus"
        self.root.mkdir(mode=0o700)
        self.src.mkdir(mode=0o700)  # so only the symlink and ".." checks can refuse a path into it
        self.allow = {"schema": paired.ALLOWLIST_SCHEMA, "roms": {}, "binaries": {}, "policies": {}}
        self.probe = self.add_binary("build-1")
        self.policy = {name: self.add_policy(name) for name in ("old", "new")}
        self.manifest = {
            "schema": paired.MANIFEST_SCHEMA, "run_id": "run-0001", "axis": "policy", "seed": 1,
            "criteria_id": sha(paired.CRITERIA_PATH.read_bytes()), "scorer_id": paired.scorer_id(),
            "arms": {"control": {"binary_sha": self.probe, "policy_id": self.policy["old"]},
                     "candidate": {"binary_sha": self.probe, "policy_id": self.policy["new"]}},
            "cohorts": {},
        }
        env = {k: v for k, v in os.environ.items() if not paired.SEALED_ENV.match(k)}
        for patch in (mock.patch.dict(os.environ, env, clear=True),
                      mock.patch.object(os, "getloadavg", return_value=(0.0, 0.0, 0.0)),
                      mock.patch.object(stage_d, "run_slot_prefix", return_value=RUN_SLOT)):
            patch.start()
            self.addCleanup(patch.stop)

    def add_source(self, name: str, data: bytes) -> str:
        (self.src / name).write_bytes(data)
        return str(self.src / name)

    def add_binary(self, build: str) -> str:
        data = (FAKE_PROBE % {"python": sys.executable, "build": build, "hex": "x"}).encode()
        self.allow["binaries"][sha(data)] = self.add_source(f"title-{build}", data)
        return sha(data)

    def add_policy(self, name: str, seed: int = 1) -> str:
        data = f'schema = "{paired.POLICY_SCHEMA}"\nname = "{name}"\nseed = {seed}\n'.encode()
        self.allow["policies"][sha(data)] = self.add_source(f"title-{name}-{seed}.toml", data)
        return sha(data)

    def add_rom(self, cohort: str, old: str, new: str, **builds) -> str:
        n = len(self.allow["roms"]) + 1
        rom, data = f"rom-{n:04}", rom_image({"old": old, "new": new} | builds, n)
        self.allow["roms"][rom] = {"path": self.add_source(f"title-{n}.z64", data), "sha256": sha(data)}
        self.manifest["cohorts"].setdefault(cohort, []).append(rom)
        return rom

    def write_private(self, name: str, value) -> None:
        path = self.root / name
        path.write_text(value if isinstance(value, str) else json.dumps(value))
        path.chmod(0o600)

    def cli(self, *argv: str) -> int:
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                rc = paired.main(list(argv), root=self.root)
            except SystemExit as e:
                rc = e.code
        self.out, self.err = out.getvalue(), err.getvalue()
        self.assert_public(self.out + self.err)
        return rc

    def assert_public(self, text: str) -> None:
        secrets = ["title", "someone", "rom-", str(self.src), str(self.root), str(Path.home()), "Traceback"]
        secrets += [e["sha256"][:12] for e in self.allow["roms"].values()]
        for secret in secrets:
            self.assertNotIn(secret, text)

    def command(self, cmd: str, *extra: str) -> int:
        self.write_private("manifest.json", self.manifest)
        self.write_private("allow.json", self.allow)
        return self.cli(cmd, "--manifest", "manifest.json", "--allowlist", "allow.json", *extra)

    def summary(self, cmd: str = "run", rc: int = paired.EXIT_CONFIRMED) -> dict:
        self.assertEqual(self.command(cmd), rc, self.err)
        self.assertEqual(json.loads(self.out), json.loads((self.run_dir / "summary.json").read_text()))
        return json.loads(self.out)

    def assert_rejected(self, code: paired.Code, cmd: str = "check", *extra: str) -> None:
        self.assertEqual(self.command(cmd, *extra), paired.EXIT_REJECTED)
        self.assertEqual(self.out, "")
        self.assertEqual(self.err.splitlines()[-1], f"paired: rejected: {code}")

    @property
    def run_dir(self) -> Path:
        return self.root / paired.RUNS_DIR / self.manifest["run_id"]

    def record(self, arm: str, rom: str, role: str = "driven") -> Path:
        return self.run_dir / "captures" / arm / rom / role / "run.json"


class Replays(Fixture):
    def test_summary_identifies_both_arms_and_keeps_cohorts_disjoint(self):
        self.add_rom("cohort-01", "silent", "d2")
        self.add_rom("cohort-01", "d2", "d2")
        self.add_rom("cohort-02", "unread", "d2")
        s = self.summary()
        first, second, total = s["cohorts"]["cohort-01"], s["cohorts"]["cohort-02"], s["overall"]
        self.assertEqual(first["delta"]["d2"], {"net": 1, "gained": 1, "lost": 0})
        self.assertEqual(first["delta"]["d1"], {"net": 0, "gained": 0, "lost": 0})
        self.assertEqual(second["delta"]["d1"], {"net": 1, "gained": 1, "lost": 0})
        self.assertEqual(total["delta"]["d2"]["net"], 2)
        self.assertEqual(total["control"]["blockers"], {"audio_silent": 1, "never_polled": 1})
        self.assertTrue(total["zero_loss_confirmed"])
        for group, planned in ((first, 2), (second, 1), (total, 3)):
            for arm in paired.ARMS:
                self.assertEqual(group[arm]["identity"], self.manifest["arms"][arm] | {
                    "criteria_id": self.manifest["criteria_id"], "scorer_id": self.manifest["scorer_id"]})
                self.assertEqual(group[arm]["seed"], 1)
                self.assertEqual(group[arm]["coverage"]["planned"], planned)
                self.assertEqual(group[arm]["coverage"]["matched"], planned)

    def test_binary_axis_runs_each_arms_own_binary(self):
        self.add_rom("cohort-01", "d2", "d2", **{"build-2": "silent"})
        self.manifest["axis"] = "binary"
        self.manifest["arms"]["candidate"] = {"binary_sha": self.add_binary("build-2"),
                                              "policy_id": self.policy["old"]}
        s = self.summary(rc=paired.EXIT_NOT_CONFIRMED)["overall"]
        self.assertEqual(s["delta"]["d2"], {"net": -1, "gained": 0, "lost": 1})

    def test_a_loss_is_not_hidden_by_a_gain(self):
        self.add_rom("cohort-01", "silent", "d2")
        self.add_rom("cohort-02", "d2", "crash")
        s = self.summary(rc=paired.EXIT_NOT_CONFIRMED)["overall"]
        self.assertEqual(s["delta"]["d2"], {"net": 0, "gained": 1, "lost": 1})
        self.assertEqual((s["pairs_with_gain"], s["pairs_with_loss"]), (1, 1))
        self.assertEqual(s["candidate"]["blockers"], {"crash": 1})
        self.assertFalse(s["zero_loss_confirmed"])

    def test_undecided_replays_are_counted_apart_and_block_confirmation(self):
        for act, state in (("timeout", "timeout"), ("abort", "aborted"), ("unstable", "unstable"),
                           ("probe-timeout", "timeout"), ("probe-abort", "aborted"), ("probe-unstable", "unstable")):
            for cohort, old, new, arm in (("cohort-01", act, "d2", "control"), ("cohort-01", "d2", act, "candidate")):
                with self.subTest(act=act, arm=arm):
                    self.manifest["cohorts"] = {}
                    self.manifest["run_id"] = f"run-{len(self.allow['roms']):04}"
                    self.add_rom(cohort, old, new)
                    s = self.summary(rc=paired.EXIT_NOT_CONFIRMED)["overall"]
                    self.assertEqual(s[arm]["coverage"][state], 1)
                    self.assertEqual(s[arm]["coverage"]["scored"], 0)
                    self.assertEqual((s["pairs_unresolved"], s["pairs_with_loss"], s["pairs_with_gain"]), (1, 0, 0))
                    self.assertEqual(s["delta"]["d2"], {"net": 0, "gained": 0, "lost": 0})

    def test_divergence_no_input_explains_is_unstable_whatever_the_verdict_stopped_at(self):
        # The probe is muted from field 6000; its driven run next reads a press at 6060.
        for act, noise, blocker in (("late-crash", (10, 5999, 6059), "late_crash"),
                                    ("quiet", (10, 6500, 7199), "late_input_ignored"),
                                    ("late-probe-crash", (10, 6059), "probe_crash")):
            for script in (act, *(f"{act}@{field}" for field in noise)):
                with self.subTest(script=script):
                    self.manifest["cohorts"] = {}
                    self.manifest["run_id"] = f"run-{len(self.allow['roms']):04}"
                    self.add_rom("cohort-01", script, script)
                    stable = script == act
                    s = self.summary(rc=paired.EXIT_CONFIRMED if stable else paired.EXIT_NOT_CONFIRMED)["overall"]
                    self.assertEqual(s["zero_loss_confirmed"], stable)
                    for arm in paired.ARMS:
                        self.assertEqual(s[arm]["coverage"]["scored" if stable else "unstable"], 1)
                        self.assertEqual(s[arm]["blockers"], {blocker: 1} if stable else {})

    def test_muted_crash_without_a_trace_has_nothing_to_compare(self):
        rom = self.add_rom("cohort-01", "d2", "d2")
        self.summary()
        for role, blocker in (("probe", "probe_crash"), ("control", "crash")):
            self.record("candidate", rom, role).write_text(json.dumps({
                "schema": stage_d.RUN_SCHEMA, "crash": {"location": "crates/x/src/y.rs:7:1", "message": "title"}}))
            s = self.summary("analyze", rc=paired.EXIT_NOT_CONFIRMED)["overall"]
            self.assertEqual((s["pairs_with_loss"], s["candidate"]["blockers"]), (1, {blocker: 1}))

    def test_pool_that_never_admits_leaves_missing_then_resumes(self):
        self.add_rom("cohort-01", "d2", "d2")
        with mock.patch.object(stage_d, "run_slot_prefix", return_value=["sh", "-c", "exit 75"]):
            s = self.summary(rc=paired.EXIT_NOT_CONFIRMED)["overall"]
        self.assertEqual(s["control"]["coverage"]["missing"], 1)
        self.assertTrue(self.summary()["overall"]["zero_loss_confirmed"])

    def test_resume_reuses_captures_and_reanalysis_is_identical(self):
        rom = self.add_rom("cohort-01", "silent", "d2")
        self.summary()
        first, stamp = self.out, self.record("control", rom).stat().st_mtime_ns
        self.summary()
        self.assertEqual((self.out, self.record("control", rom).stat().st_mtime_ns), (first, stamp))
        self.summary("analyze")
        self.assertEqual(self.out, first)

    def test_abort_is_retried_but_a_timeout_stays(self):
        aborted, slow = self.add_rom("cohort-01", "abort", "d2"), self.add_rom("cohort-01", "timeout", "d2")
        self.summary(rc=paired.EXIT_NOT_CONFIRMED)
        before = {r: self.record("control", r).stat().st_ino for r in (aborted, slow)}
        with mock.patch.object(stage_d, "capture", wraps=stage_d.capture) as capture:
            self.summary(rc=paired.EXIT_NOT_CONFIRMED)
        self.assertEqual(capture.call_count, 1)
        self.assertEqual(self.record("control", slow).stat().st_ino, before[slow])

    def test_sources_changed_after_the_run_started_do_not_reach_it(self):
        self.add_rom("cohort-01", "d2", "d2")
        with mock.patch.object(stage_d, "run_slot_prefix", return_value=["sh", "-c", "exit 75"]):
            self.summary(rc=paired.EXIT_NOT_CONFIRMED)
        for path in (*self.allow["binaries"].values(), *self.allow["policies"].values()):
            Path(path).write_text("rebuilt")
        self.assertTrue(self.summary()["overall"]["zero_loss_confirmed"])

    def test_everything_written_is_private(self):
        self.add_rom("cohort-01", "d2", "crash")
        old = os.umask(0o022)
        self.addCleanup(os.umask, old)
        self.summary(rc=paired.EXIT_NOT_CONFIRMED)
        self.assertEqual(os.umask(0o022), 0o022)
        for base, dirs, files in os.walk(self.root):
            for name in dirs + files:
                self.assertEqual((Path(base) / name).stat().st_mode & 0o077, 0, name)

    def test_capture_uses_frozen_cap_and_the_run_slot(self):
        self.add_rom("cohort-01", "unread", "unread")
        with mock.patch.object(stage_d, "capture", wraps=stage_d.capture) as capture, \
                mock.patch.object(stage_d, "Gate", wraps=stage_d.Gate) as gate:
            self.assertEqual(self.command("run", "--load-ceiling", "24", "--max-parallel", "1"), 0)
        gate.assert_called_once_with(1, 24.0)
        self.assertEqual({(c.args[0].cap_secs, tuple(c.args[0].run_slot)) for c in capture.call_args_list},
                         {(900, tuple(RUN_SLOT))})

    def test_parallel_and_load_defaults_and_upper_bound(self):
        self.add_rom("cohort-01", "unread", "unread")
        for extra, expected in (([], (6, 20.0)), (["--max-parallel", "6", "--load-ceiling", "24"], (6, 24.0))):
            with self.subTest(extra=extra), mock.patch.object(stage_d, "Gate", wraps=stage_d.Gate) as gate:
                self.assertEqual(self.command("run", *extra), 0)
                gate.assert_called_once_with(*expected)


class HardwareAxis(Fixture):
    def setUp(self):
        super().setUp()
        self.neutral_manifest = json.loads(json.dumps(self.manifest))
        self.allow["save_manifests"] = {}
        self.manifest["axis"] = "hardware"
        arm = {"binary_sha": self.probe, "policy_id": self.policy["old"]}
        self.manifest["arms"] = {"control": arm | {"save_manifest_id": None},
                                 "candidate": arm | {"save_manifest_id": self.add_save_manifest("a")}}

    def add_save_manifest(self, digit: str) -> str:
        rows = [{"code": "ZQ1", "region": ord(region), "revision": 0, "saves": [{"device": device, "bytes": size}]}
                for region, device, size in (("J", "eeprom", 512), ("N", "none", 0))]
        data = json.dumps({"schema": save_manifest.SCHEMA, "source_digest": digit * 64, "rows": rows}).encode()
        self.allow["save_manifests"][sha(data)] = self.add_source(f"title-saves-{digit}.json", data)
        return sha(data)

    def test_declared_arm_is_compared_with_the_neutral_one(self):
        self.add_rom("cohort-01", "silent", "x", save="declared", declared="d2")
        self.add_rom("cohort-01", "d2", "x", save="unresolved", declared="crash")
        s = self.summary()
        self.assertEqual(s["schema"], paired.HARDWARE_SUMMARY_SCHEMA)
        self.assertEqual(s["overall"]["delta"]["d2"], {"net": 1, "gained": 1, "lost": 0})
        self.assertEqual(s["overall"]["candidate"]["save_resolution"], {"declared": 1, "unresolved": 1, "rejected": 0})
        self.assertNotIn("save_resolution", s["overall"]["control"])
        self.assertEqual([s["overall"][arm]["identity"]["save_manifest_id"] for arm in paired.ARMS],
                         [None, self.manifest["arms"]["candidate"]["save_manifest_id"]])

    def test_unmodeled_declaration_is_kept_apart_and_not_retried(self):
        self.add_rom("cohort-01", "d2", "x", save="none")
        for _ in range(2):
            s = self.summary(rc=paired.EXIT_NOT_CONFIRMED)["overall"]
            self.assertEqual((s["candidate"]["coverage"]["rejected"], s["pairs_unresolved"], s["pairs_with_loss"]),
                             (1, 1, 0))
        with mock.patch.object(stage_d, "capture", side_effect=AssertionError("dispatched")):
            self.summary(rc=paired.EXIT_NOT_CONFIRMED)

    def test_every_role_gets_its_own_directory_and_no_shared_saves(self):
        rom = self.add_rom("cohort-01", "d2", "x", save="declared")
        with mock.patch.object(stage_d.subprocess, "Popen", wraps=stage_d.subprocess.Popen) as popen:
            self.summary()
        commands = [c.args[0] for c in popen.call_args_list]
        self.assertFalse(any("--save-dir" in c or "--save-type" in c for c in commands))
        self.assertEqual(len({c[c.index("--out-dir") + 1] for c in commands}), 6)
        for c in commands:
            self.assertEqual("--save-manifest" in c, "candidate" in Path(c[c.index("--out-dir") + 1]).parts)
        binding = json.loads((self.record("candidate", rom).parent / "binding.json").read_text())
        self.assertEqual(binding["save_manifest_id"], self.manifest["arms"]["candidate"]["save_manifest_id"])

    def test_resume_under_another_manifest_is_refused(self):
        self.add_rom("cohort-01", "d2", "x", save="declared")
        self.summary()
        self.manifest["arms"]["candidate"]["save_manifest_id"] = self.add_save_manifest("b")
        with mock.patch.object(stage_d, "capture", side_effect=AssertionError("dispatched")):
            self.assert_rejected(paired.Code.CAPTURE_STALE, "run")

    def test_neutral_and_hardware_runs_cannot_share_captures(self):
        self.add_rom("cohort-01", "d2", "d2")
        hardware, neutral = self.manifest, self.neutral_manifest | {"cohorts": self.manifest["cohorts"]}
        for first, second in ((hardware, neutral), (neutral, hardware)):
            self.manifest = first
            self.summary()
            self.manifest = second
            with mock.patch.object(stage_d, "capture", side_effect=AssertionError("dispatched")):
                self.assert_rejected(paired.Code.CAPTURE_STALE, "run")
            hardware["run_id"] = neutral["run_id"] = "run-0002"

    def test_records_with_another_save_binding_are_stale(self):
        rom = self.add_rom("cohort-01", "d2", "x", save="declared")
        self.summary()
        candidate, control = self.record("candidate", rom), self.record("control", rom)
        declared, neutral = candidate.read_text(), control.read_text()
        binding = json.loads(declared)["save_binding"]
        cases = [(candidate, None), (control, binding), (candidate, binding | {"extra": 1}),
                 (candidate, binding | {"matched_tuple": [[90, 81, 49], 74, 1]}),
                 (candidate, binding | {"neutral_profile": "FlashRam"}),  # the other roles say SramBanked
                 (candidate, binding | {"resolution_state": "unresolved", "matched_tuple": None,
                                        "effective_profile": "SramBanked"}),
                 # What a loose check let through: declared, a non-null tuple, no profiles.
                 (candidate, {k: binding[k] for k in ("manifest_digest", "input_digest", "resolution_state")}
                  | {"matched_tuple": False})]
        for field in binding:
            cases += [(candidate, binding | {field: value}) for value in (None, False, "0" * 64)]
            cases.append((candidate, {k: v for k, v in binding.items() if k != field}))
        for path, value in cases:
            run = json.loads(path.read_text())
            run.pop("save_binding", None)
            path.write_text(json.dumps(run | ({} if value is None else {"save_binding": value})))
            for cmd in ("analyze", "run"):
                with self.subTest(value=value, cmd=cmd), \
                        mock.patch.object(stage_d, "capture", side_effect=AssertionError("dispatched")):
                    self.assert_rejected(paired.Code.CAPTURE_STALE, cmd)
            candidate.write_text(declared)
            control.write_text(neutral)
        self.summary("analyze")

    def test_a_refusal_must_be_the_one_the_manifest_calls_for(self):
        listed, refused = (self.add_rom("cohort-01", "d2", "x", save=save) for save in ("declared", "none"))
        self.summary(rc=paired.EXIT_NOT_CONFIRMED)
        played, refusal = self.record("candidate", listed), self.record("candidate", refused)
        texts = played.read_text(), refusal.read_text()
        for path, text in ((played, texts[1]), (refusal, json.dumps(json.loads(texts[0]) | {
                "rom_sha256": self.allow["roms"][refused]["sha256"]}))):
            path.write_text(text)
            self.assert_rejected(paired.Code.CAPTURE_STALE, "analyze")
            played.write_text(texts[0])
            refusal.write_text(texts[1])
        self.summary("analyze", rc=paired.EXIT_NOT_CONFIRMED)

    def test_plan_rejections(self):
        self.add_rom("cohort-01", "d2", "d2")
        control, candidate = self.manifest["arms"]["control"], self.manifest["arms"]["candidate"]
        good = candidate["save_manifest_id"]
        other_binary = self.add_binary("build-2")
        for arm, change, code in (
            (candidate, {"save_manifest_id": None}, paired.Code.AXIS_UNCHANGED),
            (candidate, {"binary_sha": other_binary}, paired.Code.AXES_MIXED),
            (candidate, {"policy_id": self.policy["new"]}, paired.Code.AXES_MIXED),
            (candidate, {"save_manifest_id": "f" * 64}, paired.Code.SAVE_MANIFEST_NOT_ALLOWED),
            (candidate, {"save_manifest_id": "title"}, paired.Code.MANIFEST_INVALID),
            (control, {"save_manifest_id": self.add_save_manifest("b")}, paired.Code.MANIFEST_INVALID),
        ):
            with self.subTest(change=change):
                before = dict(arm)
                arm.update(change)
                self.assert_rejected(code)
                arm.clear()
                arm.update(before)
        del control["save_manifest_id"]
        self.assert_rejected(paired.Code.MANIFEST_INVALID)
        for axis in ("binary", "policy"):
            control["save_manifest_id"] = good
            self.manifest["axis"] = axis
            self.assert_rejected(paired.Code.MANIFEST_INVALID)

    def test_bad_manifest_content_stops_the_run_before_any_capture(self):
        self.add_rom("cohort-01", "d2", "d2")
        good = Path(self.allow["save_manifests"][self.manifest["arms"]["candidate"]["save_manifest_id"]]).read_text()
        for data in (b'{"schema": "v2"}', good.encode("utf-16"), good.encode("utf-16-le"), good.encode("utf-8-sig")):
            with self.subTest(data=data[:8]):
                self.allow["save_manifests"][sha(data)] = self.add_source("title-bad.json", data)
                self.manifest["arms"]["candidate"]["save_manifest_id"] = sha(data)
                self.assert_rejected(paired.Code.SAVE_MANIFEST_INVALID, "run")
                self.assertFalse((self.run_dir / "captures").exists())

    def test_other_axes_keep_their_summary_and_binding_shape(self):
        self.manifest = self.neutral_manifest
        rom = self.add_rom("cohort-01", "d2", "d2")
        s = self.summary()
        self.assertEqual(s["schema"], paired.SUMMARY_SCHEMA)
        self.assertEqual(set(s["overall"]["control"]["coverage"]),
                         {"planned", "matched", "scored", "timeout", "aborted", "missing", "unstable"})
        self.assertEqual(set(s["overall"]["control"]), {"identity", "seed", "coverage", "tiers", "blockers"})
        self.assertEqual(set(s["overall"]["control"]["identity"]),
                         {"binary_sha", "policy_id", "criteria_id", "scorer_id"})
        self.assertEqual(set(json.loads((self.record("control", rom).parent / "binding.json").read_text())),
                         {"schema", "arm", "role", "rom_sha256", "seconds", "mute_from_s", "cap_secs", "binary_sha",
                          "policy_id"})
        self.assertEqual(set(json.loads((self.run_dir / "rows.json").read_text())[0]["control"]), {"state", "verdict"})


class CaptureRejections(Fixture):
    def setUp(self):
        super().setUp()
        self.rom = self.add_rom("cohort-01", "d2", "d2")

    def edit(self, change) -> None:
        path = self.record("candidate", self.rom)
        run = json.loads(path.read_text())
        change(run)
        path.write_text(json.dumps(run))

    def test_probe_output_that_is_not_a_full_record(self):
        for act, code in (("junk", paired.Code.CAPTURE_MALFORMED), ("short", paired.Code.CAPTURE_MALFORMED),
                          ("wrong-policy", paired.Code.CAPTURE_STALE)):
            with self.subTest(act=act):
                self.manifest["cohorts"] = {}
                self.manifest["run_id"] = f"run-{len(self.allow['roms']):04}"
                self.add_rom("cohort-01", "d2", act)
                self.assert_rejected(code, "run")
                self.assertFalse((self.run_dir / "summary.json").exists())

    def test_edited_records(self):
        self.summary()
        original = self.record("candidate", self.rom).read_text()
        stale, malformed = paired.Code.CAPTURE_STALE, paired.Code.CAPTURE_MALFORMED
        for change, code in (
            (lambda r: r.update(rom_sha256="0" * 64), stale),
            (lambda r: r.update(rom_sha256=None), stale),
            (lambda r: r.update(cap_secs=901), stale),
            (lambda r: r.update(mute_from=0), stale),
            (lambda r: r.update(target_fields=1), stale),
            (lambda r: r.update(schema="other"), malformed),
            (lambda r: r.update(stopped_at_divergence=3), malformed),
            (lambda r: r["trace"]["polls"].pop(), malformed),
            (lambda r: r["trace"]["audio_nonzero"].pop(), malformed),
            (lambda r: r["trace"]["flags"].__setitem__(0, "3"), malformed),
            (lambda r: r["trace"]["holds"][0].pop("reads"), malformed),
            (lambda r: r.pop("trace"), malformed),
        ):
            self.edit(change)
            self.assert_rejected(code, "analyze")
            self.assertFalse((self.run_dir / "summary.json").exists(), "a rejection must drop the old summary")
            self.assertIn(self.rom, json.loads((self.run_dir / "rejected.json").read_text())["detail"])
            self.record("candidate", self.rom).write_text(original)
        self.summary("analyze")

    def test_captures_bound_to_other_inputs(self):
        self.summary()
        self.manifest["arms"]["candidate"]["policy_id"] = self.add_policy("newer")
        self.assert_rejected(paired.Code.CAPTURE_STALE, "run")

    def test_record_without_a_binding(self):
        self.summary()
        (self.record("control", self.rom).parent / "binding.json").unlink()
        self.assert_rejected(paired.Code.CAPTURE_STALE, "analyze")

    def test_symlink_or_loose_mode_in_the_run_directory(self):
        self.summary()
        record = self.record("control", self.rom)
        moved = self.src / "title-run.json"
        record.rename(moved)
        record.symlink_to(moved)
        self.assert_rejected(paired.Code.PRIVATE_PATH_UNSAFE, "run")
        record.unlink()
        moved.rename(record)
        record.chmod(0o644)
        self.assert_rejected(paired.Code.PRIVATE_PATH_UNSAFE, "analyze")

    def test_analyze_before_any_run(self):
        self.assert_rejected(paired.Code.NO_CAPTURES, "analyze")
        self.assertFalse((self.root / paired.RUNS_DIR).exists())

    def test_second_runner_is_refused(self):
        import fcntl
        self.summary()
        with open(self.run_dir / "lock", "rb") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assert_rejected(paired.Code.RUN_BUSY, "analyze")
        self.assertTrue((self.run_dir / "summary.json").exists())


class PanelBinding(Fixture):
    def setUp(self):
        super().setUp()
        self.kept = self.add_rom("cohort-01", "d2", "d2")
        self.loser = self.add_rom("cohort-01", "d2", "silent")
        self.other = self.add_rom("cohort-02", "silent", "d2")

    @property
    def panel(self) -> Path:
        return self.run_dir / "panel.json"

    def assert_panel_rejected(self) -> None:
        bound = self.panel.read_bytes() if self.panel.exists() else None
        for cmd in ("run", "analyze"):
            with mock.patch.object(stage_d, "capture", side_effect=AssertionError("dispatched")):
                self.assert_rejected(paired.Code.PANEL_MISMATCH, cmd)
            self.assertFalse((self.run_dir / "summary.json").exists())
            self.assertEqual(self.panel.read_bytes() if self.panel.exists() else None, bound)

    def test_a_captured_panel_cannot_change_under_its_run_id(self):
        self.summary(rc=paired.EXIT_NOT_CONFIRMED)
        kept, loser, other = self.kept, self.loser, self.other
        before = self.manifest["cohorts"]
        extra = self.add_rom("cohort-02", "d2", "d2")
        before["cohort-02"].remove(extra)
        for name, cohorts in (
            ("loser removed", {"cohort-01": [kept], "cohort-02": [other]}),
            ("cohorts swapped", {"cohort-01": [other], "cohort-02": [kept, loser]}),
            ("one moved", {"cohort-01": [kept], "cohort-02": [loser, other]}),
            ("cohort removed", {"cohort-02": [other]}),
            ("cohort renamed", {"cohort-01": [kept, loser], "cohort-03": [other]}),
            ("one added", {"cohort-01": [kept, loser], "cohort-02": [extra, other]}),
            ("loser replaced", {"cohort-01": [kept, extra], "cohort-02": [other]}),
        ):
            with self.subTest(name):
                self.manifest["cohorts"] = cohorts
                self.assert_panel_rejected()
        self.manifest["cohorts"] = before
        roms = self.allow["roms"]
        roms[kept], roms[loser] = roms[loser], roms[kept]
        with self.subTest("identities exchanged"):
            self.assert_panel_rejected()
        roms[kept], roms[loser] = roms[loser], roms[kept]
        self.summary("analyze", rc=paired.EXIT_NOT_CONFIRMED)
        self.manifest["cohorts"], self.manifest["run_id"] = {"cohort-01": [kept], "cohort-02": [other]}, "run-0002"
        self.assertTrue(self.summary()["overall"]["zero_loss_confirmed"])

    def test_captures_without_a_readable_panel(self):
        self.summary(rc=paired.EXIT_NOT_CONFIRMED)
        for text in (None, "{", "null", "{}"):
            with self.subTest(text=text):
                self.panel.unlink(missing_ok=True)
                if text is not None:
                    self.write_private(str(self.panel.relative_to(self.root)), text)
                self.assert_panel_rejected()

    def test_listing_order_and_source_paths_are_not_part_of_the_panel(self):
        self.summary(rc=paired.EXIT_NOT_CONFIRMED)
        first = self.out
        self.manifest["cohorts"] = {c: roms[::-1] for c, roms in reversed(self.manifest["cohorts"].items())}
        entry = self.allow["roms"][self.kept]
        entry["path"] = str(Path(entry["path"]).rename(self.src / "title-moved.z64"))
        for cmd in ("run", "analyze"):
            self.summary(cmd, rc=paired.EXIT_NOT_CONFIRMED)
            self.assertEqual(self.out, first)

    def test_bound_after_preflight_and_before_the_first_dispatch(self):
        rom = Path(self.allow["roms"][self.loser]["path"])
        data = rom.read_bytes()
        rom.write_bytes(data + b"    ")
        self.assert_rejected(paired.Code.CONTENT_MISMATCH, "run")
        self.assertFalse(self.panel.exists())
        self.assert_rejected(paired.Code.NO_CAPTURES, "analyze")
        rom.write_bytes(data)
        self.manifest["cohorts"]["cohort-01"].remove(self.loser)  # nothing was captured, so this is still allowed
        with mock.patch.object(stage_d, "capture", side_effect=lambda *a, **k: self.assertTrue(self.panel.exists())):
            self.summary(rc=paired.EXIT_NOT_CONFIRMED)
        self.assertEqual(json.loads(self.panel.read_text()), {
            "schema": paired.PANEL_SCHEMA,
            "cohorts": {c: {r: self.allow["roms"][r]["sha256"] for r in roms}
                        for c, roms in self.manifest["cohorts"].items()}})
        self.assertTrue(self.summary()["overall"]["zero_loss_confirmed"])

    def test_frozen_captures_can_be_rescored(self):
        self.summary(rc=paired.EXIT_NOT_CONFIRMED)
        criteria = self.src / "title-criteria.toml"
        criteria.write_text(paired.CRITERIA_PATH.read_text().replace("audio_fraction = 0.5", "audio_fraction = 0.0"))
        self.manifest |= {"criteria_id": sha(criteria.read_bytes()), "scorer_id": "c" * 64}
        with mock.patch.object(paired, "CRITERIA_PATH", criteria), \
                mock.patch.object(paired, "scorer_id", return_value="c" * 64), \
                mock.patch.object(stage_d, "capture", side_effect=AssertionError("dispatched")):
            for cmd in ("analyze", "run"):
                s = self.summary(cmd)["overall"]
                self.assertEqual(s["candidate"]["tiers"]["d2"], 3)
                self.assertEqual(s["candidate"]["identity"]["scorer_id"], "c" * 64)


class PlanRejections(Fixture):
    def setUp(self):
        super().setUp()
        self.rom = self.add_rom("cohort-01", "d2", "d2")

    def test_check_touches_no_input(self):
        for path in self.src.iterdir():
            path.unlink()
        self.assertEqual(self.command("check"), 0, self.err)
        self.assertEqual(json.loads(self.out), {"axis": "policy", "cohorts": {"cohort-01": 1}})

    def test_unlisted_inputs_are_refused_before_any_input_is_opened(self):
        with mock.patch.object(paired, "read_input", side_effect=AssertionError("opened an input")):
            self.manifest["cohorts"]["cohort-01"].append("rom-9999")
            self.assert_rejected(paired.Code.ROM_NOT_ALLOWED, "run")
            self.manifest["cohorts"]["cohort-01"].pop()
            for key, code in (("policy_id", paired.Code.POLICY_NOT_ALLOWED),
                              ("binary_sha", paired.Code.BINARY_NOT_ALLOWED)):
                arms = json.loads(json.dumps(self.manifest["arms"]))
                for arm in ("candidate",) if key == "policy_id" else paired.ARMS:
                    self.manifest["arms"][arm][key] = "a" * 64
                self.assert_rejected(code, "run")
                self.manifest["arms"] = arms
        self.assertFalse((self.root / paired.RUNS_DIR).exists())

    def test_axis_must_be_the_only_change(self):
        arms = self.manifest["arms"]
        arms["candidate"]["binary_sha"] = self.add_binary("build-2")
        self.assert_rejected(paired.Code.AXES_MIXED)
        arms["candidate"]["policy_id"] = arms["control"]["policy_id"]
        self.assert_rejected(paired.Code.AXIS_UNCHANGED)
        self.manifest["axis"] = "binary"
        self.assertEqual(self.command("check"), 0)
        arms["candidate"] = arms["control"]
        self.assert_rejected(paired.Code.AXIS_UNCHANGED)

    def test_instrument_pins(self):
        for key, code in (("criteria_id", paired.Code.CRITERIA_CHANGED), ("scorer_id", paired.Code.SCORER_CHANGED)):
            good, self.manifest[key] = self.manifest[key], "b" * 64
            self.assert_rejected(code)
            self.manifest[key] = good

    def test_cohorts_and_images_are_disjoint(self):
        self.manifest["cohorts"]["cohort-02"] = [self.rom]
        self.assert_rejected(paired.Code.COHORTS_OVERLAP)
        self.allow["roms"]["rom-0002"] = self.allow["roms"][self.rom]
        self.manifest["cohorts"]["cohort-02"] = ["rom-0002"]
        self.assert_rejected(paired.Code.DUPLICATE_INPUT)

    def test_manifest_shape(self):
        for key, value in (("schema", "x"), ("run_id", "../title"), ("axis", "criteria"), ("seed", True), ("seed", "1"),
                           ("criteria_id", "ABC"), ("arms", {}), ("cohorts", {}), ("cohorts", {"cohort-01": []}),
                           ("cohorts", {"title": [self.rom]}), ("cohorts", {"cohort-01": ["title"]}), ("extra", 1)):
            with self.subTest(key=key, value=value):
                self.manifest, good = self.manifest | {key: value}, self.manifest
                self.write_private("manifest.json", self.manifest)
                self.write_private("allow.json", self.allow)
                self.assertEqual(self.cli("check", "--manifest", "manifest.json", "--allowlist", "allow.json"), 1)
                self.assertEqual(self.err, "paired: rejected: manifest_invalid\n")
                self.manifest = good
        for text in ("{", '{"a": 1, "a": 2}', "[]"):
            self.write_private("manifest.json", text)
            self.assertEqual(self.cli("check", "--manifest", "manifest.json", "--allowlist", "allow.json"), 1)
            self.assertEqual(self.err, "paired: rejected: manifest_invalid\n")

    def test_allowlist_shape(self):
        for path in ("title.z64", str(self.src / ".." / "title.z64")):
            self.allow["roms"][self.rom]["path"] = path
            self.assert_rejected(paired.Code.ALLOWLIST_INVALID)

    def test_seed_of_either_policy(self):
        self.manifest["arms"]["candidate"]["policy_id"] = self.add_policy("new", seed=2)
        self.assert_rejected(paired.Code.SEED_MISMATCH, "run")
        self.assertFalse((self.run_dir / "captures").exists())

    def test_changed_or_redirected_sources(self):
        rom = Path(self.allow["roms"][self.rom]["path"])
        binary = Path(self.allow["binaries"][self.probe])
        for path in (binary, rom):
            data = path.read_bytes()
            path.write_bytes(data + b"    ")
            self.assert_rejected(paired.Code.CONTENT_MISMATCH, "run")
            path.unlink()
            self.assert_rejected(paired.Code.INPUT_UNREADABLE, "run")
            moved = self.src / "title-moved"
            moved.write_bytes(data)
            path.symlink_to(moved)
            self.assert_rejected(paired.Code.INPUT_UNREADABLE, "run")
            path.unlink()
            path.write_bytes(data)
        (self.root.parent / "title-alias").symlink_to(self.src)
        self.allow["roms"][self.rom]["path"] = str(self.root.parent / "title-alias" / rom.name)
        self.assert_rejected(paired.Code.INPUT_UNREADABLE, "run")
        self.assertFalse((self.run_dir / "captures").exists())

    def test_environment_that_changes_the_runtime_or_skips_the_pool(self):
        for name in ("FN64_RUN_SLOT", "FN64_WATCH_WRITE"):
            with mock.patch.dict(os.environ, {name: "off"}):
                self.assert_rejected(paired.Code.ENVIRONMENT_NOT_CLEAN, "run")
        with mock.patch.object(stage_d, "run_slot_prefix", side_effect=SystemExit("no cli")):
            self.assert_rejected(paired.Code.RUN_SLOT_REQUIRED, "run")

    def test_private_paths(self):
        self.command("check")
        outside = self.src / "title-manifest.json"
        outside.write_text(json.dumps(self.manifest))
        outside.chmod(0o600)
        (self.root / "link.json").symlink_to(outside)
        (self.root / "linkdir").symlink_to(self.src)
        for name in (str(outside), "../title-corpus/title-manifest.json", "link.json",
                     "linkdir/title-manifest.json", "absent.json", ""):
            with self.subTest(name=name):
                self.assertEqual(self.cli("check", "--manifest", name, "--allowlist", "allow.json"), 1)
                self.assertEqual(self.err, "paired: rejected: private_path_unsafe\n")
        (self.root / "manifest.json").chmod(0o640)
        self.assertEqual(self.cli("check", "--manifest", "manifest.json", "--allowlist", "allow.json"), 1)
        self.root.chmod(0o750)
        self.assert_rejected(paired.Code.PRIVATE_PATH_UNSAFE)

    def test_run_directory_behind_a_symlink(self):
        (self.root / paired.RUNS_DIR).symlink_to(self.src)
        self.assert_rejected(paired.Code.PRIVATE_PATH_UNSAFE, "run")

    def test_usage_errors_do_not_echo_arguments(self):
        for extra in (["--rom", str(self.src / "title-1.z64")], ["--load-ceiling", "24.5"], ["--load-ceiling", "nan"],
                      ["--load-ceiling", "0"], ["--max-parallel", "0"], ["--max-parallel", "7"]):
            self.assertEqual(self.command("run", *extra), paired.EXIT_USAGE)

    def test_unexpected_failure_keeps_its_traceback_private(self):
        with mock.patch.object(stage_d, "verdict", side_effect=RuntimeError(str(self.src))):
            self.assert_rejected(paired.Code.INTERNAL_ERROR, "run")
        self.assertIn("Traceback", json.loads((self.run_dir / "rejected.json").read_text())["detail"])


class Identities(unittest.TestCase):
    def test_rom_digest_ignores_byte_order(self):
        z64 = b"\x80\x37\x12\x40" + bytes(range(8))
        v64 = b"".join(bytes([z64[i + 1], z64[i]]) for i in range(0, len(z64), 2))
        n64 = b"".join(z64[i:i + 4][::-1] for i in range(0, len(z64), 4))
        self.assertEqual({paired.normalized_rom_sha256(d) for d in (z64, v64, n64)}, {sha(z64)})
        with self.assertRaises(paired.Reject):
            paired.normalized_rom_sha256(b"PK\x03\x04")

    def test_private_root_is_the_audit_directory(self):
        self.assertEqual(paired.PRIVATE_ROOT.parts[-4:], (".local", "state", "pm", "fn64-corpus-audit"))

    def test_ids_need_no_private_root(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(paired.main(["ids"], root=Path("/nonexistent")), 0)
        self.assertEqual(json.loads(out.getvalue())["scorer_id"], paired.scorer_id())


if __name__ == "__main__":
    unittest.main()
