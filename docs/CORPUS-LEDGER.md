# Corpus ledger

One store of every ROM's stage status and failure signature at every fn64 sha
we measured, with a static dashboard and a few text queries. The code is
`tools/corpus-ledger/`; the data is private and never enters git.

## The lane instruction

After every corpus run, record it:

    python3 tools/corpus-ledger/ledger.py record --kind <kind> --sha <fn64 sha> [--scope candidate] [--lane "<lane>"] [--knobs "<fields, timeout, env>"] <results>

`<results>` is the run's JSONL (one row per ROM, naming it by `sha256` or a
unique hex prefix in `rom`), a corpus-reel `full-<sha>[-<tag>]/` directory, or
a Stage D output directory. `--sha` is the fn64 commit the binary was built at;
the ledger refuses a sha it cannot find in git, so fetch first. Use
`--scope candidate` for a PR or branch tree: candidate runs show in history and
diff but never in the latest-main matrix or the funnel. Kinds:

| kind | what it measures |
|---|---|
| `discover` | `fn64-discover` per ROM |
| `aot-gate` | Stage A: `gate_rom_recompile` (cold, or after boot capture) |
| `boot-capture` | boot capture before the gate |
| `sweep-60f`, `sweep-180f` | runtime probe at that horizon |
| `census-600f`, `census-1800f` | long-window probe with blocked-state census |
| `reel` | corpus reel pass (records its own fn64 commit; `--sha` optional) |
| `stage-d` | Stage D verdicts (`docs/STAGE-D.md`) |
| `diag` | anything else per ROM (spin telemetry, slow lists) |

`record` prints any ROM that dropped a stage against the latest earlier run of
the same kind that included it, appends those to `regressions.jsonl`, and
regenerates `ledger.html`. Recording the same file again is refused.

## Recording from another host

There is one ledger, on the Studio. Do not copy `ledger.sqlite` to another
host, write to the copy, and sync it back: that drops every run the Studio
recorded in between. A lane on the MacBook ships its results to the Studio and
records them there:

    ssh <studio> 'mkdir -p -m 700 ~/.local/state/pm/fn64-corpus-ledger-inbox'
    rsync -a <results> <studio>:.local/state/pm/fn64-corpus-ledger-inbox/
    ssh <studio> 'cd <fn64 checkout> && git fetch -q origin && python3 tools/corpus-ledger/ledger.py record --kind <kind> --sha <fn64 sha> --host <this host> --lane "<lane>" ~/.local/state/pm/fn64-corpus-ledger-inbox/<results name>'

- `rsync -a` keeps the file times; `record` uses the results file's mtime as
  the run's start time unless you pass `--started-at`.
- Rows name ROMs by hash, so the MacBook's ROM paths don't matter. The Studio
  needs the commit: push a branch before you record a candidate run from it.
- Put the MacBook's name in `--host`. Without it, `record` records the
  Studio as the host.
- Concurrent `record` calls are safe. Each one takes SQLite's write lock
  before it checks for a duplicate, waiting up to two minutes for the lock.
  `ledger.html` is replaced atomically.

To read the ledger elsewhere, pull a copy and open it; don't write to it:
`rsync -a <studio>:.local/state/pm/fn64-corpus-ledger/ledger.html .`

## Where things live

`~/.local/state/pm/fn64-corpus-ledger/` (override with `FN64_LEDGER_DIR`),
directory 0700, files 0600:

- `ledger.sqlite`: `runs` (fn64 sha, sha confidence, kind, scope, label, knobs,
  host, start time, source file) and `results` (run x ROM). Both are
  append-only; SQLite triggers reject updates and deletes. `signature_meta`
  holds issue numbers and owner overrides.
- `ledger.html`: the dashboard. Open it as a file; it needs no server. Titles
  come from the private ROM index's file names.
- `regressions.jsonl`: one line per dropped stage, for CoS to route.
- `reconciliation.json`: the last `ledger reconcile` output.

## Queries

    ledger.py diff <shaA|#run> <shaB|#run> [--kind K] [--list] [--titles]
    ledger.py sig <issue number | signature text>
    ledger.py rom <sha prefix | title text>
    ledger.py funnel
    ledger.py issue '<signature>' <n>     # file an issue number against a signature
    ledger.py owner '<signature>' '<lane>'
    ledger.py reconcile

`diff` picks the pair of runs of the same kind with the most ROMs in common,
preferring main-scope runs; name runs as `#<id>` to choose exactly.

## What the columns mean

