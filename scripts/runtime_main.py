"""Run the fetched base's receipt verifier and scope rules in isolation."""
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile


def covered_prefix(train, base, tips, good, rest, ejected_shas) -> int:
    """A re-stack or bisect can change either measured commit, even on a gate cache hit."""
    initial = good
    while good:
        tip = tips[good - 1][1]
        if good != initial:
            train.checkout(base)
        verify = [sys.executable, "-I", "-S", "scripts/runtime_main.py", base, tip]
        check = subprocess.run(verify, cwd=train.wt)
        if not check.returncode and (good == initial or train.gated(tip)):
            # Approval can expire while the smaller prefix gates.
            train.checkpoint()
            train.checkout(base)
            check = subprocess.run([*verify, "--consume"], cwd=train.wt)
            if not check.returncode:
                return good
        if check.returncode not in (0, 1):
            check.check_returncode()
        front = tips[good - 1][0]
        if check.returncode and good == 1:
            train.resolve(front, "ejected", reason=(
                f"missing runtime coverage or approval for {base}..{tip}. "
                "Sync main and screen the final tip again."))
            ejected_shas.append(front["sha"])
            return 0
        rest.insert(0, front)
        good -= 1
    raise RuntimeError("no gated prefix with runtime coverage")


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
