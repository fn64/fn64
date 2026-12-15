#!/usr/bin/env python3
"""Run the gate's `# local-gate: light` steps one after another, away from the cargo steps.

    gate-light.py stream --log FILE --rc FILE        read one command per line from stdin
    gate-light.py --self-test

local-gate.sh starts the stream in the background and keeps running cargo steps; a light step
is a Python check that uses almost no CPU, so it costs the gate nothing while a build holds
the slot. Each step goes through gate-timings.py like any other step. The stream stops at the
first failure and writes `<exit code> <command>` to the rc file, empty meaning every step passed.

What keeps the marker honest: the steps run with failing stand-ins for cargo, rustc, rustup,
sccache and the build-slot CLI first on PATH / in the environment. A light step that starts a
build exits 97 or has the violation recorded, and the stream fails with a message naming the
step, so a step that grows a cargo call cannot quietly oversubscribe the build slot.
"""
import argparse
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
STUBBED = ("cargo", "rustc", "rustup", "sccache", "cargo-nextest", "cargo-hack", "cargo-deny")
VIOLATION_EXIT = 97
# The gate holds the build slot, so pipeline-slot.sh in a light step would see these and skip the
# slot CLI and run the command inside the gate's slot. Without them it reaches the failing CLI.
HELD_ENV = ("FN64_BUILD_SLOT_HELD", "FN64_BUILD_SLOT")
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


def run_one(command, env, log):
    timings = [sys.executable, str(ROOT / "scripts" / "gate-timings.py"), "run", "--step", command, "--", "bash", "-c", command]
    with open(log, "ab") as fh:
        fh.write(f"\n== [light] {command}\n".encode())
        fh.flush()
        return subprocess.run(timings, cwd=ROOT, env=env, stdin=subprocess.DEVNULL, stdout=fh, stderr=subprocess.STDOUT).returncode


def stream(commands, log, rc_file):
    with tempfile.TemporaryDirectory(prefix="gate-light-") as tmp:
        violations = Path(tmp) / "violations"
        env = {k: v for k, v in os.environ.items() if k not in HELD_ENV}
        env.update(make_shim(tmp, violations))
        for command in commands:
            code = run_one(command, env, log)
            ran_build = violations.exists() and violations.read_text().strip()
            if ran_build and code == 0:
                code = VIOLATION_EXIT
            if code != 0:
                Path(rc_file).write_text(f"{code} {command}\n")
                return code
    Path(rc_file).write_text("")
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
    parser.add_argument("cmd", nargs="?", choices=["stream"])
    parser.add_argument("--log")
    parser.add_argument("--rc")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if args.cmd != "stream" or not args.log or not args.rc:
        parser.error("stream needs --log and --rc")
    return stream([line.strip() for line in sys.stdin if line.strip()], args.log, args.rc)


if __name__ == "__main__":
    sys.exit(main())
