# Landing pipeline

fn64 lands on `main` without PRs. GitHub CI runs on each push to `main` as a
post-push signal (it is the only Linux coverage; Windows is paused, docs/CI.md); nothing blocks on it.

## Landing

1. `scripts/local-gate.sh` runs every command in `.github/workflows/ci.yml` that
   applies to macOS. It does not keep its own list: `scripts/pipeline-ci-steps.py`
   extracts the `run:` steps from `ci.yml` (docs-job Python lints and `cargo deny`
   first, then clippy, workspace nextest, desktop tests; `--fast` skips the
   workspace nextest). A check added to `ci.yml` runs locally with no edit to the
   gate. A `run:` or `uses:` step the extractor does not recognise fails the gate
   with the line to teach, so the two cannot drift silently.
2. `scripts/land.sh --holder <lane>` runs the full gate (outside the lock), queues
   the gated commit, and waits for `ship-lock`. The holder runs a merge train
   (`scripts/land-train.py`) in the train's own worktree
   (`<git-common-dir>/fn64-land-train/worktree`), never in a lane's checkout. It stacks
   every queued commit on `origin/main`, runs one `--fast` gate on the tip, and
   fast-forwards `main` to it, so N waiting lanes pay for one gate instead of N.
   - The gate is skipped when the tip's tree already has a receipt (one commit on an
     unmoved `main`).
   - On a failure the train binary-searches the prefixes for an adjacent pair where
     adding one commit turns a passing prefix into a failing one. It lands the passing
     prefix and ejects that commit; the commits behind it run as the next train. Before
     it blames the first commit it gates plain `origin/main` there, receipts ignored; if
     `main` fails too, the train stops with an error and ejects nothing.
   - It also ejects a commit that does not rebase onto the train, one that contains an
     ejected commit, and any lane containing a merge commit, even on a fast-forward.
     Rebase linearly to keep each runtime change visible to the replay check.
   - Generated docs listed in `scripts/generated-docs.json` (path, generator, and either
     the whole file or the text between two whole-line markers) do not eject a commit.
     When a commit's only conflicts are in such docs, the train merges them with the
     generated text emptied, so hand edits around it still merge, then reruns the
     generator. It reruns the generator after any commit that changes one of these docs,
     conflict or not. This applies only to a doc listed identically at the train's tip,
     the commit's parent and the commit, so a branch cut before a doc was listed gets the
     old behaviour. Still ejected: a conflict in hand-written text or another file, a doc
     added or deleted on one side or that is not a regular file, and a generator that
     fails, moves HEAD or the index, writes another file, or changes a byte outside its
     region. List a new generated doc there; the train's self-test checks that each
     listed doc and marker exists.
   - Append-only tables listed in `scripts/append-tables.json` (a doc and the heading
     whose first table it is, such as the Behavior changes table in
     `docs/CORPUS-LEDGER.md`) do not eject a commit whose only conflicts are rows both
     sides added at the table's end. The train keeps main's rows, appends the commit's new
     rows after them (a row main already holds is not added twice), merges the text
     around the table as usual, and logs how many rows it appended. The train's `--fast`
     gate then runs the docs lint on the result. Still ejected: a side that edits,
     removes or reorders an existing row, a conflict in the text around the table or in
     another file, and a table not found once under its heading. As with generated docs,
     a table counts only when listed identically at the tip, the commit's parent and the
     commit.
   - An ejected lane's `land.sh` prints the reason and exits 1. While it waits for the
     lock (`land-train.py lock-run`), `land.sh` leaves the lock queue as soon as another
     holder's train resolves its commit, and reports that result. It has no fixed wait:
     it gives up only when nothing has moved (queue, claims, results, the running gate,
     the lock holder) for 30 minutes. If it gives up while another holder's train has
     its commit, it waits for that train's result; with no result and no claim it
     withdraws the commit before reporting the failure.
   - Reports err on the side of failure: a commit is reported landed only after its push
     succeeded. A train stopped or killed mid-push, or racing a lock-wait failure, can
     leave a commit reported as failed that is on `main`; landing it again is safe (the
     train finds nothing new and reports it landed). The train runner needs Python 3.10+.
   - The train always runs `origin/main`'s `scripts/land-train.py` (`land-train.py
     run-main`, from the fetched `refs/remotes/origin/main`), never the holder's checkout
     copy: it judges every lane's queued entry, so a branch's train change takes effect
     only once it lands.
   - `--fast` skips any ci.yml step marked `# local-gate: full-only`, including the
     train's own self-test and the fixture-timings rerun of every self-test
     (`test-gate-self-test-timings.py`), which every lane's full gate and the watcher run. The
     placements are asserted by `pipeline-ci-steps.py --self-test`. The cheap check that
     `scripts/generated-docs.json` matches the tree (`land-train.py --check-map`) stays
     in `--fast`, since two lanes can break it together.
   - Each train cleans the train worktree (untracked files, a leftover rebase) before it
     stacks or gates. Stopping a train forwards the signal to its gate and waits for the
     gate to exit before the lock is released. The gate and git inherit a lock on the
     train worktree, so if the runner is killed outright the next train waits for its
     leftovers instead of sharing the worktree with them, then kills them: the
     earlier gate's process group, and any process whose current directory is in the
     train worktree (so do not `cd` into it). A train that fails drops its own holder's
     commit, which that `land.sh` reports, and puts the others back in the queue.
   - `land.sh` leaves the lane's branch where it is; `main` holds rebased copies of its
     commits. Trains record every commit they land and never replay one, so landing
     more work from the same branch is safe; rebasing the branch onto `origin/main` is
     still the tidy thing to do. Pushes are
     fast-forwards only.
   - A receipt covers the queued commit's whole tree, so commits under it that were never
     queued themselves land with it, as they did with rebase-and-push.

### Stay on the latest landing

