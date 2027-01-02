"""nightly.py against a scratch home, a scratch ledger and a fake k10-probe.

    python3 tools/corpus-ledger/test_nightly.py
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import types
import threading
import time
import tomllib
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest import mock

TOOL = Path(__file__).resolve().parent
sys.path.insert(0, str(TOOL))
import nightly  # noqa: E402
import nightly_aot_parity  # noqa: E402
import nightly_perf  # noqa: E402
import nightly_stage_a  # noqa: E402
import nightly_cohort  # noqa: E402

REPO = TOOL.parent.parent
ROMS = [f"{c}" * 64 for c in "123"]
QUIET_LOAD = (1.0, 1.0, 1.0)
# The parent's mock ends at exec. Run the archived script with its original argv
# and import directory, setting load only in this test child.
STAGE_D_CHILD = f"""
import os, runpy, sys
sys.argv.pop(0)
if not sys.flags.safe_path:
    sys.path[0] = os.path.dirname(sys.argv[0])
os.getloadavg = lambda: {QUIET_LOAD}
runpy.run_path(sys.argv[0], run_name="__main__")
"""

# Prints what k10-probe prints: a `done:` line, or a panic with its counters.
# ROM 3 panics; with --force-guest-kernel ROM 1 renders nothing. Each call is logged.
FAKE_PROBE = r"""#!/bin/sh
echo "$@" >> "$(dirname "$0")/calls"
rom=""; gk=0; diag=""
while [ $# -gt 0 ]; do case "$1" in --rom) rom="$2"; shift;; --diag-census) diag="$2"; shift;; --force-guest-kernel) gk=1;; esac; shift; done
open='{"kind":"unmodeled","id":"read.pi_open_bus.dom2","tag":"hit","count":3}'
osc='{"kind":"os_call","id":"osRecvMesg_recomp","tag":"hit","count":100}'
vi='{"kind":"counter_read","id":"counter.read:04400010","tag":"hit","count":1},{"kind":"counter_read","id":"counter.read:04400010","tag":"stale","count":'
dpc='{"kind":"counter_read","id":"counter.read:04100010","tag":"stale","count":2},{"kind":"counter_read","id":"counter.read:04100010","tag":"advanced","count":4}'
if [ -n "$diag" ]; then case "$rom" in
  *rom1*) echo "{\"schema\":\"fn64.diag-census.v1\",\"armed\":true,\"entries\":[$open,$osc,${vi}3},$dpc,{\"kind\":\"refusal\",\"id\":\"read.mmio_unknown_register:0x04600014\",\"tag\":\"hit\",\"count\":1}],\"timing\":null}" > "$diag";;
  *rom2*) echo "{\"schema\":\"fn64.diag-census.v1\",\"armed\":true,\"entries\":[$open,${vi}1},{\"kind\":\"render_mode\",\"id\":\"rdp.draw:a|b\",\"tag\":\"refused\",\"count\":2},{\"kind\":\"render_mode\",\"id\":\"rdp.draw:c\",\"tag\":\"admitted\",\"count\":9}],\"timing\":null}" > "$diag";;
  *) echo "{" > "$diag";;
esac; fi
case "$rom" in
  *rom3*) echo "[fn64-k10-probe] panic_counters: vi_fields=40 vi_irqs=40 blank=true unique_presents=3 gfx_tasks=2 audio_tasks=1 first_gfx_field=30 first_nonuniform_field=-1" >&2
          printf 'thread main panicked at /x/crates/fn64-abi/src/a.rs:1:2:\nboom\n' >&2; exit 101;;
  *rom1*) if [ $gk = 1 ]; then g=0; n=-1; b=true; else g=9; n=5; b=false; fi
          echo "[fn64-k10-probe] done: vi_fields=600 vi_irqs=600 blank=$b unique_presents=9 gfx_tasks=$g audio_tasks=1 x=1 first_gfx_field=3 first_nonuniform_field=$n elapsed=10.00s fn64_sha=x dirty=false unsupported_presents=0 outcome=completed kernel_authority=host pump_thread_cpu_ms_per_field=$((2 + gk)).000";;
  *)      echo "[fn64-k10-probe] done: vi_fields=600 vi_irqs=600 blank=false unique_presents=9 gfx_tasks=4 audio_tasks=1 x=1 first_gfx_field=3 first_nonuniform_field=4 elapsed=10.00s fn64_sha=x dirty=false unsupported_presents=0 outcome=completed kernel_authority=guest pump_thread_cpu_ms_per_field=2.000";;
esac
"""

# build-aot-probe: refuses rom2, else writes FAKE_AOT as the binary and a receipt.
FAKE_GATE = r'''#!/usr/bin/env python3
import json, os, sys
assert sys.argv[1:] == ["gate-rom-recompile"], sys.argv
assert os.environ["FN64_CARGO_ARTIFACTS"] == os.environ["FAKE_ARTIFACTS"] and os.environ["FN64_RECOMPILE_JOBS"] == "2"
rom = os.environ["FN64_DISCOVER_ROM"]
refused = rom.endswith(os.environ["FAKE_REFUSE"])
report = {"unsupported_destinations": 3 if refused else 0, "internal_name": "A TITLE", "rustc_compiles": not refused}
open(os.environ["FN64_RECOMPILE_REPORT"], "w").write(json.dumps(report))
if refused:
    print(f"gate for {rom}\nFAILED: 3 unsupported destinations", file=sys.stderr)
sys.exit(1 if refused else 0)
'''

# fn64-stage-d: rom1 plays and leaves the title; rom2 panics at field 5000; rom3 freezes at field 6000, silent,
# and never leaves the title. Snapshots hold their dHash as text (the test reads it back).
FAKE_STAGE_D = r"""#!/usr/bin/env python3
import json, os, sys
args = [a for a in sys.argv[1:] if a != "--controller-pak"]
opt = dict(zip(args[0::2], args[1::2]))
rom = os.path.basename(opt["--rom"]).split(".")[0]
out, fields, snap = opt["--out-dir"], int(float(opt["--seconds"]) * 60), int(float(opt["--snap-every-s"]) * 60)
muted = opt.get("--mute-from-s") == "0"
end = 5000 if rom == "rom2" and not muted else fields
flags = [2 if rom == "rom3" and f >= 6000 else 3 for f in range(end)]
secs = end // 60
loud = rom != "rom3"
trace = {"frame": ["%016x" % f for f in range(end)], "flags": flags, "polls": [1] * end,
         "holds": [] if muted else [{"from": 180, "to": end, "buttons": 4096, "stick": [3, -2], "reason": "wander", "reads": 9}],
         "ai_buffers": list(range(1, secs + 1)), "audio_nonzero": [s * 100 if loud else 0 for s in range(1, secs + 1)],
         "si_dma": [0] * secs, "gfx_tasks": 5, "snaps": []}
