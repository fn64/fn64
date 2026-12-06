#!/usr/bin/env python3
"""Regression tests for WM2000 launch artifact selection."""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import plistlib
import struct
import subprocess
import sys
import tempfile
import unittest
import zlib


ROOT = Path(__file__).resolve().parent.parent
LAUNCHER = ROOT / "scripts" / "play-wm2000.sh"


def artifact_paths(cwd: Path, target: str | None) -> dict[str, Path]:
    env = os.environ.copy()
    if target is None:
        env.pop("CARGO_TARGET_DIR", None)
    else:
        env["CARGO_TARGET_DIR"] = target
    result = subprocess.run(
        [str(LAUNCHER), "--print-artifact-paths"],
        cwd=cwd,
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )
    return {
        key: Path(value)
        for key, value in (line.split("=", 1) for line in result.stdout.splitlines())
    }


def shell_reuse(cwd: Path, target: str, expected: str | None) -> subprocess.CompletedProcess[str]:
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = target
    env["FN64_SKIP_SHELL_BUILD"] = "1"
    if expected is None:
        env.pop("FN64_EXPECT_SHELL_SHA256", None)
    else:
        env["FN64_EXPECT_SHELL_SHA256"] = expected
    return subprocess.run(
        [str(LAUNCHER), "--check-shell-reuse"],
        cwd=cwd,
        env=env,
        check=False,
        capture_output=True,
        text=True,
    )


def install_synthetic_shell(target: Path, contents: bytes = b"synthetic shell\n") -> tuple[Path, str]:
    shell = target / "release" / "fn64"
    shell.parent.mkdir(parents=True)
    shell.write_bytes(contents)
    shell.chmod(0o700)
    return shell, hashlib.sha256(contents).hexdigest()


SYNTHETIC_BOOT_CONTEXT = (
    json.dumps(
        {
            "schema": "fn64.boot-context.v1",
            "producer": "test-play-wm2000-artifact-paths",
            "normalized_rom_sha256": "0" * 64,
            "cic": {"ipl3_sha256": "1" * 64},
            "region": {"destination_code": 0x45, "tv_standard": "ntsc"},
            "entry_pc": 0x8000_0400,
            "gprs": [0] * 32,
            "hi": 0,
            "lo": 0,
            "cp0": {"registers": [0] * 32},
        }
    )
    + "\n"
)


def install_prerequisite_inputs(root: Path, env: dict[str, str]) -> None:
    """Point the launcher's three pre-build input checks at placeholder files.

    play-wm2000.sh refuses to run (`FATAL: missing <path>`) unless the ROM,
    the emitted host_lookup.rs and the boot-context capture exist. Their
    defaults live under $HOME/Code on the owner's machine, so a test that
    reaches the build steps must supply its own, or it only ever passes there:
    the CI runner has none of them and the first PR that ran this file in CI
    (#203) failed on exactly that.
    """
    inputs = root / "prerequisite inputs"
    inputs.mkdir(parents=True, exist_ok=True)
    rom = inputs / "placeholder.z64"
    host_lookup = inputs / "host_lookup.rs"
    boot_context = inputs / "wm2000-boot-context.json"
    rom.write_bytes(b"placeholder-rom-v1\n")
    host_lookup.write_bytes(b"// placeholder host_lookup.rs\n")
    boot_context.write_bytes(SYNTHETIC_BOOT_CONTEXT.encode("utf-8"))
    env.update(
        {
            "ROM": str(rom),
            "RECOMP_RS_HOST_LOOKUP": str(host_lookup),
            "FN64_BOOT_CONTEXT": str(boot_context),
        }
    )

