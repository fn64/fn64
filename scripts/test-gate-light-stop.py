#!/usr/bin/env python3
"""What a light step starts ends with the light stream (scripts/gate-light.py, LightGroup).

Each case runs a real `gate-light.py stream` under a fixture gate shell launched the way
local-gate.sh launches it (`stream ... --parent $$ <<< listing &`). The step starts a child
that writes its pid only once it is set up, so the stream is never signalled before the case
is in place. Fixture shells run in their own process group, never a new session, and kill
that group when the case's lifetime pipe closes (the case ended, or this process died, even
as an unreaped zombie), so a cancelled gate cannot strand them. Every
signal this test sends goes to a fixture group whose leader it has not reaped yet; teardown
waits for each stream to exit before it removes the files the stream uses.
"""
import importlib.util
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LIGHT = ROOT / "scripts" / "gate-light.py"
GATE_ENV = ("FN64_GATE_TIMINGS", "FN64_GATE_RUN_ID", "FN64_GATE_MODE")
# The fixture shell: tie its group to the case's lifetime pipe, start the stream as
# local-gate.sh does. The read returns at EOF, when no writer is left.
SHELL = (
    '( read -r _ <&"$LIFE"; kill -KILL 0 ) & '
    '"$@" --parent $$ <<< "$STEP" & echo $! > "$STREAM_PID"; wait $!'
)


def alive(pid):
    out = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True)
    if out.returncode not in (0, 1):
        raise RuntimeError(f"ps -p {pid} failed: {out.stderr.strip()}")
    stat = out.stdout.strip()
    return bool(stat) and not stat.startswith("Z")


def wait_for(predicate, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.05)
    return predicate()


def verdict_of(rc, timeout=10):
    """The rc file, once the stream wrote it."""
    assert wait_for(rc.exists, timeout), f"no verdict in {rc}"
    return rc.read_text()


