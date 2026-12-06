#!/usr/bin/env python3
"""Exercise the whole-ROM cache through its shell entry with a synthetic emitter."""
import fcntl
import hashlib
import json
import mmap
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import unittest


ENTRY = Path(__file__).with_name("native-emit.sh")
DRIVER = '''#!/usr/bin/env python3
from pathlib import Path
import hashlib, os, socket, sys, uuid
out = Path(sys.argv[sys.argv.index("--out") + 1])
log = Path(os.environ["TEST_EMIT_LOG"])
with log.open("a") as f:
    print(out.name, file=f)
if "TEST_EMIT_WAIT" in os.environ:
    with socket.create_connection(("127.0.0.1", int(os.environ["TEST_EMIT_WAIT"])), timeout=10) as conn:
        conn.sendall(b"emitting")
        conn.recv(1)
src = out / "src"
src.mkdir(exist_ok=True)
(out / "Cargo.toml").write_text('[package]\\nname = "fixture"\\n')
(src / "lib.rs").write_text('mod part_000;\\nmod part_001;\\n')
mode = os.environ.get("TEST_EMIT_MODE")
if mode == "fail":
    sys.exit(17)
(src / "part_000.rs").write_text("pub fn first() {}")
if mode != "missing":
    body = uuid.uuid4().hex if mode == "unstable" else os.environ.get("TEST_BODY", "second")
    if "TEST_CONFIG_BODY" in os.environ or "TEST_DIGEST_INPUT" in os.environ:
        source = Path(sys.argv[sys.argv.index("--config") + 1])
        if "--input-snapshot" in sys.argv:
            source = Path(sys.argv[sys.argv.index("--input-snapshot") + 1]) / os.environ.get("TEST_DIGEST_INPUT", "config.toml")
        body = hashlib.sha256(source.read_bytes() if source.is_file() else b"absent").hexdigest()
        if "TEST_READ_BARRIER" in os.environ:
            with socket.create_connection(("127.0.0.1", int(os.environ["TEST_READ_BARRIER"])), timeout=10) as conn:
                conn.sendall(b"read")
                conn.recv(1)
        with log.open("a") as f:
            print(body, file=f)
    (src / "part_001.rs").write_text("pub fn f_" + body + "() {}")
(out / "gap-report.md").write_text("synthetic report")
'''


class NativeEmitTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory(prefix="fn64 emit test ")))
        self.scripts = root / "scripts"
        self.scripts.mkdir()
        self.script = self.scripts / ENTRY.name
        shutil.copy(ENTRY, self.script)
        target = root / "target" / "release"
        target.mkdir(parents=True)
        self.driver = root / "configured target" / "host-triple" / "release" / "recompile_rom"
        self.driver.parent.mkdir(parents=True)
        self.manifest = root / "crates/fn64-cpu-runtime-codegen/Cargo.toml"
        self.manifest.parent.mkdir(parents=True)
        self.manifest.touch()
        self.cargo_artifact = {
            "reason": "compiler-artifact", "manifest_path": str(self.manifest),
            "target": {"name": "recompile_rom", "kind": ["bin"]},
            "executable": str(self.driver),
        }
        for path, content in [
            (target / "recompile_rom", "#!/bin/sh\necho used-stale-driver >&2\nexit 21\n"),
            (self.driver, DRIVER),
            (self.scripts / "cargo", '#!/bin/sh\n'
             'echo "synthetic Cargo diagnostic" >&2\n'
             'printf "%s\\n" "$TEST_CARGO_MESSAGES"\n'),
            (self.scripts / "memory-guard.zsh", '#!/bin/sh\nexec "$@"\n'),
        ]:
            path.write_text(content)
            path.chmod(0o700)
        self.root = root
        self.symbols = root / "symbols.toml"
        self.symbols.write_text("")
        self.config = root / "game.toml"
        self.config.write_text('[input]\nsymbols_file_path="symbols.toml"\n')
        self.rom = root / "game.z64"
        self.rom.write_bytes(b"fixture")
        self.cache = root / "cache"
        self.log = root / "emits"
        self.log.touch()
        self.env = dict(os.environ, FN64_CONFIG=str(self.config), FN64_ROM=str(self.rom),
                        FN64_EMIT_CACHE=str(self.cache), CARGO_TARGET_DIR=str(target.parent),
                        PATH=f"{self.scripts}:{os.environ['PATH']}", TEST_EMIT_LOG=str(self.log),
                        PYTHONDONTWRITEBYTECODE="1",
                        TEST_CARGO_MESSAGES=json.dumps(self.cargo_artifact))
        for name in ["RECOMP_RS_PROFILE", "OOT_CONFIG", "OOT_ROM", "OOT_OUT"]:
            self.env.pop(name, None)

    def invoke(self, *args, ok=True, **env):
        result = subprocess.run([self.script, *args], env=self.env | env,
                                capture_output=True, text=True, timeout=10)
        if ok:
            self.assertEqual(result.returncode, 0, result.stderr)
            return Path(result.stdout.strip())
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        return result.stderr

    def count(self):
        return len(self.log.read_text().splitlines())

    def test_only_the_reported_workspace_binary_can_supply_a_cache_hit(self):
        decoy = self.cargo_artifact | {"manifest_path": str(self.root / "foreign/Cargo.toml")}
        encoded = json.dumps(self.cargo_artifact)
        good = self.invoke(TEST_CARGO_MESSAGES=json.dumps(decoy) + "\n" + encoded)
        self.assertTrue((good / "src/part_001.rs").is_file())
        for messages in [json.dumps(decoy), encoded + "\n" + encoded, ""]:
            error = self.invoke(ok=False, TEST_CARGO_MESSAGES=messages)
            self.assertIn("synthetic Cargo diagnostic", error)
        self.assertEqual(self.count(), 1)

    def test_reported_executable_replacement_during_emit_uses_pinned_driver(self):
        guard = self.scripts / "memory-guard.zsh"
        guard.write_text(
            '#!/bin/sh\nif [ "$1" = cargo ]; then exec "$@"; fi\n'
            'mv "$TEST_DRIVER" "$TEST_DRIVER.original"\n'
            'cp "$TEST_DECOY" "$TEST_DRIVER"\n'
            '"$@"\nstatus=$?\n'
            'mv "$TEST_DRIVER.original" "$TEST_DRIVER"\nexit "$status"\n'
        )
        good = self.invoke(TEST_DRIVER=str(self.driver),
                           TEST_DECOY=str(self.root / "target/release/recompile_rom"))
        self.assertEqual(self.invoke(), good)
        self.assertEqual(self.count(), 1)

    def test_source_aba_cannot_publish_under_the_original_key(self):
        guard = self.scripts / "memory-guard.zsh"
        guard.write_text(
            '#!/bin/sh\nif [ "$1" = cargo ]; then exec "$@"; fi\n'
            'cp -p "$FN64_CONFIG" "$FN64_CONFIG.original"\n'
            'echo "# beta" >> "$FN64_CONFIG"\n'
            '"$@"\nstatus=$?\n'
            'cat "$FN64_CONFIG.original" > "$FN64_CONFIG"\n'
            'touch -r "$FN64_CONFIG.original" "$FN64_CONFIG"\nexit "$status"\n'
        )
        good = self.invoke(TEST_CONFIG_BODY="1")
        self.assertEqual(good, self.invoke(TEST_CONFIG_BODY="1"))
        self.assertIn(hashlib.sha256(self.config.read_bytes()).hexdigest(),
                      (good / "src/part_001.rs").read_text())
        self.assertEqual(self.count(), 2)

    def test_mapped_config_changed_during_read_and_restored_uses_captured_bytes(self):
        original = self.config.read_bytes() + b"# alpha\n"
        self.config.write_bytes(original)
        server = self.enterContext(socket.socket())
        server.bind(("127.0.0.1", 0))
        server.listen()
        server.settimeout(8)
        port = str(server.getsockname()[1])
        with self.config.open("r+b") as file, mmap.mmap(file.fileno(), 0) as view:
            view[:] = original
            view.flush()
            env = self.env | {"TEST_CONFIG_BODY": "1", "TEST_EMIT_WAIT": port, "TEST_READ_BARRIER": port}
            with subprocess.Popen([self.script], env=env, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, text=True) as process:
                with server.accept()[0] as emitting:
                    self.assertEqual(emitting.recv(16), b"emitting")
                    view[:] = original.replace(b"alpha", b"bravo")
                    emitting.sendall(b"x")
                with server.accept()[0] as read:
                    self.assertEqual(read.recv(16), b"read")
                    view[:] = original
                    read.sendall(b"x")
                output, error = process.communicate(timeout=10)
        self.assertEqual(process.returncode, 0, error)
        good = self.invoke(TEST_CONFIG_BODY="1")
        self.assertEqual(Path(output.strip()), good)
        self.assertIn(hashlib.sha256(original).hexdigest(), (good / "src/part_001.rs").read_text())

    def test_transient_implicit_profile_does_not_enter_snapshot(self):
        alias = self.root / "config-alias"
        directory = self.root / "inputs"
        directory.mkdir()
        alias.symlink_to(directory, target_is_directory=True)
        shutil.copy(self.config, directory / "game.toml")
        shutil.copy(self.symbols, directory / "symbols.toml")
        (self.scripts / "memory-guard.zsh").write_text(
            '#!/bin/sh\nif [ "$1" = cargo ]; then exec "$@"; fi\n'
            'echo "[syms]" > "$TEST_PROFILE"\n'
            '"$@"\nstatus=$?\nrm "$TEST_PROFILE"\nexit "$status"\n'
        )
        good = self.invoke(FN64_CONFIG=str(alias / "game.toml"), TEST_PROFILE=str(directory / "profile.toml"),
                           TEST_DIGEST_INPUT="profile.toml")
        self.assertIn(hashlib.sha256(b"absent").hexdigest(), (good / "src/part_001.rs").read_text())

    def test_ancestor_directory_rename_and_restore_uses_captured_symbols(self):
        for name in ["live", "other"]:
            directory = self.root / name / "inputs"
            directory.mkdir(parents=True)
            shutil.copy(self.config, directory / "game.toml")
            (directory / "symbols.toml").write_text("# " + name)
        (self.scripts / "memory-guard.zsh").write_text(
            '#!/bin/sh\nif [ "$1" = cargo ]; then exec "$@"; fi\n'
            'cd "$TEST_ROOT" || exit 1\n'
            'mv live original && mv other live || exit 1\n'
            '"$@"\nstatus=$?\n'
            'mv live other && mv original live || exit 1\nexit "$status"\n'
        )
        good = self.invoke(TEST_ROOT=str(self.root), FN64_CONFIG=str(self.root / "live/inputs/game.toml"),
                           TEST_DIGEST_INPUT="symbols.toml")
        self.assertIn(hashlib.sha256(b"# live").hexdigest(), (good / "src/part_001.rs").read_text())
        self.assertEqual(self.count(), 2)

    def test_missing_and_same_size_modified_shards_are_repaired(self):
        first = self.invoke()
        self.assertEqual(self.invoke(), first)
        self.assertEqual(self.count(), 1)
        (first / "Cargo.lock").write_text("# generated by the crate consumer")
        (first / "target").mkdir()
        self.assertEqual(self.invoke(), first)
        (first / "src/part_001.rs").unlink()
        self.assertTrue(all((first / p).is_file() for p in ["Cargo.toml", "src/lib.rs"]))
        second = self.invoke()
        self.assertNotEqual(first, second)
        shard = second / "src/part_000.rs"
        shard.write_bytes(b"x" * shard.stat().st_size)
        third = self.invoke()
        self.assertNotEqual(second, third)
        self.assertEqual((third / "src/part_000.rs").read_text(), "pub fn first() {}")
        self.assertEqual(self.count(), 3)

    def test_noexec_cache_and_hit_without_a_rom_snapshot_write(self):
        (self.scripts / "memory-guard.zsh").write_text(
            '#!/bin/sh\ncase "$1" in "$FN64_EMIT_CACHE"/*) exit 126;; esac\nexec "$@"\n'
        )
        good = self.invoke()
        (self.root / "sitecustomize.py").write_text(
            "import os, sys\n"
            "def check(event, args):\n"
            "    if event == 'open' and str(args[0]).endswith('/rom.bin') and args[2] & os.O_CREAT:\n"
            "        raise AssertionError('cache hit wrote a ROM snapshot')\n"
            "sys.addaudithook(check)\n"
        )
        self.assertEqual(self.invoke(PYTHONPATH=str(self.root)), good)
        self.assertEqual(self.count(), 1)

    def test_failed_and_partial_generations_never_publish(self):
        for mode in ["fail", "missing"]:
            self.invoke(ok=False, TEST_EMIT_MODE=mode)
            self.assertFalse(list(self.cache.glob("*/current.json")))
        good = self.invoke()
        for mode in ["fail", "missing", "unstable"]:
            self.invoke("--force", ok=False, TEST_EMIT_MODE=mode)
            self.assertEqual(self.invoke(), good)
        self.assertEqual(self.invoke("--force"), good)
        self.assertEqual(self.count(), 7)

    def test_audit_compares_two_fresh_trees_and_retained_good_output(self):
        self.assertIn("independent fresh emits differ",
                      self.invoke("--audit", ok=False, TEST_EMIT_MODE="unstable"))
        self.assertFalse(list(self.cache.glob("*/current.json")))
        good = self.invoke("--audit")
        self.assertEqual(self.count(), 4)
        self.assertIn("differs from the verified cache",
                      self.invoke("--audit", ok=False, TEST_BODY="different"))
        self.assertEqual(self.count(), 6)
        self.assertEqual(self.invoke("--audit"), good)
        self.assertEqual(self.count(), 8)

    def test_effective_symbol_profile_and_rom_path_inputs_change_keys(self):
        first = self.invoke()
        self.symbols.write_text("# changed")
        second = self.invoke()
        self.assertNotEqual(first, second)
        profile = self.root / "profile.toml"
        profile.write_text("implicit")
        third = self.invoke()
        self.assertNotEqual(second, third)
        other = self.root / "alternate profile.toml"
        other.write_text("explicit")
        fourth = self.invoke(RECOMP_RS_PROFILE=str(other))
        self.assertNotEqual(third, fourth)
        other.write_text("explicit changed")
        self.assertNotEqual(self.invoke(RECOMP_RS_PROFILE=str(other)), fourth)
        alternate = self.root / "same-bytes.z64"
        alternate.write_bytes(self.rom.read_bytes())
        self.assertNotEqual(self.invoke(FN64_ROM=str(alternate)), third)
        self.assertEqual(self.count(), 6)

    def test_simultaneous_misses_wait_for_one_complete_publication(self):
        server = self.enterContext(socket.socket())
        server.bind(("127.0.0.1", 0))
        server.listen()
        server.settimeout(8)
        port = str(server.getsockname()[1])
        # Signal after the second process actually encounters the held kernel
        # lock, so releasing the first emitter never depends on timing.
        (self.root / "sitecustomize.py").write_text(
            "import fcntl, os, socket\n"
            "original = fcntl.flock\n"
            "def observed(fd, op):\n"
            "    try: return original(fd, op | fcntl.LOCK_NB)\n"
            "    except BlockingIOError:\n"
            "        with socket.create_connection(('127.0.0.1', int(os.environ['TEST_QUEUED'])), 8) as s:\n"
            "            s.sendall(b'queued')\n"
            "        return original(fd, op)\n"
            "fcntl.flock = observed\n"
        )
        args = [self.script]
        with subprocess.Popen(args, env=self.env | {"TEST_EMIT_WAIT": port},
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as first:
            with server.accept()[0] as emitter:
                self.assertEqual(emitter.recv(16), b"emitting")
                self.assertFalse(list(self.cache.glob("*/current.json")))
                with next(self.cache.glob("*/lock")).open("rb") as held:
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
                waiting = self.env | {"PYTHONPATH": str(self.root), "TEST_QUEUED": port}
                with subprocess.Popen(args, env=waiting, stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE, text=True) as second:
                    try:
                        with server.accept()[0] as observer:
                            self.assertEqual(observer.recv(16), b"queued")
                    finally:
                        emitter.sendall(b"x")
                    first_out, first_err = first.communicate(timeout=10)
                    second_out, second_err = second.communicate(timeout=10)
                    self.assertEqual(first.returncode, 0, first_err)
                    self.assertEqual(second.returncode, 0, second_err)
                    self.assertEqual(first_out, second_out)
                    self.assertEqual(self.count(), 1)


if __name__ == "__main__":
    unittest.main()
