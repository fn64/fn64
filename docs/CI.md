# CI: what runs where

fn64 is not a macOS program. Only Metal, CoreAudio and AppKit code is macOS-bound, and
`ci.yml`'s macOS job covers just that. Everything else is built and tested on Linux, on
hosted Windows for the targeted NTFS storage job in `portable-tests.yml`, and on Windows in
the local Studio VM and a manual x64 packaging workflow (see below).
fn64 lands from local branches (`scripts/land.sh`); GitHub CI provides the Linux and Windows
NTFS storage signal on `main` and gates standing landings via `scripts/land-train.py check-ci`
(which refuses when the latest completed authoritative main CI run is red, with
`--allow-red-ci` / `FN64_ALLOW_RED_CI=1` strictly for CI-recovery commits). Read the full
summary with `scripts/ci-main-status.sh`.

## Workflows

| Workflow | Runs on | What it proves |
|---|---|---|
| `ci.yml` `cargo nextest (workspace)` | Linux (5 workspace shards + `standalone nextest`) | default features, whole workspace (`scripts/ci-feature-lanes.py workspace --shard`), standalone tool tests (`tools/stage-d`, `tools/motion-metal`), `hardware-suite.py` (Studio), and `flagship-card.py` (Studio) |
| `ci.yml` `clippy`, `doc-drift lint`, `policy and script tests`, `corpus and gate fixtures` | Linux | workspace + feature clippy, standalone tool checks, doc drift, policy/lint checks, lane coverage lint, and script/corpus fixture suites |
| `ci.yml` `desktop build & test (macos-latest)` | self-hosted Studio (paused on GitHub while no `fn64-studio` runner is registered; opted in via `workflow_call` input `run_macos: true`) | macOS-bound code only (see the macOS audit); steps stay defined in `ci.yml` because `scripts/pipeline-ci-steps.py` extracts them for Studio's `local-gate.sh` and `main-watch.py` |
| `release-windows.yml` | Windows x64, manual dispatch only | native write tracking, picker and replay tests, release link and audited unsigned preview zip |
| `release-preview.yml` | macOS arm64, Windows x64, Linux x64, manual dispatch only | builds, audits and attaches unsigned 3-platform preview archives and `SHA256SUMS.txt` to a GitHub Release (draft prerelease by default) |
| `portable-tests.yml` | Linux + `windows-latest` (`Windows NTFS storage`) | every portable crate x feature configuration on Linux (with `render-wgpu` sharded 5 ways, `shell-ui` sharded 2 ways, `feature-build` sharded 3 ways, 45-minute timeout), plus the required `Windows NTFS storage` job on `windows-latest` (30-minute timeout) |
| `scheduled-main.yml` | same as the two rows above | `ci.yml`, `portable-tests.yml` (including `Windows NTFS storage`), and Linux `sanitizers` (`scripts/check-sanitizers.py`: Miri, TSan, ASan) on main's HEAD every 3 hours, in its own concurrency group (see "Scheduled main CI") |
| `portable-nightly.yml` | Linux | `#[ignore]`d slow and GPU tests, depth-2 feature powerset |
| `rt64-oracle.yml` | Linux | the RT64 C++ oracle and the `rt64` feature family. The nightly gate has never passed (#310) and runs as `known-failing (tracked)`: it stays red and is reported as TRACKED by `scripts/ci-main-status.sh`, not as main's health |

When diagnosing a generated-code differential failure, pin the revision and
rerun `scripts/cargo-slot.sh nextest run --workspace` with a fresh, dedicated
`CARGO_TARGET_DIR`. The differential tests link emitted code against libraries
in the target directory. Mixing feature sets there can select a stale library.

## Scheduled main CI

Every push cancels the in-progress `ci.yml` run, so during a landing burst no run on main reaches its
nextest and macOS jobs. `scheduled-main.yml` calls `ci.yml` and `portable-tests.yml` (both have a
`workflow_call` trigger) and runs the Linux `sanitizers` job (`scripts/check-sanitizers.py`: `--self-test`,
`--list`, and live `miri`, `tsan`, and `asan` suites on nightly with `rust-src` and `miri`) on main's HEAD
at minute 17 of every third hour. Its concurrency group
(`scheduled-main`, and `ci-schedule-...` inside the called workflows) is separate from the push groups and
never cancels in progress, so pushes cannot cancel it. The jobs and lanes are the same as for a push
(including the targeted `Windows NTFS storage` job in `portable-tests.yml`), plus the scheduled sanitizer
job, which also runs `scripts/test-local-gate-scope.py` against the real CI commands and
required portable matrix. The broad Windows portable matrix remains paused. The `report` job waits on `[ci, portable, sanitizers]`
and runs `scripts/ci-scheduled-report.py`: a failed job whose name does not
contain `known-failing` opens the issue "Scheduled CI failed on main", or comments on the open one. A clean
run never closes it. `scripts/ci-main-status.sh` lists the workflow with the others, with the tracked lanes apart.
`desktop-platforms` is skipped on GitHub unless a `workflow_call` caller passes `run_macos: true` (while no
`fn64-studio` self-hosted runner is registered; Studio already runs those steps locally on every landing via
`local-gate.sh` and `main-watch.py`). Before gating or enqueueing, `scripts/land.sh` runs
`scripts/land-train.py check-ci` across `scheduled-main.yml`, `ci.yml`, and `portable-tests.yml` (push
workflows are queried with `--event push` and strictly filtered to `event == "push"` so manual dispatches
or PR runs cannot shadow push CI, while `scheduled-main.yml` keeps `schedule` and manual dispatches): a
newer green `scheduled-main.yml` run supersedes older push-triggered runs, and symmetrically an older-SHA
`scheduled-main.yml` failure whose `sanitizers` job explicitly succeeded and whose failed jobs were strictly
`conclusion == failure` push-covered `ci / ...` or `portable / ...` jobs (never missing/cancelled/skipped/failed
`sanitizers`, timeouts, startup failures, unreadable job lists, or failures on current `origin/main` HEAD) is
superseded once both push `ci.yml` and `portable-tests.yml` are green on a strictly newer descendant commit
(verified via git ancestry when commits are locally present). Standing landings still fail
closed on genuine red CI or `gh` query errors, and CI-recovery commits override explicitly with `--allow-red-ci`
or `FN64_ALLOW_RED_CI=1`.

## Generic behavior only (per-ROM lint)

`ci.yml`'s `doc-drift lint` job and the local gate run `scripts/lint-per-rom.py`. It fails non-test
Rust that branches on ROM identity: a 64-hex SHA-256 literal as a match arm or comparison operand,
a ROM header field (game code, name, CRC1/CRC2, cart id, title id) compared to a nonzero literal or
matched on, or an IPL3 digest outside the allowlisted module. The message is "per-ROM behavior is
not allowed; fix the hardware/OS model generically (see docs/CLEAN-ROOM.md)". Verification such as
`rom_sha256 != expected` is not flagged. The only allowlist is the IPL3 boot-chip digest table in
`.github/ci/per-rom-allowlist.json`; do not add another entry to get a change through. The rule and
its reasoning are in `docs/CLEAN-ROOM.md#generic-behavior-only`.

## Guest-reachable panics (guest-panic lint)

`ci.yml`'s `scripts` job and the local gate run `scripts/test-lint-guest-panics.py` and
`scripts/lint-guest-panics.py`. The lint counts non-test `panic!`, `unwrap`/`expect` and `assert`
sites in the hardware/device paths listed in its docstring. A site needs a `// host-invariant:`
reason or a matching per-symbol count in `.github/ci/guest-panics-baseline.json`. Counts only
shrink: `--write-baseline` lowers them, and raising one needs `--allow-raise` plus a reason in the
commit message.

## Unjustified unsafe sites (unsafe-safety lint)

`ci.yml`'s `scripts` job and the local gate run `scripts/lint-unsafe-safety.py --self-test`,
`scripts/lint-unsafe-safety.py`, and `scripts/check-sanitizers.py --self-test` in the light step
stream. Every `unsafe {` block or `unsafe fn` in hand-written `crates/*/src` sources needs an
adjacent `// SAFETY:` comment within three preceding lines (or a `# Safety` rustdoc section on
`unsafe fn`), or must stay at or below its per-file count in `.github/ci/unsafe-safety-baseline.json`.
Unlisted files and zero-site crates have an implicit baseline of 0 and fail immediately on any new
unjustified site. Lowering a file's count passes CI and prints a notice encouraging `--write-baseline`
to lock in the lower count; `--write-baseline` refuses to raise any file's count unless `--allow-raise`
is passed. Live Miri, TSan, and ASan suites run on Linux in `scheduled-main.yml` rather than push-time
`ci.yml`.

## No retail titles (title lint)

`ci.yml`'s `doc-drift lint` job and the local gate run `scripts/lint-clean-room-names.py`. It matches
tracked file content and paths against a private title denylist (not in git) and fails on any hit
beyond the ratchet in `.github/ci/clean-room-names-baseline.json`. It fails closed when the denylist is
missing on the Studio; on GitHub-hosted runners it skips with a notice. Cold run about 35 s, warm 0.2 s
(a per-content cache sits beside the denylist). `docs/compat.toml` and `docs/COMPATIBILITY.md` are exempt.
Rule, generator and ratchet: `docs/CLEAN-ROOM.md#no-retail-titles-in-git`.

## Hardware test suite

`scripts/hardware-suite.py` runs the pinned hardware test ROM (n64-systemtest, MIT) on fn64 and compares
every test with `.github/ci/hardware-suite-baseline.json`. The gate runs it when `fn64-boot-harness`,
`fn64-session` or a crate they depend on changed, and in a full gate, which any change to the script or to
`tools/k10-probe` asks for. `--fast` leaves it out. It fails when a test newly fails,
when a test no longer runs, and when fn64 stops earlier than before. Newly passing tests are printed and
do not fail: record them with `scripts/hardware-suite.py --write-baseline` in the same commit as the fix,
or a later regression of them goes unnoticed. `--write-baseline` refuses a regression unless
`--allow-regression` is given.

The ROM is private (`docs/CLEAN-ROOM.md`). The script expects it in
`~/.local/state/pm/fn64-corpus-audit/systemtest/` or at `$FN64_SYSTEMTEST_ROM`, and
`tools/ares/fetch-systemtest.sh` puts it there. A missing ROM fails the gate, except on GitHub-hosted
runners, where the step skips with a notice, and with `FN64_HARDWARE_SUITE=skip` on a host without it.
Exit 3 means the host time limit cut the run short: run it again, it is not a test result.

By hand: `scripts/pipeline-slot.sh -- python3 scripts/hardware-suite.py`. The suite's text goes to
`<target>/hardware-suite/text.log` and the probe's log, with any panic, to `probe.log` beside it.

`--exact-cache` runs the same ROM with the bytes of the CPU caches
([HARDWARE-AMBIGUITY](HARDWARE-AMBIGUITY.md#58-contents-of-the-caches)), which play does not have, and
compares with `.github/ci/hardware-suite-exact-baseline.json`. It steps every word and took 3 to 4 minutes on
the Studio, so the gate leaves it out. Run it by hand after a change to `primary_cache.rs`, `cpi.rs` or
`step.rs` in `fn64-cpu-runtime`. Its output goes to `<target>/hardware-suite-exact/`.

## Worktrees: keep one per lane, switch branches inside it

A new worktree starts with an empty `target/`, so its first gate is a cold build of the whole workspace (6 to 13 GB
and most of a gate's wall time). A lane keeps **one long-lived worktree** and moves between tasks with
`git switch -c <branch> origin/main` inside it; `target/` stays warm and an incremental gate rebuilds only
what changed. Create a new worktree only for a task that must run beside another (for example one worktree
is gating in `land.sh` and you need to keep editing: a gate holds its worktree for 15 to 25 minutes, so do not edit or
switch branches there until it prints `landed`). Keep that second worktree too and reuse it, instead of making one
per task. Remove a worktree only after checking it is clean, its commits are on `origin/main` (patch-equivalent counts:
`git cherry origin/main HEAD` shows no `+` lines) and nothing runs in it; never delete one by age.

Why sccache does not cover this (measured on the Studio, 2026-12-15, one 5-crate `cargo check` per worktree into a
fresh target dir against the shared cache): registry crates are shared across worktrees (about 135 hits per
run), but each run still missed about 8 workspace crates that were unchanged, because the compile key includes the
worktree's absolute source path, plus about 16 more when the target dir path differed. `-C metadata` is the
same across worktrees, so the path is the whole cause. `--remap-path-prefix=$PWD=...` in `RUSTFLAGS` does not help: the
flag carries the worktree path, so it changes the key per worktree and every request missed. `profile.*.trim-paths` would,
but it is unstable in the pinned toolchain (1.100.0). Warm per-lane targets are the fix that exists today; the overall
sccache hit rate (about 55%) is also lowered by the 53k calls sccache cannot cache (bin, proc-macro and
build-script crates).

### Shared local sccache in `scripts/cargo-slot.sh`

`scripts/cargo-slot.sh` auto-wires `sccache` (fail-open) whenever `sccache` is on `PATH` and
no caller-supplied `RUSTC_WRAPPER` is set:

* `FN64_SCCACHE=off` (or `0`/`false`/`no`): disables sccache and exports `RUSTC_WRAPPER=""` so
  even a global `~/.cargo/config.toml` `rustc-wrapper` is bypassed.
* `RUSTC_WRAPPER` / `CARGO_BUILD_RUSTC_WRAPPER`: preserved verbatim when already set in the
  environment (including `""`).
* `SCCACHE_DIR`: defaults to `${FN64_BUILD_ROOT:-/Volumes/External/fn64-builds}/sccache` when
  that directory exists (Studio's warm shared cache), else `/Volumes/External/sccache` when
  `/Volumes/External` is mounted, else `${XDG_CACHE_HOME:-$HOME/.cache}/fn64-sccache`.
* `SCCACHE_CACHE_SIZE`: defaults to `40G`.
* Cross-compile safety: `xwin` subcommands, `--target *windows*`, and `CARGO_BUILD_TARGET`
  containing `windows` are left untouched (no forced `RUSTC_WRAPPER`). When `sccache` is absent
  from `PATH`, `cargo-slot.sh` fails open silently.

## Fast non-Rust local gate scope

When a branch changes strictly non-Rust files (only `.github/workflows/*.yml|*.yaml`,
`scripts/**` excluding hardware, feature-lane, tool-workspace and motion drivers and compiled sources, `docs/*.md|*.txt`
excluding `docs/rt64/**` and `docs/compat.toml`, top-level `*.md`/`*.py`/`*.sh`/`*.yml`/`*.yaml`,
or `inert_first` CI data, with zero workspace-crate, Cargo, C/C++/ObjC, shader, vendor, or
crate-referenced changes), `scripts/pipeline-affected.py` resolves `mode: "non-rust"` and
`scripts/local-gate.sh` (without `--full` / `--exhaustive`) runs a fast (~2–3 min) non-Rust gate:

* Runs all `ci.yml` Python lints. Script and CI edits also run the gate self-tests (`lint-docs.py`,
  `lint-clean-room-names.py`, `lint-per-rom.py`, `knob-registry.py`, `test-land-train.py`,
  `test-sync-main.py`, `test_runtime_*.py`, `test-pipeline-slot-jobs.py`,
  `pipeline-ci-steps.py --self-test`, `land-train.py --self-test`, `main-watch.py --self-test`,
  plus `scripts/test-local-gate-scope.py`).
* Skips all Cargo compilation, `cargo-hack`, standalone tool workspaces, feature lanes, no-op
  rebuild checks, and Windows MSVC cross-checks.
* Records a scoped non-Rust receipt (`scope: full`, `exhaustive: false`, `non_rust: true`)
  accepted by plain `scripts/land.sh` (`has-receipt`), while both `scripts/land.sh --full`
  (`has-receipt --full`) and `scripts/main-watch.py` (`has-receipt --full --exhaustive`) reject
  it so explicit full gates and post-land exhaustive verification still run Rust checks.
* Any Rust, Cargo, C/C++, shader, vendor, crate-referenced, or unclassified file — or passing
  `--full` / `--exhaustive` explicitly — requires the Rust gate.

## Windows CI

The broad Windows portable matrix remains paused as of 2026-12-14 (`paused_oses` in
`.github/ci/feature-lanes.json`). On every push, PR, and `scheduled-main.yml` run,
`.github/workflows/portable-tests.yml` runs a required targeted **`Windows NTFS storage`**
(`windows-storage`) job on `windows-latest` (`timeout-minutes: 30`) that executes
`fn64-save-format`, `fn64-render-wgpu` `texture_pack::*`, and `fn64-shell` `cli::*config*`
on real NTFS and gates `portable tests (all)`. Full Windows x64 preview testing and
packaging run via [the manual desktop workflow](../.github/workflows/release-windows.yml),
which never runs on push, PR, tag or schedule. See [Windows packaging](RELEASE-DESKTOP.md#windows-x64-preview)
for the audit boundary and physical PC checks. It does not change the portable matrix.

Every dispatch runs the tests, links the release executable, audits the zip
and writes its SHA-256 and size in bytes to the job summary. The boolean
`upload` input defaults to `false` and controls only the artifact upload.
In this public repository, **any signed-in GitHub user can
[download an uploaded zip](https://docs.github.com/en/actions/how-tos/manage-workflow-runs/download-workflow-artifacts)**.

[The Windows test runner](../scripts/windows-test-filter.py) counts passing
libtest lines per filter. A missing, ignored or renamed test cannot count as
a pass. Minimum totals are 3 CPU invalidation, 4 native allocation and write
tracking, 13 ABI unit, and 10 shell tests. The native allocation suite compares
random writes against full scans and requires dirty spans on every valid
capture. ABI tests inject query and reset failures and force a second thread
to write immediately after a query. Only the test binary intercepts those
calls. The shell suite checks system FXC lookup after DLL search restrictions,
the child working directory and empty profile arguments. Python runs in UTF-8
mode throughout the Windows job.

The Windows lanes did not go anywhere. `feature-lanes.json` lists them under `paused_oses`
(`oses` is what runs on push); the matrix never emits them, but the coverage lint still checks both
lists, and a tracked entry for `windows-latest` still needs an issue number. The full `scripts/local-gate.sh` runs
`cargo check --workspace --target x86_64-pc-windows-msvc` on the Studio, so Windows compile errors
still stop a landing (it does not link or run tests; `--fast` skips it, and a host needs
`rustup target add x86_64-pc-windows-msvc`). `scripts/ci-main-status.sh` never depended on a Windows job. Every Windows issue stays open; pausing
the runs mutes the per-push noise and does not make a Windows bug go away.
To re-enable, move `windows-latest` from `paused_oses` back to `oses`, restore it in
`portable-nightly.yml`'s matrix, and point the jobs at the fn64-studio-win runner.

On macOS the relay's native TLS dependency also compiles C during this check.
Install LLVM with `brew install llvm` or put `clang-cl` and its sibling
`llvm-lib` on PATH. Install `cargo-xwin` with `cargo install cargo-xwin --locked`
and provision its default CRT and Windows SDK once with
`scripts/cargo-slot.sh xwin check -p fn64-relay-local --target x86_64-pc-windows-msvc`.
The Windows step uses `~/Library/Caches/cargo-xwin/xwin` by default.
Set `FN64_XWIN_ROOT` to a different directory containing `crt/include` and
`sdk/include` if needed. The gate uses the installed headers without pinning
an SDK version. Only the Windows check receives these compiler settings.

## Lanes are data

`.github/ci/feature-lanes.json` lists every lane, the cargo command lines in it, and the operating
systems it runs on (`oses` per push and `paused_oses` outside the matrix). `scripts/ci-feature-lanes.py` runs a lane, emits the workflow matrix, and lints
coverage: every workspace crate must be in a test command, and every non-default feature must be
tested or listed under `excluded` with a reason. Adding a feature to a crate without a lane fails
`doc-drift lint`. `scripts/local-gate.sh` runs the same lanes on the local host. A lane's `local` field says
where: `full` runs in the full gate only, `fast` also in `--fast`, and `never` only on GitHub.
No lane is `fast` today. The four feature-configuration lanes (`cpu-runtime`, `abi`, `harness`,
`discover`) were, and across the 13 train gates from 09:30 to 12:40 on 2026-12-15 they took a
mean of 135 s and up to 323 s of a 98-707 s `--fast` gate. A branch's own gate before landing
runs them, except what `affected_gate` leaves out of an affected-scope gate (below), and
main-watch's `--full` gate runs every lane on every new `main`, then bisects and reverts. A feature configuration broken only by two lanes together reaches
`main` and stays there until that pass, as a workspace test failure already does.

The ABI lane runs the cross-backend tests in `fn64-render-conformance`. Run
`cargo nextest run -p fn64-render-conformance --test abi_render --test determinism_gate --test session_teardown`
for the default set. The same command accepts `--features recomp-rs` or
`--features dynamic-mapped-runtime,issue-clock-test`. The field-cost lane also selects the
drawing-join case. The conformance driver supplies the concrete renderers and registers the
tests under their original names. The ABI's `render-test-support` feature keeps fixtures that
need private dispatch state inside the ABI, with no dependency on wgpu. Cargo can enable ABI
features through another member in a workspace run, so the ABI controls registration of
feature-specific cases.

Nextest starts the shell's covered-window child and long save-history tests early so their
waits overlap other tests. The window timing and child-process checks remain in the test.

A lane's `affected_gate` field says what an affected-scope gate (one that gates only the changed
crates and their reverse dependencies) does with it: `run`, the default, `shadow` or `skip`. A shadow lane
still runs and can still fail the gate. Each of its commands also adds a line (run id, HEAD,
command, seconds, exit status) to `affected-shadow.jsonl` in `<git-common-dir>/fn64-gate-runs/`.
`python3 scripts/ci-feature-lanes.py shadow-report` prints, over those gates, the seconds the
lane took (total, p50, p90) and each gate where it failed: what skipping the lane would save, and
what main-watch would then have caught only after landing. `feature-build` is the one shadow lane.
Only commands selected by the [affected path rules](PIPELINE.md#affected-crates-scope) contribute
to shadow timings. Explicit `local-gate.sh --full` runs the same exhaustive set as main-watch.
A full-scope gate runs every lane as an ordinary step and records nothing in the ledger. A
`skip` lane does not run in an affected-scope gate, and `rt64-characterization` is the one. The
workspace test run also leaves out a skipped lane's crates, unless the branch changed them
(docs/PIPELINE.md, "Affected-crates scope").

A command takes `affected_gate: skip` too, for a feature combination that only full-scope gates
run. The receipt lists it as `<lane>:feature-combos`. The lint allows it only on a test command
with a feature flag, never on one that turns on `dynamic-mapped-runtime` (by name, through
`--all-features`, or through another crate's feature), and only when the same lane keeps that
crate's default configuration. GitHub CI and the nightly ignore `affected_gate`. Its receipt lists it under `skipped_lanes`
with `watcher_owed: true`: main-watch's `--full` gate owes that lane on the landed `main`. Only an
affected-scope receipt may carry `skipped_lanes`. Such a receipt counts only while main-watch is
alive, never for `has-receipt --full`. `land-train.py` refuses to write or accept a full-scope
receipt that lists skipped lanes. A replay of a saved plan (`FN64_GATE_PLAN`) runs a `skip`
lane, and the lint refuses `skip` on a `fast` lane (the train's gate would land without it) and
lane names other than lower-case letters, digits and dashes.

Lanes: `render-wgpu` (5 shards with 3 dedicated isolated tests, `host-gpu-tests` under Lavapipe on
Linux and WARP on Windows), `render-rest`, `rt64-characterization`, `cpu-runtime` (every feature
configuration), `abi`, `harness`, `discover`, `shell-ui` (2 shards: shard 1 runs `field-costs` and
`motion-qualification`; shard 2 runs `fn64-ui`, `runtime-rom`, and `wasm-extensions`), `build`
(`cargo build --workspace --all-targets`), and `feature-build` (3 shards,
`cargo hack check --each-feature --all-targets`).

The nextest `ci` profile has no retries. On Linux the heavy host replay, widescreen,
motion and depth tests share one nextest slot per shard. Each Lavapipe process
compiles shaders and runs its own worker pool even with `LP_NUM_THREADS=2`.
On macOS the three GPU-backed motion qualification tests also share a slot
to avoid competing for the 250 ms worker wait during Metal startup.
Headless field and motion tests on CPU adapters use the renderer's bounded
60-second poll budget. Live presentation deadlines stay unchanged.

Nextest stops a hung test after five minutes. On Linux, four multi-device replay
and depth comparisons and the 600-field motion isolation test have a 15-minute
limit in `.config/nextest.toml`. The runner kills a command after 25 minutes.
All `portable` and `known-failing` matrix jobs (including sharded `render-wgpu` and
`shell-ui` shards) use a uniform 45-minute timeout; `windows-storage` uses 30 minutes.

### Known failures are tracked, not hidden

A failing configuration goes in the command's `tracked` list with a GitHub issue number
(the lint rejects an entry without one). The required job then runs everything else, and the
`known-failing (tracked)` job runs exactly the tracked part and stays red until the bug is fixed.
An entry with `tests` (exact names) tracks a few tests; one with a `tests_file` tracks a long list;
one with neither tracks the whole command on that OS. Free-form filters are rejected by the lint,
because a substring could move a new, unrelated failing test out of the required job. `os: "local"` also drops the part from `local-gate.sh` when the
bug reproduces on macOS, so a known bug cannot block every landing. Fix the bug, delete the entry.

Do not add `#[ignore]`, `continue-on-error`, or a test filter to make a required lane pass. Open an issue
labelled `cross-platform` plus `linux` or `windows`, then add the tracked entry. The `known-failing` job
itself in `.github/workflows/portable-tests.yml` is the one narrow `continue-on-error: true` exception:
tracked failures are already excluded from `portable tests (all)` and tied to GitHub issues, so keeping
them non-fatal on that job preserves visibility without poisoning the workflow conclusion to red when every
required lane is green.

## Stopping a gate, and telling a kill from a failure

Lanes share one host. `pkill -f scripts/local-gate.sh` (or `land.sh`, `cargo`, `nextest`) kills
every lane's process with that name, which is how one lane's gate got a SIGTERM from another.
Kill only your own PIDs or process group.

The merge train kills what an earlier train left working in its worktree (`evict_worktree` in
`scripts/land-train.py`). It matches only this user's processes whose cwd, after realpath, is
the train worktree or below it, and reads each one's cwd again immediately before the kill,
so a pid that left or was reused before that read is skipped (macOS has no pidfd, so the two
calls leave a short window). It never touches pid 1, itself, its ancestors or its own process
group; it refuses a train worktree, or its `fn64-land-train` parent, that is a symlink; a
leftover it may not signal fails the eviction at once; and a round that matches more than
`EVICT_MAX` (64) kills nothing and fails loudly. Members of the gate
group that `gate.json` names, working outside the worktree, are reported and left alone: that
group id may belong to anyone by then.

Mutation or fault testing of code that kills or deletes runs only against injected fakes (a
fake process table, a kill that only records), never on a live host: a mutant of the train's
worktree match once SIGKILLed every process of the user on Studio.
`land-train.py --self-test-evict` runs eviction's guards that way.

`scripts/pipeline-gate-run.py` wraps every `local-gate.sh` and `land.sh` run:

* The gate runs in its own process group. `<git-common-dir>/fn64-gate-runs/<holder>.pid` holds
  the group id on its first line (then the supervisor pid, start time and command). Stop exactly
  your gate with `kill -TERM -- -"$(head -1 "$(git rev-parse --git-common-dir)/fn64-gate-runs/<holder>.pid")"`.
  The holder is `--holder` (land.sh) or `--holder` / `$FN64_LANE` / the branch name (local-gate.sh).
* On a signal stop it prints one `[gate-run]` line and exits 128+N: either "delivered to the gate
  supervisor" (someone ran kill/pkill or pressed Ctrl-C), or "killed by SIGNAL sent directly to it"
  (the gate was signalled without going through the supervisor: an external kill, OOM, timeout), or
  "exited 128+N" (a process inside the gate was killed). None of these is a test failure.
* Leftover children of a killed gate are SIGKILLed; the pidfile is removed on exit.
* The light-step stream (`scripts/gate-light.py`) leads its own process group and is the one
  owner of what its steps start. It ends that group (SIGTERM, then SIGKILL after 3 s) when it
  finishes, when the gate's exit trap creates its stop file, or when the gate shell is gone
  (a SIGKILLed shell runs no trap). The gate never signals the stream by pid; its exit trap
  waits for the stream to exit, which happens only once that group is swept. A missing rc file
  fails the gate (`gate-light.py verdict`). A step that starts its own session or process group is outside
  the sweep.
* Per-step wall time goes to `<holder>.timings.jsonl` beside the pidfile, one
  `{"run", "mode", "step", "wall_s", "cpu_s", "exit"}` line per step (feature-lane commands count as
  their own steps), written by `scripts/gate-timings.py`. `cpu_s` is the step's reaped process
  tree; compiles the sccache server runs for it are not in it (next bullet). The file is emptied when a run
  starts and kept after it ends; `local-gate.sh` prints the ten slowest steps on exit. Timing
  is best effort: a record that cannot be written prints a warning and never changes a gate result.
  A holder with characters the file name replaces gets a hash suffix, so `feat/a` and `feat_a`
  get separate files (holder names differing only in case still share one on APFS).
  A self-test the gate runs clears these variables first, so its fixture steps never land in
  the gate's file; `scripts/test-gate-self-test-timings.py` runs every one with a live file and
  checks it stays empty. It reruns every fixture, so it is a full-gate step (light and
  full-only); the watcher's full gate catches a leak.

Each `local-gate.sh` run, standalone or started by land.sh, the merge train or main-watch, is
also recorded on its own (`scripts/gate_measure.py`). local-gate.sh re-execs once under
`gate_measure.py wrap`, after the supervisor and before the slot, so a standalone gate's pid is
still the supervisor's. The wrapper only measures: the gate is its child in the same process group
(for a standalone gate the wrapper leads it, as the pidfile's pgid; under land.sh, land.sh's
group). It passes on a stop that arrives before the gate exists and otherwise ignores stops
itself, since the group gets them. It exits with the gate's status (or dies of the same signal).
`ended.rc` is the gate's status, not the supervisor's: a gate that passes while its supervisor
is being stopped still records 0. Stop a gate through its group as above.
Records go to `<git-common-dir>/fn64-gate-runs/gate-events.jsonl`, kept across runs, one line
per event, a gate's events sharing a `key`: `queued` (holder, class, argv, head), `admitted`
(the build slot is held: target dir, jobs), `started` (mode and scope) and `ended` (exit status,
negative for a signal death, and CPU). The class is `land`, `train` or `watch` when land.sh, the
train or main-watch started the gate, else `standalone`. `ended.cpu` has `tree_s` (the gate's
reaped process tree), `compile_s` and `compile_procs` (compiles the sccache server ran for this
gate, matched every second by the `--out-dir`/`-o` path its own sccache client passed: a lower
bound, since a compile shorter than a poll is missed), and `server_all_s` (everything the
sccache server compiled over the same interval, for every gate and caller; macOS only).
`python3 scripts/gate_measure.py report [--hours N]` prints wait (queued to admitted), run
(admitted to ended) and CPU p50/p90 per class, mode and scope, then the merge train's landings
per hour and enqueue-to-push p50/p90 (each train result now records the entry's `enqueued` time
beside `at`, when it was resolved). A record that cannot be written
prints a warning and never changes a gate result. Self-tests clear these variables like the
timings ones, and `scripts/test-gate-self-test-timings.py` checks both files.

Nested runs are a pass-through, so `land.sh` -> `local-gate.sh` is one run with one pidfile.

## Runtime replay receipts

Enforcement starts **off**. Preflight and the train read `enforce` from
fetched main's `.github/ci/runtime-screen.json`. The lane cannot change
the rule for its own landing. While off, ordinary changes and replay
tooling need no runtime receipt or approval. Changing the switch, the
three verification modules (`runtime_main.py`, `runtime_receipt.py`,
`runtime_scope.py`) or the marked landing calls still needs a signed
decision. While enforcement is off, the protected source and import
lists can fall behind. A manual screen still refuses to issue a receipt
if it loads an unlisted module from the checkout. The tree that enables
enforcement must list every Stage D source and every loaded runner module.

With enforcement on, before spending a Cargo gate, `scripts/land.sh` checks the exact commit
after any Allow-Revert amendment against the fetched main. The procedure
and path rules are in [FAST-LOOP](FAST-LOOP.md#execution-regression-screen).
A complete passing screen covers one linear reviewed window. UI and
prose changes outside execution scope need no private inputs. A linear
restore of a prior first-parent main tree can skip replay after a logged
comparison of all in-scope paths, modes and object IDs. Shell changes are
in scope even though the Stage D binary does not execute shell code.
The synthetic tests run in the light stream and need no replay window.

The host-local HMAC covers the measured commits, both content hashes,
binary hashes, the pinned 341-input index, both guard sets, policy,
criteria, scorer, windows, CPU cap, report, diffs, candidate manifest
and previous failures on that content pair. Verification recomputes the
union of the panels, checks required resample counts and refuses stopped
runs. A runner, guard, index, policy, criteria or scorer change requires
the signed decision below. Neither `--skip-full-gate` nor a Cargo receipt
waives this check.

The train ejects merge commits and runs main's verifier on the actual
base and tip before push, including retries. An out-of-scope change can
retain replay evidence if both scoped trees still match and no in-scope
commit intervened on main. If only a prefix qualifies, the train checks
that prefix's own gate before landing it, then retries the remaining
entries against the new main. If no prefix has runtime coverage, the
train ejects the first lane and rebuilds the stack. Dependent lanes
are ejected too. Independent lanes still need their own gate and proof.

### Runner approvals

With enforcement on, the protected paths in `scripts/runtime_receipt.py` name the screen's
Python modules, probe build inputs, policy, criteria and guards. The
synthetic suite compares the list with loaded modules and probe sources.
A tooling-only change can land with a CoS signature. Any additional
in-scope change still needs a passing replay receipt. Guard removals
require approval even if a screen has already measured both panels.
The 341-input count still applies to a signed index change.
Edits to `scripts/land.sh` or `scripts/land-train.py` require a runtime
receipt. The marked runtime gate blocks in both files also require a
signature to change or remove. Main's protected `scripts/runtime_main.py`
owns the train's prefix verification and approval consumption.

Standalone `scripts/test_runtime_*.py` files are outside runtime scope.
The same applies to exactly three build tests in `scripts/` named
`test-probe-at-main.py`, `test-pipeline-slot-jobs.py` and `test-pipeline-build-root.py`.
A signed tooling fix can therefore land with its tests even if the screen
it repairs cannot run. Main's existing runner judges mixed changes with
main's policy, criteria and scorer. Both guard rotations still apply.
Land coupled probe-format and reader updates together as signed tooling
before screening runtime changes that rely on the new format. Schema 4
receipts supersede earlier screens and caches.

After fetching main, create a request using its verifier. Supply the
decision reference in `COS_DECISION`. The command prints the private path.

```sh
base=$(git rev-parse refs/remotes/origin/main)
head=$(git rev-parse HEAD)
git show "${base}:scripts/runtime_main.py" |
  python3 -I -S - "$base" "$head" --request "$COS_DECISION"
```

CoS reviews both commit IDs, the index digest and the decision reference.
Only CoS signs the exact JSON bytes, using an OpenSSH signing key held
outside the checkout. With the printed path in `request`, the signing
command is `ssh-keygen -Y sign -f "$COS_SIGNING_KEY" -n fn64-runtime-cos "$request"`.
Keep the adjacent `.sig` and request private. The verifier uses principal
`cos` in the host's separately provisioned OpenSSH allowed signers file
`~/.config/pm/fn64-cos.allowed_signers`. A missing trust file fails closed.

Preflight and the train read main's verifier and scope rules in isolated
Python processes. The request creates the private screen and approval
directories with mode 700, refusing an unsafe existing directory.
Approval expires after 24 hours on either the wall or monotonic clock.
Keep the digest-specific `.expired` record so a clock rollback cannot
revive an observed expiration. Renew after reboot if the monotonic
reading went backwards. Approval cannot follow a rebase or docs-only
movement. A stale approval ejects the uncovered front lane even if it
expires between preflight and consumption. Only the final gated prefix consumes
it, immediately before the push attempt. The train exclusively creates a
`.used` record containing the signed decision. A failed push also spends
it. For a retry or renewal, archive the request and signature outside the
active path, retain the spent record and obtain a fresh decision.

### First adoption only

The first landing of #1079 left enforcement off. Use normal `scripts/land.sh`
once main contains `scripts/runtime_main.py`. The transition script below
is only for a main that lacks the verifier.

Complete both replay benchmarks and the independent build comparison
before enabling enforcement. Reserve Studio replay windows. The launcher
always fetches its runner from origin/main. To benchmark a reviewed tip
before it lands, use a private origin from the clean reviewed branch.

```sh
set -eu
umask 077
tip=$(git rev-parse HEAD)
lab=$(mktemp -d)
git clone -q --bare . "$lab/origin.git"
git -C "$lab/origin.git" update-ref refs/heads/main "$tip"
git -C "$lab/origin.git" symbolic-ref HEAD refs/heads/main
git clone -q "$lab/origin.git" "$lab/check"
(
  cd "$lab/check"
  test "$(git rev-parse origin/main)" = "$tip"
  rc=0
  python3 scripts/runtime_screen.py --benchmark --base c80e932f5 --head 5665be425 || rc=$?
  test "$rc" -eq 1
  python3 scripts/runtime_screen.py --benchmark --base HEAD --head HEAD
)
```

Save both private reports. For the [historical benchmark](FAST-LOOP.md#guard-selection-and-historical-benchmark)
verify complete panels and both specified crash witnesses, including
0053. Exit 1 alone proves neither. Require complete panels, zero losses
and no inconclusive results on the same-commit run. Both arms of that
run share one binary. Verify two independent builds separately.

For #1079, CoS accepted the reviewer's isolated rehearsal with a stub
launcher and waived a separate full-gate rehearsal. The live landing
still required the full gate. After independent review and authorization,
reserve the train for this lane alone. Old main has no verifier. Its train
checks no runtime receipts or approvals for any lane in that batch.
If the branch is rebased after review, the reviewer of the rebased tip
compares the two series with
`git range-diff "$old_base..$reviewed_tip" "$new_base..$rebased_tip"`.
Once the reviewer confirms the changes match, set `REVIEWED_SHA` to the
new full commit ID. Otherwise keep the landing on hold. With no rebase,
use the full commit ID from the final review.

**Save this block as a bash script** outside the tracked files. From the
clean reviewed branch, export `REVIEWED_SHA` and run the script with
`bash`. Pasting the block into an interactive shell can close the shell
on refusal. The script disables the old launcher's re-exec for this
transition only and can push main.

```sh
set -eu
git fetch -q origin +refs/heads/main:refs/remotes/origin/main
base=$(git rev-parse refs/remotes/origin/main)
tip=$(git rev-parse HEAD)
if [ "$tip" != "${REVIEWED_SHA:-}" ]; then
  echo "First landing refused because REVIEWED_SHA is unset or differs from HEAD ($tip)." >&2
  exit 1
fi
if ! git merge-base --is-ancestor "$base" "$tip"; then
  echo "First landing refused because the reviewed tip is behind fetched main ($base)." >&2
  exit 1
fi
changes=$(git status --porcelain)
if [ -n "$changes" ]; then
  echo "First landing refused because the worktree has uncommitted files." >&2
  exit 1
fi
verifier=$(git ls-tree "$base" -- scripts/runtime_main.py)
if [ -n "$verifier" ]; then
  echo "First landing refused because main already has the verifier. Use scripts/land.sh." >&2
  exit 1
fi
launcher=$(mktemp)
trap 'rm -f "$launcher"' EXIT
git show "${base}:scripts/land.sh" > "$launcher"
FN64_GATE_RUN=1 bash "$launcher" --full
git fetch -q origin +refs/heads/main:refs/remotes/origin/main
test "$(git rev-parse refs/remotes/origin/main)" = "$tip"
```

#### If the first landing stops partway

The train can land under a different SHA if main moves while it waits.
The final comparison then exits 1. A stop just after the push can also
leave a successful landing. Fetch again before attempting a retry.

```sh
git fetch -q origin +refs/heads/main:refs/remotes/origin/main &&
  git rev-parse refs/remotes/origin/main &&
  git ls-tree refs/remotes/origin/main -- scripts/runtime_main.py
```

After a successful fetch and inspection, compare the printed main SHA
with main immediately before the attempt.

* **Verifier present.** It landed. Do not rerun the script. Compare
  main's commits with the reviewed series and resume normal `scripts/land.sh`.
* **Verifier absent, main unchanged.** Diagnose the first failure. If
  the reviewed change needs a fix, get the new tip reviewed. Once the
  cause is resolved, retry the script with the reviewed tip.
* **Verifier absent, main moved.** Stop and rebase. Have the reviewer
  confirm the range-diff, update `REVIEWED_SHA` and reserve the train
  again before retrying.

#### Enabling enforcement

Before enabling enforcement, confirm the frozen queue is ready, the
two benchmarks meet the criteria above, the two real builds match
and the replay budget fits six hours per day.
Have CoS provision the signer and trust file. Verify the operator owns
`runtime-screen` with mode 700. Land the switch edit with the exact
signed approval above. The new rule applies to the next train.

#### Emergency rollback of #1079

If adoption breaks landing, reverting the switch and verifier through
`scripts/land.sh` still needs a CoS signature even with enforcement off.
The automatic revert by main-watch uses the same path. If that path is
unavailable, **only CoS can authorize the direct push below**. The
original landing authorization does not cover rollback.

Get separate CoS authorization before starting. Use a clean worktree.
These boundaries cover the 22 commits that landed alone. Check main's
log first. If the IDs differ, identify the actual
boundaries. If other lanes are interleaved, revert only the 22 adoption
commits, newest first. Keep separate revert commits so the stale-copy
check can recognize them.

```sh
set -eu
OLD=155d6d8830befa1b8ebc7b01eef8a3f83a2826d0  # main commit before adoption
NEW=4cc33a10545a2ffeac85abc685d5d7c16dc494e5  # last commit in the adoption train
git fetch -q origin +refs/heads/main:refs/remotes/origin/main
git merge-base --is-ancestor "$NEW" refs/remotes/origin/main
git switch -c way-back-1079 refs/remotes/origin/main
git revert --no-edit "${OLD}..${NEW}"
git diff --stat "$OLD" HEAD
```

Stop on a conflict. Check that the diff from `OLD` contains only later
landings. Run the full gate and push under the ship lock from that same
clean branch. Run each block as a bash script.

```sh
set -eu
test "$(git branch --show-current)" = way-back-1079
scripts/local-gate.sh --full
common=$(git rev-parse --path-format=absolute --git-common-dir)
node "${FN64_SHIP_LOCK:-$HOME/.config/pm/bin/ship-lock.mjs}" exec --repo "$(dirname "$common")" \
  --holder way-back-1079 --wait-sec 3600 --ttl-sec 1800 -- \
  git push origin HEAD:refs/heads/main
```

If main advances and rejects the push, fetch again and repeat on a fresh
branch, updating the branch name in both blocks. Never force the push.
After rollback, lanes carrying the new launcher must sync with main
before landing because main lacks `scripts/runtime_main.py`. To restore
#1079 later, revert the reverts. Git already has the original commits.

## Patch receipts: a rebase keeps its full gate

A full-scope gate on a clean tree records two receipts: one for the tree, and a patch receipt
in `<git-common-dir>/fn64-gate-receipts/patch/` for the gated commit H, its merge base B with
`origin/main`, and its tree. It is issued only when H's tree is exactly the gated tree, and
only for a linear lane (no merge commit between B and H). The file is named by `patch_key`:
a hash of the verbatim `git diff B H` with hunk line numbers and blob ids removed and three
context lines kept. That key only finds a candidate. It is not the proof: two different edits
can share it (a block repeated under one function heading).

After `sync-main.sh` moves the lane onto a newer base B', the lane is commit S. `land.sh` and
the train's claim accept S on the patch receipt without a new full gate when all of these
hold:

* replay: `git merge-tree --write-tree --merge-base=B B' H` (the gated change merged onto
  B') succeeds and gives exactly S's tree;
* `git cherry` finds none of the gated commits already on B'. The train would skip such a
  commit in an unrebased copy of the lane. If `main` landed the change and then reverted it,
  re-applying it by hand would otherwise bring the reverted change back;
* S is a linear lane on B', and B is an ancestor of B';
* B is no more stale than `check-base-fresh.sh` allows a branch that was never rebased
  (`FN64_LAND_MAX_BEHIND`, `FN64_LAND_MAX_AGE_S`);
* the receipt parses, its gate log exists, H still resolves to the recorded tree, and the
  per-host HMAC holds;
* `main-watch.py alive` succeeds, checked at enqueue and again at the train's claim.

Why this is sound: S is the change that passed the full gate on B, merged onto B'. A lane that
skips the rebase is in the same position. Its full gate ran on B too, and the train stacks it
on `main` and runs only `--fast` on the result. So a patch receipt admits nothing that the
train does not already admit for an unrebased lane of the same age. Integration with what
`main` gained since B is checked twice, as for that lane:

* The train's `--fast` gate runs on the merged tip. `gated()` skips it only when that exact
  tree already has a full or train receipt of its own. A patch receipt never writes one.
* main-watch then runs `local-gate.sh --full` on the landed `main`. On red it bisects
  first-parent history and reverts a single-parent culprit.

What is left, and is shared with the unrebased lane:

* A conflict that only a full-only step (workspace nextest, the train self-test) detects can
  reach `main`. It stays there until main-watch's next pass.
* main-watch does not revert a merge culprit automatically. It reports it.
* `alive` is checked at claim, not through the train's gate and push. A watcher that dies in
  that window leaves the landing to the next watcher pass.
* The train cherry-picks a lane's commits one at a time and skips any already upstream, so
  what lands can differ from S. The fast gate on the tip is the check for that, as for a tree
  receipt.

`land-train.py --self-test` forces the conflict. `main` holds `pr_api` v1. Lane `pr_api` changes
it to v2 and gets its full gate. Another lane lands a file that needs v1 without touching
`pr_api`, so there is no textual conflict. `pr_api` is rebased. Its patch receipt counts, and
it is refused with the watcher down or with either stale-base limit exceeded. The train's
`--fast` gate runs on the merged tip, sees v2 beside the caller, and ejects it as the failing
commit; `main` still holds v1. A lane whose watcher dies between enqueue and claim is ejected
at the claim. The
same test checks that each of these gets no receipt:

* two edits with one key;
* a change `main` landed and then reverted, re-applied by cherry-pick;
* an edited change, or an edited receipt;
* a receipt from a newer base;
* a commit that is not the gated tree;
* a lane with a merge commit;
* a base that changed within the context lines;
* a change that differs only in indentation.

## No-op rebuild check

A full `local-gate.sh` run ends its ci.yml steps with `scripts/check-fresh-build.py --
cargo test --workspace --no-run`. The workspace nextest step has just built those
targets, so this second build must compile nothing. A workspace crate that rebuilds has a
build script whose rerun inputs never settle. The usual cause is a `rerun-if-changed`
path that does not exist, which Cargo treats as changed on every build. The step fails
and names the crate. Watch only paths that exist, or the nearest existing directory.

## Opt-in desktop PGO builds

Run [build-pgo-release.py](../scripts/build-pgo-release.py) from a clean checkout
on native Windows x64 MSVC, Apple Silicon or Linux with the desktop build
dependencies. Install the pinned compiler's tools with
`rustup component add llvm-tools`. Use a fresh directory per run, outside
both the checkout and its Cargo `target` directory, even when `target` is
a symlink.

```sh
python3 scripts/build-pgo-release.py --self-test
python3 scripts/test-pgo-release.py
python3 scripts/build-pgo-release.py --dry-run
python3 scripts/build-pgo-release.py --output-dir ../desktop-pgo
python3 scripts/build-pgo-release.py --ordinary --output-dir ../desktop-release
python3 scripts/build-pgo-release.py --benchmark BASE_EXE CANDIDATE_EXE --output-dir ../desktop-abba
```

`ci.yml`'s `policy and script tests` job runs `scripts/test-pgo-release.py` on every push;
run `python3 scripts/build-pgo-release.py --self-test` locally to exercise the desktop wrapper's
own path/receipt checks end to end.

The [PGO receipt workflow](PGO-WORKFLOW.md) builds the unlinked `fn64`
binary with `--locked` and an explicit host target. Both builds inherit
release ThinLTO and one codegen unit. For a local comparison, add
`--codegen-units 16` or `--lto fat`. These overrides apply only to that
invocation. Leave Cargo target and Rust flag variables unset.
Windows uses the preview's static CRT and clang-cl flags when available.
With MSVC alone, use a recent toolset supporting deterministic path maps.

On Studio, keep the build slot's `CARGO_BUILD_JOBS` cap and unset its
`CARGO_TARGET_DIR` so the workflow can isolate each stage.

```sh
scripts/pipeline-slot.sh -- env -u CARGO_TARGET_DIR python3 scripts/build-pgo-release.py --output-dir ../desktop-pgo
```

For local testing, `--allow-dirty` permits uncommitted changes. The
manifest binds `source-receipt.json`, which records the HEAD revision,
the actual `dirty` state and any explicit `--llvm-profdata PATH` override.
Without that option, PGO builds require the pinned toolchain's copy.
The training receipt records the merge tool's path, version and digest.
Ordinary builds and benchmarks need no profile tool.

On `aarch64-apple-darwin`, the pinned `cc` 1.2.67 forwards Rust's PGO
flags to native dependencies. Apple Clang 21 emits 64-byte profile
records alongside the 72-byte records expected by Rust 1.100.0's LLVM
23.1.5 runtime. At exit, `initializeValueProfRuntimeRecord` read a native
counter count as a pointer and crashed after field 600. Disabling Rust
value profiling alone left the incompatible native records in place.
Both PGO stages append `-fno-profile-generate -fno-profile-use` to
`CFLAGS` and `CXXFLAGS` on this target. Rust retains edge, block and
value profiling. Ordinary builds and other targets keep their usual flags.

The default route generates the [synthetic cartridge](../tools/android-poc/src/synthetic_rom.rs)
outside the checkout and runs 600 headless fields with CPU execution,
RDP fills and 1× scanout. For a private windowed run, pass
`--rom PATH --play-script PATH`. For a panel, put
`--train-cmd python PANEL.py "{artifact}"` last. The runner must start
the supplied executable, preserve `LLVM_PROFILE_FILE`, wait for completion
and propagate failures. Arguments go directly to the process without a shell.

For `--benchmark`, supply the two executable paths. Separate warmups compare
all 600 PNGs by SHA-256. Three ABBA blocks then time fresh processes without
frame dumps, including startup and exit. Every leg must match the trial
progress records. `abba.json` retains the binary identities, capture digest,
order and wall milliseconds per field. This measures headless throughput.

Keep the whole output private. It contains the manifest, logs, raw and
merged profiles and receipts. The executable is under
`build/profile-use-target/<host>/release/` or `build/ordinary-target/<host>/release/`.
The synthetic run checks that the build works. Promotion requires the
[representative performance checks](PGO-WORKFLOW.md#promotion-bar) and
the existing [desktop packaging checks](RELEASE-DESKTOP.md).

## Not covered, and why

* `rt64` and the `*-evidence` features of `fn64-render-rt64`, `fn64-certification`, `fn64-shell`,
  and the `parity-runner` / `rt64-deferred-history-runner` features of `fn64-render-conformance`:
  they link a C++ RT64 build from a sibling checkout. `rt64-oracle.yml` builds and runs them on
  Linux. Nothing builds them on Windows.
* `crates/fn64-shell/rs`: a separate workspace whose `recompiled` path dependency is generated game
  output. `doc-drift lint` checks its manifest only (`scripts/lint-rs-lane-manifest.py`).
* `fn64-cpu-runtime --all-features` is rejected by design (`production-aot` and `dev-interpreter`
  are mutually exclusive). The default lane runs the interpreter and generated-runner
  comparisons. With the interpreter disabled, `tests/production_aot.rs` checks that a missing
  compiled entry faults. Tests that link the interpreter through `tests/support` require
  `dev-interpreter` even when a previous build left its library in the target directory.

## `#[ignore]` audit (65 attributes in `crates/`)

| Class | Count | Where | Disposition |
|---|---:|---|---|
| Private ROM or capture input | 21 | `fn64-discover` (12, including `gate_d1_oot_overlays`), `fn64-discover-core` (4), `fn64-cpu-runtime` `corpus_decode_sweep`, `lane_authority`, `fn64-audio` (2), `fn64-recomp` `load.rs` | keep ignored; they need files that cannot be in git |
| Subprocess entry, run by a parent test | 15 | `fn64-abi` dispatch, thread, `pi/tests.rs` (10), `fn64-relay-local`, `fn64-net` `room_match.rs`, `fn64-shell` flight recorder (1) and `main.rs` (2, driven by `scripts/test-cold-shell-link.py`) | keep; the parent test is the gate |
| Benchmark or timing kill gate | 18 | `fn64-render-wgpu` (13), `fn64-cpu-runtime` `fetch.rs` and two `fpu.rs` speed gates, `fn64-audio` interpreter, `fn64-shell` framebuffer | keep ignored: timing on a shared runner is noise, and they are not correctness checks |
| Slow exact differential | 2 | `fn64-cpu-runtime` `fpu.rs`, three-million-pair float and double | nightly `ignored-slow`, release mode |
| Needs a host graphics adapter | 5 | `fn64-shell` `zoom_fill.rs` (4 plus the manual `fxaa_export_samples`) | nightly `ignored-gpu` runs the four; if they pass under Lavapipe and WARP the `#[ignore]` is stale |
| Needs a running server | 1 | `fn64-relay-local` `relay_access.rs`, which holds the Cloudflare Worker to the Rust relay's rules | keep; `infra/fn64-relay/README.md` has the commands |
| Manual digest printers | 2 | `fn64-render-wgpu` `shader_manifest.rs` | keep; they are freeze helpers |
| Placeholder that always panics | 1 | `fn64-render-rt64` `private_release_runner.rs`, "no reviewed exact fingerprint for this target" | stale on purpose: it records the missing golden; the owner decides whether it should be a compile-time gate instead |

(a) private input: 21. (b) slow: the 2 differentials plus the GPU group above, moved to nightly.
(c) stale or broken: none found, except the always-panicking placeholder and the possibly stale
`zoom_fill` ignores, which the nightly run decides. No crate logic was touched.

## macOS-specific audit

Every `cfg(target_os = "macos")` site, and macOS-only dependency, in `crates/`.
"Bound" means it cannot exist without the platform; "gated" means portable code that happens to be
gated. Linux and Windows columns say what the other platforms need.

| Site | Verdict | Linux needs | Windows needs |
|---|---|---|---|
| `fn64-abi` `write_barrier.rs` `mmap`/`sigaction` barrier | gated | a barrier: `MAP_ANONYMOUS`, Linux `sigaction` | x64 uses `MEM_WRITE_WATCH` with full-scan fallback, native qualification pending |
| `fn64-abi` `profile.rs` ctor section | bound to object format | `.init_array` (already) | `.CRT$XCU` |
| `fn64-abi` `slow_batch_probe.rs` raw clock and thread id | gated diagnostic | `clock_gettime(CLOCK_MONOTONIC_RAW)`, `gettid` | `QueryPerformanceCounter`, `GetCurrentThreadId` |
| `fn64-abi` `lifecycle.rs`, `fn64-shell` `emulation_session.rs`, `fn64-render-wgpu` `band_pool.rs`: QoS class | bound (scheduler) | `sched`/nice or nothing | `SetThreadPriority`/MMCSS; nothing today is a valid no-op |
| `fn64-render-conformance` `tests/session_teardown.rs`, `fn64-shell` `library.rs`: thread census, virtual size | gated test helper | `/proc/self/status` | `GetProcessMemoryInfo`, Toolhelp (issue 283); until then the `session_teardown` binary is empty |
| `fn64-abi` `tests/c_smoke.rs` link-line fallback | gated test helper | present | MSVC library list |
| `crates/fn64-abi/examples/raw_worker_state.rs` | bound dev tool (Mach thread info) | none | none |
| `fn64-shell` `app_identity.rs` Dock icon (objc2) | bound (AppKit) | none: winit window icon | none: winit window icon |
| `fn64-shell` `present.rs`, `present/acquisition.rs` worker presentation | bound to Metal's non-blocking acquire | Vulkan: acquire off the main thread | DX12: same |
| `fn64-shell` `game/window.rs` `initially_occluded` | bound (NSView) | Wayland/X11 visibility | `IsIconic`/DWM cloaking |
| `fn64-shell` `save_file.rs` `renamex_np(RENAME_EXCL)` | gated | `renameat2` (present) | `MoveFileEx` without replace |
| `fn64-shell` `pump_census.rs` raw-clock anchor | gated diagnostic | `clock_gettime` | `QueryPerformanceCounter` |
| `fn64-shell` `tests/netplay_two_process_soak.rs` UDP pre-connect | gated | present | needs a Windows variant |
| `fn64-ui` `winit_input.rs` Cmd key | convention, already three-way | none | none |
| `fn64-release-harness` `lib.rs`, `release_matrix` tests | already three-way platform enum | none | none |
| `fn64-render-rt64` `backend_impl.rs`, conformance `backends.rs` graphics API | already three-way | none | none |
| `fn64-render-rt64` `private_release_runner.rs` aarch64-darwin golden | gated: one reviewed golden | a reviewed golden per target | same |
| `fn64-render-conformance` `rt64-deferred-history-runner.rs` (`#![cfg(macos)]`) | gated whole bin | port the libc calls | same |
| `fn64-shell` objc2 dependencies, `fn64-render-wgpu` libc (QoS) | bound | none | none |
| `scripts/package-macos-game.py`, `scripts/macos-game-launcher.m` | bound packaging (`.app`) | AppImage or tarball | zip or MSIX; `scripts/fn64-pack.py` is already cross-platform |

### Refactors that would shrink the macOS-specific surface

Proposals only; none is in this PR.

1. One `fn64-platform` crate holding the raw clock, thread id, QoS, thread census and no-clobber
   rename behind a trait, so six call sites stop carrying their own `cfg`.
2. Replace the hand-declared libc surface in `write_barrier.rs` with `libc`/`windows-sys`, and make
   a failed `mmap` an error instead of a silent heap fallback.
3. Move the macOS test helpers (`os_thread_count`, `os_virtual_size_bytes`) into shared test support
   with Linux and Windows backends.

## Cross-platform gap list, ranked by effort

1. Trivial: separator and absolute-path fixtures in tests; `required-features` on the cpu-runtime
   test targets.
2. Small: Windows verbatim-prefix handling in `private_fs`, the stale `emit.rs` path and
   a native MSVC workspace link check for the content-free shell (issue 284).
3. Medium: `fn64-abi` write barrier on Linux, Windows x64 qualification, FXC compilation on
   DX12 WARP (`fn64-compute-triangle-hot-color`, issue 285) and Server SKUs in the release harness.
4. Large: Vulkan and DX12 presentation parity with Metal's worker-thread present; QoS and scheduler
   equivalents; RT64 oracle on Windows; per-target release goldens; Linux packaging and signed Windows distribution.

Open issues are the `cross-platform` label: `scripts/ci-main-status.sh --issues`.

## Flagship play measurements

Generated K10 drivers accept `--flagship ROM SCRIPT PINS REPORT [PACK]` on macOS.
Use the release artifacts from `scripts/build-aot-gate.sh` and its `--k10` mode
with native overlays (`--engine-mode native`, the current operational mode).
`scripts/flagship-card.py` also prepares the `--engine-mode dynamic` runner and
strict validator contract, but explicitly fails fast (exit 2, before building)
until `tools/k10-probe/src/lib.rs` (`run()`) and `tools/k10-probe/src/flagship.rs`
(`run(Option<GeneratedProbe>)`) add standalone dynamic `--flagship` support (with
explicit `engine_mode` and `execution_lane` stamps) and the canonical baseline
advances. Once enabled, `dynamic` builds only `fn64-k10-probe` (`build-aot-gate.sh --k10`)
and invokes it directly with `--flagship` across all scenes without per-ROM C builds
or driver caches, stamping `engine_mode` on the card, baseline, audit log, and
signed receipt while keeping all 1×/4× picture pins, pack effect checks, HD/wide/refusal
gates, host-cost checks, and cross-mode baseline rejection intact. SCRIPT contains one
`[buttons, stick_x, stick_y]` row per VI.
PINS is a JSON array of five increasing one-based fields ending at the last row.
The presentation and cost window runs from the first to the last pin inclusive.

The shared session boot enables 4× geometry and 16:9. At each pin the probe
hashes the exact 1× post-VI width and height (big-endian u32) and RGBA bytes,
then writes a strip of those pictures beside the JSON. It separately reads
the delivered 4× presentation image and hashes its dimensions and RGBA
bytes at each pin. All five pins must have HD geometry. `hd_ranges` lists
inclusive runs of enhanced fields for diagnosing a missing picture.
The HD and wide counts
come from delivered geometry, including completion of pending GPU work.
Native counts and shares cover both the entire session and the play window.
Some mapped programs run native code only during boot. Native share divides
generated guest instructions by canonical guest instructions
less batched inert spins (`retire_inert_idle_spin` in the ABI). Darwin's
`proc_pid_rusage` (`RUSAGE_INFO_V4`, SDK sys/resource.h) counts retired host
instructions across the process. This is a headless cost proxy. It cannot
certify interactive frame pacing, sound or the app's settings wiring.

### Running the landing check

On Studio, `scripts/local-gate.sh` runs `scripts/flagship-card.py` for engine,
recompiler, renderer, audio and app changes, including the train's fast check
on a combined tip. Shared build inputs and K10 also count. The path list
lives in `flagship_paths` in the standalone train runner. Explicit `--full`
and `--exhaustive` always run it. A normal non-Rust gate skips it. Hosted CI
runs the asset-free tests and skips private play.

Keep the panel, assets, baseline and run directories outside git. Production
uses `$HOME/.local/state/pm/fn64-corpus-audit/flagship/panel.json` and requires
six scenes with exactly one additional pack pass. For diagnostics only,
set `FN64_FLAGSHIP_PANEL` or use
`${XDG_STATE_HOME:-$HOME/.local/state}/pm/fn64-corpus-audit/flagship/panel.json`.
The panel schema is `fn64.flagship.v1`. Its `scenes` object maps one to six
normalized ROM SHA-256 keys to objects with `rom`, `script`, `pins` and an
optional `pack` archive. Paths resolve relative to the panel. The optional
archive adds a second playthrough that must load overrides and change
at least one 4× picture relative to stock. The input fingerprint binds the
ordered ROM identities, script and pack bytes and pin positions.
Changing the selection or stimuli requires a new reviewed baseline.

For initial setup on a clean, known-good revision on `origin/main`, run
`scripts/pipeline-slot.sh -- python3 scripts/flagship-card.py --write-baseline`
(pass `--bootstrap` only for initial setup off `origin/main` when no baseline or
policy pin exists yet; `--bootstrap` is refused once pinned). This creates
`baseline.json` next to the panel and refuses bare replacement. At the production
path it also pins the panel and baseline digests in the HMAC-signed
`fn64-gate-receipts/.flagship.json` under the common Git directory, and appends
structured audit records to `baseline-updates.jsonl` (next to the panel) and
HMAC-signed `fn64-gate-receipts/.flagship-audit.jsonl`. All worktrees share these
pins and the append-only waiver/grant ledger in `.flagship.json`. Keep this state,
its initialization marker and the receipt key together. A missing or damaged
initialized ledger blocks signing and reinitialization. Inspect each contact sheet
to confirm the scene. To advance an existing baseline after a passing landing, run
`scripts/pipeline-slot.sh -- python3 scripts/flagship-card.py --write-baseline --advance "reason"`
from a clean commit already reachable from `origin/main`: it archives the previous
`baseline.json` under `baseline-archive/`, atomically replaces `baseline.json`,
updates the signed policy pin under lock, and appends audit entries to both
`baseline-updates.jsonl` and `.flagship-audit.jsonl`. Driver cache reuse binds the
build environment (including `FN64_SHARD_BACKEND`) and linked artifacts in
`build_identity()`. Run the same command without `--write-baseline` to compare.
Each private `run-*` directory holds the build log, per-scene reports, contact
sheets and `card.json`. Scene seconds include native linking. Pack seconds include
the first pass. Scenes overlap in wall time.

Only exit 0 passes. Exit 1 marks a regression, 2 a setup problem and 3
invalid evidence such as a dirty or mismatched engine stamp. A crash,
hang, wrong picture, zero native execution, loss of previously present
play-window native execution, or drop of more than one percentage point
in either native share fails. HD and wide counts cannot fall, refusals cannot
gain a reason and HD/SD switches cannot increase. The host instruction limit
is 102% of the baseline for the same window. These are regression checks.
A scene with no existing widescreen coverage can still pass.

Both `scripts/land.sh` and `scripts/local-gate.sh` accept
`--allow-regression CARD "reason"`, `--allow-hd-picture-change CARD "reason"`, and
`--allow-simulation-picture-change CARD "reason"`.
The card must be a positive decimal number. A leading hash or zeros do not change
its identity. For `--allow-regression`, the first waived run fixes the reason,
original commit, affected scenes and metrics, and a seven-day expiry. Coverage
extends to descendants and train replays of that commit. The maximum loss is the
observed field or switch count or, for host cost, the observed percentage increase
rounded up to the next whole percent. For intentional 4× visual upgrades (such as
widescreen skybox/viewport fixes that preserve 1× bit identity),
`--allow-hd-picture-change CARD "reason"` records a separate signed seven-day
grant pinning the exact approved 4× `hd_picture_hashes` per changed scene (so a
descendant or restack producing a different unapproved 4× hash still fails loudly). It
never waives 1× picture changes, missing pack effects, missing HD pictures,
native regressions, new refusals, crashes, hangs, invalid evidence, setup errors,
or metric regressions (which still require `--allow-regression`). For intentional
simulation or hardware-timing fixes that change simulated pictures,
`--allow-simulation-picture-change CARD "reason"` records a separate signed
seven-day grant in `.flagship.json` pinning the exact approved 1× `picture_hashes`
and 4× `hd_picture_hashes` per changed scene (stock and pack as applicable), bound
to the originating commit and seven-day expiry — so any descendant or restack
producing a different unapproved 1× or 4× hash still fails loudly. Like
`--allow-hd-picture-change`, it never waives crashes, hangs, zero pictures,
missing HD pictures, missing pack effects, native/dynamic share regressions, new
refusals, invalid evidence, setup errors, or unwaived metric regressions (HD/wide
field drops, HD/SD switch increases, or host-cost regressions still require
`--allow-regression`). Advancing the baseline on `origin/main` via
`--write-baseline --advance REASON` automatically retires all grants tied to the
prior baseline (waivers, HD picture-change grants, and simulation picture-change
grants).

The train checks the actual landing tip against main even when its tree
has an old receipt. It checks the signed card and expiry before pushing.
In-scope patch receipts and unsigned train markers cannot stand in for
a measured tip. Main-watch uses the same ledger on replays and rechecks an
unchanged green head when its earliest waiver, HD picture-change grant, or
simulation picture-change grant expires.

## Nightly 20-game alerting card

`scripts/check-app-play.py` and `scripts/nightly-20-card.py` default expected
`engine_mode` to `dynamic` (telemetry-free chained dynamic, Decision #30) whenever a
manifest omits `engine_mode` or loads a `fn64.flagship.v1` panel, passing `--no-native`
on live `fn64` runs and recording `play_native_share` / `non_idle_native_share`
diagnostically (`0.0` in dynamic mode without failing). Pass
`--expected-engine-mode native` on either script for opt-in AOT diagnostics that
strictly enforce `engine_mode == "native"`, native execution lanes, non-zero native
instruction counts, and native share drop thresholds (or pass
`--expected-engine-mode dynamic` to override manifests declaring `"engine_mode": "native"`).
Both scripts share `scripts/app_play_metrics.py` so effective CPU lane stamping
(`native` vs `dynamic`, never mislabeled), both HD/widescreen denominators
(`hd_per_field` and `hd_per_submission`), `submission_coverage`, regional worst-second
cadence floors (`>= 59.5` fps at 60 Hz / `>= 49.5` fps at 50 Hz), absolute real-time
field budgets (`<= 16.67 ms` at 60 Hz / `<= 20.00 ms` at 50 Hz), `0` active audio
underruns, window visibility/focus, and deterministic 1×/4× pin hashes stay identical.

`scripts/nightly-20-card.py` evaluates a private real-app panel manifest
(`fn64.app-play-scenes.v1` or `fn64.flagship.v1`) either live via
`scripts/check-app-play.py` (`--bin`) or from saved `check-app-play.py` summary /
report files (`--summary` or `--reports-dir`), keeping all private state outside
git under `--state-dir` (or `FN64_NIGHTLY_20_STATE_DIR`, defaulting under
`$XDG_STATE_HOME` / `~/.local/state`).

* **Append-only history (`history.jsonl`):** records per-game Play outcome,
  `effective_cpu_lane`, diagnostic `play_native_share` / `non_idle_native_share`,
  `submission_coverage`, HD % (`hd_per_field` and `hd_per_submission`), Widescreen %,
  `wall_ms_worst_second_fps`, `audio_active_underrun_slots` (with idle AI silence
  excluded), `emulation_ms` / `emulation_cpu_ms` p50/p95, and `product_verdict`.
* **Loud alerting ("unknown is never a pass"):** compares each game against the
  known-good `baseline.json` (written via `--write-baseline` on a clean verified
  run, archiving prior copies to `baseline-archive/` with `baseline-updates.jsonl`
  audit entries). Exits `1` and emits a structured `fn64.nightly-20-alert.v1` JSON
  plus concise markdown summary on any drop (play failure, 1×/4× pin mismatch,
  CPU lane or `engine_mode` mismatch, native share drop on `native`-expected runs,
  submission coverage drop, regional worst-second cadence breach, `> 16.67 ms` /
  `> 20.00 ms` budget breach, HD/widescreen % drop, HD/SD switch increase, new
  refusal reason, `> 0` active audio underruns, emulation ms regression) or on any
  stale (`> --max-age-hours`), missing, incomplete, or corrupt report/baseline.
* **Idempotent alert persistence (`alerts.jsonl`):** alerts are keyed by
  `(run_id, engine_sha, scene_id, kind)` so replaying saved failing results still
  exits `1` and returns the full alert JSON without appending duplicate lines to
  `alerts.jsonl`. `tools/corpus-ledger/nightly.py` applies the same idempotent
  alerting when storing runs that log regressions (never inside `report` reruns).
* **Freshness check & tests:** run
  `python3 scripts/nightly-20-card.py --check-freshness --state-dir <DIR> [--expected-engine-mode dynamic|native]`
  to verify the latest nightly run is recent, complete, lane-consistent with its
  baseline (and requested mode when given), and green, and
  `python3 scripts/test-nightly-20-card.py` (or `python3 scripts/nightly-20-card.py --self-test`)
  to run the planted-regression test suite across every metric and failure mode.

## Quiet 4-pass emulation-thread profiler

`scripts/hotspots.py` collects four quiet macOS `sample` passes of a running
`fn64` process (`--pid`) or cached authenticated flagship scene (`--game PREFIX --base REV`),
or summarizes four saved pass files (`--samples P1 P2 P3 P4`).

* **Quiet-host guard:** verifies load average `< --max-load` (default `4.0`) and
  zero competing compilers/linkers/test runners before and after every pass.
* **Structured breakdown & repeatability:** attributes exclusive emulation-thread
  wall samples to nearest named engine callers across Guest CPU (in-C vs
  C-exits/dispatch vs dynamic), RSP, 1× RDP draw vs wait, 4× GPU (host
  preparation & presentation wait/readback), and Audio, reporting 4-pass median
  and min..max spread alongside top exclusive emulation-thread functions.
* **Outputs & self-test:** emits Markdown tables (`--format markdown`, default),
  structured `fn64.hotspots.v1` JSON (`--format json`, `--json-out`), or plain
  text (`--format text`), and saves raw passes, `samples.json`, and `report.md`
  in a private directory outside git. CPU thread samples cannot measure Metal GPU
  device execution time or individual native-exit durations. Run
  `python3 scripts/hotspots.py --self-test` for the deterministic test suite.
