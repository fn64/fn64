# Stage D: playable

Stages A–C ask whether a ROM recompiles (A), reaches live VI (B), and renders
graphics (C). Stage D asks whether a player could play it. The verdict must
come from emulator state alone: no per-title labels, scripts or screenshots
judged by hand. This page defines the tiers, how each is measured, and what
the measurement cannot tell apart.

The probe is `tools/stage-d/` (README there). Thresholds live in
`tools/stage-d/criteria.toml`; this page names them, the file holds the numbers.

## Observables

The probe records each emulated VI field. Stage D keeps its original unit
of 60 fields for every second in the policy, scoring thresholds, run budgets,
audio and SI buckets, and periodic save flushes. A bucket therefore covers
1.2 nominal guest seconds on PAL and one on NTSC or M-PAL. This convention
keeps field indices comparable across runs.

The probe records the following signals.

- **Frame:** a 64-bit hash of the latest presented post-VI field (RGBA and
  dimensions), carried forward until a new field is presented.
- **Controller reads:** the number of successful standard-controller Joybus
  reads (PIF command `0x01`, n64brew PIF-NUS) on port 1. The probe counts them
  through `fn64_abi::ControllerReadOverride`, which every such read passes
  through. Both raw SI DMA and the libultra
  `osContStartReadData`/`osContGetReadData` path reach it.
- **Delivered input:** a press counts as delivered only when the guest actually
  read the pad while it was held. A press the game never read cannot explain
  anything.
- **Audio:** cumulative AI buffers and nonzero PCM samples, sampled once per
  60-field bucket.
- **AI rate (diagnostic):** the AI DAC rate the guest programmed,
  `VI_CLOCK / (AI_DACRATE + 1)` from the device's `AI_DACRATE`, whether
  `osAiSetFrequency` or a raw register write set it. The probe reads it at the
  end of every field. `trace.ai_rate_changes` lists `[field, hz]` each time it
  changes, with 0 Hz meaning no rate is programmed. `ai_rate_hz` is the rate
  at the end of the run, or null if none is programmed. The shared corpus
  boot selects the clock from the normalized destination using the release
  gate table. Region-free and unclassified headers retain NTSC, with a
  warning for unclassified codes. No verdict reads the AI rate yet.

For the pre-landing screen, `trace.at_1500` records cumulative graphics
tasks and the last hold’s read count at the pump crossing field 1,500,
provided elapsed emulation time is below 900 seconds. The probe spreads a
multi-field pump over the same fields as a truncated run. These two counts
can grow after the cutoff, unlike the recorded per-field observations.
The screen truncates arrays and restores these counts before comparing
the short window. Stage D verdicts ignore the marker.

## Saves (`--save-dir`)

By default the cartridge save lives in memory and is gone when the probe
exits. `--save-dir DIR` uses the shell's save files through the same code,
`fn64_boot_harness::save_file`. The cartridge save (EEPROM, SRAM or FlashRAM,
whichever the boot chose) is `DIR/<normalized ROM sha256>.sav`. The boot
chooses from its neutral device profile, not from the cartridge: SRAM, or
FlashRAM when the boot binds the guest's flash routines. The shell also
defaults to SRAM for a title without a manifest. A cart whose real chip is
EEPROM keeps nothing unless `--save-type eeprom4k|eeprom16k` names it. The
file is a `fn64_runtime::FileSaveStorage` that writes through: each device commit
reaches the file at once. With `--controller-pak` (needs `--save-dir`),
port 1 also carries a Controller Pak. Its image is `DIR/<sha256>.p1.mpk`,
held under the shell's `.mpk.lock` writer lock. The probe writes the dirty
image atomically once per 60-field bucket and again at exit.

A later run against the same directory boots with what an earlier run saved:
save, restart, reload. At a normal end the probe runs the shell's exit path.
It settles a pending Flash operation, then flushes the cartridge file and the
pak. It does neither when the guest crashed
(`flush_save_storage_at_exit`). The panic hook exits before any flush, so
nothing is written after a panic either. Writes committed before a crash
stay, as on hardware.