Measure and gate on a base no older than the latest landing, and record `fn64_sha` (the `origin/main` sha you
measured on) in every run record. Run `scripts/sync-main.sh` before every measurement batch and before every gate:
with a clean tracked tree it fetches and rebases the branch onto `origin/main`. On a conflict it aborts the rebase,
restores the branch exactly as it was, and prints the conflicting files; it never leaves a half-rebased tree. Its last
line is `fn64_sha=<sha>`.

`land.sh` refuses a branch whose merge-base is more than 10 commits (`FN64_LAND_MAX_BEHIND`) or 2 hours
(`FN64_LAND_MAX_AGE_S`) behind `origin/main`, before it spends a gate: sync, then gate again. `--stale-ok` overrides.
A standalone `local-gate.sh` applies the same check (`scripts/gate-fresh-preflight.sh`, which fetches first
without touching `FETCH_HEAD`) before it queues for a slot and again once it holds one, since a slot wait can
outlast the limit. That way a branch is not gated only to be refused at landing; one 1,301 s gate was refused
86 minutes stale. Some gates are not checked:
- the gate `land.sh` runs (it checked already, and the train re-stacks; main-watch's reverts land this way);
- `--fast` (the train);
- a HEAD already on `origin/main` (main-watch and its bisect), which does not fetch either;
- `local-gate.sh --stale-ok`, which gates a stale base on purpose for a diagnostic run.

### Stale copies: land.sh and the train refuse a branch that undoes main

A commit can carry a stale copy of a file: a squash onto a moved `origin/main` (`git reset --soft
origin/main` keeps the index of the older base), or a file copied from an older checkout. That copy
silently undoes what main landed since, and the rebase applies the inverse cleanly. On 15 Dec c211ca63e
reverted f87344368 this way. `land-train.py` refuses such a change at three points, each before any slot
or gate:
- the standalone gate's preflight;
- `land.sh`;
- the train, on the commits it actually replays onto its tip, with origin/main's copy.

It judges each landing commit on its own change (parent to commit), so a lane's earlier or skipped
commits neither hide nor excuse a later commit's stale copy. For each regular file a commit changes,
it looks at main's recent commits on that file (the first 8 of up to 40 in the last 14 days that
removed a non-blank line, from main's history, never the lane's own). The commit undoes such a C if
either of these holds:
- the file becomes exactly what it was before C;
- C's patch applies in reverse to the parent (it has C) and forward to the commit, but not forward to
  the parent (so repeated context does not count).

A rewrite of C's lines breaks C's context, so it does not count. Deleting lines that main only
added, such as a fixed bug's tracked entry or dead code, never counts. Merges, renames, deletions,
type changes and gitlinks are not checked. A check that cannot run ejects that entry alone. Over main's
last 300 commits it flags c211ca63e, that commit's restore (6f44c91ae1), and two deliberate undos (a
refactor that moved a check, and a conflict resolution).
- Squash onto the merge-base, never onto `origin/main`:
  `git reset --soft "$(git merge-base HEAD origin/main)"`.
- An intended revert lands with `scripts/land.sh --allow-revert "<reason>"`. It adds an
  `Allow-Revert: <commit> <reason>` trailer to HEAD for each commit undone. The tree, and so the gate
  receipt, does not change, and a new receipt records the reasons (`allow_revert`).