class LightStop(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="gate-light-stop-"))
        (self.tmp / "verdict").mkdir()
        self.marker, self.log, self.stop, self.stream_pid, self.ack = (
            self.tmp / n for n in ("child.pid", "log", "stop", "stream.pid", "child.got-term"))
        self.rc = self.tmp / "verdict" / "rc"
        self.owned, self.streams = [], []
        self.life_r, self.life_w = os.pipe()  # this case holds the only write end

    def tearDown(self):
        os.close(self.life_w)
        os.close(self.life_r)
        for proc in self.owned:
            if proc.poll() is None:
                os.killpg(proc.pid, signal.SIGKILL)  # unreaped: its pid and group are still ours
                proc.wait(timeout=10)
        for pid in self.streams:  # a stream outside the fixture group ends itself; wait for it
            self.assertTrue(wait_for(lambda: not alive(pid), 15), f"fixture stream {pid} outlived the test")
        os.chmod(self.tmp / "verdict", 0o700)
        shutil.rmtree(self.tmp, ignore_errors=True)

    def env(self, **extra):
        env = {k: v for k, v in os.environ.items() if k not in GATE_ENV}
        return dict(env, **extra)

    def stream_argv(self):
        return [sys.executable, str(LIGHT), "stream", "--log", str(self.log), "--rc", str(self.rc),
                "--stop-file", str(self.stop)]

    def gate_shell(self, step, **extra):
        proc = subprocess.Popen(["bash", "-c", SHELL, "gate", *self.stream_argv()], process_group=0,
                                pass_fds=(self.life_r,),
                                env=self.env(STEP=step + "\n", LIFE=str(self.life_r),
                                             STREAM_PID=str(self.stream_pid), **extra))
        self.owned.append(proc)
        self.assertTrue(wait_for(lambda: self.stream_pid.exists() and self.stream_pid.read_text().strip(), 10))
        self.streams.append(int(self.stream_pid.read_text()))
        return proc

    def child(self, on_term=""):
        """A step's child; ON_TERM is its SIGTERM trap action, installed before it reports its pid."""
        trap = f"trap '{on_term}' TERM; " if on_term is not None else ""
        return f"sh -c \"{trap}echo \\$\\$ > {self.marker}; i=0; while [ \\$i -lt 600 ]; do sleep 0.1; i=\\$((i+1)); done\""

    def started_child(self):
        # The failure message is built only on failure: some steps chmod the log once their child
        # has started, so reading it after a successful wait raced that step.
        if not wait_for(lambda: self.marker.exists() and self.marker.read_text().strip(), 20):
            try:
                log = self.log.read_text()
            except OSError as err:
                log = f"<unreadable: {err}>"
            self.fail(f"the step never started its child; log: {log}")
        return int(self.marker.read_text())

    def test_started_child_reads_no_log_once_the_child_has_started(self):
        self.marker.write_text("4242\n")
        self.log.write_text("")
        self.log.chmod(0o000)
        self.assertEqual(self.started_child(), 4242)

    def test_stop_file_ends_a_child_that_ignores_sigterm(self):
        later = self.tmp / "later-step-ran"
        shell = self.gate_shell(f"{self.child(on_term='')} & wait\ntouch {later}")
        child = self.started_child()
        self.stop.touch()
        self.assertTrue(wait_for(lambda: not alive(child), 10), "a SIGTERM-proof child outlived the stop")
        self.assertTrue(verdict_of(self.rc).startswith("stopped: the gate asked it to stop"), verdict_of(self.rc))
        shell.wait(timeout=10)
        self.assertFalse(later.exists(), "a step started after the stop began")

    def test_gate_shell_killed_during_the_grace(self):
        # The child acknowledges the stream's SIGTERM, so the grace has begun when the gate group
        # dies: no gate trap and no external stopper are left, and the stream sends the SIGKILL.
        shell = self.gate_shell(f"{self.child(on_term=f'echo > {self.ack}')} & wait")
        child = self.started_child()
        self.stop.touch()
        self.assertTrue(wait_for(self.ack.exists, 5), "the child never got the stream's SIGTERM")
        os.killpg(shell.pid, signal.SIGKILL)
        shell.wait(timeout=10)
        self.assertTrue(alive(child), "the case needs the child alive inside the grace")
        self.assertTrue(wait_for(lambda: not alive(child), 10), "the child outlived a gate killed during the grace")

    def test_gate_shell_killed_without_its_trap(self):
        shell = self.gate_shell(f"{self.child(on_term=None)} & wait")
        child = self.started_child()
        os.killpg(shell.pid, signal.SIGKILL)
        shell.wait(timeout=10)
        self.assertTrue(wait_for(lambda: not alive(child), 10), "the child outlived the gate shell")
        self.assertTrue(verdict_of(self.rc).startswith("stopped: the gate shell is gone"), verdict_of(self.rc))

    def test_finish_sweeps_a_child_left_running(self):
        shell = self.gate_shell(f"{self.child(on_term=None)} & while [ ! -s {self.marker} ]; do sleep 0.05; done")
        child = self.started_child()
        self.assertEqual(shell.wait(timeout=20), 0)
        self.assertTrue(wait_for(lambda: not alive(child), 5), "a passing stream left its step's child running")
        self.assertEqual(verdict_of(self.rc), "")

    def test_stop_with_a_failing_scan_still_ends_the_group(self):
        fake = self.tmp / "bin"
        fake.mkdir()
        (fake / "pgrep").write_text("#!/bin/sh\necho 'fixture: process listing unavailable' >&2\nexit 3\n")
        (fake / "pgrep").chmod(0o755)
        later = self.tmp / "later-step-ran"
        shell = self.gate_shell(f"{self.child(on_term='')} & wait\ntouch {later}",
                                PATH=f"{fake}{os.pathsep}{os.environ['PATH']}")
        child = self.started_child()
        self.stop.touch()
        self.assertTrue(wait_for(lambda: not alive(child), 10), "a failed scan left the child running")
        shell.wait(timeout=10)
        self.assertFalse(self.rc.exists(), "no verdict may claim a sweep that failed")
        self.assertFalse(later.exists(), "a step started after the stop began")

    def test_stop_with_a_hung_scan_still_ends_the_group(self):
        fake = self.tmp / "bin"
        fake.mkdir()
        (fake / "pgrep").write_text("#!/bin/sh\nsleep 30\n")
        (fake / "pgrep").chmod(0o755)
        shell = self.gate_shell(f"{self.child(on_term='')} & wait", PATH=f"{fake}{os.pathsep}{os.environ['PATH']}")
        child = self.started_child()
        self.stop.touch()
        # Within the trap's 8 s wait: the scan times out and the stop goes straight to SIGKILL.
        self.assertTrue(wait_for(lambda: not alive(child), 6), "a hung scan held the child past the trap's wait")
        shell.wait(timeout=10)

    def test_a_failure_between_steps_ends_what_earlier_steps_started(self):
        later = self.tmp / "later-step-ran"
        first = (f"{self.child(on_term=None)} & while [ ! -s {self.marker} ]; do sleep 0.05; done; "
                 f"chmod 000 {self.log}")
        shell = self.gate_shell(f"{first}\ntouch {later}")
        child = self.started_child()
        self.assertTrue(wait_for(lambda: not alive(child), 10), "a stream that failed between steps left the child")
        self.assertTrue(verdict_of(self.rc).startswith("stopped: the stream failed"), verdict_of(self.rc))
        shell.wait(timeout=10)
        self.assertFalse(later.exists())

    def test_stop_with_an_unwritable_log_still_sweeps_and_says_so(self):
        shell = self.gate_shell(f"{self.child(on_term='')} & wait")
        child = self.started_child()
        self.log.chmod(0o000)
        self.stop.touch()
        self.assertTrue(wait_for(lambda: not alive(child), 10), "a failed log write left the child running")
        self.assertTrue(verdict_of(self.rc).startswith("stopped: the gate asked it to stop"), verdict_of(self.rc))
        shell.wait(timeout=10)

    def test_stop_with_an_unwritable_verdict_still_ends_the_group(self):
        shell = self.gate_shell(f"{self.child(on_term='')} & wait")
        child = self.started_child()
        (self.tmp / "verdict").chmod(0o500)
        self.stop.touch()
        self.assertTrue(wait_for(lambda: not alive(child), 10), "a failed verdict write left the child running")
        shell.wait(timeout=10)
        self.assertFalse(self.rc.exists())

    def test_parent_gone_before_the_stream_starts(self):
        # The stream is told a parent that is not its parent: the gate died before it started.
        light = subprocess.Popen([*self.stream_argv(), "--parent", str(os.getppid())], stdin=subprocess.PIPE,
                                 process_group=0, env=self.env(), text=True)
        self.owned.append(light)
        light.stdin.write(f"{self.child(on_term=None)}\n")
        light.stdin.close()
        self.assertNotEqual(light.wait(timeout=20), 0)
        self.assertFalse(self.marker.exists(), "a step ran after the gate shell was gone")
        self.assertTrue(verdict_of(self.rc).startswith("stopped: the gate shell was gone"), verdict_of(self.rc))

    def test_verdict_needs_a_written_pass(self):
        def verdict():
            return subprocess.run([sys.executable, str(LIGHT), "verdict", "--rc", str(self.rc)],
                                  capture_output=True, text=True).returncode
        self.assertEqual(verdict(), 1, "no rc file: the stream was killed before its verdict")
        for failing in ("stopped: the gate shell is gone\n", "4 python3 x\n"):
            self.rc.write_text(failing)
            self.assertEqual(verdict(), 1, failing)
        self.rc.write_text("")
        self.assertEqual(verdict(), 0)


