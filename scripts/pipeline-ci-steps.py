#!/usr/bin/env python3
"""Print the commands .github/workflows/ci.yml runs, for scripts/local-gate.sh.

The local gate derives its checks from ci.yml instead of keeping a second list,
so a check added to CI is run locally by construction. Output is one shell
command per line, in gate order:

  python   `python3 ...` steps of the docs job (cheap lints: fail fast first)
  deny     `uses: EmbarkStudios/cargo-deny-action` -> `cargo deny check`
  clippy   `cargo clippy ...` steps of the lint job
  test     `cargo nextest run --workspace` of the test job
  desktop  `cargo nextest ...` steps of desktop-platforms (the macOS leg)

Unknown step shapes fail loudly: a `run:` that is a block scalar, a `run:` that
is not a recognised family, or a `uses:` that is neither ignored nor mapped.
Linux-only package installs (`sudo apt-get`) are skipped.

Usage: pipeline-ci-steps.py [--skip test] [--self-test]
"""
import re
import sys
from pathlib import Path

CI = Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml"
ORDER = ["python", "deny", "clippy", "test", "desktop"]
JOB_FAMILY = {"docs": "python", "lint": "clippy", "test": "test", "desktop-platforms": "desktop"}
USES_MAPPED = {"EmbarkStudios/cargo-deny-action": ("deny", "cargo deny check")}
USES_IGNORED = (
    "actions/",
    "dtolnay/rust-toolchain",
    "rui314/setup-mold",
    "Swatinem/rust-cache",
    "taiki-e/install-action",
)
RUN_PREFIX = {
    "python": "python3 ",
    "clippy": "cargo clippy ",
    "test": "cargo nextest ",
    "desktop": "cargo nextest ",
}


def steps(text):
    """Yield (job, kind, value) for each `- run:` / `- uses:` step in jobs:."""
    job = None
    in_jobs = False
    pending_block = None
    for n, line in enumerate(text.splitlines(), 1):
        if re.match(r"^jobs:\s*$", line):
            in_jobs = True
            continue
        if not in_jobs:
            continue
        if re.match(r"^\S", line):
            in_jobs = False
            continue
        m = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
        if m:
            job = m.group(1)
            continue
        m = re.match(r"^      - (run|uses):\s*(.*?)\s*$", line)
        if m and job:
            kind, value = m.groups()
            if kind == "run" and value in ("|", ">", "|-", ">-"):
                raise SystemExit(f"ci.yml:{n}: block-scalar run in job {job!r}; teach pipeline-ci-steps.py")
            yield job, kind, value


def commands(text):
    out = {k: [] for k in ORDER}
    for job, kind, value in steps(text):
        family = JOB_FAMILY.get(job)
        if kind == "uses":
            action = value.split("@")[0]
            if action in USES_MAPPED:
                fam, cmd = USES_MAPPED[action]
                out[fam].append(cmd)
            elif not action.startswith(USES_IGNORED):
                raise SystemExit(f"ci.yml: unmapped `uses: {value}` in job {job!r}; map or ignore it in pipeline-ci-steps.py")
            continue
        if value.startswith("sudo apt-get"):
            continue
        if family is None:
            continue
        if not value.startswith(RUN_PREFIX[family]):
            raise SystemExit(f"ci.yml: unrecognised `run: {value}` in job {job!r}; teach pipeline-ci-steps.py")
        out[family].append(value)
    for fam in ORDER:
        if not out[fam]:
            raise SystemExit(f"ci.yml yielded no {fam!r} commands; parser out of step with the workflow")
    return out


def self_test():
    sample = (
        "jobs:\n  docs:\n    steps:\n      - uses: actions/checkout@v7\n"
        "      - run: sudo apt-get install -y x\n      - run: python3 scripts/a.py --self-test\n"
        "      - uses: EmbarkStudios/cargo-deny-action@v2\n"
        "  lint:\n    steps:\n      - run: cargo clippy --workspace\n"
        "  test:\n    steps:\n      - run: cargo nextest run --workspace\n"
        "  desktop-platforms:\n    steps:\n      - run: cargo nextest run -p x -E 'a | b'\n"
    )
    got = commands(sample)
    assert got["python"] == ["python3 scripts/a.py --self-test"], got
    assert got["deny"] == ["cargo deny check"], got
    assert got["desktop"] == ["cargo nextest run -p x -E 'a | b'"], got
    for what, bad in (
        ("unrecognised run", sample.replace("cargo clippy", "make lint")),
        ("unmapped uses", sample.replace("actions/checkout@v7", "evil/thing@v1")),
        ("block scalar", sample.replace("- run: cargo clippy --workspace", "- run: |")),
    ):
        try:
            commands(bad)
        except SystemExit:
            continue
        raise AssertionError(f"{what} was accepted")
    print("pipeline-ci-steps self-test ok")


def main(argv):
    if "--self-test" in argv:
        return self_test()
    skip = set()
    if "--skip" in argv:
        skip.add(argv[argv.index("--skip") + 1])
    cmds = commands(CI.read_text())
    for fam in ORDER:
        if fam not in skip:
            print("\n".join(cmds[fam]))


if __name__ == "__main__":
    main(sys.argv[1:])