for f in range(snap, end, snap):
    far = not muted and rom != "rom3" and f >= 4500
    open(os.path.join(out, "snap-%05d.png" % f), "w").write("hash:%d" % ((1 << 64) - 1 if far else f // snap % 2))
crash = {"location": "/x/crates/fn64-abi/src/boom.rs:10:5", "message": "boom at 0x1234", "field": end} if end < fields else None
save = None
if "--save-dir" in opt:
    # rom1 writes its SRAM file and reads it back on the next boot; rom2 and rom3 never touch it.
    cart = os.path.join(opt["--save-dir"], rom + ".sav")
    had = os.path.exists(cart)
    if rom == "rom1" and not muted:
        open(cart, "w").write("saved")
    save = {"save_type": "SramBanked", "written_at_start": had, "written_at_end": os.path.exists(cart),
            "reads": 4 if had else 0, "writes": 0 if had or rom != "rom1" else 2, "exit_flush": "ok", "pak": None}
json.dump({"schema": "fn64.stage-d.run.v1", "policy_sha256": "p" * 64, "target_fields": fields, "vi_fields": end,
           "mute_from": 0 if muted else None, "timed_out": False, "cap_kind": "thread_cpu", "crash": crash, "save": save, "trace": trace},
          open(os.path.join(out, "run.json"), "w"))
sys.exit(3 if crash else 0)
"""
# K10 replaying a field script: --fields fields at FAKE_MS_<romN> ms each.
FAKE_REPLAY = r"""#!/usr/bin/env python3
import json, os, sys
opt = dict(zip(sys.argv[1::2], sys.argv[2::2]))
rom = os.path.basename(opt["--rom"]).split(".")[0]
pads = json.load(open(opt["--field-replay"]))
n = int(opt["--fields"])
assert len(pads) == n and pads[180] == [4096, 3, -2] and pads[0] == [0, 0, 0], pads[:2]
# FAKE_PANIC_<rom>: "all" panics on every path, "aot" only as the AOT build (a copy not named replay),
# like a K10 replay that aborts before its first field: an empty record, then the panic.
mode = os.environ.get("FAKE_PANIC_" + rom, "")
if mode == "all" or (mode == "aot" and os.path.basename(sys.argv[0]) != "replay"):
    open(opt["--record"], "w").close()
    sys.stderr.write("thread 'main' (7) panicked at /w/crates/fn64-boot-harness/src/field_replay.rs:102:9:\n"
                     "assertion `left == right` failed: field replay requires one VI per pump\n  left: 0\n right: 1\n")
    sys.exit(101)
# FAKE_IDLE_<rom> set: one frame hash for every field, an idle screen.
idle = os.environ.get("FAKE_IDLE_" + rom)
json.dump({"path": "aot", "outcome": "completed", "vi_fields": n, "input_provenance":"unstamped diagnostic input",
           "frame_hashes": ["f" if idle else f"f{i}" for i in range(n)],
           "field_cpu_ns": [int(float(os.environ["FAKE_MS_" + rom]) * 1e6)] * n}, open(opt["--record"], "w"))
"""

FAKE_DISCOVER = r"""#!/usr/bin/env python3
import json, os, shutil, sys
a = sys.argv[1:]
assert a[0] == "build-aot-probe", a
opt = dict(zip(a[1::2], a[2::2]))
base = {"fn64_sha": os.environ["FAKE_SHA"], "profile": opt["--profile"]}
if "rom2" in opt["--rom"]:
    print(json.dumps({**base, "status": "refused", "reason": "2 unsupported destinations"})); sys.exit(1)
shutil.copy(os.environ["FAKE_AOT"], opt["--out"]); os.chmod(opt["--out"], 0o700)
print(json.dumps({**base, "status": "built", "units": 3, "build_secs": 1.5}))
"""
# The AOT binary: 600 fields at FAKE_MS_<romN> ms each, written to --record.
FAKE_AOT = r"""#!/usr/bin/env python3
import hashlib, json, os, sys
opt = dict(zip(sys.argv[1::2], sys.argv[2::2]))
rom = os.path.basename(opt["--rom"]).split(".")[0]
ms = float(os.environ["FAKE_MS_" + rom])
pads = hashlib.sha256(open(opt["--field-replay"], "rb").read()).hexdigest()
json.dump({"path": "aot", "fn64_sha": os.environ["FAKE_SHA"], "profile": os.environ["FAKE_PRESET"], "outcome": "completed",
           "input_provenance": "unstamped diagnostic input", "rom_sha256": os.environ["FAKE_ROMSHA_" + rom], "field_replay_sha256": pads, "vi_fields": 600, "vi_irqs": 600,
           "gfx_tasks": 9, "audio_tasks": 3, "unique_presents": 40, "frame_hashes": ["f"] * 600,
           "field_cpu_ns": [int(ms * 1e6)] * 600}, open(opt["--record"], "w"))
"""
# xctrace record runs the target; export writes a cpu-profile table whose leaves depend on the ROM.
FAKE_XCRUN = r"""#!/usr/bin/env python3
import os, subprocess, sys
a = sys.argv[1:]
assert a[0] == "xctrace", a
if a[1] == "record":
    out = a[a.index("--output") + 1]
    cmd = a[a.index("--launch") + 2:]
    os.makedirs(out)
    open(os.path.join(out, "rom"), "w").write(os.path.basename(cmd[cmd.index("--rom") + 1]))
    with open(os.environ["FAKE_LAUNCHED"], "a") as f:
        f.write(f"{cmd[0]} {cmd[cmd.index('--rom') + 1]} {os.path.exists(cmd[0])}\n")
    sys.exit(subprocess.run(cmd).returncode)
src, dst = a[a.index("--input") + 1], a[a.index("--output") + 1]
leaves = {"rom1": [("write_tracking", 60), ("0x1000", 30), ("0x2000", 10)],
          "rom3": [("dispatch", 50), ("write_tracking", 50)]}[open(os.path.join(src, "rom")).read().split(".")[0]]
rows = "".join(f'<row><process fmt="x (1)"/><cycle-weight>{w}</cycle-weight><tagged-backtrace><backtrace>'
               f'<frame name="{n}"><binary name="x"/></frame></backtrace></tagged-backtrace></row>' for n, w in leaves)
open(dst, "w").write(f"<trace-query-result>{rows}</trace-query-result>")
"""


def _speed(job, night, sha: str, env: dict, tools):
    """One cohort full_speed measurement of a ROM's recorded play run, under extra FAKE_* env."""
    entry = next(e for e in night.index() if e["sha256"] == sha)
    play = json.loads((job.jdir / sha[:12] / "play" / "run.json").read_text())
    with mock.patch.dict(os.environ, env):
        return job.speed(entry, Path(entry["path"]), play, 60, tools, night.src())


class NightlyCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.home = root / "nightly"
        self.ldir = root / "ledger"
        for name in ("HOME", "QUEUE", "ALERTS", "COHORT_DIR"):
            path = {"HOME": self.home, "QUEUE": self.home / "queue.json", "ALERTS": self.home / "alerts.jsonl",
                    "COHORT_DIR": root / "cohort"}[name]
            patcher = mock.patch.object(nightly, name, path)
            patcher.start()
            self.addCleanup(patcher.stop)
        self.probe = root / "bin" / "fn64-k10-probe"
        self.probe.parent.mkdir()
        self.probe.write_text(FAKE_PROBE)
        self.probe.chmod(0o755)
        roms = root / "roms"
        roms.mkdir()
        entries = []
        for i, sha in enumerate(ROMS, 1):
            (roms / f"rom{i}.z64").write_bytes(b"x")
            entries.append({"sha256": sha, "path": str(roms / f"rom{i}.z64")})
        index = root / "index.json"
        index.write_text(json.dumps({"entries": entries}))
        self.reel = root / "reel"
        env = {"FN64_LEDGER_INDEX": str(index), "FN64_RUN_SLOT": "off", "FN64_NIGHTLY_QUIET": "1",
               "FN64_NIGHTLY_REEL_ROOT": str(self.reel), "FN64_NIGHTLY_REEL_REF": "HEAD"}
        run_command = nightly.Night.run_command

        def run_test_command(night, job, cmd, cwd, env=None):
            if job["kind"] == "stage-d":
                self.assertEqual(cmd[:2], [sys.executable, str(cwd / "tools/stage-d/stage_d.py")])
                self.assertIn("--load-ceiling", cmd)
                self.assertEqual(cmd[cmd.index("--load-ceiling") + 1], str(night.q["load_ceiling"]))
                cmd = [cmd[0], "-c", STAGE_D_CHILD, *cmd[1:]]
            return run_command(night, job, cmd, cwd, env)

        self.enterContext(mock.patch.dict(os.environ, env))
        self.enterContext(mock.patch.object(nightly.os, "getloadavg", lambda: QUIET_LOAD))
        self.enterContext(mock.patch.object(nightly, "POLL_S", 0.05))
        self.enterContext(mock.patch.object(nightly.Night, "run_command", run_test_command))
        self.sha = subprocess.run(["git", "-C", str(REPO), "rev-parse", "HEAD"], capture_output=True, text=True,
                                  check=True).stdout.strip()

    def tearDown(self):
        self.tmp.cleanup()

    def queue(self, jobs, **over):
        q = {**nightly.DEFAULT_QUEUE, "max_slots": 2, "jobs": jobs, **over}
        nightly.private_dir(nightly.HOME)
        nightly.write_json(nightly.QUEUE, q)
        return q

    def night(self, date="t1", jobs=None):
        ns = argparse.Namespace(repo=str(REPO), ledger_dir=str(self.ldir), summary=None, roms=None, jobs=jobs,
                                deadline=None, sha=self.sha)
        night = nightly.Night(ns, nightly.load_queue(), date)
        night.state.setdefault("binaries", {})["k10-probe"] = str(self.probe)
        night.save()
        return night


class StageDGateTests(unittest.TestCase):
    def test_wrapped_driver_has_the_same_import_path_as_a_direct_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            script = root / "tools/stage-d/probe.py"
            script.parent.mkdir(parents=True)
            script.write_text("import sys\nprint(sys.path)\n")
            direct = subprocess.check_output([sys.executable, script], cwd=root)
            wrapped = subprocess.check_output([sys.executable, "-c", STAGE_D_CHILD, script], cwd=root)
            self.assertEqual(wrapped, direct)

    def test_waits_at_or_above_the_nightly_ceiling_and_resumes_below_it(self):
        with mock.patch.object(sys, "path", [str(REPO / "tools/stage-d"), *sys.path]):
            import stage_d

        for loads in ((23.99,), (24, 23.99), (25, 24, 23.99)):
            with self.subTest(loads=loads):
                gate = stage_d.Gate(max_parallel=1, load_ceiling=nightly.DEFAULT_QUEUE["load_ceiling"])
                host = mock.Mock()
                host.getloadavg.side_effect = [(load, 1.0, 1.0) for load in loads]
                with mock.patch.object(stage_d.os, "getloadavg", host.getloadavg), \
                        mock.patch.object(stage_d.time, "sleep", host.sleep):
                    gate.acquire()
                    gate.release()
                self.assertEqual(host.mock_calls, [mock.call.getloadavg()] +
                                 [mock.call.sleep(15), mock.call.getloadavg()] * (len(loads) - 1))


class NightlyTests(NightlyCase):
    def test_the_default_perf_preset_is_one_build_aot_probe_accepts(self):
        src = (REPO / "crates/fn64-discover/src/commands/gate_rom_recompile/build_profile.rs").read_text()
        body = re.search(r"enum BuildProfile \{(.*?)\}", src, re.S).group(1)
        names = {"-".join(re.findall(r"[A-Z][a-z0-9]*", v)).lower() for v in re.findall(r"^\s*(\w+),", body, re.M)}
        self.assertIn("play-o3-thin", names)
        self.assertIn(nightly.PERF_PRESET, names)
        self.assertEqual([j["preset"] for j in nightly.DEFAULT_QUEUE["jobs"] if j["kind"] == "perf"], [nightly.PERF_PRESET])

    def test_launchd_runs_python_directly_and_the_boot_script_runs_origin_mains_tick(self):
        import plistlib
        root = Path(self.tmp.name)
        origin, repo = root / "origin", root / "clone"
        git = lambda *a, cwd=None: subprocess.run(["git", *a], cwd=cwd, check=True, capture_output=True)
        git("init", "-q", "-b", "main", str(origin))
        (origin / "tools/corpus-ledger").mkdir(parents=True)
        (origin / "tools/corpus-ledger/nightly.py").write_text("import sys; print('main tick', sys.argv[1:])\n")
        git("add", "-A", cwd=origin)
        git("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "x", cwd=origin)
        git("clone", "-q", str(origin), str(repo))
        plist = plistlib.loads(nightly.plist_text(repo).encode())
        self.assertEqual(plist["ProgramArguments"], [nightly.PYTHON, str(nightly.BOOT), str(repo)])
        self.assertEqual(plist["WorkingDirectory"], str(nightly.HOME))
        self.assertIsNotNone(shutil.which("cargo", path=plist["EnvironmentVariables"]["PATH"]))
        boot = root / "home" / "nightly-boot.py"
        boot.parent.mkdir()
        boot.write_text(nightly.BOOT_TEXT)
        out = subprocess.run([sys.executable, str(boot), str(repo)], capture_output=True, text=True, check=True).stdout
        self.assertEqual(out.strip(), f"main tick ['tick', '--repo', '{repo}']")

    def test_a_census_row_carries_a_combiner_refusals_selector_past_the_cut(self):
        sys.path.insert(0, str(TOOL))
        import signature
        head = "triangle combiner admission evaluates only TEXEL0/ONE/ZERO color inputs (plus " + "x" * 300 + "); "
        probe = Path(self.tmp.name) / "combiner-probe"
        probe.write_text(f"#!/bin/sh\nprintf 'thread main panicked at /x/crates/fn64-abi/src/a.rs:1:2:\\n{head}slot D selects Shade\\n' >&2\nexit 101\n")
        probe.chmod(0o755)
        entry = {"sha256": ROMS[0], "path": "/x/rom1.z64"}
        row = nightly.census_row(probe, entry, [], self.sha, None, signature.combiner_selector)
        self.assertEqual(len(row["panic_msg"]), 300)
        self.assertEqual(row["combiner_selector"], "color slot D selects Shade")
        self.assertNotIn("combiner_selector", nightly.census_row(self.probe, {**entry, "path": "rom3"}, [], self.sha))

    def test_queue_entries_are_checked_loudly(self):
        bad = [
            ([{"id": "x", "kind": "census", "priority": 1, "enabled": True}, {"id": "x", "kind": "census", "priority": 2}], "repeated"),
            ([{"id": "c", "kind": "command", "priority": 1, "enabled": True, "argv": None}], "needs argv"),
            ([{"id": "c", "kind": "reel", "priority": 1}], "kind must be"),
            ([{"id": "c", "kind": "census", "priority": 1, "diff_against": "nope"}], "unknown job"),
            ([{"id": "c", "kind": "census", "priority": 1, "roms_file": "subset.json"}], "roms_file"),
            ([{"id": "c", "kind": "stage-d", "priority": 1, "roms_file": "/x/subset.json"}], "roms_file"),
        ]
        for jobs, msg in bad:
            self.queue(jobs)
            with self.assertRaisesRegex(nightly.NightlyError, msg):
                nightly.load_queue()
        self.queue([], max_slots=0)
        with self.assertRaisesRegex(nightly.NightlyError, "max_slots"):
            nightly.load_queue()
        # Without max_slots the night runs as many probes as the run pool has slots.
        q = {k: v for k, v in self.queue([]).items() if k != "max_slots"}
        nightly.write_json(nightly.QUEUE, q)
        with mock.patch.object(nightly, "run_pool_capacity", return_value=12) as cap:
            self.assertEqual(self.night("slots").slots, 12)
            self.queue([])
            self.assertEqual(self.night("slots2").slots, 2)
        self.assertEqual(cap.call_count, 1)
        nightly.QUEUE.unlink()
        self.assertEqual(nightly.load_queue()["jobs"], nightly.DEFAULT_QUEUE["jobs"])

    def test_a_census_arm_with_roms_file_runs_only_the_roms_it_names(self):
        subset = Path(self.tmp.name) / "subset.json"
        subset.write_text(json.dumps({"roms": [ROMS[1][:12], ROMS[2]]}))
        self.queue([
            {"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "args": [],
             "record": {"kind": "census-600f", "scope": "main"}},
            {"id": "census-sub", "kind": "census", "priority": 20, "enabled": True, "args": ["--x"],
             "diff_against": "census-default", "roms_file": str(subset),
             "record": {"kind": "census-600f", "scope": "candidate", "label": "sub"}},
        ])
        night = self.night()
        self.assertEqual([e["sha256"] for e in night.census_entries(night.jobs()[1])], ROMS[1:])
        self.assertEqual(night.census_entries(night.jobs()[0]), night.index())
        self.assertTrue(night.run())
        rows = (night.dir / "census-sub" / "census-600f.jsonl").read_text().splitlines()
        self.assertEqual(sorted(json.loads(r)["sha256"] for r in rows), ROMS[1:])
        self.assertIn("2 ROMs in both arms.", (night.dir / "report.md").read_text())
        subset.write_text(json.dumps({"roms": ["f" * 12]}))
        with self.assertRaisesRegex(nightly.NightlyError, "names 0 ROMs"):
            night.census_entries(night.jobs()[1])

    def test_census_resumes_records_and_reports_with_the_ab_arm(self):
        self.queue([
            {"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "args": [], "diag_census": True,
             "record": {"kind": "census-600f", "scope": "main"}},
            {"id": "census-gk", "kind": "census", "priority": 20, "enabled": True, "args": ["--force-guest-kernel"], "diag_census": True,
             "diff_against": "census-default", "record": {"kind": "census-600f", "scope": "candidate", "label": "forced-guest"}},
        ])
        night = self.night()
        rows_path = night.dir / "census-default" / "census-600f.jsonl"
        rows_path.parent.mkdir(mode=0o700)
        # A night that died after one ROM: the resumed run does not repeat it.
        diag = nightly.private_dir(rows_path.parent / "diag-census") / f"{ROMS[0]}.json"
        first = nightly.census_row(self.probe, night.index()[0], [], self.sha, diag)
        rows_path.write_text(json.dumps(first) + "\n")
        self.assertTrue(night.run())
        calls = (self.probe.parent / "calls").read_text().splitlines()
        self.assertEqual(len(calls), 1 + 2 + 3, calls)
        rows = {r["sha256"]: r for r in map(json.loads, rows_path.read_text().splitlines())}
        self.assertEqual(sorted(rows), ROMS)
        self.assertEqual((rows[ROMS[2]]["counters_from"], rows[ROMS[2]]["rc"], rows[ROMS[2]]["panic_loc"]),
                         ("panic_hook", 101, "fn64-abi/src/a.rs:1:2"))
        self.assertNotIn(str(night.index()[0]["path"]), rows_path.read_text())
        st = json.loads((night.dir / "state.json").read_text())
        self.assertEqual([st["jobs"][j]["status"] for j in ("census-default", "census-gk")], ["done", "done"])
        report = (night.dir / "report.md").read_text()
        self.assertIn("| C | 0 | 3 | +3 |", report)
        self.assertIn("| NU | 0 | 2 | +2 |", report)
        self.assertIn("## A/B: census-gk vs census-default (runs #1 -> #2)", report)
        self.assertIn("| C | 0 | 1 | 2 |", report)
        self.assertIn("| NU | 0 | 1 | 2 |", report)
        self.assertIn("| B | 0 | 0 | 3 |", report)
        self.assertIn("median 1.250 over 2 ROMs measured in both", report)
        self.assertIn("## Impact queue (top 15)", report)
        impact = json.loads((night.dir / "impact-queue.json").read_text())
        self.assertEqual((impact["schema"], impact["fn64_sha"]), ("fn64.corpus-impact-queue.v1", self.sha))
        self.assertEqual(json.loads((self.home / "impact-queue.json").read_text()), impact)
        top = impact["queue"][0]
        self.assertEqual((top["rom_sha12"], top["by_block"]["boot"] + top["by_block"]["draw"] + top["by_block"]["late"]),
                         ([ROMS[2][:12]], 1))
        self.assertIn(f"| 1 | {top['weighted_reach']} | 1 |", report)
        self.assertIn("already GuestKernel (expected ties): 1, of which moved: 0", report)
        self.assertIn(f"- {ROMS[0][:12]} C lost, NU lost", report)
        self.assertEqual((rows[ROMS[0]]["kernel_authority"], rows[ROMS[0]]["pump_thread_cpu_ms_per_field"]), ("host", 2.0))
        import sqlite3
        runs = sqlite3.connect(self.ldir / "ledger.sqlite").execute("SELECT label, flags FROM runs ORDER BY run_id").fetchall()
        self.assertEqual(runs, [("nightly-t1-census-default", ""), ("nightly-t1-forced-guest", "--force-guest-kernel")])
        self.assertIn("1 ROMs: `crates/fn64-abi/src/a.rs:1", report)
        # The unmodeled census: the work-queue kinds ranked by ROM count, context kinds left out.
        self.assertEqual([r["diag_census_status"][:8] for r in map(rows.get, ROMS)], ["collecte", "collecte", "corrupt:"])
        self.assertIn("Censuses collected for 2 of 3 ROMs (1 missing or corrupt)", report)
        self.assertIn(f"| 1 | unmodeled | `read.pi_open_bus.dom2` | 2 | NU | 6 | {ROMS[0][:12]}, {ROMS[1][:12]} |", report)
        self.assertIn(f"| 2 | refusal | `read.mmio_unknown_register:0x04600014` | 1 | NU | 1 | {ROMS[0][:12]} |", report)
        self.assertIn(f"| 3 | render_mode | `rdp.draw:a\\|b` | 1 | NU | 2 | {ROMS[1][:12]} |", report)
        self.assertNotIn("osRecvMesg", report)
        self.assertNotIn("rdp.draw:c", report)
        # Frozen registers: VI_CURRENT never advanced in two ROMs; DPC_CLOCK advanced, so it is not listed.
        self.assertIn(f"| VI_CURRENT | `counter.read:04400010` | 2 | 4 | 6 | {ROMS[0][:12]}, {ROMS[1][:12]} |", report)
        self.assertNotIn("| DPC_CLOCK |", report)
        ranked = json.loads((night.dir / "unmodeled-rank.json").read_text())
        self.assertEqual((ranked["path"], len(ranked["ids"])), ("dynamic", 3))
        self.assertIn("--diag-census", (self.probe.parent / "calls").read_text())
        self.assertFalse((night.dir / "FAILED").exists())
        # The arm's drop is in the A/B section, never in regressions.jsonl.
        log = self.ldir / "regressions.jsonl"
        self.assertFalse(log.exists() and log.read_text().strip())
        # Recording is idempotent across a tick that died before saving the run id.
        st["jobs"]["census-default"].pop("run_id")
        night.state = st
        night.record(night.q["jobs"][0], rows_path, flags="", binary=None, knobs="x")
        self.assertEqual(night.job_state("census-default")["run_id"], st["jobs"]["census-gk"]["run_id"] - 1)

    def test_another_hosts_main_census_is_evidence_only_in_the_counts_and_the_regressions(self):
        import ledger

        lit = self.ldir.parent / "elsewhere.jsonl"
        lit.write_text("".join(json.dumps({"sha256": r, "rc": 0, "vi_irqs": 600, "gfx_tasks": 9, "blank": False,
                                           "first_nonuniform_field": 5}) + "\n" for r in ROMS))
        self.assertEqual(ledger.main(["--dir", str(self.ldir), "--no-summary", "record", "--kind", "census-600f", "--sha",
                                      self.sha, "--host", "elsewhere", "--no-html", str(lit)]), 0)
        self.queue([{"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "args": [],
                     "diag_census": True, "record": {"kind": "census-600f", "scope": "main"}}])
        night = self.night()
        self.assertTrue(night.run())
        report = (night.dir / "report.md").read_text()
        self.assertIn("| C | 0 | 3 | +3 |", report)
        self.assertIn("| NU | 0 | 2 | +2 |", report)
        self.assertIn("Evidence only, not in these counts: 1 main run(s).\n- recorded on elsewhere, not the census host: #1", report)
        self.assertIn("None logged for tonight's runs.", report)

    def test_a_watched_rom_that_reproduces_names_its_bisect_range(self):
        import ledger

        good = self.ldir.parent / "good.jsonl"
        good.write_text(json.dumps({"sha256": ROMS[2], "rc": 0, "vi_irqs": 600, "vi_fields": 600, "gfx_tasks": 2,
                                    "blank": True, "first_nonuniform_field": -1}) + "\n")
        prev = subprocess.run(["git", "-C", str(REPO), "rev-parse", "HEAD~1"], capture_output=True, text=True,
                              check=True).stdout.strip()
        self.assertEqual(ledger.main(["--dir", str(self.ldir), "--no-summary", "record", "--kind", "census-600f", "--sha",
                                      prev, "--no-html", str(good)]), 0)
        self.queue([{"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "args": [],
                     "diag_census": True, "record": {"kind": "census-600f", "scope": "main"}}],
                   watch=[{"rom": ROMS[2][:16], "good_run": 1, "note": "HostKernel only"},
                          {"rom": ROMS[0][:12], "good_run": 1}])
        night = self.night()
        self.assertTrue(night.run())
        report = (night.dir / "report.md").read_text()
        self.assertIn(f"- {ROMS[2][:12]} (HostKernel only): REPRODUCES, fields 600 -> 40 at stage C (run #1 -> #2); now: ",
                      report)
        self.assertIn(f"Bisect target: {prev[:12]}..{self.sha[:12]} (1 main commit(s); first bad in run #2).", report)
        self.assertIn(f"- {ROMS[0][:12]}: run #1 has no row for it; fix the watch entry.", report)
        self.assertIn("## Crashes (default census, rc not 0, by first-failure signature)\n\n1 ROMs in 1 signature(s).\n\n"
                      f"1. 1 ROMs: `crates/fn64-abi/src/a.rs:1 | boom`\n   - {ROMS[2][:12]}: rc 101, 40 fields\n", report)
        # A resolved entry is still checked; `report` rewrites the night's report with the current queue and code.
        self.queue([{"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "args": [],
                     "diag_census": True, "record": {"kind": "census-600f", "scope": "main"}}],
                   watch=[{"rom": ROMS[2][:16], "good_run": 1, "resolved": "cf5ad4988"}])
        self.assertEqual(nightly.main(["report", "--date", night.dir.name, "--repo", str(REPO),
                                       "--ledger-dir", str(self.ldir)]), 0)
        report = (night.dir / "report.md").read_text()
        self.assertIn(f"- {ROMS[2][:12]}: RECURS despite its fix cf5ad4988, fields 600 -> 40 at stage C", report)
        self.assertNotIn(ROMS[0][:12] + ": run #1", report)
        # An early report of a night still running: written elsewhere, without the lock, `after` so far.
        state = night.dir / "state.json"
        st = json.loads(state.read_text())
        state.write_text(json.dumps({k: v for k, v in st.items() if k not in ("board_after", "finished_at")}))
        early = night.dir.parent / "early.md"
        lock = nightly.take_lock()
        self.addCleanup(lock.close)
        self.assertEqual(nightly.main(["report", "--date", night.dir.name, "--repo", str(REPO),
                                       "--ledger-dir", str(self.ldir), "--out", str(early)]), 0)
        self.assertIn("Early report: the night is still running", early.read_text())
        self.assertIn("## Crashes", early.read_text())
        self.assertEqual((night.dir / "report.md").read_text(), report)
        self.assertEqual(nightly.main(["report", "--date", night.dir.name, "--repo", str(REPO),
                                       "--ledger-dir", str(self.ldir)]), 2)
        self.queue([], watch=[{"rom": ROMS[2][:12], "good_run": 1, "resolved": "not-a-sha"}])
        with self.assertRaisesRegex(nightly.NightlyError, "watch entry"):
            nightly.load_queue()
        self.queue([], watch=[{"rom": "XYZ", "good_run": 1}])
        with self.assertRaisesRegex(nightly.NightlyError, "watch entry"):
            nightly.load_queue()

    def test_pin_clusters_and_approved_drift_read_the_reel_and_never_write_it(self):
        sys.path.insert(0, str(TOOL.parent / "corpus-reel"))
        import approvals
        import pins

        prev = subprocess.run(["git", "-C", str(REPO), "rev-parse", "HEAD~1"], capture_output=True, text=True,
                              check=True).stdout.strip()
        frames = self.reel / "frames"
        frames.mkdir(parents=True)
        roms = []
        for i, (sha, tier) in enumerate(zip(ROMS, ("D1", "D0", "none"))):
            refs = []
            for name in ("r-first", "r-last"):
                (frames / f"{sha[:12]}-{name}.jpg").write_bytes(f"frame {i} {name}".encode())
                refs.append({"name": name, "label": name, "path": f"frames/{sha[:12]}-{name}.jpg", "source": f"cap{i}",
                             "field": 100, "fn64_sha": self.sha})
            roms.append({"key": sha, "id": sha[:12], "title": f"Title {i}", "stages": {"A": True, "B": True, "C": True, "NU": True},
                         "d_tier": tier, "blocker": "static_screen", "frame_state": "frame", "first": "r-first",
                         "steady": "r-last", "frames": refs})
        (self.reel / "library.json").write_text(json.dumps({"schema": "fn64.corpus-library.v2", "built_at": "T0", "roms": roms}))
        store = pins.PinStore(self.reel / "pins.jsonl")
        for n, sha in enumerate(ROMS):
            store.create(f"pin-0000000{n}", {"rom_sha12": sha[:12], "capture": "cap", "frame": "r-first", "field": 100,
                                             "x": 0.5, "y": 0.5, "kind": "press",
                                             "payload": {"button": "A", "after_s": None, "when_screen_shows": True}})
        for n, sha in enumerate(ROMS[:2], 3):
            store.create(f"pin-0000000{n}", {"rom_sha12": sha[:12], "capture": "cap", "frame": "r-last", "field": 100,
                                             "x": 0.5, "y": 0.5, "kind": "visual_bug",
                                             "payload": {"category": "wrong-colour", "severity": "high", "note": "Title 0 sky"}})
        store.update("pin-00000004", {"status": "resolved"})
        appr = approvals.ApprovalStore(self.reel / "approvals.jsonl")
        flat = "0000000000000000"
        for n, (sha, frame, tier) in enumerate([(ROMS[0], "r-first", "D1"), (ROMS[1], "r-first", "D0"),
                                                (ROMS[2], "r-first", "none"), (ROMS[0], "r-last", "D2")]):
            data = (frames / f"{sha[:12]}-{frame}.jpg").read_bytes()
            appr.approve(f"appr-0000000{n}", {"rom_sha12": sha[:12], "capture": "cap", "fn64_sha": prev, "frame": frame,
                                              "field": 100, "content_sha256": hashlib.sha256(data).hexdigest(),
                                              "phash": flat, "d_tier": tier})
        (frames / f"{ROMS[1][:12]}-r-first.jpg").write_bytes(b"near")
        (frames / f"{ROMS[2][:12]}-r-first.jpg").write_bytes(b"far")
        fake = self.probe.parent / "ffmpeg"
        fake.write_text("#!/usr/bin/env python3\nimport sys\ndata = open(sys.argv[sys.argv.index('-i') + 1], 'rb').read()\n"
                        "g = list(range(72))\nif data == b'far': g.reverse()\nif data == b'near': g[0], g[1] = 1, 0\n"
                        "sys.stdout.buffer.write(bytes(g))\n")
        fake.chmod(0o755)
        logs = {p: p.read_bytes() for p in (self.reel / "pins.jsonl", self.reel / "approvals.jsonl")}
        self.queue([{"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "args": [],
                     "diag_census": True, "record": {"kind": "census-600f", "scope": "main"}}])
        night = self.night()
        with mock.patch.dict(os.environ, {"FN64_REEL_FFMPEG": str(fake)}):
            self.assertTrue(night.run())
        report = (night.dir / "report.md").read_text()
        self.assertIn("4 open pins on 3 ROMs in 2 clusters", report)
        self.assertIn("| 1 | press / A / screen: static_screen | Stage D explorer rule | 3 | 3 | `screen: static_screen` (3) | 1 |", report)
        self.assertIn("| 2 | visual_bug / wrong-colour | render/runtime ticket | 1 | 1 | `no signature` (1) |  |", report)
        self.assertIn("- Ready to file: cluster 1, `screen: static_screen` on 3 ROMs (Stage D explorer rule); "
                      "draft `pin-tickets/01-01.md`.", report)
        draft = night.dir / "pin-tickets" / "01-01.md"
        self.assertEqual(draft.stat().st_mode & 0o777, 0o600)
        self.assertNotIn("Title", draft.read_text())
        self.assertIn(f"| {ROMS[2][:12]} | 1 | r-first (100 @ {self.sha[:12]}) |", draft.read_text())
        self.assertIn(f"- 1: {ROMS[2][:12]} [C; Stage D none; static_screen] crates/fn64-abi/src/a.rs", report)
        self.assertIn("4 approved frames against the library built T0: unchanged 2; perceptual match, other bytes 1 "
                      "(informational); missing 0; regression candidates 2 (perceptual mismatch 1, tier drop 1).", report)
        self.assertIn(f"- REGRESSION CANDIDATE {ROMS[2][:12]} frame r-first: 64 of 64 hash bits differ; range "
                      f"{prev[:12]}..{self.sha[:12]}, 1 main commit(s).", report)
        self.assertIn(f"- REGRESSION CANDIDATE {ROMS[0][:12]} frame r-last: Stage D D2 -> D1;", report)
        self.assertIn(f"- {ROMS[1][:12]} frame r-first: perceptual match, 1 bits.", report)
        self.assertIn("Approved frames whose ROM's Stage D tier dropped since approval: 1.", report)
        self.assertNotIn("None logged for tonight's runs.", report)
        self.assertEqual({p: p.read_bytes() for p in logs}, logs)
        # A log that does not parse is an alert and an ERROR line, not a quiet empty section.
        with open(self.reel / "pins.jsonl", "a") as f:
            f.write('{"schema": "nope"}\n')
        nightly.write_report(night)
        self.assertIn("ERROR: the corpus reel's library, pins or approvals", (night.dir / "report.md").read_text())
        self.assertIn("do not read", nightly.ALERTS.read_text())
        self.assertFalse((night.dir / "FAILED").exists())

    def test_cluster_counts_name_the_index_files_behind_byte_order_twins(self):
        twin = {"a1": "a", "a2": "a", "b1": "b"}
        state = types.SimpleNamespace(raw=types.SimpleNamespace(results={7: dict.fromkeys(twin, {})}),
                                      key_of=lambda r: twin.get(r, r))
        self.assertEqual(nightly.rom_count(state, 7, ["a", "b"]), "2 ROMs (3 index files)")
        self.assertEqual(nightly.rom_count(state, 7, ["b"]), "1 ROMs")

    def test_a_job_that_succeeds_on_a_retry_clears_failed_and_its_error(self):
        self.queue([{"id": "cmd", "kind": "command", "priority": 1, "enabled": True,
                     "argv": ["sh", "-c", 'test -e "$FN64_NIGHTLY_DIR/ok"']}])
        ns = argparse.Namespace(repo=str(REPO), ledger_dir=str(self.ldir), summary=None, roms=None, jobs=None,
                                sha=self.sha, date="retry", ignore_window=True, detach=False)
        self.assertEqual(nightly.cmd_run(ns), 1)
        night = self.home / "retry"
        self.assertTrue((night / "FAILED").exists())
        self.assertIn("error", json.loads((night / "state.json").read_text())["jobs"]["cmd"])
        (night / "cmd" / "ok").touch()
        with mock.patch.object(nightly, "write_report"), mock.patch.object(nightly, "scoreboard_json", return_value={}):
            self.assertEqual(nightly.cmd_run(ns), 0)
        js = json.loads((night / "state.json").read_text())["jobs"]["cmd"]
        self.assertEqual((js["status"], "error" in js), ("done", False))
        self.assertFalse((night / "FAILED").exists())
        self.assertIn("done on a retry (earlier: cmd: sh exited 1", (night / "nightly.log").read_text())

    def test_census_rows_carry_the_signal_build_slot_names(self):
        probe = Path(self.tmp.name) / "killed"
        probe.write_text("#!/bin/sh\necho 'build-slot: child killed by signal:SIGSEGV (exit 139)' >&2\nexit 139\n")
        probe.chmod(0o755)
        row = nightly.census_row(probe, {"sha256": ROMS[0], "path": "/x/rom.z64"}, [], self.sha)
        self.assertEqual((row["rc"], row["signal"]), (139, "SIGSEGV"))
        self.assertNotIn("signal", nightly.census_row(self.probe, nightly.Night.index(self.night("sig"))[0], [], self.sha))

    def test_perf_timed_rows_carry_the_signal_build_slot_names(self):
        night = self.night("perf-sig")
        job = nightly_perf.PerfJob(night, {"id": "perf-aot", "work_dir": str(Path(self.tmp.name) / "pw")})
        case = {"rank": 1, "sha256": ROMS[0], "pads": Path("/x/pads.json"), "pads_sha256": "0" * 64}
        for n, body in (
            (1, ""),
            (2, ': > "$rec"'),
            (3, 'printf \'{"outcome":"completed","vi_fields":10}\' > "$rec"'),
        ):
            probe = Path(self.tmp.name) / f"perf-killed-{n}"
            probe.write_text(f"#!/bin/sh\nrec=\"\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = \"--record\" ] && rec=\"$2\"; shift; done\n{body}\necho 'build-slot: child killed by signal:SIGABRT (exit 134)' >&2\nexit 134\n")
            probe.chmod(0o755)
            row = job.timed(probe, Path("/x/rom.z64"), case, n, Path(self.tmp.name))
            self.assertEqual((row["rc"], row["signal"], row["outcome"]), (134, "SIGABRT", "failed"))

    def test_a_command_job_gets_its_tools_built_at_the_night_s_sha(self):
        job = {"id": "reel", "kind": "command", "priority": 1, "enabled": True, "tools": ["corpus-reel"],
               "argv": ["sh", "-c", 'printf %s "$FN64_NIGHTLY_BIN_CORPUS_REEL" > "$FN64_NIGHTLY_DIR/bin"']}
        self.queue([job])
        night = self.night("tools")
        built = []
        with mock.patch.object(night, "binary", side_effect=lambda t: built.append(t) or self.probe):
            night.run_generic(nightly.load_queue()["jobs"][0])
        self.assertEqual(built, ["corpus-reel"])
        self.assertEqual((night.dir / "reel" / "bin").read_text(), str(self.probe))
        for tools in (["Bad"], "corpus-reel"):
            self.queue([{**job, "tools": tools}])
            with self.assertRaisesRegex(nightly.NightlyError, "tools"):
                nightly.load_queue()
        self.queue([{"id": "c", "kind": "census", "priority": 1, "tools": ["corpus-reel"]}])
        with self.assertRaisesRegex(nightly.NightlyError, "tools"):
            nightly.load_queue()
        reel = next(j for j in nightly.DEFAULT_QUEUE["jobs"] if j["id"] == "reel-missing-tiles")
        self.assertEqual(nightly.tool_env(reel["tools"][0]), "FN64_NIGHTLY_BIN_CORPUS_REEL")

    def test_a_failure_and_an_unfinished_window_alert(self):
        self.queue([{"id": "cmd", "kind": "command", "priority": 1, "enabled": True, "argv": ["false"]}])
        ns = argparse.Namespace(repo=str(REPO), ledger_dir=str(self.ldir), summary=None, roms=None, jobs=None,
                                sha=self.sha, date="t2", ignore_window=True, detach=False)
        self.assertEqual(nightly.cmd_run(ns), 1)
        self.assertIn("cmd: false exited 1", (self.home / "t2" / "FAILED").read_text())
        self.assertIn("cmd: false exited 1", nightly.ALERTS.read_text())
        # Outside the window with tonight unfinished and not yet alerted: alert. The clock is
        # pinned so the window closed earlier the same day, whatever the hour the test runs.
        now = datetime.now(timezone.utc).replace(hour=12, minute=30)
        today = f"{now:%Y-%m-%d}"
        nightly.private_dir(self.home / today)
        nightly.write_json(self.home / today / "state.json", {"sha": self.sha, "jobs": {}})
        self.queue([], window={"start_utc": "09:00", "end_utc": "10:00"})
        ns.date, ns.ignore_window = None, False
        with mock.patch.object(nightly, "utc_now", return_value=now):
            self.assertEqual(nightly.cmd_run(ns), 1)
        self.assertIn("never finished", (self.home / today / "FAILED").read_text())


    def test_a_pausable_sweep_is_unpaused_for_the_window_and_paused_after(self):
        root = Path(self.tmp.name)
        pause, done = root / "PAUSE", root / "verified.json"
        # Like a checkpointed sweep: refuses to start while paused, and stops
        # (non-zero) once the pause file appears; `stubborn` ignores it.
        sweep = root / "sweep.sh"
        sweep.write_text('test ! -e "$P" || exit 76\necho started >> "$LOG"\n'
                         'while :; do if [ -e "$P" ] && [ "$1" != stubborn ]; then echo paused >> "$LOG"; exit 1; fi\n'
                         '  [ "$1" = self ] && touch "$P"; sleep 0.05; done\n')
        log = root / "sweep.log"
        env = {"P": str(pause), "LOG": str(log)}

        def jobs(mode, budget_min=60):
            return [{"id": "sweep", "kind": "command", "priority": 1, "enabled": True, "argv": ["sh", str(sweep), mode],
                     "cwd": str(root), "env": env, "pause_file": str(pause), "done_file": str(done),
                     "budget_min": budget_min},
                    {"id": "after", "kind": "command", "priority": 2, "enabled": True, "argv": ["true"]}]

        self.enterContext(mock.patch.object(nightly, "PAUSE_GRACE_S", 1))
        # The window closes while the sweep runs: it is paused, not failed, and the night ends.
        for mode, date in (("polite", "p1"), ("stubborn", "p2")):
            pause.touch()
            self.queue(jobs(mode))
            night = self.night(date)
            night.deadline = nightly.utc_now() + nightly.timedelta(hours=1)
            starts = log.read_text().count("started") if log.exists() else 0

            def close_once_started(night=night, starts=starts):
                # The window closes only once this sweep is running.
                while not (log.exists() and log.read_text().count("started") > starts):
                    time.sleep(0.02)
                night.deadline = nightly.utc_now()
            threading.Thread(target=close_once_started, daemon=True).start()
            self.assertTrue(night.run())
            st = json.loads((night.dir / "state.json").read_text())
            self.assertEqual((st["jobs"]["sweep"]["status"], st["jobs"]["after"]["status"]), ("paused", "pending"))
            self.assertTrue(pause.exists() and st.get("finished_at"))
            self.assertFalse((night.dir / "FAILED").exists())
            self.assertIn("| after | command | not reached |", (night.dir / "report.md").read_text())
        self.assertEqual(log.read_text().split(), ["started", "paused", "started"])
        # Paused by its owner during the window: the night records it and moves on.
        self.queue(jobs("self"))
        night = self.night("p3")
        self.assertTrue(night.run())
        st = night.state["jobs"]
        self.assertEqual((st["sweep"]["status"], st["after"]["status"]), ("paused", "done"))
        # Its budget spent inside the window: paused, and the jobs after it still run.
        for mode, date in (("polite", "b1"), ("stubborn", "b2")):
            self.queue(jobs(mode, budget_min=0.01))
            night = self.night(date)
            night.deadline = nightly.utc_now() + nightly.timedelta(hours=1)
            self.assertTrue(night.run())
            st = night.state["jobs"]
            self.assertEqual((st["sweep"]["status"], st["after"]["status"]), ("paused", "done"), mode)
            self.assertIn("budget", st["sweep"]["note"])
            self.assertTrue(pause.exists())
        # Once its done file exists the sweep is not started again.
        done.write_text("{}")
        log.unlink()
        night = self.night("p4")
        self.assertTrue(night.run())
        self.assertEqual(night.state["jobs"]["sweep"]["status"], "done")
        self.assertFalse(log.exists())
        # A night that died mid-sweep: the first tick outside the window pauses it again.
        pause.unlink()
        state = root / "dead" / "state.json"
        state.parent.mkdir()
        state.write_text(json.dumps({"jobs": {"sweep": {"status": "running"}}}))
        nightly.repause(nightly.load_queue(), state)
        self.assertTrue(pause.exists())
        for job, msg in (({"pause_file": "rel/PAUSE"}, "absolute"), ({"env": {"R": 1}}, "env"),
                         ({"enabled": True, "pause_file": str(pause)}, "needs budget_min"),
                         ({"budget_min": 30}, "budget_min"), ({"pause_file": str(pause), "budget_min": 0}, "budget_min")):
            self.queue([{"id": "c", "kind": "command", "priority": 1, "argv": ["true"], **job}])
            with self.assertRaisesRegex(nightly.NightlyError, msg):
                nightly.load_queue()


    def test_nightly_reports_timeout_and_pending_migration_without_publishing(self):
        root = Path(self.tmp.name)
        self.queue([{"id": "census-default", "kind": "census", "priority": 1, "enabled": True, "args": [],
                     "diag_census": True, "record": {"kind": "census-600f", "scope": "main"}}])
        night = self.night("pending")
        self._sync_working_ledger_into_src(night.src())
        summary = root / "summary.json"
        night.summary = str(summary)
        ledger = night.src() / "tools/corpus-ledger/ledger.py"

        def record(rows):
            path = root / "gates.jsonl"
            path.write_text("".join(json.dumps(r) + "\n" for r in rows))
            subprocess.run([sys.executable, str(ledger), *night.ledger_args(False), "record", str(path),
                            "--kind", "aot-gate", "--sha", self.sha, "--mode", "aot", "--binary", "d" * 64,
                            "--flags=FN64_RECOMPILE_JOBS=2", "--policy", nightly_stage_a.STAGE_A_POLICY,
                            "--seed", "none", "--identity", json.dumps(nightly_stage_a.stage_a_identity(self.sha)),
                            "--no-html"], env={**os.environ, "FN64_LEDGER_REPO": str(REPO)}, capture_output=True, check=True)

        gates = [self._cold_gate_pass(r) for r in ROMS]
        record([*gates[:-1], dict(gates[-1], rc=-15, timeout=True)])
        established = {"ledger": {"stage_a_basis": "cold-v1"}, "stage_a_passed": 3}
        summary.write_text(json.dumps(established))
        self.assertTrue(night.run())
        report = (night.dir / "report.md").read_text()
        self.assertIn("Summary withheld", report)
        self.assertIn("| A | incomplete cold coverage | incomplete cold coverage |  |", report)
        self.assertIn("complete cold coverage", report)
        self.assertIn("| C | 0 | 3 | +3 |", report)
        self.assertEqual(night.state["board_after"]["rows"]["stage_a_cold_tested"], 2)
        self.assertEqual(json.loads(summary.read_text()), established)
        summary.write_text(json.dumps({**established, "stage_b_live_vi": 1}))
        with self.assertRaisesRegex(nightly.NightlyError, "would lower stage_b_live_vi"):
            night.run()
        record(gates)
        legacy = {"stage_a_passed": 3}
        summary.write_text(json.dumps(legacy))
        self.assertTrue(night.run())
        self.assertIn("one-time migration", (night.dir / "report.md").read_text())
        self.assertEqual(json.loads(summary.read_text()), legacy)
        summary.write_text(json.dumps(established))
        record([dict(gates[-1], rc=1, unsupported_destinations=1)])
        with self.assertRaisesRegex(nightly.NightlyError, "would lower stage_a_passed"):
            night.run()

    def test_stage_a_gates_every_rom_cold_at_the_night_s_sha_and_records_main_aot_gate(self):
        root = Path(self.tmp.name)
        gate = root / "fake-discover"
        gate.write_text(FAKE_GATE)
        gate.chmod(0o755)
        artifacts = root / "discover.jsonl"
        artifacts.write_text("{}\n")
        built = []
        self.queue([{"id": "stage-a", "kind": "stage-a", "priority": 1, "enabled": True, "work_dir": str(root / "work"),
                     "parallel": 2, "record": {"kind": "aot-gate", "scope": "main", "mode": "aot"}}])
        with mock.patch.object(nightly_perf.PerfJob, "tools", lambda job, src, k10=True: built.append(k10) or (gate, artifacts)), \
                mock.patch.object(nightly_perf.PerfJob, "src", lambda job: job.night.src()), \
                mock.patch.dict(os.environ, {"FAKE_REFUSE": "rom2.z64", "FAKE_ARTIFACTS": str(artifacts)}):
            night = self.night("a1")
            self.assertTrue(night.run())
        self.assertEqual(built, [False])
        rows = {r["sha256"]: r for r in map(json.loads, (night.dir / "stage-a" / "aot-gate.jsonl").read_text().splitlines())}
        self.assertEqual(sorted(rows), sorted(ROMS))
        self.assertEqual({(r["gate_input"], r["fn64_sha"]) for r in rows.values()}, {("cold", self.sha)})
        self.assertEqual((rows[ROMS[1]]["rc"], rows[ROMS[1]]["unsupported_destinations"]), (1, 3))
        self.assertIn("FAILED: 3 unsupported destinations", rows[ROMS[1]]["err_tail"])
        self.assertNotIn("internal_name", rows[ROMS[0]])
        self.assertNotIn(str(root / "roms"), json.dumps(rows))
        import sqlite3
        db = sqlite3.connect(self.ldir / "ledger.sqlite")
        self.assertEqual(db.execute("SELECT kind, scope, exec_mode, policy FROM runs").fetchall(),
                         [("aot-gate", "main", "aot", nightly_stage_a.STAGE_A_POLICY)])
        self.assertEqual(sorted(r[0] for r in db.execute("SELECT stage_a FROM results")), ["pass"] * (len(ROMS) - 1) + ["refuse"])
        for bad in ({"work_dir": "rel"}, {"parallel": 0}):
            self.queue([{"id": "a", "kind": "stage-a", "priority": 1, "enabled": True, "work_dir": "/w", **bad}])
            with self.assertRaisesRegex(nightly.NightlyError, "stage-a job needs work_dir"):
                nightly.load_queue()

    def test_cohort_checks_from_synthetic_runs(self):
        C = nightly_cohort
        z64 = bytearray(64)
        z64[:4], z64[0x3E] = b"\x80\x37\x12\x40", ord("E")
        v64 = bytes(b for i in range(0, 64, 2) for b in (z64[i + 1], z64[i]))
        n64 = bytes(b for i in range(0, 64, 4) for b in z64[i:i + 4][::-1])
        self.assertEqual([C.region_hz(bytes(h)) for h in (z64, v64, n64)], [("E", 60)] * 3)
        with tempfile.TemporaryDirectory() as tmp:
            rec = Path(tmp) / "record.json"
            self.assertEqual(C.read_record(rec), {})
            rec.write_text("")
            self.assertEqual(C.read_record(rec), {}, "a probe that aborted leaves an empty record")
            rec.write_text('{"outcome": "compl')
            self.assertEqual(C.read_record(rec), {"outcome": "an unreadable record"})
            rec.write_text('{"outcome": "completed"}')
            self.assertEqual(C.read_record(rec), {"outcome": "completed"})
        z64[0x3E] = ord("P")
        self.assertEqual(C.region_hz(bytes(z64)), ("P", 50))
        z64[0x3E] = ord("Q")
        self.assertEqual(C.region_hz(bytes(z64)), ("Q", None))
        self.assertEqual(C.region_hz(b"x" * 64), (None, None))
        self.assertEqual(C.pads_from_holds([{"from": 1, "to": 3, "buttons": 16, "stick": [1, 2]}], 4),
                         [[0, 0, 0], [16, 1, 2], [16, 1, 2], [0, 0, 0]])

        def run(flags, **extra):
            return {"crash": None, "timed_out": False, "trace": {"flags": flags}, **extra}
        n = 600 * 60
        self.assertEqual(C.play_check(run([1] * n), n)[:2], (True, None))
        self.assertEqual(C.play_check(run([1] * 100), n)[:2], (False, "stage-d:short_run"))
        self.assertEqual(C.play_check(run([1] * 100, timed_out=True, cap_kind="thread_cpu"), n)[:2],
                         (False, "timeout:thread_cpu"))
        mid = [1] * 1000 + [2] * 1800 + [3] * (n - 2800)
        self.assertEqual(C.play_check(run(mid), n), (False, "stage-d:stalled", "no frame change for 30 s from second 16"))
        self.assertEqual(C.play_check(run([1] * 1000 + [0] * 1800 + [1] * (n - 2800)), n)[1], "stage-d:stalled_black")
        self.assertEqual(C.play_check(run([1] * (n - 1799) + [3] * 1799), n)[0], True)
        killed = {"crash": {"location": "exit:139", "message": "x | build-slot: child killed by signal:SIGSEGV (exit 139)"}}
        self.assertEqual(C.play_check(killed, n)[1], "signal:SIGSEGV")
        self.assertEqual(C.play_check({"crash": {"location": "exit:128", "message": ""}}, n)[1], "signal:unknown")
        panic = {"crash": {"location": "/h/crates/fn64-abi/src/x.rs:7:9", "message": "bad 0xdeadbeef\nmore", "field": 4}}
        self.assertEqual(C.play_check(panic, n)[1], "crates/fn64-abi/src/x.rs:7 | bad NxN")

        def audio(nonzero, ai):
            return {"trace": {"audio_nonzero": nonzero, "ai_buffers": ai}}
        secs = list(range(1, 101))
        self.assertEqual(C.audio_check(audio([0] * 100, secs))[:2], (False, "stage-d:audio_silent"))
        self.assertEqual(C.audio_check(audio([0, 0] + secs[:50] + [50] * 6 + secs[56:], secs))[:2],
                         (False, C.SILENCE_GAP))
        self.assertEqual(C.audio_check(audio(secs, secs[:40] + [40] * 3 + secs[43:]))[:2], (False, C.AI_STARVED))
        ok, sig, text = C.audio_check(audio([0, 0] + secs, secs))
        self.assertEqual((ok, sig), (None, None))
        self.assertIn("proxy", text)
        self.assertIn("AI rate unmeasured", text)

        cluster = [0, 1]
        far = (1 << 64) - 1
        self.assertEqual(C.in_game_check([(600, 0), (6000, far), (6600, far)], cluster, 4500)[:2], (True, None))
        self.assertEqual(C.in_game_check([(6000, far), (6600, 3)], cluster, 4500)[:2], (False, C.TITLE_ONLY))
        self.assertEqual(C.in_game_check([(6000, far)], [], 4500)[0], None)
        self.assertEqual(C.speed_check([10_000_000] * 100 + [20_000_000] * 3, 10, 60)[:3], (True, 10.0, 166.7))
        self.assertEqual(C.speed_check([10_000_000] * 80 + [20_000_000] * 20, 0, 60)[:3], (False, 20.0, 83.3))
        self.assertEqual(C.speed_check([19_900_000] * 10, 0, 50)[:2], (True, 19.9))
        self.assertEqual(C.speed_check([16_700_000] * 10, 0, 60)[0], False)

    @unittest.skipUnless(shutil.which("ffmpeg"), "needs ffmpeg")
    def test_a_cohort_measures_only_its_own_runs(self):
        C = nightly_cohort
        seconds = {"play": C.PLAY_S, "control": C.CONTROL_S, "reload": C.RELOAD_S}

        def ordinary(role):
            fields = seconds[role] * C.FPS
            return {"schema": "fn64.stage-d.run.v1", "target_fields": fields, "mute_from": 0 if role == "control" else None,
                    "stopped_at_divergence": None, "crash": None, "timed_out": False, "trace": {"flags": [3] * fields},
                    "save": {"save_type": "SramBanked", "written_at_start": False, "written_at_end": True, "reads": 0,
                             "writes": 1, "exit_flush": "ok", "pak": None}}

        misplaced = {
            "a reader's run": {"schema": "fn64.stage-d.recipe-run.v1", "stopped_by_reader": 36_000},
            "a reader's run by its stop": {"stopped_by_reader": 60}, "a shifted run": {"schema": "fn64.stage-d.clock-shifted-run.v1"},
            "a script's run": {"field_script": {"script_sha256": "s"}}, "one that stopped": {"stopped_at_divergence": 900},
            "a storm": {"stopped_by": "exception-storm"}, "no kind": {"schema": None}, "another length": {"target_fields": 60}}
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            job = object.__new__(C.CohortJob)
            job.job, job.jdir, job.menu_s, job.ffmpeg = {"id": "cohort"}, root, 60.0, "none"
            job.night = types.SimpleNamespace(sha="s", dir=root, admit=lambda: None)
            job.speed = lambda *_: (None, None, None, "no", None)
            rom = root / "rom.z64"
            rom.write_bytes(b"\x80\x37\x12\x40" + bytes(60))

            def measure(changed=None, change=None, fresh=False):
                """`changed` lies there from before, or the probe writes it now."""
                records = {role: ordinary(role) | (change if role == changed else {}) for role in seconds}
                for role, record in records.items():
                    shutil.rmtree(root / ROMS[0][:12] / role, ignore_errors=True)
                    if not (fresh and role == changed):
                        nightly.write_json(nightly.private_dir(root / ROMS[0][:12] / role) / "run.json", record)
                written = root / "fresh.json"
                nightly.write_json(written, records.get(changed))
                job.perf = types.SimpleNamespace(slotted=lambda kind, label, cmd, src: [
                    "cp", str(written), f"{cmd[cmd.index('--out-dir') + 1]}/run.json"])
                with mock.patch.object(C, "save_chips", return_value={}):
                    return job.measure({"sha256": ROMS[0], "path": str(rom)}, root, root, None, root)["checks"]

            self.assertEqual({k: measure()[k] for k in ("boots", "play_10min")}, {"boots": True, "play_10min": True})
            for role in seconds:
                self.assertTrue(measure(role, {}, fresh=True)["boots"])
                for why, change in (misplaced | {"another role": {"mute_from": None if role == "control" else 0}}).items():
                    for fresh in (False, True):
                        with self.subTest(role=role, why=why, fresh=fresh), \
                                self.assertRaisesRegex(nightly.NightlyError, f"{role}/run.json is not a record of this job's own"):
                            measure(role, change, fresh)

    def test_cohort_saves_check_from_save_records(self):
        check = nightly_cohort.saves_check
        sram = lambda **kw: {"save_type": "SramBanked", "written_at_start": False, "written_at_end": False,
                             "reads": 0, "writes": 0, "pak": None, **kw}
        eeprom = {"save_type": "eeprom4k", "reason": "EEPROM reads"}
        self.assertEqual(check({}, None, None)[:2], (None, None))
        self.assertEqual(check({"save": sram(written_at_end=True)}, eeprom, None)[:2],
                         (False, nightly_cohort.SAVE_UNDETECTED))
        self.assertFalse(nightly_cohort.needs_reload({"save": sram(written_at_end=True)}, eeprom))
        self.assertEqual(check({"save": sram()}, None, None)[:2], (None, None))
        wrote = {"save": sram(written_at_end=True, writes=3)}
        self.assertTrue(nightly_cohort.needs_reload(wrote, {"save_type": "sram", "reason": "r"}))
        self.assertEqual(check(wrote, None, {"save": sram(written_at_start=True, written_at_end=True, reads=2)})[:2],
                         (True, None))
        self.assertEqual(check(wrote, None, {"save": sram(written_at_start=True, written_at_end=True)})[:2],
                         (False, nightly_cohort.SAVE_NOT_READ))
        pak = lambda **kw: {"existed_at_start": True, "written_at_start": False, "written_at_end": False, **kw}
        self.assertEqual(check({"save": sram(pak=pak(written_at_end=True))}, {"save_type": "none", "controller_pak": True},
                               {"save": sram(pak=pak(written_at_start=True))})[:2], (True, None))

    def test_cohort_dhash_reads_a_png_with_ffmpeg(self):
        root = Path(self.tmp.name)
        pngs = []
        for name, source in (("black", "color=c=black:s=64x48"), ("bars", "testsrc=s=64x48")):
            png = root / f"{name}.png"
            subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", source, "-frames:v", "1", str(png)], check=True)
            pngs.append(png)
        with mock.patch.dict(os.environ, {"FN64_STAGE_D_FFMPEG": shutil.which("ffmpeg")}):
            job = nightly_cohort.CohortJob(types.SimpleNamespace(dir=root, sha=self.sha), {"id": "cohort", "work_dir": str(root / "w")})
        black, bars = map(job.dhash, pngs)
        self.assertEqual(black, 0)
        self.assertGreater(nightly_cohort.hamming(black, bars), nightly_cohort.DHASH_FAR)

    def test_cohort_job_measures_approved_cohorts_and_feeds_the_impact_queue(self):
        root = Path(self.tmp.name)
        tools = root / "cohort-tools"
        tools.mkdir()
        for name, text in (("stage-d", FAKE_STAGE_D), ("discover", FAKE_DISCOVER), ("replay", FAKE_REPLAY)):
            (tools / name).write_text(text)
            (tools / name).chmod(0o755)
        k10_msgs = tools / "k10.jsonl"
        k10_msgs.write_text("{}\n")
        header = bytearray(64)
        header[:4], header[0x3E] = b"\x80\x37\x12\x40", ord("E")
        for i in (1, 2, 3):
            (root / "roms" / f"rom{i}.z64").write_bytes(bytes(header))
        cohorts = root / "cohort"
        cohorts.mkdir()
        nightly.write_json(cohorts / "cohort-1.json", {
            "schema": "fn64.corpus-cohort.v1", "name": "cohort-1", "status": "approved", "rule": "kept",
            "roms": [{"rom": sha[:12], "checks": {}, "stage": "D2"} for sha in ROMS]})
        nightly.write_json(cohorts / "cohort-2.json", {"schema": "fn64.corpus-cohort.v1", "name": "cohort-2",
                                                       "status": "proposed", "roms": [{"rom": ROMS[0][:12]}]})
        self.queue([{"id": "cohort", "kind": "cohort", "priority": 1, "enabled": True, "work_dir": str(root / "work"),
                     "parallel": 2}])
        chips = root / "save-chips.json"
        chips.write_text(json.dumps({"carts": {ROMS[1]: {"save_type": "eeprom4k", "controller_pak": None,
                                                         "reason": "EEPROM reads under a 4 Kbit session"}}}))
        env = {"FAKE_SHA": self.sha, "FAKE_AOT": str(tools / "replay"), "FN64_STAGE_D_FFMPEG": "/usr/bin/true",
               "FAKE_MS_rom1": "16", "FAKE_MS_rom2": "12", "FAKE_MS_rom3": "20", "FAKE_PANIC_rom2": "all"}
        with mock.patch.dict(os.environ, env), \
                mock.patch.object(nightly_perf.PerfJob, "tools", lambda job, src, k10=True: (tools / "discover", k10_msgs)), \
                mock.patch.object(nightly_perf.PerfJob, "src", lambda job: job.night.src()), \
                mock.patch.object(nightly_cohort, "SAVE_CHIPS", chips), \
                mock.patch.object(nightly_cohort.CohortJob, "dhash", lambda job, png: int(png.read_text().split(":")[1])):
            night = self.night("c1")
            night.state["binaries"]["stage-d"] = str(tools / "stage-d")
            night.state["binaries"]["k10-probe"] = str(tools / "replay")
            night.save()
            self.assertTrue(night.run())
            # An AOT replay that aborts while the dynamic K10 completes the same input is AOT's own failure.
            job = nightly_cohort.CohortJob(night, night.q["jobs"][0])
            job.menu_s = 3.0
            speed = lambda sha, **env: _speed(job, night, sha, env, lambda: (tools / "discover", k10_msgs))
            aot_only = speed(ROMS[2], FAKE_PANIC_rom3="aot")
            idle = speed(ROMS[2], FAKE_IDLE_rom3="1")
            refused = speed(ROMS[1], FAKE_PANIC_rom2="")
        rows = {r["sha256"]: r for r in map(json.loads, (night.dir / "cohort" / "cohort.jsonl").read_text().splitlines())}
        self.assertEqual(sorted(rows), sorted(ROMS))
        checks = {sha[:1]: tuple(rows[sha]["checks"][k] for k in nightly_cohort.CHECKS) for sha in ROMS}
        self.assertEqual(checks, {"1": (True, True, True, None, None, True),
                                  "2": (True, False, False, None, None, False),
                                  "3": (True, False, False, None, False, None)})
        panic = "crates/fn64-abi/src/boom.rs:10 | boom at NxN"
        replay_panic = "crates/fn64-boot-harness/src/field_replay.rs:102 | assertion `left == right` failed: " \
                       "field replay requires one VI per pump"
        self.assertEqual(rows[ROMS[1]]["check_signatures"],
                         {"in_game": panic, "play_10min": panic,
                          "saves_persist": nightly_cohort.SAVE_UNDETECTED})
        # Only rom1 wrote a save, so only it gets a reload run.
        self.assertEqual(sorted(p.parent.parent.name for p in (night.dir / "cohort").glob("*/reload/run.json")), [ROMS[0][:12]])
        self.assertIn("read it 4 time(s)", rows[ROMS[0]]["evidence"]["saves_persist"])
        self.assertTrue(rows[ROMS[2]]["evidence"]["saves_persist"].startswith("unmeasured: the play run wrote no save"))
        self.assertIn("dynamic K10 replay (Stage A refused the ROM) ended without a record (exit 101) after 0 fields",
                      rows[ROMS[1]]["evidence"]["full_speed"])
        self.assertEqual(aot_only[:3], (False, None, None))
        self.assertEqual(aot_only[4], "aot-replay:" + replay_panic)
        self.assertIn("the release dynamic K10 replay of the same input completes (p95 20.00 ms/VI", aot_only[3])
        self.assertEqual(idle[:3] + idle[4:], (None, None, None, None))
        self.assertIn("unmeasured: 1 distinct frame(s) over 8820 fields after the menu phase, an idle or frozen screen "
                      "in the AOT", idle[3])
        self.assertEqual(refused[:3] + refused[4:], (None, None, None, None))
        self.assertIn("unmeasured: Stage A refuses the ROM, so its AOT speed is unknown (the refusal is its blocker); "
                      "p95 12.00 ms/VI", refused[3])
        self.assertEqual(rows[ROMS[2]]["check_signatures"],
                         {"in_game": nightly_cohort.TITLE_ONLY, "play_10min": "stage-d:stalled",
                          "audio_correct": "stage-d:audio_silent"})
        for row in rows.values():
            self.assertIsNone(row["vi_rate_pct"])
            self.assertIn("not scored: unstamped input", row["evidence"]["full_speed"])
        self.assertEqual((rows[ROMS[0]]["watch_signatures"], rows[ROMS[2]]["watch_signatures"]),
                         ({}, {}))
        self.assertEqual((rows[ROMS[0]]["diagnostic_vi_rate_pct"], rows[ROMS[2]]["diagnostic_vi_rate_pct"]), (104.2, 83.3))
        self.assertEqual((rows[ROMS[0]]["ms_per_vi_p95"], rows[ROMS[2]]["ms_per_vi_p95"]), (16.0, 20.0))
        self.assertEqual(rows[ROMS[0]]["check_basis"],
                         {"audio_correct": "proxy", "in_game": "heuristic", "saves_persist": "save-reload"})
        doc = json.loads((cohorts / "cohort-1.json").read_text())
        self.assertEqual((doc["rule"], doc["fn64_sha"], doc["roms"][0]["stage"]), ("kept", self.sha, "D2"))
        self.assertEqual(doc["roms"][2]["checks"]["play_10min"], False)
        self.assertEqual(doc["roms"][2]["signatures"], sorted(doc["roms"][2]["signatures"], key=doc["roms"][2]["signatures"].index))
        self.assertIn("stage-d:stalled", doc["roms"][2]["signatures"])
        self.assertNotIn("checks", json.loads((cohorts / "cohort-2.json").read_text())["roms"][0])
        impact = json.loads((night.dir / "impact-queue.json").read_text())
        queued = {e["signature"]: e for e in impact["queue"]}
        self.assertEqual(queued[panic]["sources"], ["cohort"])
        self.assertEqual(rows[ROMS[1]]["watch_signatures"], {"full_speed": replay_panic})
        self.assertEqual(queued[replay_panic]["by_block"]["watch"], 1)
        self.assertEqual(queued[replay_panic]["rom_sha12"], [ROMS[1][:12]])
        import ledger
        rules = ledger.owner_rules()
        self.assertEqual(ledger.owner_for("aot-replay:" + replay_panic, rules), "Ledger (cohort speed tooling)")
        self.assertEqual(ledger.owner_for("aot-replay:crates/fn64-abi/src/x.rs:1 | boom", rules), "Lane 9 (boot crashes)")
        self.assertEqual(queued["stage-d:stalled"]["rom_sha12"], [ROMS[2][:12]])
        undetected = queued[nightly_cohort.SAVE_UNDETECTED]
        self.assertEqual((undetected["owner"], undetected["rom_sha12"]), ("Ledger (save-device measurement)", [ROMS[1][:12]]))
        self.assertNotIn("perf:aot-p95", queued)
        watched = {(c["cohort"], c["rom_sha12"]): (c["watch_signatures"], c["blocking_signatures"]) for c in impact["cohort"]}
        self.assertEqual(watched["cohort-1", ROMS[0][:12]], ([], []))
        report = (night.dir / "report.md").read_text()
        self.assertIn("## Playable cohort", report)
        self.assertIn(f"| {ROMS[0][:12]} | {self.sha[:10]} | pass | pass | pass | ? | ? | pass | 16.00 | clear |", report)
        self.assertIn(f"| {ROMS[2][:12]} | {self.sha[:10]} | pass | FAIL | FAIL | ? | FAIL | ? | 20.00 | BLOCKED `", report)
        self.assertEqual(nightly.cohort_status(["a|b", {"signature": "c"}]), "BLOCKED `a\\|b` +1")
        self.assertNotIn(str(root / "roms"), (night.dir / "cohort" / "cohort.jsonl").read_text())
        for bad in ({"work_dir": "rel"}, {"parallel": 0}):
            self.queue([{"id": "c", "kind": "cohort", "priority": 1, "enabled": True, "work_dir": "/w", **bad}])
            with self.assertRaisesRegex(nightly.NightlyError, "cohort job needs work_dir"):
                nightly.load_queue()

    def test_a_subset_night_reads_the_scoreboard_without_writing_the_summary(self):
        self.queue([])
        night = self.night("s1")
        self.assertTrue(night.subset_night(), "the test index is not the corpus index")
        with mock.patch.dict(os.environ, {"FN64_LEDGER_INDEX": str(nightly.DEFAULT_INDEX)}):
            self.assertFalse(night.subset_night())
        night.summary = str(Path(self.tmp.name) / "summary.json")
        self.assertFalse(night.subset_night(), "an explicit --summary is the night's to write")
        night.summary = None
        calls = []
        with mock.patch.object(nightly, "scoreboard_json", lambda ledger, args, repo: calls.append(args) or {}), \
                mock.patch.object(nightly, "write_report", lambda n: None):
            self.assertTrue(night.run())
        self.assertEqual([a[-1] for a in calls], ["--no-summary", "--no-summary"])
        self.assertIn("scoreboard: read only, the night's index is a subset", (night.dir / "nightly.log").read_text())

    def test_perf_job_records_ms_per_vi_flags_a_rise_and_reports_hotspots(self):
        root = Path(self.tmp.name)
        tools = root / "perf-tools"
        tools.mkdir()
        for name, text in (("discover", FAKE_DISCOVER), ("aot", FAKE_AOT), ("xcrun", FAKE_XCRUN)):
            (tools / name).write_text(text)
            (tools / name).chmod(0o755)
        k10 = tools / "k10.jsonl"
        k10.write_text("{}\n")
        cases = {"ranks": {}}
        for rank, i in ((2, 1), (3, 2), (4, 3)):
            pads = root / f"pads{rank}.json"
            pads.write_text(json.dumps([[0, 0, 0]] * 600))
            cases["ranks"][str(rank)] = {"sha256": ROMS[i - 1], "pads": str(pads),
                                         "pads_sha256": nightly_perf.sha256(pads)}
        (root / "cases.json").write_text(json.dumps(cases))
        self.queue([{"id": "perf-aot", "kind": "perf", "priority": 60, "enabled": True, "cases": str(root / "cases.json"),
                     "work_dir": str(root / "work"), "trials": 2,
                     "record": {"kind": "perf-aot", "scope": "main", "mode": "aot"}}])
        stage, launched = root / "stage", root / "launched.txt"
        env = {"FAKE_SHA": self.sha, "FAKE_AOT": str(tools / "aot"), "FAKE_PRESET": nightly.PERF_PRESET, "PATH": f"{tools}:{os.environ['PATH']}",
               "FN64_PERF_STAGE_ROOT": str(stage), "FAKE_LAUNCHED": str(launched),
               **{f"FAKE_ROMSHA_rom{i}": sha for i, sha in enumerate(ROMS, 1)}}
        for p in (mock.patch.dict(os.environ, env),
                  mock.patch.object(nightly_perf.PerfJob, "tools", lambda job, src: (tools / "discover", k10)),
                  mock.patch.object(nightly_perf.PerfJob, "src", lambda job: job.night.src())):
            p.start()
            self.addCleanup(p.stop)
        import sqlite3
        for date, ms1 in (("q1", "10"), ("q2", "11")):
            with mock.patch.dict(os.environ, {"FAKE_MS_rom1": ms1, "FAKE_MS_rom3": "20"}):
                night = self.night(date)
                self.assertTrue(night.run())
        rows = [json.loads(line) for line in (night.dir / "perf-aot" / "perf-aot.jsonl").read_text().splitlines()]
        self.assertEqual([(r["rank"], r.get("ms_per_vi"), r.get("build")) for r in rows],
                         [(2, 11.0, None), (3, None, "refused"), (4, 20.0, None)])
        self.assertEqual((rows[0]["trials_ms"], rows[0]["trials_match"]), ([11.0, 11.0], True))
        self.assertEqual(rows[0]["hotspots"], [{"frame": "write_tracking", "share": 0.6}, {"frame": "<unnamed code>", "share": 0.4}])
        # The profiled target ran from staged copies of the binary and ROM, deleted afterwards.
        runs = [line.split() for line in launched.read_text().splitlines()]
        self.assertEqual(len(runs), 4)  # 2 nights x 2 built ranks
        for exe, rom, existed in runs:
            self.assertTrue(exe.startswith(str(stage) + "/") and rom.startswith(str(stage) + "/"), (exe, rom))
            self.assertEqual(existed, "True")
        self.assertEqual(list(stage.iterdir()), [])
        db = sqlite3.connect(self.ldir / "ledger.sqlite")
        self.assertEqual(db.execute("SELECT r.kind, r.exec_mode, COUNT(x.ms_per_vi) FROM runs r JOIN results x USING (run_id) "
                                    "GROUP BY r.run_id").fetchall(), [("perf-aot", "aot", 2)] * 2)
        logged = [json.loads(line) for line in (self.ldir / "regressions.jsonl").read_text().splitlines()]
        self.assertEqual([(r["rom"], r["regression"], r["rule"]) for r in logged],
                         [(ROMS[0], "perf 10.00 -> 11.00 ms/VI (+10.0%)", "perf-ms-per-vi")])
        # Storing results raises exactly one alert per regression; rerunning report or
        # re-alerting the same run never emits duplicate alerts.
        alerts_before = [json.loads(line) for line in nightly.ALERTS.read_text().splitlines() if line.strip()]
        self.assertEqual(len(alerts_before), 1, alerts_before)
        self.assertIn("perf-ms-per-vi", alerts_before[0]["alert"])
        self.assertIn(ROMS[0][:12], alerts_before[0]["alert"])
        nightly.write_report(night)
        night._alert_recorded_regressions(night.jobs()[0], night.job_state("perf-aot")["run_id"])
        alerts_after = [json.loads(line) for line in nightly.ALERTS.read_text().splitlines() if line.strip()]
        self.assertEqual(len(alerts_after), 1, alerts_after)
        report = (night.dir / "report.md").read_text()
        self.assertIn(f"| 2 | {ROMS[0][:12]} | 10.00 | 11.00 | +10.0% REGRESSION | 11.00 / 11.00 | yes | write_tracking 60.0% |", report)
        self.assertIn(f"| 4 | {ROMS[2][:12]} | 20.00 | 20.00 | +0.0% |", report)
        self.assertIn("1 perf regression(s). Same sha as its baseline", report)
        self.assertIn("| 55.00% | `write_tracking` | 2 |", report)
        self.assertIn(f"| 3 | {ROMS[1][:12]} | - | refuse:N unsupported destinations |", report)
        # Built binaries and the receipt are reused by a resumed night; other nights' are pruned.
        self.assertEqual([d.name for d in (root / "work" / "bin").iterdir()], [self.sha[:12]])
        for bad, msg in (({"cases": "rel.json"}, "cases"), ({"trials": 0}, "trials")):
            self.queue([{"id": "p", "kind": "perf", "priority": 1, "enabled": True, "cases": "/c.json", "work_dir": "/w", **bad}])
            with self.assertRaisesRegex(nightly.NightlyError, msg):
                nightly.load_queue()


    def test_a_second_night_at_the_same_sha_reuses_main_rows_and_runs_only_the_rest(self):
        jobs = [{"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "args": [], "diag_census": True,
                 "record": {"kind": "census-600f", "scope": "main"}},
                {"id": "census-gk", "kind": "census", "priority": 20, "enabled": True, "args": ["--force-guest-kernel"],
                 "diag_census": True, "diff_against": "census-default",
                 "record": {"kind": "census-600f", "scope": "candidate", "label": "forced-guest"}}]
        self.queue(jobs)
        self.assertTrue(self.night("r1").run())
        calls = self.probe.parent / "calls"
        self.assertEqual(len(calls.read_text().splitlines()), 6)
        calls.unlink()
        night = self.night("r2")
        self.assertTrue(night.run())
        # The default arm takes all three ROMs from main run #1. The forced arm's
        # earlier rows are a candidate's, never main evidence, so it runs again.
        self.assertEqual(len(calls.read_text().splitlines()), 3)
        self.assertTrue(all("--force-guest-kernel" in c for c in calls.read_text().splitlines()))
        rows = nightly.census_rows(night.dir / "census-default" / "census-600f.jsonl")
        self.assertEqual({r["reused_from"]["run_id"] for r in rows.values()}, {1})
        self.assertFalse(any("elapsed" in r or "pump_thread_cpu_ms_per_field" in r for r in rows.values()))
        self.assertEqual([rows[r]["diag_census_status"][:9] for r in ROMS], ["collected", "collected", "corrupt: "[:9]])
        report = (night.dir / "report.md").read_text()
        self.assertIn("| census-default | census | done | #3 | 3 |", report)
        self.assertIn("| census-gk | census | done | #4 | 0 |", report)
        self.assertIn("CPU per field: no ROM printed it in both arms.", report)
        self.assertIn("Censuses collected for 2 of 3 ROMs", report)
        import sqlite3
        db = sqlite3.connect(self.ldir / "ledger.sqlite")
        keys = db.execute("SELECT run_id, COUNT(result_key) FROM results GROUP BY run_id").fetchall()
        self.assertEqual(keys, [(1, 3), (2, 3), (3, 3), (4, 3)])
        self.assertEqual(db.execute("SELECT COUNT(DISTINCT result_key) FROM results WHERE run_id IN (1, 3)").fetchone()[0], 3)

    def test_stage_a_keys_results_and_reuses_all_rows_on_unchanged_sha(self):
        root = Path(self.tmp.name)
        calls_file = root / "gate-calls.txt"
        gate = root / "fake-discover-reuse"
        gate.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "open(os.environ['GATE_CALLS'], 'a').write(os.environ['FN64_DISCOVER_ROM'] + '\\n')\n"
            "refused = os.environ['FN64_DISCOVER_ROM'].endswith('rom2.z64')\n"
            "report = {'schema': 'fn64.rom-recompile-report.v1', 'unsupported_destinations': 2 if refused else 0, "
            "'internal_name': 'X', 'rustc_compiles': not refused, 'harness_runs': not refused, "
            "'runner_sha256': 'd' * 64, 'boot_capture_rsp_modeled_tasks': 0}\n"
            "open(os.environ['FN64_RECOMPILE_REPORT'], 'w').write(json.dumps(report))\n"
            "if refused:\n"
            "    print('gate_rom_recompile: FAILED: 2 unsupported destination(s) block a full-game gate', file=sys.stderr)\n"
            "sys.exit(1 if refused else 0)\n"
        )
        gate.chmod(0o755)
        artifacts = root / "discover.jsonl"
        artifacts.write_text("{}\n")
        self.queue([{"id": "stage-a", "kind": "stage-a", "priority": 1, "enabled": True,
                     "work_dir": str(root / "work"), "parallel": 2,
                     "record": {"kind": "aot-gate", "scope": "main", "mode": "aot"}}])
        env = {"GATE_CALLS": str(calls_file)}
        with mock.patch.dict(os.environ, env), \
                mock.patch.object(nightly_perf.PerfJob, "tools", lambda job, src, k10=True: (gate, artifacts)), \
                mock.patch.object(nightly_perf.PerfJob, "src", lambda job: job.night.src()):
            self.assertTrue(self.night("sa1").run())
            self.assertEqual(len(calls_file.read_text().splitlines()), 3)
            calls_file.unlink()
            n2 = self.night("sa2")
            self.assertTrue(n2.run())
        self.assertFalse(calls_file.exists(), "unchanged SHA must reuse 100% of stage-a rows without gating")
        rows = [json.loads(x) for x in (n2.dir / "stage-a" / "aot-gate.jsonl").read_text().splitlines()]
        self.assertEqual(len(rows), 3)
        self.assertEqual({r["reused_from"]["run_id"] for r in rows}, {1})
        self.assertEqual(n2.state["jobs"]["stage-a"]["reused"], 3)
        import sqlite3
        db = sqlite3.connect(self.ldir / "ledger.sqlite")
        self.assertEqual(db.execute("SELECT run_id, COUNT(result_key) FROM results GROUP BY run_id").fetchall(),
                         [(1, 3), (2, 3)])
        self.assertEqual(db.execute("SELECT COUNT(DISTINCT result_key) FROM results WHERE run_id IN (1, 2)").fetchone()[0], 3)

    def _sync_working_ledger_into_src(self, src: Path) -> None:
        for fname in ("ledger.py", "stage_a.py", "views.py", "normalize.py", "nightly_aot_parity.py", "nightly_perf.py", "nightly_stage_a.py"):
            shutil.copy2(TOOL / fname, src / "tools/corpus-ledger" / fname)

    def _cold_gate_pass(self, rom: str) -> dict:
        return {"sha256": rom, "fn64_sha": self.sha, "gate_input": "cold", "rc": 0,
                "schema": nightly_stage_a.STAGE_A_ROW_SCHEMA, "unsupported_destinations": 0,
                "boot_capture_rsp_modeled_tasks": 0, "runner_sha256": "d" * 64,
                "rustc_compiles": True, "harness_runs": True}

    @staticmethod
    def _write_fake_stage_d_script(path: Path) -> None:
        path.write_text(
            "#!/usr/bin/env python3\n"
            "import hashlib, json, os, sys\n"
            "args = sys.argv[1:]\n"
            "opt = {}\n"
            "i = 0\n"
            "while i < len(args):\n"
            "    if args[i] in ('--diag-census', '--controller-pak'):\n"
            "        opt[args[i]] = True; i += 1\n"
            "    else:\n"
            "        opt[args[i]] = args[i + 1]; i += 2\n"
            "open(os.environ['SD_CALLS'], 'a').write(opt['--rom'] + '\\n')\n"
            "pol_sha = hashlib.sha256(open(opt['--policy'], 'rb').read()).hexdigest()\n"
            "out = opt['--out-dir']\n"
            "os.makedirs(out, exist_ok=True)\n"
            "fields = int(float(opt['--seconds']) * 60)\n"
            "muted = opt.get('--mute-from-s') is not None\n"
            "mute_from = int(float(opt['--mute-from-s']) * 60) if muted else None\n"
            "div_at = max(180, mute_from) if muted else fields\n"
            "frames = ['%016x' % (f if f < div_at else 0) for f in range(fields)]\n"
            "secs = fields // 60\n"
            "snaps = [] if muted else ['snap-00180.png', 'snap-00360.png']\n"
            "for sname in snaps:\n"
            "    open(os.path.join(out, sname), 'wb').write(b'PNG')\n"
            "trace = {'frame': frames, 'flags': [3] * fields, 'polls': [1] * fields,\n"
            "         'holds': [] if mute_from == 0 else [{'from': 180, 'to': fields, 'buttons': 4096, 'stick': [3, -2], 'reads': 9}],\n"
            "         'ai_buffers': list(range(1, secs + 1)), 'audio_nonzero': list(range(1, secs + 1)),\n"
            "         'si_dma': [0] * secs, 'gfx_tasks': 5, 'snaps': snaps}\n"
            "rom_id = os.path.basename(os.path.dirname(out))\n"
            "doc = {'schema': 'fn64.stage-d.run.v1', 'rom_sha256': rom_id, 'policy_sha256': pol_sha, 'target_fields': fields,\n"
            "       'vi_fields': fields, 'timed_out': False, 'crash': None, 'trace': trace}\n"
            "if mute_from is not None: doc['mute_from'] = mute_from\n"
            "json.dump(doc, open(os.path.join(out, 'run.json'), 'w'))\n"
            "if not muted and opt.get('--diag-census'):\n"
            "    cols = sorted(['vi_interrupt', 'deliver_os_event_vi', 'deliver_os_event_vi_full', 'deliver_vi_manager',\n"
            "                   'deliver_vi_manager_full', 'si_read_fresh', 'si_read_stale', 'ai_fifo_drained',\n"
            "                   'ai_dma_started', 'ai_dma_complete', 'checkpoint_equal_priority_handoff', 'checkpoint_yield',\n"
            "                   'guest_interrupt_timer', 'cp0_compare_match',\n"
            "                   'deliver_os_event_si', 'deliver_os_event_si_full', 'deliver_os_event_pi', 'deliver_os_event_pi_full',\n"
            "                   'deliver_os_event_sp', 'deliver_os_event_sp_full', 'deliver_os_event_dp', 'deliver_os_event_dp_full',\n"
            "                   'deliver_os_event_ai', 'deliver_os_event_ai_full'])\n"
            "    base = {'vi_interrupt': 60, 'deliver_os_event_vi': 60, 'si_read_fresh': 60, 'checkpoint_yield': 100}\n"
            "    spans = {k: [0, 0, 0, 0] for k in ('pi_dma', 'si_dma_write', 'si_dma_read', 'rcp_task', 'vi_field', 'rdp_tail')}\n"
            "    per_s = [{'counts': [base.get(c, 0) for c in cols], 'spans': spans, 'ai_frames_completed': 0, 'ai_programmed_cycles': 0, 'pi_bytes': 0}] * max(5, secs)\n"
            "    timing = {'schema': 'fn64.timing-census.v1', 'master_cycles_per_second': 93750000, 'end_cycles': 93750000 * len(per_s), 'columns': cols, 'per_second': per_s}\n"
            "    json.dump({'schema': 'fn64.diag-census.v1', 'armed': True, 'entries': [], 'timing': timing}, open(os.path.join(out, 'diag-census.json'), 'w'))\n"
        )
        path.chmod(0o755)

    def test_stage_d_keys_results_and_reuses_all_rows_on_unchanged_sha(self):
        root = Path(self.tmp.name)
        sd_calls = root / "stage-d-calls.txt"
        fake_sd = root / "fake-stage-d"
        self._write_fake_stage_d_script(fake_sd)
        self.queue([
            {"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "args": [],
             "record": {"kind": "census-600f", "scope": "main"}},
            {"id": "stage-d", "kind": "stage-d", "priority": 30, "enabled": True, "select_from": "census-default",
             "record": {"kind": "stage-d", "scope": "main"}},
        ])
        with mock.patch.dict(os.environ, {"SD_CALLS": str(sd_calls)}):
            n1 = self.night("sd1")
            n1.state["binaries"]["stage-d"] = str(fake_sd)
            n1.save()
            src1 = n1.src()
            crit_path = src1 / "tools/stage-d/criteria.toml"
            crit_text = crit_path.read_text().replace("driven_s = 180", "driven_s = 10").replace(
                "d1_horizon_s = 90", "d1_horizon_s = 5").replace("probe_at_s = 100", "probe_at_s = 6").replace(
                "probe_len_s = 20", "probe_len_s = 4").replace("late_window_s = 60", "late_window_s = 4").replace(
                "stall_s = 30", "stall_s = 3")
            crit_path.write_text(crit_text)
            self._sync_working_ledger_into_src(src1)
            self.assertTrue(n1.run())
            self.assertTrue(sd_calls.exists())
            sd_calls.unlink()

            # Full reuse: preserves snaps, restores driven/run.json and timing-verdicts.jsonl, recomputes summary.json.
            n2 = self.night("sd2")
            n2.state["binaries"]["stage-d"] = str(fake_sd)
            n2.save()
            src2 = n2.src()
            (src2 / "tools/stage-d/criteria.toml").write_text(crit_text)
            self._sync_working_ledger_into_src(src2)
            self.assertTrue(n2.run())
        self.assertFalse(sd_calls.exists(), "unchanged SHA must reuse 100% of stage-d verdicts without running stage_d.py")
        self.assertEqual(n2.state["jobs"]["stage-d"]["reused"], 3)
        verdicts = json.loads((n2.dir / "stage-d" / "verdicts.json").read_text())
        self.assertEqual(sorted(verdicts), sorted(ROMS))
        self.assertTrue(all(v["d2"] and v["reused_from"]["run_id"] == 2 for v in verdicts.values()))
        self.assertTrue(all(v["snaps"] == ["snap-00180.png", "snap-00360.png"] for v in verdicts.values()))
        for r in ROMS:
            self.assertTrue((n2.dir / "stage-d" / "runs" / r[:12] / "driven" / "run.json").is_file())
        summary2 = json.loads((n2.dir / "stage-d" / "summary.json").read_text())
        self.assertEqual((summary2["timing"]["roms"], summary2["timing"]["missing_census"]), (3, 0))
        self.assertTrue((n2.dir / "stage-d" / "timing-verdicts.jsonl").is_file())

        # Partial reuse when one ROM's source driven/run.json is missing on disk: ONLY that ROM is dropped and rerun!
        (n2.dir / "stage-d" / "runs" / ROMS[1][:12] / "driven" / "run.json").unlink()
        (n1.dir / "stage-d" / "runs" / ROMS[1][:12] / "driven" / "run.json").unlink()
        with mock.patch.dict(os.environ, {"SD_CALLS": str(sd_calls)}):
            n3 = self.night("sd3")
            n3.state["binaries"]["stage-d"] = str(fake_sd)
            n3.save()
            src3 = n3.src()
            (src3 / "tools/stage-d/criteria.toml").write_text(crit_text)
            self._sync_working_ledger_into_src(src3)
            self.assertTrue(n3.run())
        self.assertEqual(n3.state["jobs"]["stage-d"]["reused"], 2)
        self.assertNotIn("error", json.loads((n3.dir / "stage-d" / "summary.json").read_text())["timing"])
        called = sd_calls.read_text().splitlines()
        self.assertTrue(called and all("rom2.z64" in c for c in called), called)
        verdicts3 = json.loads((n3.dir / "stage-d" / "verdicts.json").read_text())
        self.assertEqual(sorted(verdicts3), sorted(ROMS))
        self.assertTrue(all(v["snaps"] == ["snap-00180.png", "snap-00360.png"] for v in verdicts3.values()))
        summary3 = json.loads((n3.dir / "stage-d" / "summary.json").read_text())
        self.assertEqual((summary3["timing"]["roms"], summary3["timing"]["missing_census"]), (3, 0))
        timing_roms3 = {json.loads(x)["rom"] for x in (n3.dir / "stage-d" / "timing-verdicts.jsonl").read_text().splitlines() if x.strip()}
        self.assertEqual(timing_roms3, {r[:12] for r in ROMS})

        import sqlite3
        db = sqlite3.connect(self.ldir / "ledger.sqlite")
        sd_runs = db.execute("SELECT run_id, exec_mode, flags, COUNT(x.result_key) FROM runs r "
                             "JOIN results x USING (run_id) WHERE r.kind='stage-d' GROUP BY r.run_id").fetchall()
        self.assertEqual(sd_runs, [(2, "dynamic", "", 3), (4, "dynamic", "", 3), (6, "dynamic", "", 3)])
        self.assertEqual(db.execute("SELECT COUNT(DISTINCT result_key) FROM results WHERE run_id IN (2, 4, 6)").fetchone()[0], 3)

    def test_skip_if_sha_unchanged_skips_candidate_arm_and_cohort_on_second_night(self):
        self.queue([
            {"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "args": [],
             "record": {"kind": "census-600f", "scope": "main"}},
            {"id": "census-gk", "kind": "census", "priority": 20, "enabled": True, "args": ["--force-guest-kernel"],
             "diff_against": "census-default", "skip_if_sha_unchanged": True,
             "record": {"kind": "census-600f", "scope": "candidate", "label": "forced-guest"}},
            {"id": "cmd-once", "kind": "command", "priority": 30, "enabled": True, "skip_if_sha_unchanged": True,
             "argv": ["sh", "-c", 'echo ran >> "$FN64_NIGHTLY_DIR/ran.txt"']},
        ])
        n1 = self.night("sk1")
        self.assertTrue(n1.run())
        calls = self.probe.parent / "calls"
        self.assertEqual(len(calls.read_text().splitlines()), 6)
        calls.unlink()
        n2 = self.night("sk2")
        self.assertTrue(n2.run())
        self.assertFalse(calls.exists(), "default reused 100% and candidate arm skipped on unchanged SHA")
        self.assertEqual(n2.state["jobs"]["census-gk"]["skipped"], "sha unchanged")
        self.assertEqual(n2.state["jobs"]["cmd-once"]["skipped"], "sha unchanged")
        self.assertFalse((n2.dir / "cmd-once" / "ran.txt").exists())

    def test_aot_parity_selection_comparison_and_reuse(self):
        # Pure selection: new_d1 -> canaries -> deterministic rotating slice of D2, hard-clamped to <=20.
        pool = [f"{i:064x}" for i in range(1, 31)]
        picked1 = nightly_aot_parity.select_parity_roms(
            stage_a_pass=set(pool),
            stage_d1=set(pool),
            stage_d2=set(pool),
            prior_verified=set(pool[2:]),
            canaries=[pool[5], pool[6]],
            night_name="2026-12-20",
            rotating_slice=15,
            max_roms=20,
        )
        self.assertEqual(len(picked1), 19)  # 2 new_d1 + 2 canaries + 15 rotating
        self.assertEqual([b for _, b in picked1[:4]], ["new_d1", "new_d1", "canary", "canary"])
        self.assertEqual(sum(b == "rotating_d2" for _, b in picked1), 15)
        # Finding 10a: hard 20-ROM ceiling enforced even when caller requests max_roms=50!
        capped = nightly_aot_parity.select_parity_roms(
            stage_a_pass=set(pool), stage_d1=set(pool), stage_d2=set(pool),
            prior_verified=set(), canaries=[], night_name="2026-12-20",
            rotating_slice=25, max_roms=50,
        )
        self.assertEqual(len(capped), 20)
        picked2 = nightly_aot_parity.select_parity_roms(
            stage_a_pass=set(pool), stage_d1=set(pool), stage_d2=set(pool),
            prior_verified=set(pool[2:]), canaries=[pool[5], pool[6]],
            night_name="2026-12-21", rotating_slice=15, max_roms=20,
        )
        rot1 = {s for s, b in picked1 if b == "rotating_d2"}
        rot2 = {s for s, b in picked2 if b == "rotating_d2"}
        self.assertNotEqual(rot1, rot2, "rotating slice advances deterministically across dates")

        # Pure record comparison: pass, frame divergence, counter mismatch, aot crash, dynamic/aot timeouts.
        base = {"outcome": "completed", "vi_fields": 600, "gfx_tasks": 12, "first_nonuniform_field": 5,
                "frame_hashes": [f"h{i}" for i in range(600)], "field_cpu_ns": [10_000_000] * 600}
        ok = nightly_aot_parity.compare_records(base, base, 0, 0)
        self.assertTrue(ok["parity_ok"] and ok["parity_status"] == "pass" and ok["aot_ms_per_vi"] == 10.0)
        self.assertEqual((ok["aot_complete"], ok["dynamic_complete"], ok["timed_out"]), (True, True, False))
        div_hashes = list(base["frame_hashes"])
        div_hashes[299] = "DIFF"
        div = nightly_aot_parity.compare_records(base, {**base, "frame_hashes": div_hashes}, 0, 0)
        self.assertEqual((div["parity_ok"], div["parity_status"], div["first_diff_field"]), (False, "frame_divergence", 300))
        cnt = nightly_aot_parity.compare_records(base, {**base, "gfx_tasks": 11}, 0, 0)
        self.assertEqual((cnt["parity_ok"], cnt["parity_status"]), (False, "counter_mismatch"))
        crash = nightly_aot_parity.compare_records(base, {"outcome": "failed"}, 0, 101)
        self.assertEqual((crash["parity_ok"], crash["parity_status"]), (False, "aot_crash"))
        dyn_to = nightly_aot_parity.compare_records({"outcome": "timeout", "timed_out": True}, base, -15, 0)
        self.assertEqual((dyn_to["parity_ok"], dyn_to["parity_status"], dyn_to["timed_out"], dyn_to["dynamic_timed_out"]),
                         (False, "dynamic_timeout", True, True))
        aot_to = nightly_aot_parity.compare_records(base, {"outcome": "timeout", "timed_out": True}, 0, -15)
        self.assertEqual((aot_to["parity_ok"], aot_to["parity_status"], aot_to["timed_out"], aot_to["aot_timed_out"]),
                         (False, "aot_timeout", True, True))

        # End-to-end mocked AotParityJob: requires Stage D replay trace, keys on BOTH binaries + replay, reuses on unchanged inputs.
        root = Path(self.tmp.name)
        tools = root / "parity-tools"
        tools.mkdir()
        (tools / "discover").write_text(FAKE_DISCOVER)
        (tools / "discover").chmod(0o755)
        parity_calls = root / "parity-calls.txt"
        fake_bin = tools / "parity-probe"
        fake_bin.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "opt = dict(zip(sys.argv[1::2], sys.argv[2::2]))\n"
            "pads = json.load(open(opt['--field-replay']))\n"
            "assert pads[180] == [4096, 3, -2], pads[180]\n"
            "open(os.environ['PARITY_CALLS'], 'a').write(os.path.basename(sys.argv[0]) + ':' + os.path.basename(opt['--rom']) + '\\n')\n"
            "n = int(opt['--fields'])\n"
            "json.dump({'path': 'aot', 'input_provenance':'unstamped diagnostic input', 'outcome': 'completed', 'vi_fields': n, 'vi_irqs': n, 'gfx_tasks': 8,\n"
            "           'audio_tasks': 2, 'first_nonuniform_field': 4, 'frame_hashes': [f'f{i}' for i in range(n)],\n"
            "           'field_cpu_ns': [12_000_000] * n}, open(opt['--record'], 'w'))\n"
        )
        fake_bin.chmod(0o755)
        k10_file = tools / "k10.jsonl"
        k10_file.write_text("{}\n")
        self.queue([{"id": "aot-parity", "kind": "aot-parity", "priority": 42, "enabled": True,
                     "work_dir": str(root / "work"), "preset": nightly.PERF_PRESET, "max_roms": 99,
                     "record": {"kind": "aot-600f", "scope": "main", "mode": "aot"}}])
        env = {"FAKE_SHA": self.sha, "FAKE_AOT": str(fake_bin), "PARITY_CALLS": str(parity_calls)}
        with mock.patch.dict(os.environ, env), \
                mock.patch.object(nightly_perf.PerfJob, "tools", lambda job, src, k10=True: (tools / "discover", k10_file)), \
                mock.patch.object(nightly_perf.PerfJob, "src", lambda job: job.night.src()):
            for date in ("ap1", "ap2"):
                n = self.night(date)
                self._sync_working_ledger_into_src(n.src())
                n.state["binaries"]["k10-probe"] = str(fake_bin)
                n.save()
                job_obj = nightly_aot_parity.AotParityJob(n, n.q["jobs"][0])
                self.assertEqual(job_obj.max_roms, 20, "AotParityJob must enforce hard 20-ROM ceiling")
                sa_dir = nightly.private_dir(n.dir / "stage-a")
                (sa_dir / "aot-gate.jsonl").write_text(
                    "".join(json.dumps(self._cold_gate_pass(r)) + "\n" for r in (ROMS[0], ROMS[2]))
                )
                sd_dir = nightly.private_dir(n.dir / "stage-d")
                (sd_dir / "verdicts.json").write_text(
                    json.dumps({r: {"d0": True, "d1": True, "d2": True} for r in (ROMS[0], ROMS[2])})
                )
                for r in (ROMS[0], ROMS[2]):
                    driven_dir = nightly.private_dir(sd_dir / "runs" / r[:12] / "driven")
                    (driven_dir / "run.json").write_text(json.dumps({
                        "schema": "fn64.stage-d.run.v1",
                        "trace": {"holds": [{"from": 180, "to": 600, "buttons": 4096, "stick": [3, -2], "reads": 5}]},
                    }))
                self.assertTrue(n.run())
                if date == "ap1":
                    self.assertEqual(len(parity_calls.read_text().splitlines()), 4)  # 2 ROMs x (dyn + aot)
                    parity_calls.unlink()
                else:
                    self.assertFalse(parity_calls.exists(), "unchanged SHA + binaries + replays must reuse 100% of aot-parity rows")
                    self.assertEqual(n.state["jobs"]["aot-parity"]["reused"], 2)
                    self.assertIn("## AOT parity (600f)", (n.dir / "report.md").read_text())

            # Finding 6: changing the Dynamic K10 binary invalidates reuse and forces re-execution!
            fake_bin2 = tools / "parity-probe-v2"
            fake_bin2.write_text(fake_bin.read_text() + "# v2\n")
            fake_bin2.chmod(0o755)
            n3 = self.night("ap3")
            self._sync_working_ledger_into_src(n3.src())
            n3.state["binaries"]["k10-probe"] = str(fake_bin2)
            n3.save()
            sa_dir = nightly.private_dir(n3.dir / "stage-a")
            (sa_dir / "aot-gate.jsonl").write_text(
                "".join(json.dumps(self._cold_gate_pass(r)) + "\n" for r in (ROMS[0], ROMS[2]))
            )
            sd_dir = nightly.private_dir(n3.dir / "stage-d")
            (sd_dir / "verdicts.json").write_text(
                json.dumps({r: {"d0": True, "d1": True, "d2": True} for r in (ROMS[0], ROMS[2])})
            )
            for r in (ROMS[0], ROMS[2]):
                driven_dir = nightly.private_dir(sd_dir / "runs" / r[:12] / "driven")
                (driven_dir / "run.json").write_text(json.dumps({
                    "schema": "fn64.stage-d.run.v1",
                    "trace": {"holds": [{"from": 180, "to": 600, "buttons": 4096, "stick": [3, -2], "reads": 5}]},
                }))
            self.assertTrue(n3.run())
            self.assertEqual(len(parity_calls.read_text().splitlines()), 4, "changed dynamic binary must invalidate reuse")
            self.assertEqual(n3.state["jobs"]["aot-parity"]["reused"], 0)

        import sqlite3
        db = sqlite3.connect(self.ldir / "ledger.sqlite")
        self.assertEqual(db.execute("SELECT run_id, kind, exec_mode, COUNT(x.result_key) FROM runs r "
                                    "JOIN results x USING (run_id) GROUP BY r.run_id").fetchall(),
                         [(1, "aot-600f", "aot", 2), (2, "aot-600f", "aot", 2), (3, "aot-600f", "aot", 2)])

    def test_findings6_7_8_aot_parity_missing_replay_historical_rc0_receipt_validation_and_error_isolation(self):
        import ledger
        root = Path(self.tmp.name)

        # Finding 7: historical rc=0 aot-600f row WITHOUT parity_ok:true is NOT treated as parity-verified.
        hist = root / "hist-aot.jsonl"
        hist.write_text(json.dumps({"sha256": ROMS[0], "rc": 0, "vi_irqs": 600, "vi_fields": 600, "gfx_tasks": 5, "mode": "aot"}) + "\n")
        self.assertEqual(ledger.main(["--dir", str(self.ldir), "--no-summary", "record", "--kind", "aot-600f",
                                      "--sha", self.sha, "--mode", "aot", "--no-html", str(hist)]), 0)
        # Also record a divergent parity row (rc=0, parity_ok=False) -> also NOT parity-verified.
        div = root / "div-aot.jsonl"
        div.write_text(json.dumps({
            "sha256": ROMS[1], "rc": 0, "vi_irqs": 600, "vi_fields": 600, "gfx_tasks": 5, "mode": "aot",
            "parity_ok": False, "parity_status": "frame_divergence",
            "parity_counters_match": True, "parity_checkpoints_match": False,
        }) + "\n")
        self.assertEqual(ledger.main(["--dir", str(self.ldir), "--no-summary", "record", "--kind", "aot-600f",
                                      "--sha", self.sha, "--mode", "aot", "--no-html", str(div)]), 0)
        # And one genuinely parity-verified row -> IS parity-verified.
        good = root / "good-aot.jsonl"
        good.write_text(json.dumps({
            "sha256": ROMS[2], "rc": 0, "vi_irqs": 600, "vi_fields": 600, "gfx_tasks": 5, "mode": "aot",
            "parity_ok": True, "parity_status": "pass", "outcome": "completed",
            "aot_outcome": "completed", "dynamic_outcome": "completed",
            "aot_rc": 0, "dynamic_rc": 0,
            "parity_counters_match": True, "parity_checkpoints_match": True,
            "aot_complete": True, "dynamic_complete": True,
            "timed_out": False, "aot_timed_out": False, "dynamic_timed_out": False,
        }) + "\n")
        self.assertEqual(ledger.main(["--dir", str(self.ldir), "--no-summary", "record", "--kind", "aot-600f",
                                      "--sha", self.sha, "--mode", "aot", "--no-html", str(good)]), 0)

        self.queue([
            {"id": "aot-parity", "kind": "aot-parity", "priority": 42, "enabled": True,
             "work_dir": str(root / "work"), "preset": nightly.PERF_PRESET,
             "record": {"kind": "aot-600f", "scope": "main", "mode": "aot"}},
            {"id": "after-parity", "kind": "command", "priority": 50, "enabled": True,
             "argv": ["sh", "-c", 'echo ok > "$FN64_NIGHTLY_DIR/ran"']},
        ])

        # Finding 8: PerfJob.build validates cached receipt against preset & inputs, and enforces build timeout!
        tools = root / "p8-tools"
        tools.mkdir()
        build_calls = root / "build-calls.txt"
        fake_disc = tools / "discover"
        fake_disc.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, shutil, sys, time\n"
            "a = sys.argv[1:]\n"
            "opt = dict(zip(a[1::2], a[2::2]))\n"
            "open(os.environ['BUILD_CALLS'], 'a').write(opt['--profile'] + ':' + os.path.basename(opt['--rom']) + '\\n')\n"
            "if os.environ.get('SLEEP_BUILD'):\n"
            "    time.sleep(5)\n"
            "if 'rom1' in opt['--rom'] and os.environ.get('BAD_RECEIPT_ROM1'):\n"
            "    print('not valid json'); sys.exit(2)\n"
            "shutil.copy(os.environ['FAKE_AOT'], opt['--out']); os.chmod(opt['--out'], 0o700)\n"
            "print(json.dumps({'fn64_sha': os.environ['FAKE_SHA'], 'profile': opt['--profile'], 'status': 'built'}))\n"
        )
        fake_disc.chmod(0o755)
        fake_bin = tools / "probe"
        fake_bin.write_text(
            "#!/usr/bin/env python3\n"
            "import json, sys\n"
            "opt = dict(zip(sys.argv[1::2], sys.argv[2::2]))\n"
            "n = int(opt['--fields'])\n"
            "json.dump({'path': 'aot', 'outcome': 'completed', 'vi_fields': n, 'vi_irqs': n, 'gfx_tasks': 8,\n"
            "           'first_nonuniform_field': 4, 'frame_hashes': [f'f{i}' for i in range(n)],\n"
            "           'field_cpu_ns': [10_000_000] * n}, open(opt['--record'], 'w'))\n"
        )
        fake_bin.chmod(0o755)
        k10_file = tools / "k10.jsonl"
        k10_file.write_text("{}\n")

        n_check = self.night("p8-check")
        self._sync_working_ledger_into_src(n_check.src())
        n_check.state["binaries"]["k10-probe"] = str(fake_bin)
        n_check.save()
        ap_job = nightly_aot_parity.AotParityJob(n_check, n_check.q["jobs"][0])
        self.assertEqual(ap_job._prior_verified_aot_600f(), {ROMS[2]},
                         "only explicit parity_ok:true pass counts as prior verified")

        # Validate receipt cache invalidation on preset change and explicit build timeout.
        pjob_a = nightly_perf.PerfJob(n_check, {"id": "p", "work_dir": str(root / "w-cache"), "preset": "play-o3-thin"})
        pjob_b = nightly_perf.PerfJob(n_check, {"id": "p", "work_dir": str(root / "w-cache"), "preset": "fast-compile"})
        rom_path = Path(n_check.index()[0]["path"])
        case = {"rank": "parity-cache", "sha256": ROMS[0]}
        with mock.patch.dict(os.environ, {"BUILD_CALLS": str(build_calls), "FAKE_SHA": self.sha, "FAKE_AOT": str(fake_bin)}):
            pjob_a.build(case, rom_path, fake_disc, k10_file, n_check.src())
            pjob_a.build(case, rom_path, fake_disc, k10_file, n_check.src())  # cached hit
            self.assertEqual(len(build_calls.read_text().splitlines()), 1)
            # Preset change MUST invalidate cached receipt and rebuild!
            pjob_b.build(case, rom_path, fake_disc, k10_file, n_check.src())
            self.assertEqual(len(build_calls.read_text().splitlines()), 2)
            # Explicit wall-clock build timeout raises NightlyError cleanly.
            with mock.patch.dict(os.environ, {"SLEEP_BUILD": "1"}):
                with self.assertRaisesRegex(nightly.NightlyError, "timed out"):
                    pjob_b.build({"rank": "parity-to", "sha256": ROMS[0]}, rom_path, fake_disc, k10_file,
                                 n_check.src(), build_timeout_s=1)

        # End-to-end: ROMS[0] has invalid build receipt (isolated -> build_error), ROMS[1] has NO Stage D replay
        # (refused -> missing_replay, NEVER neutral pads), ROMS[2] succeeds, AND subsequent job `after-parity` runs!
        build_calls.unlink()
        env = {"BUILD_CALLS": str(build_calls), "FAKE_SHA": self.sha, "FAKE_AOT": str(fake_bin), "BAD_RECEIPT_ROM1": "1"}
        with mock.patch.dict(os.environ, env), \
                mock.patch.object(nightly_perf.PerfJob, "tools", lambda job, src, k10=True: (fake_disc, k10_file)), \
                mock.patch.object(nightly_perf.PerfJob, "src", lambda job: job.night.src()):
            n_iso = self.night("p8-iso")
            self._sync_working_ledger_into_src(n_iso.src())
            n_iso.state["binaries"]["k10-probe"] = str(fake_bin)
            n_iso.save()
            sa_dir = nightly.private_dir(n_iso.dir / "stage-a")
            (sa_dir / "aot-gate.jsonl").write_text(
                "".join(json.dumps(self._cold_gate_pass(r)) + "\n" for r in ROMS)
            )
            sd_dir = nightly.private_dir(n_iso.dir / "stage-d")
            (sd_dir / "verdicts.json").write_text(
                json.dumps({r: {"d0": True, "d1": True, "d2": True} for r in ROMS})
            )
            # Give ROMS[0] and ROMS[2] Stage D driven traces, intentionally OMIT ROMS[1]!
            for r in (ROMS[0], ROMS[2]):
                ddir = nightly.private_dir(sd_dir / "runs" / r[:12] / "driven")
                (ddir / "run.json").write_text(json.dumps({
                    "schema": "fn64.stage-d.run.v1",
                    "trace": {"holds": [{"from": 180, "to": 600, "buttons": 4096, "stick": [3, -2], "reads": 5}]},
                }))
            self.assertTrue(n_iso.run())

        rows = {json.loads(x)["sha256"]: json.loads(x) for x in (n_iso.dir / "aot-parity" / "aot-600f.jsonl").read_text().splitlines()}
        self.assertEqual(rows[ROMS[0]]["parity_status"], "build_error")
        self.assertEqual(rows[ROMS[1]]["parity_status"], "missing_replay")
        self.assertEqual(rows[ROMS[2]]["parity_status"], "pass")
        self.assertTrue((n_iso.dir / "after-parity" / "ran").is_file(), "per-ROM parity error must not abort subsequent jobs")

        # Finding 6: restoring replay trace via Stage D `reused_from.run_id` when local runs/<sha12>/driven is absent!
        sd_src = root / "sd-reused-source"
        (sd_src / "runs" / ROMS[0][:12] / "driven").mkdir(parents=True)
        (sd_src / "runs" / ROMS[0][:12] / "driven" / "run.json").write_text(json.dumps({
            "schema": "fn64.stage-d.run.v1",
            "trace": {"holds": [{"from": 60, "to": 300, "buttons": 128, "stick": [1, 2], "reads": 4}]},
        }))
        (sd_src / "verdicts.json").write_text(json.dumps({
            ROMS[0]: {"d0": True, "d1": True, "d2": True, "fields": 600, "timed_out": False, "crash": None},
        }))
        self.assertEqual(ledger.main(["--dir", str(self.ldir), "--no-summary", "record", "--kind", "stage-d",
                                      "--sha", self.sha, "--no-html", str(sd_src)]), 0)
        reused_holds = ap_job._resolve_stage_d_driven(ROMS[0], {ROMS[0]: {"reused_from": {"run_id": 4}}})
        self.assertIsNotNone(reused_holds)
        self.assertEqual(reused_holds[0][0]["buttons"], 128)

        # KeyboardInterrupt must NOT be swallowed by error isolation!
        with mock.patch.object(nightly_perf.PerfJob, "build", side_effect=KeyboardInterrupt):
            with self.assertRaises(KeyboardInterrupt):
                ap_job.measure_one(
                    n_check.index()[0], "new_d1", fake_disc, k10_file, fake_bin, n_check.src(),
                    pads=n_iso.dir / "aot-parity" / ROMS[0][:12] / "pads-600f.json",
                    pads_sha="a" * 64,
                )

    def test_a_failed_timing_check_stays_in_the_merged_stage_d_summary(self):
        kept = [{"rom": ROMS[0][:12], "status": "pass", "invariant": "x"}]
        summary = nightly._stage_d_timing_summary(kept, ROMS[:2], [7], "checker exit 2")
        self.assertEqual((summary["roms"], summary["missing_census"], summary["error"]), (1, 1, "checker exit 2"))

    def test_r2_finding5_stage_d_reuse_rejects_missing_empty_and_malformed_holds(self):
        root = Path(self.tmp.name)
        # Unit-level equivalence between nightly.load_stage_d_driven_holds / _is_valid_stage_d_driven
        # and nightly_aot_parity._load_driven_holds.
        bad_docs = [
            None,
            {},
            {"schema": "fn64.stage-d.run.v1", "trace": {}},
            {"schema": "fn64.stage-d.run.v1", "trace": {"holds": []}},
            {"schema": "fn64.stage-d.run.v1", "trace": {"holds": ["not-a-dict"]}},
            {"schema": "fn64.stage-d.run.v1", "trace": {"holds": [{"from": True, "to": 200, "buttons": 1, "stick": [0, 0]}]}},
            {"schema": "fn64.stage-d.run.v1", "trace": {"holds": [{"from": 200, "to": 100, "buttons": 1, "stick": [0, 0]}]}},
            {"schema": "fn64.stage-d.run.v1", "trace": {"holds": [{"from": 100, "to": 200, "buttons": "A", "stick": [0, 0]}]}},
            {"schema": "fn64.stage-d.run.v1", "trace": {"holds": [{"from": 100, "to": 200, "buttons": 1, "stick": [0]}]}},
            {"schema": "fn64.stage-d.run.v1", "trace": {"holds": [{"from": 100, "to": 200, "buttons": 1, "stick": [0, False]}]}},
            {"trace": {"holds": [{"from": 60, "to": 600, "buttons": 4096, "stick": [3, -2]}]}},
            {"schema": "fn64.stage-d.clock-shifted-run.v1",
             "trace": {"holds": [{"from": 60, "to": 600, "buttons": 4096, "stick": [3, -2]}]}},
        ]
        for idx, doc in enumerate(bad_docs):
            p = root / f"holds-bad-{idx}.json"
            if doc is not None:
                p.write_text(json.dumps(doc))
            self.assertFalse(nightly._is_valid_stage_d_driven(p), doc)
            self.assertIsNone(nightly.load_stage_d_driven_holds(p), doc)
            self.assertIsNone(nightly_aot_parity._load_driven_holds(p), doc)
        good_p = root / "holds-good.json"
        good_p.write_text(json.dumps({"schema": "fn64.stage-d.run.v1", "trace": {"holds": [{"from": 60, "to": 600, "buttons": 4096, "stick": [3, -2]}]}}))
        self.assertTrue(nightly._is_valid_stage_d_driven(good_p))
        self.assertEqual(nightly.load_stage_d_driven_holds(good_p), nightly_aot_parity._load_driven_holds(good_p))

        # End-to-end Stage D reuse restoration drops ROMs with empty or malformed holds and reruns ONLY them.
        sd_calls = root / "sd-holds-calls.txt"
        fake_sd = root / "fake-stage-d-holds"
        self._write_fake_stage_d_script(fake_sd)
        self.queue([
            {"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "args": [],
             "record": {"kind": "census-600f", "scope": "main"}},
            {"id": "stage-d", "kind": "stage-d", "priority": 30, "enabled": True, "select_from": "census-default",
             "record": {"kind": "stage-d", "scope": "main"}},
        ])
        with mock.patch.dict(os.environ, {"SD_CALLS": str(sd_calls)}):
            n1 = self.night("sdh1")
            n1.state["binaries"]["stage-d"] = str(fake_sd)
            n1.save()
            src1 = n1.src()
            crit_path = src1 / "tools/stage-d/criteria.toml"
            crit_text = crit_path.read_text().replace("driven_s = 180", "driven_s = 10").replace(
                "d1_horizon_s = 90", "d1_horizon_s = 5").replace("probe_at_s = 100", "probe_at_s = 6").replace(
                "probe_len_s = 20", "probe_len_s = 4").replace("late_window_s = 60", "late_window_s = 4").replace(
                "stall_s = 30", "stall_s = 3")
            crit_path.write_text(crit_text)
            self._sync_working_ledger_into_src(src1)
            self.assertTrue(n1.run())
            sd_calls.unlink()

            # Corrupt ROMS[0] driven holds to empty [] and ROMS[1] driven holds to malformed entry; leave ROMS[2] valid.
            p0 = n1.dir / "stage-d" / "runs" / ROMS[0][:12] / "driven" / "run.json"
            d0 = json.loads(p0.read_text())
            d0["trace"]["holds"] = []
            p0.write_text(json.dumps(d0))
            p1 = n1.dir / "stage-d" / "runs" / ROMS[1][:12] / "driven" / "run.json"
            d1 = json.loads(p1.read_text())
            d1["trace"]["holds"] = [{"from": "bad", "to": 600, "buttons": 0, "stick": [0, 0]}]
            p1.write_text(json.dumps(d1))

            n2 = self.night("sdh2")
            n2.state["binaries"]["stage-d"] = str(fake_sd)
            n2.save()
            src2 = n2.src()
            (src2 / "tools/stage-d/criteria.toml").write_text(crit_text)
            self._sync_working_ledger_into_src(src2)
            self.assertTrue(n2.run())

        self.assertEqual(n2.state["jobs"]["stage-d"]["reused"], 1)
        called = sd_calls.read_text().splitlines()
        self.assertTrue(any("rom1.z64" in c for c in called), called)
        self.assertTrue(any("rom2.z64" in c for c in called), called)
        self.assertFalse(any("rom3.z64" in c for c in called), called)
        verdicts2 = json.loads((n2.dir / "stage-d" / "verdicts.json").read_text())
        self.assertIn("reused_from", verdicts2[ROMS[2]])
        self.assertNotIn("reused_from", verdicts2[ROMS[0]])
        self.assertNotIn("reused_from", verdicts2[ROMS[1]])

    def test_r2_finding6_aot_parity_resume_validates_full_identity(self):
        root = Path(self.tmp.name)
        tools = root / "resume-tools"
        tools.mkdir()
        (tools / "discover").write_text(FAKE_DISCOVER)
        (tools / "discover").chmod(0o755)
        parity_calls = root / "resume-calls.txt"
        fake_bin = tools / "parity-probe"
        fake_bin.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "opt = dict(zip(sys.argv[1::2], sys.argv[2::2]))\n"
            "open(os.environ['PARITY_CALLS'], 'a').write(os.path.basename(sys.argv[0]) + ':' + os.path.basename(opt['--rom']) + '\\n')\n"
            "n = int(opt['--fields'])\n"
            "json.dump({'path': 'aot', 'outcome': 'completed', 'vi_fields': n, 'vi_irqs': n, 'gfx_tasks': 8,\n"
            "           'audio_tasks': 2, 'first_nonuniform_field': 4, 'frame_hashes': [f'f{i}' for i in range(n)],\n"
            "           'field_cpu_ns': [12_000_000] * n}, open(opt['--record'], 'w'))\n"
        )
        fake_bin.chmod(0o755)
        k10_file = tools / "k10.jsonl"
        k10_file.write_text("{}\n")

        self.queue([{"id": "aot-parity", "kind": "aot-parity", "priority": 42, "enabled": True,
                     "work_dir": str(root / "work"), "preset": nightly.PERF_PRESET,
                     "record": {"kind": "aot-600f", "scope": "main", "mode": "aot"}}])

        n = self.night("ap-resume")
        self._sync_working_ledger_into_src(n.src())
        n.state["binaries"]["k10-probe"] = str(fake_bin)
        n.save()
        sa_dir = nightly.private_dir(n.dir / "stage-a")
        (sa_dir / "aot-gate.jsonl").write_text(
            "".join(json.dumps(self._cold_gate_pass(r)) + "\n" for r in (ROMS[0], ROMS[2]))
        )
        sd_dir = nightly.private_dir(n.dir / "stage-d")
        (sd_dir / "verdicts.json").write_text(
            json.dumps({r: {"d0": True, "d1": True, "d2": True} for r in (ROMS[0], ROMS[2])})
        )
        holds = [{"from": 180, "to": 600, "buttons": 4096, "stick": [3, -2], "reads": 5}]
        for r in (ROMS[0], ROMS[2]):
            ddir = nightly.private_dir(sd_dir / "runs" / r[:12] / "driven")
            (ddir / "run.json").write_text(json.dumps({"schema": "fn64.stage-d.run.v1", "trace": {"holds": holds}}))

        # Pre-compute the exact current identity to craft one matching checkpoint row (ROMS[0])
        # and one stale checkpoint row (ROMS[2], matching sha256 only with a stale dynamic_binary_sha256).
        pads = nightly_aot_parity.pads_from_holds(holds, nightly_aot_parity.FIELDS)
        pads_tmp = root / "tmp-pads.json"
        nightly.write_json(pads_tmp, pads)
        pads_sha = nightly.file_sha256(pads_tmp)
        discover_sha = nightly.file_sha256(tools / "discover")
        k10_sha = nightly.file_sha256(k10_file)
        dyn_sha = nightly.file_sha256(fake_bin)
        replay_digest = nightly_aot_parity.replay_inputs_digest({ROMS[0]: pads_sha, ROMS[2]: pads_sha})
        ident = nightly_aot_parity.aot_parity_identity(
            self.sha, nightly.PERF_PRESET, discover_sha, k10_sha, dyn_sha, replay_digest
        )
        ident_sha = nightly_aot_parity.identity_digest(ident)

        matching_row = {
            "sha256": ROMS[0], "fn64_sha": self.sha, "mode": "aot", "preset": nightly.PERF_PRESET,
            "selection_bucket": "new_d1", "rc": 0, "outcome": "completed",
            "vi_fields": 600, "vi_irqs": 600, "gfx_tasks": 8, "first_nonuniform_field": 4,
            "parity_ok": True, "parity_status": "pass",
            "parity_counters_match": True, "parity_checkpoints_match": True,
            "aot_complete": True, "dynamic_complete": True,
            "aot_outcome": "completed", "dynamic_outcome": "completed",
            "aot_rc": 0, "dynamic_rc": 0,
            "timed_out": False, "aot_timed_out": False, "dynamic_timed_out": False,
            "aot_builder_sha256": discover_sha, "k10_artifacts_sha256": k10_sha,
            "dynamic_binary_sha256": dyn_sha, "replay_inputs_sha256": replay_digest,
            "identity_sha256": ident_sha, "replay_sha256": pads_sha,
            "resumed_marker": "valid-kept",
        }
        stale_row = {
            **matching_row,
            "sha256": ROMS[2],
            "dynamic_binary_sha256": "0" * 64,
            "identity_sha256": "f" * 64,
            "parity_ok": False,
            "parity_status": "frame_divergence",
            "resumed_marker": "stale-must-be-dropped",
        }
        # Unit check: every single identity field mismatch is rejected by _resumed_row_matches_identity.
        check_kw = dict(
            expected_sha=ROMS[0], expected_fn64_sha=self.sha, expected_preset=nightly.PERF_PRESET,
            expected_discover_sha=discover_sha, expected_k10_artifacts_sha=k10_sha,
            expected_dynamic_sha=dyn_sha, expected_replay_inputs_sha=replay_digest,
            expected_identity_sha=ident_sha, expected_replay_sha=pads_sha,
        )
        self.assertTrue(nightly_aot_parity._resumed_row_matches_identity(matching_row, **check_kw))
        for field in (
            "fn64_sha", "preset", "aot_builder_sha256", "k10_artifacts_sha256",
            "dynamic_binary_sha256", "replay_inputs_sha256", "identity_sha256", "replay_sha256",
        ):
            mut = dict(matching_row)
            mut[field] = "bad"
            self.assertFalse(nightly_aot_parity._resumed_row_matches_identity(mut, **check_kw), field)
            mut_missing = dict(matching_row)
            del mut_missing[field]
            self.assertFalse(nightly_aot_parity._resumed_row_matches_identity(mut_missing, **check_kw), f"missing {field}")

        # Unit check: bare identity-only dicts and incomplete result rows are rejected.
        bare_identity_row = {
            "sha256": ROMS[0], "fn64_sha": self.sha, "preset": nightly.PERF_PRESET,
            "aot_builder_sha256": discover_sha, "k10_artifacts_sha256": k10_sha,
            "dynamic_binary_sha256": dyn_sha, "replay_inputs_sha256": replay_digest,
            "identity_sha256": ident_sha, "replay_sha256": pads_sha,
        }
        self.assertFalse(nightly_aot_parity._resumed_row_matches_identity(bare_identity_row, **check_kw))
        self.assertFalse(
            nightly_aot_parity._resumed_row_matches_identity(
                {**bare_identity_row, "parity_status": "pass", "parity_ok": True},
                **check_kw,
            )
        )
        self.assertFalse(
            nightly_aot_parity._resumed_row_matches_identity(
                {**bare_identity_row, "parity_status": "", "parity_ok": False, "rc": 1, "outcome": "failed"},
                **check_kw,
            )
        )

        ap_dir = nightly.private_dir(n.dir / "aot-parity")
        # Include valid matching row, stale row, bare identity-only row for ROMS[2], and invalid UTF-8 bytes.
        bare_rom2 = {**bare_identity_row, "sha256": ROMS[2]}
        (ap_dir / "aot-600f.jsonl").write_bytes(
            (json.dumps(matching_row) + "\n").encode("utf-8")
            + b'{"sha256": "' + b"\xff\xfe\x80" + b'"}\n'
            + (json.dumps(bare_rom2) + "\n").encode("utf-8")
            + (json.dumps(stale_row) + "\n").encode("utf-8")
        )

        env = {"FAKE_SHA": self.sha, "FAKE_AOT": str(fake_bin), "PARITY_CALLS": str(parity_calls)}
        with mock.patch.dict(os.environ, env), \
                mock.patch.object(nightly_perf.PerfJob, "tools", lambda job, src, k10=True: (tools / "discover", k10_file)), \
                mock.patch.object(nightly_perf.PerfJob, "src", lambda job: job.night.src()):
            self.assertTrue(n.run())

        # Only ROMS[2] (rom3.z64) ran; ROMS[0] was resumed cleanly; invalid UTF-8, bare, and stale rows were discarded!
        calls = parity_calls.read_text().splitlines()
        self.assertEqual(len(calls), 2, calls)
        self.assertTrue(all("rom3.z64" in c for c in calls), calls)
        final_rows = [json.loads(x) for x in (ap_dir / "aot-600f.jsonl").read_text().splitlines() if x.strip()]
        self.assertEqual(len(final_rows), 2)
        by_sha = {r["sha256"]: r for r in final_rows}
        self.assertEqual(by_sha[ROMS[0]].get("resumed_marker"), "valid-kept")
        self.assertNotIn("resumed_marker", by_sha[ROMS[2]])
        self.assertTrue(by_sha[ROMS[2]]["parity_ok"])
        self.assertEqual(by_sha[ROMS[2]]["identity_sha256"], ident_sha)

        # Missing trailing newline on a checkpoint with ONLY valid rows must still rewrite atomically
        # with a trailing newline before subsequent appends, preventing two JSON objects on one line!
        parity_calls.unlink()
        n_nl = self.night("ap-resume-no-nl")
        self._sync_working_ledger_into_src(n_nl.src())
        n_nl.state["binaries"]["k10-probe"] = str(fake_bin)
        n_nl.save()
        sa_nl = nightly.private_dir(n_nl.dir / "stage-a")
        (sa_nl / "aot-gate.jsonl").write_text(
            "".join(json.dumps(self._cold_gate_pass(r)) + "\n" for r in (ROMS[0], ROMS[2]))
        )
        sd_nl = nightly.private_dir(n_nl.dir / "stage-d")
        (sd_nl / "verdicts.json").write_text(
            json.dumps({r: {"d0": True, "d1": True, "d2": True} for r in (ROMS[0], ROMS[2])})
        )
        for r in (ROMS[0], ROMS[2]):
            ddir = nightly.private_dir(sd_nl / "runs" / r[:12] / "driven")
            (ddir / "run.json").write_text(json.dumps({"schema": "fn64.stage-d.run.v1", "trace": {"holds": holds}}))
        ap_nl = nightly.private_dir(n_nl.dir / "aot-parity")
        # Write valid matching_row WITHOUT trailing newline!
        (ap_nl / "aot-600f.jsonl").write_bytes(json.dumps(matching_row).encode("utf-8"))
        self.queue([{"id": "aot-parity", "kind": "aot-parity", "priority": 42, "enabled": True,
                     "work_dir": str(root / "work"), "preset": nightly.PERF_PRESET, "reuse": False,
                     "record": {"kind": "aot-600f", "scope": "main", "mode": "aot"}}])
        n_nl.q = nightly.load_queue()
        with mock.patch.dict(os.environ, env), \
                mock.patch.object(nightly_perf.PerfJob, "tools", lambda job, src, k10=True: (tools / "discover", k10_file)), \
                mock.patch.object(nightly_perf.PerfJob, "src", lambda job: job.night.src()):
            self.assertTrue(n_nl.run())
        nl_bytes = (ap_nl / "aot-600f.jsonl").read_bytes()
        self.assertTrue(nl_bytes.endswith(b"\n"))
        nl_lines = [line for line in nl_bytes.decode("utf-8").splitlines() if line.strip()]
        self.assertEqual(len(nl_lines), 2, "each JSON object must be on its own line")
        parsed_nl = {json.loads(line)["sha256"]: json.loads(line) for line in nl_lines}
        self.assertEqual(set(parsed_nl), {ROMS[0], ROMS[2]})
        self.assertEqual(parsed_nl[ROMS[0]].get("resumed_marker"), "valid-kept")
        self.assertEqual(len(parity_calls.read_text().splitlines()), 2)

    def test_r2_finding7_verified_parity_fails_closed_on_missing_fields(self):
        good = {
            "parity_ok": True,
            "parity_status": "pass",
            "parity_counters_match": True,
            "parity_checkpoints_match": True,
            "aot_complete": True,
            "dynamic_complete": True,
            "aot_outcome": "completed",
            "dynamic_outcome": "completed",
            "outcome": "completed",
            "aot_rc": 0,
            "dynamic_rc": 0,
            "timed_out": False,
            "aot_timed_out": False,
            "dynamic_timed_out": False,
        }
        self.assertTrue(nightly_aot_parity._is_verified_parity_raw(good))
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
            missing = dict(good)
            del missing[required_key]
            self.assertFalse(
                nightly_aot_parity._is_verified_parity_raw(missing),
                f"missing {required_key} must fail closed",
            )
        for bad_mut in (
            {"aot_rc": 1},
            {"dynamic_rc": 1},
            {"aot_rc": False},
            {"dynamic_rc": False},
            {"aot_outcome": "failed"},
            {"dynamic_outcome": "failed"},
            {"aot_complete": False},
            {"dynamic_complete": False},
        ):
            self.assertFalse(nightly_aot_parity._is_verified_parity_raw({**good, **bad_mut}), bad_mut)