`run.json` then carries `save`:
- `save_type`;
- `written_at_start` / `written_at_end`: whether the cartridge file holds
  anything other than the erased `0xFF` fill;
- `reads` / `writes`: device accesses that reached the file;
- `exit_flush`: one of
  - `ok`;
  - the shell's reason for not persisting
    (`not written because the guest crashed: ..`, `cartridge: ..`,
    `Controller Pak: ..`);
  - `skipped: the run panicked`;
- with a pak, `pak{existed_at_start, written_at_start, written_at_end,
  flush_error}`, where "written" means the image differs from a freshly
  formatted pak.

A failed flush exits 5 after `run.json` is written.

## Attribution: why a divergence means "input did it"

Emulation runs in virtual time and is deterministic, and the driver's
decisions depend only on those observations and a seeded PRNG. Two runs of the
same ROM therefore produce the same frames field for field. The probe can run
the same ROM with `--mute-from-s T`: the driver still decides, but the guest
reads a neutral pad from T onward. Up to T, the muted run must match the
driven run on every field, and the verdict checks that. After T, the only
difference between the runs is the input, so the first field where frames
differ shows the game responding to input.

D1 needs only the first divergence, so the control runs with
`--stop-on-divergence-from` the driven run and stops at the first field where
its frame differs.

If the runs differ before the mute point, or before the first input delivered
after it, the verdict is `nondeterministic`. That says nothing about
playability and is reported as an emulator bug.

Guest RAM divergence is not used. libultra's `osContGetReadData` copies the
pad into guest RAM, so RAM always diverges once input is read, whether or not
the game reacts to it.

## Tiers

| Tier | Name | Passes when |
|---|---|---|
| D0 | survives | The driven run reaches `driven_s` buckets of 60 fields with no panic and within its CPU cap. |
| D1 | input-responsive | The guest read a delivered press, the no-input control (`--mute-from-s 0`) matches the driven run up to that read, and frames first diverge no later than `response_window_s` after a delivered press and before `d1_horizon_s`. |
| D2 | sustained play | D0 and D1, plus all four late checks below. |

D2 late checks, over the driven run's last `late_window_s` seconds unless
stated:

1. **Late input still matters.** Replay the driven run muted from `probe_at_s`
   for `probe_len_s` seconds. The prefix must match. Frames must first diverge
   within `response_window_s` of a delivered press, and over the post-response
   window `[divergence, probe_end)` differ on at least
   `probe_divergence_fraction` of fields and at least
   `probe_min_divergent_fields` fields. Measuring from `divergence` avoids
   penalizing valid responses triggered late in the probe window while the
   minimum-field floor still rejects transient glitches and unresponsive loops.
2. **Polling continues:** a controller read in at least `poll_fraction` of
   seconds.
3. **The screen is moving:** not stalled over the last `stall_s` seconds, at
   least `nonblank_fraction` non-black/non-uniform fields, and either distinct
   frame hashes per field at least `distinct_fraction`, or non-blank frame
   transitions per field at least `change_fraction` with distinct hashes per
   field at least `cyclic_distinct_fraction`. Live cyclic 6–30 Hz scenes pass
   while frozen screens, late blank freezes, and small blinking prompts still
   fail here.
4. **Audio is alive:** nonzero PCM in at least `audio_fraction` of seconds.
   The summary also reports "D2 except audio", so audio bugs show up as their
   own count and don't hide the rest.

A ROM that fails gets one **blocker**, the first failed check in this order:

| Blocker | Meaning |
|---|---|
| `crash:<site>` | Panic (normalized `crates/…:line`) or abort before D1 could be decided. |
| `timeout` | The run hit its CPU cap; too slow to judge, not a verdict. |
| `never_polled` | The guest never read the controller. |
| `no_delivered_input` | It read, but never while a press was held. |
| `stalled` / `stalled_black` | Delivered presses, no divergence, and the presented frame never changed in the driven run's last `stall_s` seconds (frozen; `_black` if that frame is black or uniform). |
| `input_ignored` | Delivered presses, no frame divergence within the horizon, screen still changing. |
| `late_response` | Frames diverged, but too long after the press. |
| `nondeterministic` | Control and driven differ before any input; emulator bug. |
| `late_crash:<site>` | D1 passed, then a panic before `driven_s`. |
| `late_input_ignored` | Late probe shows no response. |
| `probe_crash:<site>` / `probe_timeout` | The late-probe replay died before it could answer. |
| `short_run` | A clean driven record shorter than `driven_s` (stale or misconfigured run). |
| `polling_stopped` / `static_screen` / `audio_silent` | The matching late check failed. |

