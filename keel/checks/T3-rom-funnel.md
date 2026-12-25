---
covers: [B3, C3, C4]
---
given six frozen cases and a separate set of known controls
when the compatibility report joins the first attempt's receipts
then pass, failed and untested sum to six at every stage of the unseen panel

## Check the reporter without ROMs

Run from the repository root with Python 3.11 or newer.

```sh
python3 scripts/test-compat-panel.py
python3 scripts/test-cold-coverage-panel.py
python3 scripts/compat-registry.py
```

The synthetic test checks all eleven stages, including a successful probe
followed by a failed shell link. The registry check verifies that the published
table still matches `docs/compat.toml`. Its titles stay outside the panel counts.

## Freeze before discovery

Use two external `fn64.cold-coverage-panel-input.v1` JSON manifests (see
`docs/DISCOVER-PLAN.md`). Set `schema` to that name and `schema_version` to 1.
Sort the `entries` array by `stable_id`. Each entry also needs a canonical
absolute `rom_path` and a lowercase `expected_normalized_rom_sha256`.

Pick six unseen titles from at least three engine families. Exclude revisions
and siblings used for tuning. Document the grouping rule, build, limits,
replay and no-input control, checkpoint and expected audio in a private
protocol file. Include hashes of external inputs. The operator checks these
choices. The tool checks that IDs and normalized digests are unique across
both sets and seals them with the binary and protocol digests.

Set `D` to a canonical absolute private directory outside the checkout and
`BIN` to the absolute path of the chosen fn64-discover executable.

```sh
python3 scripts/compat-panel.py freeze --unseen "$D/unseen.json" \
  --controls "$D/controls.json" --protocol "$D/protocol.txt" \
  --binary "$BIN" --output "$D/panel.json"
```

Retain the original seal. Use `--cohort controls` and separate evidence files
during development. The tool refuses to overwrite `--output` and `--private`.
Choose a new path for redirected stdout each time you save public counts.

## Record the first attempt

Run `scripts/cold-coverage-panel.py` on one manifest entry at a time so a
timeout cannot discard other cases. Save each successful JSONL file. Set
`FN64_RECOMPILE_REPORT` to a fresh private path for each `gate-rom-recompile`
invocation. Keep its exit status and logs private. The v1 gate records the
normalized digest but omits the binary digest. Use the frozen build and
retain its invocation with the protocol.

| Stage | Evidence for a pass |
| --- | --- |
| normalization | Cold or gate receipt matches the frozen normalized digest |
| discovery | Cold measurement proves banks or the gate reports physical banks |
| materialization | Gate reports a nonempty pack |
| generated_rust | Generated runners compile with rustc |
| probe | Harness runs and the gate reports zero unsupported destinations |
| shell_link | Production shell links without per-title assistance |
| boot | Execution reaches the specified checkpoint |
| display | Expected frame appears |
| input | Replay changes state and the no-input control does not |
| audio | Output matches the expected sound or documented silence |
| sustained_play | Ten minutes of advancing interactive frames and a clean restart, twice |

For failures without a receipt and observations from shell link onward,
write one JSON object per line in a private event log. The v1 gate exits
without a report if compilation or the harness fails. Record these failures
as `compile_failed` at `generated_rust` or `probe_failed` at `probe`.

Copy `panel_sha256` from the seal and the ID and expected digest from the
manifest. A link failure after a successful CPU gate takes this form.

```json
{"panel_sha256":"<seal>","stable_id":"<id>","normalized_rom_sha256":"<digest>","stage":"shell_link","result":"link_failed"}
```

Use `pass` only for the last six stages. Keep the underlying evidence with
the log. Record `refused`, `timeout`, `assisted`, `cpu_fallback` or another
cause listed in `scripts/compat-panel.py` at the observed stage. Leave stages
without evidence out of the event log. Keep diagnostic reruns separate.

## Replay

Repeat `--cold` and `--gate` for additional files. Supply only the flags
for files you have. Even an empty run accounts for every frozen case.

```sh
python3 scripts/compat-panel.py report --panel "$D/panel.json" --cohort unseen \
  --cold "$D/cold.jsonl" --gate "$D/gate.json" --events "$D/events.jsonl" \
  --private "$D/results.json" > "$D/counts.json"
```

Each stage keeps its first failure, checking events in file order, then cold
and gate receipts. A pass cannot erase it. The earliest failed stage in the
table determines the case's first failure. Missing evidence stays untested.

`pass` counts observations at that stage. `passed_through` counts the subset
that passed every stage up to and including this one. A run with a failed
link and a later boot observation can count toward boot passes, but never
toward `passed_through` at boot. Only publish `counts.json` after a successful
command. The private result includes source hashes for replay.

## Experimental C turns

The opt-in C shard check compares resident and fixed turns with the Rust
emitters and checks synthetic programs against dynamic blocks. It includes
local jump loops with runner invocation counts, write-observer timing,
run evidence, faulting slots, live code changes and budget limits. See
[the fast loop](../../docs/FAST-LOOP.md#experimental-c-fixed-turns).
This is a compiler experiment and grants no compatibility stage.
