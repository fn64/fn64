# stage-d

The Stage D (playable) probe. `docs/STAGE-D.md` defines the tiers; this page
covers how to run it.

Nothing here names a title or holds a ROM, frame or trace. Outputs go outside
git (default `~/.local/state/pm/fn64-stage-d/sample`, dirs 0700).

## Pieces

- `src/` is the Rust bin `fn64-stage-d`. It boots with corpus-reel's
  `boot.rs` and reuses its `capture.rs` helpers (`#[path]` modules, so there is
  one boot wiring). It runs unpaced in virtual time and drives port 1 through
  `fn64_abi::ControllerReadOverride`. It writes `run.json`: per-field frame
  hash, flags and controller reads; every hold with its reason and read count;
  per-second audio counters; a crash record if it panicked. With
  `--snap-every-s` and `--ffmpeg` it also saves PNG snapshots for spot checks.
- `src/driver.rs` is the adaptive driver, and `policy/explore.toml` is its
  data. Holds are clocked in emulated fields and depend only on observations
  and the seed.
- `criteria.toml` holds the verdict thresholds.
- `stage_d.py` selects ROMs and runs three captures per ROM (driven, no-input
  control, late probe). It writes `verdicts.json` and `summary.json`, and can
  write the Stage D fields of the shared scoreboard.
- `paired.py` replays the same ROMs under a control and a candidate that differ
  in one thing, and reports the difference per cohort (see "Paired replays").
- `save_manifest.py` writes and checks the `--save-manifest` document (see
  "Declared save hardware").
- `src/field_scripts.rs` binds and plays a fixed input script, and
  `field_scripts.py` checks its table (see "Fixed input scripts").
- `script_from_run.py` turns saved driven records into scripts and their table.
- `recipe.py` plays a recipe from one look at the screen to the next, and
  `recipe_lab.py` checks recipes and runs them (see "Recipes").
- `src/live.rs` lets another process look at the picture and say what the pad
  does (see "A pad from another process").

## Run

    python3 tools/stage-d/stage_d.py build
    python3 tools/stage-d/stage_d.py select --sweep SWEEP.jsonl --index INDEX.json --n 20
    python3 tools/stage-d/stage_d.py run          # resumable; analyze runs at the end
    python3 tools/stage-d/stage_d.py analyze
    python3 tools/stage-d/stage_d.py scoreboard --summary-json LATEST-SUMMARY.json

`run` keeps at most `--max-parallel` (6) captures going under `nice -n 10`.
It starts a new one only while the 1-minute load average is under
`--load-ceiling` (20). Each capture also holds one Studio `run` slot
(`build-slot.mjs exec --pool run`) for its whole life, so the pool's FIFO
and shared cap apply. The wall backstop adds twice the slot wait, because the
pool may wait that long for load admission and again for a slot; a capture
the pool never admits (exit 75) leaves no `run.json`, so a resumed `run`
retries it.
`FN64_RUN_SLOT_CLI` points at another `build-slot.mjs`, and `FN64_RUN_SLOT=off`
runs without the pool on hosts that have none. `--cap-secs` (900) is a per-run
cap on emulation-thread CPU time. The control and probe runs happen only when the driven run makes
them meaningful: no control without delivered input, no probe without D1.

More flags on the bin:

- `--stop-on-divergence-from RUN.json` ends the run at the first field whose
  frame differs from that earlier run. `run` uses it for the no-input
  control, which only needs the first divergence.
