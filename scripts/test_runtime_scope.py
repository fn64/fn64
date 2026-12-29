import unittest

from runtime_scope import affects_execution


class RuntimeScope(unittest.TestCase):
    def test_default_runtime(self):
        for path in ["Cargo.lock", "crates/fn64-ui/src/overlay.rs", "crates/fn64-shell/src/couch_dock.rs", "docs/compat.toml", "new/path", "unknown\nfile",
                     "unknown/tasks/x.md",
                     "scripts/land.sh", "crates/fn64-shell/src/timing.rs",
                     "crates/fn64-ui/build.rs", "crates/fn64-ui/src/new.rs",
                     "crates/fn64-ui/src/scene_hooks.rs", "crates/fn64-ui/src/settings.rs",
                     "crates/fn64-shell/src/overlay.rs", "tools/stage-d/src/main.rs",
                     *(f"crates/fn64-{c}/src/lib.rs" for c in
                       ("abi", "cpu-runtime", "render-ir", "audio", "runtime", "session", "boot-harness"))]:
            self.assertTrue(affects_execution(path), path)

    def test_screen_tests_are_standalone(self):
        self.assertFalse(affects_execution("scripts/test_runtime_fix.py"))
        for path in ("scripts/runtime_run.py", "scripts/test_runtime_fix.sh", "nested/scripts/test_runtime_fix.py"):
            self.assertTrue(affects_execution(path))

    def test_ui_and_prose(self):
        for path in ["README.md", "docs/FAST-LOOP.md",
                     "crates/fn64-ui/src/couch/theme.rs", "crates/fn64-ui/src/input_visualizer.rs"]:
            self.assertFalse(affects_execution(path), path)


if __name__ == "__main__":
    unittest.main()