- A commit that is `git revert X` and nothing else (it names X, and its patch is X's inverted), as
  main-watch's reverts are, is not judged. A commit that names X alongside other work (a squash) has
  only X exempt. An `Allow-Revert: C <reason>` trailer on a landing commit exempts exactly C.

It is a net for accidents, not a boundary. Three histories, found by adversarial review, slip past it:
- an earlier lane commit that edits next to C's change, so C's context no longer matches the later
  stale copy;
- main returning to an old state through two edits before the stale copy;
- identical repeated blocks in one file, where the finding names the first block's commit and an
  override then also covers the second.

The train ejects merge commits before push. The runtime check also inspects the net change from main.

**The ship path is: `scripts/sync-main.sh`, then `scripts/land.sh`.** `land.sh` gates the branch itself
when no receipt exists, so a separate `local-gate.sh` run before it buys nothing for a branch that is ready.
After each landing `land.sh` appends `{sha, main, time, holder, subject}` to
`~/.local/state/pm/fn64-main-landings.jsonl` and writes the new head to `~/.local/state/pm/fn64-main-head`, so a lane or a
corpus run can tell when main moved.

**Sync before the gate, never between the gate and `land.sh`.** Gate receipts are keyed by the tree, so a
manual rebase changes the tree and discards a passing full gate. A full-scope gate's patch receipt
saves it when the lane has no merge commit, the gated change replays onto the new base to exactly the rebased
tree with its context lines unchanged, and main-watch is alive (`docs/CI.md`, "Patch receipts"); otherwise
the rebase forces a second full gate. `land.sh` already rebases in the lock and re-runs only `--fast`. Run `sync-main.sh`, gate, then run `land.sh`
as it is; the staleness refusal above is the only reason to sync again.

### Affected-crates scope

`scripts/pipeline-affected.py` compares the working tree with the merge base against
`origin/main`. It maps paths to crates using Cargo metadata and follows reverse dependencies
including build and dev edges. Workspace Clippy and nextest use the resulting package list.
The hardware suite follows its named packages. Policy lints and the generated-docs map check
stay on every gate. Engine changes still require the private flagship scorecard.

The same plan selects inline checks, background Python checks and portable feature lanes.
`local-gate.sh --full` and `--exhaustive` run every check. The older `gate-light.py plan-full`
comparison commands have no role in issuing gate receipts.

| Check | Inputs that select it in affected scope |
|---|---|
| All three `cargo hack --each-feature` commands | Any Cargo manifest or lockfile, `.github/ci/feature-lanes.json` or `scripts/ci-feature-lanes.py` |
| Gate, train and watcher fixtures | `scripts/` or `.github/`. The flagship fixture also checks manifest changes. |
| Runtime, ledger, reel and Stage D Python tests | Scripts, CI, tools and relevant docs. Stage D also reads runtime wire definitions. |
| Standalone locked Cargo checks and tool nextest | All on tool, manifest or lockfile edits. Otherwise select each manifest whose path dependencies intersect the affected crates, including shell/play. A parse error keeps the check. |
| Motion qualification | Shell and its dependencies, including session and the renderer, plus motion scripts and the Metal motion tool |
| Web extensions | Extension host or shell source, or any Cargo manifest or lockfile |

For example, a renderer edit keeps the locked checks for Android, corpus-reel, K10, Stage D
and shell/play because all five import the renderer directly. It keeps Stage D nextest and motion
qualification. A certification-only edit reaches none of these tools.

Applying these rules to the Mega Stack 90 timings for a renderer-only diff removes 294.9 s
of foreground steps (148.7 s feature matrix, 117.3 s web extensions, 28.6 s probe fixture,
0.2 s Metal tool and 0.1 s planner fixture). Another 356.7 s across 20 background steps
overlaps foreground work. The estimated wall saving is about five minutes. This estimate
excludes any savings from narrowing the standalone checks. It is not a timed gate run.

An affected-scope gate also leaves some tests to the full gate (`affected_gate: skip` in
`.github/ci/feature-lanes.json`, docs/CI.md):

* **`fn64-rt64-characterization`** (the inert RT64 port portfolio, about 3,500 tests). Every renderer
  change reaches it through the reverse dependencies, so its lane is skipped and the workspace
  `cargo nextest run` and the no-op rebuild check leave it out. A branch that changes the crate
  still runs its tests. Clippy, the Windows type-check and the `build` lane still cover it.
* **Feature combinations** beyond each crate's default: `fn64-cpu-runtime`'s opt-in and
  `--no-default-features` sets, `fn64-abi --features recomp-rs`, the C-lane-off and typed-Rust lane
  sets of `fn64-boot-harness` and `fn64-release-harness`, and `fn64-ui`'s renderer and window sets.
  `dynamic-mapped-runtime` and `fn64-discover`'s `--all-features` (which turns it on) stay.
  The clippy steps in `ci.yml` still type-check `recomp-rs` and `production-aot`.

The gate prints each skip and the receipt lists it under `skipped_lanes`. The full gate
(`local-gate.sh --full`), main-watch, GitHub CI and the nightly run all of it, so a break that only
these tests catch is found after landing, and main-watch reverts it.

The whole workspace is gated (`== gate scope: full: <reason>`) when a changed path matches `full` in
`.github/ci/affected-rules.json` (`Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/`, `.github/workflows/`,
the gate and landing scripts, `docs/rt64/`, `docs/compat.toml`, `examples/`) or is unclassified, and on
`local-gate.sh --full` / `land.sh --full`. Data under `.github/ci/` that no cargo step reads is listed under
`inert_first` instead (the per-ROM allowlist, clean-room name lists, `tracked/`, and `mbp-poll.json`, which only
the MBP poller reads, from main): a change to it alone gates no crate. A script, tool or data file that a crate's source names as a literal
path (a test that runs `scripts/memory-guard.zsh`) makes that crate affected; markdown never does. GitHub CI,
`portable-tests.yml` and the scheduled main run stay full: the scope narrows only the local gate, and
the train's `--fast` gate inherits it.

The affected scope depends on the post-land full gate. `local-gate.sh` gates every crate, and says so, whenever
`python3 scripts/main-watch.py alive` exits non-zero (no heartbeat, a dead pid, a heartbeat older than its limit, or
no full pass recently). `land-train.py has-receipt` and the train count an affected-scope receipt only while that check
(run from `origin/main`'s `main-watch.py`, as the train runs `origin/main`'s `land-train.py`, never a lane's copy)
passes and `rustc -V` equals the version recorded in the receipt; otherwise the tree is gated again, in full. If the
watcher dies, the next gate is full with no flag.

The receipt records `scope` (`full` or `affected`), the affected crates and the toolchain, under the HMAC. Any receipt lets
`land.sh` queue the commit; `land-train.py has-receipt --full` (used by `land.sh --full`) accepts only a
full-scope one. An affected-scope gate proves the changed crates and their dependents on this tree, not the
others: a crate that no changed crate reaches through a Cargo dependency is not re-run. Cross-crate coupling
that Cargo does not see (a file a test reads, a socket, an environment variable) is what the literal-path
rule and the full-scope triggers exist for; a coupling neither catches is a gap to file, then close with a
`full` rule or `--full`.

A full `local-gate.sh` pass on a clean tree records the receipt `land.sh` and the merge train check
(`<git-common-dir>/fn64-gate-receipts/<tree>`). The receipt is a JSON record the gate writes: tree, head,
step count, exit status 0, the path of this run's log (`<git-common-dir>/fn64-gate-logs/`, kept 7 days) and
an HMAC under a per-host key. A receipt that does not parse, names another tree, has no log or fails the
HMAC is rejected, so a hand-typed v3 file never counts; any real full pass on the identical tree does, however
it was started. Plain `full v2` files, which every branch cut before the v3 format still writes after a full
gate, count until `RECEIPT_V2_ACCEPT_UNTIL` in `land-train.py` (2026-12-17 06:00 EST), so those lanes need no second
gate; that window also lets a hand-typed `full v2` through, so do not write one. Empty files, and files left by
`--fast` passes, are not trusted, so a branch gated once
lands without a second full gate. Do not rebase between the gate and `land.sh`: a rebase changes the
tree and voids the receipt, and the merge train already rebases under the lock.

The gate also runs `scripts/lint-clean-room-names.py`: a retail title in a tracked file (code, comment, test
name, doc, path) fails it beyond the ratchet baseline. Use a neutral id instead. A false positive on a common word goes
in the private `title-exclusions.txt` beside the denylist (`docs/CLEAN-ROOM.md#no-retail-titles-in-git`), never in git. A
file moved or renamed loses its baseline entry, so scrub the titles in it as part of the move.

Gates and landings run under `scripts/pipeline-gate-run.py` (own process group, pidfile
`<git-common-dir>/fn64-gate-runs/<holder>.pid`, a logged line when a signal killed the run). Kill only your
own PIDs or group, never `pkill -f` on a shared name; see `docs/CI.md`.

### MacBook lane branches

MacBook lanes cannot message the Studio, so a finished `mbp/*` branch used to wait for someone to read the lane's
thread. `scripts/mbp-poll.py scan` fetches `origin` and prints each `origin/mbp/*` branch whose head differs from the
head it last reported and which still carries a commit main lacks. A commit counts as landed when `git cherry
origin/main <ref>` marks it `-`, or when main holds a commit with the same author time and subject (a rebase keeps
both, so a landing that re-resolved generated files still matches). The baseline is "not on main and not excluded",
never "pushed since the poller started": the first scan reports every unlanded branch. Reported heads live in
`<git-common-dir>/fn64-mbp-poll/seen.json`; a branch is reported again only after its next push. `watch` loops `scan` for a Monitor. `land <ref>` leases the lane's persistent intake worktree (`mbp-intake-laneN`
beside the checkout, else `mbp-intake-spare`; an exclusive flock in the poll state dir, released when the process
dies), refuses it if it is not clean, switches it to a fresh local branch at the exact incoming sha, runs
`sync-main.sh`, then `land.sh --holder mbp-<lane>-<sha7>`, so a MacBook branch takes the same gate and merge train
as any other. The worktree path, and so its cargo target dir, outlives the branch: a worktree per branch gated
cold (325-432 non-fn64 crates recompiled, 100-210 s each); the intake worktree builds warm after its first run.
`land` ends with a `Compiling` line count and wall time. Never copy a live target dir into a new worktree.
A branch whose name ends in `-diag` or `-hold`, or that `.github/ci/mbp-poll.json` lists under `exclude` (read from
`origin/main`), is never reported; `land <ref>` still lands any ref named explicitly.
A MacBook receipt is never reused: the Studio gates the rebased tree itself.

### Lane watch

`scripts/lane-watch.py scan` is the babysitter's mechanical eye, run every ~5 min from the steward's poll loop through
the launcher `~/.config/pm/bin/lane-watch.py` (which runs the copy on `origin/main`). It prints only findings past their
cooldown (one per lane and condition per hour) and writes everything it sees to
`~/.local/state/pm/fn64-corpus-audit/lane-watch.json`. Conditions: **unlanded** (a lane worktree has commits main lacks,
nothing gating, idle past `idle_min`), **main-red** (the main-watch red marker, naming the failing step and whether
`known_flaky` has an owner for it), **refused** (the train ejected a landing and the lane neither retried nor landed since; an ejection inside a
`known_breakage` window, set in the untracked `lane-watch-local.json` with the reason text, start, optional end, what and
owner, is reported as "known main breakage, not the lane's fault" with who fixes it),
**stuck-slot** (slot held past `slot_hold_min` with the process tree under `slot_cpu_pct_max` % CPU and a quiet target dir
over the window; a dead holder pid is reported at once), **idle-lane** (an open item in `lane-assignments.json` whose owning
thread is idle or completed, with no background task and no pending input, for `lane_idle_min`; git quiet alone never
fires it: a long run and a stall look alike there. The steward fills `lane-thread-status.json` from `t3_thread_list`
(`lane-watch.py status-update`; each thread is stamped when read, from its own environment, and a refresh merges into the file), and when a lane's thread was read more than `status_fresh_min` (10) minutes ago, or never, and the lane is
also quiet in git, the finding is `status-check`, a request to refresh it; an assignment's `not_before` holds it back until
a scheduled start; `"open": false` closes an item awaiting reassignment), **lock-load** (ship-lock held past `ship_lock_min`, or load1 over `load_max` for `load_min` minutes) and
**launchd-tcc** (EINTR, "Interrupted system call" or "Unable to read current working directory" in a launchd job's last tick: the
60 log lines after the job's last `launchd_ok_markers` line, on a log touched within `launchd_fresh_min` = 30 min). **launchd-stale** is its counterpart for a job that writes nothing when stuck: each `heartbeats` entry (the util sampler's
`fn64-util.jsonl`, main-watch's `alive.json`) names a file whose mtime must be under `max_min` (10) minutes old. `lane-watch.py ack JOB REASON` acknowledges a known failure (state in
`lane-watch-acks.json`): (g) stays quiet for that job until a healthy launchd tick (`launchd_clear_markers`) follows, and speaks again if
a `launchd_escalate` line appears after the ack or the night misses its start (`night_checks`: start, end, grace minutes). Settings, lane globs, `parked` branches (deliberately
unlanded: a reason and a `parked_at` stamp; the entry stops hiding the branch `parked_hours` = 72 h later), and `known_flaky` live in
`.github/ci/lane-watch.json`; `extra_repos` (a non-fn64 repo whose worktrees get the unlanded/idle checks, e.g. the FAKI
repo) lives only in the untracked `lane-watch-local.json` beside the output file, whose keys override the tracked ones (its `parked` entries are added to the tracked ones, so a branch of another repo can be parked without naming it in git). MacBook lanes have no Studio worktree; their activity is the newest commit on
`origin/mbp/<lane>/*`. Owner idleness comes from a fresh thread
status and otherwise from process cwds and worktree activity; without `lane-assignments.json` the idle-lane
check does not run. A finding is a prompt to look, not a verdict: the only mechanical fixes are a nudge to retry
`land.sh`, naming a known flake, and releasing a slot whose holder pid is dead; a live process is never killed.

## Post-land full gate (main-watch)

`scripts/main-watch.py loop` runs `local-gate.sh --full` on each new `origin/main` head
in its own worktree (`<git-common-dir>/fn64-main-watch/main-watch-wt`; a basename of its own, since
`pipeline-build-root.sh` keys the cargo target dir by it). It coalesces: heads
that land during a run are covered by the next run on the newest head. A head whose tree
has an exhaustive receipt (`has-receipt --full --exhaustive`) counts as green without a run.

- One watcher per repository. A lock file is held by the watcher and passed to every
  child. A new watcher also refuses to start while any process still has its cwd in the
  watcher worktree, so a killed watcher's gate or `land.sh` is never reset underneath.
  A timed-out step's whole process group is killed, and the worktree is never reset
  while any process still runs in it.
- Before the gate, the watcher checks the Git worktree registration and probes the checkout and
  Cargo target for writes. It honors `CARGO_TARGET_DIR`, then `CARGO_BUILD_TARGET_DIR`, then
  `target`. It can recreate its own missing checkout, local target or keyed build directory.
  A repair retries that exact SHA once, even if main has advanced. Missing external overrides,
  redirected checkouts or unsafe repairs leave the SHA unchecked and never trigger a revert.
- `state.json` tracks consecutive distinct failing heads by step, including `build-preflight`,
  `gate-start` and failures without a recorded step. A failed gate counts even if the diagnostic
  replay passes. Head three writes one alert to stderr, `notices.jsonl` and `alerts.jsonl`
  under `fn64-main-watch`. Rechecking a SHA cannot advance the streak. A passing gate or
  exhaustive receipt clears it. An optional `FN64_MAIN_WATCH_ALERT_CMD` receives the JSON line
  on stdin without a shell. A failed hook gets its own notice.
- A gate stopped by a signal from outside (its shell killed, or `pipeline-gate-run`'s
  128+N for a direct kill) with no step recording a failure is no verdict: an
  `inconclusive` notice, no red marker, the head stays unchecked and no pass is counted, so
  the next pass gates it again. A step that itself died of a signal is a step failure.
- A gate that fails before it records any step tested nothing, so it is also no verdict. Examples
  are a checkout, PATH or disk that is not ready, such as the `getcwd` EINTR right after a reboot
  that made 56c73e965 falsely red. It gets an `inconclusive` notice, no red marker and no pass,
  and the next pass gates the head again. The third such failure in a row on one head posts a
  single `cannot-start` notice: the watcher cannot test `main` until someone fixes it. `alive`
  lapses on its own because no pass completes.
- On a failure it writes `<git-common-dir>/fn64-main-red.json` (status only) and re-runs
  the failing step. Each step's timing record carries the exact command
  (`scripts/gate-timings.py`, `argv`); a step's name is only a label.
  - Every failed step is re-run (feature lanes keep going after a failure). The first
    one that fails again is bisected. If all of them pass, the failure is a flake and
    nothing is reverted. A re-run that times out, a build-slot wait included, decides
    nothing: the failure is reported as inconclusive and nothing is reverted.
  - Otherwise it bisects the first-parent commits since the last green head. The commit
    it names must fail again while its first parent passes, or nothing is reverted.
  - A merge, a last green head off the first-parent chain, a step with no recorded
    command, and a `main` that passes the step by revert time are reported, not
    reverted. So is a revert that does not apply. The revert is made on the `main` that
    was just checked; a fix landing after that check is not seen, and the revert then
    lands on top of it (the lane is told either way).
  - Otherwise the watcher reverts the culprit on `origin/main` (never a force-push). The
    revert lands with `land.sh --holder main-watch-revert --full`, full gate and train
    included.
- Only a revert found on `main` afterwards, with the same patch as the watcher's own, is
  appended to
  `<git-common-dir>/fn64-land-train/reverted.jsonl`, with the lane (`holder`, `key`,
  original commit) from `landed.jsonl`, or from `inflight.json` for a train killed
  before recording. Fast-forward landings are recorded there too.
  That lane's next `land.sh` prints the revert first; a notice is marked shown only after
  it was printed. A revert in flight when the watcher stopped is settled at its next
  start, but not while a train still holds it queued or claimed. Every outcome (green
  again, flaky, red, inconclusive, reverted, not reverted) is a line in
  `fn64-main-watch/notices.jsonl`. The red marker clears on the next green
  head. A head is marked checked only once its diagnosis is complete, so an error part
  way through means the next pass gates it again.
- `main-watch.py alive` exits 0 while a loop runs, its heartbeat is under 10 minutes old
  its last completed pass is under 3 hours old, and a pass under 3 hours old found main
  green (a red or flaky head, or a re-check of one, does not count). A gate run is stopped
  after 2 hours.
  An affected-scope pre-land receipt is safe only while the watcher is alive, so with no
  watcher, or a stuck one, landings fall back to the full gate. `main-watch.py status`
  prints the last green and last checked heads and the red marker.
- On Studio the loop runs from its own pinned checkout
  (`~/.t3/worktrees/fn64/main-watch-runner`) under a pm-installed LaunchAgent
  (KeepAlive). Between passes, when the checkout is clean and behind `origin/main`, it
  fast-forwards the checkout, and re-execs if `scripts/main-watch.py` changed, so a landed
  change to the watcher needs no manual restart. Other Studio agents (the pipeline
  utilization sampler) run their scripts from this checkout, so they stay current within
  one pass.

## Checkout and log paths

For installations with sibling checkouts, set `FN64_CODE_ROOT` to the absolute
parent of `fn64/` and `pm/`. The installed tools retain their existing external
disk layout by default. The utilization sampler accepts `--repo` and reads
`FN64_EXTERNAL_VOLUME` for its free-space measurement. The build-root tests
also use that volume for cross-device fixtures.

The watcher uses its own checkout when run from source. A cached copy uses
`$FN64_CODE_ROOT/fn64`. Pass `--repo` to select another checkout. The watcher
skips the primary worktree. Set `FN64_WATCH_STATE` to override the private
state directory shown above. Relative log paths use that directory, including
overrides from the local settings file. Absolute paths and `~/` work too.
Missing logs supply no observations.

## Build slots (the Studio CPU cap)

`CARGO_BUILD_JOBS` is per invocation, so independent cargo/nextest runs add up:
a load of 110 on 18 cores was seen with 7+ concurrent builds. The Studio-wide
cap is the shared `build` slot pool (`~/.config/pm/locks/slots/build`,
capacity 3, shared by every project; policy in `pm/src/lib/capacity-policy.json`).

- `scripts/cargo-slot.sh <cargo args>` waits for a slot, then runs cargo. Use it
  for every cargo/nextest call outside the gate scripts.
- `scripts/pipeline-slot.sh -- <command...>` is the same for any heavy command
  (corpus shards, probe builds).
- `local-gate.sh` takes one slot for the whole gate; `land.sh` gets its slot
  through the gate.
- Holding a slot sets `CARGO_BUILD_JOBS` (`scripts/pipeline-slot-jobs.sh`): 6 while at most two build slots
  are held, 4 when three are held or the 5-minute load is at least 20, 3 when four are held (the landing's
  reserved slot on top of three) or the 5-minute load is above 32. One cargo at `-j6` already fills 6 cores
  through the jobserver, and a single rustc was measured at 645% and later 875% CPU because sccache passes
  it no jobserver, so busy slots at 6 saturate the 18-core Studio before nextest, links or the `run` pool
  add anything. `local-gate.sh` picks again before each cargo step, because the slots held and the load
  change over a gate's 15 minutes; a plain `cargo-slot.sh` call keeps the value it got. Set
  `CARGO_BUILD_JOBS` explicitly to override (then nothing re-picks), or `FN64_BUILD_JOBS_ADAPTIVE=off`.
- Every heavy command goes through a pool: probes, captures and sweeps use `--pool run` (capacity 6, load-gated
  at 24), cargo uses `build`. A sweep with `--jobs N` takes a `run` slot per child.
- Re-entrant: `FN64_BUILD_SLOT_HELD` marks a tree that already owns a slot.
  `FN64_BUILD_SLOT=off` opts out on hosts without the Studio pm tooling.
- Lock order: `ship-lock` before a slot, never wait for `ship-lock` while holding
  a slot. `land.sh` takes its `--fast` slot inside `ship-lock`, which follows that order.
- Waiting class (`--class`, or `PM_SLOT_CLASS` in the environment; priority order
  `land > candidate > diag > ci`, served by class, then arrival):
  - `land`: holds `ship-lock` or gates a branch about to land (`scripts/land.sh` and
    `scripts/local-gate.sh` default to `PM_SLOT_CLASS=land`, and `build-slot.mjs` /
    `pipeline-slot.sh` default to `land` under `PM_SHIP_LOCK_HELD=1`).
  - `candidate`: the build for an A/B or candidate probe on a branch about to land
    (`scripts/probe-at-main.sh` defaults to `PM_SLOT_CLASS=candidate`, overrideable via
    `PM_SLOT_CLASS`).
  - `diag`: exploratory cargo runs and stamped diagnostics (`scripts/cargo-slot.sh` and
    `scripts/pipeline-slot.sh` default to `PM_SLOT_CLASS=diag`, overrideable via
    `PM_SLOT_CLASS`). A `diag` waiting 45 minutes is served as `candidate`.
  - `ci`: post-land `main-watch` gates/bisects and post-push CI (`scripts/main-watch.py`
    exports `PM_SLOT_CLASS=ci` and `FN64_MAIN_WATCH=1` for gates and bisects, while
    reverts land with `PM_SLOT_CLASS=land`; `scripts/local-gate.sh` also defaults to
    `PM_SLOT_CLASS=ci` when `--holder main-watch` or `FN64_MAIN_WATCH=1` so post-land
    full gates never starve pre-land gates). A `ci` waiting 30 minutes is served as `diag`.
  `scripts/pipeline-slot.sh` passes `--class` explicitly to `build-slot.mjs exec`. The pm
  repo's slot-lock library and capacity doc own the promotion and admission rules.
- Inspect: `node ~/.config/pm/bin/build-slot.mjs status --pool build`.

The self-hosted macOS runner (`studio-fn64`) is covered by a `cargo` shim ahead
of the real one on the runner's job PATH, so the desktop job takes a slot per
cargo call without editing `ci.yml`. Install or repair it with
`scripts/pipeline-install-runner-slot.sh --restart` (restart only when idle).
The shim queues as `--class ci`: in the shared build pool a CI waiter is served after every
lane gate that is waiting (and only takes capacity they cannot use), and after 30 minutes of
waiting it is served as `diag`. Post-push CI is a signal, not the landing critical
path. The shim is replaced by rename, so re-installing it never rewrites a shim a running job is
reading, and no runner restart is needed for it to take effect.

## Utilization log

The pm repo installs a per-user LaunchAgent (`dev.fn64.pipeline-util-log`, via its Studio daemon sync) that runs
`scripts/pipeline-util-log.py` from the main-watch checkout once a minute and appends one record to
`~/.local/state/pm/fn64-util.jsonl` (0600): 1/5/15-minute load, build and run pool
`{active, capacity, waiting}`, the ship-lock holder, its age and waiters, running gates, the
merge-train queue, cores used by rustc, and free GiB on the Data and External volumes.
`external_readable` says whether the sampler could read the repository’s Git directory. When
it is false, running gates and the merge-train queue are recorded as null (unknown), not 0.
Use `sccache.cores` for compile load, not `rustc.cores`. sccache is the global rustc-wrapper,
so rustc runs as a child of the sccache server, and most rustc processes start and end between
two samples. `rustc.cores` counts only the rustc processes a sample sees (it reported 0 in 148
of 170 samples on 15 Dec). `sccache.cores` is the CPU of every compile the server reaped since
the previous sample (`proc_pid_rusage`, macOS). Per-gate lifecycle and CPU records are described
in docs/CI.md (`gate-events.jsonl`, `scripts/gate_measure.py report`). A sample
below 50 GiB free on Data also prints a warning line to the agent's stderr file. The aim,
"only more hardware would help", is CPU near capacity with queue wait near zero:
`python3 scripts/pipeline-util-log.py summary --hours 1` prints load, the share of samples
above 24, slot waiting, lock hold time and minimum free disk.

### Gate-speed backlog (pipeline review, 15 Dec 2026)

An independent read-only review of 19 landings (15:00–18:32 that day) measured where gate time
went: lane gates averaged 961 s per landing, train gates 151 s, and watcher attempts 440 s. Its
figures are review estimates to test, not benchmark results; the full text is kept at
`~/.local/state/pm/fn64-corpus-audit/gate-speed/pipeline-review-2026-12-15.md`. The work, in
the order it lands, each landing separately with its measured saving:

1. The fixture-timings rerun of every self-test is full-gate only (light and full-only). The review
   estimated about 36 s of fast-gate wall saved per train gate.
2. `.github/ci/mbp-poll.json` is inert-first: only the MBP poller reads it, from main. Estimated
   about 765–815 s per such change. Tests cover JSON-only, JSON plus Rust, and full triggers.
3. A freshness preflight before a standalone gate meant for landing, rechecked after a long slot
   wait (one 1,301 s pass was refused 86 minutes stale). The ship path is: sync, then call
   `land.sh` directly.
4. The `cargo hack --each-feature` pilot now selects the matrix by manifest and lane
   inputs as described under Affected-crates scope. Selected affected runs still record
   shadow timings. The watcher and scheduled portable matrix run all combinations.
5. Measurement records: queued, admitted, started and ended times, class, scope, and CPU per
   child including sccache and compiler workers. The rustc sampler reports 0 cores in 148 of 170
   samples because it only counts PIDs alive at two samples. Done: per-gate records in
   `gate-events.jsonl` (docs/CI.md, `scripts/gate_measure.py report`) and the sampler's
   `sccache.cores`. Per-gate compile CPU is a polled lower bound; enqueue-to-push for item 6
   still comes from the merge train's results.
6. Concurrency trial: when congested, 2 ordinary builds plus the priority slot, with nextest
   threads matched to the active builds. It is judged by landed fixes per hour and p50/p90
   enqueue-to-push time, and reverted if worse. Both come from `scripts/gate_measure.py
   report`; train results carry `enqueued` from 16 Dec, so a baseline under the current pool
   policy has to build up before the trial changes it. `scripts/pipeline_trial.py start
   [--hours N]` sets the shared `build` pool to 2 in pm's installed `capacity-policy.json` (the
   ship-lock holder's reserved slot stays on top), marks the file with the trial's id, and
   creates `<git-common-dir>/fn64-gate-runs/trial-nextest-match`, under which local-gate.sh sets
   NEXTEST_TEST_THREADS to the CARGO_BUILD_JOBS it picks before each step. It refuses until the
   corpus-ledger nightly for the day has finished (the trial measures landings, not the batch),
   unless the policy is byte for byte what pm's last sync installed (pool 3, unmarked), and unless
   the minute utilization sampler's launchd job is loaded and its last three records, a minute
   apart, ran the trial's check. The sampler runs that check before it samples. The check and its reports run no git
   binary: under launchd, git's open() of the runner worktree's gitfile, which points into
   the external disk, blocks (it stalled the sampler for two hours on 16 Dec), while the sampler's
   own Python reads there worked until consent was lost; `gate_measure.git_common_dir` reads the
   gitfile instead. Launchd agents can lose access to that disk altogether (from about 05:26Z
   on 16 Dec, every External read failed or blocked), so: the idle check touches only ~/.config
   and ~/.local (the flag only when a rollback left it); each sampler run bounds the trial check
   (20 s) and the sample (25 s) with a SIGALRM deadline; each record carries `external_readable`; and
   `start` also requires `external_readable` in those three records. That check rolls
   back to 3 and removes the flag when load1 was above 28 at ten samples in a row, when the window
   ends, when the trial's state or the policy cannot be used, or when it finds the marker with no
   active trial; a pm sync that rewrites the policy ends the trial without a write.
   A rollback that cannot write stays pending, retries every minute and alerts. `stop` rolls back
   by hand. `status` shows the `gate_measure.py report` saved for the N hours before the start
   and the one for the trial window, saved at its end. Nonclaim: pm has no policy lock, so a
   writer that lands between the trial's last re-read and its atomic replace is not detected
   (accepted; pm deploys are held during a trial). Two mitigations: while a trial runs,
   `~/.config/pm/capacity-trial-active` names it, for pm's daemon sync to warn about; and after
   each rollback the trial writes back the exact policy bytes pm's last sync installed (the
   commit and hash in `~/.config/pm/installed.json`), so a racing sync's write is reapplied. It
   does so only over the exact bytes the trial wrote; an edit made during the trial is kept, and
   the trial alerts.

