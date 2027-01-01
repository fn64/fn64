#!/usr/bin/env python3
"""Print the commands .github/workflows/ci.yml runs, for scripts/local-gate.sh.

The local gate derives its checks from ci.yml instead of keeping a second list,
so a check added to CI is run locally by construction. Output is one shell
command per line, in gate order:

  python   `python3 ...` checks from docs, scripts and fixtures
  deny     `uses: EmbarkStudios/cargo-deny-action` -> `cargo deny check`
  clippy   `cargo clippy ...` steps of the lint job
  test     workspace nextest, standalone tool tests and the hardware suite
  flagship private play scenes, including fast train gates on engine paths
  desktop  `cargo build|nextest ...` steps of desktop-platforms (the macOS leg)
  full     any step whose line above is `# local-gate: full-only` (slow Metal suites,
           the merge train's self-test): skipped by `local-gate.sh --fast`
  light    any step whose line above is `# local-gate: light`: a Python check that starts no
           cargo. local-gate.sh runs these one after another in a background stream
           (scripts/gate-light.py) while the cargo steps run; the stream puts failing cargo,
           rustc, rustup and sccache stubs first on PATH, so a light step that starts a build
           fails loudly. `light` plus `full-only` is family `lightfull`.

Unknown step shapes fail loudly: a `run:` that is a block scalar, a `run:` that
is not a recognised family, or a `uses:` that is neither ignored nor mapped.
Linux-only package installs (`sudo apt-get`) are skipped.

Usage: pipeline-ci-steps.py [--skip FAMILY]... [--only FAMILY]... [--with-family] [--self-test]
  --with-family  print `family<TAB>command`, for scripts/local-gate.sh affected-crates scoping
"""
import re
import sys
from pathlib import Path

CI = Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml"
ORDER = ["python", "deny", "clippy", "test", "flagship", "desktop", "full", "light", "lightfull"]
# Placement the fast gate depends on: the generated-docs map check stays in every gate (two
# lanes can break it together), and the slow fixture reruns stay on full gates only.
REQUIRED = [
    ("flagship", "python3 scripts/flagship-card.py"),
    ("light", "python3 scripts/land-train.py --check-map"),
    ("test", "cargo nextest run --workspace"),
    ("test", "cargo nextest run --locked --manifest-path tools/stage-d/Cargo.toml"),
    ("test", "cargo nextest run --locked --manifest-path tools/motion-metal/Cargo.toml"),
    ("lightfull", "python3 scripts/test-gate-self-test-timings.py"),
]
OPTIONAL = {"flagship", "full", "light", "lightfull"}
JOB_FAMILY = {
    "docs": "python", "scripts": "python", "fixtures": "python", "tools": "test",
    "lint": "clippy", "test": "test", "desktop-platforms": "desktop",
}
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
    "clippy": ("cargo clippy ", "scripts/check-tool-workspaces.sh"),
    "test": ("cargo nextest ", "python3 scripts/hardware-suite.py "),
    "desktop": ("cargo nextest ", "cargo build "),
}
FULL_ONLY_MARK = "# local-gate: full-only"
LIGHT_MARK = "# local-gate: light"


def steps(text):
    """Yield (job, kind, value) for each `- run:` / `- uses:` step in jobs:."""
    job = None
    in_jobs = False
    pending_block = None
    full_only = False
    light = False
    for n, line in enumerate(text.splitlines(), 1):
        if line.strip() == FULL_ONLY_MARK:
            full_only = True
            continue
        if line.strip() == LIGHT_MARK:
            light = True
            continue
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
            yield job, kind, value, full_only, light
            full_only = light = False


