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
2. `scripts/land.sh --holder <lane>` runs the full gate (outside the lock),
   rebases under `ship-lock`, re-runs `--fast` only if `main` moved, then
   fast-forwards `main`.

A full `local-gate.sh` pass on a clean tree records the receipt `land.sh` checks
(`<git-common-dir>/fn64-gate-receipts/<tree>`), so a branch gated once lands without a
second full gate. Do not rebase between the gate and `land.sh`: a rebase changes the
tree and voids the receipt, and `land.sh` already rebases under the lock.

Gates and landings run under `scripts/pipeline-gate-run.py` (own process group, pidfile
`<git-common-dir>/fn64-gate-runs/<holder>.pid`, a logged line when a signal killed the run). Kill only your
own PIDs or group, never `pkill -f` on a shared name; see `docs/CI.md`.

## Build slots (the Studio CPU cap)

`CARGO_BUILD_JOBS` is per invocation, so independent cargo/nextest runs add up:
a load of 110 on 18 cores was seen with 7+ concurrent builds. The Studio-wide
cap is the FactoryOS `build` slot pool (`~/.config/pm/locks/slots/build`,
capacity 3, shared by every project; policy in `pm/src/lib/capacity-policy.json`).

- `scripts/cargo-slot.sh <cargo args>` waits for a slot, then runs cargo. Use it
  for every cargo/nextest call outside the gate scripts.
- `scripts/pipeline-slot.sh -- <command...>` is the same for any heavy command
  (corpus shards, probe builds).
- `local-gate.sh` takes one slot for the whole gate; `land.sh` gets its slot
  through the gate.
- Holding a slot sets `CARGO_BUILD_JOBS=8` (3 slots x 8 jobs is about the core
  count, since rustc adds its own threads). Set it explicitly to override.
- Re-entrant: `FN64_BUILD_SLOT_HELD` marks a tree that already owns a slot.
  `FN64_BUILD_SLOT=off` opts out on hosts without the Studio pm tooling.
- Lock order: `ship-lock` before a slot, never wait for `ship-lock` while holding
  a slot. `land.sh` takes its `--fast` slot inside `ship-lock`, which follows that order.
- Inspect: `node ~/.config/pm/bin/build-slot.mjs status --pool build`.

The self-hosted macOS runner (`studio-fn64`) is covered by a `cargo` shim ahead
of the real one on the runner's job PATH, so the desktop job takes a slot per
cargo call without editing `ci.yml`. Install or repair it with
`scripts/pipeline-install-runner-slot.sh --restart` (restart only when idle).

## Durable evidence

Any corpus sweep, census, gate or capture output that another lane or the corpus
scoreboard depends on goes under `~/.local/state/pm/fn64-corpus-audit/` (mode
0600, directories 0700), never only in a session scratchpad. Scratchpads
(`/private/tmp/...`) disappear on reboot or routine cleanup; a claim whose
evidence lived only there cannot be re-checked. Write there directly, or copy
the file there before citing it. Evidence is never committed to git.
