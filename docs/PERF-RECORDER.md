# Desktop performance recorder

The interactive shell measures completed real-time VI pumps. Ordinary play
keeps a fixed history in memory. To save it, pass `--perf-report <FILE>`
when launching a game. Choose a file in an existing directory. A clean
exit writes one local JSON document. Existing files are never replaced.
If `session.json` exists the writer tries `session-1.json`, `session-2.json`
and so on using exclusive creation. A write failure logs an error and
shutdown continues.
There is no upload. Boot steps, interrupted netplay attempts and headless
diagnostic loops are outside this measurement.

The emulation thread owns [Recorder::save](../crates/fn64-shell/src/perf.rs).
A future UI command or lab runner should use this writer. It selects individual
settings and validates the revision and model. It never serializes a launch
command, game title, file path, profile, username, input, pixel or ROM bytes.

## Reading fn64.performance.v1

All durations are integer nanoseconds unless otherwise indicated. Times are
relative to recorder creation. Read null or the explicit string `unknown`
as unknown. Neither establishes a pass.

| Field | Meaning |
| --- | --- |
| `schema` | `fn64.performance.v1` |
| `game` | First 12 lowercase hex digits of the normalized ROM SHA-256 |
| `engine_revision`, `mac_model` | Native cache revision or source HEAD when available, and macOS hardware model |
| `engine` | `dynamic` or `native` resident program. Native covers compiled resident code and native overlay images, with dynamic fallback. |
| `execution_lane` | What the engine was built with, as online play names it: `dynamic`, `native-resident`, `native-overlays`, `linked-c` or `linked-rs`. Reports from before 2026-12-24 lack it. |
| `settings` | Effective renderer, requested audio output, render scale, MSAA, presentation frame rate, VI deblur and CRT mode at export |
| `pumps`, `late_by_cause` | Session pump count and counts of budget breaches by primary cause |
| `between_pumps` | Count of gaps after both the previous finish and the scheduled start that exceed a field budget |
| `between_pumps_ns` | Sum of all such gap durations, including gaps at or below budget |
| `gap_pumps`, `gap_slots` | Pumps observing new host silence and total interleaved output sample slots lost |
| `progress` | Run, slowest and fastest sliding second rates with their end timestamps, maximum raw completion gap, load count and discontinuity flag |
| `inserted_ns`, `removed_ns`, `dropped_slots` | Session totals of actual splice durations and dropped output slots. Audio counters are null without stream observations. |
| `mailbox_replacements`, `window_replacements` | Payloads replaced before the window took them, and after take but before staging. These can include intentional holds. |
| `submissions`, `max_picture_age_ns` | Successful host submissions and maximum observed age at submission |
| `worst_second` | Trailing window ending at a pump with the greatest sum of positive wall minus budget, breaking ties by gap slots then pump count. Includes start and end, pumps, late count, excess and gap slots. |
| `slowest_second_rows` | Samples bracketing and inside the slowest speed window, retained separately even when incidents wrap |
| `slowest_pump` | Maximum wall-time row, retained independently of wrap |
| `recent`, `incidents` | Up to 512 latest pumps and 2,048 rows around incidents. Each late pump, delayed start, audio gap, drop or replacement saves two seconds before and after, bounded by available history. Overlapping incidents coalesce. Join arrays by one-based `pump`. |
| `overwritten_incident_rows` | Rows evicted from incident storage. Session counts survive eviction. |

For speed use `progress.slowest_second`. Each pump has until the following
VI edge to finish. Pair that edge's master clock value (`deadline_cycle`)
with the later of its wall deadline (`deadline_ns`) and the actual finish
(`end_ns`). A 14 ms pump among 1 ms pumps costs no speed if all meet their
deadlines. A late pump counts at its actual finish. `guest_cycle` retains
the raw clock at completion. A pacing reanchor never resets progress.

The ratio is elapsed guest cycles divided by the runtime CPU clock
frequency and elapsed wall seconds. Interpolate between adjacent samples,
checking windows ending at each sample and one second after each sample.
Load, undo and redo start a new `segment` and increment `progress.loads`.
Windows never cross these boundaries. Run speed sums guest time and wall
time separately across segments, omitting the jump itself. Both extremes
survive. A segment shorter than one second contributes only to run speed.

Within a segment, non-increasing timestamps, guest clock rollback or
exhausting the 512-point interpolation buffer invalidate the rates. This
measurement excludes unfinished stalls after the last observed completion.
`outside_native_share` is unknown pending pre-batching instruction accounting.
Engine selection alone cannot prove native coverage.

The separate `worst_second` is a work-overrun metric. It does not infer display speed
or include time asleep between fields. Inspect the cadence fields for a
late start after a cheap pump.

## Row measurements and causes

