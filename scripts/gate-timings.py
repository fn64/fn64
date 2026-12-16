#!/usr/bin/env python3
"""Per-step wall time for scripts/local-gate.sh.

    gate-timings.py run --step NAME -- COMMAND...   run COMMAND, append one record, exit with its status
    gate-timings.py top [-n N]                      print this run's N slowest steps and the total
    gate-timings.py event NAME [KEY=VALUE...]       append one gate lifecycle record (gate_measure.py)
    gate-timings.py --self-test

Records go to $FN64_GATE_TIMINGS as JSON lines, one per step:
    {"run": ..., "mode": "full"|"fast", "step": "...", "wall_s": 12.3, "cpu_s": 40.1, "exit": 0, "argv": [...]}
`cpu_s` is the step's whole process tree as reaped (resource RUSAGE_CHILDREN); compiles the
sccache server runs for it are not in it (see gate_measure.py).
`argv` is the exact command (run from the repository root), so main-watch.py can re-run a
failed step; a step's name is only a label.
`run` is $FN64_GATE_RUN_ID, so a landing that runs the full gate and then --fast keeps
both in one file and `top` reports only the current gate. pipeline-gate-run.py puts the
file next to the gate pidfile (<git-common-dir>/fn64-gate-runs/<holder>.timings.jsonl)
and truncates it when the outermost run starts; unlike the pidfile it is kept after exit.
ci-feature-lanes.py `local` writes the same record per cargo command, so every record
is a leaf step and the records sum to the gate's step time.
"""
import contextlib
import io
import json
import os
import resource
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gate_measure  # noqa: E402

FILE_ENV = "FN64_GATE_TIMINGS"
RUN_ENV = "FN64_GATE_RUN_ID"
MODE_ENV = "FN64_GATE_MODE"


def warn(msg):
    print(f"gate-timings: {msg}", file=sys.stderr, flush=True)


def append(step, wall_s, code, env=os.environ, argv=None, cpu_s=None):
    """Best effort: a timing record that cannot be written never changes a gate result."""
    path = env.get(FILE_ENV)
    if not path:
        return
    rec = {
        "run": env.get(RUN_ENV, ""),
        "mode": env.get(MODE_ENV, ""),
        "step": step,
        "wall_s": round(wall_s, 1),
        "exit": code,
    }
    if cpu_s is not None:
        rec["cpu_s"] = round(cpu_s, 1)
    if argv is not None:
        rec["argv"] = list(argv)
    try:
        if Path(path).exists() and not Path(path).is_file():
            raise OSError("not a regular file")
        with open(path, "a", encoding="utf-8") as fh:
            fh.write(json.dumps(rec) + "\n")
    except OSError as e:
        warn(f"record for {step!r} not written to {path}: {e}")


def read(path, run):
    out = []
    try:
        if not Path(path).is_file():
            return out
        lines = Path(path).read_text(encoding="utf-8").splitlines()
    except (OSError, UnicodeDecodeError) as e:
        warn(f"cannot read {path}: {e}")
        return out
    for line in lines:
        try:
            rec = json.loads(line)
            if rec.get("run") == run:
                out.append({"step": str(rec["step"]), "wall_s": float(rec["wall_s"]), "exit": int(rec["exit"])})
        except (ValueError, KeyError, TypeError, AttributeError):
            warn(f"skipping malformed line in {path}: {line[:80]!r}")
    return out


def top(records, n):
    lines = []
    total = sum(r["wall_s"] for r in records)
    ranked = sorted(records, key=lambda r: r["wall_s"], reverse=True)[:n]
    lines.append(f"== slowest {len(ranked)} of {len(records)} steps ({total:.0f}s of step time)")
    for r in ranked:
        mark = "" if r["exit"] == 0 else f"  [exit {r['exit']}]"
        lines.append(f"{r['wall_s']:8.1f}s  {r['step']}{mark}")
    return "\n".join(lines)


def children_cpu_s():
    r = resource.getrusage(resource.RUSAGE_CHILDREN)
    return r.ru_utime + r.ru_stime


def run_step(step, command):
    start, cpu0 = time.monotonic(), children_cpu_s()
    code = subprocess.run(command).returncode
    # A signal death is -N here; report it as the shell would (128+N), not as N mod 256.
    if code < 0:
        code = 128 - code
    append(step, time.monotonic() - start, code, argv=command, cpu_s=children_cpu_s() - cpu0)
    return code


