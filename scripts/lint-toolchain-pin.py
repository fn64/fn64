#!/usr/bin/env python3
"""rust-toolchain.toml must pin an exact release, and CI must install that same release.

CI installs the compiler with `dtolnay/rust-toolchain@<ref>`; the ref has to equal the
`channel` in rust-toolchain.toml, or CI and a developer checkout compile with different
rustc versions and compiler-dependent goldens (#306) drift. Floating refs
(`@stable`, `@beta`, `@nightly`, `@master`) are rejected.

Usage: lint-toolchain-pin.py [--self-test]
"""
import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
EXACT = re.compile(r"^\d+\.\d+\.\d+$")
USES = re.compile(r"uses:\s*dtolnay/rust-toolchain@(\S+)")


def problems(toolchain_text, workflows):
    out = []
    channel = tomllib.loads(toolchain_text).get("toolchain", {}).get("channel", "")
    if not EXACT.match(channel):
        out.append(f"rust-toolchain.toml channel {channel!r} is not an exact X.Y.Z release")
    seen = 0
    for name, text in workflows.items():
        for ref in USES.findall(text):
            seen += 1
            if ref != channel:
                out.append(f"{name}: dtolnay/rust-toolchain@{ref} does not match pinned {channel}")
    if seen == 0:
        out.append("no dtolnay/rust-toolchain step found in any workflow; lint is out of step with CI")
    return out


def self_test():
    ok = '[toolchain]\nchannel = "1.100.0"\n'
    wf = {"a.yml": "      - uses: dtolnay/rust-toolchain@1.100.0\n"}
    assert problems(ok, wf) == []
    assert problems(ok, {"a.yml": "- uses: dtolnay/rust-toolchain@stable\n"})
    assert problems(ok, {"a.yml": "- uses: dtolnay/rust-toolchain@1.99.0\n"})
    assert problems('[toolchain]\nchannel = "stable"\n', wf)
    assert problems(ok, {"a.yml": "- run: true\n"})
    print("lint-toolchain-pin self-test ok")


def main(argv):
    if argv == ["--self-test"]:
        return self_test()
    workflows = {p.name: p.read_text() for p in sorted((ROOT / ".github" / "workflows").glob("*.yml"))}
    found = problems((ROOT / "rust-toolchain.toml").read_text(), workflows)
    for line in found:
        print(f"lint-toolchain-pin: {line}", file=sys.stderr)
    if not found:
        print("lint-toolchain-pin: clean")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