Deferred by the review:
- shared writable targets;
- blanket APFS target cloning;
- global incremental compilation and CGU changes;
- AOT ABI decoupling, default LTO and PGO, until hit rates and break-even are measured.

## Build output lives on the External volume

The Data volume is small and a gate writes about 0.7 GB a minute into `target/`. `pipeline-slot.sh`
(so `cargo-slot.sh`, `local-gate.sh` and `land.sh`) points cargo at
`$FN64_BUILD_ROOT/targets/<folder name>-<hash of the worktree's path>/target` (default
`/Volumes/External/fn64-builds`): one target dir per worktree, only on another disk. The hash is there
because worktrees can share a folder name (the merge train's and the post-land watcher's checkouts were
both `worktree`), and two worktrees on one target dir block each other's cargo lock and invalidate each
other's path-keyed fingerprints. A symlink made before the hash existed is followed as it is; if two
symlinks point at one directory, `scripts/pipeline-migrate-targets.sh --fix-shared-links` gives the
second its own (it then builds cold once).

- A caller that sets `CARGO_TARGET_DIR` or `CARGO_BUILD_TARGET_DIR` keeps its own.
- A new worktree gets `./target` as a symlink to its External dir when it is created: the shared
  `post-checkout` hook (`scripts/pipeline-install-hooks.sh`, run once per host) calls
  `scripts/pipeline-post-checkout.sh`, so `git worktree add` by T3, a lane or the train links it before
  anything builds. A bare `cargo` (or a lint that shells out to it) in an unlinked worktree is what
  used to start a cold build on the internal disk.
