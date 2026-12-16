#!/usr/bin/env python3
"""lint-docs -- catch the doc-drift class AGENTS.md's "mechanism over patch" wants.

Docs here are load-bearing: agents follow them to spec. So a doc that points at
a file that doesn't exist, or names a crate that isn't real, is a live bug that
sends the next session down a wrong path. On 2026-07-17 all five checks below
were failing at once -- AGENTS.md read-order item 3 pointed at a
`docs/ABI-SURFACE.md` that never existed, DECOUPLING told agents to build a
crate the project deliberately doesn't have, COMPLETENESS asserted an ABI
family was ABSENT while the code implemented it, and README described 5 of 11
crates. Each was found by a human asking the right question. That doesn't scale;
this does.

Usage: scripts/lint-docs.py [--verbose]   (exit 0 clean, 1 on any error)

ponytail: five greps and a file-exists check, no schema, no deps. If this ever
needs a real graph model, the answer is `keel` (github.com/jer/keel), not a
bigger script.
"""
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VERBOSE = "--verbose" in sys.argv
errors: list[str] = []
warnings: list[str] = []
checked = 0


def check_generated_validators() -> None:
    validator = ROOT / "tools/check_unsupported_event_sites.py"
    result = subprocess.run(
        [sys.executable, str(validator)], cwd=ROOT, capture_output=True, text=True
    )
    if result.returncode != 0:
        fail("docs/unsupported-event-sites.json", result.stderr.strip() or result.stdout.strip())


