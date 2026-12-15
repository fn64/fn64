#!/usr/bin/env python3
"""Run the gate's `# local-gate: light` steps one after another, away from the cargo steps.

    gate-light.py stream --log FILE --rc FILE --parent PID --stop-file FILE
                                                     read one command per line from stdin
    gate-light.py verdict --rc FILE                  exit 0 only for a stream that passed
    gate-light.py --self-test

local-gate.sh starts the stream in the background and keeps running cargo steps; a light step
is a Python check that uses almost no CPU, so it costs the gate nothing while a build holds
the slot. Each step goes through gate-timings.py like any other step. The stream stops at the
first failure and writes `<exit code> <command>` to the rc file, empty meaning every step passed.
A missing rc file means the stream never reached a verdict, which is not a pass.

What keeps the marker honest: the steps run with failing stand-ins for cargo, rustc, rustup,
sccache and the build-slot CLI first on PATH / in the environment. A light step that starts a
build exits 97 or has the violation recorded, and the stream fails with a message naming the
step, so a step that grows a cargo call cannot quietly oversubscribe the build slot.

The stream leads its own process group and is the one owner of what its steps start. It ends
that group itself, SIGTERM and then SIGKILL, when it finishes, when the gate shell (PARENT)
creates the stop file, or when PARENT is gone (a SIGKILLed shell runs no exit trap). It
survives its own group's SIGTERM, so it is still there to send the SIGKILL, and the gate
never signals the stream by pid. The stream exits only once its group is swept (its last
SIGKILL takes the stream along), and a missing rc file is a failed gate. A step that starts
a new session or process group of its own is outside this sweep.
"""
import argparse
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
STUBBED = ("cargo", "rustc", "rustup", "sccache", "cargo-nextest", "cargo-hack", "cargo-deny")
VIOLATION_EXIT = 97
# The gate holds the build slot, so pipeline-slot.sh in a light step would see these and skip the
# slot CLI and run the command inside the gate's slot. Without them it reaches the failing CLI.
HELD_ENV = ("FN64_BUILD_SLOT_HELD", "FN64_BUILD_SLOT")
GRACE_S = 3.0
POLL_S = 0.1
SCAN_TIMEOUT_S = 1.0  # a hung scan counts as failed; the trap's 8 s wait covers scan + grace + scan
HINT = "a `# local-gate: light` step started a build; remove its marker in .github/workflows/ci.yml"


def make_shim(directory, violations):
    """Write the failing stand-ins into `directory`; return the env that puts them first."""
    for name in STUBBED:
        stub = Path(directory) / name
        stub.write_text(
            "#!/bin/sh\n"
            f'echo "gate-light: $0 $*" >> "{violations}"\n'
            f'echo "gate-light: {HINT}: ran \'{name} $*\'" >&2\n'
            f"exit {VIOLATION_EXIT}\n"
        )
        stub.chmod(0o755)
    slot = Path(directory) / "build-slot.mjs"
    slot.write_text(
        f'import fs from "node:fs";\nfs.appendFileSync({str(violations)!r}, "gate-light: build-slot " + process.argv.slice(2).join(" ") + "\\n");\n'
        f'console.error({HINT!r} + ": took a build slot");\nprocess.exit({VIOLATION_EXIT});\n'
    )
    return {
        "PATH": f"{directory}{os.pathsep}{os.environ.get('PATH', '')}",
        "FN64_BUILD_SLOT_CLI": str(slot),
        "FN64_LIGHT_VIOLATIONS": str(violations),
    }


def run_one(command, env, log, launch=None):
    """The step's exit code, or None when LAUNCH refused to start it."""
    timings = [sys.executable, str(ROOT / "scripts" / "gate-timings.py"), "run", "--step", command, "--", "bash", "-c", command]
    with open(log, "ab") as fh:
        fh.write(f"\n== [light] {command}\n".encode())
        fh.flush()

        def start():
            return subprocess.Popen(timings, cwd=ROOT, env=env, stdin=subprocess.DEVNULL, stdout=fh, stderr=subprocess.STDOUT)

        proc = launch(start) if launch else start()
        return None if proc is None else proc.wait()


def write_verdict(rc_file, text):
    tmp = Path(f"{rc_file}.tmp")
    tmp.write_text(text)
    tmp.replace(rc_file)