- A real, non-empty `./target` on the system volume makes `pipeline-slot.sh` (so the gate, `land.sh` and
  `cargo-slot.sh`) refuse with the migrate command, because a cold workspace build is about 8 GB per worktree;
  `FN64_TARGET_ON_DATA=allow` overrides it. On the same volume as the build root it is left alone.
  Setup and migration both require a readable device ID for each directory when comparing volumes.
  To preserve warm builds, `scripts/pipeline-migrate-targets.sh [--dry-run]` moves each *idle* worktree's
  `target/` to the External path and leaves a `target` symlink for tools that hard-code it. Idle means
  no process has the worktree path in its command line and nothing in `target/` changed in the last
  10 minutes; it skips the rest and reports them. It deletes no worktree, branch or source file.
- Volume not mounted: cargo builds in `./target` and `pipeline-slot.sh` prints a warning.
- sccache's cache (`SCCACHE_DIR`) lives under the same root, in `sccache/`.
- Lane 8 owns the AOT shard root, also under the External volume; its contract is in its own doc.

## Durable evidence

Any corpus sweep, census, gate or capture output that another lane or the corpus
scoreboard depends on goes under `~/.local/state/pm/fn64-corpus-audit/` (mode
0600, directories 0700), never only in a session scratchpad. Scratchpads
(`/private/tmp/...`) disappear on reboot or routine cleanup; a claim whose
evidence lived only there cannot be re-checked. Write there directly, or copy
the file there before citing it. Evidence is never committed to git.