class StageDCoverageTests(NightlyCase):
    """`coverage`: "all" on a Stage D job, over four synthetic inputs: gfx x nonuniform."""

    MATRIX = {"1" * 64: (9, 5), "2" * 64: (9, -1), "3" * 64: (0, 5), "4" * 64: (0, -1)}
    CENSUS = {"id": "census-default", "kind": "census", "priority": 10, "enabled": True, "args": [], "diag_census": True,
              "record": {"kind": "census-600f", "scope": "main"}}
    COVERAGE = {"id": "stage-d-all", "kind": "stage-d", "priority": 90, "enabled": True, "select_from": "census-default",
                "coverage": "all"}

    def setUp(self):
        super().setUp()
        self.index = Path(self.tmp.name) / "index.json"
        self.entries = [{"sha256": rom, "path": f"{self.tmp.name}/roms/rom{rom[0]}.z64", "cart_id": f"C{rom[0]}"}
                        for rom in self.MATRIX]
        self.write_index(self.entries)

    def write_index(self, entries, **over):
        self.index.write_text(json.dumps({"entries": entries, "total": len(entries), **over}))

    def row(self, rom, **over):
        gfx, first = self.MATRIX.get(rom, (1, 1))
        return {"sha256": rom, "fn64_sha": self.sha, "rc": 0, "vi_fields": 600, "vi_irqs": 600, "blank": first < 0,
                "unique_presents": 9, "gfx_tasks": gfx, "audio_tasks": 1, "first_gfx_field": 3 if gfx else -1,
                "first_nonuniform_field": first, "elapsed": 1.0, "counters_from": "done", **over}

    def censused(self, date, rows=None, text=None, jobs=None):
        self.queue(jobs or [self.CENSUS, self.COVERAGE])
        night = self.night(date)
        rows = [self.row(rom) for rom in self.MATRIX] if rows is None else rows
        path = nightly.private_dir(night.dir / "census-default") / "census-600f.jsonl"
        path.write_text("".join(json.dumps(r) + "\n" for r in rows) if text is None else text)
        night.job_state("census-default")["status"] = "done"
        night.save()
        return night

    def refused(self, night):
        with self.assertRaisesRegex(nightly.NightlyError, "^stage-d-all: coverage refused: ") as caught, \
                mock.patch.object(night, "binary", side_effect=AssertionError("built before the inputs were checked")):
            night.run_stage_d(night.jobs()[-1])
        text = str(caught.exception)
        for private in (*(rom[:12] for rom in self.MATRIX), "f" * 12, "rom1", self.tmp.name):
            self.assertNotIn(private, text)
        self.assertFalse((night.dir / "stage-d-all" / "selection.json").exists())
        return text.removeprefix("stage-d-all: coverage refused: ")

    def test_the_default_selects_every_rom_with_gfx_or_a_picture(self):
        job = {k: v for k, v in self.COVERAGE.items() if k != "coverage"}

        def selected(**over):
            roms = list(self.MATRIX)
            rows = [self.row(roms[0], **over)] + [self.row(rom, gfx_tasks=0, first_nonuniform_field=-1, blank=True)
                                                  for rom in roms[1:]]
            return [r["sha256"] for r in self.censused("sel", rows=rows).stage_c_roms(job)] == roms[:1]

        for live in ({"gfx_tasks": 0, "first_nonuniform_field": 0, "blank": False},
                     {"gfx_tasks": 0, "first_nonuniform_field": 598, "blank": False},
                     {"gfx_tasks": 9, "first_nonuniform_field": 5, "blank": False},
                     # The run ended on a fade, or crashed before it showed anything.
                     {"gfx_tasks": 9, "first_nonuniform_field": 5, "blank": True},
                     {"gfx_tasks": 9, "first_nonuniform_field": -1, "blank": True},
                     {"gfx_tasks": 0, "first_nonuniform_field": 5, "blank": True},
                     {"gfx_tasks": 9, "first_nonuniform_field": None, "blank": False}):
            self.assertTrue(selected(**live), live)
        for none in ({"gfx_tasks": 0, "first_nonuniform_field": -1, "blank": True},
                     {"gfx_tasks": 0, "first_nonuniform_field": None, "blank": False},
                     {"gfx_tasks": None, "first_nonuniform_field": None, "blank": None}):
            self.assertFalse(selected(**none), none)

    def test_coverage_all_selects_the_whole_matrix_and_the_default_stays_stage_c(self):
        night = self.censused("m1")
        legacy = {k: v for k, v in self.COVERAGE.items() if k != "coverage"}
        self.assertEqual([r["sha256"][0] for r in night.stage_c_roms(legacy)], ["1", "2", "3"])
        chosen = night.coverage_roms(self.COVERAGE)
        self.assertEqual(chosen, self.entries)
        receipt_path = night.dir / "stage-d-all" / "coverage.json"
        receipt = json.loads(receipt_path.read_text())
        self.assertEqual(receipt_path.stat().st_mode & 0o777, 0o600)
        self.assertEqual((receipt["coverage"], receipt["selected"], receipt["ledger"], receipt["index_is_default"]),
                         ("all", 4, False, False))
        self.assertEqual(receipt["census_classes"], {"gfx, nonuniform": 1, "gfx, uniform": 1, "no gfx, nonuniform": 1,
                                                     "no gfx, uniform": 1})
        for private in (*self.MATRIX, "rom1", self.tmp.name):
            self.assertNotIn(private, receipt_path.read_text())
        # A resumed job accepts the same inputs and refuses changed ones.
        self.assertEqual(night.coverage_roms(self.COVERAGE), chosen)
        self.write_index([{**e, "cart_id": "other"} for e in self.entries])
        with self.assertRaisesRegex(nightly.NightlyError, "changed since this job started"):
            night.coverage_roms(self.COVERAGE)

    def test_coverage_keeps_a_censused_input_whose_probe_reported_no_counters(self):
        rows = [self.row(rom) for rom in self.MATRIX]
        rows[3] = {"sha256": "4" * 64, "fn64_sha": self.sha, "rc": -999, "diag": [], "census": []}
        night = self.censused("m2", rows)
        self.assertEqual(len(night.coverage_roms(self.COVERAGE)), 4)
        self.assertEqual(json.loads((night.dir / "stage-d-all" / "coverage.json").read_text())["census_classes"]["no counters"], 1)

    def test_coverage_refuses_census_rows_that_are_not_exactly_the_index(self):
        good = [self.row(rom) for rom in self.MATRIX]
        lines = [json.dumps(r) + "\n" for r in good]
        cases = {
            "missing: 1": dict(rows=good[:3]),
            "missing: 4": dict(rows=[]),
            "duplicate: 1": dict(rows=[*good, good[0]]),
            "outside the index: 1": dict(rows=[*good, self.row("f" * 64)]),
            "at another sha: 1": dict(rows=[*good[:3], {**good[3], "fn64_sha": "0" * 40}]),
            "malformed: 1, missing: 1": dict(text="".join(lines)[:-20]),
            "malformed: 2, missing: 2": dict(rows=[*good[:2], ["x"], {**good[3], "sha256": "4" * 12}]),
        }
        for bad in ({"gfx_tasks": None}, {"gfx_tasks": True}, {"gfx_tasks": -1}, {"gfx_tasks": "9"}, {"blank": 0},
                    {"first_nonuniform_field": -2}, {"rc": None}, {"counters_from": "guess"}, {"fn64_sha": None}):
            cases[f"malformed: 1, missing: 1 {bad}"] = dict(rows=[*good[:3], {**good[3], **bad}])
        partial = {k: v for k, v in good[3].items() if k != "counters_from"}
        cases["malformed: 1, missing: 1 (partial)"] = dict(rows=[*good[:3], partial])
        for i, (want, given) in enumerate(cases.items()):
            with self.subTest(want):
                got = self.refused(self.censused(f"r{i}", **given))
                self.assertEqual(got, "census rows " + re.sub(r" [({].*", "", want))

    def test_coverage_refuses_an_incomplete_census_a_cut_index_and_an_unknown_scope(self):
        night = self.censused("i1")
        for status in ("pending", "running", "incomplete", "failed"):
            night.job_state("census-default")["status"] = status
            self.assertIn("has not finished", self.refused(night))
        night.job_state("census-default")["status"] = "done"
        for limit in (4, 0):
            night.roms_limit = limit
            self.assertIn("--roms", self.refused(night))
        night.roms_limit = None
        (first, *rest), over = self.entries, {}
        for entries, over, want in (
                ([first, *self.entries], {}, "1 duplicate index entries"),
                ([{**first, "path": "rom1.z64"}, *rest], {}, "1 malformed index entries"),
                ([{**first, "sha256": "1" * 12}, *rest], {}, "1 malformed index entries"),
                (self.entries, {"total": 5}, "total does not match"),
                ([], {}, "no entries"),
                (rest, {}, "outside the index: 1")):
            self.write_index(entries, **over)
            self.assertIn(want, self.refused(night))
        self.index.write_text("{")
        self.assertIn("not JSON", self.refused(night))
        self.index.unlink()
        self.assertIn("cannot read", self.refused(night))
        self.write_index(self.entries)
        (night.dir / "census-default" / "census-600f.jsonl").unlink()
        self.assertIn("cannot read", self.refused(night))
        for scope in ("everything", None, True, ["all"]):
            with self.assertRaisesRegex(nightly.NightlyError, "unknown scope"):
                night.run_stage_d({**self.COVERAGE, "coverage": scope})

    def test_the_queue_refuses_a_coverage_job_that_could_pass_for_the_normal_one(self):
        cov, census = self.COVERAGE, self.CENSUS
        bad = [
            ([census, {**cov, "coverage": "most"}], "coverage must be"),
            ([census, {**cov, "coverage": None}], "coverage must be"),
            ([{**census, "coverage": "all"}], "coverage must be"),
            *(([census, {**cov, "id": jid}], "its own id") for jid in
              ("stage-d", "stage-a", "aot-parity", "src", "reel-src", "pin-tickets", "no-census", "failed")),
            *(([census, {**cov, "id": jid}], "not \\[a-z0-9-\\]") for jid in ("Stage-D", "SRC", "Reel-Src", "FAILED")),
            ([census, {**cov, "record": {"kind": "stage-d", "scope": "main"}}], "takes no record"),
            ([census, {**cov, "reuse": False}], "takes no reuse"),
            ([census, {**cov, "skip_if_sha_unchanged": True}], "takes no skip_if_sha_unchanged"),
            ([census, {k: v for k, v in cov.items() if k != "select_from"}], "whole-index census"),
            ([{**census, "roms_file": "/x/subset.json"}, cov], "whole-index census"),
            ([{**census, "args": ["--host-kernel"]}, cov], "whole-index census"),
            ([census, {**census, "id": "arm", "diff_against": "census-default"}, {**cov, "select_from": "arm"}], "whole-index census"),
            ([census, {**cov, "id": "other"}, {**cov, "select_from": "other"}], "whole-index census"),
        ]
        for jobs, msg in bad:
            with self.subTest(msg, id=jobs[-1]["id"]):
                self.queue(jobs)
                with self.assertRaisesRegex(nightly.NightlyError, msg):
                    nightly.load_queue()
        self.queue([census, cov])
        self.assertEqual(nightly.load_queue()["jobs"], [census, cov])
        self.assertFalse(any("coverage" in j for j in nightly.DEFAULT_QUEUE["jobs"]))

    def epoch_night(self, date):
        """A censused night whose Stage D driver is a stub leaving one capture, and its Stage D directory."""
        night = self.censused(date)
        binary = Path(self.tmp.name) / "stage-d-bin"
        binary.write_text("build 1")
        night.state["binaries"]["stage-d"] = str(binary)
        self.captured = mock.Mock(side_effect=lambda *_a, **_k: nightly.private_dir(night.dir / "stage-d-all" / "runs" / "x"))
        patcher = mock.patch.object(night, "run_command", self.captured)
        patcher.start()
        self.addCleanup(patcher.stop)
        return night, night.src() / "tools/stage-d", binary

    def test_a_coverage_job_resumes_only_on_its_frozen_epoch(self):
        night, sd, binary = self.epoch_night("p1")
        jdir, job = night.dir / "stage-d-all", night.jobs()[-1]
        files = {"binary_sha": binary, "policy_id": sd / "policy/explore.toml", "criteria_id": sd / "criteria.toml",
                 "scorer_id": sd / "stage_d.py"}
        epoch = {name: hashlib.sha256(path.read_bytes()).hexdigest() for name, path in files.items()}
        seed = str(tomllib.loads(files["policy_id"].read_text())["seed"])
        for name, path in files.items():
            with self.subTest(name):
                shutil.rmtree(jdir, ignore_errors=True)
                self.captured.reset_mock()
                night.run_stage_d(job)
                night.run_stage_d(job)
                self.assertEqual(self.captured.call_count, 2)
                receipt = json.loads((jdir / "coverage.json").read_text())
                self.assertEqual((receipt["epoch"], receipt["seed"]), (epoch, seed))
                good = path.read_bytes()
                path.write_bytes(good + b"\n# changed\n")
                refusal = f"coverage refused: {name} changed since this job started"
                with self.assertRaisesRegex(nightly.NightlyError, refusal):
                    night.run_stage_d(job)
                # The old file back does not vouch for the captures.
                path.write_bytes(good)
                with self.assertRaisesRegex(nightly.NightlyError, refusal):
                    night.run_stage_d(job)
                self.assertEqual(self.captured.call_count, 2)
        shutil.rmtree(jdir)
        night.run_stage_d(job)
        policy = files["policy_id"]
        policy.write_text(re.sub(r"(?m)^seed = .*$", "seed = 987654", policy.read_text()))
        with self.assertRaisesRegex(nightly.NightlyError, "coverage refused: policy_id, seed changed"):
            night.run_stage_d(job)

    def test_a_coverage_job_refuses_a_version_changed_under_it_and_captures_of_no_known_epoch(self):
        night, sd, _ = self.epoch_night("p2")
        jdir, job = night.dir / "stage-d-all", night.jobs()[-1]
        nightly.private_dir(jdir / "runs" / "x")
        with self.assertRaisesRegex(nightly.NightlyError, "captures of an unrecorded epoch"):
            night.run_stage_d(job)
        self.captured.assert_not_called()
        shutil.rmtree(jdir)
        self.captured.side_effect = lambda *_a, **_k: (sd / "criteria.toml").write_text("changed = 1\n")
        with self.assertRaisesRegex(nightly.NightlyError, "coverage refused: criteria_id changed"):
            night.run_stage_d(job)
        self.captured.assert_called_once()

    def test_a_coverage_run_stays_beside_the_normal_stage_d_run_and_out_of_the_ledger(self):
        import sqlite3
        root = Path(self.tmp.name)
        fake, calls = root / "fake-stage-d", root / "calls.txt"
        NightlyTests._write_fake_stage_d_script(fake)
        normal = {"id": "stage-d", "kind": "stage-d", "priority": 30, "enabled": True, "select_from": "census-default",
                  "record": {"kind": "stage-d", "scope": "main"}}
        night = self.censused("e1", jobs=[self.CENSUS, normal, self.COVERAGE])
        night.state["binaries"]["stage-d"] = str(fake)
        crit = night.src() / "tools/stage-d/criteria.toml"
        text = crit.read_text()
        for key, short in (("driven_s = 180", 10), ("d1_horizon_s = 90", 5), ("probe_at_s = 100", 6), ("probe_len_s = 20", 4),
                           ("late_window_s = 60", 4), ("stall_s = 30", 3)):
            self.assertIn(key, text)
            text = text.replace(key, f"{key.split(' = ')[0]} = {short}")
        crit.write_text(text)
        with mock.patch.dict(os.environ, {"SD_CALLS": str(calls)}):
            self.assertTrue(night.run())
        picked = {jid: json.loads((night.dir / jid / "selection.json").read_text()) for jid in ("stage-d", "stage-d-all")}
        self.assertEqual({jid: (s["pool"], [r["sha256"][0] for r in s["roms"]]) for jid, s in picked.items()},
                         {"stage-d": ("nightly", ["1", "2", "3"]), "stage-d-all": ("nightly-coverage-all", ["1", "2", "3", "4"])})
        self.assertEqual(sorted(json.loads((night.dir / "stage-d-all" / "verdicts.json").read_text())), sorted(self.MATRIX))
        self.assertFalse((night.dir / "stage-d" / "coverage.json").exists())
        # Every input ran afresh, though the ledger already held the normal job's three.
        self.assertEqual({r: calls.read_text().count(f"rom{r}.z64") for r in "1234"}, {"1": 6, "2": 6, "3": 6, "4": 3})
        self.assertEqual({k: night.state["jobs"]["stage-d-all"].get(k) for k in ("status", "run_id", "reused")},
                         {"status": "done", "run_id": None, "reused": None})
        db = sqlite3.connect(self.ldir / "ledger.sqlite")
        self.addCleanup(db.close)
        self.assertEqual(db.execute("SELECT r.label, COUNT(x.rom_sha256) FROM runs r JOIN results x USING (run_id) "
                                    "GROUP BY r.run_id").fetchall(), [("nightly-e1-stage-d", 3)])
        self.assertEqual(night.state["board_after"]["distinct"]["stage_d_playable"], 3)
        report = (night.dir / "report.md").read_text()
        self.assertIn("| D2 | 0/4 | 3/4 | +3 |", report)
        section = report.split("## Stage D coverage: stage-d-all (explicit; not in the counts above or the ledger)\n", 1)[1].split("\n## ")[0]
        self.assertIn("Scope: all 4 inputs of the overridden index, from the complete census-default census", section)
        self.assertIn("D0 4, D1 4, D2 4 of 4; no record: 0.", section)
        receipt = json.loads((night.dir / "stage-d-all" / "coverage.json").read_text())
        self.assertEqual(receipt["epoch"]["binary_sha"], hashlib.sha256(fake.read_bytes()).hexdigest())
        self.assertEqual(set(receipt["epoch"]), {"binary_sha", "policy_id", "criteria_id", "scorer_id"})
        for name, digest in receipt["epoch"].items():
            self.assertIn(f"{name} `{digest}`", section)
        self.assertIn(f"; seed {receipt['seed']}.", section)
        for private in (*(rom[:12] for rom in self.MATRIX), "rom1", self.tmp.name):
            self.assertNotIn(private, section)
        # Every name the night itself makes that a job id could spell is refused as a coverage id.
        made = {p.name.casefold() for p in night.dir.iterdir()} - {j["id"] for j in night.jobs()}
        self.assertLessEqual({"src", "reel-src"}, made)
        self.assertEqual({n for n in made if re.fullmatch(r"[a-z0-9-]+", n)} - nightly.NIGHT_NAMES, set())


if __name__ == "__main__":
    unittest.main()
