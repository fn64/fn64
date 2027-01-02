# Corpus ledger

One store of every ROM's stage status and failure signature at every fn64 sha
we measured, with a static dashboard and a few text queries. The code is
`tools/corpus-ledger/`; the data is private and never enters git.

## The lane instruction

After every corpus run, record it:

    python3 tools/corpus-ledger/ledger.py record --kind <kind> --sha <fn64 sha> [--scope candidate] [--lane "<lane>"] [--knobs "<fields, timeout, env>"] <results>

`<results>` is the run's JSONL (one row per ROM, naming it by `sha256` or a
unique hex prefix in `rom`), a file holding one JSON object or a list of
them (k10-probe's multiline `record.json`, whose `completed` outcome reads
as exit 0), a corpus-reel `full-<sha>[-<tag>]/` directory, or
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
| `aot-60f`, `aot-600f` | Lane 8's AOT field harness at that horizon (exec mode `aot`) |
| `reel` | corpus reel pass (records its own fn64 commit; `--sha` optional) |
| `stage-d` | Stage D verdicts (`docs/STAGE-D.md`) |
| `diag` | anything else per ROM (spin telemetry, slow lists) |
| `perf-aot` | the nightly perf job: an AOT binary's host CPU per VI field (`ms_per_vi`) on a fixed field replay, with self-time hotspots (exec mode `aot`) |

The runtime kinds (sweeps, censuses, `aot-*`, `reel`, `diag`) read `rc` as
the guest's exit. A row whose `mode` is set to anything but an exec mode
(`dynamic`, `aot`), such as a capture tool's `capture-plain`, is refused
there: its `rc` is the capture's, and a failed capture would read as a guest
that crashed before its first VI interrupt. Record it as `boot-capture`.

A run recorded under the wrong kind keeps its row; `ledger rekind --run N
--kind K --reason '<why>'` appends to the `rekind` table (append-only; the
latest entry wins; `runs.kind` keeps what the lane recorded), and every view
reads the new kind. It appends a retraction line to `regressions.jsonl` for
each regression logged for that run, then logs any the run shows against
earlier runs of its new kind.

A run recorded under the wrong scope works the same way: `ledger rescope
--run N [--run M ...] --scope candidate --reason '<why>'` appends to the
`rescope` table (`runs.scope` keeps what the lane recorded) and rechecks
each run's logged regressions under its new scope. A candidate's base is
the run's own commit. Use it for a lane's sweep at an old commit that was
recorded as main: as main, its rows read as the latest main result per ROM.

`record` compares each ROM with a main-scope run of the same kind that
included it, prints the regressions, appends them to `regressions.jsonl`, and
regenerates `ledger.html`. Recording the same file again is refused.

`record --ab-arm` (candidate only) records an A/B arm of a main run, the
same sha with its own flags; it logs no regressions, and `diff` compares it.

A `sweep-60f` run is short of the 600-field horizon, so it is never a
regression basis on its own: its drops print as `EARLY WARNING` and go to
`early-warnings.jsonl`, to be confirmed by the next census-600f. A `recheck`
of a sweep-60f run therefore retracts the regressions logged for it before
this rule.

- A main run is compared with the latest earlier main run, in main-history order.
- A candidate run is compared only with main runs measured at its base: the
  main commit its tree was built on, read as `git merge-base <sha>
  origin/main` (else `main`), or given with `record --base <sha>` when git
  cannot find it. A main run at any other commit differs by every change in
  between, so a row that moved says nothing about the candidate's own
  change. With no main run of that kind at its base, `record` says so and
  checks nothing. Candidate runs are never a baseline.
- `ledger recheck --reason '<why>' [--run N ...] [--base <sha>]` re-runs the
  rule for every run with a logged regression (or the runs named): it
  appends a retraction for each logged regression the rule no longer finds,
  and logs any it finds that are not logged. `rekind` does the same for the
  run it re-kinds.
- `ledger retract --run N --rom <prefix> --reason '<why>' [--regression
  '<text>']` withdraws a logged regression the rule cannot see is wrong,
  such as a measurement artifact the stored rows still show. The retraction
  is marked `manual`, and `recheck` never logs that regression for that run
  again.

A regression is a drop in the highest stage a ROM reaches, not a pass turning
into a panic:

- Each ROM and run gets a stage reached. Runtime runs climb none < B (VI live)
  < C (gfx tasks) < NU (non-uniform image), and the highest rung shown counts.
  Gate runs go none < A, Stage D runs go none < D0 < D1 < D2, and discover
  and boot capture go failed < ok.
- A ROM regresses when its stage reached drops (`stage C -> B`), or when it
  stays at the same stage but crashes at fewer VI fields than the earlier run
  reached (`fields 1800 -> 400 at stage B`). Stage D runs compare fields the
  same way within a tier.
- A drop needs evidence: the new row must measure the earlier top rung as
  not shown. A row that did not measure it (no counters, or a Stage D
  `no_record`) has no stage for that comparison, so it is not flagged.
- A ROM that ran 1800 fields without a gfx task and now reaches gfx tasks
  before a known renderer refusal has moved up from B to C. It is progress,
  not a regression.
- A run that exits cleanly, or hits a wall or CPU cap, before the horizon is
  not compared on fields. How far it got depends on the host's load.
