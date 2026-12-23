"""Run the fetched base's receipt verifier and scope rules in isolation."""
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile


def main() -> int:
    base = subprocess.check_output(
        ["git", "rev-parse", "--verify", "--end-of-options", sys.argv[1] + "^{commit}"],
        text=True).strip()
    with tempfile.TemporaryDirectory() as directory:
        for name in ("runtime_receipt.py", "runtime_scope.py"):
            data = subprocess.check_output(["git", "show", f"{base}:scripts/{name}"])
            Path(directory, name).write_bytes(data)
        # Neither the checkout, PYTHONPATH nor its bytecode cache supplies verifier code.
        sys.path.insert(0, directory)
        sys.argv[1] = base
        runpy.run_module("runtime_receipt", run_name="__main__")
    return 0


if __name__ == "__main__":
    sys.exit(main())
