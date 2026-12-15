#!/usr/bin/env python3
"""ROM-free tests for probe-at-main.sh against a scratch repository whose
tools/k10-probe is a dependency-free crate that prints its build stamp and,
given arguments, echoes them and exits with their count."""

from __future__ import annotations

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
        for name in ("probe-at-main.sh", "pipeline-slot.sh", "pipeline-build-root.sh", "pipeline-slot-jobs.sh", "with-file-lock.py"):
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
        for flag in ("--pool", "--holder", "--wait-sec"):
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