- A stage drop from C, NU or a Stage D tier is not compared across an input
  boundary (`views.INPUT_BOUNDARIES`: 3b7d4c91f, #326) when the run past the
  boundary pressed A, as its runner flags or knobs say. Before the boundary
  a press never reached the game, so the two runs measured different
  screens. `record` and `recheck` print each such pair as `input boundary,
  not compared` and log nothing for it. A drop to no VI at all and a
  crash-field drop still compare, and so does a pair whose later run did not
  press: neither side measured input. A run whose sha git cannot place
  compares as before.
- An aot-gate row is compared with the latest earlier row at the same
  `gate_input`. A cold gate compiles only what it finds unaided. A capture
  gate also compiles what a boot capture reached, so a ROM can pass with
  capture and refuse cold at the same sha. When the latest earlier row was
  gated the other way and the ROM drops against it, `record` and `recheck`
  print `gate input changed, not compared` and log nothing for that pair.
  A row with no recorded `gate_input` compares with any row.
- Each entry also carries `first_gfx_field` before and after, where the probe
  printed it, and `"rule": "stage-reached"`. Lines written before this rule
  carry a `dropped` list instead.
- `perf-aot` runs have no stages. Each row is compared on `ms_per_vi` with the
  previous main perf run. The row regresses when the value rises by more than
  5% (`views.PERF_REGRESSION`), printed as `perf 10.50 -> 11.10 ms/VI (+5.7%)`,
  or when a ROM that measured before now fails. These entries carry
  `"rule": "perf-ms-per-vi"`. A row whose AOT build is refused has no
  measurement, so it is not compared.

`ledger diff` lists stage regressions the same way. Its per-metric up/down
counts, and the dashboard's diff, are metric moves only. A ROM can lose one
metric while reaching a higher stage.

- `record` reads the source once; the run's digest and its rows come from the
  same bytes, even if a lane rewrites the file meanwhile. The digest covers the
  per-ROM measurement files (a JSONL; a reel's play records; Stage D's
  verdicts.json); sidecars (a reel's signatures.json, Stage D's run.json) are
  read from the same snapshot but do not change a run's identity.
- `record` refuses a source that changes while it reads it; record it again
  once the lane has finished. It stamps each file (device, inode, size, mtime,
  ctime) and the source directory before reading. Each file is read through an
  open descriptor whose stamp must still match, and at the end the file set and
  every stamp must be unchanged. That catches a rewrite, a replacement, a
  rewrite that restores the mtime, and a directory swapped and restored mid-read.
  It cannot catch a file that a lane left half-written before `record` began.
- For `--kind stage-d`, a `verdicts.json` path means its directory, so both
  spellings name one run. For every other kind a file is a file, whatever its
  name. `--kind reel` refuses a file.
- One transaction holds the run, its results, the reel's issue numbers and
  the inferred issue links. If any step fails, nothing is written and the same
  source can be recorded again.
- Every row, whatever the source shape, must name a ROM in the index (or the
  normalized key an index row aliases to; see "ROM keys").
- `--started-at` takes an ISO-8601 time with a zone; anything else, including
  an empty value, is refused before a write. Without it the run starts at the
  source's mtime, kept to the microsecond so runs written within one second keep
  their order. The time comes from the stamp `record` checked, not a later stat.
- A reel's `signatures.json` issue must be null or a positive integer;
  `true`, `1.9`, `0` or `"12"` make `record` refuse the source.
- A row written under a normalized key that is not itself an index entry
  counts, by index row, as the lowest index row aliased to it when it was
  recorded. `record` stores that row with the result (`results.index_row`),
  so aliases added later never move a stored result. A result recorded before
  that column existed keeps the old rule (the lowest index row aliased to it
  now), and `reconcile` reports every such result as a gap. The live ledger
  had none when the column was added.

### Build identity

Runs that feed the same-build chain also say what ran:

    ... record ... --mode dynamic|aot --binary <executable or its sha256> --flags "<runtime flags>" --policy <input policy id> --seed <seed|none> <results>

- `--mode`: `dynamic` (the runtime) or `aot` (an AOT binary). The `aot-60f`
  and `aot-600f` kinds (Lane 8's AOT field harness) are always `aot`, and
  `--mode dynamic` is refused for them. They are their own series: a
  regression compares an `aot-60f` result only with an earlier `aot-60f`
  result, `diff` pairs only runs of one kind, and the matrix and funnel read
  B from dynamic `sweep-60f` and C and NU from dynamic `census-600f` alone. The same-build chain takes them
  as image runs, and `chain --mode aot` keeps only them.
- `--binary`: a path is hashed by `record`, or pass the sha256 itself.
- `--flags`: the runtime flags, verbatim. Pass `""` for none, and pass the
  same string every time for the same flags.
- `--policy`: the input policy. A Stage D source (`policy_sha256` in each
  measured ROM's `runs/<rom>/driven/run.json`; a `no_record` verdict measured
  nothing) or a reel (each record's
  `capture.input.sha256`) records its own. The run takes it only when every
  measured ROM records the same one; sidecars of ROMs the source did not
  measure are ignored. `record` refuses a `--policy` that disagrees, and a
  source that mixes policies. When some measured ROMs record none, the policy
  stays unknown unless `--policy` names it.
- `--seed`: the RNG seed, or `none` for a run that has no seed. A blank
  policy or seed is refused.

The build key hashes commit, mode, binary and flags; the run key hashes the
build key, run kind, policy and seed. A part left out is recorded as unknown,
not guessed. `record` prints both keys or lists the parts it lacks. Segments of
one resumable run share a run key.

### Result identity and reuse

A run key alone does not make two results comparable. A result also depends
on the horizon, the timeout, every runner knob, the instrumentation and the
environment. `--identity` (JSON, or a file holding it) names the rest:

    {"base": "<40-hex main commit>", "horizon_fields": 600, "timeout_s": 120,
     "knobs": ["--fields", "600", ...], "instrumentation": ["diag-census"],
     "env": {"FN64_NO_AUDIO": "1"}, "schema": "<row schema id>"}

- `base` is the exact main merge base. For a main run it must be the run's
  own commit. For a candidate it must be the candidate's `--base`.
- `knobs` is the runner's argv without ROM and output paths.
- All seven fields are required, and `record` refuses an incomplete identity.

With a complete run key and an identity, `record` gives each result a
`result_key`: a hash of the run key, the identity and the ROM. It prints
`results keyed`, or `results unkeyed` with the reason. Runs recorded before
this (schema 9) have no result keys, and nothing is reused from them.

    ledger.py reuse --kind K --sha <main commit> --mode M --binary B --flags F \
        --policy P --seed S --identity <json> [--roms <file>] [--json]

`reuse` lists the ROMs a run with exactly that description can take from
main, and the ROMs it still has to run. With `--json` it prints the rows to
reuse. Each row is copied as stored, with its timings removed (`elapsed`,
CPU per field and the like) and a `reused_from` naming the source run.
`reuse` only takes a result that meets all of these:

- it is from a main run of the same kind. Candidate rows are never main
  evidence, even under the same key;
- its result key matches, so the commit, binary, flags, policy, seed,
  horizon, timeout, knobs, instrumentation, environment and schema all match.
  A different commit is a different key, so results from an older base are
  never reused;
- it measured something (it has a stage reached), with a known rc. Timeouts,
  including harness timeouts, are not taken;
- it is not a `perf-aot` row. Timings are measurements of the host on the
  day.

The nightly census jobs record complete identities and call `reuse` before
they run. A lane's A/B can do the same for its main arm. A candidate arm
never finds main rows under its own key unless main ran the exact same
description.

## Recording from another host

There is one ledger, on the Studio. Do not copy `ledger.sqlite` to another
host, write to the copy, and sync it back: that drops every run the Studio
recorded in between. A lane on the MacBook ships its results to the Studio and
records them there:

    box=.local/state/pm/fn64-corpus-ledger-inbox/<lane>-<fn64 sha>-<UTC time>
    ssh <studio> "mkdir -p -m 700 ~/.local/state/pm/fn64-corpus-ledger-inbox && mkdir -m 700 ~/$box"
    rsync -a <results> <studio>:$box/
    ssh <studio> "cd <fn64 checkout> && git fetch -q origin && python3 tools/corpus-ledger/ledger.py record --kind <kind> --sha <fn64 sha> --host <this host> --lane '<lane>' ~/$box/<results name>"

- Give every upload its own inbox directory, as above. Two lanes writing one
  path can swap each other's results under the wrong sha; `mkdir` without
  `-p` fails if the directory exists.
- `rsync -a` keeps the file times; `record` uses the results file's mtime as
  the run's start time unless you pass `--started-at`.
- Rows name ROMs by hash, so the MacBook's ROM paths don't matter. The Studio
  needs the commit: push a branch before you record a candidate run from it.
- Put the MacBook's name in `--host`. Without it, `record` records the
  Studio as the host. A main-scope run from another host is evidence only:
  it never counts in the scoreboard (see [Scoreboard](#scoreboard)), but it
  is a base for candidates from that host, so record an A/B's base as main
  there as before.
- Concurrent `record` calls are safe. Each one takes SQLite's write lock
  before it checks for a duplicate, waiting up to two minutes for the lock;
  reads take one snapshot; `ledger.html` is rendered from a snapshot taken
  under a lock and replaced atomically, so the newest snapshot lands last.

To read the ledger elsewhere, pull the dashboard into the same private
directory and open it there. It holds titles and ROM hashes, so never pull it
into a checkout:

    mkdir -p -m 700 ~/.local/state/pm/fn64-corpus-ledger
    rsync -a <studio>:.local/state/pm/fn64-corpus-ledger/ledger.html ~/.local/state/pm/fn64-corpus-ledger/

The repo's `.gitignore` also lists the ledger's file names as a backstop.

## ROM keys

The ledger keys a ROM by the sha256 of its image in big-endian (`.z64`) byte
order, the way `crates/fn64-discover-core/src/rom.rs` normalizes it. The active
index is meant to list one entry per normalized key. Historical indexes can
list more than one byte order or list the same file under both its on-disk
and normalized hashes.

- `ledger.py alias --compute` hashes each index ROM's file the way rom.rs
  does and records raw key -> ROM key in `rom_alias` (append-only). It only
  hashes index rows it has not seen; `--recheck` rehashes all of them. A file
  whose on-disk and normalized hashes both differ from its index entry is
  refused, so a replaced file never gets a permanent wrong alias.
- `ledger.py alias <map.json>` imports a map another lane wrote (a JSON object
  of raw sha256 -> normalized sha256, optionally under `"map"`). The whole map
  is refused if a raw key is not in the index, already aliases a different ROM
  key, or would chain (its ROM key is an index row aliasing elsewhere).
- Results keep the key the lane wrote. Views map it to the ROM key; twins in
  one run collapse to the row written under the normalized key, else the lowest
  raw key. A swapped file without a twin counts as its one index row whichever
  key a lane wrote. `ledger reconcile` checks that twins never disagree within
  a run (any metric, the Stage D tier, or the signature).
- A retired index key remains in `rom_alias`. `ledger rom` accepts its hash
  prefix when the normalized ROM is still indexed. The historical row view
  keeps stored row attributions and recognizes former index keys from the
  alias table. `diff` adds `[rows: ...]` when the row counts differ, and
  `reconcile` compares lanes' historical claims against rows.
- `record` and `funnel` warn when index rows have no alias yet, and the
  dashboard shows the same warning.

### Projecting a private index

`unique_index.project_index(index, measurements)` takes the private index
object and a complete map from its `sha256` entries to
`(normalized_sha256, measured_order)` pairs. The caller verifies the files
and the append-only aliases before projection. The helper checks the input
shape, duplicate keys and cohort counts. It chooses measured big endian
first, then a `.z64` suffix, then an on-disk key ahead of the normalized key
for swapped copies, and then the lowest index key. Each selected file keeps
its original `sha256`, path and other metadata. Its `is_new` flag is true
only when all members are new. If any member has `in_compat_33`, the selected
entry carries the union of that membership.

The return is the projected index and a map from normalized keys to groups.
Each group records the selected index key and the original members, including
their entry dictionaries, input positions and measured orders. Keep those
groups private alongside the original index backup. The selected entries
stay in their original relative order. `total` counts selected entries,
`newly_added` counts the selected entries with `is_new` true, and the legacy
`prev_222` field counts the selected older cohort even if its size differs
from 222.

The caller owns the cutover. Compare the normalized scoreboard before and
after and verify that it preserves the previous distinct counts and that all
aliases still resolve. Back up the index and summary before expressing any
saved historical row guards on the prior distinct basis. The ordinary
scoreboard still enforces its no-drop checks against the saved summary.

## Where things live

`~/.local/state/pm/fn64-corpus-ledger/` (override with `FN64_LEDGER_DIR`),
directory 0700, files 0600:

- `ledger.sqlite`: `runs` (fn64 sha, sha confidence, kind, scope, label, knobs,
  host, start time, source file), `results` (run x ROM) and `rom_alias`. All
  three are append-only; SQLite triggers reject updates, deletes and
  `INSERT OR REPLACE` (by key or by explicit rowid), and refuse any rowid at
  or below zero, so a negative rowid can never name a row to replace. The
  tool's own connections turn on `recursive_triggers`; the guards hold without
  it. The triggers stop accidental rewrites, not `DROP TABLE` or deleting the
  file. The schema carries a version (`PRAGMA user_version`). Opening an older
  ledger replaces its guards and adds `results.index_row`, the
  `results.raw_kick_*` counts, `results.counters_from`, `results.gate_input`, `results.ms_per_vi`
  and `results.result_key` (schema 9), and the build identity
  columns of `runs`, including `runs.identity` (schema 9). If the old ledger
  holds a rowid at or below zero, the tool refuses to open it until someone
  inspects that row. `signature_meta` holds
  issue numbers and owner overrides. `resign` holds later signatures for
  stored results (see [Failure signatures](#failure-signatures)); `rekind`
  holds later kinds for stored runs (see the kinds table above), and
  `rescope` later scopes (schema 10).
  `gate_input_attr` holds lanes' later word on what stored aot-gate results
  compiled from (see [Scoreboard](#scoreboard)).
- `ledger.html`: the dashboard. Open it as a file; it needs no server. Titles
  come from the private ROM index's file names. Its Perf tab shows the last 8
  main `perf-aot` runs' ms/VI per rank (▲ marks a rise over 5%), the
  hotspots the ranks share at the latest one, and each rank's top 10.
- `regressions.jsonl`: one line per regression (see the rule above), for CoS
  to route. A line carrying `retracted` withdraws the earlier line for the
  same run, ROM and regression, and says why; `"manual": true` marks one made
  with `retract`.
- `early-warnings.jsonl`: sweep-60f stage drops, one line each, in the
  regression shape; not regressions (see the rule above).
- `reconciliation.json`: the last `ledger reconcile` output.

## Queries

    ledger.py diff <shaA|#run> <shaB|#run> [--kind K] [--list] [--titles]
    ledger.py sig <issue number | signature text>
    ledger.py rom <sha prefix | title text>
    ledger.py funnel
    ledger.py issue '<signature>' <n>     # file an issue number against a signature
    ledger.py resign [--run N --reasons FILE]
    ledger.py rekind --run N --kind K --reason '<why>'
    ledger.py rescope --run N --scope candidate --reason '<why>'
    ledger.py impact [--out F] [--top N] [--cohort-dir D]   # the impact queue
    ledger.py gate-input <file>             # attribute cold/capture to stored aot-gate results
    ledger.py recheck --reason '<why>' [--run N ...] [--base <sha>]
    ledger.py retract --run N --rom <prefix> --reason '<why>' [--regression '<text>']
    ledger.py owner '<signature>' '<lane>'
    ledger.py alias --compute | <map.json>
    ledger.py reconcile
    ledger.py chain <sha> [--mode dynamic|aot] [--list] [--json]
    ledger.py scoreboard

`diff` picks the pair of runs of the same kind with the most ROMs in common,
preferring main-scope runs; name runs as `#<id>` to choose exactly.

## Same-build chain

`ledger chain <sha>` counts how many ROMs go A, then image, then D at one fn64
commit. Every link comes from a run that measured exactly that commit: its sha
is `recorded`, `filename` or `report`, never an attribution (`landed-pr`,
`worktree-base`, `mtime-main`). A reel whose records only partly name a commit
is refused at `record`:

- **A**: the latest aot-gate result at the commit passed.
- **image**: the latest image run (a sweep, census or reel) has B, C and NU.
- **D0, D1, D2**: the latest Stage D tier.

A ROM stops at its first failed link. If no run at the commit holds the ROM
for a link, the ROM stops there and counts as unmeasured, never as a failure.
`--mode` keeps only image and Stage D runs that recorded that exec mode. Other
columns:

- **this link alone**: each link counted on its own at the commit, out of the
  ROMs measured for it.
- **with A from an earlier commit's gate**: when the gate never ran at the
  commit, takes A from the latest main-scope gate at an earlier commit. The
  output names those commits. That is a different build, so these counts are
  never the same-build answer.
- **chains reaching D0**: whether the image and Stage D runs share a recorded
  build key, use two builds, or lack one.

`--json` gives the same numbers plus the runs and their build and run keys,
without run labels (they are free text and can hold a file name); `--list`
adds each ROM's links.

## Scoreboard

`record` (unless `--no-html`), `render` and `scoreboard` write `scoreboard.json`
beside the ledger with Stage A, B, C, NU and D counts over distinct ROMs
(normalized sha256) and the index-row projection. With a unique index, both
JSON projections use the normalized results, including measurements stored
only under a retired twin's key. The CLI, ledger headline and dashboard funnel each show one count per
metric for that index. B, C and NU come from the latest main-scope result of their run
kind, and D from the latest measured Stage D tier. The scoreboard's Stage A
reference is cold discovery. The matrix and funnel retain the original run
history. For a unique index, the funnel also uses normalized results for
both counts.

The headline (scoreboard, matrix and funnel) reads only headline runs: main
scope, recorded on the census host class, and for `census-600f`, carrying the
nightly's canonical census settings when the run records an identity
(`nightly.canonical_census()`: the default queue's `census-default` policy,
horizon, timeout, knobs, instrumentation, environment and row schema). Every
other main run is evidence only. It stays in `diff`, history and as a
candidate's base, and `scoreboard.json` (`evidence_only`), `ledger.py
scoreboard`, the dashboard's funnel and the nightly report list it with the
reason. The census host class is this host (the ledger lives on the census
host), or the hosts named in `FN64_LEDGER_HOME_HOSTS` (comma-separated); a
run with no host predates `--host` and was recorded here. A census run with
no identity predates identities: it counts until a canonical run measures
the same ROM, so the first nightly census replaces it ROM by ROM.

A main run is a regression baseline only for a run in the same class: a
headline run for a headline run, an evidence-only run for evidence-only runs
from its own host. A host or settings change never reads as a regression.

In the audit's `latest-summary.json` the ledger owns only these fields, each
on the basis it already had:

- `stage_a_passed`, `stage_a_total`: cold passes and index rows, published
  when the cold reference covers the full index.
- `stage_a_distinct.passed`, `stage_a_distinct.total`: cold passes and distinct
  ROMs. `stage_a_distinct.note` records the normalization basis. Each indexed
  file projects its normalized ROM's Stage A outcome. The old lane-owned
  `stage_a_provenance` retains its historical meaning.
- `stage_c_rendered_gfx`, `stage_c_nonuniform`, `stage_c_definition`: index
  rows whose latest main census-600f result rendered gfx (`gfx_tasks > 0` or a
  raw-kick gfx start) or ever presented a non-uniform image. 600 fields is the
  canonical horizon. The `ledger` block also stores both counts read from the
  latest sweep-60f (`*_60f`) as an early-warning column, and `scoreboard`
  prints them; they never feed a summary field. These fields had been a lane's
  union over five named sweeps; the first ledger write replaced them
  (2026-12-15, CoS: 170 rendered-gfx rows under the union, 230 at 600 fields).
- `stage_b_live_vi`: index rows with `vi_irqs > 0` in the latest main
  sweep-60f, whatever the exit code. `scoreboard` prints it, and the `ledger`
  block stores it, as clean (rc 0) plus crashed after boot (counters from
  the probe's panic hook) plus other (nonzero exit, no panic-hook counters).
  The first scoreboard that counts a panic-hook row adds
  `ledger.stage_b_panic_hook_note`: "B now counts ROMs that boot and later
  crash (measurement fix, not runtime progress)", with the step it causes.
  Later scoreboards keep that note as written.

`stage_c_audio` and the `stage_d_*` fields stay Lead 2C's; the headline and `live_vi_remaining` stay hand-kept.
The ledger's own headline and its full tallies go under `ledger`, merged
with whatever else that block holds.

- `scoreboard` is the only command that writes the summary. `record`,
  `render`, `alias` and `resign` leave it alone and print a WARNING naming
  each owned field that no longer matches the ledger, with the `scoreboard`
  command to run. A lane checkout from before 2026-12-15 still writes the
  owned fields from `record`; the next `scoreboard` corrects them.
- `scoreboard` never lowers `stage_a_passed`, `stage_a_distinct.passed` or
  `stage_b_live_vi` on its own: a lower number means evidence a lane has not
  recorded yet, or a real regression. It refuses and names the fields. Record
  the missing evidence, or pass `scoreboard --allow-drop` once the drop is
  understood.
- The first rewrite keeps the file it found as
  `latest-summary.before-ledger.json` in the ledger directory.
- Lanes edit the summary without a lock, so the ledger re-reads it just before
  replacing it and refuses if it changed. A write landing in between can
  still be lost; run `scoreboard` again after a lane edits the file.
- An aot-gate row may carry `"gate_input": "cold"` (the gate compiled the
  ROM) or `"capture"` (it compiled a boot-capture receipt); `record` refuses
  any other value and stores it in `results.gate_input`. Rows recorded
  without it are attributed afterwards with `ledger gate-input <file>`:
  lines of `<run_id> <ROM sha256 prefix, 12+ characters | *> <cold|capture>`.
  `*` covers the whole run, and a per-ROM line beats it whatever their order.
  Each prefix must name one ROM of an aot-gate run. An attribution that
  contradicts a row's own `gate_input` is refused. Entries append to
  `gate_input_attr`; the latest for a key wins. Record gate rows with a
  checkout from 2026-12-15 on: an older one keeps `gate_input` only in `raw`.
- No run label reaches `scoreboard.json` or the summary.
- Only the default ledger writes or checks the audit's file. A scratch or
  test ledger uses it only with `--summary <file>`; `--no-summary` stops
  both the write and the check.
  `reconcile` reads `--summary` or the audit's file and skips the fields the
  ledger owns.

### Stage A evidence

The cold reference uses the newest eligible exact main revision under the
nightly cold policy and canonical gate settings. It merges consecutive
segments with the same revision, binary, flags, policy, seed and complete
identity. Each row must have its matching result key, measured revision and
recorded cold input. Latest attempts within that series take precedence.
Missing evidence, timeouts, and conflicting twin outcomes leave coverage
incomplete. Historical attributions remain available for investigation.

The assisted column uses the newest capture series at the cold revision.
Record it as a separate AOT policy with a complete gate identity whose
`knobs` include `capture-profile=<profile>`. The profile must describe all
capture settings and change when those settings change. Record the exact
revision in `fn64_sha`, the original input in `gate_input`, the gate exit in
`rc`, and the gate report fields at the top level. For attempts that reached
the gate, record the exact receipt used as `receipt_sha256` and its producing
revision as `receipt_fn64_sha`. A completed capture refusal before the gate
can be recorded with `stage: "capture"` and a nonzero exit. Positive evidence
requires the gate's build-and-harness report with zero unsupported
destinations and its modeled task count. The gate validates the receipt.
The ledger checks the recorded evidence and trusts its producer to bind the
report to the submitted receipt.

The scoreboard reports assisted passes over completed assisted attempts,
splits passes by whether any RSP tasks were modeled, and counts the union
with cold passes once per normalized ROM. A cold refusal remains a refusal
when assisted succeeds. Cold parity takes cold gate passes at the night's
revision.

### Opt-in assisted retry pilot (#884)

Run one explicitly authorized input from the checkout with a private request
and a new directory name. The audit root must exist outside the checkout.

```sh
python3 -B tools/corpus-ledger/stage_a_capture.py \
  --audit-root "$AUDIT_ROOT" --request "$PRIVATE_REQUEST" --out "$NEW_RUN_NAME"
```

The request is a JSON object from the trusted cold producer. Keep the
request, index, aliases, exclusions and all generated files private.
Use absolute paths and the following fields.

| Field | Value |
| --- | --- |
| `sha256` | One raw input digest from the authorized index |
| `aliases` | Map of raw digests to normalized keys for the index and cold rows, including identity mappings |
| `index`, `exclusions` | Authorized index with `entries` and the strict #455 manifest with `strict_exclusions_for_697` |
| `cold`, `cold_sha256` | Original nightly cold JSONL and its file digest |
| `artifacts`, `artifacts_sha256` | Successful discover Cargo messages from that same build and their file digest |
| `run` | Exact cold metadata from `stage_a_capture.run_metadata(revision, binary_digest, False)` using the cold producer's full main revision and executable digest |

Use the cold build’s Rust toolchain in the pilot checkout.
The producer vouches for the build-to-revision mapping, unchanged Cargo
dependencies, current authorization and complete cold evidence. The pilot
checks the pinned files and the executable named by Cargo. It rejects
excluded identities and paths, symlinks in the input path, ambiguous twins
and duplicate cold rows. The exclusion manifest must contain at least four
distinct digests and four distinct absolute paths. Excluded paths are compared
lexically without querying the filesystem. Input snapshots are limited to 64 MiB.
A fresh cold refusal must have completed compilation and the harness, with
every blocking destination classified as `outside_all_mappings`. Reused or
incomplete cold records do not qualify. The pilot checks both digests of a
private input snapshot against the authorized metadata.

One run slot covers the [deterministic ladder](rfcs/deterministic-boot-capture.md)
and full gate. The 3,600-second budget starts after slot admission.
The selector tries all four V1 neutral rungs first (stop at 20M and 200M
instructions, then modeled at 20M and 200M), and tries the two tail V2
`title_advance_v1` rungs (modeled at 20M and 200M) only when all four neutral
rungs fail or leave unresolved `outside_all_mappings` targets. On the same
condition after those, it tries the two V2 `realistic250k` cadence rungs
(modeled at 200M, neutral and then `title_advance_v1`). The same condition
gates the 420M `async_graphics_v1` attempt with `analog_menu_v1` at the legacy
cadence. Its gate report must include `boot_capture_rsp_launch_policy` and
`boot_capture_input_schedule`. If the condition still holds, the selector
tries `menu_confirm_v1` at 800M and `menu_navigate_v1` at 1.2B, both modeled
at `realistic250k`. All eleven attempts share the original deadline. Only
the first zero goes to the gate. The pilot accepts only its own fresh two-run
V1 receipt (neutral schedule and legacy timing) or V2 receipt (a scripted
schedule, realistic cadence or asynchronous graphics), rejecting schema, policy, schedule and
cadence mismatches. It bounds JSON size and allocations before parsing (128 MiB
and 4,096 banks). Each generation may occupy up to 8 MiB of RDRAM. Earlier
generations can reuse addresses. The pilot limits the whole receipt to
10,485,760 byte and seed-root elements combined, including at most 2,097,152
seed roots. It checks the selected configuration, input schedule, VI cadence,
input and modeled task count. A row from a cadence rung carries
`boot_capture_vi_cadence`, and the capture profile in `run.json` is `v5`. The
existing gate retains replay, admission, materialization and compilation
authority. The pilot checks the runner source digest against gate output and
requires actual probe output.

The new directory holds private diagnostics and, for measured attempts,
`aot-gate.jsonl` plus `run.json` with the separate `stage-a-capture-v1`
policy and identity. Exit 0 means a verified assisted pass. Exit 1 means
a completed selector refusal from a positive minimum or no selection
(`stage: "capture"` without a full gate). Exit 2 means incomplete evidence.
After a zero selection, a gate failure leaves coverage incomplete, as does
a slot failure. Require a completed evidence row before counting an attempt.
The shared deadline terminates the child process group on timeout. A
separate alarm allows 60 seconds for cleanup without extending eligibility.
Keep the original cold rows unchanged. The driver has no ledger writes,
publication step or nightly registration.

### Rehearse the one-time Stage A migration

Run this on private copies of the ledger, full index and saved summary.
Preserve the exact original summary bytes outside the rehearsal directory.
Use `--dir <copy> --index <copy> --no-summary scoreboard` to generate the
board against the independently verified, full-coverage cold reference.
Check its counts, revision and run provenance. Review any alias disagreement
before authorizing the new basis.

Create a private JSON manifest with these keys:

- `summary_sha256` is the SHA-256 of the saved summary file bytes.
- `cold_fingerprint` is the reviewed board's `stage_a_reference.fingerprint`.
- `historical_audit` contains `cold_rows`, `assisted_rows`,
  `stale_candidate_rows` and `verified_cold_rows`. Record the reconstructed
  historical split and the number of stale candidate rows it attributed to
  cold. Keep the row-level audit and candidate annotations in private
  evidence. The original aggregate and lane provenance are preserved in the
  summary's migration record.

On the copied inputs run
`ledger.py --dir <copy> --index <copy> --summary <copy> scoreboard --migrate-stage-a <manifest>`.
Inspect `ledger.stage_a_migration` and the new cold counts. Rerun an ordinary
scoreboard and confirm the transition record persists. Reapply the migration
to confirm the one-time guard. In independent copies, change the policy or
profile, omit cold evidence, add normalized twins, and replace a verified
cold pass with a refusal. An incomplete cold snapshot must refuse summary
publication, and a genuine cold count drop must continue to refuse an
ordinary write. Verify that Stage B still blocks migration if its count
would fall. Use the fingerprint from the reviewed baseline for attempts to
migrate changed evidence. Keep the live files untouched until review.

## What the columns mean

- **A**: the AOT gate passed (`rc == 0`, no unsupported destinations).
- **B**: `vi_irqs > 0`. **C**: `gfx_tasks > 0`, or a graphics task started
  by a raw SP kick (`rsp_task_starts.raw_kick.gfx > 0`, #363). A game
  running its own libultra starts the RSP by clearing SP HALT through
  SP_STATUS, not through `osSpTaskLoad`. From 8537284e7 on, `gfx_tasks`
  counts those raw-kick tasks too (those no shim admitted, so none twice),
  and the raw-kick term only matters for a row that records the split. Rows
  from builds before 8537284e7 counted only `osSpTaskLoad` admissions, so
  their Stage C undercounts: those raw-kick games never reached C. Lane 3's
  offline estimate from `wave2/lane3-363/stage-c-reclass.md`, not measured:
  at 89aee26c (1800 fields), 122 counted, likely 143, at most 156; at
  c8c2e41f (60 fields), 183 counted, likely 197, at most 219. Exact counts
  need a run at 8537284e7 or later. A row without `rsp_task_starts` keeps
  `gfx_tasks > 0`. Raw-kick audio or other starts do not count. The ledger
  stores the raw-kick gfx, audio and other counts per result, and refuses a
  row whose `rsp_task_starts` has no `raw_kick` with all three. The ledger
  reads no `rsp_task_starts.shim` count, but a result's stored source row
  (`raw`) keeps it: in rows from builds before e6e4d4d17, `shim.audio`
  counts each audio StartGo twice (Lane 3's #363 guard bug). `shim.gfx`,
  `raw_kick` and `gfx_tasks`/`audio_tasks` were never affected. The census
  stall signatures (`stall:*`) follow Lane 2C's vocabulary, which reads
  `gfx_tasks`, so they see raw kicks from 8537284e7 on. **NU**: the run ever presented a non-uniform
  image, `first_nonuniform_field >= 0` (negative: never), from the row or
  its `panic_counters:` line. Only a row without that field falls back to
  `non_uniform`, else `blank == false` (k10-probe's `blank` is the *last*
  frame, so a run that ends or crashes during a fade reads not-NU), else the
  outcome; such rows carry `nu_basis: fallback`, and the scoreboard counts
  them as `stage_c_nonuniform_fallback`. **audio**: nonzero PCM.
- **D**: the Stage D tier, from `none` up through D0, D1 and D2. `diff`
  reports tier moves as `Stage D tier`. A `no_record` verdict is unmeasured:
  the matrix, chain and scoreboard skip it, so an earlier measured tier stands.
- A crashed row that printed no counters counts as not having shown B, C, NU
  or audio in that run, the convention every sweep report has used. A row is
  crashed if it exited nonzero or carries a panic or signal record, with or
  without an exit code. A crashed row with counters is read like any other:
  B is `vi_irqs > 0` whatever the exit code. The sweep probe's panic hook
  prints those counters on a `panic_counters:` line and marks the row
  `counters_from: panic_hook`. The ledger reads `vi_irqs`, `gfx_tasks`,
  `audio_tasks` and NU (its `first_nonuniform_field=`, else its `blank=`
  flag) from that line when the row lacks them, stores
  `counters_from`, and refuses a `panic_hook` row that exited 0.
- The matrix and funnel read A from `aot-gate`, B from `sweep-60f`, C and NU
  from `census-600f` (the canonical horizon), and D from `stage-d`, always from main-scope runs, so a longer or shorter
  horizon never flips a ROM. The latest result per ROM wins: runs order by
  the measured sha's commit time, then by start time, so a late upload of an
  older measurement at the same sha does not supersede a newer one. Every
  other kind shows in history and diff.

## Nightly

`tools/corpus-ledger/nightly.py` runs the bulk corpus work on main every
night, unattended. All of its output stays under
`~/.local/state/pm/fn64-corpus-audit/nightly/`. CoS set its shape: 600-field
census, Stage D and the lanes' bulk jobs, off-hours, through the run pool.

- **When:** a launchd agent (`nightly.py install`, label
  `dev.fn64.corpus-nightly`) ticks hourly at :05. Each tick runs origin/main's
  `nightly.py`, so a landed fix applies within the hour. The agent runs
  `/opt/homebrew/bin/python3 nightly/nightly-boot.py` directly from the
  nightly directory, the shape of `dev.fn64.main-watch`. macOS privacy (TCC)
  checks a launchd job's access to `/Volumes/External`. A job without the
  grant blocks or fails with `Interrupted system call` at its first access
  there. Its PATH adds rustup's and `~/.cargo/bin`, because the probes are
  built with cargo; a tick that cannot find cargo alerts before it starts
  the night. It starts or resumes
  tonight's run only inside the queue's window, 06:00-14:00Z by default.
- **What:** `nightly/queue.json` lists the jobs. Lanes edit it to add, remove,
  enable or reorder them. Enabled jobs run one at a time, lowest `priority`
  first:
  - `census`: k10-probe at 600 fields (`--pace-60hz --press-a-at 60`, plus
    the job's `args`) on every index ROM. Rows have the shape the ledger
    already reads. With `diag_census`, each probe also writes its
    unmodeled-path census (`--diag-census`, docs/UNMODELED-CENSUS.md) into
    the night's directory. The row records `diag_census_status` (`collected`,
    `missing` or `corrupt: ...`); the census itself stays out of the ledger.
    Census runs record a complete identity (policy `k10-pace60-press-a-at-60`,
    seed `none`, schema `fn64.nightly-census-row.v1`). Before probing, a
    census job takes every ROM `ledger.py reuse` finds on main under the same
    description, usually from an earlier night at the same sha. A reused row
    keeps its source's diag census when that file still exists. The jobs
    table in the report counts the reused ROMs. Rows reused from main have no
    timings, so they drop out of the A/B CPU ratio.
    Both census arms run with it, since an A/B arm may differ from its base
    only by its `args`, and the queue check refuses a mismatch.
  - `stage-d`: `stage_d.py run` on every ROM that rendered gfx, or ever
    presented a non-uniform image, in the census named by `select_from`. A game
    that draws with the CPU alone has no gfx tasks.
  - `command`: a lane's own resumable `argv`. It gets
    `FN64_NIGHTLY_SHA`, `FN64_NIGHTLY_SRC`, `FN64_NIGHTLY_DIR`,
    `FN64_NIGHTLY_SLOTS` and `FN64_NIGHTLY_LOAD_CEILING`, plus its own
    `env`, and runs in `cwd` (absolute) when one is given. Each tool in its
    `tools` list is built at the night's sha by `probe-at-main.sh`, and its
    path comes in `FN64_NIGHTLY_BIN_<TOOL>` (`corpus-reel` gives
    `FN64_NIGHTLY_BIN_CORPUS_REEL`). The `reel-missing-tiles` job runs
    `tools/corpus-reel/grid.py refresh` this way, so the grid's tiles come
    from that night's main (see `tools/corpus-reel/README.md`). A command that
    spans nights names a `pause_file` it obeys. The night deletes the file
    when the job starts. When the window closes, the night creates the file
    and allows 15 minutes for work in flight before it stops the job's
    process group. Whenever the job ends, the night creates the file again.
    Such a job must also set `budget_min`, the minutes it may run each
    night, counted from when it first started that night. When the budget
    runs out inside the window, the night pauses the job the same way and
    goes on to the jobs after it, so a sweep cannot hold the whole window.
    A job stopped this way is `paused`, not failed. The night still ends
    with its report, and the next night resumes the job. If the night dies
    mid-job, the first tick outside the window recreates the file. While
    such a job is enabled, the nightly owns its pause file. When the job's
    `done_file` exists, the job is not started again.
  - `stage-a` (priority 40): Stage A at the night's sha, from the cold ROM,
    on every index ROM. It builds fn64-discover with
    `scripts/build-aot-gate.sh` in the job's `work_dir` (the perf job's
    build when both name one directory), then runs `fn64-discover
    gate-rom-recompile` per ROM in a run slot, `parallel` (3) at a time,
    with `FN64_RECOMPILE_JOBS=2`. Rows go to the ledger as `aot-gate`,
    scope main, mode `aot`, policy `stage-a-cold-v1`. No boot-capture
    receipt is used, since receipts come from other commits. The report's
    ROM header name stays out of the rows. Lane 7's own resumable sweep
    (`stage-a-sweep`, a `command` job) built its probe at a fixed old
    commit; its rows from 2026-12-16 (#770-779) were rescoped to candidate.
  - `cohort` (priority 36, `tools/corpus-ledger/nightly_cohort.py`): the
    automated checks of every approved cohort file, at the night's sha.
    Each ROM gets:
    - a driven fn64-stage-d run of 600 emulated seconds (36,000 fields) on
      the Stage D policy, with a snapshot every 10 s;
    - a no-input control run of 300 s;
    - that run's input replayed for 9,000 fields on the perf-aot build
      (AOT K10 at the perf job's preset and run environment, in the job's
      `work_dir`), or on the release dynamic K10 when Stage A refuses the
      ROM.

    A `run.json` that is already there, or that the probe just wrote, counts
    only if it is this job's own kind of run: Stage D's ordinary schema, the
    role's length and muting, no field script, and nothing that stopped it
    early. Any other ends the job with the file's name.

    The checks:
    - `boots`: a lit frame.
    - `play_10min`: no crash, no cap, every field, and no 30 s window without
      a frame change anywhere in the run.
    - `in_game` (heuristic): two lit snapshots after the policy's menu phase
      whose dHash sits more than 12 bits from every lit snapshot of the
      control run and of the menu phase.
    - `full_speed`: passes when the p95 of ms/VI (emulation-thread CPU per
      field) after the menu phase is under one VI period: 1000/60 ms (NTSC)
      or 20 ms (PAL), from the ROM header's destination code. Any other code
      leaves the check unmeasured. `vi_rate_pct` is the VI rate that p95
      sustains. The play run's input is replayed on the night's AOT build.
      A failure is `perf:aot-p95`, which owners.json routes to Lane 11
      (mechanical perf). A pass whose p95 is at least 95% of the VI period
      is a near miss: the row's `watch_signatures` names `perf:aot-p95`,
      and the impact queue lists it as a weight-0 `watch` block, never a
      blocker. A replay window after the menu phase with fewer distinct
      delivered frames than one per emulated second is an idle or frozen
      screen, so its timing says nothing and the check stays unmeasured.
      When Stage A refused the ROM, the check stays unmeasured, with the
      release dynamic K10 replay's p95 in the evidence: the refusal is
      that ROM's blocker. A replay
      that ends early fails the check with its own signature: its panic,
      else its signal, else its exit or outcome. When the AOT replay fails,
      the same input is replayed on the dynamic K10. If that completes, the
      signature is `aot-replay:<AOT's signature>`, which owners.json routes
      to Lane 9 (boot crashes) unless an earlier rule claims it. If it fails
      too, the signature is the dynamic replay's own.
    - `audio_correct` (proxy): fails on no nonzero PCM, a 5 s silence gap
      or 2 s without an AI buffer. It never passes, because nothing logs
      the guest's AI rate.
    - `saves_persist` (save-reload): the play run keeps its saves in files
      (fn64-stage-d `--save-dir`). It fails as
      `harness:save-device-undetected` when the private save-chip table
      (`fn64-corpus-audit/save-chips/save-chips.json`, sha-keyed, read
      from what each guest was seen to access, never from a title list)
      names a cartridge device other than the one the boot's neutral
      profile chose, since nothing saved there persists. Otherwise, when
      the play run wrote save data, a 60 s reload run against the same
      files passes the check if it boots with that data and reads it back,
      and fails as `cohort:saves:not-read-back` if not. A run that wrote
      nothing leaves the check unmeasured. A Controller Pak is attached
      only when the table says the cart saves to one.

    Rows go to `<night>/cohort/cohort.jsonl`, and the measured fields go
    into the cohort file: `checks`, `evidence`, `check_signatures`,
    `watch_signatures`, `check_basis`, `vi_rate_pct`, `ms_per_vi_p95` and `measured`. Curated fields stay as they
    are. A failed check carries a signature (a crash signature,
    `stage-d:stalled`, `stage-d:audio_silent`, `perf:aot-p95`,
    `cohort:in_game:title-menu-only`, `cohort:audio:silence-gap`,
    `cohort:audio:ai-starved`, `harness:save-device-undetected` or
    `cohort:saves:not-read-back`), which the impact queue ranks by corpus
    reach.
  - `perf` (job 6, priority 35, before the Stage A sweep): AOT ms/VI for the perf ranks listed
    in the job's private `cases` file. Each rank names a ROM sha256 and a
    field-replay pads file with its sha256. The job does three things per
    rank:
    - builds the AOT binary with `fn64-discover build-aot-probe --profile
      <preset>` (`play-o3-thin` by default, the closest preset on main
      to Lane 8's out-of-tree `play-o3-fat`);
    - runs it `trials` times (2 by default) for 600 fields on the replay,
      one at a time, each in a run slot. `ms_per_vi` is the mean of the
      trials' `field_cpu_ns`;
    - runs it once more under xctrace's CPU Profiler, from copies of the
      binary and ROM in `~/.cache/fn64-perf/` that are deleted afterwards.
      macOS privacy (TCC) judges xctrace's target apart from the night, and
      such a target once hung for an hour opening its own binary on
      `/Volumes/External`.
      `tools/summarize_xctrace_time_profile.py` turns that profile into self
      time, and the row keeps the top 10 frames as `hotspots`.
      Unsymbolicated frames, mostly generated shard code, count together as
      `<unnamed code>`. `sample` is not used: its counts are inclusive
      (docs/plans/resolvable-self-time-profile.md).

    Rows are recorded as `perf-aot` (mode `aot`), where the perf rule above
    compares each night with the previous one. A refused build is a row with
    its refusal signature. Until probe-at-main builds AOT drivers (#409), the
    job builds `fn64-discover` and the K10 runtime itself with
    `scripts/build-aot-gate.sh` (the runtime at O3, fat LTO, one codegen unit).
    Those builds run in the job's `work_dir`, which holds a source copy
    updated by content (so cargo rebuilds only what changed), a target dir
    and the shard cache. Only tonight's binaries are kept.
  A job with `record` is then recorded in the ledger (`--lane nightly`).
  A job with `diff_against` is an A/B arm of that job: it is recorded as a
  candidate at the night's sha with `record --ab-arm`, which logs no
  regressions, and the report shows its stage moves against that job.
  A census job with `roms_file` (an absolute path to a private JSON
  `{"roms": [sha256 prefix, 12+ hex]}`) runs only those ROMs, so an arm too
  slow for the whole corpus fits the window. Its A/B compares the ROMs both
  arms ran. A prefix that names no ROM, or more than one, stops the job.
- **Watch list:** `queue.json`'s optional `watch` names ROMs to follow
  until their drop is explained: `{"rom": <sha256 prefix, 12+ hex>,
  "good_run": <ledger run where it was last good>, "note": <why>}`. A
  watched drop can be invisible to the regression rule, because the latest
  main row may already show it, or may lack `vi_fields`. Each night the report
  compares tonight's default census row with the good run's row by the same
  rule. When the drop reproduces, it prints a bisect target: from the good
  run's sha to the first later headline census-600f run that shows it (the
  drop itself, or the same crash signature), with its main commit count.
  Once a fix lands, add `"resolved": <the fixing commit>`: the entry stays
  checked and reads "resolved by <sha>, holds tonight" until the drop comes
  back, when it reads RECURS with a new bisect range.
  Entries live in the private queue, so their ROM prefixes stay out of git.
- **How hard:** each probe or capture holds one `run` pool slot. As many
  run together as the Studio `run` pool has slots (its `capacity` from
  `build-slot.mjs status --pool run`), unless the queue sets `max_slots` as a
  cap. A new one starts only while the 1-minute load is under `load_ceiling`
  (24 at most), and the pool's own queue does the rest.
- **Pinned and resumable:** a night pins the origin/main sha it started
  with. It runs everything from one `git archive` export of that sha
  (`src/`), and its binaries come from `scripts/probe-at-main.sh`. The census
  keeps one row per ROM and skips ROMs it has. Stage D keeps each capture's
  `run.json`. `state.json` marks finished jobs and their ledger runs. A tick
  after an outage resumes where the night stopped, and recording is never
  repeated.
- **Output:** `nightly/<date>/report.md` holds:
  - job status;
  - A, B, C, NU, D1 and D2 before and after, with deltas. D2 uses the full
    index as its denominator. A unique index shows one count per stage.
    Historical indexes with twins also show their row counts in brackets.
    The report omits the row delta when either index is unique or the row
    totals differ.
  - regressions logged for the night's main runs, with the main commits
    since each baseline and any Behavior changes row among them, and the
    approved reel frames whose ROM's Stage D tier dropped since approval
    (see Approved drift below);
  - the impact queue's top 15 (see Impact queue below); the full queue goes
    to `nightly/<date>/impact-queue.json` and `nightly/impact-queue.json`;
  - the approved cohorts' checks as last measured, one row per ROM;
  - the watch list, when the queue has one;
  - each A/B arm's stage moves;
  - the top 5 failure signatures in the default census, with example ROM
    prefixes. Counts are distinct ROMs; when byte-order twins make the
    run's index files more, the count names those too ("5 ROMs (7 index
    files)"), since the run's own rows count files;
  - every default-census ROM that exited nonzero, grouped by its
    first-failure signature, groups with the most ROMs first, each ROM with
    its exit code and fields;
  - the unmodeled paths and registers from the default census's diag
    census, ranked by ROM count. The ranking covers the work-queue kinds of
    docs/UNMODELED-CENSUS.md#ranking: refusals, unmodeled accesses,
    never-written reads and refused render modes. Each id shows its total
    hits, the furthest stage any of its ROMs reached, and example ROM
    prefixes. The top 25 are in the report; all of them, labelled `path:
    dynamic`, are in `nightly/<date>/unmodeled-rank.json`;
  - frozen registers from the same diag census: each free-running counter
    (`counter_read`, docs/UNMODELED-CENSUS.md) some ROM re-read after device
    time moved without ever seeing it change, ranked by ROM count, with its
    stale and total reads in those ROMs and example ROM prefixes;
  - pin clusters: the corpus reel's open pins (`reel/pins.jsonl`),
    grouped by what was pinned. A visual bug groups by its category, a press
    by its button and the screen Stage D stopped on (its blocker), an expect
    by its folded text. Each pinned ROM is joined to its ledger stages, Stage
    D tier and blocker, signature, top unmodeled ids and frozen registers.
    Clusters rank by distinct ROMs, each with its automation route: visual
    bug to a render/runtime ticket, press to a Stage D explorer rule, expect
    to an oracle check. A cluster where at least 3 ROMs share a signature
    (the press screen, for press pins) is ready to file: the night writes a
    draft to `nightly/<date>/pin-tickets/` and files nothing. Drafts name
    ROMs by 12-hex prefix and leave out pin text;
  - approved drift: each approval in `reel/approvals.jsonl` against the
    library's current frame. Identical bytes are fine. Other bytes within 10
    of 64 difference-hash bits are a perceptual match, listed as
    informational; 10 is a common dHash cut-off, and the hash is luminance
    only, so a hue-only change reads as a match. A wider difference, or a
    Stage D tier below the tier at approval, is a REGRESSION CANDIDATE with
    the fn64 range from the approval's build to the frame's. Without ffmpeg,
    changed frames are counted as not compared;
  - perf: each rank's ms/VI against the previous perf run, with its trials,
    whether their frames matched and its top self-time frame. A rise over 5%
    is marked REGRESSION, followed by the main commits in the range. The
    section ends with the hotspots shared across ranks and each rank's top 10.
  `scoreboard` writes the summary's owned fields at the end of the night.
  If an existing Stage A claim awaits migration or the cold reference is
  incomplete, the ledger writes the board, leaves the whole summary untouched
  and returns exit code 3. The nightly records the reason in its log and
  report and still reports the other stages. It omits the Stage A delta when
  coverage is incomplete. A measured cold drop after migration or a Stage B
  drop still fails the night. Explicit migration errors remain failures.
  An ad hoc night over a chosen index (`FN64_LEDGER_INDEX` other than the
  corpus index, with no `--summary`) reads its scoreboard without writing
  them, since its counts cover only that subset.
- **The reel is read only:** the nightly never writes `library.json`,
  `pins.jsonl` or `approvals.jsonl`. It reads them from the corpus reel's
  default root, or from `FN64_NIGHTLY_REEL_ROOT`, with the reel code of
  origin/main (`FN64_NIGHTLY_REEL_REF`), exported to `nightly/<date>/reel-src`
  when the report is written. Those files are live data, and their schema
  can be newer than the night's pinned sha. No library means the two
  sections say so. A library or log that does not parse appends to
  `nightly/alerts.jsonl`, raises a macOS notification and puts an ERROR
  line in both sections. The rest of the night still runs.
- **Loud failure:** a failed job, a refused record or scoreboard, a window
  that closes on an unfinished job without a `pause_file`, or a night that never finished each do four
  things: write `nightly/<date>/FAILED`, append to `nightly/alerts.jsonl`,
  raise a macOS notification and exit nonzero. The next tick inside the
  window retries. When a retry finishes the failed job, the night drops
  that job's `error` from `state.json`, logs it in `nightly.log`, and
  removes `FAILED` once no job is still failed.

    python3 tools/corpus-ledger/nightly.py status [--date D]
    python3 tools/corpus-ledger/nightly.py report --date D   # rewrite D's report.md with this code
    python3 tools/corpus-ledger/nightly.py report --date D --out F   # early report of a running night
    python3 tools/corpus-ledger/nightly.py run --date selftest --roms 3 --ignore-window \
        --ledger-dir <copy> --summary <copy>   # dry run on 3 ROMs
    python3 tools/corpus-ledger/test_nightly.py

## Impact queue

One ranked list of failure signatures that every lane takes its next item
from, instead of per-ROM lists (`impact.py`, `ledger impact`, and a section
of each night's report). Each ROM's furthest stage on latest main counts
against at most one signature:

- **boot** (weight 3): no live VI in the latest census, gated by its
  census signature;
- **draw** (weight 2): live VI but no non-uniform picture, gated by its
  census signature;
- **late** (weight 1): a picture, but Stage D short of D2 (its Stage D
  signature) or a crash after the picture (its census signature).

A Stage A refusal gates the AOT path rather than this ladder, so it counts
separately, also at weight 1. Entries run by weighted reach, then by ROM
count. Each has exactly one owner (`owners.json`, or a per-signature
override), its issue number, `filed` or `unfiled`, and the last main sha
where the set of ROMs with that signature changed between two runs of one
kind.

Freshness: each entry names the sha its newest data measured
(`measured_sha`; for a cohort-only entry, the cohort job's sha). It also
names `landed_sha`, the newest main commit whose subject names the entry's
issue (`(#279)`). Commit bodies are not read, since evidence text cites
issues a commit does not change. `stale` is true when that landing is not
in the measured sha's history, false when it is, and null with no issue or
when git cannot tell. The report's top 15 shows "measured at" and prints a
stale row in italics, marked STALE, so lanes re-measure before chasing it.

Cohorts (`~/.local/state/pm/fn64-corpus-audit/cohort/cohort-*.json`,
`fn64.corpus-cohort.v1`, private) are a discovery source, not a work unit:

- The queue's `cohort` list records each cohort ROM's blocking signatures
  and its unmeasured checks. Reach uses the normalized key. The cohort list
  keeps the supplied prefix for writeback even when it names a byte-order
  alias. An ambiguous prefix stops the report. The report writes signatures into
  the cohort files' `signatures`. The report's cohort table shows a ROM
  with any blocking signature as BLOCKED by the first, whatever its checks
  say; a ROM with none is `clear`.
- Each failed check adds its `check_signatures` entry as a late block for
  that ROM, on top of the corpus ROMs that already carry the signature. A
  failed check with no signature stops `ledger impact`.
- A failed `full_speed` check becomes `perf:aot-p95`. Its reach
  is every ROM whose latest main perf-aot run measured more than 1000/60
  ms/VI. The census pace is no speed measurement, since many probes share
  the host.
- A signature only a cohort found, with reach 1, sinks to the bottom unless
  it is the last thing blocking that ROM.
- A watched check (`watch_signatures`, a near miss) adds its signature
  as a `watch` block of weight 0, so it is listed but never blocks; the
  queue's `cohort` list carries it as the ROM's `watch_signatures`.

## Behavior changes

Commits that move rows without a ROM changing. When a `diff` or regression
spans one, attribute the shift to it unless a run measures otherwise. Run
shas are compared by ancestry (`git merge-base --is-ancestor <change> <run
sha>`), not by date.

Add rows at the end of the table and never edit one in the same commit. When
two lanes append here at once, the merge train puts the later lane's rows
after main's instead of ejecting it (`scripts/append-tables.json`, see
[the landing pipeline](PIPELINE.md)).

| from | what changed | rows it moves |
|---|---|---|
| 8537284e7 | `gfx_tasks` counts raw-kick RSP tasks (#363) | Stage C; see [What the columns mean](#what-the-columns-mean) |
| e6e4d4d17 | `shim.audio` no longer counts each audio StartGo twice | stored `raw` only; no metric reads it |
| f625add92 | Link calls resolve host-first (Lane 3). Dynamic: a taken BLTZAL, BGEZAL or likely form goes through ResolveCall instead of a plain transfer. Field and reel AOT (live images): every JAL and taken BxxAL exits through ResolveCall. Lane 3 reports probe and pinned images byte-unchanged and the shipped shell unaffected. | any stage in dynamic and AOT runtime kinds |
| d97e510ed | With FS=1, a tiny (subnormal) COP1 result flushes to signed zero and sets U and I instead of raising E (#382). Shared by the AOT and interpreter contexts, so it applies corpus-wide. The lane reports its 185-ROM A/B at 60 fields as neutral. | any stage in dynamic and AOT runtime kinds |
| 5b7579ec5 | An RSP DMA past installed RDRAM zero-fills reads and drops writes instead of panicking (#384). Each such transfer is counted in the unmodeled census. | rows signed `RSP DMA validator produced range ... beyond backing length`: on 2026-12-15, two ROMs in Stage D run #159 ; measured in main Stage D run #306 at 5b7579ec5: 790f36a3ddd6 reaches D1, c5b7cf3523de D2 |
| 13d9823c1 | Boot capture answers SI reads with the runtime PIF executor, sharing its DMA latch and fixed V1 neutral device profile; it isolates live polls and rejects unsupported packets and unbacked save devices (Lane 7's commit message). Interrupt timing, receipt schema and admission are unchanged. Lane 7 reports 2 of 19 receipts recovered in a same-binary differential at b74c7a5e5b. | Stage A rows that pass only after boot capture |
| b24dcf5c8 | With IM_RD clear, the renderer reads the destination color and treats memory coverage as full, instead of refusing a framebuffer blend term (Lead 2C, PR 19, #272). | Stage C and D rows blocked on #272's `texture rectangle blender refused ... blender selects framebuffer color` signature: 13 ROMs at latest main on 2026-12-15 |
| f271ac310 | Inverted and over-limit LoadTile/LoadBlock spans are modeled as paraLLEl-RDP does, mostly as no-ops, and TMEM words a strided LoadBlock skips keep their prior validity, instead of being refused (Lead 2C, PR 22 A, #273). Covers the LoadBlock-over-2048 refusal filed as #378. | Stage C and D rows on #273's LoadTile/TMEM-word-count signatures and #378's: on 2026-12-15, 1 ROM at latest main (3 more ever). Some of the 14 ROMs on the older #273 raw-DPC signature cut before its reason may move too |
| 581fc417c | Interpreted RSP work (LLE and rspboot) is timed by n64brew's pipeline rules on the 62.5 MHz RCP clock, not one 93.75 MHz master cycle per interpreter step, so RSP tasks no longer finish about 1.9-2.5x sooner than hardware (MacBook Lane 6, #346). DMA busy time, the HLE route (#345) and the offline RSP recompiler are unchanged. The commit reports RSP task spans 1.3-3.0x longer on a 31-ROM sample and CPU per field +1.9% geomean. In the synthetic-native golden only the TimingTrace artifact and the hashes that follow it change. | timing and census fields (`rcp.task_turnaround`, `ai.no_underrun`, `rcp.rdp_tail`) in runtime and Stage D runs; late-field frame and gfx counts in a few ROMs; d42bf9fd1a49 now hits its load-while-busy panic at field 47 instead of 779 (#357) |
| 0f0c513f6 | `osStopTimer` binds beside a host `osSetTimer` (19 of 341 ROMs): it cancels a pending host timer and returns 0, or -1 when inactive. A host-armed OSTimer linked into a guest timer list now panics loudly (`timer.stop.guest_linked`, #390) (#372). The commit reports the 341-ROM probe output unchanged, and efb1365b3ae3 going from a crash at field 31 to 600/600 fields with unchanged frame hashes. Mixed guest/host timer ownership is detected, not handled; re-arming a pending OSTimer is #386. | boot, timer and panic rows in runtime and Stage D runs for the 19 binding ROMs |
| 045525901 | AOT inner call dispatch sends a call to a routine recognized as a host function after install to the host, through LateHostBindings, revalidating the running thread as the unified loop does, instead of running its guest copy (#383). The commit's A/B (lane report, not a gate): frame traces identical in 8 runs on 2 Stage D ROMs, emulation time within run-to-run spread. Two ordering gaps it can now reach are tracked in #400. | AOT runtime and Stage D rows of ROMs that decompress or copy host routines into RDRAM |
| 476b3bdcf | Device accesses are charged from one per-region table in every CPU lane: RCP register reads 6 cycles, MI reads 2, cartridge-bus reads the live PI domain's direct word read (194 at retail DOM1), RDRAM-register and PIF reads the RCP floor, writes free. The generated-C lane drops its flat 32 cycles per access and suspends with the stall; the Rust block, AOT and dynamic lanes, which charged nothing, now spend the slice budget on it. The host-libultra busy-retry keeps 32 cycles until #357. Lane 6's MacBook A/B (lane report, not in the commit): 68 of 74 rows identical, 6ac38612aaae and b440ff2e3bdc reach first frame 14 fields earlier, CPU +0.04%. | Runtime and Stage D rows of ROMs that poll device registers, in every lane |
| 35ee23a71 | Performance only (#336): transfer dispatch rejects targets no bank owns from the span index's bounds before any bank lookup. The commit's A/B: median of five inputs' mean CPU ms per VI 49.80 → 47.60; K10 traces byte-identical for 25 inputs and 3,033 VI fields (ledger runs 297–300). | None expected: a row that moves across it points at a bug in it |
| 3b7d4c91f | The PIF runs the Joybus frame on every read DMA, not only on the write (#326), so pad state refreshes at the game's poll rate; the commit measured port-1 reads on one ROM going from 1/s to 60/s. **Input boundary:** before it, a `--press-a-at` press never reached the game, so every earlier census, sweep or reel run with a press measured the attract or title loop, the same as a run without one. Lane 10's bisect (lane report, not in the commit) traced the G1 "NU → C regressions" to this change, with ledger runs #372 (press) and #373 (no press) at a5fde2f3e. | Every runtime, Stage D and reel row of a run with a press. Stage drops across it are not compared (see the rule above) |
| 79f5f494b | Discovery ends a control-flow graph at ERET, which the runtime resolves through COP0 with no delay slot, and keeps independently proven entries after it (Lane 7). The commit's A/B on dad07c438: 341 preparations, 281 unit sets changed, 32/32 capture controls byte-identical; full gates on 41 pairs (30 stratified samples) gave one new pass and zero losses; median and p90 generated code each shed 66 words. | Discover rows and Stage A (aot-gate) rows. Lane 7's full 341-ROM Stage A sweep at 79f5f494b is the measurement; Stage A totals move only when it is recorded |
| ledger NU definition | Not a runtime change: the ledger reads NU as ever reached (`first_nonuniform_field >= 0`) instead of k10-probe's last-frame `blank`, for every stored row that carries the field, so it applies to runs of any sha. Measured on a copy of the ledger when it changed: latest-main sweep-60f NU 151 → 152 distinct (152 → 153 rows), census-600f 183 → 202, census-1800f 124 → 130, C unchanged; the 1800f still-uniform reconciliation now matches. | Every NU count and every regression read from NU, for all runs; rows without the field are marked `nu_basis: fallback` |
| 3f0a774fa | The sparse bank runner no longer builds one global set of delay-slot addresses (#387): a control word entered directly, for instance as a branch target right after another control word, runs as an ordinary fetch with its own delay slot, as the dense runner does, instead of the UNPREDICTABLE delay-slot trap. Generated sparse-bank source changes where one control word follows another, so those banks' AOT build-cache keys change. The commit ran no ROM differential; its repro is a synthetic bank_runner test. | AOT runtime and Stage D rows of ROMs whose sparse banks enter a control word that follows another; a row that stops trapping there is this change |
| 1da606210 | A message queue the host never saw created is adopted with the guest's `msgCount` and ring head instead of as zero-capacity, so an OS event posted before its receiver blocks is kept (#398). A guest-filled, corrupt or misaligned queue struct now traps. | rows stalled on a dropped `OS_EVENT_SI` (`deliver.os_event.full:<q>:00000005`): 6 ROMs on 2026-12-15, 4 to Stage C, 1 to a new `already holds ... guest-queued message(s)` trap |
| 7286a9ac2 | `osSpTaskLoad` polls `SP_STATUS` for HALT as libultra does instead of trapping when the previous task still runs: it charges guest time to that task's SP completion, stopping at each event that could preempt the poll, and steps a chunked HLE task itself (#330). HALT clear with no task in flight still traps. The commit's A/B on 1da606210: d42bf9fd1a49 from a blank crash at field 47 to 3000 fields; controls40 identical (census-600f #374 vs #577). | rows on the `SP task load while the RSP is not halted` signature (#330); some now stop later on the raw-DPC plan decode error at `task_batch.rs:505` |
| f24861a4b | VR4300 pipeline stalls and I-cache misses are charged per dynamic block (#357). Probable cause, by CoS attribution and not bisected, of two 60-field stage drops from main run #304 (f271ac310) to #670 (b979043c3): 2ebd827db509 C to B and 6addd60de277 NU to C. Deterministic over 3 reruns at b979043c3. The first gfx task moved from field 60 and field 57 to none by field 60 and field 60: boot reaches gfx a few emulated fields later, at the horizon edge. 581fc417c and 476b3bdcf also change timing in that range (lane report, not in the commit; not checked at 600 fields). | `sweep-60f` rows whose first gfx or NU field sits near 60 |
| bb520d1d0 | GuestKernel takes an interrupt at the first instruction boundary where it becomes takeable instead of at the next slice start (#389, three commits). Triggers: ERET, MTC0 Status/Cause, and a register store that raises the live RCP line. Each dispatcher serves the request at its loop top. HostKernel is unchanged; a host shim reached by a call still runs first (#414). Lane report, not in the commit: reg185 plus 2 at 60 fields, #670 (b979043c3) to #671 (stack d6ddb6ff6), 0 rows moved; forced-GuestKernel `diag` at 600 fields, #672 to #673, cde0011668f8 and d3404a7e8ca9 B to NU. | GuestKernel rows only: interrupt-driven boot progress, chiefly OS PI and VI event ordering |
| 18965621c | The DPC performance counters advance with device time instead of reading a frozen 0 (#415). CLOCK advances floor(2t/3) on the master-cycle timeline. BUFBUSY, PIPEBUSY and TMEM advance by the same clocks while the DP is modeled busy. A guest that divides busy by clock no longer takes a 0/0 Invalid FPE. The commit's A/B (04794280b vs 89238ebdb, 600 fields, 54 ROMs: c12c0f6579d9, 16 that load DPC_CLOCK by static scan, controls40): c12c0f6579d9 goes from blank with 1 gfx task to 285 gfx tasks and 281 unique presents; the other 53 are unchanged on rc, fields, gfx, presents and first-frame fields. Lane report, not in the commit and not a ledger run: Stage D D2 for c12c0f6579d9 on e31cd0faa. | Rows of ROMs that sample the DPC counters, chiefly blank-to-rendering moves after a first gfx task |
| 4a2e6ad57 | HostKernel keeps a thread that reaches an instruction checkpoint with both RCP and timer interrupts masked (IE, EXL/ERL, IM2/IM7) as the running thread, instead of dispatching a higher-priority thread readied meanwhile. Time and device deadlines still advance, and the first checkpoint with an interrupt admissible releases the thread (#411). The commit's repro: an `osGetTime` read split by a VI-manager switch wrapped `count - base` and jumped about 2^32 ticks. Lane 5's MacBook A/B, recorded as ledger runs (not in the commit): census-600f #763 (da6543a35) vs #764 (e182fac73, the same patch as 4a2e6ad57), 35 ROMs, stage counts unchanged and 0 regressions. | HostKernel runtime and Stage D rows of ROMs whose OS code reads time or device state with interrupts masked, chiefly `osGetTime` busy-waits that ended early |
| 2ec6ba508 | HostKernel releases a thread switch held by a masked checkpoint (4a2e6ad57, #411) when an ERET or MTC0 Status/Cause leaves an RCP or timer interrupt admissible: the slice ends at an interruptible checkpoint and the readied higher priority runs. Before it, a loop whose checkpoints all fell between `__osDisableInt` and `__osRestoreInt` never let that thread run. GuestKernel is unchanged. The commit's A/B, k10-probe 600 fields under HostKernel (the default at base 919440624), 38 ROMs: 1c37eb542195 B to C, 2932dae8bcce C to NU, f6d9d17030d8 B to NU, 0 down; #411's target 2be0f861c307 unchanged. Since f2af361e2 these boots default to GuestKernel, so the change shows only in `--host-kernel` (`census-host-kernel`) rows and the product shell. | `census-host-kernel` rows, and HostKernel product-shell boots, of ROMs whose threads spin with interrupts masked |
| 032d84027 | Not a runtime change: Stage D's input policy `explore-v2` puts a D-pad down before each confirm in both tap cycles, so a missing-Controller-Pak prompt whose cursor starts on retry is answered by its second option. Runs recorded under it carry the new policy hash. Lane 5's MacBook A/B, recorded as ledger runs (not in the commit): stage-d #765 (explore-v1) vs #766 (explore-v2), both at 06dfc263d (the same patch as 032d84027), 42 ROMs. D2 9 → 16, D1+ 34 → 35, no tier losses. By Lane 5's sets: Pak group 5 wins, 0 losses, 4 ties, D2 0 → 4; controls 4/0/30, D2 9 → 13. Two ROMs stayed at D1 with fewer fields run (783f04c29055, 9e67bc574e40). | Stage D tiers of ROMs that open a two-option prompt with no Controller Pak; a Stage D diff across policies compares inputs, not code |
| cf5ad4988 | The render-wgpu three-nearest filter lets a corner it weights zero be unwritten TMEM instead of refusing the draw (D33 in docs/rt64/RT64-LANE-DIVERGENCES.md). A bilinear 1:1 texrect over a tile loaded exactly to its last row or column fetches the next row or column at weight 0. Any other read failure, and an unwritten byte under a nonzero weight, still refuses. d97e510ed (#382) exposed the trap by removing the FPE that stopped 5e9d7168e578 before it drew. The commit's A/B (86b62564f vs 611d2b2a3, 600 fields, 21 ROMs: 5e9d7168e578 and 20 of controls40): 5e9d7168e578 goes from a crash at VI 39 to 600 fields, NU, with 558 unique presents; the 20 controls are identical on every deterministic field. The reference lane still refuses (#417). | Rows of ROMs whose bilinear draws read one texel past a load, chiefly crashes in the CPU texrect or raw-triangle executor that now run on |
| af7356647 | A colour image keys the rows its draws write (Lane 6): hi-res games (640x480, 512x384, 560x419) no longer have draws below row 240 clipped or refused, so the VI scans out those rows from the render instead of stale RDRAM. The lane reports no corpus A/B in the commit. | Stage C and render output of hi-res ROMs |
| 16c3ba3c5 | A TMEM byte no load wrote reads as 0 and a tile no SetTile/SetTileSize defined reads as the all-zero descriptor, instead of refusing the draw (Lane 6, with 7cb25ae12 for a load-free texrect in fn64-abi). Each such read counts a NeverWritten diag in the unmodeled census. | ROMs that refused a draw on unwritten TMEM or an undefined tile; their refusal rows become diag-census rows |
| 5064a2991 | The combiner admits K4, K5, KEY_CENTER and KEY_SCALE from each draw's SetConvert/SetKey registers instead of refusing them (Lane 6); a register the guest never wrote reads power-on zero and counts a diag (`rdp.convert_unset`, `rdp.key_unset`). Such draws run on the CPU lane; the GPU lowering declines them (f56783fd3). Lane 6 A/B (MacBook, evidence only): 97 ROMs at 600 fields, 0 losses, bit-identical reel frames, unchanged CPU per field; 8ea70445136f now runs to 1,800 fields, b5470d259dfe advances from field 554 to 664 and stops on a texrect blender A=Shade refusal, and c86664acd35c advances in Stage D from field 1,575 to 2,687 and stops on LOD_FRACTION. | ROMs whose draws refused for a constant-register combiner term; their refusal rows become diag-census rows |
| 69b26fe26 | VI holds the last complete row for filter neighbours beyond RDRAM and counts a black field if the origin itself selects absent RAM (#367) | Stage C and D bounds aborts on 83c4964d5137, c489d247f13d and 8160abe7d4b9 |
| 48e5251b7 | A zero effective VI_WIDTH now yields a black field with no source fetch (#419) | Active-window assertion at boot on e34165bdcfcf |
| f2af361e2 | Discovery-driven boots (reel, k10-probe, Stage D) default to GuestKernel and drop every boot binding and the dynamic recognizer, as `--force-guest-kernel` did; `--host-kernel` is the diagnostic arm, and the nightly's Lane 11 arm is now `census-host-kernel`. The A/B is #767 (HostKernel) vs #768 (forced GuestKernel) at 46d2efad, 341 ROMs: rc==0 316 to 313, B 332 to 334, C 285 to 309, NU 260 to 302. 3190fbb3e565, 88268ce770ff and c5b7cf3523de lose B, C and NU (guest `osContInit` before timer init, #413; on the nightly watch list); e6da7c261277 loses B. | Every census, reel and Stage D row from f2af361e2 on |
| 79e56cd79 | Exact CIC-6101 IPL3 digest selects the header entry | Boot-bank admission for a8d31134f6d2 |
| 1a83048d3 | A stable RSP poll can resume after a CPU signal or RDRAM update. Raw graphics joins the previous DP owner before committing registers (#342) | Instruction-bound exits on 1cc9cb70686b, d3b01e935aec and e8e3734c5d24, and a DP-busy exit on c489d247f13d under GuestKernel |
| 34f2eea5f | A field replay keeps pumping while the guest has not raised a VI, up to 256 pumps per field, instead of asserting one VI per pump | Cohort `full_speed` replays that aborted at `field_replay.rs:102` at field 0 now run: 159dde164c47 reaches 6237 fields, then a `cpu:unsupported-instruction` fault |
| 054b84bae | YUV16 texture rectangles load, read and convert (UYVY, Set Convert K0-K3 on YUV tiles) instead of refusing at TMEM load bind (Lane 2). The lane A/B at 76a1b8682 vs d8fb34851: 3 ROMs crashing at fields 84-384 run 600 fields with pictures; 20 controls at 300 fields unchanged. | rows signed `TMEM load could not be bound: YUV destination execution is deferred`: 3 ROMs in the 2026-12-16 nightly |
| ee74d9c03 | A wrapping `ZMODE_INTER` fragment in front and within DeltaZ is written as the opaque wrap rule writes it, coverage unadjusted, and counts the Unmodeled diag `rdp.zmode_inter_cvg_unadjusted` (HARDWARE-AMBIGUITY 9, #271); before, the render task aborted | Census and Stage D rows of ROMs that stopped on the `ZMODE_INTER coverage wrap` refusal: 15 in a 180 s Stage D on eb0ac229, 13 of which run all 10800 fields with it (MBP Lane 6's runs) |
| bdac6d411 | With XBUS set, a DPC_END write more than 4 KiB past CURRENT fetches nothing and counts as unmodeled `write.xbus_dpc_end_past_dmem_fetches_nothing` instead of trapping (#722, Lane 2; HARDWARE-AMBIGUITY section 8). The lane A/B at 0971728c7 vs fd13461fe: 159dde164c47 Stage D 3419 fields (crash) to 4800; 9 ROMs sharing the ucode and 20 controls at 300 k10 fields unchanged. | rows signed `RSP XBUS DPC range ... exceeds DMEM` or `ucode wrote DPC_CLOCK into DPC_END under XBUS`: 159dde164c47 in the 2026-12-16 nightly |
| 4f7052410 | A raw-DPC packet whose commands are all discarded (syncs, no-ops) retires with zero writes instead of trapping (#279 follow-up, Lane 2). The lane A/B at 3ce6fb0fd vs bdac6d411: 11967ed55a73 Stage D 5106 fields (crash) to 8400, b8a6ef570340 6116 (crash) to 8400; 20 controls at 300 k10 fields unchanged. | rows signed `raw-DPC plan reached execution with no command`: 11967ed55a73 and b8a6ef570340 in the 2026-12-16 nightly |
| 79fef0ceb | CPU reports Coprocessor Unusable with CE=2 when CU2 is clear | Guest exception delivery replaces the host abort in the 159dde164c47 replay |
| 75d2c910f | Raw PI ROM reads into aligned RDRAM write the full final halfword at the buffer end or after the first block | 91b32c77c070 decodes intact refills and reaches visible output |
| 5de6d37e6 | Preserve the 6105/7105 IPL3 RSP registers and CPU exit fill | 49acd3885f13 avoids the code overwrite at 0x800828e0 and 159dde164c47 keeps presenting through the driven replay |
| d34b58773 | Boot PI-DMA wrapper verification trusts a constant `__osRunningThread` load inside the recognized `osStartThread` and counts affected wrappers in `thread_global_trust_wrappers`. Lane 3 measured trust in 41 of 350 ROMs. Only c6f504194f0f and 75532cf3a093 changed from `boot_bank_only` to `boot_pi_dma` (two banks). Both passed cold Stage A with zero unsupported destinations. Dynamic k10 results matched at 600 fields. | Cold Stage A rows for c6f504194f0f and 75532cf3a093 |
| 054d7f326 | The color-target registry holds six residents instead of four (rank 39, Lane 2). The lane A/B at f1210e868 vs 4f7052410: 76a07ed2b847 Stage D crashed between fields 5400 and 7200, then ran to 10800 fields; 6341ec31c937 still traps at 6 residents; 20 controls at 300 k10 fields unchanged. | rows signed `registry is full at N residents and cannot evict`: 76a07ed2b847 in the 2026-12-16 nightly |
| e7af400ce | Combiner `NOISE` (color slot A) reads a per-fragment `FragmentNoise` policy byte on the CPU executors and counts `rdp.combiner_noise_policy` (HARDWARE-AMBIGUITY entry 11); a combined `FillRectangle` reading `TEXEL0` or `TEXEL1` reads the zero texel and counts `rdp.fill_rect_texel_zero` (entry 12) instead of refusing (MBP Lane 6, `combiner-noise-r2`). GPU tile raster, its CPU twin, HLE and HD geometry spans decline `NOISE` so guest-resolution output comes from the CPU executors. | Census and Stage D rows that stopped on combiner slot-A `Noise` refusals (5476523049dd, 8160abe7d4b9) or combined-fill `Texel1` refusals (af2ac2550273) |
| 198edbda5 | IPL3 6103/7103 leaves both SP banks initialized when the guest takes control (#372) | 59875835b9a5 and 43f9866ab70d reached 600 fields after a field-32 RSP bound. f9ad43f64c3a reached field 596 before a separate DPC freeze failure. |
| e629bbf89 | RSP command DMA waits for DPC FREEZE to clear. A polling RSP can observe the CPU drain the range (#412). | f9ad43f64c3a advanced from a field-596 abort to 600 fields and 522 unique presents. |
| 689e8fcc8 | A zero boot return address leaves guest address zero available for instruction fetch. Only JR can return to an installed nonzero link. | e6da7c261277 went from no VI interrupts to a nonuniform image at field 50. With 452f5d59c the combined candidate reached 600 fields and 545 unique presents. |
| fc34e129f | `G_AC_DITHER` compares alpha against the draw's per-fragment `FragmentNoise` byte (`alpha * 256 > byte * 255`, shared with combiner `NOISE`) on the CPU executors and counts `rdp.alpha_compare_dither_policy` instead of refusing (MBP Lane 6, `ac-dither-r2`, HARDWARE-AMBIGUITY entry 13). Copy compares texel alpha and rejected fragments preserve depth; GPU tile raster, its CPU twin, HD geometry spans and diagnostic GPU triangle draws still decline/refuse `G_AC_DITHER`. | Census and Stage D rows that stopped on `G_AC_DITHER` refusals: 3e82a0ca1dd7, 779fa692d07c, c41c9679fee7, d6b8538dd63f, f6070df42b54, f80cae340efa and 2be0f861c307 |
| 452f5d59c | Texture rectangles and combined fills use zero blender shade alpha and count `rdp.rectangle_shade_alpha_zero` (HARDWARE-AMBIGUITY 1). The fragment shader selects P for B = Zero when A selects shade. | Rows stopping on rectangle blender A = Shade. With the same private JR correction, e6da7c261277 reached 900 fields after aborting at 540. All 20 controls matched at 300 fields. |
| fb8e46245 | Stage A compiles static jumps, calls and taken branches to unbacked targets as loud traps. The gate excludes a destination from its blocking count only when every incoming edge names it statically. The closure scoreboard retains it. Lane 3 cold A/B (be8b26b7c vs 6dfb1b902, 14 ROMs) found 8 impossible and 24 absent-device targets. Blocking destinations fell from 73 to 41. Nine ROMs passed and all five mixed cases still refused. Dynamic k10 matched at 600 fields on all nine, including a longer-timeout retry for c489d247f13d. | Cold and capture Stage A rows with static [unbacked targets](DISCOVER-PLAN.md#transfers-into-memory-that-holds-no-code). Only cold inputs were measured. |
| 7371a35ba | TLUT-disabled `Intensity/Bits16` (I16) texels decode as a repeated byte pair (the CI16 mapping, following RT64 `TextureDecoder.hlsli:92-108`) in both CPU samplers instead of refusing (MBP Lane 6, `intensity16`); TLUT-enabled lookup still indexes by the high byte, and direct WGSL admission is unchanged. Lane report (not in the commit): `f80cae340efa` 4,516 → 10,800 fields and `2659be83dc4d` 2,776 → 10,800 fields, 0 diffs across 18,092 control fields. | Census and Stage D rows that stopped on `Intensity/Bits16` texture fetch refusals (`f80cae340efa`, `2659be83dc4d`) |
| ca8b28ca4 | Grow the color registry when one transaction pins every resident and retain geometry for those targets. On 19 sampled controls, clone volume stayed at 1,685,634,560 bytes with measured time 63.271 → 73.884 ms. | 6341ec31c937 cleared the registry refusal and reached a different-width Z draw at field 5103. 76a07ed2b847 reached 10800 fields on both builds. All 20 controls matched at 300 fields. |
| ed56cc5b7 | Draws at different color widths share a linear SetZImage buffer. Narrower draws preserve the remaining depth cells, and a preceding clear preserves the final GPU depth update. | Stage D 6341ec31c937 went from a width refusal at 5103 fields to 10800. 76a07ed2b847 completed 10800 on both builds. All 20 controls matched at 300 fields. |
| 1f6739f03 | Retain the 6105 IPL3 24-row IMEM writeback in guest RDRAM after the PI copy, checking the descriptor against the RSP run and rejecting executable/publication collisions (Lane 9, HARDWARE-AMBIGUITY entry 10). Commit A/B (`fb8e46245` vs `c316be24e`, 600 fields, GuestKernel): `b6347d9f1f75` 0 VI → 600 VI, 197 gfx, 391 unique presents, first NU 102; `9ec37fba6890` completes with first NU 109 → 122, gfx 166 → 161, unique 493 → 480; 20 60-field controls unchanged, zero stage/field losses. | CIC-6105 boot rows, notably `b6347d9f1f75` (0 VI → NU) and `9ec37fba6890` |
| d2b03f7fb | Latch `SetTextureImage` as a 24-bit physical register write, bind packet layout separately, validate each TMEM load range against backing RDRAM, and use the same 24-bit physical address model in the render-join census (MBP Lane 6, `timg-address`, #313). Commit Stage D A/B on `7371a35b`: `89e15df6042d` (loading from `0x861a0b20`) 1,474 → 10,800 fields; `363c84be17c7` and `9025db18dfa8` still stop at 791 and 1,513 on unbacked `LoadTLUT` reads. | Census and Stage D rows stopping on #313 `SetTextureImage` address refusals (notably `89e15df6042d`) and false-disjoint render-join census entries |
| c467b0f07 | Retry resumed RSP polls after device events and the SI input gate commit the fabric clock, so resumed graphics producers hand off on the committed clock without unjoined DPC retirements inside the advance (Lane 2). Commit A/B (`058872f0e` vs `042b15f1b`, k10 `--diag-ipl3-stage2`): field-549 abort advances to 600 fields, 269 gfx tasks and 288 unique presents; 20 controls matched at 300 fields. | Rows stopping on unjoined DPC retirement after resumed RSP polls (notably under `--diag-ipl3-stage2`) |
| e036bd0c8 | Select the corpus TV standard (NTSC/PAL) from the release-gate destination table for `s4`, boot context, globals, device clocks and display creation, and preserve 50/60 Hz timing in PCM, reel muxes and thumbnail seeks (Lane 9; unknown headers warn and retain NTSC). Commit A/B (`1f6739f03` vs `6357f6eea`, GuestKernel K10 600 fields): `84ad927e250a` blank → 600 VI, 510 gfx, 508 unique, first NU 92; `63b7bc3e5bf2` first NU 124 → 105; `262ce3362b52` first NU 31 → 34, gfx 571 → 390, unique 570 → 561; region-free and 20 60-field controls unchanged. | PAL ROMs in runtime, Stage D and corpus-reel runs (`84ad927e250a`, `63b7bc3e5bf2`, `262ce3362b52`) |
| 6c6e2edc0 | On 8 MiB systems, raw `LoadBlock`, `LoadTile` and `LoadTLUT` ranges lying completely in unpopulated 24-bit RDRAM (`[0x00800000, 0x01000000)`) supply zeroes, overwrite TMEM and count in the unmodeled census instead of refusing (MBP Lane 6, `tmem-unpopulated`, HARDWARE-AMBIGUITY "TMEM reads from unpopulated RDRAM"); straddles, bus overflow and incomplete layouts still refuse. | Census and Stage D rows stopping on unbacked TMEM/LoadTLUT reads above 8 MiB (`363c84be17c7`, `9025db18dfa8`) |
| bb6d7d07b | Fill and draw into 8-bit intensity color targets (#376). Preserve partial aliases and reimport full coverage at target and packet boundaries. Stage D A/B (`c467b0f07` vs `ed078d0cc`) took `850efd16d716` from 1,835 and `f2c23cf3bbc4` from 1,226 to 10,800 fields each. All 20 controls matched at 300 fields. | Rows stopping on an 8-bit color target at FillRectangle or a combined draw. Packed copy remains unsupported. |
| 4041fa96e | Select single-row `LoadTLUT` sources by inclusive coordinates (`TL * width + SL`, destination anchored at the tile), bounding inclusive width and rejecting fractional, reversed or multi-row requests across raw/HLE decoders, reference, inspector and render-join census (MBP Lane 6, `tlut-sl`). Lane report (not in the commit): `4e51142acac6` 1,994 → 10,800 fields / 9,819 presents under `--diag-ipl3-stage2`. | Census and Stage D rows stopping on non-zero `SL`/`TL` single-row `LoadTLUT` refusals (notably `4e51142acac6`) |
| 3ce3dfdbf | Retain direct cartridge PI stores until first read or bus release (first-write priority, cross-address readback, `IO_BUSY`, Domain 1 word-transfer expiry, HARDWARE-AMBIGUITY entry 15; Lane 9; DeviceState v22 / v36). Commit A/B (`6c6e2edc0` vs `2b81f9a71`, GuestKernel K10 600 fields): `a9a3ad10d266` and `b8b0db1259ca` left >2M-store ROM loops and reached first NU 69/148, 535/280 gfx and 600 VI; 8 related 600-field cases and 20 60-field controls held counters with zero ledger stage/field losses. | Boot and runtime rows of ROMs probing direct cartridge-write readback (`a9a3ad10d266`, `b8b0db1259ca`) |
| 4deb2c4e6 | In `fn64-render-reference`, derive three-nearest fixed-point weights before addressing TMEM so zero-weight corners are not fetched (#417, MBP Lane 6); missing contributing bytes still trap and box averaging still requires all four corners. Matches production `cf5ad4988`. | Reference-renderer parity and differential runs whose bilinear draws sample on the last loaded row/column |
| 635d4408f | In `fn64-render-reference`, mirror 32-bit DMA words through 16-bit load tiles for non-YUV `LoadTile` and `LoadBlock` with no T advance (#329, MBP Lane 6), matching the production TMEM layout; blocks advancing T retain the reference split (wgpu still declines them). | Reference-renderer parity and differential runs comparing TMEM layout on 32-bit-word loads (`LoadTile`/`LoadBlock` with no T advance) |
| 138ecafcc | Boot PI-DMA discovery now verifies wrappers that add a shared zero-based byte count to both addresses and advance it once per chunk. A 12-input trace found two new wrappers. Physical overlap withheld all 27 newly identified loads (22 in a9a3ad10d266 and five in b8b0db1259ca). | No measured row changes. Cold A/B (bed38b3d2 vs 1f5a63f1d) matched all 12 runner digests, two passes and ten refusals with 433 unsupported destinations. Dynamic k10 matched at 600 fields on all 12. AOT boot remains unverified. |
| 6316c5cf4 | Depth-tested triangles on a color target shortened by the end of RDRAM share the full linear SetZImage backing (#403). Deferred GPU clears and depth draws publish in packet order. Stage D A/B (`afdce2f8c` vs `008ab4f32`) took `83c4964d5137` from 584 to 10,800 fields. All 20 controls matched at 300 fields. | Rows stopping on the short-color depth refusal. The Z image must still fit at configured height. |
| afdce2f8c | Scope `self.generations` `RefCell` borrow to transfer resolution only (`GenerationCatalogAccess`), preserve pending `ExecutableWrite` boundaries across synchronous nested RSP commits (`TranslatedDispatchGuard`), and route unified dynamic dispatch `ImageChanged`/generation misses through explicit activation or dynamic admission with `UnifiedCatalogNoProgress` trap (Lane 11). Commit check: GuestKernel AOT 600f field-replays on `11967ed55a73` and `4bbad993b728` completed cleanly (`authority=guest`, rc 0) instead of panicking with `RefCell already borrowed`. | GuestKernel AOT runtime, `perf-aot` and cohort `full_speed` rows that previously panicked on `RefCell already borrowed` during raw `SP_STATUS` synchronous RSP commits |
| 47c9fb1d5 | Performance only (Lane 11): cache exact PC and bank admissions in a lazy program-owned successor-link table across dispatches, clearing on bank retirement or executable-write boundary and evicting on `ImageChanged`. Commit 9-ROM `play-o3-thin` AOT A/B (`fa7440eeeb3c` vs `1870efff5ca1`, `--host-kernel`, 9/9 frame hashes byte-identical): rank10 `11967ed55a73` mean -21.48% (p95 26.91 → 18.48 ms), rank6 `649e9f45d738` -21.73% (30.63 → 20.63 ms), rank7 `783f04c29055` -13.14%, rank5 `5885913d6268` -11.90%, rank4 `4bbad993b728` -9.20%, cohort-1 `efb1365b3ae3`/`fad992120c1e` -6.47%/-5.95%. | `perf-aot` and cohort `full_speed` `ms_per_vi` timings; no functional stage/frame moves expected |
| e41b69551 | Share the production decoder's wrapped 12-bit TMEM span rule with the inspector and ABI render-join census (#340, MBP Lane 6, `tmem-span-consumers`), skipping no-ops before texture source resolution, hashing selected bytes in row order and accounting for padded DMA reads on overlap checks. Join scheduling is unchanged. | Render-join census and inspector diagnostics on wrapped TMEM spans (no behavioral stage move expected) |
| b5aa6ea96 | Decouple `LoadTLUT` transfer length from the 256-entry CI palette size across raw DPC, HLE, reference and inspector (MBP Lane 6, `tlut-long`), admitting the full 10-bit `0..1023` source span with the existing 512-word wrap in transfer order while keeping CI lookup at 256. | Census and Stage D rows stopping on `LoadTLUT` spans exceeding 256 entries (notably `46bc15e6fa24`, which stopped at field 1,845 on `6763c2a1`) |
| c217801cb | Clip raw wgpu triangle samples to fractional `SetScissor` edges before resolving coverage. Planning and CPU rasterization skip disabled field rows together (#391). | Raw DPC triangle draws with partial coverage at scissor edges or journal writes on skipped scanlines |
| d28560e3f | Share field-aware clipping between wgpu fill and texture rectangles and the write journal. Test Fill, OneCycle and TwoCycle scissors and combined-fill edges at pixel centers. Copy truncates scissor fractions. Check short targets only after trimming disabled rows and keep texture coordinates anchored across bands (#399). | Rectangle draws with changed boundary pixels at fractional edges, excess journal ranges, short-target refusals on disabled rows or changes to the opposite field's color or coverage |
| 3fdb636f5 | Synchronize aliased wgpu depth from completed guest write ranges during raw DPC publication and task shadow installation (#399). | Field clears or disjoint writes whose bounding box includes untouched rows where stale clear bytes could overwrite newer triangle depth |
| 8f238a282 | Recognize legacy PI manager entries that load the guard before frame setup. Trim dynamic bindings at a proven frame teardown only when the inactive return and both active paths still match. | Boot discovery rows with guard-first PI bindings and dynamic runtime rows affected by their invalidation spans. A binding alone grants no bank admission |
| b106a54b6 | Derived cold boots estimate entry CP0 Count from IPL3 work and PI timing (#959). Explicit diagnostic overrides still take precedence. | Boot timeouts, graphics, polling and Stage D tiers on measured IPL3 builds |
| 9e6cb7da0 | FR=0 floating-point loads and stores use the physical even registers and preserve odd FR=1 registers across thread switches (#980). | Boots with mixed FR modes, including graphics and polling after interrupts |
| 7d79fb142 | FR=0 single arithmetic reads the hardware operand view (#980). | Guest floating-point results, exceptions and dependent Stage D traces |
| 768a39c3f | `DIV` by zero leaves -1 or +1 in LO, not 7FFFFFFF or 80000001; simulation protocol 5 (#1139). | Any row whose game divides by zero, and every script stamped with protocol 4 |
| 7ff882b62 | A START from the RSP drops the half RDP command that the list before it left behind, as a CPU START does. The half command used to stay, so a later FREEZE release resumed at the wrong address and the last picture never finished (#1026). Simulation protocol 6 covers this row and the four after it. | f9ad43f64c3a: with this row and the next, a 7,920-field replay raised 20, 20, 20 and 18 DP interrupts in seconds 128 to 131, not 14, 0, 0 and 0. Every script stamped with protocol 5 |
| 30bfc6f6a | When a command list ends inside a command, the complete commands before the cut run at once. They used to be lost (#1026). | f9ad43f64c3a: pictures change from field 7683 to the end of the same replay. Any row whose lists end inside a command |
| 3d1f8b36c | A command resumed by a later END keeps the bytes it was exposed with, whatever the guest writes over them (#1026). | Rows whose guest reuses a command buffer before the END that completes a cut command. f9ad43f64c3a kept every picture |
| af32194d1 | A FREEZE release between a CPU START and its END runs the older latched list and keeps the new START. Dropping a half command clears its busy bits (#1026). | Rows whose CPU writes DPC registers under FREEZE or polls the busy bits. f9ad43f64c3a kept every picture |
| 0060ad188 | A FREEZE release that also changes XBUS finishes a cut command from its own bus instead of aborting (#1026, HARDWARE-AMBIGUITY 24). | None known. Rows signed `invalid stalled DPC continuation` |
| d221d6fa0 | 58 unassigned COP0 functions (`0x42000000` to `0x43FFFFFF`) run as no-ops. They used to raise a reserved-instruction exception (#1008, HARDWARE-AMBIGUITY 25); simulation protocol 7. | None known; the corpus was not searched for these words. Every script stamped with protocol 6 |
| 545915e29 | A ROM with an unknown IPL3 that holds an ELF executable boots from that ELF. It used to be refused (#1008, HARDWARE-AMBIGUITY 26). | Rows refused for an unknown IPL3 whose ROM holds an ELF. None known; the corpus was not searched |
| 773ec0019 | `DMFC0` and `DMTC0` reach every COP0 register; most used to stop fn64. `MTC0` and `DMTC0` leave read-only bits alone, unassigned registers read the last COP0 value written, and `LL` and `LLD` set LLAddr (#1145, HARDWARE-AMBIGUITY 27). Simulation protocol 8; save states are format 6. | None known; the corpus was not run. Rows whose game reads back a COP0 register it wrote, every script stamped with protocol 7 and every older save state |
| 14584a64a | `TLBWI` and `TLBWR` store an entry as the VR4300 keeps it: PageMask bits in pairs, one Global bit and no VPN bits under the mask (#1145, HARDWARE-AMBIGUITY 28). | None known; the corpus was not run. Rows whose game writes only one Global bit or reads entries back with `TLBR` |
| d4673ea86 | An RSP graphics task's DP completion comes after the time its drawing work costs (pixels, memory accesses, rows, loads and syncs) instead of 5,000 RDP clocks per triangle, still at least the RSP's time and at most one field (#1142, HARDWARE-AMBIGUITY 29). Simulation protocol 9; save states are format 7. | Picture counts, `gfx_tasks`, polls and Stage D tiers of any row whose tasks go to the render worker. fc561fce4430: 20 and 15 to 17 new pictures a second become 30 in its two recordings, and 3,580 become 4,734 in a 10,800-field Stage D run. b8b0db1259ca: 4,019 become 4,086. f2d67829d050 kept every picture. All three kept their tier. Every script stamped with protocol 8 and every older save state |
| 3a27ab1af | Every exception and interrupt writes Cause.CE, with zero where no coprocessor is involved. fn64 kept the number of the last Coprocessor Unusable exception (#1146, HARDWARE-AMBIGUITY 30). Simulation protocol 10. | None known; the corpus was not run. 3e82a0ca1dd7 and b8b0db1259ca keep every counter, presented picture and virtual time for 1,200 fields; only RDRAM and the exception registers differ, as a saved Cause would make them. Every script stamped with protocol 9 |
| 2318755bf | An `MTC0` Compare matches only when Count reaches it behind the write. One that is behind Count, or equal to it, waits for Count to wrap; the block clock used to raise IP7 at once (#1146, HARDWARE-AMBIGUITY 31). | None known; the corpus was not run. 3e82a0ca1dd7 and b8b0db1259ca give identical traces for 1,200 fields. Rows whose game sets Compare from a Count it read too long before |
| 2a203dffb | The exact-clock machinery lands with `TurnClock::PLAY` still set to `Block` and `SIMULATION_PROTOCOL_VERSION` still 10 (#1087). Misaligned COP1 loads and stores that panicked the interpreter now raise `AdEL` and `AdES`, respectively (`0656610ca`). On the block clock, translation faults still take precedence. | Runs that reach those misaligned transfers. Save-state format rose from 7 to 8 (`0f10568a5`), so older save states are refused. |
| 028a5b0c9 | An address error (AdEL, AdES) writes the page number and region to Context, XContext and EntryHi, as a TLB exception does (#1149, HARDWARE-AMBIGUITY 34). Simulation protocol 11. | None known; the corpus was not run. 3e82a0ca1dd7 and b8b0db1259ca give the same pictures, tasks, polls and sound for 10,800 fields with all the #1149 rows below in place. Every script stamped with protocol 10 |
| 59ff3ce1a | Double operations accept odd register numbers under FR=0: `fs` ignores the low bit, `ft` and `fd` name the physical register. They used to stop fn64 (#1149, HARDWARE-AMBIGUITY 35). | Rows signed `FR=0 doubleword`. None known |
| 6fdee0c62 | A `CTC1` to FCR0 to FCR30 does nothing. It used to stop fn64 (#1149, HARDWARE-AMBIGUITY 36). | None known; the corpus was not run |
| d2b537ca6 | Wired holds values above 31, and Random counts through 63 down to such a value. It used to stop fn64 (#1149, HARDWARE-AMBIGUITY 37). | None known; the corpus was not run |
| 5e7520c9a | With COP2 usable, `MTC2`, `DMTC2` and `CTC2` write one 64-bit register that `MFC2`, `DMFC2` and `CFC2` read, and the other COP2 words raise Reserved Instruction with Cause.CE 2. All of them used to stop fn64 (#1149, HARDWARE-AMBIGUITY 38). Save states are format 9. | None known; the corpus was not run. Every older save state |
| 46c4b5430 | An uncached `SD` to a device writes its upper word, the RDRAM registers take doublewords, a write to the PIF boot ROM does nothing, and PI Domain 1 Address 3 goes on to 0x7FFF_FFFF. These used to stop fn64 (#1149, HARDWARE-AMBIGUITY 39). | None known; the corpus was not run |
| db84c39b3 | An SP DMA that the CPU starts goes on at the start of its DMEM or IMEM bank, and any write to SP_SEMAPHORE releases it. A DMA past the bank's end, and a semaphore write other than zero, used to stop fn64 (#1149). | None known; the corpus was not run |
| cfe660447 | An XBUS command range of at most 4 KiB that the CPU submits may cross the end of DMEM; it goes on at DMEM's start. It used to stop fn64 (#1149, HARDWARE-AMBIGUITY 8). | None known; the corpus was not run |
| 8ffe2ecac | 24 kinds of RSP word that the Programmer's Guide leaves out run instead of stopping fn64: reserved vector functions, `VNULL`, `LWU`, `LWV`, and `CFC2` and `CTC2` with high register numbers (#1149, HARDWARE-AMBIGUITY 40). | Rows whose microcode traps on such a word. None known |
| e85b45d61 | An SP DMA that the CPU starts past installed RDRAM reads zero and drops writes, as the RSP's own does. It used to stop fn64. The unmodeled census counts each row (#1149). | None known; the corpus was not run |
| b7bd3a672 | BC1F, BC1T, BC1FL and BC1TL raise Coprocessor Unusable in the interpreter while COP1 is off, as they do in native code (#1149). Simulation protocol 12. | None known; the corpus was not run. Every script stamped with protocol 11 |
| ac1ba63c1 | A jump, branch or ERET in the delay slot of a jump runs. It used to stop fn64 (#1149, HARDWARE-AMBIGUITY 41). | Rows that stop at such a pair (`control transfer ... in a delay slot`). None known; the corpus was not run |
| 55b9e312a | JR, JALR and ERET go to all 64 bits of an address, and code there runs. At such a fetch fn64 used to stop; JR, JALR and ERET used to go to the low word (#1149, HARDWARE-AMBIGUITY 42). Simulation protocol 13. Save states are format 10. | Rows that jump through a register whose upper half is not the sign of the lower one. None known; the corpus was not run. Every script stamped with protocol 12, and every older save state |
| 8087313ca | CFC1 from FCR0 reads 0xA00, not 0xB00 (#1150, HARDWARE-AMBIGUITY 43). | Rows whose code reads the FPU revision. None known; the corpus was not run |
| 1f06f3920 | CFC0 and CTC0 do nothing. They used to raise Reserved Instruction (#1150, HARDWARE-AMBIGUITY 25). | None known; the corpus was not run |
| 296699c59 | SC and SCD store whenever LLbit is set and leave it set. They used to need the address and width of the LL, and stored once (#1150, HARDWARE-AMBIGUITY 44). Save states are format 11. | None known; the corpus was not run. Every older save state |
| 0e26875e0 | LWR of one to three bytes keeps bits 63 to 32 of the register. It used to sign-extend (#1150, HARDWARE-AMBIGUITY 45). | None known; the corpus was not run |
| faf5a2d81 | A branch links before the fetch of its slot raises a TLB exception, and a likely branch that is not taken raises none. The block clock used to raise it without running the branch (#1150). | Rows that map code through the TLB. None known; the corpus was not run |
| eac100559 | The CPU and the RSP read the four SP DMA registers as the running or last transfer left them. The CPU used to read its last write, and the RSP its last lengths. The low three bits of an SP DMA skip from the CPU no longer count (#1150). Simulation protocol 14. Save states are format 12. | Rows that read these registers. None known; the corpus was not run. Every script stamped with protocol 13, and every older save state |
| 223a01333 | A COP1 encoding that has no operation raises Unimplemented Operation, or Coprocessor Unusable without COP1. It used to raise Reserved Instruction, or to run as a branch (BC1 with `ft` above 3) or a move (MOVF, MOVT, MOVZ and MOVN) (#1150). Simulation protocol 15. | None known; the corpus was not run. Every script stamped with protocol 14 |
| 482127e10 | ADD, SUB, MUL, DIV, SQRT, ABS and NEG raise Invalid for a signaling NaN and Unimplemented Operation for a quiet one, which were swapped. ABS and NEG of a denormal raise Unimplemented Operation (#1151). | None known; the corpus was not run |
| 9f49f70ae | A COP1 conversion of a signaling NaN to an integer raises Unimplemented Operation. It used to give the largest integer with Invalid (#1151). | None known; the corpus was not run |
| f78525bf2 | A COP1 conversion to L of a magnitude of 2^53 or more raises Unimplemented Operation. The limit used to be 2^63 (#1151). | None known; the corpus was not run |
| 080dd1df8 | A single or W result of COP1 clears the high word of `fd`, and MOV.S copies it. Both used to keep it (#1151). | None known; the corpus was not run |
| 9f3c4556a | An overflow that a directed rounding mode cuts to the largest finite number raises Overflow with Inexact. It used to raise Inexact alone (#1151). Simulation protocol 16. | None known; the corpus was not run. Every script stamped with protocol 15 |
| 139a3a4b1 | After a BREAK the RSP's PC is on the next instruction, or on the branch target if the BREAK is in a delay slot. A BREAK outside a delay slot used to leave the PC on itself (#1152). | Rows that read `SP_PC`, or restart the RSP without writing it. None known; the corpus was not run |
| e2c3f53b0 | A PI read into misaligned RDRAM leaves the PI's hole of up to six bytes, odd lengths round as the PI does for every device, `PI_CART_ADDR` and `PI_DRAM_ADDR` move past the transfer, and `PI_CART_ADDR` drops bit 0 (#1152). | Rows that read into misaligned RDRAM or read either register. None known; the corpus was not run |
| fa7004a1e | A byte or halfword access to the PI bus starts at its own halfword: LH at cartridge offset 2 returns the halfword at 4. It used to read the aligned word (#1152). | Rows that read ROM, SRAM or FlashRAM with LB or LH. None known; the corpus was not run |
| 4012aedf8 | SB and SH put the whole shifted register on a device's bus. The lanes above the addressed one used to be zero (#1152). Simulation protocol 17. | Rows that store bytes or halfwords to devices. None known; the corpus was not run. Every script stamped with protocol 16 |
| f66058a58 | LSV, LLV, LDV and MTC2 stop at the end of the vector register instead of wrapping, and the packed, half, fourth, wrap and transpose loads and stores stay in their 16 bytes of DMEM (#1153, HARDWARE-AMBIGUITY 47). | Rows whose microcode uses these at an odd element or address. None known; the corpus was not run |
| 8f34a83d6 | VMOV with an element below 8 takes its source lane from the destination element. It used to take the lane that the element field names (#1153). | Rows whose microcode uses such a VMOV. None known; the corpus was not run |
| 988821a5b | An `SP_STATUS` write with both the clear and the set bit of SSTEP, INTBREAK or a signal leaves that flag alone. It used to set it (#1153, HARDWARE-AMBIGUITY 48). | None known; the corpus was not run |
| 25c9b696a | An RSP that sets its own HALT stops there, without BROKE or the SP interrupt. It used to run on to BREAK (#1153, HARDWARE-AMBIGUITY 49). Simulation protocol 18. | Rows whose microcode halts itself. None known; the corpus was not run. Every script stamped with protocol 17 |
| 874357a98 | MULT multiplies 64 bits of `rs` by 35 bits of `rt`. It used to take the low word of each, which differs only for operands that are not sign-extended (#1154, HARDWARE-AMBIGUITY 50). | None known; the corpus was not run |
| ceb6e9abc | With 32-bit addresses, a TLB entry has to match the region and bits 39 to 32 of an address below 0x8000_0000, User mode uses the low word, and a KSEG address that is not sign-extended raises an address error. fn64 used to take a zero-extended address for a sign-extended one and refuse the rest (#1154, HARDWARE-AMBIGUITY 51). | Rows that use zero-extended KSEG pointers. None known; the corpus was not run |
| 4be436bf1 | A 64-bit operation raises Reserved Instruction in 32-bit User and Supervisor mode. Only DMFC0 and DMTC0 did (#1154, HARDWARE-AMBIGUITY 52). Simulation protocol 19. | Rows that run outside kernel mode. None known; the corpus was not run. Every script stamped with protocol 18 |
| cff13df50 | MI repeat fills the selected bytes of an RDRAM row. Boot DELAY, RAS_INTERVAL and uncached RDRAM register selection change (#1157). | Rows that use MI repeat or probe RDRAM configuration. The corpus was not run |
| cb25aaf29 | DPC_STATUS reports command buffer ready and keeps the clock and pipeline active until FullSync (#1157). Simulation protocol 20. | Rows that poll DPC_STATUS. The corpus was not run. Every script stamped with protocol 19 |
| e30c67fbc | When `Status.RE` is set in User mode, fn64 reverses byte, halfword, word, partial load/store, and instruction-fetch addresses while keeping raw `BadVAddr` on faults. It used to ignore `Status.RE` (#1159, HARDWARE-AMBIGUITY 56). | Rows that run in User mode with `Status.RE=1`. None known; the corpus was not run |
| ce6497610 | On the block clock, `MTC0`/`DMTC0 Count` installs the written value at the write's cycle offset rather than the start of the slice, so pre-write stalls are no longer added onto the new `Count` (#1159). Simulation protocol 21. | Rows that write `COP0 Count` on the block clock. None known; the corpus was not run. Every script stamped with protocol 20 |
| 180d7bd3e | CACHE checks the operand of every operation like that of a load word and raises, and works on the page and valid bit of an instruction-cache line. On the block clock the lines up to it are fetched before it runs, not after, and generated code no longer skips it. A line is found by its virtual address (#1160, HARDWARE-AMBIGUITY 57). | Rows that run CACHE on the line they run in. `b8b0db1259ca`: some fields start up to 51 cycles early or 1 late, and no picture or task count changes over 10,800. `3e82a0ca1dd7`: none. The rest of the corpus was not run |
| 43578ecd4 | HALT and BROKE of an RSP task that waited show when the task ends. The CPU used to read them when the RSP resumed (#1160). | Rows that poll SP_STATUS for HALT. `d42bf9fd1a49`: some fields start one cycle early or late from field 753, and no picture or task count changes over 3,600. The six other titles of the next entry: none |
| 3da710d8d | A raw RSP kick that waits for a CPU signal with a counted timeout stands still until the CPU's clock reaches it. It used to count to the end before the CPU ran again (#1160, HARDWARE-AMBIGUITY, "RSP waits with a counted timeout"). Simulation protocol 22. Save states are format 13. | None known: no column changed in `3e82a0ca1dd7`, `b8b0db1259ca`, `d3b01e935aec`, `e8e3734c5d24`, `1cc9cb70686b`, `d42bf9fd1a49` and `df1b87cac94b`. The rest of the corpus was not run. Every script stamped with protocol 21 and every older save state |
| 10771c7f5, 50176ca8a | `fn64-k10-probe --exact-cache` keeps the bytes of the CPU caches and steps every word (#1160, HARDWARE-AMBIGUITY 58). The hardware suite passes 1,094 of 1,094 tests with it. Play does not have it and still passes 1,051. Save states are format 15. | None in play: the clock, the digests and the script stamps do not change. The corpus was run in neither mode. Every save state of format 13 or older |
| bcd98c393 | A raw RSP task that ran whole and read SP_STATUS ends 6,144 master cycles after the CPU sets SIG0. It used to keep the RSP for its whole length (#1089, HARDWARE-AMBIGUITY, "Yield requests to a whole RSP run"). Simulation protocol 23. Save states are format 16. | Rows whose graphics tasks are asked to yield. `ddafa01182ae` reads the controller to field 10,799, not 8,087, and plays 60 audio buffers a second, not 17. `12cd9cde3c40` with match input gets past the start of the match, where it hung. `5e2901b55a23`: up to 42 fewer audible samples, and no picture, poll or task count changes over 5,400. `e323fa5e4822`: none. The rest of the corpus was not run. Every script stamped with protocol 22 and every older save state |
| bd0877655 | A cartridge read that the guest starts with `PI_WR_LEN` lands in blocks of up to 128 bytes while `PI_STATUS` is busy, not whole at the end. On the block clock a slice ends at the next device event, not only at Compare (HARDWARE-AMBIGUITY 60). Simulation protocol 24. Save states are format 17. | Rows that start PI reads through the registers, and any row whose slices ran past a device event. `f6070df42b54` reads the controller to field 4,753, not 3,492, and no longer takes an address error; it hangs there for another reason. The rest of the corpus was not run. Every script stamped with protocol 23 |
| d6fed35b2 | The CPU charges for data-cache refills and dirty writebacks (#1121). With a TV standard set, the VI beam waits for a nonzero control type (#1134, HARDWARE-AMBIGUITY 61). Play uses `block-v2`, simulation protocol 25, save format 18 and digest v5. | Rebuild native artifacts and re-record scripts stamped with protocol 24 or earlier. Older saves are incompatible. Synthetic tests cover the boot VI window for `4721c09d2f5e` and the 64 µs SI window for `e323fa5e4822`. Neither input was replayed. |
| pending | Earlier color-target runs of a multi-target async RDP batch publish at their `WORK_V3` prefix deadlines and same-cycle DPC ties run after earlier-queued device events (#1132, HARDWARE-AMBIGUITY 64). Simulation protocol 27 and save format 20. | Rows with multi-target async graphics batches overlapping concurrent PI/CPU accesses, and every script stamped with protocol 26 or earlier; older saves are incompatible. Synthetic unit and integration tests cover the `86db95f334c5` early-fill vs PI block race, late fills, ties, and A->B->A re-entry; live corpus rerun pending. |
| pending | Cause reads sample IP7 at the Count read offset (#1295, HARDWARE-AMBIGUITY 31). Play uses `block-v3` and simulation protocol 37. | Rebuild native artifacts and re-record scripts from protocol 36 or earlier. |
| pending | A dirty data-cache writeback can consume MI Repeat (#1296, HARDWARE-AMBIGUITY 53 and 58). Exact digests include MI_MODE. | Re-record exact sessions with `exact-v3`. The coherent cache policy and `issue-v2` stay unchanged. |
| pending | Protocol 37 also adds PI bus sampling, SI short transfers and diagnostic registers (#1297, HARDWARE-AMBIGUITY 71). Save format 24 and digest v11 include this state. | Older saves and recorded v10 digests are incompatible. |

The ledger does not store which runs measured each change, because that list
grows with every run. To find them, list `runs.fn64_sha` and keep the runs
where `git merge-base --is-ancestor <change> <fn64_sha>` succeeds.

## Failure signatures

`tools/corpus-ledger/signature.py` is the one normalizer. The corpus reel
imports its location normalizer, and its issue keys are byte-identical to
`full.crash_signature` as of f99d143d (`test_ledger.py` checks them against a
frozen copy). Since f99d143d the reel keys a crash by panic file and message,
with no line number, so a refactor that moves lines does not refile a bug.
Ledger panic signatures keep the line (`a.rs:969 | panic N`); a reel key is
their `signature.line_free` form (`a.rs | panic N`). Older reel passes, and
their signatures.json, used the ledger's form. Sweep probes print locations
relative to `crates/` (`fn64-abi/src/x.rs:1:2`), which the ledger reads as
`crates/fn64-abi/...` where the reel, as before, cuts to the file name. A
panic that reports fn64-abi's `UnsupportedInstruction` fault is
`cpu:unsupported-instruction <major opcode> word=0x... pc=0x...` instead,
because the word and PC tell one missing instruction from another; owners.json
routes it to Lane 9, and `ledger resign` re-signs stored rows from their raw
text. Its class stays `panic`. Ledger
signatures also remove absolute paths from a message, so no signature carries a
host path, a user name, a worktree or a ROM file name, and the same panic reads
the same from every checkout:

- A Rust source location (no spaces, `.rs` followed by `:<line>`) becomes
  `crates/...`, or its file name when it lies outside the repo (generated
  code). A `.rs` inside a file or directory name is not a location.
- Any other absolute path becomes `<path>` through to the end of the line,
  keeping only an OS error that ends the line ("No such file or directory",
  "(os error 2)", ...). Error text inside a file name is not kept.
  ROM file names hold spaces, quotes, colons and brackets, so the scrub would
  rather drop the rest of a line than leak part of a name.

This changed four signature texts after first ingest: three sweep panics whose
message is the panic header, and one gate refusal. Their stored rows keep the
old text and later runs carry the new one.

| form | meaning |
|---|---|
| `<crates/...:line> \| <message>` | panic; hex, hashes and digits collapsed, 160 chars |
| `signal:<NAME>`, `signal:unknown`, `exit:<n>` | killed or exited without a panic record |
| `refuse:<reason>` | Stage A refusal |
| `boot-capture:<reason>`, `discover:<reason>` | earlier pipeline failure |
| `stall:<class>[ waits:<events>]` | exited with `rc == 0` but stayed uniform (no exit code: no stall signature) |
| `timeout:<cap>` | a wall or CPU cap ended the run (the reel names its `cap_kind`) |
| `stage-d:<blocker>` | Stage D blocker with no crash record |

A child that build-slot runs and a signal kills exits `128 + signo` (SIGSEGV
139, SIGABRT 134) and prints `build-slot: child killed by signal:<NAME>
(exit N)` on stderr (pm 9d3c654a). The nightly census and perf trials read
that line into the row's `signal` field, and runtime JSONL rows or Stage D
`exit:<n>` crash records carrying that line in their text also sign as
`signal:<NAME>` (and `ledger resign` re-signs stored rows from it); a
`signal` that is not a `SIG...` name refuses the row. Before pm 9d3c654a
build-slot exited 128 for any signal and named none, so a row with `rc` 128
and no `signal` signs `signal:unknown`. The exception is a row whose own panic
hook ran without recording a site (`panic_msg`, or `panic_hook` counters):
that row exited 128 itself and keeps `exit:128`.

A raw-DPC command refusal (fn64-render-wgpu's `{location}: {detail}`, e.g.
the `task_batch.rs:505` plan-decode panic) prints the command's stream
position (content hashes and offsets, different for every ROM) before why
the command was refused (`state-invalid command: <reason>`, or a truncated,
unsupported or unknown-width command). The 160-character cut kept the
position and lost the reason, so every refusal at one site read as one
signature. The ledger signs such a panic as its site, the text before the
position, and the refusal detail with hex and digits collapsed:
`...task_batch.rs:505 | ... raw-DPC plan decode failed: state-invalid
command: LoadTile source bounds are inverted`. The detail comes from the
probe's `raw_dpc_detail` field (the text after the position's `: `) when the
row has one, else from the full message anywhere in the record (a reel's
`crash_reason`, a Stage D `run.json`). A row whose every copy of the message
stops before the detail signs `... (reason unknown)`, never the reason of
another ROM, and is never linked to an issue by prefix. Map each reason to
its issue with `ledger issue`.

A combiner admission refusal (fn64-render-wgpu's `... combiner admission
evaluates only ... color inputs (...); slot D selects Shade`, or its alpha
form) names the refused selector after the 160-character cut. Without it,
#358 (color) and #359 (alpha) hold shade and texel refusals alike. The ledger
appends the selector to the signature:
`...task_batch.rs:969 | ... combiner admission evaluates only ... [color slot
D selects Shade]`. The selector comes from the probe's `combiner_selector`
field (`<color|alpha> slot <A-D> selects <input>`; any other value refuses the
row) when the row has one, else from the full message anywhere in the
record. The nightly census and perf rows carry the field. A row cut before
the selector keeps the unsplit signature.

Results are append-only, so `ledger resign` re-signs stored rows into the
`resign` table (append-only too; the latest entry for a result wins, and
every view reads it in place of the stored signature):

- `ledger resign` reads each stored panic row's own stored text, and its
  `combiner_selector` field. It re-signs each stored `exit:<n>` row from its
  stored `rc` and `signal` (source `stored-rc`), so `exit:128` rows become
  `signal:unknown`. Rows whose panic hook ran keep `exit:128`; on 2026-12-16
  a first pass missed that for diag runs #377 and #413, and the next pass
  restored them.
- `ledger resign --run N --reasons FILE` takes a lane's reasons for one run
  whose stored rows were cut: lines of `<ROM sha256 prefix, 12+ characters>
  <text>`, the text ending `wire opcode 0x..: <detail>` or holding the
  detail alone. Each prefix must name exactly one ROM of that run, and the
  row must carry a raw-DPC position. Its source is `reasons:<file name>`.
- A stored-text pass that finds only `(reason unknown)` never replaces an
  earlier re-sign.

Two rules read exit status from older outputs. A row with no `rc` whose
`outcome` is `live_vi*` or `no_panic*` (the early sweep scripts' clean-exit
outcomes) counts as `rc == 0`. `stall:spin@<pc>` comes only from `diag` spin
telemetry, which samples runs that were stopped while stuck; it is not a
clean-exit stall.

Stall classes follow the Lane 2C census: `no-vi/no-pi`, `no-vi/pi`, `no-pi`,
`pi-no-rsp-task`, `audio-no-gfx`, `gfx-uniform` (plus `no-vi` and
`vi-no-rsp-task` when the probe printed no PI counter). `waits:` names the
libultra event sources feeding the queues that game threads block on.
Sweep probes cut panic messages short, and reel passes from f99d143d file
line-free keys. A signature inherits a reel issue number only when exactly one
filed signature, at the same site or at its line-free site, begins with its
message (stored with source `prefix-of-filed` or `line-free-of-filed`).
A selector-split signature matches by its message without the selector, so
each split keeps the unsplit refusal's issue until an issue is filed for
that split. A split's own filed issue seeds no links to the other splits.
`ledger issue` takes a signature a result carries, never a line-free key.
Inherited links are recomputed from filed ones on every record and every
`ledger issue`, so they never seed further links, drop when a second filed
signature matches (even one carrying the same issue), and never overwrite a
filed or manual issue. Issue numbers rank manual (`ledger issue`) over a
reel's `signatures.json` over inherited links: a later reel never replaces a
manual issue.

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

`ledger reconcile` compares 64 numbers, counted over index rows as the lanes
counted them. 55 match: all 350 rows have a ROM key, they are 341 distinct
ROMs, every result has a fixed index row, byte-order twins never disagree
within a run, and latest-summary.json, the reel and the Stage D sample (each
with the main run recorded from that exact directory) are present. A missing
source, run, measurement or claim is a gap, never a match; a count over runs
that never measured the metric is a gap, not zero; a claim about a run picks
the main-scope run with the most index rows. A source matches a run only by
its exact recorded path (relative, absolute, resolved or `~` spelling), never
by a shared suffix. The 9 gaps:

- **Stage A is short: 256 against latest-summary.json's 264.** The file said
  261 at first ingest and was hand-edited to 264 since; the ledger has no run
  behind that difference. At 1372a2de it is 256 vs 261. No per-ROM output survives
  for the #721c gate (+6 cold passes, PR #233), so the ledger is 6 short from
  ddd690af on. At bedf2577 the stored gate ran at a 200M capture budget (16
  passes); the landing claim was 14 at 20M, and the #765c gate (+8) left no
  per-ROM file. From 9501231a the stored gate-after-capture passes are one
  more than the summary counts (21 vs 20).
- **The 1800f still-uniform count matches at 162.** Lane 2C's clustering
  called a ROM uniform from `first_nonuniform_field`. The ledger read `blank`
  until NU became ever reached, and counted 167: five ROMs rendered a
  non-uniform field and ended blank.
- **Reel signature #309 lists one ROM that the ledger files as
  `timeout:wall_backstop`.** d0a67a40 rewrote that ROM's `record.json` as a
  backstop timeout; the pass's `signatures.json` still lists it under #309.

Lane 1's "vi +7/-2, gfx +4/-0, non-uniform +3/-1, rc0 +2/-2" reproduces
exactly over index rows as `ledger diff e3c34760 a1116f79`. Over the 341
distinct ROMs it is vi +7/-1 and rc0 +2/-1 (both files of one twin pair
dropped), with gfx and non-uniform unchanged. Between the cc5d3579 sweep and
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
