#!/usr/bin/env python3
"""Build a native, unlinked fn64 desktop release using the PGO receipt workflow."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import runpy
import shlex
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace


HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
PGO = SimpleNamespace(**runpy.run_path(str(HERE / "pgo-release.py")))
WINDOWS = "x86_64-pc-windows-msvc"
APPLE_SILICON = "aarch64-apple-darwin"
NO_NATIVE_PGO = ("-fno-profile-generate", "-fno-profile-use")
GENERATOR = ROOT / "tools/android-poc/src/synthetic_rom.rs"
TIMEOUT = 3600
FIELDS = 600  # crates/fn64-shell/src/aot_trial.rs, dynamic lane runs to the ceiling
OS_ENV = (
    "PATH HOME USER TMPDIR TMP TEMP SystemRoot SystemDrive USERPROFILE APPDATA "
    "LOCALAPPDATA ProgramData ProgramFiles COMSPEC PATHEXT "
    "LANG LC_ALL DISPLAY WAYLAND_DISPLAY XDG_RUNTIME_DIR LD_LIBRARY_PATH"
).split()
BUILD_ENV = (
    "CARGO_HOME CARGO_BUILD_JOBS RUSTUP_HOME RUSTUP_TOOLCHAIN SDKROOT DEVELOPER_DIR "
    "MACOSX_DEPLOYMENT_TARGET PKG_CONFIG_PATH INCLUDE LIB LIBPATH "
    "VSINSTALLDIR VCINSTALLDIR VCToolsInstallDir WindowsSdkDir WindowsSDKVersion"
).split()


def arguments(argv):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--dry-run", action="store_true", help="show the native plan without writing files")
    parser.add_argument("--output-dir", type=Path, help="new external directory (default: fresh temporary directory)")
    parser.add_argument("--allow-dirty", action="store_true", help="allow a dirty checkout for local testing")
    parser.add_argument("--llvm-profdata", type=Path, help="explicit local override for the pinned llvm-profdata")
    parser.add_argument("--ordinary", action="store_true", help="build once without PGO for comparison")
    parser.add_argument("--benchmark", type=Path, nargs=2, metavar=("BASE", "CANDIDATE"),
                        help="compare two existing executables in three synthetic ABBA blocks")
    parser.add_argument("--lto", choices=["thin", "fat"], help="override release LTO for this run")
    parser.add_argument("--codegen-units", type=int, help="override release codegen units for this run")
    parser.add_argument("--rom", type=Path, help="private input for --play-script")
    route = parser.add_mutually_exclusive_group()
    route.add_argument("--play-script", type=Path, help="private desktop play script (requires --rom)")
    route.add_argument("--train-cmd", nargs=argparse.REMAINDER, metavar="ARG",
                       help="final option, followed by argv containing {artifact} (no shell)")
    args = parser.parse_args(argv)
    if args.codegen_units is not None and args.codegen_units < 1:
        parser.error("--codegen-units must be positive")
    if bool(args.rom) != bool(args.play_script):
        parser.error("--rom and --play-script must be supplied together")
    if args.train_cmd is not None and "{artifact}" not in args.train_cmd:
        parser.error("--train-cmd requires a separate {artifact} argument")
    if args.ordinary and (args.train_cmd or args.play_script):
        parser.error("--ordinary has no training step")
    if args.llvm_profdata and (args.ordinary or args.benchmark):
        parser.error("--llvm-profdata requires a PGO build")
    if args.benchmark and (args.ordinary or args.lto or args.codegen_units or args.train_cmd or args.play_script):
        parser.error("--benchmark takes existing binaries and a fixed workload")
    return args


def query(*cmd):
    return subprocess.check_output(cmd, cwd=ROOT, encoding="utf-8", timeout=30).strip()


def source_receipt(args):
    dirty = bool(query("git", "status", "--porcelain"))
    if dirty and not args.allow_dirty:
        raise PGO.PgoError("refusing dirty checkout (pass --allow-dirty for local testing)")
    return {
        "revision": query("git", "rev-parse", "--verify", "HEAD"),
        "dirty": dirty,
        "llvm_profdata_override": str(args.llvm_profdata) if args.llvm_profdata else None,
    }


def profdata_path(sysroot, host):
    tool = sysroot / "lib/rustlib" / host / "bin" / ("llvm-profdata.exe" if host == WINDOWS else "llvm-profdata")
    if not tool.is_file():
        raise PGO.PgoError("missing rustup llvm-profdata, run `rustup component add llvm-tools`")
    return tool


def build_settings(host, revision, output, args):
    env = {"FN64_BUILD_SHA": revision, "FN64_AOT_CACHE_REVISION": revision}
    if args.lto:
        env["CARGO_PROFILE_RELEASE_LTO"] = args.lto
    if args.codegen_units:
        env["CARGO_PROFILE_RELEASE_CODEGEN_UNITS"] = str(args.codegen_units)
    if host == WINDOWS:
        if "ProgramFiles(x86)" in os.environ:
            env["ProgramFiles(x86)"] = os.environ["ProgramFiles(x86)"]
        windows = runpy.run_path(str(HERE / "build-windows.py"))
        preview = windows["release_environment"](revision)
        flags = preview["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
        # Native __FILE__ strings include both long and 8.3 source paths.
        # Mirror build-windows.py, using cl's own path maps on MSVC-only hosts.
        env["CC_SHELL_ESCAPED_FLAGS"] = "1"
        if shutil.which("clang-cl"):
            for key in ("CC", "CXX", "CFLAGS", "CXXFLAGS"):
                name = key + "_x86_64_pc_windows_msvc"
                env[name] = preview[name]
        else:
            maps = [flag.split("=", 1)[1] for flag in flags if flag.startswith("--remap-path-prefix=")]
            env["CFLAGS_x86_64_pc_windows_msvc"] = env["CXXFLAGS_x86_64_pc_windows_msvc"] = shlex.join(
                ["/experimental:deterministic", *(f"/pathmap:{m}" for m in maps)]
            )
        flags.append(f"--remap-path-prefix={output}=/target")
    else:
        home = Path.home()
        mappings = [(home, "/builder"), (os.getenv("CARGO_HOME", home / ".cargo"), "/cargo"),
                    (os.getenv("RUSTUP_HOME", home / ".rustup"), "/rustup"),
                    (ROOT, "/src"), (output, "/target")]
        flags = [f"--remap-path-prefix={src}={dst}" for src, dst in mappings]
        native_flags = [f"-ffile-prefix-map={src}={dst}" for src, dst in mappings]
        if host == APPLE_SILICON and not args.ordinary:
            # cc 1.2.67 forwards Rust PGO to Apple Clang, whose profile records
            # have a different layout. cc appends CFLAGS/CXXFLAGS last.
            native_flags.extend(NO_NATIVE_PGO)
        env["CFLAGS"] = env["CXXFLAGS"] = shlex.join(native_flags)
        env["CC_SHELL_ESCAPED_FLAGS"] = "1"
    return flags, env


def synthetic_input(path):
    # Reuse the repository's standalone CPU, RDP fill and VI fixture without
    # building the mobile app or creating another Cargo workspace.
    exe = path.parent / ("fixture.exe" if os.name == "nt" else "fixture")
    main = b'\nfn main() { std::fs::write(std::env::args_os().nth(1).unwrap(), build_synthetic_rom()).unwrap(); }\n'
    subprocess.run(["rustc", "--edition=2021", "--crate-name", "fixture", "-", "-o", exe],
                   cwd=ROOT, input=GENERATOR.read_bytes() + main, check=True, timeout=60)
    subprocess.run([exe, path], cwd=path.parent, check=True, timeout=30)


def training(args, output):
    if args.train_cmd:
        return "custom", args.train_cmd
    common = ["{artifact}", "--profile-dir", "{output_dir}/profile", "--no-native"]
    if args.play_script:
        return "play", [*common, "--rom", str(args.rom),
                        "--play-script", str(args.play_script),
                        "--play-report", "{output_dir}/play.json"]
    return "synthetic", [*common, "--trial-start", "--no-audio", "--render", "wgpu",
                         "--render-scale", "1x", "--rom", str(output / "synthetic.z64")]


def manifest_data(args, host, output, revision):
    flags, env = build_settings(host, revision, output, args)
    route, command = training(args, output)
    files = query("git", "ls-files", "-z", "--", "crates", "vendor", ".cargo/config.toml",
                  "Cargo.toml", "Cargo.lock", "rust-toolchain.toml").rstrip("\0").split("\0")
    paths = [ROOT / f for f in files]
    paths.extend([Path(__file__).resolve(), HERE / "pgo-release.py", HERE / "build-windows.py"])
    if route == "synthetic" and not args.ordinary:
        paths.extend([GENERATOR, output / "synthetic.z64"])
    if route == "play":
        paths.extend([args.rom, args.play_script])
    return {
        "schema": PGO.MANIFEST_SCHEMA, "schema_version": 1,
        "profile_id": "desktop-" + route, "target": host,
        "toolchain": {"cargo": ["cargo"], "rustc": ["rustc"]},
        "build": {
            "arguments": ["build", "--locked", "--release", "--target", host, "-p", "fn64-shell", "--bin", "fn64"],
            "cwd": str(ROOT),
            "artifact": "{target_dir}/{target}/release/fn64" + (".exe" if host == WINDOWS else ""),
            "rustflags": flags, "environment": env,
            "inherit_environment": [k for k in OS_ENV + BUILD_ENV if k in os.environ],
        },
        "training": [{"id": route, "command": command, "cwd": str(ROOT),
                      "environment": {}, "inherit_environment": [k for k in OS_ENV if k in os.environ]}],
        "identity_files": [
            {"id": "source", "path": str(output / "source-receipt.json")},
            *({"id": f"file-{i}", "path": str(p)} for i, p in enumerate(paths)),
        ],
    }


def trial_records(log):
    records = [json.loads(line) for line in log.splitlines() if line.startswith(b'{"schema":"fn64.trial-start.v1"')]
    if ([r["fields"] for r in records] != list(range(10, FIELDS + 1, 10))
            or records[-1]["flat"] is not False or any(r["compiled"] != 0 for r in records)):
        raise PGO.PgoError("expected 600 dynamic synthetic fields with non-flat output")
    return records


def check_training(output, route):
    if route == "synthetic":
        trial_records((output / "logs/training-synthetic.log").read_bytes())
    elif route == "play":
        report = json.loads((output / "play.json").read_bytes())
        if (report["schema"] != "fn64.app-play-report.v1" or report["outcome"] != "completed"
                or not report["fields_run"] or report["fields_run"] != report["target_fields"]):
            raise PGO.PgoError("play script did not complete")


def check_profile(tool, output):
    summary = query(str(tool), "show", str(output / "merged.profdata"))
    for key in ("Total functions", "Maximum function count"):
        if not re.search(rf"^{key}: [1-9]\d*$", summary, re.MULTILINE):
            raise PGO.PgoError(f"merged profile has no positive {key}")
    print(summary, flush=True)


def frame_digest(directory):
    frames = sorted(directory.glob("*.png"))
    if len(frames) != FIELDS or len({p.stem.split("-")[-1] for p in frames}) < 2:
        raise PGO.PgoError("expected a full animated frame capture")
    digest = hashlib.sha256()
    for index, frame in enumerate(frames):
        if not frame.name.startswith(f"frame-{index:04}-") or not frame.stat().st_size:
            raise PGO.PgoError(f"missing or empty frame {index}")
        digest.update(hashlib.sha256(frame.read_bytes()).digest())
    return digest.hexdigest()


def benchmark(args, root):
    binaries = dict(zip("AB", args.benchmark))
    before = {k: PGO.stable_file(p, k, PGO.MAX_ARTIFACT_BYTES) for k, p in binaries.items()}
    synthetic_input(root / "synthetic.z64")
    _, template = training(args, root)
    env = PGO.command_environment({}, tuple(k for k in OS_ENV if k in os.environ))
    samples = {"A": [], "B": []}
    reference = None
    # Capture in separate warmups so PNG compression and file I/O stay
    # outside timed legs. Each fresh process must repeat every trial report.
    order = "ABBA" * 3
    for index, lane in enumerate("AB" + order):
        work = root / f"{index:02}-{lane}"
        work.mkdir()
        command = PGO.expanded_arguments(template, {"artifact": str(binaries[lane]), "output_dir": str(work)}, lane)
        if index < 2:
            command.extend(["--frame-dump", str(work / "frames")])
        start = time.perf_counter()
        result = subprocess.run(command, cwd=ROOT, env=env, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, timeout=TIMEOUT)
        ms = (time.perf_counter() - start) * 1000 / FIELDS
        (work / "run.log").write_bytes(result.stdout)
        result.check_returncode()
        records = trial_records(result.stdout)
        if index == 0:
            reference = records
            digest = frame_digest(work / "frames")
        elif records != reference or (index == 1 and frame_digest(work / "frames") != digest):
            raise PGO.PgoError(f"synthetic output differs at {work}")
        if index >= 2:
            samples[lane].append(ms)
            print(f"{index - 1:02} {lane} {ms:.4f} ms/field", flush=True)
    for lane, path in binaries.items():
        if before[lane] != PGO.stable_file(path, lane, PGO.MAX_ARTIFACT_BYTES):
            raise PGO.PgoError(f"binary {lane} changed during measurement")
    PGO.atomic_json(root / "abba.json", {
        "binaries": before, "frames_sha256": digest, "fields": FIELDS,
        "order": order, "ms_per_field": samples,
    })
    print(f"{FIELDS} PNGs matched, digest {digest}")
    for lane, values in samples.items():
        print(f"{lane} mean {statistics.mean(values):.4f} ms/field, range {min(values):.4f} to {max(values):.4f}")
    print(f"Mean time delta {100 * (statistics.mean(samples['B']) / statistics.mean(samples['A']) - 1):+.2f}%")


def build(args):
    host = next(line.split()[1] for line in query("rustc", "-vV").splitlines() if line.startswith("host: "))
    if host not in (WINDOWS, APPLE_SILICON) and "-linux-" not in host:
        raise PGO.PgoError(f"unsupported native host {host}")
    root = args.output_dir or (Path(tempfile.gettempdir()) / "fn64-pgo-plan" if args.dry_run
                               else Path(tempfile.mkdtemp(prefix="fn64-pgo-")))
    root = PGO.check_output_location(root)
    PGO.command_environment({})
    print(f"Output: {root}", flush=True)
    if root.exists() and any(root.iterdir()):
        raise PGO.PgoError("output directory must be new or empty")
    if args.benchmark:
        if args.dry_run:
            print("Two synthetic frame captures, then three ABBA blocks")
            return
        root.mkdir(parents=True, exist_ok=True)
        benchmark(args, root)
        return
    output = root / "build"
    source = source_receipt(args)
    data = manifest_data(args, host, root, source["revision"])
    route = data["training"][0]["id"]
    print("cargo", *data["build"]["arguments"], flush=True)
    if args.dry_run:
        print("LTO:", args.lto or "workspace", "codegen units:", args.codegen_units or "workspace")
        if not args.ordinary:
            if host == APPLE_SILICON:
                print("C/C++ flags:", *NO_NATIVE_PGO)
            print("1. instrumented-target", f"-Cprofile-generate={output / 'raw'}")
            print("2. train", route)
            print("3. llvm-profdata merge + show, profile-use-target",
                  f"-Cprofile-use={output / 'merged.profdata'}", "-Cllvm-args=-pgo-warn-missing-function")
        return
    if not args.ordinary:
        tool = args.llvm_profdata or profdata_path(Path(query("rustc", "--print", "sysroot")), host)
        if args.llvm_profdata:
            print(f"Using explicit llvm-profdata override: {tool}", flush=True)
    root.mkdir(parents=True, exist_ok=True)
    PGO.atomic_json(root / "source-receipt.json", source)
    if route == "synthetic" and not args.ordinary:
        synthetic_input(root / "synthetic.z64")
    path = root / "manifest.json"
    PGO.atomic_json(path, data)
    manifest = PGO.load_manifest(path)
    PGO.expanded_arguments(manifest.training[0].command,
                           PGO.substitutions(manifest, output, output / "instrumented-target", Path("fn64")),
                           "training")
    start = time.monotonic()
    if args.ordinary:
        receipt = PGO.ordinary(manifest, output, TIMEOUT)
        target = "ordinary-target"
    else:
        print(f"Instrumenting, training ({route}) and merging. Logs in {output / 'logs'}", flush=True)
        PGO.train(manifest, output, tool, TIMEOUT)
        check_training(output, route)
        check_profile(tool, output)
        print(f"Training build and merge took {time.monotonic() - start:.2f}s. Optimizing.", flush=True)
        receipt = PGO.optimize(manifest, output, TIMEOUT)
        target = "profile-use-target"
    print(f"Built {PGO.artifact_path(manifest, output, output / target)}")
    print(f"{receipt['artifact']['size']} bytes, {time.monotonic() - start:.2f}s total")


def self_test():
    import contextlib
    import io
    import unittest
    from unittest import mock

    class PipelineTests(unittest.TestCase):
        def setUp(self):
            work = tempfile.TemporaryDirectory(prefix="fn64 pgo ")
            self.addCleanup(work.cleanup)
            self.root = Path(work.name).resolve()
            self.output = self.root / "build"
            self.args = arguments([])
            self.env = {k: v for k, v in os.environ.items() if k not in PGO.CONTROLLED_ENVIRONMENT}
            clean = mock.patch.dict(os.environ, self.env, clear=True)
            clean.start()
            self.addCleanup(clean.stop)

        def fixture(self, host):
            data = manifest_data(self.args, host, self.root, "a" * 40)
            # Limit the mocked build to a single identity file.
            data["identity_files"] = [{"id": "fixture", "path": str(GENERATOR)}]
            path = self.root / (host + ".json")
            PGO.atomic_json(path, data)
            return PGO.load_manifest(path)

        def test_arguments(self):
            for argv in (["--rom", "x"], ["--play-script", "x"], ["--train-cmd"],
                         ["--train-cmd", "fn64"], ["--codegen-units", "0"], ["--lto", "fast"],
                         ["--ordinary", "--llvm-profdata", "x"], ["--benchmark", "a", "b", "--llvm-profdata", "x"],
                         ["--ordinary", "--train-cmd", "{artifact}"], ["--benchmark", "a", "b", "--ordinary"]):
                with self.subTest(argv=argv), self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
                    arguments(argv)
            cmd = ["python", "with spaces.py", "{artifact}", "--input"]
            self.assertEqual(training(arguments(["--train-cmd", *cmd]), self.root), ("custom", cmd))

        def test_source_receipt(self):
            with mock.patch.dict(source_receipt.__globals__, query=mock.Mock(return_value=" M changed")):
                with self.assertRaisesRegex(PGO.PgoError, "--allow-dirty"):
                    source_receipt(self.args)
            args = arguments(["--allow-dirty", "--llvm-profdata", "local-tool"])
            for status in (" M changed", "?? untracked", ""):
                with mock.patch.dict(source_receipt.__globals__, query=mock.Mock(side_effect=[status, "a" * 40])):
                    receipt = source_receipt(args)
                self.assertEqual(receipt["dirty"], bool(status))
                self.assertEqual(receipt["llvm_profdata_override"], "local-tool")

        @mock.patch.dict(os.environ, CARGO_BUILD_JOBS="3")
        def test_native_tools_and_flags(self):
            for host in (WINDOWS, APPLE_SILICON, "x86_64-unknown-linux-gnu"):
                suffix = ".exe" if host == WINDOWS else ""
                tool = self.root / "lib/rustlib" / host / "bin" / ("llvm-profdata" + suffix)
                with self.assertRaises(PGO.PgoError):
                    profdata_path(self.root, host)
                tool.parent.mkdir(parents=True)
                tool.touch()
                self.assertEqual(profdata_path(self.root, host), tool)
                manifest = self.fixture(host)
                self.assertIn("--locked", manifest.build.arguments)
                self.assertIn(host, manifest.build.arguments)
                self.assertEqual("-Ctarget-feature=+crt-static" in manifest.build.rustflags, host == WINDOWS)
                _, ordinary = build_settings(host, "a" * 40, self.root, arguments(["--ordinary"]))
                for key in ("CFLAGS", "CXXFLAGS"):
                    for flag in ("-fno-profile-generate", "-fno-profile-use"):
                        self.assertEqual(flag in shlex.split(manifest.build.environment.get(key, "")),
                                         host == APPLE_SILICON)
                        self.assertNotIn(flag, shlex.split(ordinary.get(key, "")))
                for stage, flag, warn in (("instrumented-target", "-Cprofile-generate=raw", False),
                                          ("profile-use-target", "-Cprofile-use=merged.profdata", True)):
                    target = self.output / stage
                    env = PGO.build_environment(manifest, target, flag, warn)
                    self.assertEqual(env["CARGO_BUILD_JOBS"], "3")
                    self.assertEqual(env["CARGO_TARGET_DIR"], str(target))
                    self.assertEqual(PGO.artifact_path(manifest, self.output, target),
                                     target / host / "release" / ("fn64" + suffix))
                    flags = env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")
                    self.assertIn(flag, flags)
                    self.assertNotIn("-Cllvm-args=-disable-vp=true", flags)
                    self.assertEqual("-Cllvm-args=-pgo-warn-missing-function" in flags, warn)

        def test_output_isolation(self):
            with self.assertRaises(PGO.PgoError):
                PGO.check_output_location(ROOT / "target")
            PGO.prepare_new_output(self.output)
            with self.assertRaises(PGO.PgoError):
                PGO.prepare_new_output(self.output)

        def test_symlinked_target(self):
            repo = self.root / "repo"
            target = self.root / "external-target"
            repo.mkdir()
            target.mkdir()
            try:
                (repo / "target").symlink_to(target, target_is_directory=True)
            except OSError as error:
                if os.name == "nt" and error.winerror == 1314:
                    self.skipTest("creating symlinks requires Windows Developer Mode or privilege")
                raise
            (repo / "outside").symlink_to(self.root, target_is_directory=True)
            (self.root / "inside").symlink_to(repo, target_is_directory=True)
            with mock.patch.dict(PGO.check_output_location.__globals__, REPO_ROOT=repo):
                for base in (repo / "target", target, repo / "outside", self.root / "inside"):
                    with self.subTest(base=base), self.assertRaises(PGO.PgoError):
                        PGO.check_output_location(base / "pgo")
                self.assertEqual(PGO.check_output_location(self.output), self.output)

        def test_missing_raw_profile(self):
            manifest = self.fixture(WINDOWS)
            with mock.patch.dict(PGO.train.__globals__, toolchain_identity=lambda *_: {},
                                 cargo_build=lambda *_: GENERATOR, run_logged=lambda *_: None):
                with self.assertRaisesRegex(PGO.PgoError, "no new .profraw"):
                    PGO.train(manifest, self.output, self.root / "unused", TIMEOUT)
            self.assertFalse((self.output / "profile-receipt.json").exists())

        def test_invalid_profile(self):
            for summary in ("corrupt", "Total functions: 1\nMaximum function count: 0"):
                with mock.patch("subprocess.check_output", return_value=summary):
                    with self.assertRaises(PGO.PgoError):
                        check_profile("llvm-profdata", self.output)

        def test_incomplete_training(self):
            with self.assertRaises(PGO.PgoError):
                trial_records(b'{"schema":"fn64.trial-start.v1","fields":600,"flat":false,"compiled":0}')
            with self.assertRaises(PGO.PgoError):
                frame_digest(self.root)
            report = {"schema": "fn64.app-play-report.v1", "outcome": "completed",
                      "fields_run": 2, "target_fields": 2}
            PGO.atomic_json(self.root / "play.json", report)
            check_training(self.root, "play")
            report["fields_run"] = 1
            PGO.atomic_json(self.root / "play.json", report)
            with self.assertRaises(PGO.PgoError):
                check_training(self.root, "play")

    suite = unittest.defaultTestLoader.loadTestsFromTestCase(PipelineTests)
    return int(not unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful())


def main(argv):
    args = arguments(argv)
    if args.self_test:
        return self_test()
    try:
        if args.output_dir:
            args.output_dir = args.output_dir.expanduser().absolute()
        if args.llvm_profdata:
            args.llvm_profdata = args.llvm_profdata.expanduser().resolve(strict=True)
        if args.benchmark:
            args.benchmark = [path.expanduser().resolve(strict=True) for path in args.benchmark]
        if args.rom:
            args.rom = args.rom.expanduser().resolve(strict=True)
            args.play_script = args.play_script.expanduser().resolve(strict=True)
        os.chdir(ROOT)
        build(args)
    except (PGO.PgoError, OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"build-pgo-release: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