- **A**: the AOT gate passed (`rc == 0`, no unsupported destinations).
- **B**: `vi_irqs > 0`. **C**: `gfx_tasks > 0`. **NU**: the image is not
  uniform (`non_uniform`, else `blank == false`, else
  `first_nonuniform_field >= 0`). **audio**: nonzero PCM.
- **D**: the Stage D tier, from `none` up through D0, D1 and D2.
- A crashed row that printed no counters counts as not having shown B, C, NU
  or audio in that run, the convention every sweep report has used.
- The matrix and funnel read A from `aot-gate`, B, C and NU from `sweep-60f`,
  and D from `stage-d`, always from main-scope runs, so a longer or shorter
  horizon never flips a ROM. The latest result per ROM wins. Every other kind
  shows in history and diff.

## Failure signatures

`tools/corpus-ledger/signature.py` is the one normalizer; the corpus reel
imports it, so a panic signature here is the reel's GitHub-issue key.

| form | meaning |
|---|---|
| `<crates/...:line> \| <message>` | panic; hex, hashes and digits collapsed, 160 chars |
| `signal:<NAME>`, `exit:<n>` | killed or exited without a panic record |
| `refuse:<reason>` | Stage A refusal |
| `boot-capture:<reason>`, `discover:<reason>` | earlier pipeline failure |
| `stall:<class>[ waits:<events>]` | ran with `rc == 0` but stayed uniform |
| `timeout:<cap>` | a wall or CPU cap ended the run (the reel names its `cap_kind`) |
| `stage-d:<blocker>` | Stage D blocker with no crash record |

Stall classes follow the Lane 2C census: `no-vi/no-pi`, `no-vi/pi`, `no-pi`,
`pi-no-rsp-task`, `audio-no-gfx`, `gfx-uniform` (plus `no-vi` and
`vi-no-rsp-task` when the probe printed no PI counter). `waits:` names the
libultra event sources feeding the queues that game threads block on.
Sweep probes cut panic messages short. Such a signature inherits a reel issue
number only when exactly one filed signature at the same site begins with it.

Owner lanes come from `tools/corpus-ledger/owners.json` (first matching rule).
`ledger owner` overrides one signature.

## How old runs got a sha

`tools/corpus-ledger/legacy-sources.json` lists every output written before
the ledger existed (`ledger.py ingest-legacy` reads it) and, for each, how its
fn64 sha is known: `recorded` (the run wrote it), `filename`, `report`
(REPORT.md or latest-summary.json names it), `landed-pr` (a PR tree measured
just before it landed as that sha), `worktree-base` (built from that main sha
plus uncommitted tool changes), `mtime-main` (main HEAD when the file was
written), or `unknown`, which is left blank and never guessed. The manifest
also lists the files it skips and why.

## Reconciliation at first ingest (2026-12-14)

`ledger reconcile` compared 56 numbers. 47 match. The 9 gaps:

- **Stage A is 5 short at 1372a2de (256 vs 261).** No per-ROM output survives
  for the #721c gate (+6 cold passes, PR #233), so the ledger is 6 short from
  ddd690af on. At bedf2577 the stored gate ran at a 200M capture budget (16
  passes); the landing claim was 14 at 20M, and the #765c gate (+8) left no
  per-ROM file. From 9501231a the stored gate-after-capture passes are one
  more than the summary counts (21 vs 20).
- **The 1800f still-uniform count is 167, not 162 (cluster E: 24, not 19).**
  Lane 2C's clustering called a ROM uniform from `first_nonuniform_field`; the
  ledger uses `blank`, which matches the 60f summaries. Five ROMs rendered a
  non-uniform field and ended blank.
- **Reel signature #309 lists one ROM that the ledger files as
  `timeout:wall_backstop`.** d0a67a40 rewrote that ROM's `record.json` as a
  backstop timeout; the pass's `signatures.json` still lists it under #309.

Lane 1's "vi +7/-2, gfx +4/-0, non-uniform +3/-1, rc0 +2/-2" reproduces
exactly as `ledger diff e3c34760 a1116f79`. Between the cc5d3579 sweep and
a1116f79 the moves are vi +30/-6, gfx +17/-0, non-uniform +14/-1 and
rc0 +17/-3.

## Nonclaims

- The ledger reads what lanes wrote; it re-runs nothing.
- `landed-pr`, `worktree-base` and `mtime-main` shas are attributions, not measurements of
  that exact tree.
- The default owner rules are a first cut from latest-summary.json's cluster
  owners. CoS owns them.
- CI's doc-drift job, and so the local gate, runs `test_ledger.py` and the
  corpus-reel tests. They use synthetic rows only. The Stage D tool tests are
  still not in CI.
