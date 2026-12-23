#!/usr/bin/env python3
"""ROM-free tests for probe-at-main.sh against a scratch repository whose
tools/k10-probe is a dependency-free crate that prints its build stamp and,
given arguments, echoes them and exits with their count."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
EXE = ".exe" if os.name == "nt" else ""
TOOL_MAIN = """fn main() {{
    println!(
        "{marker} sha={{}} dirty={{}}",
        option_env!("FN64_BUILD_SHA").unwrap_or("unstamped"),
        option_env!("FN64_BUILD_DIRTY").unwrap_or("unknown"),
    );
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {{
        println!("args={{}} run_slot_held={{}}", args.join(","), std::env::var("FN64_RUN_SLOT_HELD").unwrap_or_default());
        std::process::exit(args.len() as i32);
    }}
}}
"""
# Stands in for build-slot.mjs: answers `status` without logging; logs `--pool P --holder H` per call (and, for
# the run pool, whether the cache build lock is free while the tool runs), then
# runs the command after `--` and passes its exit status through.
FAKE_SLOT_CLI = """import {{ spawnSync }} from "node:child_process";
import fs from "node:fs";
const argv = process.argv.slice(2);
if (argv[0] === "status") {{ console.log(JSON.stringify({{ active: 1, capacity: 3 }})); process.exit(0); }}
if (process.env.FAKE_SLOT_EXIT) process.exit(Number(process.env.FAKE_SLOT_EXIT));
const at = (flag) => argv[argv.indexOf(flag) + 1];
let lock = "";
if (at("--pool") === "run") {{
  const probe = spawnSync({python!r}, ["-c", {lock_probe!r}, {lock_path!r}]);
  lock = ` ${{probe.stdout.toString().trim()}}`;
}}
fs.appendFileSync({log!r}, `${{at("--pool")}} ${{at("--holder")}}${{lock}}\\n`);
const cmd = argv.slice(argv.indexOf("--") + 1);
const child = spawnSync(cmd[0], cmd.slice(1), {{ stdio: "inherit" }});
process.exit(child.status ?? 1);
"""
TOOL_MANIFEST = """[package]
name = "fn64-k10-probe"
version = "0.0.0"
edition = "2021"
publish = false