class LightGroup:
    """The stream's own process group, with the stream as the one owner that ends it."""

    def __init__(self, parent, stop_file, rc_file, log, grace=GRACE_S):
        self.parent, self.stop_file, self.rc_file, self.log, self.grace = parent, Path(stop_file), rc_file, log, grace
        self.lock = threading.Lock()
        self.stopping = False
        self.done = False

    def lead(self):
        os.setpgid(0, 0)
        # The group SIGTERM is meant for the steps; this process stays to send the SIGKILL.
        # A handler, unlike SIG_IGN, is not inherited by the steps it starts.
        signal.signal(signal.SIGTERM, lambda *_: None)
        if os.getppid() != self.parent:
            self.stop("the gate shell was gone before the stream started")
        threading.Thread(target=self.watch, daemon=True).start()

    def watch(self):
        while os.getppid() == self.parent and not self.stop_file.exists():
            time.sleep(POLL_S)
        self.stop("the gate asked it to stop" if self.stop_file.exists() else "the gate shell is gone")

    def others(self):
        out = subprocess.run(["pgrep", "-g", str(os.getpid())], capture_output=True, text=True, timeout=SCAN_TIMEOUT_S)
        if out.returncode not in (0, 1):
            raise RuntimeError(f"pgrep -g {os.getpid()} failed: {out.stderr.strip()}")
        return [int(p) for p in out.stdout.split() if int(p) != os.getpid()]

    def sweep(self):
        """SIGTERM the group, wait out the grace; True if something is still left in it."""
        if not self.others():
            return False
        os.killpg(os.getpid(), signal.SIGTERM)
        deadline = time.monotonic() + self.grace
        while time.monotonic() < deadline:
            if not self.others():
                return False
            time.sleep(POLL_S)
        return True

    def launch(self, start):
        """START a step unless a stop has begun. A stop holds the lock until the group is dead,
        so no step can start between its last scan and its SIGKILL."""
        with self.lock:
            return None if self.stopping else start()

    def stop(self, why):
        with self.lock:
            if self.done:  # the verdict is out and this process is exiting
                return
            self.stopping = True
            try:
                try:
                    with open(self.log, "ab") as fh:
                        fh.write(f"\n== [light] stopping: {why}\n".encode())
                except OSError:
                    pass
                self.sweep()
                write_verdict(self.rc_file, f"stopped: {why}\n")
            finally:
                # Also when the scan or a write failed: nothing of the group outlives its owner,
                # and a missing verdict fails the gate. This process goes with it.
                os.killpg(os.getpid(), signal.SIGKILL)

    def finish(self, verdict):
        with self.lock:
            if self.stopping:
                return
            left = True
            try:
                left = self.sweep()
                write_verdict(self.rc_file, verdict)
                self.done = True
            finally:
                if left:  # or the scan failed: SIGKILL the group, this process too
                    os.killpg(os.getpid(), signal.SIGKILL)


def stream(commands, log, rc_file, group=None):
    finish = group.finish if group else (lambda text: Path(rc_file).write_text(text))
    with tempfile.TemporaryDirectory(prefix="gate-light-") as tmp:
        violations = Path(tmp) / "violations"
        env = {k: v for k, v in os.environ.items() if k not in HELD_ENV}
        env.update(make_shim(tmp, violations))
        for command in commands:
            code = run_one(command, env, log, group.launch if group else None)
            if code is None:  # a stop has begun, and it ends this process
                threading.Event().wait()
            ran_build = violations.exists() and violations.read_text().strip()
            if ran_build and code == 0:
                code = VIOLATION_EXIT
            if code != 0:
                finish(f"{code} {command}\n")
                return code
    finish("")
    return 0


def verdict(rc_file):
    rc = Path(rc_file)
    if not rc.exists():
        print("gate-light: the light steps ended without a verdict (the stream was killed)")
        return 1
    text = rc.read_text().strip()
    if text:
        print(f"gate-light: light steps did not pass: {text}")
        return 1
    return 0


def self_test():
    # The gate runs this with its own timings file in the environment; the fixture steps below,
    # two of them failing on purpose, must not land there as the gate's own step records.
    for name in ("FN64_GATE_TIMINGS", "FN64_GATE_RUN_ID", "FN64_GATE_MODE"):
        os.environ.pop(name, None)
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        log, rc = tmp / "log", tmp / "rc"
        assert stream(["python3 -c 'print(1)'", "true"], log, rc) == 0 and rc.read_text() == ""
        assert stream(["true", "python3 -c 'import sys; sys.exit(4)'", "echo not-reached"], log, rc) == 4
        assert rc.read_text().startswith("4 python3 -c") and "not-reached" not in log.read_text()
        # a step that starts cargo fails the stream, even when it swallows the exit status
        swallow = "python3 -c \"import subprocess; subprocess.run(['cargo', '--version'])\""
        assert stream([swallow], log, rc) == VIOLATION_EXIT, rc.read_text()
        assert "started a build" in log.read_text()
        # ... and so does one that goes through the build-slot wrapper
        slotted = f"bash {ROOT}/scripts/pipeline-slot.sh -- true"
        os.environ["FN64_BUILD_SLOT_HELD"] = "1"  # as inside a gate
        assert stream([slotted], log, rc) == VIOLATION_EXIT, rc.read_text()
        # the steps get a real timing record
        timings = tmp / "t.jsonl"
        os.environ.update(FN64_GATE_TIMINGS=str(timings), FN64_GATE_RUN_ID="r", FN64_GATE_MODE="full")
        assert stream(["true"], log, rc) == 0 and '"step": "true"' in timings.read_text()
    print("gate-light self-test ok")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("cmd", nargs="?", choices=["stream", "verdict"])
    parser.add_argument("--log")
    parser.add_argument("--rc")
    parser.add_argument("--parent", type=int)
    parser.add_argument("--stop-file")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if args.cmd == "verdict":
        if not args.rc:
            parser.error("verdict needs --rc")
        return verdict(args.rc)
    if args.cmd != "stream" or not (args.log and args.rc and args.stop_file) or not args.parent or args.parent <= 1:
        parser.error("stream needs --log, --rc, --stop-file and --parent (the gate shell's pid)")
    commands = [line.strip() for line in sys.stdin if line.strip()]
    group = LightGroup(args.parent, args.stop_file, args.rc, args.log)
    group.lead()
    try:
        return stream(commands, args.log, args.rc, group)
    except BaseException as err:  # a failure between steps still ends what the steps started
        group.stop(f"the stream failed: {type(err).__name__}: {err}")
        raise


if __name__ == "__main__":
    sys.exit(main())