## Adaptive driver

The driver (`tools/stage-d/src/driver.rs`) has no per-title logic. Its
parameters come from a policy file (`tools/stage-d/policy/explore.toml`):

- It presses only while the guest is polling (a read within
  `poll_window_fields`), and not before `first_input_s`.
- **Menu phase** (until `menu_until_s`): a polled, static screen ("waiting for
  input") gets the next tap from `menu_taps` at once. A polled, animated screen
  (attract loops, animated titles) gets one on a timer. The timer starts at
  `nudge_initial_s` and backs off by `nudge_backoff` up to `nudge_max_s`.
- **Wander phase:** seeded stick holds in `directions` directions with button
  combinations from `wander.buttons`. A static polled screen (dialog, pause,
  game over) gets `wander.waiting_taps` instead. An animated polled screen also
  gets periodic clean taps (neutral stick) from `wander.nudge_taps` every
  `wander.nudge_every_s` seconds (`explore-v3`), so animated title loops,
  animated menus, and D-pad-only screens still receive `START` and D-pad edges
  during the late probe window.
- Both tap cycles include a D-pad move before a confirm. Without it a prompt
  whose cursor starts on an option that returns to the same prompt (a
  missing Controller Pak's "retry") holds the run for good.

Policy (`explore.toml`) and criteria (`criteria.toml`) changes automatically
rotate the Stage D corpus-ledger identity (`policy_sha256` and
`criteria_sha256`), keeping runs under prior revisions cleanly separated.

Every hold is recorded with its reason and how many reads saw it, so a reader
can audit each decision.

### Opt-in explorer v4

The default stays on v3. The candidate in `policy/explore-v4.toml` uses the
same seed, tap timing and wander sequence until one of these observations
triggers recovery. Its only inputs during play are the fields described
above and cumulative SI DMA starts at the same 60-field boundaries as audio.
The driver uses neither muted results nor scores. These tests indicate a
possible wait, not proof of a particular screen.

* After at least six delivered holds, try B once at field 3,600 if audio has
  stayed silent, SI traffic per bucket has stayed constant since delivery,
  and the last 1,800 fields are lit, polled on at least half the fields,
  and either changing every field or still throughout.
* In wander, inspect the last 1,800 fields every 600 fields. With at least
  six deliveries and only 2–24 lit hashes under continuous polling and light,
  try B, Up, A to back out and select a different item. With 2–48 lit hashes,
  at least two fades and 450–900 blank fields, try two clean confirms instead.
  Cancel pending taps on 12 distinct lit frames between taps.
* If START interrupts rapid animation with a three-second polled freeze
  after a short grace period, try START once to resume. After five seconds
  of continuously polled blank output, wait up to five more seconds and try
  START only on return to a lit, polled screen. Continuous animation alone
  cannot distinguish a movie from gameplay and leaves the schedule alone.
* Two long gaps in reads with blank output in quick succession suggest a
  loading loop. Give the game two seconds of neutral input when reads return.

The first recovery consumes the entire budget. Existing holds and release
gaps finish before a tap, pending taps expire, and no recovery re-arms.
Input changes can alter all subsequent observations. A saved-trace comparison
can locate the first difference but cannot establish a D2 gain.

The optional probe argument `--save-chips PATH` reads the same private
`fn64.save-chips.v1` declaration format as the nightly save check. Only a
positive Controller Pak declaration for the full normalized input digest
and policy opt-in attach a fresh in-memory port-1 pak. A missing declaration
does not imply a pak. The table never selects a cartridge device. Every
role must get the same table and cartridge setup. The record adds
`accessory` with the table digest, declaration and attachment. This mode
excludes file-backed saves. The separate manual `--controller-pak` flag
still requires a save directory.

Keep v4 measurements separate from runtime scores. Compare both policies on
one binary with the same criteria and scorer, and stop on a protected loss.
See the Stage D tool README for the observation-only comparison.

## Fixed input scripts (`--field-scripts`)

The [desktop lab recorder](../tools/stage-d/README.md#recording-play) uses
this same table and field clock. Its matching-build check also compares
pictures, controller reads, VI boundaries and guest memory on every pump.
A complete recording still needs replay before it counts as a match.

Opt-in. `--field-scripts TABLE` replaces the generic player with one fixed
script per ROM. The script is the field replay that K10 and the shell already
read ([FAST-LOOP.md](FAST-LOOP.md#field-indexed-replay)). That form has no
game, version or field numbers, so a private `fn64.field-scripts.v2` table,
keyed by normalized ROM SHA-256, supplies them. The README has the format.

- **Clock.** Row N is held during field N as Stage D counts fields. A pump
  without a VI edge counts as a field here. K10 and shell replay fold the ones
  before the guest starts VI into field 0, so their rows would play early. Each
  entry must declare `field_clock: "stage-d"`, and nothing else is accepted.
- **One build's timing.** Each script carries the timing stamp of the run it was
  made from, and plays only under the same guest clock, protocol, boot policy and
  ROM file. Another stamp, or none, is refused before field 0. The probe's
  `--diag-unchecked-stamp` plays it as a diagnostic that nothing scores.
- **Every row or nothing.** The driven run is exactly as long as the script: at
  least `driven_s`, at most 15 minutes. D0 is then surviving all of it, the late
  checks still cover the last `late_window_s`, and the late probe still mutes at
  `probe_at_s`. The control and probe runs use its opening rows, muted as usual.
  If one pump covers several fields and the pad the guest should have had
  changes among them, the run stops.
- **Harness failures.** That stop, and any refused table or script, is recorded
  as `harness_failure` with no trace and no crash. So is a probe stopped from
  outside: by the runner's wall limit, or by a signal no fault raises (`TERM`,
  `KILL`, `INT`, `HUP`). A ROM whose runs are not all there, or were cut off by
  a wall-clock cap, is a harness failure too. None of these gets a verdict, and
  they are counted apart from the games. A game's own failures still count:
  a panic, a fault signal such as `SEGV` or `ABRT`, or a timeout on the CPU
  clock. An exit code cannot show that someone sent a fault signal by hand.
- **Scoring.** The verdict and criteria are the ones above. Results go to
  `script-verdicts.json` and `script-summary.json` in an `--out` of their own,
  with each script's digest and its length as `script_seconds`. Counts are given
  per length and never pooled, so a three-minute pass cannot be read as a
  ten-minute one. A script may begin with a cartridge save or a Controller Pak
  that an earlier run wrote. Its passes are counted per length in
  `script_assisted_from_save_by_seconds` and never with the others, because the
  script did not reach that state itself. `scoreboard` refuses that directory.
  The generic player's count stays the score of record: a scripted D2 is
  reported beside it and never added to it.
- **Evidence.** `run.json` gains `field_script` (what was played, and the
  starting save and port 1's accessory: a Controller Pak by digest, "blank",
  "rumble" or "none") and `final_state` (virtual time and a digest of guest
  RDRAM after the last field; CPU and device registers are not covered).
  `policy` reads `field-script`, and
  `policy_sha256` is the script's digest. Holds are the script's runs of equal
  rows, with reason `script`.

A script fits one build and one starting clock. A change in guest timing can
send the same input down another path. The stamp catches one only if it changes
the timing revision or the protocol; other runtime changes keep the stamp.
The probe's `--diag-clock-shift TICKS` tests that by starting CP0 Count late;
its records have a schema of their own, so no scorer takes them.
`script_from_run.py` makes a script from a saved driven run.

The input of a script need not come from the generic player. With `--pad-from`
the probe stops between two fields, shows another process the picture and waits
for the pad. Emulated time stands still meanwhile, so the answer's delay cannot
change the run. These records have the schema `fn64.stage-d.recipe-run.v1`.
`analyze`, `paired.py`, the nightly's reuse and the playable cohort refuse it, so
they get no verdict. A script made from one is scored like any other, and only
that score counts.

A script holds controller input only. Tables, scripts and starting saves for
real games stay in the private root, never in git.

## Timing census

Driven runs also pass `--diag-census` (opt out with `run --no-diag-census`).
`analyze` scores them against `docs/timing-invariants.toml`, writes every
verdict to `timing-verdicts.jsonl`, and puts per-invariant failing-ROM counts
under `timing` in `summary.json`. See [TIMING-FIDELITY.md](TIMING-FIDELITY.md).

## Nonclaims

- D2 is a heuristic. A responsive menu with a moving background passes every
  late check, and so does gameplay. D2 means "a game-like loop that keeps
  responding to input", not "a human confirmed gameplay". Calibrate D2 with
  the snapshots the probe saves every 30 s before treating a count as a
  product claim.
- Port 1 only. A game that waits for input on another port shows
  `never_polled`.
- The default attaches no accessory beyond boot wiring. The explicit
  Controller Pak modes above are separate measurement setups.
- One policy and one seed. A ROM that needs a button the policy never presses
  (for example a C-button to start) fails D1. That is a driver blocker, not
  an emulator bug, and shows as `input_ignored` or `static_screen`.
- Determinism is checked per ROM from field 0 up to the first delivered read.
  The no-input control uses the same mechanism, so a ROM that is
  nondeterministic only after input would show up in the late probe, not D1.
- Sample counts are for the sample. The scoreboard records the sample size
  next to the Stage D numbers (`stage_d_measured`).

## Pausable full retest design (proposed)

Extend the nightly coverage receipt and epoch check in
`tools/corpus-ledger/nightly.py` and the worker loop in
`tools/stage-d/stage_d.py`. Today the producer can find a role's
`run.json` without proof that its game finished. The proposed unit of
durability is one complete game.

- Freeze a private manifest before dispatch. Pin source commit and tree,
  executable bytes, producer and scorer hashes, record schemas, policy
  and seed, criteria, timing invariants, ordered selection and authorized
  index digest, raw and normalized input hashes, hardware and initial
  save bindings, instrumentation, role selection and mute rules, windows,
  CPU and wall limits, clock kind, OS build, GPU and driver, run-slot
  executable digest, slot configuration and clean environment. Freeze
  any guard rotation and sampled controls as explicit key lists. Retain
  the exact files. Recheck on resume, including after reboot, and before
  sealing. Any mismatch invalidates the epoch. Start a separate run.
- One coordinator holds an exclusive run lock. Under one queue lock,
  pause stops new assignments, drain waits for active games and resize
  changes the admission limit. A reduction lets excess workers retire
  after their current game. Keep the same slot and load ceilings. Log
  worker count, pause intervals and attempts separately from identity.
  Yield to the nightly and foreground screen by draining before their
  reservations. Stop and restart unfinished games if the deadline arrives.
  Proposed validity lasts until the next nightly starts. Count results
  only for the original night and commit, even if main moves. Older work
  remains diagnostic and cannot stand in for a later night.
- Each attempt starts from boot with pristine saves in a new directory.
  Validate bindings, all roles required by paired replay, timing evidence
  and the verdict. Atomically publish a checksummed completion record
  only after the files are durable. On macOS use `F_FULLFSYNC` on files
  before rename and sync the containing directory. Preserve the first
  failure of any role in an append-only attempt log and the final report,
  even when a restarted game passes. A recorded probe timeout is a result.
  For an ambiguous wall timeout retry once from boot, then record a final
  timeout, following the same rule on uninterrupted runs. A killed worker,
  missing role or wrapper abort yields no completion. Quarantine partial
  directories. Never combine attempts.
- Resume verifies each completed game's digests and manifest identity,
  then queues the remainder from scratch. Recompute scores and timing
  summaries in selection order. Publish only with exactly one valid
  completion per selected digest. Test by interrupting each role and
  the publish boundary, draining and resizing, then comparing with an
  uninterrupted run. Require identical guest traces, outcomes and tier
  totals. Report host timings and scheduling separately.