## Corpus A/B: compare on the baseline's exact commit

A corpus A/B measures the candidate **cherry-picked onto the baseline's exact sha**, as
local commits that are never pushed. The other valid pairing is the candidate against
`main` at the candidate's own merge-base. Never compare a branch built on an old base
against a newer `main`: every landing in between shows up as a difference, and the
candidate gets blamed for it.

Observed 2026-12-15 (2C, corpus ledger #160): two unrelated PRs on old bases each showed
the same 7 "regressions" (0 gfx tasks) against `c6afd41b4`. The cause was the boot fixes
that landed after `c8c2e41fb`, which the old-base branches lacked. Neither PR touched them.

Build each side's probe with `scripts/probe-at-main.sh --ref <sha-or-local-branch>`, never by
copying `./target/...`: a worktree's target dir lives under the build root, so a copy from
`./target` can be an old build (2C copied two "rebased" probes that were byte-identical to an
earlier one). `probe-at-main.sh` takes the path from cargo's own JSON `executable` message,
files the binary under the commit it was built from, and refuses (exit 3) a `k10-probe` binary
that does not carry that commit's sha. A cherry-picked candidate is a local commit, so `--ref`
takes it; the cache is shared across worktrees.

Take a main baseline only from `probe-at-main.sh`. It builds each tool once per main sha for
every lane: of 43 baseline builds on 2026-12-15 none was repeated. A probe from a plain `cargo build`
carries no `FN64_BUILD_SHA`, so nothing ties it to a commit. It is not a baseline, and a diff
against it is not evidence. A build with its own profile (an AOT gate build, say) is the
candidate side; build its baseline with the same script and profile, and record the sha.

Record the baseline sha and the candidate's base in the run record. A diff whose two
sides do not share a base is not evidence for or against the candidate.

### AOT field baseline

Use the same pinned base, preset, runtime flags and private replay for each side.
Run once per admitted rank, with `ROM`, `PADS` and a fresh private `OUT` directory
outside the checkout. Repeat with `ref=$candidate` and a separate output directory.
Both revisions must support the [field cache](FAST-LOOP.md#reuse-an-exact-field-link).

```sh
umask 077
candidate=$(git rev-parse HEAD)
base=$(git merge-base "$candidate" origin/main)
ref=$base
export FN64_ABSENT_N64DD=1 FN64_MPROTECT_BARRIER=1 FN64_DISPATCH_CENSUS=1
scripts/probe-at-main.sh --ref "$ref" --aot "$ROM" --profile play-o3-thin \
  --receipt "$OUT/build.json" --holder field-baseline -- \
  --fields 600 --timeout-secs 300 --field-replay "$PADS" --record "$OUT/record.json"
```

Without `--` and its arguments, stdout is the cached executable path. With
`--`, the helper supplies `--rom` and runs a verified copy in the run pool.
Keep the original K10 record. Check `path=aot`, the revision and profile,
positive generated work and all 600 deliveries. For [ledger recording](CORPUS-LEDGER.md#build-identity)
use `--kind aot-600f`, the receipt's `driver_cache.executable_sha256` as
`--binary` and the exact runtime flags. Use `--scope candidate --base "$base"`
for the candidate. A refusal returns nonzero with its typed reason in the
receipt and prints no executable.

On Unix both worktrees must share the same private `FN64_AOT_ROOT`. Under it,
`probe-at-main-v1` retains three clean tool exports and their isolated targets.
Each pairs discover and K10 from one archive. Lookup reruns admission, emits
the live sources and checks shard and driver digests without compiling. Only
misses take a build slot. A hit still runs the requested measurement. Omitting
`--aot` keeps the existing dynamic tool workflow.