[workspace]
"""


LOCK_PROBE = (
    "import fcntl, sys; f = open(sys.argv[1], 'a')\n"
    "try:\n fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB); print('lock-free')\n"
    "except BlockingIOError:\n print('lock-held')"
)


def git(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(repo), *args], check=True, capture_output=True, text=True
    ).stdout.strip()


class ProbeAtMain(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="probe-at-main-")).resolve()
        self.repo = self.tmp / "repo"
        (self.repo / "scripts").mkdir(parents=True)
        for name in ("probe-at-main.sh", "probe-aot.py", "aot-env.sh", "cargo-slot.sh", "pipeline-slot.sh", "pipeline-build-root.sh", "pipeline-slot-jobs.sh", "with-file-lock.py"):
            shutil.copy2(SCRIPTS / name, self.repo / "scripts" / name)
        git(self.tmp, "init", "-q", "-b", "main", str(self.repo))
        git(self.repo, "config", "user.email", "test@example.invalid")
        git(self.repo, "config", "user.name", "test")
        git(self.repo, "add", "scripts")
        git(self.repo, "commit", "-q", "-m", "scripts only")
        self.no_tool = git(self.repo, "rev-parse", "HEAD")
        self.first = self.commit_tool("first")
        self.cache = self.tmp / "cache"
        self.env = dict(
            os.environ,
            FN64_TOOL_CACHE=str(self.cache),
            FN64_BUILD_ROOT=str(self.tmp / "build-root"),
            FN64_BUILD_SLOT="off",
            CARGO_TERM_QUIET="true",
        )

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def exports(self) -> list[Path]:
        work = self.cache / "work"
        return sorted(work.iterdir()) if work.exists() else []

    def commit_tool(self, marker: str) -> str:
        tool = self.repo / "tools" / "k10-probe"
        (tool / "src").mkdir(parents=True, exist_ok=True)
        (tool / "Cargo.toml").write_text(TOOL_MANIFEST)
        (tool / "src" / "main.rs").write_text(TOOL_MAIN.format(marker=marker))
        subprocess.run(
            ["cargo", "generate-lockfile", "--offline", "--manifest-path", str(tool / "Cargo.toml")],
            check=True,
            capture_output=True,
        )
        git(self.repo, "add", "tools")
        git(self.repo, "commit", "-q", "-m", marker)
        return git(self.repo, "rev-parse", "HEAD")

    def probe_cmd(self, *args: str) -> list[str]:
        return ["bash", str(self.repo / "scripts" / "probe-at-main.sh"), "--no-fetch", *args]

    def probe(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            self.probe_cmd(*args), cwd=self.repo, env=self.env, capture_output=True, text=True
        )

    def fake_slot_cli(self) -> Path:
        log = self.tmp / "slot.log"
        cli = self.tmp / "build-slot.mjs"
        cli.write_text(
            FAKE_SLOT_CLI.format(
                log=str(log),
                python=sys.executable,
                lock_probe=LOCK_PROBE,
                lock_path=str(self.cache / "build.lock"),
            )
        )
        for var in ("FN64_BUILD_SLOT", "FN64_BUILD_SLOT_HELD", "FN64_RUN_SLOT_HELD"):
            self.env.pop(var, None)
        self.env["FN64_BUILD_SLOT_CLI"] = str(cli)
        return log

    def run_binary(self, path: str) -> str:
        return subprocess.run([path], check=True, capture_output=True, text=True).stdout.strip()

    def aot_fixture(self) -> tuple[Path, Path]:
        # The fixture speaks the builder's protocol. Rust unit tests cover the
        # underlying key, receipt, lock, and independent-copy implementation.
        self.env["FN64_AOT_ROOT"] = str(self.tmp / "private")
        log = self.fake_slot_cli()
        rom = self.tmp / "input file"
        rom.write_bytes(b"fixture")
        script = self.repo / "scripts/build-aot-gate.sh"
        script.write_text("""#!/usr/bin/env bash
set -eu
test "$FN64_BUILD_DIRTY" = false
test "$FN64_BUILD_SLOT_HELD" = 1
if [[ ${1:-} == --k10 ]]; then
  echo "$FN64_BUILD_SHA"
else
  sed "s/REVISION/$FN64_BUILD_SHA/g" scripts/fixture.py > discover
  chmod 700 discover
  echo '{"reason":"compiler-artifact","target":{"name":"fn64-discover"},"executable":"'"$PWD"'/discover"}'