Each row has `pump`, `end_ns`, `engine`, `wall_ns`, `cpu_ns` and `budget_ns`.
The budget is the following field's duration, matching the shell heartbeat.
`target_field_hz` is its reciprocal, sampled anew each pump. The device
fabric derives this interval from the TV clock and live VI H_SYNC and
V_SYNC registers using `TvType::programmed_field_cycles`. For example, NTSC
with register values 3093 and 525 gives about 59.826 Hz after rounding to
master cycles and then nanoseconds. PAL and mode changes follow the same
path. Progress compares elapsed guest time directly to real time across
these changes.
The wall interval ends before redraw preparation. CPU time is the calling
thread's scheduled time during pump work, when the OS supplies it.

- `guest_ns` is executor wall time including runtime work, less nested
  rendering, sound, other RSP work and joins. `sound_ns` uses actual audio
  task headers retained across resumes. `drawing_wait_ns` sums
  `executor_join_ns` (dependency joins) and `deadline_join_ns` (DPC retirement).
  `other_ns` is the remaining wall time. Worker busy time (`worker_busy_ns`)
  covers completed batches since the preceding sample and may overlap any
  stage. It never adds to wall time.
- `rsp` separates paced audio, other audio and non-audio, each with suspended
  and terminal exits. Each bucket counts segments, wall and interpreter
  nanoseconds and new steps. Segment wall time excludes drawing joins inside
  that segment. A resume excludes steps already counted.
  The legacy census uses its broader non-graphics LLE definition.
  Its `vi_present_calls` and `vi_present_ns` now include declined presentation
  attempts. Earlier captures excluded them, so these two counters cannot be
  compared across the change.
- `new_blocks` and `translation_ns` measure new dynamic basic-block admissions.
  Timing begins after both cache lookups miss and excludes decoding and key
  lookup. `native_image_ns` measures native image selection, including hashing
  and mismatch recording, revalidation after copies and searching again
  when a mismatched word changes. Rechecking an unchanged word skips timing.
  `rsp_image_ns` identifies image work already inside RSP segments. Only the
  remaining image time is subtracted when testing whether guest work dominates.
  `pipelines` counts wgpu pipeline creations on all threads since the last
  sample. Only synchronous creation on the pump thread contributes
  `pipeline_ns`. These durations overlap stages.
- `next_start_debt_ns` is the following start's lateness against the scheduled
  deadline before reanchoring. It splits into `carried_lag_ns` from prior
  work or an earlier gap and `next_start_gap_ns` from time spent after both
  the previous finish and the deadline. An immediate start after a slow
  pump has zero gap even when it is far behind schedule. Only a gap greater than this
  row's `budget_ns` sets `next_start_cause` to `between_pumps` and retains
  context around both sides of the delay.
  Normal timer lateness and redraw preparation past the deadline contribute
  to `between_pumps_ns`, so even a healthy session usually has a nonzero
  total. Netplay stalls re-anchor the clock and do not appear in `between_pumps`.
  The last row of each segment has no successor. `wait` describes
  the last positive timed receive before a pump. It records `intended_wait_ns`
  and `wake_reason`. Only a timeout yields `timeout_return_late_ns`, measured
  immediately after receive, before processing commands.
- `present_interval_ns` is the interval between the latest two successful
  window submissions when a new report arrived. `picture_age_ns` measures
  from source pump completion to submission, including preparation and
  mailbox delay. Repeated submissions retain the source time. These are host
  submissions. Actual `display_time` is unknown. Per-row replacement counts
  cover the interval since the previous sample.
- `queued_frames` counts host audio frames. `gap_slots` counts new underrun
  slots since the last sample and `contention_slots` counts the contention
  subset. `gap_cause` distinguishes `underrun`, `contention` and `mixed`. An inconsistent snapshot yields `unknown`.
  This is independent of lateness. A gap does not establish which preceding
  field starved playback. `correction_ppm` gives the last requested output
  frames per million nominal frames, with unity at 1,000,000. Inserted and
  removed time counts the splicer's actual edits separately, rounded down
  to nanoseconds per DMA. The device's `playback_speed` remains unknown
  until output landmarks establish source progression.
- `thermal` is the window thread's roughly once-per-second macOS sample
  (nominal, fair, serious, critical or unknown). `build_running` covers
  discovery or compilation of any game by this process, not only the one being
  played, observed at either pump boundary. Other windows' builds do not show.
  Neither proves causation.

`late_cause` is null at or below budget. A cause must occupy more than half
the wall interval. The first qualifying cause wins in this order.

1. Inconsistent stage totals give `unknown`.
2. `drawing_wait` uses both join classes. With no CPU clock every other
   case is `unknown`.
3. `off_cpu` uses wall minus CPU minus drawing waits and synchronous
   pipeline time. Voluntary blocking and descheduling cannot be
   distinguished by this clock.
4. `first_visit` uses measured block admission, native image checks and
   synchronous pipeline time.
5. `sound` uses all audio segments.
6. `guest` excludes block admission and image checks outside RSP segments. `other` excludes pipeline work.
7. `unknown` covers mixed measurements.

## Validation

Use the synthetic `perf` tests in fn64-shell and fn64-abi. On a quiet Mac run
`scripts/cargo-slot.sh test --release -p fn64-shell perf_cost_three_arms -- --ignored --nocapture`.
The synthetic loop compares equal guest work with recording off, clocks
only and full recording. It also amplifies the clock pair in isolation.