class Launch(unittest.TestCase):
    """LightGroup.launch against a stop, in this process: no group is made and nothing is signalled."""

    def setUp(self):
        spec = importlib.util.spec_from_file_location("gate_light", LIGHT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        self.group = module.LightGroup(os.getppid(), "/nonexistent/stop", "/nonexistent/rc", "/nonexistent/log")

    def test_no_step_starts_once_a_stop_began(self):
        started = []
        self.group.stopping = True
        self.assertIsNone(self.group.launch(lambda: started.append(1) or "proc"))
        self.assertEqual(started, [])

    def test_a_launch_waits_out_a_stop_in_progress(self):
        started, result = [], []
        self.group.lock.acquire()  # a stop holding the lock while it scans and signals
        launcher = threading.Thread(target=lambda: result.append(self.group.launch(lambda: started.append(1) or "proc")))
        launcher.start()
        launcher.join(0.3)
        self.assertTrue(launcher.is_alive(), "a launch did not wait for the stop's lock")
        self.group.stopping = True
        self.group.lock.release()
        launcher.join(5)
        self.assertEqual((started, result), ([], [None]))

    def test_a_launch_before_any_stop_starts(self):
        self.assertEqual(self.group.launch(lambda: "proc"), "proc")


if __name__ == "__main__":
    unittest.main()