def install_synthetic_emit(root: Path) -> tuple[dict[str, str], dict[str, Path]]:
    unusual = root / "inputs with spaces\nand-newline"
    fn64 = unusual / "fn64 source"
    source = fn64 / "crates" / "fn64-cpu-runtime" / "src" / "lib.rs"
    source.parent.mkdir(parents=True)
    source.write_bytes(b"synthetic-fn64-source-v1\n")
    subprocess.run(["git", "init", "-q", str(fn64)], check=True)
    subprocess.run(["git", "-C", str(fn64), "add", "."], check=True)
    subprocess.run(
        [
            "git",
            "-C",
            str(fn64),
            "-c",
            "user.name=fn64 synthetic test",
            "-c",
            "user.email=fn64-synthetic@example.invalid",
            "commit",
            "-q",
            "-m",
            "synthetic source",
        ],
        check=True,
    )
    aki = unusual / "aki"
    config = aki / "games" / "NWXE" / "wm2000.toml"
    config.parent.mkdir(parents=True)
    config.write_bytes(b"synthetic-config-v1\n")
    rom = unusual / "synthetic input.rom"
    rom.write_bytes(b"synthetic-rom-v1\n")
    target = unusual / "cargo target"
    driver = target / "release" / "recompile_rom"
    driver.parent.mkdir(parents=True)
    driver.write_bytes(b"synthetic-recompile-rom-v1\n")
    driver.chmod(0o700)
    scratch = unusual / "scratch"
    emit = scratch / "emit1"
    generated = emit / "src" / "lib.rs"
    generated.parent.mkdir(parents=True)
    generated.write_bytes(b"synthetic-generated-tree-v1\n")
    (emit / "Cargo.toml").write_text(
        '[package]\nname = "synthetic-recompiled"\nversion = "0.0.0"\n\n'
        '[dependencies]\nfn64-cpu-runtime = { path = "/stale/path" }\n',
        encoding="utf-8",
    )
    env = os.environ.copy()
    env.update(
        {
            "FN64": str(fn64),
            "AKI": str(aki),
            "ROM": str(rom),
            "SCRATCH": str(scratch),
            "CARGO_TARGET_DIR": str(target),
        }
    )
    env.pop("FN64_SKIP_EMIT", None)
    install_prerequisite_inputs(unusual, env)
    # The receipt hashes the ROM, so the synthetic one stays the input.
    env["ROM"] = str(rom)
    return env, {
        "config": config,
        "rom": rom,
        "driver": driver,
        "source": source,
        "emit": emit,
        "generated": generated,
        "receipt": emit / ".fn64-private-emit-receipt.v1.json",
    }


def emit_receipt_command(
    cwd: Path, env: dict[str, str], command: str
) -> subprocess.CompletedProcess[str]:
    command_env = env.copy()
    if command == "--check-emit-reuse":
        command_env["FN64_SKIP_EMIT"] = "1"
    return subprocess.run(
        [str(LAUNCHER), command],
        cwd=cwd,
        env=command_env,
        check=False,
        capture_output=True,
        text=True,
    )