# --- 1b. the generated runtime-knob registry must not drift -----------------
# scripts/knob-registry.py owns docs/RUNTIME-KNOBS.md the same way
# tools/check_unsupported_event_sites.py owns its JSON: run in check mode
# (no --write) here so an ordinary doc-lint invocation catches a stale table,
# an unclassified FN64_* name, or a knobs.toml entry for a name that no
# longer exists in code.
def check_knob_registry() -> None:
    result = subprocess.run(
        [sys.executable, str(ROOT / "scripts/knob-registry.py")],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "checker failed silently"
        fail("docs/RUNTIME-KNOBS.md", detail)
    elif VERBOSE:
        print("  runtime knob registry and generated table agree")


def fail(where: str, msg: str) -> None:
    errors.append(f"{where}: {msg}")


def warn(where: str, msg: str) -> None:
    """A finding that is about FORM, not a broken claim -- reported, not gating.

    check_stale_deferrals separates "this deferral is factually wrong" (fail)
    from "this deferral is shaped so it will rot silently" (warn). Conflating
    them produces noise on prose that is currently correct, which is how a
    linter teaches people to ignore it."""
    warnings.append(f"{where}: {msg}")


def ignored(ref: str) -> bool:
    """True if .gitignore covers this path -- ask git, don't reimplement it."""
    return subprocess.run(
        ["git", "check-ignore", "-q", ref], cwd=ROOT, capture_output=True
    ).returncode == 0


def ignored_many(refs: set[str]) -> set[str]:
    """The subset of `refs` that .gitignore covers: one git call instead of one per ref
    (2000+ doc references made `ignored` alone about 22 s of the run)."""
    # `git check-ignore` is fatal for a path beyond a symlink (a migrated worktree's `target`),
    # and one fatal path aborts the whole batch; `ignored()` answers False for such a path, so
    # keep them out of the batch to give the same answer.
    refs = {r for r in refs if not any((ROOT / parent).is_symlink() for parent in Path(r).parents if str(parent) != ".")}
    if not refs:
        return set()
    out = subprocess.run(
        ["git", "check-ignore", "--stdin", "-z"], cwd=ROOT, capture_output=True,
        input="\0".join(sorted(refs)).encode() + b"\0",
    )
    return {p.decode() for p in out.stdout.split(b"\0") if p}


def _tracked_md(root: Path) -> list[Path]:
    """Every tracked markdown file under `root`.

    Split out of docs() so the anchor/citation checks below can run against a
    temp directory in scripts/test-lint-docs-anchors.py. A directory that is
    not a git repo (the test fixtures) falls back to a plain glob."""
    out = subprocess.run(
        ["git", "ls-files", "*.md"], cwd=root, capture_output=True, text=True
    )
    if out.returncode != 0 or not out.stdout.split():
        return sorted(p for p in root.rglob("*.md") if p.is_file())
    return [root / p for p in out.stdout.split()]


def docs() -> list[Path]:
    """Every tracked markdown file (untracked scratch and vendored trees are noise)."""
    return _tracked_md(ROOT)


def superseded(text: str) -> bool:
    """True if a doc marks ITSELF not-yet-live or no-longer-live up top.

    A superseded design record documents the paths and env vars it PROPOSED
    or REJECTED, which by definition need not exist in code -- the drift
    rules ("a named file/var that isn't real is a silent no-op instruction")
    are about live, actionable docs, not history. The opt-out is a
    `> **SUPERSEDED` banner in the first few lines -- the doc's OWN status,
    not a doc that merely mentions the word elsewhere.

    A STAGED RUNBOOK is the same case pointing forward instead of back. The
    VPW2 bring-up runbook names `examples/vpw2-block-boot` and
    `FN64_DISCOVER_NA2J_ROM` because step 4 is where you create them; it says
    "**Nothing here has been executed.**" in its header. Those names are the
    instruction, not drift, and the drift rule would push toward deleting the
    very steps the runbook exists to record. Widened to the first 10 lines so
    a title plus a paragraph of framing still reaches the banner."""
    head = text.splitlines()[:10]
    return any("**SUPERSEDED" in line or "**Nothing here has been executed" in line
               for line in head)


# --- 1. every repo-relative path a doc names must exist -----------------------
# Both shapes occur: `docs/X.md` in backticks (the common one) and bare
# docs/X.md. The leading class must therefore ALLOW a backtick and only reject
# a preceding path char -- an earlier version excluded backticks and so matched
# 4 refs instead of 24, passing green while blind. Regression-tested below.
REF = re.compile(r"(?:^|[^\w/.-])((?:docs|crates|scripts|examples)/[\w./-]+)")
# A bare `=======` is a setext heading underline, so only the three
# unambiguous diff3 markers count.
CONFLICT_MARKER = re.compile(r"^(?:<{7}|\|{7}|>{7})(?: |$)")
# Trailing punctuation bleeds into the match; strip it before testing.
TRAIL = ".,;:)]}'\""


def check_conflict_markers() -> None:
    """A merge that kept a conflict marker lands as prose nobody wrote."""
    for doc in docs():
        rel = doc.relative_to(ROOT)
        for lineno, line in enumerate(doc.read_text().splitlines(), 1):
            if CONFLICT_MARKER.match(line):
                fail(f"{rel}:{lineno}", f"merge conflict marker: {line[:40]}")


def check_refs() -> None:
    global checked
    candidates: list[tuple[Path, int, str]] = []
    for doc in docs():
        text = doc.read_text()
        if superseded(text):
            continue
        for lineno, line in enumerate(text.splitlines(), 1):
            # The generated workflow dashboard deliberately reserves exact
            # destination paths before a writer creates them. Its source
            # manifest separately enforces bounded repo-relative paths and the
            # dashboard checker rejects malformed state. Treat only that
            # machine-owned table row as a reservation, not a live file claim.
            if doc.name == "RT64-PORT-DASHBOARD.md" and line.startswith("| writable paths |"):
                continue
            # A path inside ANOTHER repository is that repo's, not ours.
            # n64recomp-comparison.md:493 lists ~/Code/aki-recomp's own
            # README/AGENTS/docs -- naming them is the comparison's whole
            # point, and they can never exist here (aki-recomp is GPL-3.0 and
            # deliberately absent).
            # RT64-SHADER-ARTIFACTS.md cites files inside the separately pinned
            # DirectXShaderCompiler source tree.  Its exact source audit owns
            # those paths; treating `docs/...` there as fn64-local would make
            # the ordinary documentation gate reject an honest upstream
            # citation after the generated report becomes tracked.
            if "aki-recomp" in line or "~/Code/" in line or "DirectXShaderCompiler" in line:
                continue
            for raw in REF.findall(line):
                ref = raw.rstrip(TRAIL)
                # Illustrative globs/wildcards aren't claims about one file.
                # REF's character class stops at `*`, so `shard*/` arrives here
                # already truncated to `shard` -- check the ORIGINAL line for a
                # wildcard immediately after the match, or the glob loses its
                # own exemption and gets reported as a missing file.
                after = line[line.index(raw) + len(raw):]
                if "*" in ref or ref.endswith("/") or after[:1] == "*":
                    continue
                candidates.append((doc, lineno, ref))
    # Build artifacts (target/, recompiled/) exist only after a build and are
    # gitignored; a doc naming one is telling you to delete or inspect it, not
    # claiming it's checked in.
    skip = ignored_many({ref for _, _, ref in candidates})
    for doc, lineno, ref in candidates:
        if ref in skip:
            continue
        checked += 1
        if not (ROOT / ref).exists():
            rel = doc.relative_to(ROOT)
            fail(f"{rel}:{lineno}", f"references {ref} which does not exist")


# --- 2. every workspace member appears in README's crate table ---------------
def check_readme_crates() -> None:
    manifest = (ROOT / "Cargo.toml").read_text()
    members_block = re.search(r"^members = \[([^]]*)\]", manifest, re.MULTILINE)
    if members_block is None:
        fail("Cargo.toml", "workspace members list not found")
        return
    members = re.findall(r"fn64-[\w-]+", members_block[1])
    readme = (ROOT / "README.md").read_text()
    for crate in members:
        if crate not in readme:
            fail("README.md", f"workspace member {crate} is not mentioned")


# --- 3. every documented env var exists in code ------------------------------
# A doc naming a var the code never reads is an instruction that silently no-ops.
# Env vars owned by the extracted game harnesses (recomps/wm2000), verified
# present there at extraction time. See check_env_vars for why this list
# exists rather than a live scan.
GAME_HARNESS_ENV = {
    "FN64_AUDIO_VALIDATION_SKIP_GRAPHICS",
    "FN64_BLOCK_CONTINUE_AFTER_OVERLAY",
    "FN64_BLOCK_DEVICE_TRACE",
    "FN64_BLOCK_EXPECT_GUEST_INSTRUCTIONS",
    "FN64_BLOCK_HOST_TRACE",
    "FN64_BLOCK_INSTRUCTION_BUDGET",
    "FN64_BLOCK_MIN_GUEST_INSTRUCTIONS",
    "FN64_BLOCK_PC_TRACE",
    "FN64_BLOCK_PROGRESS_ONLY",
    "FN64_BLOCK_WATCHDOG",
    "FN64_DENSE_MANIFEST_ONLY",
    "FN64_DYNAMIC_WITHHOLD_CANONICAL_ENTRY",
    "FN64_FRAME_PACE_MS",
    "FN64_PRESENT_MODE",
    "FN64_PROFILE_AOT_BANKS",
    "FN64_PROFILE_AOT_RECENT",
    "FN64_PROFILE_BUILD",
    "FN64_PROFILE_HOST_RECENT",
    "FN64_PROFILE_STOP_AT_GENERATION",
    "FN64_PROFILE_STOP_AT_PC",
    "FN64_RENDER_DUMP_DIR",
    "FN64_RS_EXECUTION",
    "FN64_RT64_SETTINGS_FILE",
    "FN64_SHELL_EXIT_AFTER_PRESENTS",
    "FN64_SHELL_HEADLESS_FRAMES",
    "FN64_SHELL_HEADLESS_QUIET",
    "FN64_SHELL_SPIKE_MS",
    "FN64_WM2000_FRONTIER_BIN",
    "FN64_WM_AOT_BINARY",
    "FN64_WM_DYNAMIC_BINARY",
    "FN64_WM_PAIR_CARGO_CACHE_ROOT",
    "FN64_WM_PAIR_CARGO_CACHE_SEED",
    "FN64_WM_PAIR_RECEIPT",
    "OOT_ASPMAIN",
    "OOT_MAX_STEPS",
    "OOT_PERF_NO_CAPTURE",
    "OOT_RENDER_DUMP_START",
    "OOT_SCRIPT_INTERACTIVE",
    "OOT_STATE_TRACE",
    "OOT_STOP_ON_FRAME",
    "OOT_TRACE",
}

ENV = re.compile(r"\b((?:FN64|OOT|RECOMP)_[A-Z0-9_]+)\b")


def check_env_vars() -> None:
    src = subprocess.run(
        [
            "rg",
            "-o",
            "--no-filename",
            "--glob",
            "*.rs",
            "--glob",
            "*.sh",
            "--glob",
            "*.zsh",
            "--glob",
            "*.toml",
            "--glob",
            "*.c",
            "--glob",
            "*.cc",
            "--glob",
            "*.cpp",
            "--glob",
            "*.cxx",
            "--glob",
            "*.h",
            "--glob",
            "*.hpp",
            "--glob",
            # Python tooling reads env vars too; without this a doc could never
            # cite a variable that only a script in scripts/ consumes.
            "*.py",
            r"(FN64|OOT|RECOMP)_[A-Z0-9_]+",
            ".",
        ],
        cwd=ROOT, capture_output=True, text=True,
    ).stdout
    live = set(src.split())
    # The game harnesses were extracted to their own repository, but fn64's docs
    # still cite the variables those harnesses consume -- and correctly so: the
    # variables are real, they just are not in this tree any more. Scanning the
    # extracted repo when it is present keeps the drift rule honest instead of
    # flagging 61 live variables as absent.
    #
    # `FN64_SHARD_ROOT` points at the game packages (see fn64-release-harness's
    # build.rs). Unset or missing, this is a no-op: an absent game repo simply
    # means those citations cannot be checked, not that they are wrong.
    shard_root = os.environ.get("FN64_SHARD_ROOT")
    if shard_root:
        game_repo = Path(shard_root).parent
        if game_repo.is_dir():
            live |= set(subprocess.run(
                ["grep", "-rhoE", r"(FN64|OOT|RECOMP)_[A-Z0-9_]+", str(game_repo)],
                capture_output=True, text=True,
            ).stdout.split())
    # Variables OWNED by the extracted game harnesses. The scan above only
    # helps when a game checkout happens to be present, which it is not on CI
    # or in a plain clone -- so without this list the drift rule fails for
    # everyone but the one developer who has the repo beside fn64.
    #
    # These are still real and still documented here on purpose: fn64's design
    # and status docs describe how the harnesses drive the runtime. The check
    # this file exists to make -- "a documented variable is not a silent
    # no-op" -- is satisfied by the harness that reads them, which lives in
    # recomps/wm2000. Anything NOT on this list must still exist in fn64.
    live |= GAME_HARNESS_ENV
    for doc in docs():
        text = doc.read_text()
        if superseded(text):
            continue
        for lineno, line in enumerate(text.splitlines(), 1):
            low = line.lower()
            # A doc ASSERTING A VAR'S ABSENCE is the drift rule's ally, not its
            # target. runtime-parity-gap.md:262 says FN64_SAVE/FN64_SRAM/...
            # "have zero hits repo-wide" -- that is the measurement, and
            # demanding the names exist would invert the claim.
            if any(k in low for k in ("zero hits", "no environment override",
                                      "appears nowhere", "nothing grades",
                                      "does not exist", "no such")):
                continue
            for var in ENV.findall(line):
                # RECOMP_FUNC is a generated-C symbol prefix, not an env var.
                if var == "RECOMP_FUNC":
                    continue
                # A PREFIX or PLACEHOLDER names a family, not a variable:
                # `FN64_PROFILE_*`, `FN64_PROFILE_<SUBSYSTEM>`, and the
                # `FN64_X=${FN64_X:-<unset>}` shell idiom are all describing a
                # shape. Only a bare, fully-spelled name is a live instruction
                # a reader could paste and have silently no-op.
                rest = line[line.index(var) + len(var):]
                if rest[:1] in ("*", "<") or var in ("FN64_X",):
                    continue
                if var not in live:
                    rel = doc.relative_to(ROOT)
                    fail(f"{rel}:{lineno}", f"documents {var}, which appears nowhere in code")


# --- 3b. closed roadmap items stay short -------------------------------------
# A finished item's detail belongs in git, not in the doc every session reads.
# This check exists because prose did not work: the policy is stated IN
# ROADMAP.md, and the session that wrote it then filed two 15-line completion
# records within the hour. An invariant enforced by review is a bug with a
# delay timer (AGENTS.md), so it is enforced here instead.
CLOSED_ITEM_MAX_LINES = 4


def _scan_closed_items(lines: list[str]) -> None:
    start, label = None, ""
    for i, line in enumerate(lines):
        # An item ends at the next item, or at the next top-level block.
        if start is not None and (line.startswith("- [") or (line and not line[0].isspace())):
            if i - start > CLOSED_ITEM_MAX_LINES:
                fail(
                    f"docs/ROADMAP.md:{start + 1}",
                    f"closed item {label!r} is {i - start} lines (max {CLOSED_ITEM_MAX_LINES}) -- "
                    f"summarize it; the detail is in git",
                )
            start = None
        if line.startswith("- [x]"):
            start, label = i, line[5:47].strip(" *")


def check_closed_roadmap_items() -> None:
    roadmap = ROOT / "docs/ROADMAP.md"
    if roadmap.exists():
        _scan_closed_items(roadmap.read_text().splitlines())


# --- 3c. a doc asserting a hash must have a test that checks it ---------------
# A SHA in a doc claims a REPRODUCIBLE fact ("these two lanes render
# byte-identically at swap 499"). Verified once by hand and never again, it is
# decorative: it cannot fail, so it cannot warn. All 5 hashes in docs/ were
# unbacked when this check was written (ROADMAP V1) -- including the framebuffer
# SHA that is fn64's central c/rs lane-parity claim.
#
# ponytail: a hash is either load-bearing (then a test owns it) or prose (then
# do not write it as evidence). This check forces that choice.
HASH = re.compile(r"\b[0-9a-f]{40,64}\b")


def check_doc_hashes_are_tested() -> None:
    src = subprocess.run(
        ["git", "grep", "-hoE", r"[0-9a-f]{40,64}", "--", "*.rs", "*.sh", "*.py", "*/CMakeLists.txt"],
        cwd=ROOT, capture_output=True, text=True,
    ).stdout
    tested = set(src.split())
    for doc in docs():
        for lineno, line in enumerate(doc.read_text().splitlines(), 1):
            low = line.lower()
            # A COMMIT PIN is provenance ("checked against CEN64 at e0641c8"),
            # not a reproducible measurement -- it is exactly the clean-room
            # citation AGENTS.md requires, and no test should own it. Only
            # CONTENT hashes (a framebuffer SHA, a golden digest) assert a fact
            # a test can re-check. Distinguish by context, not by the hash.
            if any(k in low for k in ("commit", "github.com", "pinned", "tree/", "blob/")):
                continue
            # A ROM/capture IDENTITY is provenance too. `normalized_rom_sha256`
            # names WHICH cartridge image a run used -- the discriminator that
            # caught No Mercy's boot context binding fc561fce…, a different ROM.
            # The file is deliberately not in the repository, so no test can
            # re-derive it; demanding one would push these toward deletion and
            # lose the identity that makes a filed capture auditable.
            if any(k in low for k in ("rom_sha256", "rom `", "sha256  ", "cart ")):
                continue
            # An explicitly-unverified claim is honest prose, not a false gate.
            if "not tested" in low or "no test" in low:
                continue
            for h in HASH.findall(line):
                if h in tested:
                    continue
                rel = doc.relative_to(ROOT)
                fail(
                    f"{rel}:{lineno}",
                    f"asserts content hash {h[:12]}… that no test checks -- either gate it "
                    f"or stop citing it as evidence",
                )


# --- 4. COMPLETENESS's generated ABI inventory must match live code ----------
# It once grepped lib.rs alone; the crate had been split into modules, so it
# matched ZERO of 73 shims and "regenerating" re-asserted a falsehood. The
# dedicated checker now owns both the clean-room 116-name manifest and the
# generated doc block; run it here so every ordinary doc-lint invocation is a
# mechanical surface-drift gate.
def check_completeness_recipe() -> None:
    try:
        result = subprocess.run(
            [sys.executable, str(ROOT / "scripts/check-nmr-surface.py"), "--check-doc"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            timeout=30,
        )
    except subprocess.TimeoutExpired as error:
        fail(
            "COMPLETENESS.md",
            f"NMR surface checker exceeded 30s (stdout={error.stdout!r}, stderr={error.stderr!r})",
        )
        return
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "checker failed silently"
        fail("COMPLETENESS.md", detail)
    elif VERBOSE:
        print("  NMR surface manifest, live ABI, and completeness doc agree")


# --- 4b. RT64's advertised feature denominator must remain complete ---------
# The ordinary doc gate checks schema, rejection guards, evidence shape, and
# generated-doc drift without requiring an external checkout. Release owners
# additionally pass --rt64-dir directly to the inventory tool to prove the
# pinned source identity and line anchors.
def check_rt64_feature_inventory() -> None:
    result = subprocess.run(
        [sys.executable, str(ROOT / "tools/check_rt64_feature_inventory.py")],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "checker failed silently"
        fail("RT64-PUBLIC-FEATURE-INVENTORY.md", detail)
    elif VERBOSE:
        print("  RT64 public feature manifest and generated inventory agree")


# --- 4ba. RT64 port source/license/overlay authority must remain closed ------
def check_rt64_port_authority() -> None:
    result = subprocess.run(
        [sys.executable, str(ROOT / "tools/check_rt64_port_authority.py")],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "checker failed silently"
        fail("RT64-PORT-AUTHORITY.md", detail)
    elif VERBOSE:
        print("  RT64 port source, license, and overlay authority agree")


# --- 4baa. RT64 measurement contract and generated doc remain identical ---
def check_rt64_render_measurement() -> None:
    result = subprocess.run(
        [sys.executable, str(ROOT / "tools/run_rt64_render_baseline.py"), "--check-doc"],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "checker failed silently"
        fail("RT64-RENDER-MEASUREMENT.md", detail)
    elif VERBOSE:
        print("  RT64 render-measurement schema and generated document agree")


# --- 4bab. RT64 port work inventory must remain a reproducible denominator -
def check_rt64_port_inventory() -> None:
    tool = str(ROOT / "tools/rt64_port_inventory.py")
    mutation = subprocess.run(
        [sys.executable, tool, "--self-test"], cwd=ROOT,
        capture_output=True, text=True,
    )
    if mutation.returncode != 0:
        detail = mutation.stderr.strip() or mutation.stdout.strip() or "mutation checker failed silently"
        fail("RT64-PORT-INVENTORY.md", detail)
        return

    oracle_dir = os.environ.get("FN64_RT64_ORACLE_DIR")
    port_dir = os.environ.get("FN64_RT64_PORT_DIR")
    if bool(oracle_dir) != bool(port_dir):
        fail(
            "RT64-PORT-INVENTORY.md",
            "FN64_RT64_ORACLE_DIR and FN64_RT64_PORT_DIR must be set together",
        )
        return
    command = [sys.executable, tool, "--check"]
    if oracle_dir and port_dir:
        command.extend(["--oracle-dir", oracle_dir, "--port-dir", port_dir])
    result = subprocess.run(command, cwd=ROOT, capture_output=True, text=True)
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "checker failed silently"
        fail("RT64-PORT-INVENTORY.md", detail)
    elif VERBOSE:
        suffix = "including dual-pin source rederivation" if oracle_dir else "structural; source dirs not configured"
        print(f"  RT64 port inventory schema, mutations, and generated report agree ({suffix})")


# --- 4bac. backend-neutral RT64/Rust parity denominator stays closed --------
def check_rt64_port_parity() -> None:
    tools_path = str(ROOT / "tools")
    sys.path.insert(0, tools_path)
    try:
        import check_rt64_port_parity as parity_checker

        parity_environment = parity_checker.environment_without_ambient_code_injection_variables(
            os.environ
        )
    finally:
        sys.path.remove(tools_path)
    hostile = subprocess.run(
        [sys.executable, str(ROOT / "tools/test_check_rt64_port_parity.py")],
        cwd=ROOT,
        capture_output=True,
        text=True,
        env=parity_environment,
    )
    if hostile.returncode != 0:
        detail = hostile.stderr.strip() or hostile.stdout.strip() or "hostile tests failed silently"
        fail("RT64-PORT-PARITY.md", detail)
        return
    result = subprocess.run(
        [
            sys.executable,
            str(ROOT / "tools/check_rt64_port_parity.py"),
            "--structural-only",
        ],
        cwd=ROOT,
        capture_output=True,
        text=True,
        env=parity_environment,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "checker failed silently"
        fail("RT64-PORT-PARITY.md", detail)
    elif VERBOSE:
        print("  RT64/Rust conformance denominator and fail-closed evidence guards agree")


# --- 4bb. cross-platform RT64 case/blocker matrix must not shrink ----------
def check_rt64_platform_certification() -> None:
    result = subprocess.run(
        [sys.executable, str(ROOT / "tools/rt64_platform_certification.py"), "--check"],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "checker failed silently"
        fail("RT64-PLATFORM-CERTIFICATION.md", detail)
    elif VERBOSE:
        print("  RT64 platform/API case and blocker denominators agree")


# --- 4bc. private inputs stay external while the admission contract works --
def check_private_input_admission() -> None:
    result = subprocess.run(
        [sys.executable, str(ROOT / "tools/private_input_admission.py"), "--check"],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "checker failed silently"
        fail("PRIVATE-INPUT-ADMISSION.md", detail)
    elif VERBOSE:
        print("  private-input admission rejects identity/content leakage")


# --- 4c. base-renderer accuracy is a generated, non-shrinking denominator --
def check_base_renderer_matrix() -> None:
    result = subprocess.run(
        [sys.executable, str(ROOT / "tools/check_base_renderer_matrix.py")],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "checker failed silently"
        fail("BASE-RENDERER-BEHAVIOR-MATRIX.md", detail)
    elif VERBOSE:
        print("  base-renderer behavior matrix and generated report agree")


# --- 4d. RT64 port workflow status and generated views agree ----------------
def check_rt64_port_dashboard() -> None:
    result = subprocess.run(
        [sys.executable, str(ROOT / "tools/rt64_port_dashboard.py"), "--check"],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        detail = result.stderr.strip() or result.stdout.strip() or "checker failed silently"
        fail("RT64-PORT-DASHBOARD.md", detail)
    elif VERBOSE:
        print("  RT64 port ticket manifest and generated dashboards agree")


# --- 4e. a module's "deliberately not ported" list must still be true --------
# RT64 port modules document what they DID NOT port. Those deferrals are
# load-bearing: the next card reads them to decide what is out of scope. When
# one goes stale -- the symbol has since landed under its snake_case name --
# the card either skips real work or re-ports a function that already exists
# and is `pub`. That cost real work four times in one day: `rt64_math.rs`
# still refuses nine symbols that `rt64_math_matrix.rs`/`rt64_math_decompose.rs`
# have since landed, `rt64_rsp_segment.rs` still refuses `matrixCommon`, and
# `rt64_blender_analysis.rs` still refuses `EmulationRequirements`.
#
# The rule: inside a sentence that REFUSES to port something, every backticked
# upstream C++ identifier is mapped to its Rust spelling and looked up in the
# same crate's public surface. A hit means the refusal is false.
#
# False positives are low BY CONSTRUCTION, not by an exception list: the
# deferrals that are correct refuse things that were never ported under any
# name -- XXH3, `nlohmann::json`, RHI/COM types, GBI dispatch orchestrators.
# A symbol-existence check passes all of those silently, because no such
# symbol exists to find.
# `\*{0,2}` absorbs markdown emphasis: the live prose writes "does **not**
# port" and "is **deliberately not ported**", and a regex that misses those
# picks up a LATER verb in the same sentence instead, which silently moves the
# extraction scope past the symbols the refusal actually names.
_NOT = r"\*{0,2}not\*{0,2}"
DEFERRAL = re.compile(
    rf"deliberately {_NOT} ported|does {_NOT} port|{_NOT} re-ported"
    # "is/are/were not ported", and the heading forms that introduce a list:
    # "Specifically not ported, by category:", "Explicitly not ported:".
    rf"|(?:are|is|were|was|specifically|explicitly|deliberately)\s+{_NOT} ported"
    r"|\(deferred|deferred\s*--|out of scope",
    re.I,
)
# A bare ticket ID with no symbol beside it rots silently: when the ticket
# lands under a different module name, nothing connects the two. Form, not fact.
TICKET = re.compile(r"\bM\d\.\d+[a-z]?\b")
DOC_LINE = re.compile(r"^\s*//[/!] ?")
# `[`Foo`]` is a rustdoc intra-doc link -- a LIVE reference to an item in this
# crate, which is the opposite of a deferral. Strip before extracting.
INTRA_DOC_LINK = re.compile(r"\[`[^`\n]+`\]")
BACKTICKED = re.compile(r"`([^`\n]+)`")
# A deferral's SUBJECT can be third person: a survey sentence names a sibling
# module ("the closest sibling `foo.rs` defines `A`, `B` ... and it
# deliberately does not port `C`") and the refusal is a claim about THAT
# sibling, not about the module whose doc comment this is. Detect this by the
# clause immediately before the verb being a bare pronoun -- no symbol of its
# own, nothing but the pronoun and an optional bare adverb.
THIRD_PERSON_SUBJECT = re.compile(
    r"^\s*[-*]?\s*(?:it|this|that)\s*(?:deliberately|specifically|explicitly)?\s*$",
    re.I,
)
# `foo.rs` cited in backticks -- used to find the pronoun's antecedent.
MODULE_RS_REF = re.compile(r"`([A-Za-z0-9_]+\.rs)`")
# A real sentence end, not a period inside a `foo.rs` citation: require it be
# followed by space or end-of-text, and not immediately by a backtick (which
# would mean the period is part of a `name.rs` extension, not a full stop).
SENTENCE_END = re.compile(r"[.!?](?!`)(?:\s|$)")
RUST_ITEM = re.compile(
    r"^([^:]+):(\d+):(\s*)(pub(?:\([^)]*\))? )?(fn|struct|enum) ([A-Za-z_][A-Za-z0-9_]*)"
)


def _is_port_source_path(path: str) -> bool:
    return path.startswith("crates/") and path.endswith(".rs") and not any(
        excluded in path for excluded in ("/tests/", "/examples/", "/bin/")
    )


def _is_upstream_symbol(token: str) -> bool:
    """True for an upstream C++ name: camelCase, PascalCase, or a dimension
    suffix (`extract3x3`) that has no case transition at all."""
    if len(token) < 3:
        return False
    return bool(re.search(r"[a-z][A-Z]", token) or re.search(r"[a-z][0-9]", token))


def _to_snake(name: str) -> str:
    """camelCase -> snake_case, splitting at the digit boundary.

    `extract3x3` -> `extract_3x3` and `lerpMatrix3x3` -> `lerp_matrix_3x3`:
    the letter->digit boundary separates, but a DIMENSION RUN (`3x3`) is one
    token and must not become `3x_3`."""
    s = re.sub(r"(?<=[a-z0-9])(?=[A-Z])", "_", name)
    s = re.sub(r"(?<=[A-Z])(?=[A-Z][a-z])", "_", s)
    s = re.sub(r"(?<=[A-Za-z])(?=[0-9])", "_", s).lower()
    s = re.sub(r"(?<=[0-9]x)_(?=[0-9])", "", s)
    return re.sub(r"__+", "_", s).strip("_")


def _to_snake_joined(name: str) -> str:
    """The other defensible digit reading: `mat4Mul` -> `mat4_mul`.

    Which spelling a porter picked is not knowable from the C++ name, so try
    both -- a deferral is stale if the symbol landed under EITHER."""
    s = re.sub(r"(?<=[a-z0-9])(?=[A-Z])", "_", name)
    s = re.sub(r"(?<=[A-Z])(?=[A-Z][a-z])", "_", s).lower()
    return re.sub(r"__+", "_", s).strip("_")


def _refused_symbol(span: str) -> str | None:
    """The one symbol a backticked span refuses.

    `Foo::bar` refuses the MEMBER, not the parent type -- crediting the parent
    reports `ProfilingTimer` as landed when the deferral is about
    `ProfilingTimer::start`."""
    s = span.strip()
    if "::" in s:
        s = s.split("::")[-1]
    s = re.sub(r"\(.*$", "", s).strip()
    return s if re.fullmatch(r"[A-Za-z][A-Za-z0-9]*", s) else None


def _surveys_another_module(text: str, clause_start: int, own_file: str) -> bool:
    """True if the deferral's subject clause is a pronoun standing in for
    ANOTHER module named earlier in the same unbroken run of clauses.

    `rt64_preset_material.rs:196` survives this: "...the closest sibling
    `rt64_preset_draw_call_match.rs` defines `DrawCallKey`, ... and it
    deliberately does not port `PresetBase` either." "it" refers to the
    SIBLING just named, not to this module -- the claim is about that
    sibling's port, and it is true (verified against
    `rt64_preset_scene.rs:359`, which the sibling's OWN doc comment credits
    for `PresetBase` after this check landed).

    Two conditions, both required, because either alone is unsafe:

    1. The clause is a BARE pronoun ("it", "this", "that", optionally with
       one adverb) -- checked by the caller via THIRD_PERSON_SUBJECT before
       this function runs. A pronoun clause is necessary but not
       sufficient: `rt64_preset_scene.rs` has "- It does not port
       `PresetLibrary`'s `load`/`save`..." where "It" is THIS module,
       carried over from an earlier bullet's "This module is not wired
       in:". Silencing every bare-pronoun deferral would swallow that one.

    2. Scanning BACKWARD from the pronoun to the nearest real sentence end
       -- not a `;` or `:` (those are clause breaks the survey uses freely
       within one sentence) but an actual `.`/`!`/`?` not glued to a
       backtick (so `rt64_common.rs` and `rt64_preset_scene.rs`'s `.` are
       not mistaken for one) -- the NEAREST backtick-cited `foo.rs` module
       is a file OTHER than this one. That is the pronoun's antecedent: a
       named sibling, not "this module". In the PresetLibrary case, the
       nearest earlier `foo.rs` citation across the true sentence boundary
       is `lib.rs`, and it sits in a DIFFERENT, already-terminated sentence
       ("...`lib.rs` declares it `mod`... It is a characterization
       surface.") -- the scan stops at that terminator and finds no `.rs`
       citation in the run the pronoun actually belongs to, so condition 2
       correctly fails and the real deferral still fires.

    A deferral that reads "this module does not port `X`, which lives in
    `other.rs`" is NOT caught by this rule even though it names another
    file: `other.rs` there sits AFTER the verb, never examined by this
    backward scan, and the subject clause is "this module", not a pronoun,
    so condition 1 already rejects it.
    """
    preceding = text[:clause_start]
    ends = list(SENTENCE_END.finditer(preceding))
    run_start = ends[-1].end() if ends else 0
    run = preceding[run_start:]
    return any(f != own_file for f in MODULE_RS_REF.findall(run))


def _crate_of(path: str) -> str:
    return path.split("/")[1] if path.startswith("crates/") else ""


def _rust_item_index() -> tuple[dict, dict]:
    """(public, private) maps of (crate, name) -> "file:line".

    Indexed PER CRATE because a deferral in crate X is a claim about crate X's
    port. Workspace-wide lookup makes every common name (`Vec3`, `LoadTile`,
    `DepthMode`) collide with an unrelated definition elsewhere. Tests,
    examples and bins are excluded: they are not the crate's ported surface."""
    out = subprocess.run(
        ["git", "grep", "-nE",
         r"^\s*(pub(\([^)]*\))? )?(fn|struct|enum) [A-Za-z_]",
         "--", "crates"],
        cwd=ROOT, capture_output=True, text=True,
    ).stdout
    public: dict[tuple[str, str], str] = {}
    private: dict[tuple[str, str], str] = {}
    for line in out.splitlines():
        m = RUST_ITEM.match(line)
        if not m:
            continue
        path, lineno, _, vis, _kind, name = m.groups()
        if not _is_port_source_path(path):
            continue
        # `pub(crate)`/`pub(super)` is NOT reachable from another module the
        # way a card would need; count it with private.
        target = public if (vis and "pub(" not in vis) else private
        target.setdefault((_crate_of(path), name), f"{path}:{lineno}")
    return public, private


def _doc_blocks(lines: list[str]):
    """Yield (first_lineno, [text...]) for each contiguous doc-comment run."""
    i = 0
    while i < len(lines):
        if DOC_LINE.match(lines[i]):
            j = i
            while j < len(lines) and DOC_LINE.match(lines[j]):
                j += 1
            yield i, [DOC_LINE.sub("", line) for line in lines[i:j]]
            i = j
        else:
            i += 1


def check_stale_deferrals() -> None:
    """A module's deferral list must not name a symbol that has since landed.

    Three severities, deliberately kept apart:

      fail  -- the refused symbol exists and is `pub` in this crate. The
               deferral is FALSE; a card reading it will skip landed work or
               duplicate a public function.
      warn  -- the refused symbol exists but is PRIVATE. Different situation,
               different fix (widen the visibility, do not re-port), and the
               prose saying so may be exactly correct -- `rt64_rigid_body.rs`
               correctly documents that `Quat::dot`/`neg`/`normalize` are
               private and unreachable. Reporting that as stale would punish
               accurate prose.
      warn  -- the deferral cites only a bare ticket ID (M4.x) with no symbol.
               It rots silently when the ticket lands under another module
               name. A complaint about FORM; all such sites currently resolve.

    LIMITATION 1 -- LIST-FORM deferrals. Findings are scoped to the sentence
    that does the refusing, because every wider scope tried was measurably
    worse (a 6-line window reported 141 findings against this tree, mostly
    from neighbouring sentences; inheriting a colon heading across its whole
    bullet run reported 88). The cost is that a deferral written as a bare
    heading over a list -- "Specifically not ported, by category:" followed by
    bullets, as in `rt64_rsp_segment.rs:232` -- is only caught when a bullet
    carries its own refusal verb. That site's stale `matrixCommon` claim is
    still reported here, but via `rt64_rsp_matrix_stack.rs:142`, which repeats
    it in sentence form. Do not widen the scope to close this without
    re-measuring the false-positive count.

    LIMITATION 2 -- what this check CANNOT catch at all. It is referential: it asks
    "does this name exist?". It cannot catch a GRAMMATICAL failure, where
    prose describing an UN-PORTED upstream construct's requirements parses as
    the module's own requirement. "it requires `WorkloadQueue`, `Workload`"
    names symbols that correctly do NOT exist, so this check passes it
    silently -- yet that one sentence made five landed modules read as
    blocked. `rt64_frame_compatibility.rs:225-228` models the fix in prose:
    "Read the exclusions below as refusals, not as a dependency list." No
    symbol-existence check covers that class; do not assume it does."""
    public, private = _rust_item_index()
    sources = [
        f for f in subprocess.run(
            ["git", "ls-files", "crates/"], cwd=ROOT,
            capture_output=True, text=True, check=True,
        ).stdout.split()
        if f.endswith(".rs") and "/tests/" not in f and "/examples/" not in f
    ]
    for path in sources:
        crate = _crate_of(path)
        lines = (ROOT / path).read_text().splitlines()
        for start, body in _doc_blocks(lines):
            text = " ".join(body)
            offsets, pos = [], 0
            for k, chunk in enumerate(body):
                offsets.append((pos, start + k + 1))
                pos += len(chunk) + 1

            def lineno_at(offset: int, _o=offsets, _s=start) -> int:
                found = _s + 1
                for begin, num in _o:
                    if begin <= offset:
                        found = num
                    else:
                        break
                return found

            # A module that QUOTES the old deferral to announce it CLOSED it is
            # citing history, not making a claim -- rt64_math_matrix.rs opens by
            # quoting rt64_math.rs's refusal of the very cluster it just landed.
            # Mask quoted spans so that citation is not read as a live refusal.
            masked = re.sub(r'"[^"]*"', lambda m: " " * len(m.group(0)), text)

            # A deferral often takes LIST form: a heading refuses ("Specifically
            # not ported, by category:") and the symbols sit in the bullets
            # under it. rt64_rsp_segment.rs's `matrixCommon` -- one of the three
            # sites this check exists for -- is exactly that shape, so scoping
            # to the trigger's own sentence alone would miss it. When a trigger
            # sentence ends in a colon, the bullet run that follows inherits it.
            # Scope each finding to the SENTENCE that does the refusing.
            # Anything wider misfires: a 6-line window drags in symbols from
            # neighbouring sentences, and inheriting a list heading across a
            # whole bullet run sweeps in unrelated lists. Measured on this
            # tree, sentence scope reports 30 findings that are all genuine,
            # where window scope reported 141 and run-inheritance 88.
            #
            # The cost of this precision is stated in the docstring: a
            # deferral written as a bare colon heading over a bullet list
            # (rt64_rsp_segment.rs's `matrixCommon`) is NOT caught unless a
            # bullet carries its own refusal verb.
            # Split on sentence punctuation, but NOT on a period that is inside
            # a ticket ID or version number ("M4.3", "1,314") -- otherwise the
            # bare-ticket rule below can never see the ticket it is about.
            spans: list[tuple[int, int]] = []
            # A colon ends the refusing clause too: "...`.cpp` (SHA-256 ...):
            # Only the `ShaderDescription` struct and its `toShader()`..." is
            # two claims, and letting the first run into the second credits the
            # refusal with names the module actually DOES port.
            for m in re.finditer(r"(?:[^.;:]|\.(?=\d))*(?:\.|;|:|$)", masked):
                if m.group(0).strip() and DEFERRAL.search(m.group(0)):
                    spans.append((m.start(), m.end()))

            for begin, finish in spans:
                sentence = text[begin:finish]
                # A split can land INSIDE a backticked span, leaving an
                # unpaired backtick. That inverts every pair after it, so
                # extraction yields the prose BETWEEN symbols instead of the
                # symbols -- silently losing real findings. Re-pair by walking
                # back to the split's own opening tick: everything before the
                # first tick is a fragment of a span that started in the
                # previous sentence, so only that fragment is dropped.
                # The orphan may be at EITHER end: a split can cut into a span
                # that opened in the previous sentence (leading orphan) or one
                # that closes in the next (trailing orphan). Close a trailing
                # opener rather than dropping it -- `lerpMatrix3x3` in
                # rt64_math.rs's refusal is cut by its own "3." and is a real
                # finding, not a fragment.
                if sentence.count("`") % 2:
                    # Two repairs are possible and which is right depends on
                    # where the split fell: close a trailing opener (the span
                    # continues past the cut, as with `lerpMatrix3x3` cut by
                    # its own "3."), or drop a leading closer (the span opened
                    # in the previous sentence). Guessing wrong silently loses
                    # findings in the other case, so try both and keep whichever
                    # actually yields upstream symbols.
                    # Prefer closing a trailing opener: it keeps the symbol the
                    # split cut in half without absorbing any text the refusal
                    # does not govern. Dropping the leading fragment instead
                    # re-pairs the WHOLE sentence, which on a survey paragraph
                    # ("the closest sibling defines `A`, `B` ... and it
                    # deliberately does not port `C`") credits the refusal with
                    # every name in the survey. Only fall back to that when
                    # closing yields nothing at all.
                    closed = sentence + "`"
                    if any(
                        (tok := _refused_symbol(span)) and _is_upstream_symbol(tok)
                        for span in BACKTICKED.findall(closed)
                    ):
                        sentence = closed
                    else:
                        head, _, rest = sentence.partition("`")
                        sentence = head + " " + rest
                where = f"{path}:{lineno_at(begin)}"
                # A refusal's SUBJECT can be a pronoun standing in for a
                # sibling module named earlier in the same run of clauses --
                # "the closest sibling `foo.rs` defines `A` ... and it
                # deliberately does not port `B`" is a claim about `foo.rs`,
                # not this module. Check the clause right before the verb
                # (same split used below for the trailing-form case) before
                # doing anything else: if it is a bare pronoun whose nearest
                # antecedent is another module's `.rs` citation, this is a
                # survey sentence about THAT module and is not a claim this
                # file's check should evaluate at all. See
                # _surveys_another_module for why a bare pronoun alone is not
                # enough (rt64_preset_scene.rs's "It does not port
                # `PresetLibrary`..." is first person and must still fire).
                subject_probe = DEFERRAL.search(sentence)
                if subject_probe:
                    subject_clause = re.split(
                        r"(?<=\s)\(|--|—|,\s+(?:and|but)\s",
                        sentence[:subject_probe.start()],
                    )[-1]
                    if THIRD_PERSON_SUBJECT.match(subject_clause):
                        stripped = subject_clause.strip()
                        clause_pos = text.find(stripped, begin) if stripped else -1
                        if clause_pos != -1 and _surveys_another_module(
                            text, clause_pos, os.path.basename(path)
                        ):
                            continue
                # A refusal governs what FOLLOWS it, not what precedes it.
                # "Only the `ShaderDescription` struct and its `toShader()`
                # method are ported (the `hash()` ... are explicitly not
                # ported)" refuses only the parenthetical -- crediting the
                # whole clause reports the two symbols the module DOES port.
                verb = DEFERRAL.search(sentence)
                scope = sentence[verb.start():] if verb else sentence
                # "does not port X" puts its objects AFTER the verb; the
                # trailing form ("`X`/`Y` ... are explicitly not ported") puts
                # them before it. Distinguish by the word order actually used:
                # only a trailing-form verb (one with no backticked object
                # following it) may look backwards, and then only as far as the
                # nearest clause break, so a "these ARE ported" subject earlier
                # in the sentence is not swept in.
                if verb and not BACKTICKED.search(scope):
                    head = sentence[:verb.start()]
                    # Split on a parenthetical opener -- `\(\s` or `\((?=the)`
                    # style -- never on the `()` inside a C++ method name like
                    # `maskUnusedParameters()`, which would shred the clause.
                    # A parenthetical opens after whitespace; the `()` inside a
                    # C++ method name (`maskUnusedParameters()`) never does, so
                    # requiring the space keeps such names intact.
                    clause = re.split(r"(?<=\s)\(|--|—|,\s+(?:and|but)\s",
                                      head)[-1]
                    scope = clause if BACKTICKED.search(clause) else head
                seen: set[str] = set()
                found_symbol = False
                for span in BACKTICKED.findall(INTRA_DOC_LINK.sub("", scope)):
                    token = _refused_symbol(span)
                    if not token or not _is_upstream_symbol(token) or token in seen:
                        continue
                    seen.add(token)
                    found_symbol = True
                    spellings = {token, _to_snake(token), _to_snake_joined(token)}
                    hit = next(
                        (public[(crate, s)] for s in spellings if (crate, s) in public),
                        None,
                    )
                    if hit:
                        fail(where, f"defers `{token}`, but it is public at {hit} "
                                    f"-- the deferral is stale")
                        continue
                    hidden = next(
                        (private[(crate, s)] for s in spellings if (crate, s) in private),
                        None,
                    )
                    if hidden:
                        warn(where, f"defers `{token}`, which exists but is private at "
                                    f"{hidden} -- widening, not porting, is the fix")
                if not found_symbol and TICKET.search(sentence):
                    ticket = TICKET.findall(sentence)[0]
                    warn(where, f"defers to bare ticket {ticket} with no symbol named "
                                f"-- this rots silently if {ticket} lands elsewhere")


# --- 5. no doc may cite a scripts/ entry point that isn't executable ---------
# --- 20. `§N` section anchors must resolve to a real numbered heading -------
# A doc that says "see `RT64-PARITY.md` §7" is giving an instruction with an
# address. When section 7 is renumbered or deleted the sentence still reads
# fine and still sends the next session to the wrong place -- the same silent
# no-op class check_refs catches for paths, one level finer. Measured on
# 2026-09-07: 349 anchor tokens across 28 docs, of which 315 already resolve.
#
# The shapes that occur, all found by survey (scripts/test-lint-docs-anchors.py
# freezes each one):
#   `docs/rt64/RT64-PARITY.md` §7      cross-doc, backticked path
#   `DESIGN.md` §4                     cross-doc, backticked basename
#   DESIGN.md §1.1                     cross-doc, UNbackticked (docs/DECOUPLING)
#   `X.md` §7 and §7.1                 one doc ref, several anchors -- chains
#   §1.1 / §1.1's                      same-doc, possessive
#   §3c, §1f, §2b                      number+letter subsection (75 of them)
#   §A1, §D                            appendix letter headings (RT64-GAP-REGISTER)
# and the headings they resolve against, both spellings:
#   `## 7. Title` (top level, trailing dot)  `### 7.1 Title` (nested, no dot)
#   `### 3a. Title`  `## A. Title`  `### A1. Title`
#
# What is deliberately NOT resolved: an anchor whose referent is a document
# this repo does not own. `Chapter 15 §15.7` (the RDP Programming Manual),
# `port card's §4`, `Programming Manual §15.5.4`, `the standing brief (§3.7)`
# and `aki-recomp/docs/BOOT-LADDER-PLAYBOOK.md §2` are citations INTO external
# artifacts; they can never resolve here and reporting them would be the
# linter crying wolf on correct prose. The referent test below is therefore
# positive -- a local doc must be identifiable -- not "anything I can't parse
# is an error".
SECTION_TOKEN = re.compile(r"§\s*([0-9]+(?:\.[0-9]+)*[a-z]?|[A-Z][0-9]?)\b")
# A numbered heading: the number must START the heading text, so `## Task 7`
# and `## Phase 1: ...` do NOT provide anchor 7 -- they are prose headings
# that merely contain a digit. 89 such headings exist; conflating them would
# make ~any anchor resolve and the check would prove nothing.
HEADING_NUM = re.compile(
    r"^#{1,6}[ \t]+([0-9]+(?:\.[0-9]+)*[a-z]?|[A-Z][0-9]?)\.?(?=[ \t]|$)"
)
# The doc a cross-doc anchor points at, immediately before the `§`: a
# backticked `X.md`/`docs/../X.md`, optional possessive, optional filler while
# no other backtick or `§` intervenes (so `§7 and §7.1` both see the ref).
# `§7 and §7.1`: the second anchor must still see the doc ref, so the filler
# may cross earlier `§` tokens -- it may not cross another backtick, which
# would mean a different code span is the nearer referent.
DOC_BEFORE = re.compile(r"`([\w./-]*?([\w.-]+\.md))`(?:'s)?(?:[^`]*)$")
# The unbackticked spelling, used by docs/DECOUPLING.md:235 -- `NAME.md §1.1`.
BARE_DOC_BEFORE = re.compile(r"(?:^|[\s(])([\w-]+\.md)(?:'s)?[ \t]*$")
# Referents that name a document this repo does not contain. Anchors whose
# nearest referent matches are skipped, not failed.
# Referents naming a document this repo does not contain. Each alternative is
# here because a real line uses it (survey, 2026-09-07):
#   "Chapter 15 §15.7", "Programming Manual §15.5.4"  -- the RDP manual
#   "port card's §4", "card §3f", "(port-card §1)"    -- the RT64 port cards
#   "§3.7 of the standing brief"                      -- RT64-GUI-ASSESSMENT
#   "the gap doc's §3.2"                              -- docs/frames/README
#   "the census's §7"                                 -- RT64-WM2000-CENSUS
#   "§3c of <the card>", "§4.3 \"Z-buffer compare\""    -- planning artifacts
# and the two-word possessive forms ("card's", "doc's", "census's").
EXTERNAL_REFERENT = re.compile(
    r"(?:chapter\s+\d+|programming\s+manual|manual|specification|"
    r"port[- ]?card|card|standing\s+brief|brief|census|gap\s+doc|doc|"
    r"artifact|aki-recomp|/private/tmp)(?:'s)?[^`§]{0,24}$",
    re.IGNORECASE,
)


# The same referent, placed AFTER the anchor: "§3c of the originating card",
# "§3.7 of the standing brief". Only an immediately-following "of the X" is
# accepted, so an ordinary sentence continuing past the anchor is unaffected.
EXTERNAL_AFTER = re.compile(
    r"^\s*(?:of|in|from)\s+(?:the\s+)?(?:\w+\s+){0,2}"
    r"(?:card|brief|manual|spec|specification|doc|document|census|artifact|"
    r"chapter|playbook|report)\b",
    re.IGNORECASE,
)


def _numbered_headings(text: str) -> set[str]:
    """Every anchor a doc PROVIDES, from its numbered headings."""
    found = set()
    for line in text.splitlines():
        m = HEADING_NUM.match(line)
        if m:
            found.add(m.group(1))
    return found


def _after_text(lines: list[str], lineno: int, end: int) -> str:
    """Text following an anchor, continuing onto the next wrapped line."""
    tail = lines[lineno - 1][end:]
    if lineno < len(lines):
        tail = tail + " " + lines[lineno]
    return tail


def _paragraph_names_external(lines: list[str], lineno: int) -> bool:
    """True if the paragraph containing this line already named an external
    artifact as the referent of an anchor. Scans back to the blank line, so a
    citation that wraps ("The census's §7 ...\n... that §4a measured") keeps
    one referent for all its anchors instead of silently reverting to
    same-doc on the continuation line."""
    i = lineno - 1
    while i >= 0 and lines[i].strip():
        if "§" in lines[i] and EXTERNAL_REFERENT.search(
            lines[i][: lines[i].index("§")]
        ):
            return True
        i -= 1
    return False


def check_section_anchors(root: Path | None = None) -> list[str]:
    """Every `§N` must resolve to a numbered heading in the doc it targets."""
    root = root or ROOT
    found: list[str] = []
    paths = _tracked_md(root)
    headings = {p: _numbered_headings(p.read_text()) for p in paths}
    by_base: dict[str, list[Path]] = {}
    for p in paths:
        by_base.setdefault(p.name, []).append(p)

    for doc in paths:
        text = doc.read_text()
        if superseded(text):
            continue
        rel = doc.relative_to(root)
        lines = text.splitlines()
        for lineno, line in enumerate(lines, 1):
            if "§" not in line:
                continue
            for m in SECTION_TOKEN.finditer(line):
                token = m.group(1)
                before = line[: m.start()]
                # Prose wraps: `F3DEX2-CONCEPTS.md`\n§4.3 puts the referent at
                # the end of the previous line. Prepend it when this line has
                # no referent of its own, so a hard-wrapped citation resolves
                # the same as an unwrapped one.
                if not before.strip() and lineno >= 2:
                    before = lines[lineno - 2] + " " + before
                dm = DOC_BEFORE.search(before) or BARE_DOC_BEFORE.search(before)
                if dm:
                    base = dm.group(len(dm.groups()))
                    cands = by_base.get(base, [])
                    if not cands:
                        # names a .md this repo does not have: an external
                        # citation, which check_refs already governs for real
                        # repo-relative paths.
                        continue
                    if len(cands) > 1:
                        names = ", ".join(
                            sorted(str(c.relative_to(root)) for c in cands)
                        )
                        found.append(
                            f"{rel}:{lineno}: §{token} names ambiguous doc "
                            f"{base} (candidates: {names})"
                        )
                        continue
                    target = cands[0]
                elif EXTERNAL_REFERENT.search(before) or EXTERNAL_AFTER.match(
                    _after_text(lines, lineno, m.end())
                ):
                    continue
                elif _paragraph_names_external(lines, lineno):
                    # An anchor earlier in this PARAGRAPH named an external
                    # artifact ("The census's §7 items 1 and 2 ... the
                    # composition refusals that §4a measured"); the later
                    # bare anchors share that referent across the wrap.
                    continue
                else:
                    target = doc
                if token not in headings[target]:
                    found.append(
                        f"{rel}:{lineno}: §{token} does not resolve in "
                        f"{target.relative_to(root)}"
                    )
    return found


# --- 21. plan docs cite SYMBOLS, never line numbers -------------------------
# `build.rs:215-245` is stale the next time anyone edits build.rs, and nothing
# tells you it went stale -- the line still reads like a precise citation. The
# durable form names the item: `boot_bank_va_start` in `crates/.../build.rs`.
# Rule (a) forbids the line-number form in docs/plans/; rule (b) proves the
# replacement is real -- the file exists AND contains that identifier as a
# whole word, because a substring match ("`run` in x.rs" satisfied by
# `run_all`) is exactly the false confidence this replaces.
BARE_LINE_CITE = re.compile(r"`([\w/.-]+\.rs):(\d+)(?:-[\dx]+)?`")
SYMBOL_CITE = re.compile(r"`([A-Za-z_][\w:]*)`\s+in\s+`([\w/.-]+\.(?:rs|py|zsh|sh))`")


# Docs whose bare `file.rs:LINE` citations have been converted to symbol
# citations and must not regress. Measured 2026-09-07: 721 such citations
# exist across 24 docs in docs/plans/; these two (145 of them) are converted.
# Widening this set is the follow-up -- add a doc here in the same commit that
# converts it, so the rule only ever guards what is actually true.
# Docs converted to symbol citations; a bare `file.rs:LINE` in one of these is an
# error. Empty on purpose (2026-09-07): three hand passes at converting
# perf-method.md and second-aki-title-scoping.md each failed review on randomly
# sampled rows, so no hand-converted doc is listed. 721 bare citations remain
# across 24 plan docs (576 outside those two). Task 8.1 (`cite-symbol`) converts
# them mechanically with a proof; add a doc here in the same commit that converts it.
LINE_CITATION_FREE: tuple[str, ...] = ()


def check_symbol_citations(
    root: Path | None = None, converted: tuple[str, ...] | None = None
) -> list[str]:
    """In docs/plans/: no bare `file.rs:LINE`, and every symbol citation resolves."""
    root = root or ROOT
    found: list[str] = []
    plans = sorted((root / "docs" / "plans").glob("*.md"))
    for doc in plans:
        text = doc.read_text()
        rel = doc.relative_to(root)
        for lineno, line in enumerate(text.splitlines(), 1):
            if doc.name in (LINE_CITATION_FREE if converted is None else converted):
                for m in BARE_LINE_CITE.finditer(line):
                    found.append(
                        f"{rel}:{lineno}: `{m.group(1)}:{m.group(2)}` is a bare "
                        f"line citation; cite the symbol"
                    )
            for m in SYMBOL_CITE.finditer(line):
                symbol, path = m.group(1), m.group(2)
                if "/" not in path:
                    # a bare basename is shorthand or a generated artifact,
                    # not a repo-relative claim; check_refs owns real paths.
                    continue
                target = root / path
                if not target.exists():
                    found.append(
                        f"{rel}:{lineno}: cites `{symbol}` in {path}, "
                        f"which does not exist"
                    )
                    continue
                # whole word, not substring: `run` must not be satisfied by
                # `run_all`. The trailing `::` in a path-qualified symbol is
                # stripped so `module::thing` checks its last component.
                name = symbol.split("::")[-1]
                if not re.search(rf"\b{re.escape(name)}\b", target.read_text()):
                    found.append(
                        f"{rel}:{lineno}: cites `{symbol}` in {path}, "
                        f"which does not contain it"
                    )
    return found


AGENTS_TRIGGER_REF = re.compile(
    r"(?:^|[^\w/.-])(docs/[\w./-]+\.md)(?:#([\w-]+))?"
)


def _md_heading_slugs(text: str) -> set[str]:
    """GitHub-style anchor slugs for every ATX markdown heading in `text`."""
    slugs: set[str] = set()
    counts: dict[str, int] = {}
    in_fence = False
    for line in text.splitlines():
        stripped = line.strip()
        if stripped.startswith("```"):
            in_fence = not in_fence
            continue
        if in_fence:
            continue
        m = re.match(r"^#{1,6}\s+(.+?)\s*#*\s*$", line)
        if not m:
            continue
        raw = m.group(1)
        # Strip inline markdown link targets `[label](url)` -> `label` and backticks.
        raw = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", raw)
        raw = raw.replace("`", "")
        slug = re.sub(r"[^\w\s-]", "", raw.lower())
        slug = re.sub(r"\s+", "-", slug.strip())
        if not slug:
            continue
        seen = counts.get(slug, 0)
        counts[slug] = seen + 1
        slugs.add(slug if seen == 0 else f"{slug}-{seen}")
    return slugs


def check_agents_triggers(root: Path = ROOT) -> list[str]:
    """Every `docs/*.md` (and optional `#anchor`) cited in AGENTS.md must resolve.

    AGENTS.md delegates situational rules behind instruction triggers ("Before
    X, read `docs/Y.md#z`"). A broken file path or renamed heading silently
    drops the rule for every future session.
    """
    agents = root / "AGENTS.md"
    if not agents.is_file():
        return []
    found: list[str] = []
    slug_cache: dict[Path, set[str]] = {}
    for lineno, line in enumerate(agents.read_text().splitlines(), 1):
        for path_str, anchor in AGENTS_TRIGGER_REF.findall(line):
            target = root / path_str
            if not target.is_file():
                found.append(
                    f"AGENTS.md:{lineno}: trigger target `{path_str}` does not exist"
                )
                continue
            if anchor:
                if target not in slug_cache:
                    slug_cache[target] = _md_heading_slugs(target.read_text())
                if anchor not in slug_cache[target]:
                    found.append(
                        f"AGENTS.md:{lineno}: trigger anchor `#{anchor}` not found "
                        f"in `{path_str}`"
                    )
    return found


def check_scripts() -> None:
    for doc in docs():
        for raw in REF.findall(doc.read_text()):
            ref = raw.rstrip(TRAIL)
            if ref.startswith("scripts/") and ref.endswith(".sh"):
                p = ROOT / ref
                if p.exists() and not p.stat().st_mode & 0o111:
                    fail(str(doc.relative_to(ROOT)), f"cites {ref}, which is not executable")


def _closed_item_check_fires() -> bool:
    """Feed the closed-item check a bloated item and assert it complains.
    Reconstructs the exact mistake this check exists to catch: a [x] item that
    carries its verification detail instead of a summary."""
    global errors
    saved, errors = errors, []
    try:
        bloated = [
            "- [x] **H1 vendor `recomp.h`** (2026-07-17) — in-tree.",
            "  Verified: the C lane builds with RECOMP_H_DIR unset;",
            "  override still honored; 621/621 workspace tests pass;",
            "  vendored copy byte-identical to upstream a8e2200.",
            "  Two things the inventory got wrong, found by doing it:",
            "  only recomp.h was needed, and oot.toml must not move.",
            "- [ ] **H3 next item**",
        ]
        _scan_closed_items(bloated)
        return len(errors) == 1
    finally:
        errors = saved


def selftest() -> int:
    """Prove the checks can FAIL. A linter that passes because it isn't looking
    is worse than none -- the first cut of REF excluded backticks, matched 4
    refs instead of 53, and reported clean while blind to every real bug."""
    global errors
    cases = [
        ("dangling ref", "AGENTS.md:1: references docs/NOPE.md",
         lambda: REF.findall("see `docs/NOPE.md` for more") == ["docs/NOPE.md"]),
        ("backticked ref matches", "the blindness regression",
         lambda: REF.findall("`crates/fn64-abi/src/lib.rs`") == ["crates/fn64-abi/src/lib.rs"]),
        ("bare ref matches", "unbackticked form",
         lambda: REF.findall("run scripts/native-emit.sh now") == ["scripts/native-emit.sh"]),
        ("glob skipped", "illustrative wildcards aren't claims",
         lambda: all("*" in r for r in REF.findall("`crates/*/tests/`"))),
        ("conflict marker", "diff3 markers match; a setext underline does not",
         lambda: all(CONFLICT_MARKER.match(m) for m in
                     ["<<<<<<< HEAD", "||||||| parent of abc", ">>>>>>> theirs", "|||||||"])
         and not CONFLICT_MARKER.match("=======")
         and not CONFLICT_MARKER.match("| a | b |")),
        ("env var regex", "catches a fake var",
         lambda: ENV.findall("set `FN64_TOTALLY_FAKE=1`") == ["FN64_TOTALLY_FAKE"]),
        ("nested port source path", "git pathspec depth must not hide crate modules",
         lambda: _is_port_source_path("crates/fn64-rt64-characterization/src/rt64_rigid_body.rs")
         and not _is_port_source_path("crates/fn64-render-wgpu/tests/fixture.rs")),
        ("closed-item cap fires", "a bloated [x] item must fail",
         _closed_item_check_fires),
        # The digit boundary is the part that silently gets this wrong.
        ("camel->snake digit boundary", "extract3x3 must not become extract_3x_3",
         lambda: _to_snake("extract3x3") == "extract_3x3"
         and _to_snake("lerpMatrix3x3") == "lerp_matrix_3x3"
         and _to_snake("rotationFrom3x3") == "rotation_from_3x3"
         and _to_snake("matrixRotationX") == "matrix_rotation_x"
         and _to_snake("matrixCommon") == "matrix_common"),
        ("upstream-symbol detection", "C++ names in, non-symbols out",
         lambda: all(map(_is_upstream_symbol,
                         ["extract3x3", "matrixCommon", "checkEmulationRequirements"]))
         and not any(map(_is_upstream_symbol,
                         # the correct deferrals this must stay silent on
                         ["XXH3", "json", "RHI", "COM", "to_json", "hlslpp"]))),
        ("qualified name credits the member", "Foo::bar defers bar, not Foo",
         lambda: _refused_symbol("ProfilingTimer::start") == "start"
         and _refused_symbol("Quat::dot") == "dot"
         and _refused_symbol("Float4ToRGBA16(float4 i, uint d)") == "Float4ToRGBA16"),
        ("deferral trigger fires and abstains", "refusals yes, incidental prose no",
         lambda: DEFERRAL.search("Does not port `matrixScale`")
         and DEFERRAL.search("**deliberately not ported**")
         and not DEFERRAL.search("a YUV-deferred Tile/Block contract")
         and not DEFERRAL.search("no deferred-selector rejection path")),
        # The rt64_preset_material.rs:196 false positive, reduced to its
        # shape: a survey sentence names a sibling module, then refers back
        # to it with a bare pronoun. Must be recognized as third-person --
        # the claim is about the SIBLING, not this module -- so
        # check_stale_deferrals skips it rather than evaluating `PresetBase`
        # against THIS crate's port surface.
        ("third-person survey is recognized", "pronoun's antecedent is a NAMED sibling module",
         lambda: (lambda text=(
             "the closest sibling `rt64_preset_draw_call_match.rs` defines "
             "`DrawCallKey`, `DrawCallMask` -- none preset-material-adjacent, "
             "and it deliberately does not port `PresetBase` either."
         ): (
             (probe := DEFERRAL.search(text)) is not None
             and THIRD_PERSON_SUBJECT.match(
                 re.split(r"(?<=\s)\(|--|—|,\s+(?:and|but)\s",
                          text[:probe.start()])[-1]
             ) is not None
             and _surveys_another_module(
                 text, text.find("it deliberately"), "rt64_preset_material.rs"
             )
         ))()),
        # The DANGEROUS twin: a genuine first-person deferral that happens to
        # name another module too, but AFTER the verb ("this module does not
        # port X, which lives in other.rs"). A careless discriminator keyed
        # only on "another .rs file appears somewhere in this sentence" would
        # silence this -- it is a real, live deferral and must still be
        # findable. THIRD_PERSON_SUBJECT must reject its subject clause
        # ("This module", not a bare pronoun), which is the guard that keeps
        # check_stale_deferrals looking at it.
        ("first-person deferral naming another file still fires", "the case a careless rule would silence",
         lambda: not THIRD_PERSON_SUBJECT.match(
             re.split(
                 r"(?<=\s)\(|--|—|,\s+(?:and|but)\s",
                 "This module does not port `X`, which lives in `other_module.rs`."[
                     :DEFERRAL.search(
                         "This module does not port `X`, which lives in `other_module.rs`."
                     ).start()
                 ],
             )[-1]
         )),
        # The SECOND danger, reduced from the real rt64_preset_scene.rs:305
        # site: a bare pronoun subject ("It does not port `PresetLibrary`")
        # is NOT by itself proof of a third-person survey -- "It" there
        # carries over from an earlier bullet's "This module is not wired
        # in", so it is first person. A bare pronoun alone (condition 1)
        # must NOT be enough; _surveys_another_module's antecedent scan
        # (condition 2) is what correctly finds no OTHER module's `.rs` cited
        # in this bullet's own run and so reports false -- the deferral stays
        # live.
        ("bare pronoun without a named sibling still fires", "It != a survey just because it's a pronoun",
         lambda: not _surveys_another_module(
             "- This module is not wired in: `lib.rs` declares it `mod`. "
             "It is a characterization surface. "
             "- It does not port `PresetLibrary`'s `load`/`save`.",
             (
                 "- This module is not wired in: `lib.rs` declares it `mod`. "
                 "It is a characterization surface. "
                 "- It does not port `PresetLibrary`'s `load`/`save`."
             ).rfind("- It does not port") + 2,
             "rt64_preset_scene.rs",
         )),
    ]
    bad = [name for name, why, fn in cases if not fn()]
    for name in bad:
        print(f"  SELFTEST FAIL: {name}")
    if bad:
        return 1
    print(f"lint-docs selftest: {len(cases)} checks can fail correctly")
    return 0


def _run_section_anchors() -> None:
    for e in check_section_anchors():
        where, _, msg = e.partition(": ")
        fail(where, msg)


def _run_symbol_citations() -> None:
    for e in check_symbol_citations():
        where, _, msg = e.partition(": ")
        fail(where, msg)


def _run_agents_triggers() -> None:
    for e in check_agents_triggers():
        where, _, msg = e.partition(": ")
        fail(where, msg)


def main() -> int:
    if "--selftest" in sys.argv:
        return selftest()
    for fn in (check_conflict_markers, check_refs, check_readme_crates, check_env_vars,
               check_closed_roadmap_items, check_doc_hashes_are_tested,
               check_completeness_recipe, check_rt64_feature_inventory,
               check_rt64_port_authority, check_rt64_render_measurement,
               check_rt64_port_inventory,
               check_rt64_port_parity,
               check_rt64_platform_certification,
               check_private_input_admission,
               check_base_renderer_matrix,
               check_rt64_port_dashboard,
               check_generated_validators,
               check_knob_registry,
               check_stale_deferrals,
               check_scripts,
               _run_agents_triggers,
               _run_section_anchors,
               _run_symbol_citations):
        fn()
    if warnings:
        print(f"lint-docs: {len(warnings)} warning(s)\n")
        for w in warnings:
            print(f"  {w}")
        print()
    if errors:
        print(f"lint-docs: {len(errors)} error(s)\n")
        for e in errors:
            print(f"  {e}")
        return 1
    print(f"lint-docs: clean ({checked} refs across {len(docs())} docs)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
