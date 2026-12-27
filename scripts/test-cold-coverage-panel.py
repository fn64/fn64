#!/usr/bin/env python3
"""ROM-free regression tests for cold-coverage-panel.py."""

from __future__ import annotations

import errno
import hashlib
import importlib.util
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock
from pathlib import Path


SCRIPT = Path(__file__).resolve().with_name("cold-coverage-panel.py")
SPEC = importlib.util.spec_from_file_location("cold_coverage_panel", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
PANEL = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = PANEL
SPEC.loader.exec_module(PANEL)


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def encoded(value: object) -> bytes:
    return (json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n").encode()


class PanelFixture:
    def __init__(self, root: Path):
        self.root = root
        self.roms = {name: root / f"{name}.z64" for name in ("alpha", "beta")}
        self.roms["alpha"].write_text("ok")
        self.roms["beta"].write_text("ok")
        self.digests = {"alpha": "1" * 64, "beta": "2" * 64}
        self.pid_path = root / "grandchild.pid"
        self.counter_path = root / "counter"
        self.binary = root / "fn64-discover"
        self.binary.write_text(self.dispatcher())
        self.binary.chmod(0o700)
        self.manifest = root / "manifest.json"
        self.write_manifest(["alpha"])

    def dispatcher(self) -> str:
        return f"""#!{sys.executable}
import hashlib,json,os,signal,subprocess,sys,time
from pathlib import Path
assert sys.argv[1]=='__cold-rom-child' and len(sys.argv)==4
mode=Path(sys.argv[2]).read_text(); expected=sys.argv[3]
pid_path=Path({str(self.pid_path)!r}); counter_path=Path({str(self.counter_path)!r})
def write_atomic(path, text):
 tmp=path.with_name(path.name+'.tmp')
 tmp.write_text(text)
 tmp.replace(path)
if mode=='fail': sys.exit(9)
if mode=='hang':
 child=subprocess.Popen([sys.executable,'-c','import time; time.sleep(60)']); write_atomic(pid_path,str(child.pid)); time.sleep(60)
if mode=='ignore-sigterm':
 signal.signal(signal.SIGTERM, signal.SIG_IGN)
 ready=pid_path.with_name('grandchild.ready')
 child=subprocess.Popen([sys.executable,'-c',f'import pathlib,signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); pathlib.Path({{str(ready)!r}}).write_text("1"); time.sleep(60)'])
 while not ready.exists(): time.sleep(0.005)
 write_atomic(pid_path, json.dumps({{'leader': os.getpid(), 'grandchild': child.pid}}))
 time.sleep(60)
if mode=='sigstop-self':
 ready=pid_path.with_name('grandchild.ready')
 child=subprocess.Popen([sys.executable,'-c',f'import os,pathlib,signal,time; pathlib.Path({{str(ready)!r}}).write_text("1"); os.kill(os.getpid(), signal.SIGSTOP); time.sleep(60)'])
 while not ready.exists(): time.sleep(0.005)
 write_atomic(pid_path, json.dumps({{'leader': os.getpid(), 'grandchild': child.pid}}))
 os.kill(os.getpid(), signal.SIGSTOP)
 time.sleep(60)
if mode=='parent-death-watch':
 import importlib.util
 spec=importlib.util.spec_from_file_location('panel_mod',{str(SCRIPT)!r})
 panel_mod=importlib.util.module_from_spec(spec); spec.loader.exec_module(panel_mod)
 fd=panel_mod.parent_death_fd()
 assert fd is not None
 assert os.getsid(0)==os.getpid() and os.getpgrp()==os.getpid()
 assert os.get_inheritable(fd)
 os.fstat(fd)
 eof_path=pid_path.with_name('grandchild.eof')
 ready=pid_path.with_name('grandchild.ready')
 nested_code=(
  f'import os,pathlib; fd=int(os.environ["FN64_PARENT_DEATH_FD"]); os.fstat(fd); '
  f'pathlib.Path({{str(ready)!r}}).write_text("1"); '
  f'data=os.read(fd,1); '
  f'pathlib.Path({{str(eof_path)!r}}).write_text("eof" if data==b"" else "unexpected")'
 )
 inherited=subprocess.Popen([sys.executable,'-c',nested_code],env={{'FN64_PARENT_DEATH_FD':str(fd)}},pass_fds=(fd,),start_new_session=True)
 sleeper=subprocess.Popen([sys.executable,'-c','import time; time.sleep(60)'])
 watcher=panel_mod.start_parent_death_watchdog()
 assert watcher is not None
 while not ready.exists(): time.sleep(0.005)
 write_atomic(pid_path, json.dumps({{'leader': os.getpid(), 'inherited': inherited.pid, 'sleeper': sleeper.pid, 'fd': fd}}))
 time.sleep(60)
if mode=='output':
 sys.stdout.write('x'*({PANEL.MAX_SUBPROCESS_OUTPUT_BYTES}+1)); sys.stdout.flush(); time.sleep(60)
if mode=='rss':
 child=subprocess.Popen([sys.executable,'-c','import time; allocation=bytearray(64*1024*1024); time.sleep(60)']); write_atomic(pid_path,str(child.pid)); time.sleep(60)
if mode=='survivor':
 child=subprocess.Popen([sys.executable,'-c','import time; time.sleep(60)']); write_atomic(pid_path,str(child.pid))
if mode=='natural-with-child':
 child=subprocess.Popen([sys.executable,'-c','import sys; sys.exit(0)'])
 child.wait(timeout=5)
 write_atomic(pid_path, json.dumps({{'leader': os.getpid(), 'grandchild': child.pid}}))
schema='fn64.cold-rom-measurement.v1' if mode=='schema' else 'fn64.cold-rom-measurement.v2'
limits={{'max_rom_input_bytes':67108864,'max_decoded_vrom_file_bytes':67108864,'max_banks':4096,'max_aggregate_materialized_bytes':67108864,'max_projected_fact_rows':4000000,'max_projected_fact_bytes':268435456,'max_cross_bank_authority_records':1048576}}
outcome={{'strategy':'boot_bank_open','candidate_tables':0,'admitted_tables':0,'admitted_intervals':0,'decoded_file_limit_hits':0,'proven_mappings':0,'supported_mappings':0,'request_dma_open_rows':0,'request_dma_incomplete':False,'request_dma_input_limit_hit':False,'physical_wrapper_candidates_examined':0,'wrapper_semantic_proof_unavailable':0,'physical_wrapper_candidate_limit_hit':False}}
measurement={{'schema':schema,'limits':limits,'normalized_rom_sha256':expected,'selected_strategy':'boot_bank_open','strategy_outcomes':[outcome],'fact_count':0,'overlay_relocation_fact_count':0,'proven_bank_count':0,'closure':{{'status':'open','blocker':'no_proven_mappings'}},'stage1_effects':{{'status':'open','blocker':'composition_unavailable'}},'ledger_total_bytes':0,'ledger_code_like_floor_bytes':0,'ledger_bytes_by_class':{{}}}}
if mode=='wrong-digest': measurement['normalized_rom_sha256']='f'*64
if mode=='nested': measurement['limits']={{}}
if mode=='bad-bool': measurement['strategy_outcomes'][0]['request_dma_incomplete']=0
if mode=='bad-ledger': measurement['ledger_total_bytes']=1
if mode=='bad-closure': measurement['closure']={{'status':'measured','scoreboard':{{'total_destinations':1,'per_class':{{'exact_aot':{{'destinations':0,'bytes':0}},'block_aot':{{'destinations':0,'bytes':0}},'dynamic_mips':{{'destinations':0,'bytes':0}},'unsupported':{{'destinations':0,'bytes':0}}}},'per_reason':{{'in_exact_owner':0,'in_proven_block':0,'open_indirect_site':0,'bounded_indirect_site':0,'mapped_not_proven_code':0,'proven_code_no_owner':0,'low_mem_exception_vector':0,'mapped_physical_alias':0,'into_proven_data':0,'outside_all_mappings':0}},'unsupported':0,'dynamic_mips':0}}}}
if mode=='nondeterministic':
 count=int(counter_path.read_text())+1 if counter_path.exists() else 1; counter_path.write_text(str(count)); measurement['fact_count']=count
claimed=hashlib.sha256(json.dumps(measurement,separators=(',',':')).encode()).hexdigest()
if mode=='tamper': claimed='0'*64
receipt={{'measurement':measurement,'receipt_sha256':claimed}}
if mode=='trailing': print(json.dumps(receipt,separators=(',',':'))+' trailing')
else: print(json.dumps(receipt,separators=(',',':')))
"""

    def write_manifest(self, names: list[str], **outer: object) -> None:
        entries = [
            {
                "stable_id": name,
                "rom_path": str(self.roms[name]),
                "expected_normalized_rom_sha256": self.digests[name],
            }
            for name in names
        ]
        value = {
            "schema": PANEL.MANIFEST_SCHEMA,
            "schema_version": 1,
            "entries": entries,
            **outer,
        }
        self.manifest.write_bytes(encoded(value))

    def run(self, *, repetitions: int = 2, ok: bool = True, extra: list[str] | None = None):
        command = [
            sys.executable,
            str(SCRIPT),
            "--manifest",
            str(self.manifest),
            "--binary",
            str(self.binary),
            "--repetitions",
            str(repetitions),
            "--timeout-seconds",
            "5",
            "--max-rss-mib",
            "512",
            "--min-free-percent",
            "0",
            "--poll-milliseconds",
            "25",
            *(extra or []),
        ]
        result = subprocess.run(command, capture_output=True, text=True, timeout=20)
        if ok and result.returncode != 0:
            raise AssertionError(result.stderr)
        if not ok and result.returncode == 0:
            raise AssertionError(result.stdout)
        return result


class ColdCoveragePanelTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="fn64-cold-panel-test-")
        self.fixture = PanelFixture(Path(self.temp.name).resolve())

    def tearDown(self):
        self.temp.cleanup()

    def assert_process_gone(self, pid: int) -> None:
        for _ in range(100):
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                return
            time.sleep(0.02)
        self.fail(f"process {pid} survived its bounded child")

    def test_success_buffers_deterministic_repetitions_and_distributions(self):
        result = self.fixture.run(repetitions=3)
        records = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual(len(records), 4)
        self.assertEqual([record["run_index"] for record in records[:-1]], [1, 2, 3])
        self.assertTrue(all(record["stable_id"] == "alpha" for record in records[:-1]))
        final = records[-1]
        self.assertEqual(final["schema"], PANEL.RESULT_SCHEMA)
        self.assertEqual(final["repetitions"], 3)
        executable_sha256 = digest(self.fixture.binary.read_bytes())
        self.assertEqual(final["fn64_discover_sha256"], executable_sha256)
        self.assertEqual(len(final["entries"][0]["wall_ms_distribution"]), 3)
        self.assertEqual(len(final["entries"][0]["peak_rss_bytes_distribution"]), 3)
        self.assertRegex(final["panel_sha256"], r"^[0-9a-f]{64}$")
        self.assertEqual(
            final["subprocess_limits"]["output_enforcement"], "rlimit_fsize"
        )
        self.assertEqual(
            final["subprocess_limits"]["rss_enforcement"],
            "sampled_process_group_watchdog",
        )
        retained = final["entries"][0]
        PANEL.parse_receipt(
            json.dumps(retained["receipt"], sort_keys=True).encode(),
            retained["normalized_rom_sha256"],
        )
        deterministic = {
            "schema": "fn64.cold-coverage-panel-deterministic.v1",
            "schema_version": 1,
            "repetitions": 3,
            "fn64_discover_sha256": executable_sha256,
            "entries": [
                {
                    "stable_id": retained["stable_id"],
                    "normalized_rom_sha256": retained["normalized_rom_sha256"],
                    "receipt_sha256": retained["receipt_sha256"],
                    "receipt": retained["receipt"],
                }
            ],
        }
        self.assertEqual(
            final["panel_sha256"], digest(PANEL.canonical_sorted(deterministic))
        )
        self.assertNotIn(str(self.fixture.root), result.stdout)
        self.assertNotIn(".z64", result.stdout)

    def test_multi_rom_aggregate_distributions_are_per_panel_repetition(self):
        self.fixture.write_manifest(["alpha", "beta"])
        result = self.fixture.run(repetitions=3)
        records = [json.loads(line) for line in result.stdout.splitlines()]
        observations = records[:-1]
        final = records[-1]
        self.assertEqual(len(observations), 6)
        wall_by_run = [
            sum(record["wall_ms"] for record in observations if record["run_index"] == run)
            for run in (1, 2, 3)
        ]
        peak_by_run = [
            max(
                record["peak_rss_bytes"]
                for record in observations
                if record["run_index"] == run
            )
            for run in (1, 2, 3)
        ]
        self.assertEqual(final["aggregate_wall_ms_distribution"], sorted(wall_by_run))
        self.assertEqual(
            final["aggregate_peak_rss_bytes_distribution"], sorted(peak_by_run)
        )
        self.assertEqual(len(final["aggregate_wall_ms_distribution"]), 3)

    def test_manifest_is_strict_sorted_digest_bound_and_no_symlink(self):
        cases = []
        self.fixture.write_manifest(["alpha"], unknown=True)
        cases.append(self.fixture.manifest.read_bytes())
        self.fixture.write_manifest(["beta", "alpha"])
        cases.append(self.fixture.manifest.read_bytes())
        self.fixture.write_manifest(["alpha", "beta"])
        value = json.loads(self.fixture.manifest.read_text())
        value["entries"][1]["expected_normalized_rom_sha256"] = self.fixture.digests[
            "alpha"
        ]
        cases.append(encoded(value))
        for case in cases:
            self.fixture.manifest.write_bytes(case)
            self.assertEqual(self.fixture.run(ok=False).stdout, "")

        link = self.fixture.root / "linked.z64"
        link.symlink_to(self.fixture.roms["alpha"])
        value = {
            "schema": PANEL.MANIFEST_SCHEMA,
            "schema_version": 1,
            "entries": [{
                "stable_id": "alpha",
                "rom_path": str(link),
                "expected_normalized_rom_sha256": self.fixture.digests["alpha"],
            }],
        }
        self.fixture.manifest.write_bytes(encoded(value))
        self.assertEqual(self.fixture.run(ok=False).stdout, "")

    def test_manifest_rejects_oversized_rom_before_launch(self):
        oversized = self.fixture.root / "oversized.z64"
        with oversized.open("wb") as output:
            output.truncate(PANEL.MAX_ROM_BYTES + 1)
        value = {
            "schema": PANEL.MANIFEST_SCHEMA,
            "schema_version": 1,
            "entries": [{
                "stable_id": "oversized",
                "rom_path": str(oversized),
                "expected_normalized_rom_sha256": "3" * 64,
            }],
        }
        self.fixture.manifest.write_bytes(encoded(value))
        self.assertEqual(self.fixture.run(ok=False).stdout, "")

    def test_receipt_schema_digest_trailing_and_nondeterminism_fail_atomically(self):
        for mode in (
            "schema",
            "wrong-digest",
            "tamper",
            "trailing",
            "nondeterministic",
            "nested",
            "bad-bool",
            "bad-ledger",
            "bad-closure",
        ):
            self.fixture.roms["alpha"].write_text(mode)
            result = self.fixture.run(repetitions=2, ok=False)
            self.assertEqual(result.stdout, "", mode)

    def test_later_child_failure_emits_no_partial_stdout(self):
        self.fixture.write_manifest(["alpha", "beta"])
        self.fixture.roms["beta"].write_text("fail")
        output = self.fixture.root / "failed-panel.jsonl"
        result = self.fixture.run(
            repetitions=1, ok=False, extra=["--output", str(output)]
        )
        self.assertEqual(result.stdout, "")
        self.assertIn("beta failed: child_exit_9", result.stderr)
        self.assertFalse(output.exists())

    def test_durable_output_is_atomic_private_and_leaves_no_temporary(self):
        output = self.fixture.root / "panel.jsonl"
        result = self.fixture.run(
            repetitions=2, extra=["--output", str(output)]
        )
        self.assertEqual(result.stdout, "")
        records = [json.loads(line) for line in output.read_text().splitlines()]
        self.assertEqual(len(records), 3)
        self.assertEqual(records[-1]["schema"], PANEL.RESULT_SCHEMA)
        self.assertEqual(output.stat().st_mode & 0o777, 0o600)
        self.assertEqual(
            list(self.fixture.root.glob(f".{output.name}.tmp-*")), []
        )

    def test_durable_output_refuses_overwrite_and_symlink_parent(self):
        output = self.fixture.root / "existing.jsonl"
        output.write_text("owner-data")
        result = self.fixture.run(
            repetitions=1, ok=False, extra=["--output", str(output)]
        )
        self.assertEqual(result.stdout, "")
        self.assertEqual(output.read_text(), "owner-data")

        real_parent = self.fixture.root / "real-output"
        real_parent.mkdir()
        linked_parent = self.fixture.root / "linked-output"
        linked_parent.symlink_to(real_parent, target_is_directory=True)
        linked_output = linked_parent / "panel.jsonl"
        result = self.fixture.run(
            repetitions=1, ok=False, extra=["--output", str(linked_output)]
        )
        self.assertEqual(result.stdout, "")
        self.assertFalse((real_parent / "panel.jsonl").exists())

    def test_post_link_durability_failure_removes_only_our_artifact(self):
        output = self.fixture.root / "fsync-failure.jsonl"
        records = [{"schema": "test-only", "schema_version": 1}]
        with mock.patch.object(
            PANEL.os,
            "fsync",
            side_effect=[None, OSError(errno.EIO, "injected directory fsync failure")],
        ):
            with self.assertRaisesRegex(PANEL.PanelError, "publishing durable"):
                PANEL.publish_records(output, records)
        self.assertFalse(output.exists())
        self.assertEqual(
            list(self.fixture.root.glob(f".{output.name}.tmp-*")), []
        )

    def bounded_direct(self, mode: str, **changes: object):
        self.fixture.roms["alpha"].write_text(mode)
        scratch = self.fixture.root / f"scratch-{mode}"
        scratch.mkdir(mode=0o700)
        values = {
            "timeout_seconds": 2.0,
            "max_rss_bytes": 512 * 1024 * 1024,
            "min_free_percent": 0,
            "poll_milliseconds": 25,
            **changes,
        }
        return PANEL.run_bounded(
            [
                str(self.fixture.binary),
                "__cold-rom-child",
                str(self.fixture.roms["alpha"]),
                self.fixture.digests["alpha"],
            ],
            stable_id="alpha",
            scratch=scratch,
            **values,
        )

    def test_timeout_kills_complete_process_group(self):
        with self.assertRaisesRegex(PANEL.PanelError, "timeout"):
            self.bounded_direct("hang", timeout_seconds=0.25)
        pid = int(self.fixture.pid_path.read_text())
        self.assert_process_gone(pid)

    def test_output_bound_kills_child(self):
        with self.assertRaisesRegex(PANEL.PanelError, "output_limit"):
            self.bounded_direct("output")

    def test_kernel_file_limit_bounds_output_overshoot(self):
        output = self.fixture.root / "kernel-limited-output"
        with output.open("wb") as stream:
            result = subprocess.run(
                [
                    sys.executable,
                    "-c",
                    "import os; chunk=b'x'*1048576; [os.write(1, chunk) for _ in range(8)]",
                ],
                stdin=subprocess.DEVNULL,
                stdout=stream,
                stderr=subprocess.DEVNULL,
                preexec_fn=lambda: PANEL.apply_child_resource_limits(4096, "none", None),
                timeout=5,
                check=False,
            )
        self.assertNotEqual(result.returncode, 0)
        self.assertLessEqual(output.stat().st_size, 4096)

    def test_inherited_hard_memory_backstop_rejects_large_allocation(self):
        kind, limit = PANEL.hard_memory_limit(1)
        if kind == "none":
            self.skipTest("platform has no supported inherited hard memory backstop")
        assert limit is not None
        result = subprocess.run(
            [sys.executable, "-c", f"allocation=bytearray({limit * 2})"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            preexec_fn=lambda: PANEL.apply_child_resource_limits(
                PANEL.MAX_SUBPROCESS_OUTPUT_BYTES, kind, limit
            ),
            timeout=5,
            check=False,
        )
        self.assertNotEqual(result.returncode, 0)

    def test_aggregate_rss_bound_kills_allocating_descendant(self):
        with self.assertRaisesRegex(PANEL.PanelError, "memory_rss_limit"):
            self.bounded_direct("rss", max_rss_bytes=24 * 1024 * 1024)
        pid = int(self.fixture.pid_path.read_text())
        self.assert_process_gone(pid)

    def test_successful_leader_cannot_leave_group_survivor(self):
        with self.assertRaisesRegex(PANEL.PanelError, "child_survivors"):
            self.bounded_direct("survivor")
        pid = int(self.fixture.pid_path.read_text())
        self.assert_process_gone(pid)

    def wait_for_pid_record(self, timeout: float = 5.0) -> dict[str, int]:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.fixture.pid_path.exists():
                return json.loads(self.fixture.pid_path.read_text())
            time.sleep(0.01)
        self.fail("timed out waiting for child PID record")

    def test_natural_completion_verifies_zero_surviving_group_members(self):
        result = self.bounded_direct("natural-with-child")
        receipt = PANEL.parse_receipt(result.stdout, self.fixture.digests["alpha"])
        self.assertEqual(
            receipt["measurement"]["normalized_rom_sha256"],
            self.fixture.digests["alpha"],
        )
        pids = json.loads(self.fixture.pid_path.read_text())
        self.assert_process_gone(pids["leader"])
        self.assert_process_gone(pids["grandchild"])
        self.assertFalse(PANEL.group_has_members(pids["leader"]))
        self.assertEqual(PANEL.sample_process_group(pids["leader"]), (0, 0))

    def test_sigterm_ignoring_child_escalates_to_sigkill(self):
        with self.assertRaisesRegex(PANEL.PanelError, "timeout"):
            self.bounded_direct("ignore-sigterm", timeout_seconds=1.0)
        pids = json.loads(self.fixture.pid_path.read_text())
        self.assert_process_gone(pids["leader"])
        self.assert_process_gone(pids["grandchild"])
        self.assertFalse(PANEL.group_has_members(pids["leader"]))

    def test_sigstopped_child_escalates_to_sigkill(self):
        with self.assertRaisesRegex(PANEL.PanelError, "timeout"):
            self.bounded_direct("sigstop-self", timeout_seconds=1.0)
        pids = json.loads(self.fixture.pid_path.read_text())
        self.assert_process_gone(pids["leader"])
        self.assert_process_gone(pids["grandchild"])
        self.assertFalse(PANEL.group_has_members(pids["leader"]))

    def test_panel_sigterm_abort_tears_down_active_child_group(self):
        self.fixture.roms["alpha"].write_text("ignore-sigterm")
        output = self.fixture.root / "aborted-panel.jsonl"
        panel_process = subprocess.Popen(
            [
                sys.executable,
                str(SCRIPT),
                "--manifest",
                str(self.fixture.manifest),
                "--binary",
                str(self.fixture.binary),
                "--output",
                str(output),
                "--repetitions",
                "1",
                "--timeout-seconds",
                "30",
                "--max-rss-mib",
                "512",
                "--min-free-percent",
                "0",
                "--poll-milliseconds",
                "25",
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            pids = self.wait_for_pid_record()
            panel_process.send_signal(signal.SIGTERM)
            stdout, stderr = panel_process.communicate(timeout=10)
        finally:
            if panel_process.poll() is None:
                panel_process.kill()
                panel_process.communicate()
        self.assertEqual(panel_process.returncode, 128 + int(signal.SIGTERM), stderr)
        self.assertEqual(stdout, "")
        self.assertIn("aborted by SIGTERM", stderr)
        self.assertNotIn("Traceback", stderr)
        self.assertFalse(output.exists())
        self.assert_process_gone(pids["leader"])
        self.assert_process_gone(pids["grandchild"])
        self.assertFalse(PANEL.group_has_members(pids["leader"]))

    def test_parent_death_pipe_delivers_eof_across_new_session_on_supervisor_sigkill(self):
        self.fixture.roms["alpha"].write_text("parent-death-watch")
        scratch = self.fixture.root / "scratch-parent-death"
        scratch.mkdir(mode=0o700)
        supervisor_code = (
            "import importlib.util, pathlib, sys\n"
            f"spec = importlib.util.spec_from_file_location('p', {str(SCRIPT)!r})\n"
            "mod = importlib.util.module_from_spec(spec); sys.modules['p'] = mod; spec.loader.exec_module(mod)\n"
            "mod.run_bounded(\n"
            f"    [{str(self.fixture.binary)!r}, '__cold-rom-child', {str(self.fixture.roms['alpha'])!r}, {self.fixture.digests['alpha']!r}],\n"
            "    stable_id='alpha',\n"
            f"    scratch=pathlib.Path({str(scratch)!r}),\n"
            "    timeout_seconds=60.0,\n"
            "    max_rss_bytes=512 * 1024 * 1024,\n"
            "    min_free_percent=0,\n"
            "    poll_milliseconds=25,\n"
            ")\n"
        )
        supervisor = subprocess.Popen(
            [sys.executable, "-c", supervisor_code],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        pids: dict[str, int] = {}
        try:
            pids = self.wait_for_pid_record()
            os.kill(supervisor.pid, signal.SIGKILL)
            supervisor.wait(timeout=5)
            self.assertEqual(supervisor.returncode, -int(signal.SIGKILL))
            self.assert_process_gone(pids["leader"])
            self.assert_process_gone(pids["inherited"])
            self.assert_process_gone(pids["sleeper"])
            self.assertFalse(PANEL.group_has_members(pids["leader"]))
            self.assertFalse(PANEL.group_has_members(pids["inherited"]))
            eof_path = self.fixture.pid_path.with_name("grandchild.eof")
            self.assertEqual(eof_path.read_text(), "eof")
        finally:
            if supervisor.poll() is None:
                supervisor.kill()
                supervisor.wait()
            for key in ("leader", "inherited"):
                if key in pids and PANEL.group_has_members(pids[key]):
                    try:
                        os.killpg(pids[key], signal.SIGKILL)
                    except (ProcessLookupError, PermissionError):
                        pass

    def test_short_lived_child_skips_redundant_free_memory_polls(self):
        with (
            mock.patch.object(
                PANEL, "FREE_MEMORY_MIN_INTERVAL_NS", 60_000_000_000
            ),
            mock.patch.object(
                PANEL, "free_memory_percent", wraps=PANEL.free_memory_percent
            ) as mocked_free,
        ):
            result = self.bounded_direct("ok", poll_milliseconds=25)
        self.assertEqual(mocked_free.call_count, 1)
        self.assertGreaterEqual(result.wall_ms, 0)

    def test_signal_arriving_during_popen_is_deferred_until_process_recorded(self):
        real_popen = PANEL.subprocess.Popen
        spawned: list[subprocess.Popen[bytes]] = []

        def popen_with_mid_spawn_sigterm(*args, **kwargs):
            proc = real_popen(*args, **kwargs)
            if kwargs.get("start_new_session"):
                spawned.append(proc)
                # Signal arrives after child spawn, before `process = ...` completes.
                os.kill(os.getpid(), signal.SIGTERM)
            return proc

        with (
            mock.patch.object(
                PANEL.subprocess, "Popen", side_effect=popen_with_mid_spawn_sigterm
            ),
            self.assertRaises(PANEL.PanelSignalAbort) as raised,
        ):
            self.bounded_direct("ignore-sigterm", timeout_seconds=10.0)
        self.assertEqual(raised.exception.signum, int(signal.SIGTERM))
        self.assertEqual(len(spawned), 1)
        self.assert_process_gone(spawned[0].pid)
        self.assertFalse(PANEL.group_has_members(spawned[0].pid))

    def test_panel_sighup_abort_tears_down_active_child_group(self):
        if not hasattr(signal, "SIGHUP"):
            self.skipTest("SIGHUP unavailable")
        self.fixture.roms["alpha"].write_text("ignore-sigterm")
        output = self.fixture.root / "aborted-sighup.jsonl"
        panel_process = subprocess.Popen(
            [
                sys.executable,
                str(SCRIPT),
                "--manifest",
                str(self.fixture.manifest),
                "--binary",
                str(self.fixture.binary),
                "--output",
                str(output),
                "--repetitions",
                "1",
                "--timeout-seconds",
                "30",
                "--max-rss-mib",
                "512",
                "--min-free-percent",
                "0",
                "--poll-milliseconds",
                "25",
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            pids = self.wait_for_pid_record()
            panel_process.send_signal(signal.SIGHUP)
            stdout, stderr = panel_process.communicate(timeout=10)
        finally:
            if panel_process.poll() is None:
                panel_process.kill()
                panel_process.communicate()
        self.assertEqual(panel_process.returncode, 128 + int(signal.SIGHUP), stderr)
        self.assertEqual(stdout, "")
        self.assertIn("aborted by SIGHUP", stderr)
        self.assertFalse(output.exists())
        self.assert_process_gone(pids["leader"])
        self.assert_process_gone(pids["grandchild"])
        self.assertFalse(PANEL.group_has_members(pids["leader"]))

    def test_parent_death_watchdog_ignores_stale_ebadf_without_self_kill(self):
        r_fd, w_fd = os.pipe()
        os.close(r_fd)
        os.close(w_fd)
        with (
            mock.patch.dict(os.environ, {PANEL.PARENT_DEATH_ENV: str(r_fd)}),
            mock.patch.object(PANEL.os, "killpg") as mocked_killpg,
            mock.patch.object(PANEL.os, "_exit") as mocked_exit,
        ):
            watcher = PANEL.start_parent_death_watchdog()
            self.assertIsNotNone(watcher)
            watcher.join(timeout=2.0)
            self.assertFalse(watcher.is_alive())
        mocked_killpg.assert_not_called()
        mocked_exit.assert_not_called()

    def test_group_teardown_wait_is_bounded(self):
        process = mock.Mock()
        process.pid = 12345
        process.wait.side_effect = subprocess.TimeoutExpired(
            cmd=["test-only"], timeout=PANEL.TEARDOWN_TIMEOUT_SECONDS
        )
        with mock.patch.object(PANEL.os, "killpg"):
            self.assertFalse(PANEL.kill_group(process))
        process.wait.assert_called_once_with(timeout=PANEL.TEARDOWN_TIMEOUT_SECONDS)


if __name__ == "__main__":
    unittest.main()
