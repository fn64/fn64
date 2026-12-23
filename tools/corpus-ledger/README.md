# corpus-ledger

Every ROM's stage status and failure signature at every fn64 sha measured, in
one private SQLite store with a static dashboard. `docs/CORPUS-LEDGER.md` is
the full reference; the one line every lane runs after a corpus run is:

    python3 tools/corpus-ledger/ledger.py record --kind sweep-60f --sha <fn64 sha> results.jsonl

On another host (the MacBook), copy the results to the Studio and record them
there; see "Recording from another host" in the doc.

Stdlib Python only. Nothing here names a title or holds a ROM hash or path;
the store, `ledger.html` and `regressions.jsonl` live under
`~/.local/state/pm/fn64-corpus-ledger/`.

- `ledger.py`: the CLI (`record`, `ingest-legacy`, `render`, `diff`, `sig`,
  `rom`, `funnel`, `issue`, `owner`, `alias`, `reconcile`, `chain`,
  `scoreboard`)
- `signature.py`: the failure-signature normalizer, shared with
  `tools/corpus-reel`
- `normalize.py`: lane outputs to ledger rows
- `store.py`: schema (append-only)
- `romkey.py`: ROM keys, the normalized-byte-order sha256 rom.rs computes
- `views.py` and `dashboard.html`: matrix, diff, signatures, history, funnel
- `owners.json`: signature-to-owner-lane rules
- `legacy-sources.json`: outputs from before the ledger, with how each fn64 sha is known
- `reconcile.py`: ledger counts against the numbers lanes reported

Tests: `python3 tools/corpus-ledger/test_ledger.py` and
`python3 tools/corpus-ledger/test_nightly.py`

The nightly test supplies a quiet host load in both the test process and
the archived Stage D driver it launches. It polls commands every 50 ms.
A separate test feeds Stage D readings below, at and above the nightly
ceiling and checks each 15-second sleep request and subsequent load check.
These overrides live in the test process and its explicit child command.

## Full Stage D coverage

The nightly's Stage D job runs only the ROMs with `gfx_tasks > 0` in the
night's census. A ROM that draws without a counted graphics task is never
measured. A second Stage D job with `"coverage": "all"` runs every input in the
authorized index instead. It is off unless a queue names it, and the normal
job, the Stage C definition, the criteria and the policy stay as they are.

Run it in its own nightly home, so no live queue, alert, impact queue, cohort
file, ledger or summary is touched. Put this `queue.json` in that home:

    {"window": {"start_utc": "06:00", "end_utc": "14:00"}, "load_ceiling": 24, "jobs": [
      {"id": "census-default", "kind": "census", "priority": 10, "enabled": true, "args": [],
       "diag_census": true, "record": {"kind": "census-600f", "scope": "main"}},
      {"id": "stage-d-all", "kind": "stage-d", "priority": 90, "enabled": true,
       "select_from": "census-default", "coverage": "all"}]}

Then, with `D` an absolute private directory:

    echo '{}' > $D/summary.json
    FN64_NIGHTLY_HOME=$D/nightly FN64_COHORT_DIR=$D/cohort \
      python3 tools/corpus-ledger/nightly.py run --date coverage-1 --sha <fn64 sha> \
      --ignore-window --ledger-dir $D/ledger --summary $D/summary.json

Run the last command again to resume; a new `--date` starts over. The scratch ledger has
nothing to reuse, so this costs a full census plus up to three Stage D captures
per input.

The job starts only when its census is complete:

- `select_from` names a census of this night that finished, with
  `census-default`'s settings, no `roms_file` and no `diff_against`.
- The census has exactly one well-formed row, at the night's sha, for each
  index entry. A malformed, missing, duplicate or foreign row stops the job, as
  does a malformed or duplicate index entry, or any `--roms`, 0 included. A row
  with no counters (the probe timed out) is well-formed, and its ROM runs.
- Any `coverage` value but `"all"` is refused, and so is any `record`, `reuse`
  or `skip_if_sha_unchanged` key.
- The job id must be its own. Every id in the default queue is refused: the
  reel and AOT parity read `stage-d` and `stage-a`. So are the night's own names
  `src`, `reel-src` (each report deletes it), `pin-tickets`, `no-census` and
  `failed` (the `FAILED` marker, where the volume ignores case).

`coverage.json` freezes the epoch before the first capture: `binary_sha`,
`policy_id`, `criteria_id` and `scorer_id`, plus `seed`. Each is the sha256 of
the file the job uses: the `fn64-stage-d` binary it runs, `policy/explore.toml`,
`criteria.toml` and `stage_d.py`. The job checks them again when it resumes and
when its captures end. `stage_d.py` keeps any capture it finds, so a changed
version stops the job for good, even if the old file comes back: use a new
`--date`. Captures with no recorded epoch are refused too. This `scorer_id` is
not `tools/stage-d/paired.py`'s, which also covers `paired.py`; do not compare
the two.

Refusals carry counts and version names, never a ROM hash or path. Results
stay in `<night>/<job id>/`. `coverage.json` there records the scope, the sha,
digests of the census and the index, the epoch and seed, and how many inputs
fell in each gfx and non-uniform class. `selection.json` has the pool
`nightly-coverage-all`. The report gives the totals, with their epoch and seed,
in a section of their own. Do not pass this directory to `ledger.py record` or
`stage_d.py scoreboard`: neither knows its scope, and its totals are not
comparable with a Stage C selection.

The job can also sit in the live queue. It still records nothing, but there a
refusal, or a window that closes on it, marks that night FAILED.

To roll back, delete the job from its queue, then revert the code. In that
order, because an older `nightly.py` ignores `coverage` and would select only
Stage C ROMs. The missing `record` makes that version stop with an error
instead. Nothing in the ledger needs undoing.