def commands(text):
    out = {k: [] for k in ORDER}
    for job, kind, value, full_only, light in steps(text):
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
        if job == "test" and value == 'python3 scripts/ci-feature-lanes.py workspace --shard ${{ matrix.shard }}':
            out["test"].append("cargo nextest run --workspace")
            continue
        if family == "test" and value == "python3 scripts/flagship-card.py":
            out["flagship"].append(value)
            continue
        if not value.startswith(RUN_PREFIX[family]):
            raise SystemExit(f"ci.yml: unrecognised `run: {value}` in job {job!r}; teach pipeline-ci-steps.py")
        if light:
            if family != "python":
                raise SystemExit(f"ci.yml: `# local-gate: light` on `{value}` in job {job!r}; only python steps can be light")
            out["lightfull" if full_only else "light"].append(value)
        else:
            out["full" if full_only else family].append(value)
    for fam in ORDER:
        if fam not in OPTIONAL and not out[fam]:
            raise SystemExit(f"ci.yml yielded no {fam!r} commands; parser out of step with the workflow")
    return out


def self_test():
    sample = (
        "jobs:\n  docs:\n    steps:\n      - uses: actions/checkout@v7\n"
        "      - run: sudo apt-get install -y x\n      - run: python3 scripts/a.py --self-test\n"
        "      # local-gate: full-only\n      - run: python3 scripts/slow.py --self-test\n"
        "      - uses: EmbarkStudios/cargo-deny-action@v2\n"
        "  lint:\n    steps:\n      - run: cargo clippy --workspace\n"
        "  test:\n    steps:\n      - run: cargo nextest run --workspace\n"
        "  desktop-platforms:\n    steps:\n      - run: cargo nextest run -p x -E 'a | b'\n"
        "      # local-gate: full-only\n      - run: cargo nextest run -p slow\n"
        "      - run: cargo build -p x\n"
    )
    got = commands(sample)
    assert got["full"] == ["python3 scripts/slow.py --self-test", "cargo nextest run -p slow"], got
    assert got["desktop"][-1] == "cargo build -p x", got
    assert got["python"] == ["python3 scripts/a.py --self-test"], got
    assert got["deny"] == ["cargo deny check"], got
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
    two = sample.replace("      - run: python3 scripts/a.py --self-test\n", "      - run: python3 scripts/a.py --self-test\n      # local-gate: light\n      - run: python3 scripts/b.py\n")
    got = commands(two)
    assert got["light"] == ["python3 scripts/b.py"] and got["python"] == ["python3 scripts/a.py --self-test"], got
    got = commands(two.replace("      # local-gate: full-only\n      - run: python3 scripts/slow.py", "      # local-gate: light\n      # local-gate: full-only\n      - run: python3 scripts/slow.py"))
    assert got["lightfull"] == ["python3 scripts/slow.py --self-test"] and got["full"] == ["cargo nextest run -p slow"], got
    try:
        commands(two.replace("      - run: cargo clippy --workspace", "      # local-gate: light\n      - run: cargo clippy --workspace"))
    except SystemExit:
        pass
    else:
        raise AssertionError("a cargo step was accepted as light")
    workflow = CI.read_text()
    real = commands(workflow)
    partitions = re.findall(r"^        shard: \[(.*)\]$", workflow, re.M)
    assert len(partitions) == 1, partitions
    shards = partitions[0].split(", ")
    assert shards == [f"{i + 1}/{len(shards)}" for i in range(len(shards))], shards
    assert not any("land-train.py --self-test" in c for group in real.values() for c in group), real
    for family, command in REQUIRED:
        assert command in real[family], f"ci.yml: {command!r} must be a {family} step"
    print("pipeline-ci-steps self-test ok")


def main(argv):
    if "--self-test" in argv:
        return self_test()
    skip = {argv[i + 1] for i, a in enumerate(argv) if a == "--skip"}
    only = {argv[i + 1] for i, a in enumerate(argv) if a == "--only"}
    cmds = commands(CI.read_text())
    for fam in ORDER:
        if fam not in skip and (not only or fam in only):
            for cmd in cmds[fam]:
                print(f"{fam}	{cmd}" if "--with-family" in argv else cmd)


if __name__ == "__main__":
    main(sys.argv[1:])