# At least 0.3 s of CPU by the child's own clock: cpu_s is rounded to 0.1 s, and a fixed amount of
# work (sum(range(10**7)) took 0.05 s on Studio) can round to 0.0.
BUSY = "import time\nt = time.process_time()\nwhile time.process_time() - t < 0.3: pass"


def self_test():
    with tempfile.TemporaryDirectory() as tmp:
        f = Path(tmp) / "t.jsonl"
        env = {FILE_ENV: str(f), RUN_ENV: "r1", MODE_ENV: "full"}
        append("a", 1.04, 0, env)
        append("b", 5.0, 2, env)
        append("c", 3.0, 0, dict(env, **{RUN_ENV: "r2"}))
        append("ignored", 9.0, 0, {})
        assert json.loads(f.read_text().splitlines()[0]) == {"run": "r1", "mode": "full", "step": "a", "wall_s": 1.0, "exit": 0}
        bad = Path(tmp) / "bad.jsonl"
        bad.write_text(f.read_text() + "not json\n{\"run\": \"r1\"}\n")
        with contextlib.redirect_stderr(io.StringIO()) as err:
            assert read(bad, "r1") == read(f, "r1")
        assert err.getvalue().count("malformed") == 2, err.getvalue()
        recs = read(f, "r1")
        assert [r["step"] for r in recs] == ["a", "b"], recs
        out = top(recs, 1).splitlines()
        assert out[0] == "== slowest 1 of 2 steps (6s of step time)", out
        assert out[1].strip() == "5.0s  b  [exit 2]", out
        me = [sys.executable, os.path.abspath(__file__)]
        r = subprocess.run(me + ["run", "--step", "x y", "--", "sh", "-c", "exit 3"], env=dict(os.environ, **env))
        assert r.returncode == 3
        assert read(f, "r1")[-1]["step"] == "x y" and read(f, "r1")[-1]["exit"] == 3
        assert json.loads(f.read_text().splitlines()[-1])["argv"] == ["sh", "-c", "exit 3"]
        r = subprocess.run(me + ["run", "--step", "busy", "--", sys.executable, "-c", BUSY], env=dict(os.environ, **env))
        assert r.returncode == 0 and json.loads(f.read_text().splitlines()[-1])["cpu_s"] > 0
        ev = Path(tmp) / "events.jsonl"
        r = subprocess.run(me + ["event", "admitted", "target_dir=/t", "jobs=6", "bad"],
                           env=dict(os.environ, **{gate_measure.EVENTS_ENV: str(ev), gate_measure.KEY_ENV: "g"}), stderr=subprocess.PIPE, text=True)
        assert r.returncode == 0 and "not KEY=VALUE" in r.stderr, r
        rec = gate_measure.read_events(ev)["g"]["admitted"]
        assert rec["target_dir"] == "/t" and rec["jobs"] == 6, rec
        r = subprocess.run(me + ["run", "--step", "k", "--", "sh", "-c", "kill -TERM $$"], env=dict(os.environ, **env))
        assert r.returncode == 143 and read(f, "r1")[-1]["exit"] == 143, r.returncode
        missing = {**os.environ, **env, FILE_ENV: str(Path(tmp) / "absent" / "t.jsonl")}
        r = subprocess.run(me + ["run", "--step", "m", "--", "true"], env=missing, stderr=subprocess.PIPE, text=True)
        assert r.returncode == 0 and "not written" in r.stderr, r
        r = subprocess.run(me + ["top"], env=missing, capture_output=True, text=True)
        assert r.returncode == 0, r
    print("gate-timings self-test ok")
    return 0


def main(argv):
    if argv == ["--self-test"]:
        return self_test()
    if argv[:1] == ["run"] and len(argv) >= 5 and argv[1] == "--step" and argv[3] == "--":
        return run_step(argv[2], argv[4:])
    if argv[:1] == ["event"] and len(argv) >= 2:
        fields = {}
        for kv in argv[2:]:
            k, sep, v = kv.partition("=")
            if not sep or not k:
                warn(f"event {argv[1]}: {kv!r} is not KEY=VALUE; dropped")
                continue
            fields[k] = int(v) if v.isdigit() else v
        gate_measure.append_event(argv[1], fields)
        return 0
    if argv[:1] == ["top"]:
        n = int(argv[2]) if argv[1:2] == ["-n"] else 10
        path = os.environ.get(FILE_ENV)
        if path:
            print(top(read(path, os.environ.get(RUN_ENV, "")), n))
            print(f"== step timings: {path}")
        return 0
    sys.exit("usage: gate-timings.py run --step NAME -- COMMAND... | top [-n N] | event NAME [KEY=VALUE...] | --self-test")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