For desktop acceptance alternate `--perf-probe off`, `--perf-probe clock-only`
and the default on identical inputs in one build with native builds idle.
Compare the incremental CPU cost per pump. The pair must cost at most 0.05%
and total cost less than 1%. If clocks exceed their limit, remove the
per-pump clock reads before shipping. Disabling file export leaves their
cost unchanged. Check the distribution of causes separately on the target
workloads. A synthetic timing run alone cannot qualify desktop performance.

## Lab field costs

Source for these host timings is the desktop pump census, RSP segment
dispatcher and wgpu VI scanout in this repository. Build `fn64-shell`
with `--features field-costs` for the lab. All clocks added by this feature
are compiled out of the default build. Keep it out of recorder overhead
comparisons. A native launch needs a native executable built with the same
feature.

Keep the default DPC readback mode. With `deferred-gpu-resident`, a
sound DMA can include a GPU readback. Leave `--perf-probe` unset.
For each comparison run, collect the report and phase breakdowns in
one session. Use the same settings in every arm and a fresh output file
for `--perf-report <FILE>`. Set all seven environment variables together.

```sh
export FN64_PUMP_CENSUS=1 FN64_PUMP_CENSUS_WARMUP=120
export FN64_PUMP_CENSUS_PUMPS=3600 FN64_PUMP_CENSUS_SEQUENCE=3600
export FN64_PHASE_TIMING=1 FN64_TASK_BATCH_PHASE_CENSUS=1
export FN64_SESSION_PHASE_CENSUS=1
```

Match `[pump-seq]` and, when present, `[raw-dpc-seq]` to the lab rows
by scored index. The performance report includes warm-up and retains
only the most recent 512 pumps in `recent`. On exit, each
`[field-cost-v1] ` line contains one JSON object. A positive pump limit
is required. Every scored pump has a zero-based `index`, even when no VI
image or sound task completed. Output is independent of the sequence dump
limit and the recorder rings. This is lab stdout alongside other diagnostic
logs. Only the separate `--perf-report` file is intended for sharing.

- `end_ns` and `deadline_ns` share the census wall origin. Pair the later
  of them with `deadline_cycle` for progress. `pump_ns` and `budget_ns`
  are the completed pump work and live field budget.
- `executor_join_ns` and `deadline_join_ns` cover drawing worker joins
  during execution and at retirement deadlines, including joins outside
  sound. Both include the drawing commit and copyback after the wait.
  Their sum measures the whole join cost. Use the phase breakdowns to
  distinguish commit and copyback from waiting. Both figures are null
  when pump stage timing is off. The executor figure already includes
  `sound.*.join`.
  Subtract each sound join from its enclosing sound total before comparing
  sound with drawing waits.
- `vi` covers emulation-thread VI presentation attempts. `prepare` covers
  subsequent emulation-thread frame preparation. `window` covers the first
  staging and presentation attempt for a fresh payload, attributed by its
  preparing pump even if the report arrives later. It excludes OS redraws
  and the diagnostic heartbeat hash. These intervals can overlap across
  threads. A null group means no observation, including replaced frames
  and reports still pending at shutdown. The bounded final pump exits
  before publishing another frame.
- Within each group, `total` is the enclosing span. Named phases partition
  its time. An absent phase had no calls. `wall_ns` covers all calls.
  `samples` counts calls selected for thread CPU measurement. `cpu_ns` and
  `sampled_wall_ns` cover only those calls, both null for no sample or
  clock failure (`missing_intervals`). CPU is the calling thread alone,
  excluding parallel helper threads. Do not sum window and pump time.
- `cpu_filter` measures the CPU scanout pass. Cache lookup, hit copy,
  cache fill, fresh and repeated gamma dither, coverage packing, staging
  and queue writes are separate. `upload_bytes` counts submitted data
  including uniforms. `gpu_wait` covers explicit blocking poll and map
  waits. `fallback` covers deferred materialization and resident readback
  work outside those waits. `host_fallbacks` counts resident images rejected
  by the presenter. Upload wall measures host submission, not GPU duration.
- `sound` splits paced and other audio by suspended and terminal exit.
  Each segment contributes new `steps` only. About one in sixteen segments
  is selected deterministically before the exit is known. `sampled_steps`
  belongs to those segments. Compare sampled CPU against sampled wall and
  report sample counts per bucket. No extrapolation is performed. `setup`
  includes machine and program setup plus chunk bookkeeping, `execute`
  covers interpreter work outside DMA, and `commit` includes state snapshots,
  write publication and suspension or retirement. `dma` and drawing `join`
  are exclusive child phases. Here the enclosing total includes the join.
  Subtract it before comparing with the recorder's sound wall.

Decide which work dominates using wall time. The one-in-sixteen sound CPU
sample selects the same segments on repeated identical inputs. Repeats
do not improve sample coverage. A short window can miss an exit entirely.