fi
""")
        script.chmod(0o700)
        (self.repo / "scripts/fixture.py").write_text(r'''#!/usr/bin/env python3
import hashlib, json, os, shutil, sys
from pathlib import Path
def arg(flag):
    return sys.argv[sys.argv.index(flag) + 1]
assert "--driver-cache" in sys.argv
assert Path(arg("--probe-artifacts")).read_text().strip() == "REVISION"
data = Path(arg("--rom")).read_bytes()
profile = arg("--profile")
def report(status, **extra):
    print(json.dumps(dict(status=status, fn64_sha="REVISION", profile=profile, dirty="false", **extra)))
if data == b"refuse":
    report("refused", refusal={"reason":"multiple_banks"})
    sys.exit(1)
key = hashlib.sha256(b"REVISION" + data + profile.encode()).hexdigest()
directory = Path(os.environ["TMPDIR"]) / "fn64.aot-driver.v1" / key
exe = directory / "driver"
receipt = directory / "receipt.json"
binary = b'#!/bin/sh\necho REVISION "$FN64_RUN_SLOT_HELD" "$@"\n'
sha = hashlib.sha256(binary).hexdigest()
hit = exe.exists() and exe.read_bytes() == binary and receipt.exists() and receipt.read_text() == sha
if "--cache-only" in sys.argv:
    if not hit:
        report("cache_miss")
        sys.exit(0)
else:
    assert os.environ["FN64_BUILD_SLOT_HELD"] == "1"
    directory.mkdir(parents=True, exist_ok=True)
    exe.write_bytes(binary)
    exe.chmod(0o700)
    receipt.write_text(sha)
shutil.copy2(exe, arg("--out"))
report("built", driver_cache=dict(hit=hit, key=key, executable_sha256=sha))
''')
        git(self.repo, "add", "scripts")
        git(self.repo, "commit", "-qm", "AOT fixture")
        return rom, log

    def test_aot_shared_across_checkouts_builds_once_and_runs_in_run_pool(self) -> None:
        rom, log = self.aot_fixture()
        sha = git(self.repo, "rev-parse", "HEAD")
        other = self.tmp / "other"
        git(self.repo, "worktree", "add", "-q", "--detach", str(other), sha)
        args = ["--ref", sha, "--aot", str(rom), "--profile", "play-o3-thin"]
        requests = [
            subprocess.Popen(["bash", "scripts/probe-at-main.sh", *args], cwd=cwd, env=self.env,
                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            for cwd in (self.repo, other)
        ]
        outputs = [p.communicate(timeout=120) for p in requests]
        for p, (_, err) in zip(requests, outputs):
            self.assertEqual(p.returncode, 0, err)
        self.assertEqual(outputs[0][0], outputs[1][0])
        self.assertEqual(log.read_text().splitlines(), ["build fn64-probe-at-main-aot"])
        # An unrelated miss can hold the build reservation for a long slot wait.
        import fcntl
        root = Path(self.env["FN64_AOT_ROOT"]) / "probe-at-main-v1"
        with (root / "tools.lock").open("a") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            hit = subprocess.run(self.probe_cmd(*args), cwd=self.repo, env=self.env,
                                 capture_output=True, text=True, timeout=30)
            self.assertEqual(hit.returncode, 0, hit.stderr)
            self.assertEqual(hit.stdout, outputs[0][0])
        report = self.tmp / "build.json"
        ran = self.probe(*args, "--receipt", str(report), "--holder", "lane-x", "--", "--fields", "60")
        self.assertEqual(ran.returncode, 0, ran.stderr)
        self.assertEqual(ran.stdout.strip(), f"{sha} 1 --rom {rom} --fields 60")
        self.assertTrue(json.loads(report.read_bytes())["driver_cache"]["hit"])
        self.assertEqual(log.read_text().splitlines(), ["build fn64-probe-at-main-aot", "run lane-x lock-free"])
        self.assertEqual(self.probe(*args, "--", "--rom", "other").returncode, 1)

    def test_aot_invalidation_corruption_and_typed_refusal(self) -> None:
        rom, log = self.aot_fixture()
        args = ("--ref", "HEAD", "--aot", str(rom))
        first = self.probe(*args)
        self.assertEqual(first.returncode, 0, first.stderr)
        path = Path(first.stdout.strip())
        for name in ("driver", "receipt.json"):
            (path.parent / name).write_text("bad")
            result = self.probe(*args)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, first.stdout)
            self.assertIn('"hit": false', result.stderr)
        other = self.probe(*args, "--profile", "play-o2")
        self.assertEqual(other.returncode, 0, other.stderr)
        self.assertNotEqual(other.stdout, first.stdout)
        rom.write_bytes(b"changed")
        changed = self.probe(*args)
        self.assertEqual(changed.returncode, 0, changed.stderr)
        self.assertNotEqual(changed.stdout, first.stdout)
        rom.write_bytes(b"fixture")
        self.commit_tool("second")
        revised = self.probe(*args)
        self.assertEqual(revised.returncode, 0, revised.stderr)
        self.assertNotEqual(revised.stdout, first.stdout)
        rom.write_bytes(b"refuse")
        receipt = self.tmp / "refused.json"
        result = self.probe(*args, "--receipt", str(receipt), "--", "--fields", "60")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertEqual(json.loads(receipt.read_bytes())["refusal"]["reason"], "multiple_banks")
        self.assertEqual(log.read_text().splitlines(), ["build fn64-probe-at-main-aot"] * 6)

    def test_builds_once_per_commit_and_stamps_a_clean_sha(self) -> None:
        built = self.probe("--ref", "HEAD")
        self.assertEqual(built.returncode, 0, built.stderr)
        path = built.stdout.strip()
        self.assertEqual(Path(path), self.cache / "bin" / "k10-probe" / self.first / f"fn64-k10-probe{EXE}")
        self.assertEqual(self.run_binary(path), f"first sha={self.first} dirty=false")

        shutil.rmtree(self.cache / "target")
        again = self.probe("--ref", "HEAD")
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertEqual(again.stdout.strip(), path)
        self.assertFalse((self.cache / "target").exists(), "a cache hit must not rebuild")

    def test_each_ref_gets_its_own_binary_and_leaves_no_export_behind(self) -> None:
        second = self.commit_tool("second")
        old = self.probe("--ref", self.first)
        new = self.probe("--ref", "main")
        self.assertEqual(old.returncode, 0, old.stderr)
        self.assertEqual(new.returncode, 0, new.stderr)
        self.assertEqual(self.run_binary(old.stdout.strip()), f"first sha={self.first} dirty=false")
        self.assertEqual(self.run_binary(new.stdout.strip()), f"second sha={second} dirty=false")
        self.assertEqual(self.exports(), [])
        self.assertEqual(git(self.repo, "rev-parse", "--abbrev-ref", "HEAD"), "main")

    def test_a_binary_filed_under_another_commit_is_refused(self) -> None:
        second = self.commit_tool("second")
        old = self.probe("--ref", self.first).stdout.strip()
        new = self.probe("--ref", "main").stdout.strip()
        self.assertEqual(Path(new).parent.name, second)
        shutil.copy2(old, new)  # the stale copy: right path, another commit's binary
        refused = self.probe("--ref", "main")
        self.assertEqual(refused.returncode, 3, refused.stderr)
        self.assertEqual(refused.stdout, "", "a refused binary must not print a path")
        self.assertIn(f"does not carry build sha {second}", refused.stderr)
        ran = self.probe("--ref", "main", "--", "--version")
        self.assertEqual(ran.returncode, 3, "a refused binary must not run either")

    def test_a_good_binary_reports_its_commit_and_digest_on_stderr(self) -> None:
        built = self.probe("--ref", "HEAD")
        self.assertRegex(built.stderr, rf"probe-at-main: {self.first[:12]} -> .* \(sha256 [0-9a-f]{{16}}\)")

    def test_stdout_is_only_the_binary_path(self) -> None:
        built = self.probe("--ref", "HEAD")
        self.assertEqual(len(built.stdout.splitlines()), 1)

    def test_a_held_build_lock_blocks_the_build_until_released(self) -> None:
        import fcntl  # POSIX only; with-file-lock.py's Windows branch is untested here.

        self.cache.mkdir()
        with open(self.cache / "build.lock", "a") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            waiting = subprocess.Popen(
                self.probe_cmd("--ref", "HEAD"),
                cwd=self.repo,
                env=self.env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            time.sleep(1.5)
            self.assertIsNone(waiting.poll(), "the build must wait for the lock")
            self.assertEqual(self.exports(), [], "nothing may export or build without the lock")
        out, err = waiting.communicate(timeout=120)
        self.assertEqual(waiting.returncode, 0, err)
        self.assertEqual(self.run_binary(out.strip()), f"first sha={self.first} dirty=false")

    def test_concurrent_callers_on_different_refs_each_get_their_own_build(self) -> None:
        second = self.commit_tool("second")
        procs = [
            subprocess.Popen(
                self.probe_cmd("--ref", ref),
                cwd=self.repo,
                env=self.env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            for ref in (self.first, second, self.first, second)
        ]
        outs = [p.communicate(timeout=180) for p in procs]
        for proc, (_, err) in zip(procs, outs):
            self.assertEqual(proc.returncode, 0, err)
        builds = "".join(err for _, err in outs)
        for sha in (self.first, second):
            self.assertEqual(builds.count(f"building k10-probe at {sha}"), 1, "one build per commit")
        stamps = [self.run_binary(out.strip()) for out, _ in outs]
        first_stamp = f"first sha={self.first} dirty=false"
        second_stamp = f"second sha={second} dirty=false"
        self.assertEqual(stamps, [first_stamp, second_stamp, first_stamp, second_stamp])

    def test_uncommitted_changes_in_the_callers_checkout_never_reach_the_build(self) -> None:
        main_rs = self.repo / "tools" / "k10-probe" / "src" / "main.rs"
        main_rs.write_text(main_rs.read_text().replace("first", "uncommitted"))
        (self.repo / "tools" / "k10-probe" / "src" / "untracked.rs").write_text("broken(\n")
        built = self.probe("--ref", "HEAD")
        self.assertEqual(built.returncode, 0, built.stderr)
        self.assertEqual(self.run_binary(built.stdout.strip()), f"first sha={self.first} dirty=false")

    def test_running_from_a_subdirectory_builds_the_whole_commit(self) -> None:
        built = subprocess.run(
            self.probe_cmd("--ref", "HEAD"),
            cwd=self.repo / "tools" / "k10-probe",
            env=self.env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(built.returncode, 0, built.stderr)
        self.assertEqual(self.run_binary(built.stdout.strip()), f"first sha={self.first} dirty=false")

    def test_a_relative_cache_path_resolves_from_the_callers_directory(self) -> None:
        self.env["FN64_TOOL_CACHE"] = "relative-cache"
        built = self.probe("--ref", "HEAD")
        self.assertEqual(built.returncode, 0, built.stderr)
        expected = (self.repo / "relative-cache").resolve() / "bin" / "k10-probe" / self.first
        self.assertEqual(Path(built.stdout.strip()).parent, expected)

    def test_unknown_entries_in_the_cache_are_left_alone(self) -> None:
        other = self.tmp / "someone-elses"
        other.mkdir()
        keep = other / "keep.txt"
        keep.write_text("not the cache's\n")
        self.cache.mkdir()
        (self.cache / "src").symlink_to(other)
        (self.cache / "work").mkdir()
        (self.cache / "work" / "k10-probe.left").symlink_to(other)
        built = self.probe("--ref", "HEAD")
        self.assertEqual(built.returncode, 0, built.stderr)
        self.assertEqual(sorted(p.name for p in other.iterdir()), ["keep.txt"])

    def test_build_and_slot_failures_keep_their_exit_status(self) -> None:
        broken = self.repo / "tools" / "k10-probe" / "src" / "main.rs"
        broken.write_text("fn main() { compile_error!(\"broken\"); }\n")
        git(self.repo, "commit", "-q", "-am", "broken")
        failed = self.probe("--ref", "HEAD")
        self.assertEqual(failed.returncode, 101, failed.stderr)
        self.assertEqual(failed.stdout, "")
        self.assertEqual(self.exports(), [], "a failed build removes its export")

        self.fake_slot_cli()
        self.env["FAKE_SLOT_EXIT"] = "75"
        busy = self.probe("--ref", self.first)
        self.assertEqual(busy.returncode, 75, busy.stderr)
        self.assertEqual(self.exports(), [])
        self.assertFalse((self.cache / "bin" / "k10-probe" / self.first).exists())

    def test_trailing_args_run_the_binary_in_a_run_slot(self) -> None:
        log = self.fake_slot_cli()

        ran = self.probe("--ref", "HEAD", "--holder", "lane-x", "--", "--rom", "x")
        self.assertEqual(ran.returncode, 2, ran.stderr)
        self.assertEqual(
            ran.stdout.splitlines(),
            [f"first sha={self.first} dirty=false", "args=--rom,x run_slot_held=1"],
        )
        self.assertEqual(
            log.read_text().splitlines(),
            ["build fn64-probe-at-main-k10-probe", "run lane-x lock-free"],
            "the tool must run without holding the build lock",
        )

        again = self.probe("--ref", "HEAD", "--holder", "lane-x", "--", "--fields")
        self.assertEqual(again.returncode, 1, again.stderr)
        self.assertEqual(log.read_text().splitlines()[2:], ["run lane-x lock-free"], "a cache hit takes no build slot")

    def test_pipeline_slot_reentry_is_per_pool(self) -> None:
        log = self.fake_slot_cli()
        self.cache.mkdir()
        slot = str(self.repo / "scripts" / "pipeline-slot.sh")
        nested = dict(self.env, FN64_BUILD_SLOT_HELD="1")
        for pool in ("build", "run"):
            subprocess.run(
                ["bash", slot, "--pool", pool, "--holder", "h", "--", "true"], env=nested, check=True
            )
        self.assertEqual(log.read_text().splitlines(), ["run h lock-free"])

    def test_probe_at_main_defaults_to_candidate_class(self) -> None:
        cls_log = self.tmp / "class.log"
        cli = self.tmp / "class-slot.mjs"
        cli.write_text(
            f'import fs from "node:fs";\n'
            f'const argv = process.argv.slice(2);\n'
            f'const i = argv.indexOf("--class");\n'
            f'fs.appendFileSync({str(cls_log)!r}, `${{i !== -1 ? argv[i + 1] : "MISSING"}}\\n`);\n'
            f'process.exit(75);\n'
        )
        for var in ("FN64_BUILD_SLOT", "FN64_BUILD_SLOT_HELD", "FN64_RUN_SLOT_HELD", "PM_SLOT_CLASS"):
            self.env.pop(var, None)
        self.env["FN64_BUILD_SLOT_CLI"] = str(cli)
        r1 = self.probe("--ref", self.first)
        self.assertEqual(r1.returncode, 75, r1.stderr)
        self.env["PM_SLOT_CLASS"] = "diag"
        r2 = self.probe("--ref", self.first)
        self.assertEqual(r2.returncode, 75, r2.stderr)
        self.assertEqual(cls_log.read_text().splitlines(), ["candidate", "diag"])

    def test_with_file_lock_reports_a_signalled_command_like_a_shell(self) -> None:
        killed = subprocess.run(
            [sys.executable, str(self.repo / "scripts" / "with-file-lock.py"), str(self.tmp / "l"), "--",
             sys.executable, "-c", "import os, signal; os.kill(os.getpid(), signal.SIGTERM)"],
        )
        self.assertEqual(killed.returncode, 128 + 15)

    def test_an_origin_ref_with_revision_syntax_fetches_its_branch(self) -> None:
        origin = self.tmp / "origin.git"
        git(self.tmp, "clone", "-q", "--bare", str(self.repo), str(origin))
        git(self.repo, "remote", "add", "origin", str(origin))
        built = subprocess.run(
            ["bash", str(self.repo / "scripts" / "probe-at-main.sh"), "--ref", "origin/main~1"],
            cwd=self.repo, env=self.env, capture_output=True, text=True,
        )
        self.assertEqual(built.returncode, 1, built.stderr)
        self.assertIn(f"{self.no_tool} has no tools/k10-probe", built.stderr)

    def test_pipeline_slot_refuses_an_unknown_pool(self) -> None:
        result = subprocess.run(
            ["bash", str(self.repo / "scripts" / "pipeline-slot.sh"), "--pool", "gpu", "--", "true"],
            env=self.env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("unknown pool", result.stderr)
        for flag in ("--pool", "--holder", "--wait-sec", "--class"):
            with self.subTest(flag=flag):
                missing = subprocess.run(
                    ["bash", str(self.repo / "scripts" / "pipeline-slot.sh"), flag],
                    env=self.env,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(missing.returncode, 2)
                self.assertIn(f"{flag} needs a value", missing.stderr)

    def test_refusals(self) -> None:
        cases = [
            (("--tool", "nope"), 2, "unknown tool"),
            (("--ref", "no-such-ref"), 2, "does not name a commit"),
            (("--ref", self.no_tool), 1, "has no tools/k10-probe"),
            (("--bogus",), 2, "unknown argument"),
            (("--ref",), 2, "--ref needs a value"),
            (("--holder",), 2, "--holder needs a value"),
            (("--tool",), 2, "--tool needs a value"),
        ]
        for args, code, needle in cases:
            with self.subTest(args=args):
                result = self.probe(*args)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertIn(needle, result.stderr)
                self.assertEqual(result.stdout, "")


if __name__ == "__main__":
    unittest.main()