- `--rcp-trace FIRST:END[:HEX_START:HEX_END]` selects a half-open range of
  zero-based pump start fields. The optional half-open RDRAM offset range
  enables overlapping write observations. For example, `--rcp-trace 20:22:0:100`
  watches the first 256 bytes during pumps starting at field 20 or 21.
  The private `rcp-trace.log` must be new. After boot its header names the
  active kernel. Each pump retains up to 65,536 branches and 65,536 other
  events independently. Ordinals restore their order, with separate drop
  counts. A pump may cross a whole window without starting in it. The log
  grows across pumps. The panic hook attempts to flush the emulation
  thread's active pump. A worker crash or hard kill can lose that pump.
  The default run opens no file. Trace overhead counts against the CPU cap.
  - Pump starts, ordinals, counts and master times are decimal. Event
    arguments and dispatch PCs are hexadecimal. RSP pipeline cycles restart
    per segment. `SignalWrite` is the raw CP0 register 4 command at issue.
    Publication may follow later. `BeforeWrite` and `AfterWrite` alone do
    not identify the author. A raw `Kick` can follow interpreted `Break`
    and shows status before the kick clears HALT and BROKE.
  - Match `Batch`, deadline changes (`Pull`) and `Retire` by retirement
    token within one run. A handoff deadline is an emulated schedule.
  - `Delivery`, `Swap` and `Latch` are host-kernel events. Guest-kernel
    queue sends, drops, receives and thread switches are invisible. Use
    `Interrupt`, MI edges, `Mask`, `Pad` and `ViOrigin` for observed order.
  - Write ranges filter existing callbacks. RDP copyback only reports
    changes in tracked executable ranges, and many host writes bypass the
    callback. Missing records cannot exclude an RDP or host writer. RSP
    writes are merged per segment. Dispatch PC is the last sampled CPU
    boundary and can differ from the store PC. For writer attribution use
    the separate exception RAM watch (#1004) on a build containing it.
- `--device-trace` keeps the full device trace and writes
  `device-cadence.json`: per 60-field bucket, SI DMA starts by direction, SI
  completions, MI SI/VI interrupts and OS notifications. With
  `FN64_EXECUTOR_YIELD_CENSUS=1` it also records per-thread resume and yield
  counts. It is for short diagnostic runs only, because the trace grows
  without bound.
- `--diag-census` arms `fn64-diag` and writes `diag-census.json` at exit
  (after the render worker is joined) or from the panic hook. Its `timing`
  section holds per-emulated-second event rates in bounded space; its
  `entries` are the unmodeled-path counters (`docs/UNMODELED-CENSUS.md`).
  `run` passes it on
  driven runs, and `analyze` scores it with
  `scripts/check-timing-invariants.py` (see `docs/TIMING-FIDELITY.md`).

  With `FN64_EXC_VECTOR_WATCH=1` and `FN64_EXC_STORM_CUTOFF=1` it also records
  who wrote the exception vectors and ends a run stuck in one exception.
  `FN64_EXC_RAM_WATCH=0x1000..0x1200` records who wrote that physical range
  (`docs/UNMODELED-CENSUS.md#exception-forensics`). A cut-off `run.json` has
  `stopped_by: "exception_storm"`. Diagnostic runs only: a stopped run is
  short, so scoring reads it as not surviving. `forensics_replay.py` runs the
  bounded replays in `forensics_replays.toml` with all three set, and with
  `FN64_EXC_SNAPSHOTS` for thread and device state at each sample, at a stall
  and at the end (`<out>/<key>/snapshots/`);
  `forensics_replay.py list` shows them without running anything. A sample
  holds guest instructions and memory words, so the output folder must be
  outside every git checkout and readable by the owner alone. The samples go
  to `<out>/<key>/samples.txt` and only a summary is printed. A comparison
  with a saved run that covers too few fields reads `INCOMPLETE`, never
  identical.

- `--audio-stages` writes `audio-stages.json`, counts that suggest where to
  look when guest PCM is silent (next section).

One capture by hand:

    tools/stage-d/target/release/fn64-stage-d --rom ROM --out-dir DIR \
        --policy tools/stage-d/policy/explore.toml --seconds 180 [--mute-from-s 0]

## Experimental controller policy

The default and runtime guard policy stays `policy/explore.toml`. For an
isolated policy comparison, pass `--policy tools/stage-d/policy/explore-v4.toml`,
`--policy tools/stage-d/policy/explore-v5.toml`,
`--policy tools/stage-d/policy/explore-v6.toml`, or
`--policy tools/stage-d/policy/explore-v7.toml` to the probe. `explore-v5.toml`
adds strictly general, opt-in driver and recovery knobs (all defaulting to `v4`
behavior when omitted): guest-observed neutral release after a read `START`,
budgeted multi-shot recovery with 30 Hz/brief-fade-safe audio-drop and
motion-collapse pause detection plus feedback-gated wander-`START` suppression,
default-first menu `DDOWN` withholding with faster repeatable `B`-first
`MenuExit`, unread menu `START` retry, silent post-fade relight `START`, and a
single clean centered `B` `CutsceneSkip` tap inside `[6360, 6600]`.
`explore-v6.toml` adds strictly general, deterministic integer screen-aware
visual features (`src/driver/visual.rs`, `8×6` tile grid + letterbox/subtitle
bands computed in-process on changed lit fields) and four opt-in mechanisms
(all off by default so `v4`/`v5` stay bit-identical): unread menu confirm retry
(`START`/`A`, capped at 2) with post-cut backoff reset, pulsing-menu default
`START` confirm + static-backdrop `MenuExit` with `B`-noop vertical-exit sweep,
attract-exit scene-cut follow-up `START`, and blank-tolerant, visual-gated
`CutsceneSkip`. `explore-v7.toml` layers opt-in refinements atop `v6` (all off
by default so `v4`/`v5`/`v6` stay bit-identical): span-gated abrupt scene-cut
detection across the tap and release window, blank-fade menu tap suppression
with relight settle, semi-static animated menu backoff capping, `AttractFollowUp`
intervening-tap cancellation and wander-fade gating, and `Shoulder`-before-spatial-menu
priority with post-tap loop-window reset. Pass
`--save-chips PATH` on both arms and every role to supply declared Controller
Pak hardware (see `docs/STAGE-D.md`). Keep cartridge `--save-manifest` usage
fixed per input. The stock Python runners do not forward the chip table or bind
it into their cache identity. Use fresh directories and bind the table digest
separately when running this experiment.

To compare decisions offline, supply one existing `run.json` path per line on
standard input. Use only fresh captures from a verified epoch. From this
directory run

    cargo run --offline --locked --example compare_inputs -- "$CHIPS" < "$CAPTURE_PATHS"

Pass `--old POLICY.toml --new POLICY.toml` before `"$CHIPS"` to compare any two
policies (default: `policy/explore.toml` vs `policy/explore-v4.toml`).

The example never opens an input cartridge. Each output line reports an
accessory change, an unknown comparison, identical pad input, or the first
changed decision and field. The old driver must reproduce the recorded
holds on the per-field observations, since a pump may span several fields.
The comparison ignores decisions masked by the control or probe mute. A
neutral difference can be a wait or a release between taps. Only the
observed prefix is covered. A passing-case count requires the complete
driven, control and probe records and matching hardware.

## Declared save hardware (`--save-manifest`)

By default the boot picks the cartridge save device from its neutral profile:
SRAM, or FlashRAM when it binds the guest's flash routines. `--save-manifest
PATH` declares the real device instead. It is off by default, and without it
`run.json` and every other output are unchanged. It is refused when repeated or
combined with `--save-type`, before any manifest, ROM or save is opened.

    python3 tools/stage-d/save_manifest.py generate --source nintendo-64.cpp --out PRIVATE/save-manifest.json
    python3 tools/stage-d/save_manifest.py check PRIVATE/save-manifest.json

The source is ares's `mia/medium/nintendo-64.cpp` (ISC) at the commit pinned in
the script; `generate` checks its SHA-256. The manifest lists cartridge IDs, so
keep it out of git (`docs/CLEAN-ROOM.md`). It is JSON in
UTF-8 without a BOM:

    {"schema": "fn64.stage-d.save-manifest.v1", "source_digest": "<sha256 of the source>", "rows": [
    {"code": "ZQ1", "region": 74, "revision": 2, "saves": [{"device": "eeprom", "bytes": 2048}]}
    ]}

Rows are keyed by the normalized header's exact bytes `0x3b..0x3e`, `0x3e` and
`0x3f` (unsigned). There is no lookup by code alone. Each row declares one save:
`eeprom` (512 or 2048), `sram` (32768 or 98304), `flash` (131072) or `none` (0).
Unknown versions or fields, values that are not bytes, repeated tuples, more or
fewer than one save, and other capacities refuse the whole manifest.

| Header | Result |
|---|---|
| Listed with a device | That device is bound; `resolution_state` is `declared`. |
| Not listed | The neutral profile stays; `resolution_state` is `unresolved`. |
| Listed as `none` | Refused, exit 6. The save bus cannot express an absent chip, and nothing is substituted. |
| Listed as 98304-byte SRAM | Refused, exit 6. The runtime's SRAM store is 32768 bytes. |

Exit 7 means the manifest, ROM or `--save-dir` was refused. No refusal creates
the output directory. Only the cartridge save changes; controllers and paks do not.
The save is in memory and fresh for each capture. A `--save-dir` must be new or
empty.

`run.json` gains `save_binding`: `source_digest`, `manifest_digest`,
`input_digest` (normalized ROM), `matched_tuple`, `neutral_profile`,
`resolution_state` and `effective_profile`. On resume and on analysis,
`stage_d.py` and `paired.py` work out what each ROM must bind from the pinned
manifest and the ROM's header, and refuse a record that differs in any field.
Only the boot knows the neutral profile, so that field must be `SramBanked` or
`FlashRam` and the same in every role. Analyzing declared hardware therefore
needs the ROM files.

`generate` lists every code the source names, for each region in its region
switch and for revisions 0 to `--max-revision` (7). A cartridge the source
describes without a save device is `none`. One that no statement covers is left
out, and so are homebrew headers, which keep a device config in the revision
byte. Any C++ outside the small subset the script knows is an error.

`stage_d.py run --save-manifest PATH` needs an `--out` of its own. It copies the
manifest there as `save-manifest.json`, and from then on that directory accepts
only that manifest. Results go to `hardware-verdicts.json` and
`hardware-summary.json`, and `scoreboard` refuses the directory, so declared
hardware never enters the neutral score. A refused cartridge has the blocker
`save_manifest_rejected`.

## What a run began with

Every `run.json` whose boot finished has two fields for this, except the short
one, with only `schema` and `crash`, that a panic leaves when it could not read
the run:

- `power_on`: the save device the boot opened, what the cartridge save held, and
  the `accessory` in controller port 1. A save or a Controller Pak is `"blank"`
  or `{"sha256": ...}` of its contents as the guest finds them: a save file
  shorter than its device counts with the fill that opening it adds. A Rumble Pak
  is `"rumble"`, and an empty port `"none"`.
- `timing_stamp`: the simulation protocol, the guest clock's timing revision, a
  digest of the boot policy and the first 12 digits of the ROM file's SHA-256, as
  K10 and the shell write it ([DESIGN.md](../../docs/DESIGN.md)). The policy
  digest covers `power_on`, the kernel and the starting Count.

`stage_d.py` compares runs of one ROM only if they have equal stamps, or if none
has one, as in records from before stamps. It never resumes or scores a run of
the generic player that began with a save. Both checks are made on resume, on each
role as it is captured and in the analysis; a directory that fails one needs
another `--out`.

## Fixed input scripts (`--field-scripts`)

Plays exactly the given pad at exactly the given fields instead of the generic
player. Off by default, and without it every output is unchanged. What a
scripted result means is in `docs/STAGE-D.md`.

    python3 tools/stage-d/stage_d.py --out PRIVATE/scripted run --field-scripts PRIVATE/table.json

A script is a field replay (`docs/FAST-LOOP.md`): a JSON array with one
`[buttons, stick_x, stick_y]` row per field. The table says which ROM plays it:

    {"schema": "fn64.field-scripts.v2", "scripts": {
      "<sha256 of the normalized ROM>": {
        "field_clock": "stage-d", "path": "/abs/path/rows.json", "sha256": "<sha256 of that file>", "fields": 10800,
        "timing_stamp": {"protocol": 27, "timing_revision": "block-v2", "policy_digest": "<64 digits>", "raw_file_key": "<12 digits>"},
        "start": {"save_type": "neutral", "save": "blank", "accessory": "none"}
    }}}

`fields` is the row count. The driven run is as long as the script, which must be
a whole number of 60-field seconds, at least `driven_s` (180) of them. Without
`--cap-secs`, a longer script's driven run gets 5 s of emulation-thread CPU per
game second, the same allowance as 900 s for 180. The other runs keep 900 s.
Write a long script as compact JSON, without spaces, as `script_from_run.py`
does: with them, 54,000 rows can pass the 1 MiB limit.
`stage-d` is the only field clock. A script recorded by K10 or the shell counts
fields differently and must be converted first.

`start` is what the run begins with, and every part of it must be given:

- `save_type`: `sram`, `eeprom4k`, `eeprom16k`, `flash`, `none` (no cartridge
  save chip), or `neutral` for the boot's own choice.
- `save`: `"blank"`, or `{"path": "/abs/a.sav", "sha256": "..."}`, which needs a
  `save_type` other than `neutral` or `none`.
- `accessory`: what is in controller port 1. `"none"`, `"rumble"` for a Rumble Pak,
  `"blank"` for a freshly formatted Controller Pak, or
  `{"path": "/abs/a.mpk", "sha256": "..."}` for a used one.

A game picked in the app starts with a blank Controller Pak if it uses one and does
not support rumble, and with a Rumble Pak otherwise, unless the player chose. The
generic player's runs start with an empty port. The table never adds an accessory
by itself.

The files are the app's own `.sav` and `.mpk` contents and must have exactly the
device's size (a pak: 32 KiB). A file that is a blank device is refused; write
`"blank"`. Every run of the game starts with the same contents, held in memory,
and none writes to the files. A file in the output directory, or one that a name
there leads to, is refused for every game in the table, because the run's own files
would write over it. So is an output path with a `..` that does not exist yet.
Use saves that test runs made, never a player's.

`timing_stamp` is the one in the `run.json` the script was made from. The probe
compares it with the run's own once the game has booted, before the first field,
and refuses a script with another stamp or none, naming the parts that differ.
Make such a script again from a run of the new build. A
`fn64.field-scripts.v1` table has no stamps and is refused.

To play one anyway, as a diagnostic, give the probe `--diag-unchecked-stamp`;
`stage_d.py run` has no such option. Every record of such a run has the schema
`fn64.stage-d.unchecked-stamp-run.v1`, which nothing scores or converts, even if
the stamps were equal. `field_script.timing_stamp` is the script's, or null, and
`timing_stamp` is the run's.

Also refused: an unknown version, clock or field, a repeated or missing ROM, a
relative path, a digest or row count that does not match, a value outside its
type, a table, script or save that is a symlink, not a regular file or over 1 MiB,
more than 54,000 fields (15 minutes), and a mute at or past the last field. ROM
paths may be symlinks. The probe checks all of this before it creates the output directory,
and parses the same bytes it digests. `stage_d.py` checks the table and the files before it binds the `--out`, so a
refused table leaves nothing behind. Only the probe reads the rows, looks inside
a pak image and knows its build's stamp; what it refuses is recorded as a
`harness_failure`.

Refusals say `table`, `script`, `starting save`, `Controller Pak` or `ROM` with
the first 12 digits of the ROM's key, or name the output directory, never a path or file name.

The probe exits 8 when it did not play its script. `stage_d.py` records that as
`harness_failure`, never as a result for the game. It does the same for a probe
too old to know the option (exit 101), one stopped from outside, and any other
that left no record without a fault of its own. A ROM with a run missing gets
no verdict either. `run` again captures missing runs; to retry a recorded
failure, delete that ROM's directory under `runs/` first.

`--field-scripts` takes no `--policy`, `--save-manifest`, `--save-dir`,
`--save-type` or `--save-chips`. `run` needs an `--out` of its own. It copies the
table there as `field-scripts.json`, and from then on that directory accepts only
that table. Script and save files are not copied; an edited one fails its digest.
Analysis needs the ROM files, to check each record against the table.

### A script from a saved run

    python3 tools/stage-d/script_from_run.py --out PRIVATE/scripts RUNS/<key>/driven/run.json ...

Writes one script per record and a `table.json` that names them, in a new
directory. The rows are the record's holds with a neutral pad between them, so
the same build should repeat the run in every traced value; compare the two to
be sure. The table carries the record's timing stamp, and a record without one is
refused. So is one that was muted, cut short, crashed or clock-shifted, or that
used declared save hardware. If one pump of the run covered several fields and a
hold ended among them, the replay stops as a harness failure.

The table's `start` is the record's `power_on`. For a run that began with a save
or a used pak, give each file as it was before the run:

    ... script_from_run.py --out PRIVATE/scripts --starting-file PRIVATE/before.sav RUNS/<key>/driven/run.json

The file is found by its digest, and the table names it where it is. A
`--save-dir` run writes to its files, so copy them before you start one.

### A shifted clock (`--diag-clock-shift`)

The probe option `--diag-clock-shift TICKS` starts CP0 Count that many ticks
after its default, to see whether a script or the generic player still gets
where it did. A script's stamp is compared as if there were no shift. It is a diagnostic: `stage_d.py run` has no such option, and every
record of such a run has the schema `fn64.stage-d.clock-shifted-run.v1`. A resume,
an analysis, a paired replay and the nightly's reuse accept only
`fn64.stage-d.run.v1`, and `script_from_run.py` takes no shifted run.

### A pad from another process (`--pad-from`)

    fn64-stage-d --rom ROM --out-dir DIR --policy POLICY.toml --seconds 180 \
        --start START.json --ffmpeg ffmpeg --pad-from SOCKET

`DIR` must not exist yet; only its owner can read it. Nothing holds the generic
player back when it has the pad: it can pick "erase" in a menu.

The probe connects to a Unix socket and asks there what the pad does. It asks
between two fields and waits, and no game time passes meanwhile, so a slow
answer gives the same run as a fast one. The run's holds can then become a
script (`script_from_run.py`) that repeats it with nobody asked.

`START.json` is one `start` object, as in a script table. The first question
comes at field 60, and each is one line:

    {"rom": "<SHA-256>", "field": 60, "picture": "/abs/look-00060.png", "changes": 3, "reads": 58, "sound": true}

`picture` is the last one the game finished, or null before the first. A path
that was sent before means the same picture. The rest counts from the question
before: new pictures, controller reads, and whether any sound was heard. The
answer is one line too, and names the field of the question:

- `{"pad": {"field": 60, "pad": [16384, 0, 0], "hold": 6, "look": 36}}` holds a
  pad (buttons, stick) for 6 fields, then nothing, and asks again 36 fields from
  now.
- `{"play": {"field": 60, "look": 60}}` gives the pad to the generic player until
  the next question. The player has watched every field since the start, as in a
  muted run.
- `{"stop": {"field": 60}}` ends the run; the record says where in
  `stopped_by_reader`.

These are a `harness_failure` with no trace: any other answer, one that is not
whole 60 seconds after the question, a lost connection, a picture that could not
be written, and a pump that ran past the field where the pad was to be let go or
a question was due.

Every record of such a run has the schema `fn64.stage-d.recipe-run.v1`, also with
`--diag-clock-shift`. Stage D's own analysis, the paired replays, the nightly's
reuse and the playable cohort refuse that schema wherever the record lies.
`script_from_run.py` takes one that ran to its end without a clock shift.

## Recipes (`recipe.py`, `recipe_lab.py`)

**The generic player ignores the dangerous words.** With `policy` in `[last]` it
gets the pad after the last step, or at once in a recipe without steps, and
nothing keeps it from choosing "erase" or "quit". Use saves made by test runs.

**Never run a recipe on anyone's real saves without a stricter rule.** The
player misses a dangerous word that the reader gave two wrong letters, alone on
its screen, twice. That is accepted only because recipes run on blank storage or
on saves that test runs made.

A recipe says which screens of words a game shows and what to press on each. The
lab reads the picture (`tools/corpus-reel/ocr.swift`, Apple's on-device text
recognition), presses only on a screen the recipe names, and otherwise stops and
says why. It never chooses a press: the recipe's author does. One program plays
every recipe, and a recipe is one private TOML file per ROM:

```toml
schema = "fn64.stage-d.recipe.v1"
rom = "<normalized ROM SHA-256>"

[[step]]                     # in this order, each once
name = "lamp"
words = ["The lamp is out", "Go on without light"]
not = ["Blue door"]          # words that rule the screen out
press = "B"                  # or a list, e.g. ["DOWN", "A"]
then = "doors"               # the next step's name, or "gone"
within = 180                 # fields after the last press for that, 36 or more
wait = 3600                  # fields for this screen to appear
tries = 1                    # up to 3, while the screen is still there

[[step]]
name = "doors"
words = ["Pick a door", "Red door"]
press = "A"
then = "gone"
within = 180
wait = 3600

[[whenever]]                 # may appear while a step waits, or after the last one
name = "nap"
words = ["The guard naps", "Wake him?"]
press = "START"
then = "gone"
within = 180
limit = 10                   # how often

[last]
policy = "explore-v3"        # the generic player goes on; or watch = true
```

Buttons are `A B Z START L R UP DOWN LEFT RIGHT C-UP C-DOWN C-LEFT C-RIGHT` and
`STICK-UP` and so on. `moving`, `sound` and `reading` (`true` or `false`) can also
be asked of a screen: whether the picture changed, sound was heard, or the game
read the controller between the two looks.

**Every look is checked the same way** before anything is pressed or the pad is
handed over. The picture is compared with every screen of the recipe. If two match,
the run stops. If one does, only that screen's `allow` counts; if none does, no
dangerous word is allowed, unless a step only waits, or the generic player has the pad
or is about to get it in a recipe without steps. Then come the time limits, and then
the step.

**A screen is recognised** when every phrase of `words` is on a line of its own,
no `not` words are there, and a second look 30 fields later says the same. The
first of the two must come in time (`wait` or `within`); the second may be later.
Another try needs two new looks. While a step waits, there is a look every 60
fields.

**A phrase matches** when its words follow each other on the line, compared one by
one: "Pick a door" is not found on "Pick a red door". A word of fewer than five
letters, a word with a digit in it, `start`, `right` and the C buttons must be read
exactly, so "Press A" is not found on "Press B", nor "Slot 1" on "Slot 2", nor
"RIGHT" on "C-RIGHT". A longer word may differ in about a fifth of its letters and by
one in its length. If all its letters are right, it may also be split in two, or run
together with another long word of the phrase. Case and punctuation do not count.
Two choices whose words are nearly alike ("enable", "unable") can still be mistaken
for each other; name another line that only one screen has. Words under `not` have
slack at any length, because a slip there only costs a press.

**What keeps a press safe** is that the recipe presses only on a screen it names and
has seen twice. The check for dangerous words is the second line, for what the author
did not foresee.

**The run stops**, with no further press, for one of these reasons:

- `screen not seen`: the step's screen did not appear within `wait`.
- `two screens match`: the author must tell them apart, for instance with `not`.
- `press had no effect`: the screen was still there after the last try.
- `unexpected screen`: it left, and the one named by `then` did not appear within
  `within`, or a `whenever` screen came first. Or it left before the last press of
  a list, or between two tries.
- `screen kept returning`: a `whenever` screen came more often than its `limit`.
- `dangerous words`: quit, erase, delete, overwrite, format, restart or reset, with
  any ending ("deleted") and up to one letter wrong, missing or extra. The word may be
  split by spaces. If it is not, one more letter may stand in front, because a cursor
  is often read as one ("DOUIT"). This stops too often rather than too rarely: "Quick",
  "Information", "Reserved" and a misread "PRESE" count too. A word with two letters
  misread still gets through. A screen that is meant to show one lists it in `allow`.
  **A yes and a no** count as well (`yes/no`): a line that is just a yes, a yes and a
  no as two lines of their own or on one short line, or one line that begins with yes
  and another with no. A cursor or a button's name may stand in front ("DNO", "A: Yes").
  A screen that is meant to ask has `question`, one of its `words`, and `answer`,
  `"yes"` or `"no"`, instead of an entry in `allow`. "Are you sure?" says nothing of
  what it is about, so every dangerous word seen or allowed before it counts too, until
  two looks in a row at one other screen of the recipe that neither shows nor allows
  any. What the question's own step has in `allow` is left out. The lab cannot see
  which answer the cursor is on: `answer` says what `press` is meant to choose.
  **While a step only waits**, dangerous words on a screen the recipe does not name do
  not stop it: nothing is pressed there, and a legal screen ("All rights reserved")
  would end most runs. But the next named screen then does, whatever it allows, unless
  another screen was surely there in between: two looks in a row that share a word of
  four letters or more and have none in common with the dangerous screen or the named
  one. **What a look did not read proves nothing**: an empty picture, a clock, or half
  of either screen keeps the word in mind. A dangerous word with two letters wrong, on
  a screen of which nothing else is read, twice alike, still passes for another screen.
  From a press until two looks agree that its screen has gone, or that the one named
  by `then` is there, they stop it anywhere.
  While the generic player has the pad, all this holds only for the `whenever` screens.

After the last step the looks go on, once a second, so `looks.jsonl` holds the
whole run. A recipe with only `last` presses nothing itself; use it to see a
game's screens before writing one.

A stop says something about the recipe, never about the game. `finished` means
that every step was done and the probe's own record says the run went to its end,
not that the game is being played: look at the pictures. `run ended first` means
the run was too short.

**At the end the lab compares the pad the probe recorded with its own answers**: the
recipe's presses, what the generic player held while it had the pad, and otherwise no
button and no stick. Any difference is `probe failed`.

When the lab itself went wrong, the outcome is `reader failed`, `probe failed`,
`picture encoder failed` or `wrong game` (the ROM is not the recipe's), and the
command fails. `steps_done` and `presses` still say how far the recipe got.
`probe failed` includes a run that crashed or ran out of time.

    python3 tools/stage-d/recipe_lab.py read --ocr OCR --out PRIVATE/rows.jsonl RUNS/<key>/driven/snap-01800.png ...
    python3 tools/stage-d/recipe_lab.py check --recipe PRIVATE/game.toml --intended PRIVATE/labels.json \
        --out PRIVATE/report.json PRIVATE/rows.jsonl
    python3 tools/stage-d/recipe_lab.py run --recipe PRIVATE/game.toml --start PRIVATE/start.json --rom ROM \
        --ocr OCR --out PRIVATE/run-1 --seconds 180   # with `policy`, the generic player goes on unguarded

`check` comes before any run. Its report lists where each screen was found, missed
or found without being meant, and every picture of another game that it matches.
**Use a phrase only if the reader found it in every look at that screen, in two
separate runs or nights.** Much text is misread, above all in menus with outlined
letters and on busy pictures, and it is misread the same way every time.

`run` holds one Studio `run` slot. It always leaves `result.json` (the outcome, with the
digests of the recipe and the reader and the macOS version), `looks.jsonl` (every
look: the lines read, the screens they match, the reply), `stderr.log` (what the
probe and the reader complained of), the pictures and the probe's record in `run/`.
A macOS update can change the reading, so check again after one. The lab writes only
outside git checkouts and only for the owner, and what it prints names no screen,
word or path. Recipes, words and pictures of real games stay out of git.

## Recording play

This is an opt-in desktop lab tool. The shipping build refuses
`--record-flight`. The lab runs either a compiled Static AOT shell build
(`fn64-shell-play`, which enables `play-recording` by default) or the dynamic
lab build (`fn64-shell --features play-recording`), with 4× geometry
where supported, wgpu and the probe's VI edge blanking setting (off). With an SI
test cartridge, the shell's usual edge blanking changed the first picture
even with identical guest frame bytes. Both defaults stay in place outside
recordings. The recorder samples the mapped keyboard and controller together
at the start of each pump. A button can take one extra field to register
(about 17 ms at 60 Hz or 20 ms at 50 Hz, longer under load).

Build both tools from the same clean Git commit. Keep the binaries, their
digests, raw logs and original ROM files private. The Git SHA identifies the
checkout and cannot detect uncommitted changes. Use Python 3.11 or later.

```sh
scripts/cargo-slot.sh build --locked --release -p fn64-shell --features play-recording
scripts/cargo-slot.sh build --locked --release --manifest-path tools/stage-d/Cargo.toml --features play-checks
python3 tools/stage-d/record_play.py --stage "$LAB_BINARY" --plan "$PLAN" "$TRIAL_KEY"
# Optional: pin per-ROM Static AOT binaries from an aot-cache directory (or pass a
# compiled Static AOT shell binary directly to --stage).
python3 tools/stage-d/record_play.py --stage "$LAB_BINARY" --aot-cache "$AOT_CACHE" --plan "$PLAN" "$TRIAL_KEY"
# After both trial replays match, add the next keys to that lab.
python3 tools/stage-d/record_play.py --add --plan "$PLAN" "$KEY1" "$KEY2"
```

Pass one to ten distinct 12-hex keys per command. The private JSON plan maps
each key to `rom_sha256` (full normalized digest), `pak` (`controller` or
`rumble`) and `lines` (one or two printable instruction strings). Use the
plan for the entire trial and batch to pin the starting accessory even when
the saved preference differs. Only initial staging allows an omitted plan.
That uses generic text and the existing Controller Pak preference or auto.
`--add` requires a plan. Duplicate keys are refused. The last instruction
always asks the player to close the game window.

Staging creates `~/fn64-lab/1067` or accepts that folder with only `roms/`
already in it. It copies the lab binary, tools and pad mapping (and, when
`--aot-cache` is given, any matching per-ROM Static AOT binary as
`bin/fn64-<key>`). The launcher reads a single `.z64`, `.n64`, or `.v64` image
from `roms/<key>/` there if the key directory exists, otherwise it uses
`~/fn64-stuck-games/.roms/<key>/`. It pins both raw and normalized
digests and refuses a changed file. The images stay where they are.
`--add` checks the installed tools and creates new per-key manifests and
commands exclusively. It refuses a batch containing an existing key.
Each command checks its pins, opens one game and returns after it closes.

The app gets a new profile, empty private home, built-in keyboard bindings
and the copied SDL mapping. It uses in-memory blank cartridge storage and a
new Controller Pak or Rumble Pak. Auto chooses a Controller Pak whenever the
cartridge uses one, even if it also supports rumble. A plan choice takes
priority over saved settings.
No profile import, background native build or automatic relaunch runs during capture.
A compiled Static AOT binary runs its native code by default; pass `--no-native`
to force the dynamic engine.
For a direct lab run give the shell only `--rom FILE --profile-dir NEW_DIR
--record-flight NEW_FILE` and optionally `--record-controller-pak true|false`
or `--no-native`.

Close the window after entering play. The launcher prints the code, field
count and result. A saved session has a private `play.jsonl`, a local v2
table and a `session.json` receipt marked `pending_replay`. A complete recording
followed by an app error is saved with status `needs_check`. Check it before
asking for another playthrough. Keep process logs
under `logs/` private too. They may include paths. A second launch creates
a separate session. Disconnect additional controllers before launching.
During recording, the shell ignores F1, F3, F4, F5, F6, F9 and the Start+Select
drawer shortcut. Esc, Cmd-Q and closing the window still quit. Opening
settings, changing paks, adding another controller, restarting,
saving/loading a state or undoing/redoing a load ends the recording early.
Recording starts at 4× geometry resolution where supported. Drawer resolution,
aspect and filter changes and presentation rate changes leave recording active.
The writer hashes the native post-VI picture before presentation scaling.
A standing warning names the stop reason if the game continues. Unplugging the only controller leaves port one present
with neutral input unless the keyboard supplies input. Recording stops at
54,000 fields and leaves a standing warning. The game can continue.

### Private trace and replay

`fn64.play.v1` is append-only JSON Lines. The header names the normalized
ROM digest, engine revision, true engine mode (`"aot"` or `"dynamic"`),
timing stamp (including the raw
file key), field clock, VI edge mode, accessory and blank save device (or
`"None"` for a save-free cartridge). Each
pump stores the first field number, VI counters before and after, held pad,
all port-one reads in order, post-VI picture hash, simulated time and SHA-256
of guest RAM. No pictures or RAM bytes are stored. As in the probe's loop,
a pump with no VI after 4096 advances counts once. A burst counts once per
edge with reads on its first row. The last burst can be clipped to the limit.
A writer thread hashes and writes in order with three reusable snapshots.
It syncs at least once per second while writing and on close. A slow writer
blocks the pump when all three buffers are in use. Footer `snapshot_ns`
counts emulation-thread copy and enqueue time including such waits.

On builds that report pacing, footer `timing` covers the interval between
the first and last paced pump completions. Boot, window setup and writer
drain are outside it. `elapsed_ns` and `longest_gap_ns` use the monotonic
host clock. `full_speed_seconds` counts non-overlapping whole seconds
with at least 98% of a second of guest cycles completed. Divide by
`whole_seconds` for the share, unavailable if zero. `worst_second_ratio`
is the minimum across sliding one-second windows, null for shorter runs.
A pump contributes its cycles on completion, so a late burst cannot fill
an earlier empty second. `new_pictures_per_second` counts the first
successfully submitted game picture and subsequent changes to its post-VI
hash per elapsed second. Buffered geometry and native fallbacks use the
source field selected for display. Skipped submissions, superseded pictures and
redraws of the same image add nothing. This measures submissions to the
window. The compositor can still drop a submission. Timing is null without
two paced completions, including headless runs.

Footer `inserted_ns` and `removed_ns` are the host audio stream's cumulative
time added and removed by splicing through capture stop, null without stream
counters. They exclude resampling corrections. All footer timing is diagnostic
and excluded from replay comparison. Older recordings can omit these fields.

Without a complete newline-terminated `complete` or `limit` footer the log is
cut short. Preserve the prefix through the last complete line. The launcher
reports that length even after a crash or torn write. The converter rejects
incomplete sessions, unexpected stop reasons, missing pictures, no observed
button or stick input, broken field boundaries and inconsistent reads.

On the replay host regenerate the table in a fresh directory because its
paths are local. Use seconds equal to the exact script length divided by 60.
Run twice with separate output directories before accepting a human trial.

```sh
python3 tools/stage-d/script_from_flight.py "$RAW" --out "$SCRIPTS"
seconds=$(python3 -c 'import json,sys; print(next(iter(json.load(open(sys.argv[1]))["scripts"].values()))["fields"]/60)' "$SCRIPTS/table.json")
"$PROBE" --rom "$ROM_FILE" --field-scripts "$SCRIPTS/table.json" --seconds "$seconds" --out-dir "$REPLAY"
python3 tools/stage-d/script_from_flight.py "$RAW" --out "$SCRIPTS" --compare "$REPLAY"
```

The probe writes its executable digest and revision in `play-probe.json` and
one boundary and memory check per pump in `field-checks.jsonl`. Comparison
requires the same revision, script, stamp and starting hardware, every
picture, poll count, boundary, simulated time and RAM digest. Only a match
produces a `matched` receipt bound to the raw trace, probe and table. A
comparison refusal records `unmatched` with the reason. To
reconstruct pictures use the same probe's `--snap-every-s` and `--ffmpeg`.
Never edit a recording's timing stamp. A visually reviewed
route through menus may inform a new screen-based recipe. Such a route is
menu-only and supplies no exact replay evidence.

The ignored `synthetic::desktop_pump_matches_the_script_probe` test needs
`play-checks` and `FN64_SHELL_TEST_BIN` pointing at the `play-recording`
shell test executable. It runs the desktop pump without a window or audio
output, simulates a controller disconnect and reconnect, converts the trace
and checks two replays.

### Carrying a recording to a newer protocol

Use a trusted Stage D binary built from this checkout with `play-checks`. Pass the
original complete recording, its local input file and a new private path.

```sh
python3 tools/stage-d/replay_protocol.py "$RAW" --rom "$ROM_FILE" --probe "$PROBE" --out "$NEW_RAW"
```

The tool runs two full replays. First it supplies the original table and
stamp to a fresh `--diag-unchecked-stamp` process. This diagnostic has no
score. Its measured stamp must match the source except for the protocol,
which must be this checkout's. The source must come from an earlier one.
A recording from before protocol 9 names no RDP retirement policy, so it is
refused and must be played again (#1142).
Every held pad, read count, native picture hash, VI boundary, simulated time
and RAM hash must agree, including the final state. Each read in the source
must equal the pad held for that pump. A truncated prefix cannot qualify.

The same binary then checks a new table with ordinary stamp enforcement.
Only two matches publish a new `fn64.play.v1` file. The header carries the
new engine revision and measured stamp, `source_recording_sha256` for the
original bytes and `replay_probe_sha256` for the binary. Pump rows are
unchanged. The footer omits the original session's host timing. The source
and any existing destination stay untouched.

## Paired replays (`paired.py`)

Answers "does this policy, or this binary, gain anything, and does it lose
anything?" Both arms go through `stage_d.py`'s capture, gate, run slot and
verdict.

Two JSON files, both 0600 and both under the private root
(`~/.local/state/pm/fn64-corpus-audit`, 0700), describe a run. The manifest
holds opaque IDs only (`run-NNNN`, `cohort-NN`, `rom-NNNN`):

    {
      "schema": "fn64.stage-d.paired-manifest.v1",
      "run_id": "run-0001",
      "axis": "policy",
      "seed": 1,
      "criteria_id": "<from paired.py ids>",
      "scorer_id": "<from paired.py ids>",
      "arms": {
        "control":   {"binary_sha": "<sha256 B>", "policy_id": "<sha256 P1>"},
        "candidate": {"binary_sha": "<sha256 B>", "policy_id": "<sha256 P2>"}
      },
      "cohorts": {"cohort-01": ["rom-0001", "rom-0002"], "cohort-02": ["rom-0003"]}
    }

The allowlist is vetted separately and is the only place a path appears. Paths
are absolute and contain no symlink. A ROM's `sha256` is its normalized digest,
the one `run.json` records:

    {
      "schema": "fn64.stage-d.paired-allowlist.v1",
      "roms": {"rom-0001": {"path": "/abs/path", "sha256": "<sha256>"}},
      "binaries": {"<sha256 B>": "/abs/path"},
      "policies": {"<sha256 P1>": "/abs/path", "<sha256 P2>": "/abs/path"}
    }

**The `hardware` axis** compares the neutral profile with a save manifest under
one binary and one policy. Both arms then also carry `save_manifest_id`: `null`
in `control`, the manifest's SHA-256 in `candidate`. The allowlist gains
`"save_manifests": {"<sha256>": "/abs/path"}`. The other axes refuse the field,
so they always score the neutral profile. The manifest is part of each capture's
binding: a resume with another one, or a `run_id` moved to or from another axis,
is `capture_stale`. The summary has its own schema,
`fn64.stage-d.paired-hardware-summary.v1`. Its `candidate` counts
`save_resolution` (`declared`, `unresolved`, `rejected`), and both arms count a
`rejected` state for cartridges the probe refused. A gain on this axis comes from
the setup, not from a runtime change.

`--manifest` and `--allowlist` are relative to the private root:

    python3 tools/stage-d/paired.py ids
    python3 tools/stage-d/paired.py check --manifest m.json --allowlist a.json
    python3 tools/stage-d/paired.py run --manifest m.json --allowlist a.json --load-ceiling 24
    python3 tools/stage-d/paired.py analyze --manifest m.json --allowlist a.json

`check` opens those two files and nothing else. `run` takes `--max-parallel`
(1 to 6, default 6) and `--load-ceiling` (20, at most 24). The CPU cap is fixed at 900 s.
The run slot is required, and `run` refuses any `FN64_*` or `RECOMP_*` variable
except `FN64_RUN_SLOT_CLI`, since no identity would show its effect.

Before the first capture, `run` checks that every ID is on the allowlist, then
that every file matches its digest and both policies carry the manifest's seed.
It copies the binaries and policies into the run directory and uses the copies,
so a rebuild during the run changes nothing.

Then, still before the first capture, `run` writes `panel.json` to the run
directory: each cohort, its ROM IDs and their normalized digests. From then on
that `run_id` belongs to that panel. `run` and `analyze` reject with
`panel_mismatch` if a ROM or cohort was added, removed, moved, renamed or given
another digest, or if captures exist without a valid `panel.json`. Use a new
`run_id` for a new panel. Listing order and file paths may change. A `run`
rejected before the first capture binds nothing, so the manifest can still be
corrected.

**Reading the summary.** `overall` and each entry of `cohorts` have the same
shape. Each arm carries its `identity` (`binary_sha`, `policy_id`,
`criteria_id`, `scorer_id`), `seed`, `coverage`, tier counts and blockers.
`matched` pairs are those where both arms are `scored`; tiers, blockers and
`delta` count only those. The other states are kept apart:

| State | Meaning |
|---|---|
| `timeout` | A capture hit its cap. It stays recorded; use a new `run_id` to try again. |
| `aborted` | The probe exited without a record. A real abort and a killed wrapper look the same. The next `run` retries it. |
| `missing` | A capture the verdict needs was never made, for example because the pool stayed busy. The next `run` retries it. |
| `unstable` | A muted replay differed from its driven replay before the first press delivered after the mute, or anywhere if none was. Every muted replay with a trace is checked, even when a crash already decided the verdict. |

`zero_loss_confirmed` is true only if every planned pair is matched and none
lost D0, D1 or D2. `delta` gives `gained` and `lost` beside `net`, so a gain
cannot hide a loss. Exit codes: 0 confirmed, 3 summary written but not
confirmed, 1 rejected, 2 usage, 130 interrupted.

A rejection prints one fixed code and writes no summary. `stage-d-paired/<run_id>/`
under the private root holds `panel.json`, the captures, `summary.json`, `rows.json` (per-ROM
verdicts) and, after most rejections, `rejected.json` with the detail. Only the
summary, which is what stdout shows, is fit to quote elsewhere.

Limits:

- Only tiers count as losses. A pair at D1 in both arms can still have moved
  from one blocker to another; compare `blockers`.
- The probe is compiled into the binary. On the `binary` axis, a digest cannot
  say whether the runtime or the probe changed, so build both arms from the
  same `tools/stage-d` and `tools/corpus-reel` sources.
- A ROM that always aborts keeps `zero_loss_confirmed` false.
- `unstable` compares frames only over the fields both replays reached. A muted
  replay that crashes before its first press, with identical frames up to
  there, is `scored` with its crash as the blocker.
- The bindings catch a changed manifest or allowlist. They do not protect
  against someone editing the private run directory by hand.
- Editing `stage_d.py` or `paired.py` changes `scorer_id`. Pin the new one and
  run `analyze` again; the captures and the panel stay valid. A change to
  `criteria.toml` works the same way if it leaves the capture lengths and the
  mute point alone.
- After Ctrl-C the captures already running finish first.
- POSIX only.

To undo a run, delete its `stage-d-paired/<run_id>/` directory. Nothing else is
written, and the scoreboard and ledger are never touched.

## Silent audio (`--audio-stages`)

`trace.audio_nonzero` counts the samples fn64 copies from guest RAM when the
guest writes `AI_LEN`. The copy is counted before the host backend sees it, and
this probe's backend only stores it, so host playback and host underruns cannot
make a run `audio_silent`. A silent second means one of two things: the guest
submitted no buffer, or every buffer it submitted was all zeros in RAM.
`--audio-stages` tells those apart and gives leads on the second. It does not
prove a cause. It changes no guest state and no verdict
input: `run.json`'s `trace` must be identical with and without the flag. Check
that first on each ROM.

`audio-stages.json` holds `columns` and one `cumulative` row per completed
60-field bucket, so a 180 s run has 180 rows. It holds counts only: no samples,
addresses, paths, titles, hashes or IDs. Subtract two rows to get a window. The
first four columns repeat `fn64_abi::AudioOutputStats`, and `ai_buffers` and
`nonzero_samples` must equal the `run.json` arrays row for row. `audio_tasks`
and `other_tasks` count RSP runs started by either path.
`crates/fn64-abi/src/ai_stages.rs` defines the rest.

Each buffer adds one to exactly one of six counts, so their sum equals
`ai_buffers`: `loud_rsp`, `loud_not_rsp`, `silent_rsp_zero`,
`silent_rsp_overwritten`, `silent_rsp_partial` and `silent_not_rsp`. They
describe the buffer at the `AI_LEN` write.

The recheck columns are separate and are not part of that sum.
`silent_rechecked_at_start` and `silent_rechecked_at_complete` count silent
buffers read a second time, when fn64 reports that their DMA started or
completed. `filled_by_start` and `filled_by_complete` count those that held a
nonzero sample by then. A recheck lands in the bucket where the report arrives,
which can be later than the bucket that counted the buffer.

Each row below is a lead to follow, not a finding:

| Growth in a silent bucket | Suggests | Look next at |
|---|---|---|
| `ai_buffers` flat | no PCM was submitted | the audio thread's wait and `ai_*` events in `--diag-census` |
| `filled_by_start` or `filled_by_complete` close to `silent_rechecked_*` | PCM arrived after the `AI_LEN` write, or the guest reused the buffer | which PCM the later write belongs to (`FN64_WATCH_WRITE`), then when hardware reads each part of the buffer |
| `silent_rsp_overwritten` | the RSP put nonzero bytes in that memory and something zeroed them before the `AI_LEN` write | whether those bytes were PCM, and what zeroed them (`FN64_TRACE_AI_BUFFERS` prints the address, `FN64_WATCH_WRITE` names the writer) |
| `silent_rsp_zero` | the RSP wrote zeros over the whole buffer | gains, envelopes and the final mix in the command list, the microcode, or whether the guest started any voice |
| `silent_not_rsp`, `audio_tasks` and `other_tasks` flat | no audio task ran | what stopped the guest from starting audio tasks |
| `silent_not_rsp` or `silent_rsp_partial`, tasks growing | the RSP's output went somewhere else, or did not fill the buffer | the submitted address, or a CPU copy or mixer |

Compare against the same ROM's loud counts, or a passing run, before following
a lead:

- `loud_not_rsp` growing means this guest normally builds PCM on the CPU or
  copies it, so `silent_not_rsp` says nothing new there.
- A paused, faded or quiet game writes the same zeros as a bug does. No column
  tells them apart. Only a reference core driven to the same point can.
- "Written by the RSP" means any byte any RSP task wrote with an `SP_WR_LEN`
  DMA since AI last took that memory. The census does not know what the bytes
  were for. If the guest used the memory for other RSP work first, that work can
  make a buffer `loud_rsp`, `silent_rsp_overwritten` or `silent_rsp_partial`.
  Replaying a buffer counts as `silent_not_rsp`.
- `silent_rsp_overwritten` also covers a guest that clears old buffers, or
  scales finished PCM to zero, on the CPU.
- `rsp_audio_halfwords` and `rsp_audio_nonzero_halfwords` cover everything
  written by runs that started with an audio `OSTask` in DMEM, including decoder
  and filter state. Growth in the nonzero count shows that such a run wrote
  nonzero data. It does not show that a voice was audible, or that the data was
  headed for a silent buffer. Memory a run writes again after a poll counts
  again.
- fn64 can report a DMA's start or completion late, by which time the guest may
  have refilled the buffer with its next PCM. So `filled_by_start` and
  `filled_by_complete` can both grow with nothing lost. A DMA that starts at its
  own `AI_LEN` write is reread at once and never counts as filled by start.
- A silent buffer is not reread if the registered RDRAM allocation changed or
  no longer covers it, or if its record was dropped (`dropped_dmas` above 0).
  Buffers still queued have not been reread yet. In each case
  `silent_rechecked_*` falls short of the four silent counts.
- The table assumes the LLE audio path, which this probe always uses.

## Tests

    cargo test --release --manifest-path tools/stage-d/Cargo.toml
    python3 -m unittest discover -s tools/stage-d -p 'test_*.py'

The `synthetic::` tests run the whole probe on a made-up cartridge that reads
the controller and draws what it read. They need a wgpu adapter. The ignored
`synthetic_child` is the process they start.

## Portability

Paths go through `std::path`/`pathlib`, and `ffmpeg` is found on PATH or set
with `FN64_STAGE_D_FFMPEG`. `nice` and `os.getloadavg` are used only where they
exist. Without a per-thread CPU clock, the cap falls back to wall time.
Like corpus-reel, the bin needs the dynamic-mapped runtime, so it runs only
where that runtime does.