class ArtifactPathTests(unittest.TestCase):
    def test_default_targets_match_each_cargo_root(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            paths = artifact_paths(Path(temporary), None)
        self.assertEqual(paths["recompile_rom"], ROOT / "target/release/recompile_rom")
        self.assertEqual(
            paths["shell"], ROOT / "crates/fn64-shell/rs/target/release/fn64"
        )

    def test_absolute_override_selects_both_built_artifacts(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            target = Path(temporary) / "cargo-target"
            paths = artifact_paths(ROOT, str(target))
        canonical_target = target.resolve()
        self.assertEqual(
            paths["recompile_rom"], canonical_target / "release/recompile_rom"
        )
        self.assertEqual(paths["shell"], canonical_target / "release/fn64")

    def test_relative_override_is_bound_to_invocation_directory(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            cwd = Path(temporary)
            paths = artifact_paths(cwd, "relative-target")
        target = (cwd / "relative-target/release").resolve()
        self.assertEqual(paths["recompile_rom"], target / "recompile_rom")
        self.assertEqual(paths["shell"], target / "fn64")

    def test_absolute_target_reuses_only_the_expected_shell_bytes(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            target = root / "absolute-target"
            shell, digest = install_synthetic_shell(target)
            result = shell_reuse(root, str(target), digest)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(str(shell), result.stdout)
        self.assertIn(f"sha256={digest}", result.stdout)

    def test_relative_target_reuses_only_the_expected_shell_bytes(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            target = root / "relative-target"
            _, digest = install_synthetic_shell(target)
            result = shell_reuse(root, "relative-target", digest)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_reuse_rejects_digest_mismatch(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            target = root / "target"
            install_synthetic_shell(target)
            result = shell_reuse(root, str(target), "0" * 64)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("reused shell digest mismatch", result.stderr)

    def test_reuse_rejects_missing_or_malformed_digest(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            target = root / "target"
            install_synthetic_shell(target)
            missing = shell_reuse(root, str(target), None)
            malformed = shell_reuse(root, str(target), "A" * 64)
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("requires FN64_EXPECT_SHELL_SHA256", missing.stderr)
        self.assertNotEqual(malformed.returncode, 0)
        self.assertIn("64 lowercase hexadecimal", malformed.stderr)

    def test_reuse_rejects_symlink_even_when_bytes_match(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            target = root / "target"
            real_shell, digest = install_synthetic_shell(root / "real")
            shell = target / "release" / "fn64"
            shell.parent.mkdir(parents=True)
            shell.symlink_to(real_shell)
            result = shell_reuse(root, str(target), digest)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("regular, non-symlink executable", result.stderr)

    def test_emit_receipt_round_trips_paths_with_spaces_and_newlines(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            env, paths = install_synthetic_emit(root)
            recorded = emit_receipt_command(root, env, "--record-emit-receipt")
            verified = emit_receipt_command(root, env, "--check-emit-reuse")
            receipt = paths["receipt"].read_text(encoding="utf-8")
        self.assertEqual(recorded.returncode, 0, recorded.stderr)
        self.assertEqual(verified.returncode, 0, verified.stderr)
        self.assertIn("private emit receipt verified", verified.stdout)
        self.assertNotIn("synthetic-rom-v1", receipt)
        self.assertNotIn("synthetic-config-v1", receipt)

    def test_emit_reuse_rejects_missing_and_malformed_receipts(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            env, paths = install_synthetic_emit(root)
            missing = emit_receipt_command(root, env, "--check-emit-reuse")
            paths["receipt"].write_bytes(b"{not-json\n")
            malformed = emit_receipt_command(root, env, "--check-emit-reuse")
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("private emit receipt", missing.stderr)
        self.assertNotEqual(malformed.returncode, 0)
        self.assertIn("parse private emit receipt", malformed.stderr)

    def test_emit_reuse_rejects_receipt_self_digest_mutation(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            env, paths = install_synthetic_emit(root)
            recorded = emit_receipt_command(root, env, "--record-emit-receipt")
            self.assertEqual(recorded.returncode, 0, recorded.stderr)
            receipt = json.loads(paths["receipt"].read_text(encoding="utf-8"))
            receipt["generated_tree"]["sha256"] = "0" * 64
            paths["receipt"].write_text(json.dumps(receipt), encoding="utf-8")
            mismatch = emit_receipt_command(root, env, "--check-emit-reuse")
        self.assertNotEqual(mismatch.returncode, 0)
        self.assertIn("self-digest mismatch", mismatch.stderr)

    def test_emit_reuse_rejects_each_exact_input_mismatch(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            env, paths = install_synthetic_emit(root)
            recorded = emit_receipt_command(root, env, "--record-emit-receipt")
            self.assertEqual(recorded.returncode, 0, recorded.stderr)
            cases = (
                ("config", "recompile config mismatch"),
                ("rom", "ROM input mismatch"),
                ("driver", "recompile_rom mismatch"),
            )
            for path_name, message in cases:
                path = paths[path_name]
                original = path.read_bytes()
                path.write_bytes(original[:-1] + bytes([original[-1] ^ 1]))
                mismatch = emit_receipt_command(root, env, "--check-emit-reuse")
                path.write_bytes(original)
                self.assertNotEqual(mismatch.returncode, 0, path_name)
                self.assertIn(message, mismatch.stderr, path_name)

    def test_emit_reuse_rejects_one_bit_generated_tree_mutation(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            env, paths = install_synthetic_emit(root)
            recorded = emit_receipt_command(root, env, "--record-emit-receipt")
            self.assertEqual(recorded.returncode, 0, recorded.stderr)
            generated = paths["generated"]
            original = generated.read_bytes()
            generated.write_bytes(bytes([original[0] ^ 1]) + original[1:])
            mismatch = emit_receipt_command(root, env, "--check-emit-reuse")
        self.assertNotEqual(mismatch.returncode, 0)
        self.assertIn("generated-tree mismatch", mismatch.stderr)

    def test_emit_reuse_binds_exact_dirty_worktree_bytes(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            env, paths = install_synthetic_emit(root)
            source = paths["source"]
            source.write_bytes(b"synthetic-dirty-source-v1\n")
            recorded = emit_receipt_command(root, env, "--record-emit-receipt")
            verified = emit_receipt_command(root, env, "--check-emit-reuse")
            source.write_bytes(b"synthetic-dirty-source-v2\n")
            mismatch = emit_receipt_command(root, env, "--check-emit-reuse")
        self.assertEqual(recorded.returncode, 0, recorded.stderr)
        self.assertEqual(verified.returncode, 0, verified.stderr)
        self.assertNotEqual(mismatch.returncode, 0)
        self.assertIn("source/worktree mismatch", mismatch.stderr)


class RecompileRomBuildFailureTests(unittest.TestCase):
    """The recompile_rom build must fail the script, naming ITS step.

    Project rule: a gate that cannot produce its artifact fails loudly.

    SCOPE: this class covers the FIRST of the script's two cargo call sites
    only. It cannot cover the shell build -- a run that dies here never gets
    there -- which is why ShellBuildFailureTests exists separately. An earlier
    version of this file had one class asserting the recompile_rom message and
    claimed to pin the shell build; review caught that gutting the shell
    build's error handling left all of it green.

    A real `cargo build --release` here would cost minutes, and the thing under
    test is the SCRIPT's propagation, not rustc. So `cargo` is stubbed on PATH
    to fail the way a broken manifest fails. That keeps the test honest about
    what it covers: the script's handling of a failing cargo, nothing more.
    """

    def run_with_failing_cargo(self, cwd: Path) -> subprocess.CompletedProcess[str]:
        stub_dir = cwd / "stub-bin"
        stub_dir.mkdir()
        cargo = stub_dir / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            "echo 'error[E0433]: failed to resolve: use of undeclared crate `thiserror`' >&2\n"
            "exit 101\n"
        )
        cargo.chmod(0o755)
        env = os.environ.copy()
        env["PATH"] = f"{stub_dir}:{env['PATH']}"
        # No FN64_SKIP_EMIT, so the FIRST cargo build (recompile_rom, the
        # `if [[ -z "${FN64_SKIP_EMIT:-}" ]]` branch) is what meets the stub.
        # This class covers THAT call site only; the shell build is a separate
        # call site with its own message and its own test class below, because
        # a run that dies here never reaches it.
        env["SCRATCH"] = str(cwd / "scratch")
        install_prerequisite_inputs(cwd, env)
        return subprocess.run(
            [str(LAUNCHER), "--print-config"],
            cwd=cwd,
            env=env,
            check=False,
            capture_output=True,
            text=True,
        )

    def test_failing_cargo_fails_the_script(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result = self.run_with_failing_cargo(Path(temporary))
        self.assertNotEqual(
            result.returncode,
            0,
            "play-wm2000.sh exited 0 despite a failing cargo build:\n"
            f"stdout={result.stdout}\nstderr={result.stderr}",
        )

    def test_failure_names_the_step(self) -> None:
        """The operator must be told WHICH step died, not just handed a 101."""
        with tempfile.TemporaryDirectory() as temporary:
            result = self.run_with_failing_cargo(Path(temporary))
        combined = result.stdout + result.stderr
        self.assertIn(
            "[play-wm2000] FATAL: the recompile_rom build FAILED",
            combined,
            combined,
        )

    def test_no_shell_binary_is_selected_after_a_failed_build(self) -> None:
        """A failed build must never fall through to launching a stale binary."""
        with tempfile.TemporaryDirectory() as temporary:
            result = self.run_with_failing_cargo(Path(temporary))
        self.assertNotIn("selected shell:", result.stdout, result.stdout)


class ShellBuildFailureTests(unittest.TestCase):
    """The rs-lane SHELL build must fail the script, naming ITS step.

    This is the call site the whole task exists for: `thiserror`/`serde_json`
    were missing from `crates/fn64-shell/rs/Cargo.toml` specifically, so it is
    the SHELL build that died with E0432/E0433. Reaching it needs the run to
    get past emit, so this uses FN64_SKIP_EMIT=1 with a receipt-bound
    synthetic emit (the same fixture the emit-reuse tests use), plus the
    `crates/fn64-shell/rs` directory the script symlinks into and cd's to.

    Then -- and only then -- the stubbed failing cargo is the SHELL build's.
    """

    def run_with_failing_shell_build(
        self, root: Path
    ) -> subprocess.CompletedProcess[str]:
        env, paths = install_synthetic_emit(root)
        # Record a receipt against the synthetic emit with the REAL cargo
        # absent from the picture (this subcommand runs no cargo at all), so
        # the later FN64_SKIP_EMIT=1 run passes `measure_emit_receipt verify`.
        recorded = emit_receipt_command(root, env, "--record-emit-receipt")
        self.assertEqual(recorded.returncode, 0, recorded.stderr)

        # `ln -sfn "$EMIT" "$FN64/crates/fn64-shell/rs/recompiled"` and the
        # subsequent `cd` both require this directory to exist.
        rs_dir = Path(env["FN64"]) / "crates" / "fn64-shell" / "rs"
        rs_dir.mkdir(parents=True, exist_ok=True)

        stub_dir = root / "stub-bin"
        stub_dir.mkdir()
        cargo = stub_dir / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            'if [ "$RECOMP_RS_HOST_LOOKUP" = "$EXPECTED_HOST_LOOKUP" ] && '
            '[ "$RECOMP_RS_VIDEO_PROFILE" = "$FN64/crates/fn64-shell/profiles/wm2000_nwxe.rs" ]; then\n'
            "  echo 'shell received both WM2000 build inputs'\n"
            "fi\n"
            "echo 'error[E0433]: failed to resolve: use of undeclared crate `thiserror`' >&2\n"
            "exit 101\n"
        )
        cargo.chmod(0o755)

        run_env = env.copy()
        run_env["EXPECTED_HOST_LOOKUP"] = env["RECOMP_RS_HOST_LOOKUP"]
        run_env["RECOMP_RS_VIDEO_PROFILE"] = str(root / "unrelated inherited profile.rs")
        run_env["PATH"] = f"{stub_dir}:{run_env['PATH']}"
        run_env["FN64_SKIP_EMIT"] = "1"
        return subprocess.run(
            [str(LAUNCHER), "--print-config"],
            cwd=root,
            env=run_env,
            check=False,
            capture_output=True,
            text=True,
        )

    def test_shell_build_binds_wm2000_video_profile_and_preserves_host_lookup(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result = self.run_with_failing_shell_build(Path(temporary))
        self.assertIn("shell received both WM2000 build inputs", result.stdout, result.stderr)

    def test_reaches_the_shell_build(self) -> None:
        """Guard the guard: prove the run got PAST emit to the shell build.

        Without this, a fixture regression that made the run die earlier would
        silently turn the two assertions below into a test of the wrong call
        site -- exactly the defect review caught in this file.
        """
        with tempfile.TemporaryDirectory() as temporary:
            result = self.run_with_failing_shell_build(Path(temporary))
        combined = result.stdout + result.stderr
        self.assertIn("building the shell (rs lane", combined, combined)
        self.assertNotIn("the recompile_rom build FAILED", combined, combined)

    def test_failing_shell_build_fails_the_script(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result = self.run_with_failing_shell_build(Path(temporary))
        self.assertNotEqual(
            result.returncode,
            0,
            "play-wm2000.sh exited 0 despite a failing rs-lane shell build:\n"
            f"stdout={result.stdout}\nstderr={result.stderr}",
        )

    def test_failure_names_the_shell_step_and_points_at_the_lint(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result = self.run_with_failing_shell_build(Path(temporary))
        combined = result.stdout + result.stderr
        self.assertIn(
            "[play-wm2000] FATAL: the rs-lane shell build FAILED", combined, combined
        )
        # The manifest pointer and the lint pointer are the operator's route
        # from this failure to its actual cause.
        self.assertIn("crates/fn64-shell/rs/Cargo.toml", combined, combined)
        self.assertIn("scripts/lint-rs-lane-manifest.py", combined, combined)

    def test_no_shell_binary_is_selected_after_a_failed_shell_build(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            result = self.run_with_failing_shell_build(Path(temporary))
        self.assertNotIn("selected shell:", result.stdout, result.stdout)


class RsLaneManifestMirrorTests(unittest.TestCase):
    """The rs manifest must carry every workspace-manifest dependency.

    This is the invariant whose violation broke the lane. `cargo test` cannot
    catch it -- nothing in the main workspace builds the rs manifest -- so the
    check is asserted here as well as in scripts/lint-rs-lane-manifest.py.
    """

    def test_rs_manifest_mirrors_the_shell_manifest(self) -> None:
        lint = ROOT / "scripts" / "lint-rs-lane-manifest.py"
        result = subprocess.run(
            ["python3", str(lint)], check=False, capture_output=True, text=True
        )
        self.assertEqual(
            result.returncode, 0, result.stdout + result.stderr
        )

    def test_the_mirror_lint_self_test_passes(self) -> None:
        lint = ROOT / "scripts" / "lint-rs-lane-manifest.py"
        result = subprocess.run(
            ["python3", str(lint), "--self-test"],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(
            result.returncode, 0, result.stdout + result.stderr
        )


class MacAppPackageTests(unittest.TestCase):
    @staticmethod
    def build_fixture_shell_and_icon(root: Path, shell: Path) -> Path:
        # A native child observes the bundle identity *after* the launcher's exec.
        fixture = root / "fixture.m"
        fixture.write_text(r'''#import <Foundation/Foundation.h>
int main(int argc, const char **argv) { @autoreleasepool {
    NSArray *args = NSProcessInfo.processInfo.arguments;
    NSUInteger export = [args indexOfObject:@"--export-app-identity"];
    if (export != NSNotFound) {
        NSString *dir = args[export + 1];
        NSDictionary *identity = @{@"display_title": @"Ring & Ropes", @"bundle_name": @"Ring Ropes",
            @"id": [@"a" stringByPaddingToLength:64 withString:@"a" startingAtIndex:0]};
        NSData *json = [NSJSONSerialization dataWithJSONObject:identity options:0 error:NULL];
        NSData *png = [NSData dataWithContentsOfFile:@(getenv("TEST_ICON"))];
        return !([json writeToFile:[dir stringByAppendingPathComponent:@"identity.json"] atomically:YES] &&
                 [png writeToFile:[dir stringByAppendingPathComponent:@"icon.png"] atomically:YES]);
    }
    const char *parallel = getenv("FN64_PARALLEL_RASTER");
    NSDictionary *report = @{@"bundle": NSBundle.mainBundle.bundleIdentifier ?: @"",
        @"argv": args, @"rom": @(getenv("ROM")), @"dd": @(getenv("FN64_ABSENT_N64DD")),
        @"parallel_raster": parallel ? @(parallel) : NSNull.null};
    NSData *json = [NSJSONSerialization dataWithJSONObject:report options:0 error:NULL];
    fwrite(json.bytes, 1, json.length, stdout);
    return 0;
} }
''', encoding="utf-8")
        shell.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["cc", "-fobjc-arc", "-framework", "Foundation", fixture, "-o", shell], check=True)
        def chunk(kind, data):
            return (struct.pack(">I", len(data)) + kind + data
                    + struct.pack(">I", zlib.crc32(kind + data)))
        icon = root / "fixture.png"
        icon.write_bytes(b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", 1024, 1024, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress((b"\0" + b"\xaa\xbb\xcc\xff" * 1024) * 1024))
            + chunk(b"IEND", b""))
        return icon

    def test_packaging_help_does_not_require_game_inputs(self) -> None:
        help_output = subprocess.check_output([LAUNCHER, "--package-app", "--help"], text=True)
        self.assertIn("--package-app OUTPUT_DIRECTORY", help_output)

    @unittest.skipUnless(sys.platform == "darwin", "requires macOS app tooling")
    def test_packaged_game_identity_icon_and_forwarding_survive_relocation(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            env, paths = install_synthetic_emit(root)
            rs = Path(env["FN64"]) / "crates/fn64-shell/rs"
            rs.mkdir(parents=True)
            (rs / "recompiled").symlink_to(paths["emit"], target_is_directory=True)
            shell = Path(env["CARGO_TARGET_DIR"]) / "release/fn64"
            icon = self.build_fixture_shell_and_icon(root, shell)
            env.update({
                "FN64_SKIP_EMIT": "1", "FN64_SKIP_SHELL_BUILD": "1", "TEST_ICON": str(icon),
                "FN64_EXPECT_SHELL_SHA256": hashlib.sha256(shell.read_bytes()).hexdigest(),
            })
            subprocess.run([LAUNCHER, "--record-emit-receipt"], cwd=root, env=env, check=True,
                           capture_output=True)
            command = [LAUNCHER, "--package-app", "Apps with spaces"]
            result = subprocess.run(command, cwd=root, env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            bundle = root / "Apps with spaces/Ring Ropes.app"
            self.assertEqual(Path(result.stdout.splitlines()[-1]), bundle.resolve())
            again = subprocess.run(command, cwd=root, env=env, capture_output=True, text=True)
            self.assertNotEqual(again.returncode, 0)
            self.assertIn("destination already exists", again.stderr)
            destination = root / "Relocated app.app"
            bundle.rename(destination)
            shell.unlink()
            paths["rom"].unlink()
            Path(env["FN64_BOOT_CONTEXT"]).unlink()
            contents = destination / "Contents"
            metadata = plistlib.loads((contents / "Info.plist").read_bytes())
            self.assertEqual(metadata["CFBundleDisplayName"], "Ring & Ropes")
            self.assertEqual(metadata["CFBundleName"], "Ring & Ropes")
            app_id = "org.fn64.game." + "a" * 64
            self.assertEqual(metadata["CFBundleIdentifier"], app_id)
            self.assertEqual(metadata["FN64RawRaster"], "inline")
            output_icons = root / "check.iconset"
            subprocess.run(["iconutil", "-c", "iconset", contents / "Resources" / metadata["CFBundleIconFile"],
                            "-o", output_icons], check=True)
            self.assertEqual(len(list(output_icons.glob("*.png"))), 10)
            # iconutil may re-encode PNG bytes. Normalize both through the same decoder.
            for source, target in [(icon, root / "original.bmp"),
                                   (output_icons / "icon_512x512@2x.png", root / "bundle.bmp")]:
                subprocess.run(["sips", "-s", "format", "bmp", source, "--out", target],
                               check=True, stdout=subprocess.DEVNULL)
            self.assertEqual((root / "original.bmp").read_bytes(), (root / "bundle.bmp").read_bytes())
            subprocess.run(["codesign", "--verify", "--deep", "--strict", destination], check=True)
            app_exe = contents / "MacOS" / metadata["CFBundleExecutable"]
            launch_env = {k: v for k, v in os.environ.items()
                          if k not in ("ROM", "FN64_RENDER", "FN64_BOOT_CONTEXT", "FN64_PARALLEL_RASTER")}
            default = json.loads(subprocess.check_output([app_exe], env=launch_env, cwd="/"))
            self.assertIn("--settings", default["argv"])
            self.assertEqual(default["parallel_raster"], "0")
            override_env = {**launch_env, "FN64_PARALLEL_RASTER": "1"}
            overridden = json.loads(subprocess.check_output([app_exe], env=override_env, cwd="/"))
            self.assertEqual(overridden["parallel_raster"], "1")
            game = json.loads(subprocess.check_output([app_exe, "--settings", "--screenshot-dir",
                                                       "two words"], env=launch_env, cwd="/"))
            self.assertEqual(game["bundle"], app_id)
            self.assertEqual(game["dd"], "1")
            self.assertEqual(game["parallel_raster"], "0")
            rom = Path(game["rom"])
            self.assertEqual(rom.name, paths["rom"].name)
            self.assertEqual(rom.read_bytes(), b"synthetic-rom-v1\n")
            args = game["argv"][1:]
            self.assertEqual(args[:3], ["--render", "wgpu", "--boot-context"])
            self.assertEqual(Path(args[3]).read_text(), SYNTHETIC_BOOT_CONTEXT)
            self.assertEqual(args[4:], ["--settings", "--screenshot-dir", "two words"])
            custom = ["--render=reference", "--boot-context", "/a path", "--hud"]
            game = json.loads(subprocess.check_output([app_exe, *custom], env=launch_env))
            self.assertEqual(game["argv"][1:], custom)

    @unittest.skipUnless(sys.platform == "darwin", "requires macOS app tooling")
    def test_package_macos_game_raw_raster_option_and_overrides(self) -> None:
        packager = ROOT / "scripts/package-macos-game.py"
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            shell = root / "bin/fn64"
            icon = self.build_fixture_shell_and_icon(root, shell)
            rom = root / "game.z64"
            rom.write_bytes(b"synthetic-rom-v1\n")
            boot_context = root / "boot-context.json"
            boot_context.write_text(SYNTHETIC_BOOT_CONTEXT, encoding="utf-8")
            pack_env = {**os.environ, "TEST_ICON": str(icon)}
            launch_env = {k: v for k, v in os.environ.items()
                          if k not in ("ROM", "FN64_RENDER", "FN64_BOOT_CONTEXT", "FN64_PARALLEL_RASTER")}

            def package_into(subdir: str, *extra: str) -> Path:
                out_dir = root / subdir
                result = subprocess.run(
                    [
                        sys.executable, str(packager),
                        "--shell", str(shell),
                        "--expect-shell-sha256", hashlib.sha256(shell.read_bytes()).hexdigest(),
                        "--rom", str(rom),
                        "--boot-context", str(boot_context),
                        "--output-dir", str(out_dir),
                        *extra,
                    ],
                    env=pack_env,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                bundle = Path(result.stdout.splitlines()[-1])
                subprocess.run(["codesign", "--verify", "--deep", "--strict", bundle], check=True)
                return bundle

            # Default packaging omits FN64RawRaster so other titles keep the renderer default.
            default_app = package_into("default")
            default_plist = plistlib.loads((default_app / "Contents/Info.plist").read_bytes())
            self.assertNotIn("FN64RawRaster", default_plist)
            default_exe = default_app / "Contents/MacOS/Launch"
            self.assertIsNone(json.loads(subprocess.check_output([default_exe], env=launch_env))["parallel_raster"])
            self.assertEqual(
                json.loads(subprocess.check_output([default_exe], env={**launch_env, "FN64_PARALLEL_RASTER": "0"}))["parallel_raster"],
                "0",
            )

            # Inline per-bundle mode defaults to FN64_PARALLEL_RASTER=0 and preserves explicit overrides.
            inline_app = package_into("inline", "--raw-raster", "inline")
            inline_plist = plistlib.loads((inline_app / "Contents/Info.plist").read_bytes())
            self.assertEqual(inline_plist["FN64RawRaster"], "inline")
            inline_exe = inline_app / "Contents/MacOS/Launch"
            self.assertEqual(json.loads(subprocess.check_output([inline_exe], env=launch_env))["parallel_raster"], "0")
            self.assertEqual(
                json.loads(subprocess.check_output([inline_exe], env={**launch_env, "FN64_PARALLEL_RASTER": "1"}))["parallel_raster"],
                "1",
            )
            self.assertEqual(
                json.loads(subprocess.check_output([inline_exe], env={**launch_env, "FN64_PARALLEL_RASTER": "0"}))["parallel_raster"],
                "0",
            )

            # Parallel per-bundle mode defaults to FN64_PARALLEL_RASTER=1 and preserves explicit overrides.
            parallel_app = package_into("parallel", "--raw-raster", "parallel")
            parallel_plist = plistlib.loads((parallel_app / "Contents/Info.plist").read_bytes())
            self.assertEqual(parallel_plist["FN64RawRaster"], "parallel")
            parallel_exe = parallel_app / "Contents/MacOS/Launch"
            self.assertEqual(json.loads(subprocess.check_output([parallel_exe], env=launch_env))["parallel_raster"], "1")
            self.assertEqual(
                json.loads(subprocess.check_output([parallel_exe], env={**launch_env, "FN64_PARALLEL_RASTER": "0"}))["parallel_raster"],
                "0",
            )

            # Invalid CLI value fails loudly.
            bad_cli = subprocess.run(
                [
                    sys.executable, str(packager),
                    "--shell", str(shell), "--rom", str(rom), "--boot-context", str(boot_context),
                    "--raw-raster", "bogus", "--output-dir", str(root / "bad-cli"),
                ],
                env=pack_env, capture_output=True, text=True,
            )
            self.assertNotEqual(bad_cli.returncode, 0)

            # Malformed FN64RawRaster in Info.plist fails loudly rather than silently ignoring it.
            for bad_value in ("bogus", "", True, 0):
                plist_path = inline_app / "Contents/Info.plist"
                plist_data = plistlib.loads(plist_path.read_bytes())
                plist_data["FN64RawRaster"] = bad_value
                with plist_path.open("wb") as stream:
                    plistlib.dump(plist_data, stream)
                bad_launch = subprocess.run([inline_exe], env=launch_env, capture_output=True, text=True)
                self.assertNotEqual(bad_launch.returncode, 0, f"expected failure for FN64RawRaster={bad_value!r}")
                self.assertIn("invalid FN64RawRaster", bad_launch.stderr)


if __name__ == "__main__":
    unittest.main()
