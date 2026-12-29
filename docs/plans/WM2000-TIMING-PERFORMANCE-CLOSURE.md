# WM2000 timing and performance closure

Status: active execution plan, updated against main `fe3f320c`. This document is the authoritative
resume point for the current WM2000 timing/performance closure. Historical
measurements and implementation narratives remain in
`WM2000-30HZ-OPTIMIZATION-LOOP.md`, `WM2000-COMPUTE-RASTER.md`, and
`perf-method.md`; when they disagree with this document's current frontier,
re-measure rather than carrying a quoted number forward.

## December 6 landings on main

The results below come from the measurements recorded in each commit.

- `2582ca97` makes **Direct (Crisp HD)** the default compose and adds the
  `CVG_X_ALPHA` zero-coverage discard in `triangle_pipeline_fragment.wgsl`.
  At 4×, black-hole pixels fell from 3,647 to 239 on frozen field f164 and
  from 3,391 to 345 on f170. All 16 frozen-field `.ram` and `.writes`
  outputs were byte-identical.
- `2512fc5d` specializes six intro/Brood fragment programs into exact span
  programs and replaces Rayon with a four-worker `USER_INITIATED` band
  pool that the calling thread also drains. `FN64_PARALLEL_RASTER` defaults
  to on and `play-wm2000.sh --package-app` inherits it. On the idle
  intro route (5,400 pumps), peak pump time fell from 60.5 to 24.0 ms and
  audio underruns fell from 351k to zero.
- `4e6a0b28` adds a bounded 2,000-iteration spin before the pool workers
  park. The 4× Crisp HD intro ran at 59.77 Hz, with max start debt down
  from 218.1 to 52.7 ms and audio underruns down from 13,044 to zero.
- `a77b6cf7` adds a presentation sprite filter (Edge Smooth by default in
  the shell) and presenter FXAA (on by default). All 12 frozen-field outputs
  were byte-identical. Warm 1:1 FXAA cost about 0.2–0.3 ms.
- `194c2185` enlarges the F1 settings and F3 HUD text.
- `0e415fa8` clamps upscaled TMEM row overflow and sprite-filter taps at
  texture-rectangle edges, removing the line at the right of PRESS START
  at 4×. The 1× path was unchanged and all 12 frozen-field outputs were
  byte-identical.
- `56d42d09` removes 8× from the shell UI, `--render-scale`, and the F4
  cycle. The 51.7 ms median 8× raster time exceeded the 33.3 ms two-field
  window, so every field fell back to native. A saved `8x` loads as 4×.
  The renderer keeps `PresentationGeometryScale::X8` for offline replay.

The release `.app` still needs the idle and contended verification described
in `2512fc5d`, plus visible-window presentation timing. See [the baseline](../PERF-BASELINE.md)
for the outstanding matched comparison and [CI](../CI.md) for hosted checks.

## December 6 shell emulation thread and audio device recovery

The windowed shell now runs the guest on a dedicated `fn64-emu` thread at
`QOS_CLASS_USER_INITIATED`. Boot, the VI-deadline pump, and the `fn64-abi`
teardown all run there, so every thread-local owner lives and dies on one
thread. The AppKit/winit main thread owns the window, presenter, overlay and
input. `crates/fn64-shell/src/emulation_session.rs` holds the handle: a
ready barrier, a latest-value pad latch, a bounded command channel, and a
latest-wins frame mailbox whose wakeups are coalesced. `fn64-emu` prepares
each field (ABI delivery, frame dump, frame trip, geometry selection). The
window stages and renders it, then returns a present report that carries the
field's record back for present-cache accounting and heartbeats. Headless
capture and `--input-probe` stay single-threaded. `FN64_WM2000_CAPTURE_DIR`
now resolves through the shell knobs: `--wm2000-capture-dir`, then
`fn64.toml`, then the environment.

`fn64-audio` now recovers from a lost cpal output device. The stream error
callback only raises a flag owned by that stream. The emulation thread polls
it on the next sample queue or DMA start and recreates the stream from the
last good config, at most once per 250 ms. A failed attempt stays armed. A
playing stream's start gate carries over, so a DMA queued before the loss
still starts.

Evidence (receipts under `<external-artifacts>/fn64/perf-structural/phase3/`,
locked console, window occluded): the 4,300-pump 4× record matches Phase 2
on `logical_digest=cd4687d3c5189a6a`, 1,521 controller reads, final swap
1980, zero underrun and dropped sample slots, and exits through
`pump-census-window-complete` with "exited cleanly." Forced-interleaving
tests cover pumping through a stalled consumer, teardown ordering before TLS
drop, panic propagation, rate-limited recovery, retry after a failed
attempt, and a retired stream's late error. They passed 10 of 10 consecutive
runs.

Nonclaims: no visible-window run. Both phases recorded zero successful
presents on the locked console, so frame pacing, present latency and
presentation under main-thread stalls are unmeasured on screen. The
`recv_timeout` pacing precision against the VI deadline is unmeasured.
Present-cache hits and misses are now booked when the window reports back,
not inside the pump. An OS redraw re-presents staged content instead of
taking a pending ABI delivery. Heartbeat swap numbers are sampled when the
field is prepared. Census callback boundaries now measure emulation waits,
and the WindowPresent host-phase attribution is gone. Device recovery drops
the old ring and its queued audio and resets the sync probe. AI_LEN's
remaining-byte count restarts with the new ring, which the guest can see
after a device loss. No device-loss recovery has been exercised on real
hardware.

## December 6 Studio mandatory render waits

In the private priority-inheritance prototype, eight counterbalanced 2× runs
passed the 48 Hz enhanced playback gate under release-build load. Inheritance
reduced mandatory wait p99 from 9.5–10.3 ms to 5.85–5.96 ms. Distinct
enhanced throughput also fell, from 51.6–52.8 Hz to 49.0–49.8 Hz. The guest
swap sequences differed and both arms had zero audio loss. The prototype
remains private. Receipts are under
`2026-12-06-rdp-join-donation/` in the verified-runs directory.

The playback grader's `distinct_enhanced_hz` counts successful enhanced
submissions whose native field identity or render scale changed relative
to the preceding counted submission. Two native fields can produce identical
enhanced pixels. Measuring visible motion also requires the spacing of
pixel changes and, for physical display cadence, display timestamps.
In eight loaded matches the different-image queue prevented overwrite of
distinct rasters, but both settings had overlapping estimated unique-image
counts. That estimate used raster identity and can miss compositing changes.
The queue remains private. See the Studio receipt in
`<external-volume>/fn64-geom-ordered/RECEIPT.md`.

The 60-swap heartbeat is too coarse to diagnose imminent ring starvation.
In the callback-timestamped failure (`fn64-offcpu-early/run1`), swap 1560
reported 79.25 ms buffered before the first loss window. By swap 1620 the
ring had recovered to 101.77 ms despite 4,282 missing stereo sample slots.
Minimum heartbeat reserves across the eight passing runs ranged from 71.4
to 85.5 ms. A reserve-triggered scheduling experiment would need ring depth
at each mandatory join and the time to the next audio delivery.

## December 6 Studio 2× texture upload verification

The renderer stores shared texture-memory images in fixed-size GPU pages and
uploads the changed span of each affected page. On a 1,332-field match trace,
1,013 fields issued zero pool writes. Measured pool traffic was 77,050,368
bytes. Rewriting the whole pool at the observed entry counts would have
transferred 1,302,635,520 bytes. Per-draw uploads still transferred
2,333,181,952 bytes.

Fields 118–120 matched the preceding pool implementation on native and
enhanced pixels and guest RDRAM postimages. Both ordinary candidate runs,
both controls, and the write-counting run passed the 4,300-pump 2× gate
with zero audio loss on a host with no sampled builds. Distinct enhanced
rates overlapped across arms. Contended audio loss remains open.
The private receipt is under
`2026-12-05-boot33/presentation-raster-split-2026-12-06/tmem-paged/`
in the verified-runs directory.

## December 5 local performance gate

**Release status.** The MacBook HUD build is `2d665da8…`. The previous
`06f52055…` bundle is retained in the private extensions run's `previous/`.
Two title-neutral changes reduced the boot hitch and preserved the tested
guest state and images. Enhanced playback still has intermittent audio loss.
The timing comparisons below used the signed builds named in each row.
The HUD build passed a Studio window check for a native-to-2× transition
(639×237 to 1278×474) and for returning to the original camera at 2×.
The MacBook signature and runtime hash were verified after installation.

The newer signed WM2000 bundle (runtime `4d7a702a…`, launcher
`d064bc8f…`) is staged separately on the MacBook. Its ordinary launcher
selected inline raw raster on Studio with no environment override. The
4,300-update 4× match passed with a 33.02 ms maximum interval, 14.39 ms
peak start debt and zero audio loss. Studio receipts are under
`worker-state/transition-2475-isolate/candidate-b-inline-bundle/`.
The current playback target is the Mac Studio. Launch
`bundle/WrestleMania 2000.app` inside that receipt directory for the repeat.

For the C++ boot comparison, the two Studio receipts above and in
`short-launch-unset-650/` place the first **guest swap** at pump 41
(702.61 and 703.70 ms respectively). A display timestamp for the first
visible game image requires independent capture. The public C++ title
at `f6839c1d` recompiled the retail ROM on Studio; its native macOS host
build stopped before linking. Cross-engine boot timing remains unmeasured.

For a moving window on Studio, attach with
`xcrun xctrace record --template 'Metal System Trace' --output OUT.trace --time-limit 13s --attach PID`.
Extract its displayed frames with
`python3 tools/summarize_xctrace_display_frames.py --trace OUT.trace --pid PID`.
For a standard replay, start the existing playback grader's `record`
command and attach Instruments to its game subprocess. The recorder
protects the current user's fn64 data directory from writes and records
launch and exit timestamps. Those timestamps bracket the process run;
they do not calibrate individual game updates against display events.
The attached calibration matched Metal presented times within 0.667 µs
for 338 frames. Trace gaps can leave frames unverified; repeated images
can produce separate presents. Calibration used a windowed Metal probe.

The wgpu game presents from a separate command buffer, so it never gets
a direct link. The summarizer then infers the unique same-process chain
root between consecutive present requests. Each inferred frame needs one
matching presented-handler row. The time conversion is documented in the
tool. Ambiguous windows and unknown roots stay unverified. So do shared
blocks, trace loss and the first request.

The conversion matched the probe within 0.5 µs on 315 and 339 rows.
With direct links disabled, both calibration traces kept every status
and timestamp. In the 4× match replay, 730 inferred frames were all
corroborated within 0.3 µs. An earlier private join reported eight
one-vsync disagreements. It paired handlers by row order, and two
handler rows predate the trace. Matching by time removes that offset.

Handlers prove a same-process presentation at that time. They do not
choose which request it belongs to. In calibration run 1, two blocks
assigned to the wrong request still matched handlers. The command-buffer
window makes that choice. Layer identity is unsupported, because display
blocks carry no layer id. Results are attributed per process.

### Boot field 33

In ten matched Studio boots the RDRAM accessor candidate `3ed17478`
reduced this field's median from 19.89 to 15.80 ms (maximum 17.41 ms).
It won every pair. The private comparison is in
`worker-state/boot33-isolate/cand1/boot-pairs-10/comparison.json`.
Both full 4× match runs lost audio with concurrent builds observed.
Peak start debt reached 239.17 and 785.51 ms respectively. Three subsequent
4,300-update Studio matches passed consecutively with zero audio underruns
or dropped slots. Each had zero build observations in 73 samples. Maximum
update gaps were 34.74, 34.02 and 32.75 ms; peak start debt was 19.83,
14.33 and 12.40 ms. Each used the ordinary launcher at 4× widescreen with
the raster override unset. Receipts are in the candidate directory under
`gate-4300-4x-unset-quiet-{1,2,3}/`.

At 2×, the same signed runtime and replay passed once and failed once with
concurrent builds. Both averaged 59.8 Hz. Peak start debt reached 7.1 ms
in the pass and 262.9 ms in the failure. The failure lost 17,804 audio
slots to underrun and dropped 5,030 slots. The first sustained slowdown
began at guest swap 1125. Pump 2315 took 88.9 ms. Phase timing was off,
so the receipts cannot assign that interval to guest execution or a render
wait. For the next Studio capture, enable `FN64_PHASE_TIMING=1` and align
the first debt increase by guest swap. The paired grades are in
`gate-2x.zQXtMf/grade.json` and `gate-4300-2x-contended-pass-1.aux/grade.json`.

The phase-timed 2× follow-up passed with 12.4 ms peak debt and zero audio loss
(`gate-4300-2x-phase-contended-1.aux/grade.json`). Builds appeared in 47 of 73
snapshots. New recorder receipts include a one-second build-tool timeline
with monotonic milliseconds since launcher observation began. A null tool
list marks a failed observation. Presence alone does not measure CPU load.

In the passing 2× timeline capture (`cand1/timeline-2x.mQCHuN/window/runtime.log`),
pump 519 spent 34.08 of its 38.98 ms waiting for the raw render worker.
The worker took 38.59 ms wall and 15.99 ms CPU. In the preceding waiting
pump (517), both worker measurements were 17.37 ms. Pump 520 consequently
started 23.46 ms late. Cargo and Clippy appeared in the surrounding 8–10 s
launcher snapshots. The 22.60 ms off-CPU interval has no scheduler trace
to identify its cause. This occurred well before the match-entry failure.

The follow-up scheduler capture (`cand1/rdp-thread-states-1125/run2/`)
showed ordinary pacing at match entry but failed later. Between swaps 2040
and 2100 the runtime reported 774 underrun slots and zero dropped slots.
At pumps 4172–4176 five consecutive DMEM joins consumed 90.27 ms. The
associated workers totaled 96.48 ms wall and 32.36 ms CPU. Start debt
rose from 31.95 to 79.05 ms by pump 4177. Scheduler tracing had already
ended, and heartbeat granularity leaves the exact underrun pump unknown.

The Studio rolling System Trace helper and receipts are under
`<external-volume>/fn64-retro-capture/`. Replaying the heartbeat trigger
offline flagged all four retained failing full runs. In the validation
match the final counters showed zero audio loss and peak debt was 7.35 ms.
The target exited normally. The earliest retained clock marker preceded
exit by 11.95 s. Offline alignment of this passing run bounded starts and
ends for pumps 3397–4299 to a 245 µs interval using the final exit write,
or 726 µs when that write was withheld. The latter is the relevant test
for an in-match stop. Reanalysis reproduced `offline-alignment/aligned.json`
byte for byte and rejected a one-pump heartbeat shift. The bounds depend
on the observed main-thread waits in this recording. Live triggering and
alignment on a failing match still need verification. Instruments
used about 4.1 GB of internal temporary storage over the 69 s recording.

That alignment had to fit the census origin from a 614 MB syscall export.
On Darwin an armed census now prints one `[pump-census-clock]` line at the
start of its report instead. The line holds a CLOCK_MONOTONIC_RAW bracket
around one `Instant` read and that read's offset from `wall_origin`, so
`origin_raw_lo_ns..origin_raw_hi_ns` places census time 0 on the raw clock.
The bracket is read once when the origin is fixed. A second bracket at report
time checks the rate: `rate_check=DIVERGED` means no single offset holds for
the run, for example across system sleep. Arming adds six clock reads per run
and none per pump. The unarmed path is unchanged. Other platforms print
`NOT EMITTED`. In one 900-pump 2× Studio capture (GameRuntime `f7ee5313…`,
built from the dirty working tree, not cand1), the bracket was 42 ns wide
and the two brackets agreed within [−1, 41] ns over 15.05 s. As a held-out
check, 128 raw-renderer batch finish reads (`[raw-dpc-slow-batch]`, ordinals
297–424, finishing 10.7–14.9 s after the origin) were placed in the pump or gap where
`[raw-dpc-seq]` counted them. On their own they bound the origin to a
2.49 ms interval, and the anchor sits inside it with 0.64 and 1.85 ms to
spare. A one-pump shift of the anchor in either direction violates all 128
rows, while ±100 µs violates none. So this check rules out pump-scale errors
but cannot resolve the anchor's sub-millisecond width. It was not compared
against a System Trace. Receipt: `<external-volume>/fn64-clock-anchor-capture/`.

For the earlier of the two contention failures, a 300-pump capture covers
the first slow audio-task start (pump 155), debt exceeding 100 ms (pump
232), and the first heartbeat reporting an underrun. Across swaps 60–120,
110 pumps running an audio task with or after graphics accounted for
1,149.8 ms of excess pump time versus the per-pump quiet median. Neither
late callbacks nor callback lock failures were recorded. The task-start
path can wait for full worker completion while the XBUS DMA-busy bit is
set. The saved runs lack per-batch phase timing; the pump classification
alone cannot apportion time inside those waits. The analysis and regrade
are under `cand1/underrun-isolate/` in the boot isolation receipts.

When interpreting the five-second prefix, the worker wall timer starts
after the render thread receives a batch and stops before it signals
completion. Time queued before receipt and subsequent host copyback fall
outside this span. The pump census samples completed spans, so a pump's
worker CPU total need not belong to a graphics task submitted in that pump.
Completions during presentation or between pumps fall outside both
snapshots. In the 300-update controlled-load experiment, the per-batch
probe counted 127 batches while the unloaded pump census counted 11.
The census now also reads the cumulative totals between pumps and prints
`[raw-dpc-window]` rows: before the window, inside pumps, between pumps,
after the last pump, and their closure against the final cumulative read.
Two unloaded 300-pump Studio replays (shell sha256 `8c016dd2`) counted
127 of 127 probe batches: 5 and 9 inside pumps, 122 and 118 between.
The recorder verified runtime `8c016dd290a6…` before and after both
captures. Their logs and launch receipts are retained under
`worker-state/worker-window-validation/{r1,r2}/`.
Window worker CPU equalled the probe sum exactly; window wall exceeded
it by 0.23 ms, because the census clock reads bracket the probe's.

Three runs with 18 or 36 synthetic CPU workers and no stack sampler
finished with zero audio underruns. With 18 workers and a 1 ms process
sampler, both runs lost audio after swap 120. That timing differs from
the earlier build-contended failure. The load workers and game inherited
nice 5. Receipts are under `cand1/cpu-load-diff/`.

This field has 10,159 executor turns, no graphics tasks and 10,106 thread-6
resumes. Three installed Studio controls took 45.13, 46.50 and 68.41 ms.
A narrow phase probe attributed 34.64 of 35.17 ms to the executor. The
composite profile correctly refused a verdict without linked resume splits.

The exact difference between 33- and 34-field traces contains 5,048 PI DMA
starts, 5,065 receives, and 4,910 each of queue creation and cache
invalidation. Of the transfers, 4,671 read four bytes from distinct ROM
addresses into one guest buffer using one completion queue. Across three
runs the synchronous measured shim phases took 6.19, 2.04 and 1.99 ms.
The 5,080 checkpoints each charged 250 virtual cycles. Those charges are
fn64 policy. The public Mupen debugger can report ambiguous PI lengths
and uses a dummy controller; original-hardware VI placement remains open.
The earlier deferred-checkpoint experiment below halved crossings without
a reliable speedup. Neither result warrants changing guest timing.

1. **RDRAM writes.** The ABI now returns backed RDRAM writes directly to the
   existing store path. Field 33 had 1,100,216 such device-decoder calls.
   Ten same-binary pairs saved a median 6.24 ms (six wall-time wins).
   Another ten pairs measured a median 115.73 million fewer process
   instructions, 12.42 million fewer process cycles and 4.30 ms less main
   thread CPU time. All ten reduced instructions and cycles. A separate
   private experiment bypassing page bookkeeping won only three of eight
   wall-time pairs. Production retains the bookkeeping.
2. **Overlay lookup.** A stack marker asserted the exact field and exposed
   canonical overlay address lookup in 29/120 samples. Direct iteration
   over active load-base mappings removes the second hash lookup for each
   resident section. Static reload, eviction and relocation tests cover the
   address semantics. Three-second macOS samples after renderer registration
   captured 35–36 marked stacks per launch; some one-second samples missed it.

Each production comparison below used one discarded warmup per bundle and
ten alternating-order pairs in fresh processes, with existing host caches.
The saved time is the median paired difference. Compare the combined build
directly; timings of separate batches cannot be added.

| Machine and comparison | Before median | After median | Paired saving | Faster pairs |
| --- | ---: | ---: | ---: | ---: |
| Studio M5 Max, installed → RDRAM | 63.14 ms | 57.00 ms | 6.99 ms | 8/10 |
| MacBook M5 Pro, installed → RDRAM | 46.64 ms | 44.74 ms | 1.89 ms | 9/10 |
| Studio, RDRAM → RDRAM + overlay | 63.09 ms | 40.66 ms | 15.48 ms | 9/10 |
| Studio, installed → RDRAM + overlay | 59.81 ms | 44.62 ms | 15.88 ms | 9/10 |

Both changes preserved 40 fields of guest work and presentation-input hashes,
10,267 ordered PI rows, eight threads' yield counts, and the entire 8 MiB
RAM snapshot at executor step 19,500. At fight read 1260, swap 1326, both
camera modes' guest and post-VI images matched the installed build byte for
byte at 2× and 4×. These comparisons cover the measured state and pose.

### Enhanced playback frontier

| Machine and build | Outcome |
| --- | --- |
| Studio, RDRAM (`0c7f24d4…`) | Native/2×/4× passed with zero audio loss. Host pumps averaged 59.81–59.82 Hz. Fresh enhanced fields averaged 57.56 Hz at 2× and 31.00 Hz at 4×. |
| MacBook, RDRAM | A visible 2× fight lost 28,904 underrun and 15,000 dropped sample slots. Row 4065 spans 378.19 ms, including 359.89 ms outside the pump, presentation and intended wait. The follow-up occluded windows cannot attribute the cause. |
| Studio, combined (`356994ea…`), 2× | One run fell 1,630.72 ms behind schedule at row 2390 despite a maximum individual interval of 77.79 ms. Rows 2160–2399 took 5.37 s of pump work versus 1.39 s in the RDRAM-only release run. Final losses were 149,422 underrun and 135,506 dropped slots. Subsequent matched phase probes took 1.35/1.42 s with zero audio loss; the repeated complete 2× fight passed. |
| Studio, combined, 4× | Row 4744 spent 145.21 ms in the pump and 1.37 ms presenting. It had 57 executor steps, one graphics task and one audio task. Peak lateness reached 183.26 ms at row 4747, and 11,764 sample slots went empty (122.54 ms). The matched-pose image gate passed. |
| MacBook, combined, reserved display | Native remained visible across all 14 match checkpoints. Row 2893 took 376.19 ms, with 11.87 ms in the pump, 0.47 ms in presentation and 363.85 ms outside both and the intended wait. The audio device ran short by 299.31 ms. The window helper failed to keep the 2× window visible and 4× changed visibility mid-match. Neither enhanced run certifies visible throughput. |

**Current investigation.** Keep the XBUS/DMEM overwrite dependency intact.
In a 5,100-field 4× probe, every one of the 756 fight pumps over 16.72 ms
in rows 3200–5099 waited for a DMEM dependency. Median wait on those fields
was 9.91 ms; the 145 ms outlier did not recur. A separate native control
matched 215 observations by executor-step counts, swap status, two graphics
tasks, one audio task, one DMEM-only wait and one completed raw batch.
Common-population weighted within-group medians were 11.73/18.49 ms of
pump work and 4.42/9.87 ms waiting at native/4×. These are workload
classes, not identical renderer batches. The enhancement and raw workers
can overlap. Target their execution and shared GPU resources before
changing synchronization. Field 2475's transition is a separate event;
its nearby index shifts across runs.

A three-second stack sample during a visible 4× fight collected 1,148
samples on each renderer worker. On the raw worker, 46 samples included
`new_for_fill`. On the geometry worker, 400 included `submit_geometry_checked`
and 42 included `map_and_read_prefix`. These counts include descendants
and the workers run concurrently. The separate MacBook gaps near 360 ms
outside reported work warrant event-loop timing before attributing them to
either renderer.

With a bounded pump sequence, `[wall-callback-seq]` now splits the
outside residual by application callback, wait and framework dispatch.
The gate joins the largest residual to its pump index. In a 4,300-pump
Studio native match all 4,299 splits reconstructed the residual within
the printed 0.00005 ms rounding. The game averaged 59.81 Hz with zero
audio loss and a 53.69 ms maximum start-to-start gap. The largest
residual was 11.42 ms, of which 11.19 ms lay between framework callbacks
after the deadline. The MacBook's earlier ~360 ms residuals preceded the
new probe. AppKit logged a `sendAction:` near each incident, but the
timestamp bounds permit other explanations.
See `event-gap-investigation/{studio-native-grade,accounting}.json`.

Lazily initializing the fill coverage plane reduced median CPU execution
on the captured 29-member fight task from 5.923 to 5.659 ms (five of six
paired wins). Both paths matched the historical ordered writes and full
8 MiB RDRAM postimage. All 29 visual observations lacked exact coverage,
so this fixture establishes guest-write parity only.

The enhanced geometry worker now skips copying depth to host memory.
Depth testing and texture-status validation remain active. On a 1,178-draw
fight field the independent repeat of the 14-pair comparison measured
6.682→6.305 ms at 2× (12/14 faster) and 10.739→9.223 ms at 4× (14/14).
Production worker replay matched output pixels, ordered writes, and full
RDRAM at both densities. In the 7,400-pump Studio 4× window the match
averaged 41.21 distinct enhanced submissions/second. Nevertheless it
lost 240.58 ms of audio. Peak debt was 306.43 ms at pump 1481. Pumps
1438–1480 spent 930.63 of 989.86 ms in the pump; callback accounting
assigns only 15.06 ms to the residual. This incident differs from the
MacBook's large gaps outside the pump. See `geometry-depth-readback/`
for `lead-pairs/summary.json`, `wgpu-worker-1/receipt.json` and
`studio-4x-grade.json`.

A shorter replay with phase timers enabled reached the same pump range
with three more prior swaps. Its 4× run spent 261.39 ms inside those pumps,
and a native run with matching work counts spent 264.11 ms. The 930.63 ms
stall did not recur. Its cause needs a phase trace from an affected run.
See `geometry-depth-readback/early-phases-result.json`.

A separate 7,400-pump diagnostic ended with an occluded window and just
157 successful presentations. It measured a late stall on pumps 6335–6987.
Of 14.99 s elapsed, 14.75 s were inside the pump and 8.77 s were spent
waiting for the raw renderer to release the RSP DMEM dependency. On pumps
6407, 6575 and 6809 each wait accounted for 192–199 ms of 201–208 ms total.
This identifies a slow raw worker in that run. The earlier continuously
visible 4× incident lacks the per-pump dependency trace needed to compare.
See `geometry-depth-readback/full-phase-4x/peak-detail.json`.

In a subsequent 7,400-pump presentation trace, 97 of 8,719 raw batches
took more than 33.33 ms. All 97 blocked the emulation thread on DMEM.
The longest batch took 282.06 ms, with only 10.02 ms of scheduled CPU
time on the raw worker thread and a 278.33 ms join. For 79 DMEM joins
over 33.33 ms, 4.841 of 5.179 seconds of waiting overlapped the recorded
worker execution spans. Only 0.183 s preceded execution and 0.155 s
followed it. The longest join overlapped execution for 276.74 ms. The
split is retained in `late-raw-worker/join-timeline.json`. Rayon row workers
run on other threads. Two five-second stack samples saw the renderer
waiting on Rayon and preparing texture memory, but neither sampled the
longest batch. The full presentation trace requests native frames and
submitted zero enhanced images. Use its per-batch CPU evidence separately
from the ordinary 4× playback gate. See `late-raw-worker/review-batch.json`.

Adjacent triangles that select the same texture-load prefix now reuse its
GPU texture-memory projection. Rasterization still receives one projection
per triangle. On a captured fight field with 542 projections in 85 calls,
counterbalanced runs measured 3.49→0.98 ms and 3.45→0.98 ms for this
step. All 20 measured pairs improved, with two warmup pairs per run.
Each pair compared every projected byte and validity bit. The production
worker's 2× and 4× pixels, ordered writes, and final 8 MiB of game memory
matched the prior output. See `late-raw-worker/prefix-pairs-{0,1}/results.json`
and `late-raw-worker/production-pixels-final/receipt.json`. The first
ordinary 7,400-pump 4× match passed with zero audio loss, 29.24 distinct
enhanced submissions per second and 65.29 ms peak start debt. All 39 match
checkpoints were visible. See `late-raw-worker/candidate-4x/grade.json`.

In the enhanced phase-timing repeat, all 3,885 raw batches observed
completing during pumps had a thread-CPU sample. On pump 5081 the sole completed batch occupied the
worker for 84.14 ms, using 7.37 ms of its thread CPU time. The guest
waited 76.78 ms on DMEM. The 30 single-batch, single-DMEM-wait pumps
with worker time above 33.33 ms used 16.36% of that wall time on the
raw worker thread. A host process sample near the stall recorded Swift
compiler processes using about 11 CPU cores. Those four-second samples
establish competing work; they cannot allocate the worker's wait time
to the compiler. The match missed 148.46 ms of audio and reached
218.93 ms peak start debt. All 38 match checkpoints remained visible.
See `late-raw-worker/enhanced-phase-4x/{grade,worker-summary,host-load}.json`.

The same signed binary and input route tested two switches independently
in visible 7,400-pump 4× windows. With scalar raw rasterization alone,
audio loss was zero and distinct enhanced submissions averaged 27.60/s.
With four shared Rayon threads alone, submissions averaged 50.63/s but
audio lost 31.50 ms; pump 4700 spent 102.13 ms in presentation.
With both switches the three matches delivered 51.83, 47.13 and 23.37
distinct enhanced submissions/s and lost 0, 42.58 and 3,434.31 ms of
audio. Only the first passed. On pump 3692 of the last run the emulation
thread waited 289.18 ms on DMEM while one batch completed with 149.98 ms
worker wall time and 7.13 ms worker CPU. Serial raw rasterization thus
still has a long-wait case. These were sequential runs under varying
host load. The shipping worker defaults retain their prior values.

An isolated composition experiment used the retained native field and
GPU-generated geometry, checking every resulting RGB byte against the
production worker. At 4× the median was 1.68 ms with 18 threads and
4.58 ms with four. At 2× it was 0.73 and 1.71 ms respectively. Both
densities favored 18 threads in all 14 measured pairs. This rules out
a faster isolated compositor as the explanation for the best four-thread
playback run. See `late-raw-worker/detail-pairs.json`,
`scalar-phase-4x/grade.json`, `pool4-phase-4x/grade.json` and the three
`pool4-scalar-4x*/grade.json` receipts in that directory.

A subsequent 7,400-pump 4× playback run on the Studio used scalar raw
rasterization and four Rayon threads. It passed all 39 visibility checkpoints
and delivered 47.06 distinct enhanced submissions per second, with zero
dropped or underrun audio samples. The 17 raw batches above 25 ms spent
99.42% of their combined wall time on the worker CPU. The longest took
29.48 ms wall and 28.84 ms CPU. All 156 libproc samples taken entirely
inside these intervals reported running. The non-CPU stall from pump 3692
of the earlier run did not recur. The receipt is in
`worker-state/scalar-visible/{summary.json,game/grade.json}`.

A separate 16-second Instruments recording aligned 20 slow startup batches
to 32 in-process clock markers. The endpoint uncertainty widths stayed under
53 microseconds. Of their combined 532.22 ms, the raw thread was running
for 512.71 ms, preempted for 15.44 ms and interrupted for 4.08 ms. Of
509 on-CPU timer samples inside those intervals, 385 included the scalar
triangle rasterizer and 181 included texture sampling. The most frequent
leaf was `BoundPreparedTextureSampler::read` (77 samples).

We tested moving the texture-cache miss into a separate function. The
baseline replay binary already inlined the read, while the linked game
had a separate read symbol. The outlined miss introduced a bounds check
in the replay binary. On a 1,168-draw scalar match field, the candidate
was slower in 11 of 16 counterbalanced pairs. Its
median paired cost increased by 0.43 ms in the first eight pairs and
0.34 ms in the second eight. The 4× image, ordered writes and complete
RDRAM postimage matched, including an independent replay of both binaries.
The production sampler retains the original implementation. The measurements
are in `worker-state/texture-analysis/{series-0,series-1,lead-parity}.json`.

After the Instruments recording ended, the lightweight probe caught a
different case. Batch 2446 took 54.67 ms wall and 7.74 ms CPU. Seventeen
of its 22 fully enclosed probes saw the thread waiting, and five saw it
running. Two other batches took 45.28 and 38.61 ms with only running-state
observations. The late waits have no switch-out stack in this capture.
The traced launch lost 6.21 ms of audio and does not pass the playback
gate. See `worker-state/early-system-trace/{aligned,sample-batches,summary}.json`.

A whole-match stack probe subsequently located waits inside the raw worker.
It followed that named thread without suspending it, accepted stacks only
between two waiting observations with matching registers, and joined the
complete probe interval to a logged batch. Across three synthetic controls
it identified 789 sleep or semaphore waits and recorded zero waits during
nine busy intervals. Targeted Time Profiler sampling had missed every
deliberate sleep in its first control, even with waiting-thread recording
enabled. See `worker-state/wait-stack/control-no4fg3qw/verified.json` and
`worker-state/wait-profile/smoke-a.json`.

With shipping raster and thread-pool settings, 29 accepted wait stacks fell
inside five slow batches during the 7,400-pump 4× match. Twenty-one were
in the macOS allocator under `ColorCoverageState::patch_for_byte_range`:
14 in batch 2026 (68.51 ms wall, 11.04 ms CPU) and seven in batch 2035
(42.14 ms wall, 11.29 ms CPU). The other eight showed a Rayon latch while
parallel triangle rows completed. These are stack counts, not durations.
This match missed the playback gate with 879.52 ms peak start debt. In a
separate scalar/four-thread run the probe captured only the idle receiver,
with zero stacks inside the 35 slow batches. That run passed with 52.14
distinct enhanced submissions per second and zero audio loss. The two
receipts are in `worker-state/{default-wait-stack,whole-match-wait-stack}/`.

Sparse checkpoints now own one contiguous snapshot of the coverage cells
named by their ordered writes. On the retained 164-packet field, 158
checkpoints captured 161,896 cells in 9,308 ranges. Constructing those
snapshots took 158 heap allocations instead of 9,308. Total allocation
requests across construction fell by 148,928 bytes and the reallocation
count remained 1,466. An earlier version built a temporary fragment list
that increased requested bytes; the retained version builds the final
patch list directly. In two sets of eight warm pairs, median construction
savings were 0.050 and 0.011 ms. See `worker-state/coverage-refined/summary.json`.

Publication also allocated a full zeroed coverage plane whenever a resident
already existed, then discarded it on reinstating the original plane.
Transferring the resident plane directly eliminated 158 zeroed allocations
of 115,200 bytes each on this field. Median commit time fell from 0.557 to
0.386 ms, with all eight paired comparisons faster. The candidate and
control used identical construction code in this experiment. Both produced
the same ordered guest writes, full memory, 4× image, and raw resident color
and coverage digests at all 161 publication points with a target. The stock
visual transcript declined all 164 exact observations because 161 targets
contained unknown coverage and three had no published target. Raw cell
digests include each unknown sentinel. See `worker-state/coverage-commit/paired.json`.

The combined production-source replay reproduced the original five artifacts.
The local signed game then ran the normal visible playback gate with shipping
worker settings. All three scales failed. Native, 2×, and 4× peak pump gaps
were 113.33, 157.38, and 179.31 ms. Their final audio underrun counters
corresponded to 28.19, 318.52, and 3,302.56 ms. Peak scheduling debt at 4×
was 3,378.88 ms at pump 4457. These sequential runs saw varying host load.
The isolated allocation and commit improvements establish no end-to-end
pacing improvement. See `worker-state/coverage-combined-proof/run-1/receipt.json`
and `worker-state/coverage-final/standard/grade.json`.

With only raw triangle parallelism disabled on that same final binary, a
second 4× match delivered 30.01 distinct enhanced fields/s, with 111.03 ms
maximum pump gap, 461.45 ms peak start debt and 386.13 ms of underrun.
It still failed the gate. The earlier first packed build had 133 of 174
in-batch wait-stack observations inside a Rayon latch. This identifies the
next scheduling experiment; these sequential runs do not justify a new
default. Independent original-versus-final field replays also matched both
2× and 4× images byte for byte. See `worker-state/coverage-final/field-comparison.json`
and `worker-state/coverage-final/scalar-only-4x/grade.json`.
The frozen 164-packet field routed seven of 1,168 triangles through that
parallel path, accounting for 547 of 9,347 rows. All seven were textured
and used the exact coverage buffer. Their first rows were nonzero and their
row counts included a partial eight-row band. An instrumented baseline
retained the same write digest and RDRAM hash. The distribution is in
`worker-state/row-bands/field-164-control/histogram.json`.

The renderer now sends at most eight contiguous rows to each scalar raster
call. On the 164-packet field this grouped the seven parallel draws into
73 bands. In two counterbalanced sets of six warm comparisons, the seven
draws together saved a median 0.45 and 0.54 ms versus one row per call.
Against one-row calls using the same presliced buffers, the bands saved
0.53 and 0.36 ms. Whole-field execution improved in four of six and five
of six pairs, with median gains of 0.24 and 0.27 ms. The 29-packet replay
has the same eligible geometry counts and offers limited additional coverage.
Both replays preserved ordered guest writes, RDRAM and resident coverage.
The 164-packet field also reproduced the previous 2× and 4× images byte
for byte. The separate 220-row test without a coverage buffer matched the
scalar oracle across ten independent processes, including its final
four-row band. See `worker-state/row-bands/experiment/verified-summary.json`,
`worker-state/row-bands/experiment/no-coverage/verified.json` and
`worker-state/row-bands/signed/images.json`.

The signed eight-row build completed the 7,400-pump visible 4× match
at 29.92 distinct enhanced fields/s. The pacing and audio gates failed.
The longest pump gap was 398.72 ms, peak start debt was 2,104.91 ms, and
the final callback reported 293,082 empty and 147,062 dropped sample
slots. The empty slots correspond to 3,052.94 ms at 48 kHz stereo.
This was a single run with changing host load. Live pacing remains open. See
`worker-state/row-bands/signed/standard-4x/grade.json`.

A separate 5,500-pump run bracketed dispatch on the original one-row
renderer with the same raw clock as the worker trace. All 13 logged
dispatches above 3 ms fell inside three slow raw batches on the same
thread. Across their 127.70 ms, 26.57 ms elapsed before the first row
entered, 2.50 ms from first entry through last row completion and 98.62 ms
from last completion until the caller returned. Of the fourteen thread-state
observations wholly within that final interval, ten found the caller waiting
and four found it running. The three batches all had 36 members. Another 33 slow batches
fell outside the requested observation window. This localizes the longest
interval on this trace to the return from the parallel iterator. Its
underlying scheduler cause remains open. The shorter diagnostic run
passed its own playback gate. The signed 7,400-pump test above remains
the release check. Measurements are in
`worker-state/row-wait-baseline-live/row-wait-summary.json` and
`worker-state/row-wait-baseline-live/phase-state-counts.json`.

### Raster worker return latency

Two 7,400-pump 4× diagnostic matches used the same input schedule, a 3 ms
draw threshold and a 25 ms parent-batch threshold. The eight-row observer
reproduced the one-row control's complete retained 4× image, RDRAM,
ordered writes and resident coverage. The table includes only draws
wholly inside a recorded batch on the same raw worker.

| Schedule | Joined slow draws | Before first callback | First entry to last completion | Last completion to caller return |
| --- | ---: | ---: | ---: | ---: |
| One row | 43 | 125.08 ms | 7.75 ms | 322.97 ms |
| Eight rows | 91 | 234.87 ms | 27.03 ms | 681.91 ms |

Returning to the caller accounted for 71% and 72% of the respective
totals. Both recorders reached their 128-record limits on each run.
The different populations and varying host load preclude inferring a
speedup from these totals. Both matches failed pacing and audio. See
`worker-state/dispatch-tail/{one-row,eight-row}/phases.json` and their
`game/grade.json` receipts.

A same-binary frozen replay tested entering the global Rayon pool once
per task batch. It moved execution onto a pool worker and returned before
guest publication. The three batches contained seven, zero and zero
parallel draws respectively. Across two counterbalanced sets of six
pairs, the seven draws saved 0.104 and 0.090 ms median. Total batch
execution, including the handoff, took 0.345 and 0.051 ms longer.
All five field artifacts matched. Whole-batch pool entry was rejected.
See `worker-state/row-batch-entry/verified.json`.

A second same-binary experiment kept the raw caller on its original thread
and gave only the raster iterator a dedicated 18-thread Rayon pool. The
control used the existing 18-thread global pool. The proof checked worker
identity inside each callback, including the separate no-coverage path.
Both pool modes reproduced all five field artifacts. The 7,400-pump
matches delayed the raw-batch recorder by 65 seconds and neither
recorder reached its cap. On the dedicated pool, 47 joined slow draws
spent 440.29 of 623.26 ms after the last band completed. On the shared
pool, 12 joined slow draws spent 123.66 of 153.93 ms there. The return
delay therefore occurs even when composition uses a separate pool.
Both matches failed the unchanged playback gate. Dedicated and shared
pools had 198.28 and 132.07 ms worst pump gaps and 316.40 and 132.63 ms
equivalent audio underruns. Host load varied between launches. Pool
isolation remains a private experiment.

All 89 dispatches above 3 ms in the two late-match windows covered
4,260–6,310 declared pixels. The earlier eight-row run also captured nine
slow dispatches at or above 8,192 pixels. See
`worker-state/dispatch-tail/{exclusive-late,shared-late}/result.json` and
`worker-state/dispatch-tail/sizes.json`.

Raising the private parallel cutoff from 4,096 to 8,192 pixels put the
switchable draws on the calling thread. On the 164-packet field, median
time saved across its seven switchable draws was 4.52 and 0.22 ms in two
six-pair series. On a different 170-packet field, six switched and the
median savings were 3.20 and 1.34 ms. The second series on that field
took 0.71 ms longer overall. Under the two cutoffs, ordered writes,
RDRAM, resident coverage and the complete 4× images matched on both
fields. The older `late-geometry-ow0uk13g/fixed4.ppm` has different pixels
from both current arms, with matching original writes and RAM. Its visual
difference remains unattributed.

A third command window exercised seven switchable draws and four that
stayed parallel at both cutoffs, up to 19,024 pixels. Its ordered writes
and full memory matched between arms. This window used an earlier RAM
snapshot from the same capture and has no recorded display image.
Forty independent test processes also checked the parallel color and
coverage paths against the scalar oracle, including a 9,253-pixel draw
with a three-row tail. See `worker-state/raw-cutoff/verified-summary.json`
and `worker-state/raw-cutoff-proof/verified.json`.

In two standard 7,400-pump matches on the same signed binary, both
cutoffs failed the playback gate. At 8,192 pixels, 4× delivered 33.09
distinct enhanced fields/s, accumulated 1,619 ms peak start debt and
2,856 ms of audio underrun. At 4,096 pixels it delivered 30.58 fields/s
with 19,598 ms peak debt and 22,786 ms of underrun. The host load varied
between these sequential runs; this pair provides no reliable estimate
of a cutoff's effect on audio. The current gate reports the pump and
time breakdown for the longest host interval separately from the pump
with the worst accumulated debt. At 8,192 pixels the worst interval
was pump 1243 (543.56 ms, including 542.86 ms in the pump). At 4,096
it was pump 1067 (424.68 ms, including 422.86 ms in the pump).
The largest increments in audio underruns occurred between guest swaps
540–600 (1,179 ms) and 480–540 (5,601 ms), respectively. Those early
windows provide a shorter profiling target.
See `worker-state/dispatch-tail/standard-{8192,4096}/grade-with-longest-interval.json`.

The 4,300-pump follow-up at 8,192 pixels enabled phase timing. Pump 973
took 768.56 ms and waited 763.71 ms for the raw renderer's DMEM dependency.
One 34-member batch completed. Its worker span lasted 766.81 ms and used
14.13 ms of CPU on the calling worker. The independently bracketed raw
record (ordinal 464) had the same CPU count. The external state sampler
captured six observations inside it, all reported running or runnable.
The largest possible unsampled gap was 440.62 ms. The cause of the
remaining wall time is unresolved. The run reached controller read 1390.
See `worker-state/dispatch-tail/early-8192/early-and-full-peaks.json` and
`worker-state/dispatch-tail/early-8192/summary.json`.

A six-second Instruments scheduler trace aligned 13 complete worker batches
to the host clock. These took 25–32 ms each. Across them the worker spent
343.4 ms running, 25.2 ms preempted and 5.4 ms blocked. The capture missed
the long stall. Its state proportions apply only to those 13 batches.
See `worker-state/dispatch-tail/system-short-8192/aligned.json`.

The blocking dependency itself is visible in the implementation.
`rspboot_waits_for_live_dmem_dpc` tests the XBUS and DMA-busy bits while a
batch is pending. The worker already owns the captured command words at
handoff. The default path keeps DMA busy until rasterization and guest
copyback finish. The private early-idle experiment clears DMA busy at
handoff while CURRENT still points to the start of the active member.
The final commit advances CURRENT. FullSync is scheduled at the emulated
instant when the completed batch is joined. Any change to this fence needs
separate checks of fetch registers, FullSync timing and guest write ordering.
The RSP Programmer’s Guide describes command DMA advancing CURRENT by eight
bytes per transfer until it reaches END. [RDP command buffer operation](https://ultra64.ca/files/documentation/silicon-graphics/SGI_Nintendo_64_RSP_Programmers_Guide.pdf#page=100).
See `crates/fn64-abi/src/task_dispatch/rsp_commit/task_batch.rs`,
`crates/fn64-abi/src/task_dispatch/lifecycle.rs` and
`crates/fn64-runtime/src/device/fabric.rs`.

An alternating four-run scout used one signed 4× binary, the same route
and 4,300 pumps. The default fence recorded 1,640 and 1,584 DMEM waits
and reached controller reads 1,562 and 1,576. Early DMA idle eliminated
those waits but reached only reads 1,378 and 1,376, missing the required
match checkpoint at 1,500 twice. All four runs had zero audio underruns.
Worst pump intervals were 52.5–56.5 ms. Neither arm reproduced the older
769 ms stall under this host load. Each cross-arm pair first differed
at sampled display swap 600. The two controls also differed at one later
sample (1140). These are presented-image heartbeats, not hashes of the
buffer submitted by the game. Keep early idle experimental. See
`worker-state/fetch-fence/scout.json`. New playback receipts record
`FN64_EXPERIMENT_EARLY_DMA_IDLE` alongside the other worker settings.

A second signed build observed actual guest events in default/early/default
order. It retained every submitted VI buffer's 480×237 RGBA16 byte-range
hash at `osViSwapBuffer`, independent of display scaling, and recorded
scheduled and serviced guest DP completion cycles. Against **both** controls
early release first changed FullSync number 131 from guest cycle 481,161,404
to 484,607,822. Submitted pixels first changed at swap 487, at the same
address, dimensions and pixel type. In each cross-arm pair, 200 of the first
1,629 submitted images differed. The two controls themselves first differed
at FullSync 271 and submitted swap 1,111 (51/2,107 common image hashes
differed). This establishes repeat variation in guest-visible playback with
identical executable bytes, independently of the early-release regression.
No CPU MMIO read of DP STATUS/CURRENT was observed. The separately observed
RSP status reads returned DMA_BUSY clear in all three runs. Six DP completions
per run were outside the raw schedule hook. The probe measures the submitted
range at the call, not a later scanout or every guest memory writer. Keep the
two-control comparison as a correctness gate for future timing work. The
different-model review and frozen command replay cannot establish a
silicon-correct deadline. See `worker-state/fetch-fence/guest-evidence.json`
and `docs/RDP-SILICON-VECTORS.md`.

The ROM-free `xbus_fetch_fence` tests hold the render worker on a channel.
Overwriting both fetched command lists and the texture source leaves the
two-member fixture's published TMEM identical. The experimental early-idle
path now advances CURRENT to END when it clears DMA_BUSY. In both modes,
moving the join 40,000 guest cycles later also moves the DP completion
deadline 40,000 cycles later. A deterministic deadline independent of the
host join remains necessary before enabling early idle.

A fourth test covers guest CPU halfword stores into the batch's color image
while the worker is held. They go through the generated-C store hook. The
fixture fills a partial rectangle (x 4–11, y 2–4) over a poisoned 16×8
RGBA16 target. Both modes produce the same image before and after the join.
Before the join the guest reads only its own stores. After the join, stores
outside the rectangle survive. That includes pixels adjacent to all four
edges and the outside half of a store run that straddles the left edge.
Every rectangle pixel carries the fill: the straddling run's inside half
and a store over exactly one declared row. CMD_BUSY stays set and DP is not
pending when copyback lands. A store made after the join wins. Disabling
the threaded copyback fails the test. No stale copyback touches bytes
outside the declared ranges, so no defect was found. The *RDP Command
Summary* “Sync Full” (p. 41) orders RDP writes only before the DP
interrupt. It sets no order between an RDP write and an earlier overlapping
CPU store. fn64 retires the RDP write at the join, so the RDP wins. On
hardware the RDP would write at a raster time that fn64 does not model. A
racing store between that time and the join would win on hardware but
loses here. Early idle lengthens that window because the RSP no longer
waits for the join. Closing it needs the same join-independent retirement
deadline.

Two shorter default runs (1,300 pumps each) located a branch that changes
guest time. For raw batch 37 both runs admitted the same six command streams,
1,315 ordered guest reads and 13,874,752 logical read bytes at guest cycle
173,959,826. The command and read digests, all preceding recorded events
and the pending VI deadline matched. At cycle 175,008,726 the
`recv_timeout` in `ThreadedRenderBackend::poll_raw_dpc_task_batch_bounded`
returned ready in one run and timed out in the other. Ready published
the DP interrupt at 175,008,727. Timeout published it at 175,517,175
after the DMEM join. A third run forced exactly this poll to defer before
consuming its result. It reproduced the later interrupt and the timeout
control's guest DP completion sequence through ordinal 112. The first
submitted framebuffer difference between the natural controls was swap
181. The forced run matched the timeout control's submitted hashes through
swap 548. Subsequent independent polls limit attribution of any one pixel
difference. Input hashing changes the host workload, so these ordinals
locate a timing mechanism, not its frequency in an ordinary build. The
one-shot intervention does not reveal whether the skipped worker was ready.
See `worker-state/join-frontier/control-a_control-b.json` and
`worker-state/join-frontier/control-b_deferred-37.json`.

A private diagnostic replay then checked whether the poll decisions alone
were sufficient to reproduce each observed history. It validated each
admission, input digest, poll cycle, VI deadline, join and commit against
the selected 240-batch recording. At a recorded Ready it waited for the
real worker result; at a recorded Timeout it left the result pending.
The game clock, interrupts and framebuffer contents came from normal
execution. Two fresh runs per recording reproduced every recorded guest
event: 240 schedules, 240 DP interrupts, and 240 submitted buffers with
their per-swap RSP read observations. The two original recordings shared
their final interrupt time and framebuffer hash despite differing at 44
intermediate interrupt times and one intermediate framebuffer. Comparing
only the final checkpoint would have accepted both. This is a repeatable
workload for regression tests; neither recording establishes the hardware
timing policy. Raw elapsed times include the input hashing and any forced
worker waits. See `worker-state/join-replay/verified.json`.

After the GPU raster and enhanced-geometry differential, two 4,300-pump
GPU windows still had a DMEM join inside their longest interval. The first
wait was 108.37 ms of a 115.91 ms interval. The second was 44.34 ms of
74.68 ms. A separate 2,550-pump Studio run profiled the same signed app
while reproducing the 240-batch guest prefix. The 40 ms slow-batch probe
captured 12 batches. Every batch included at least one observed waiting
state on the RDP worker. Of the 206 thread-state samples bracketed inside
those batches, 128 observed waiting and 78 observed running or runnable.
Batch 864 was the longest at 64.09 ms wall and 15.27 ms worker CPU, with
17 waiting observations among 22 samples.

A two-second stack sample of this worker also found wait stacks in both
the Metal device (11 samples) and the Rayon raster latch (8). Its largest
single wait, 168 samples, was the worker waiting for a new command. That
idle wait provides no evidence of an in-flight bottleneck. The aggregate
stack counts do not identify the wait primitive for batch 864 or the
earlier 115.91 ms interval. See
`worker-state/coverage-final/{longest-joins,worker-states}.json` and
`worker-state/coverage-final/rdp-stack.txt`.

A subsequent 4× Studio match used the validated wait-stack observer on
the same signed binary. Its largest DMEM wait was 136.23 ms at pump
2809. That pump recorded one worker completion with 7,394,834 ns of
thread CPU, matching batch 2709 (139.86 ms wall). Two stable stacks
inside that batch identified the Rayon latch in raw triangle rasterization.
Across nine batches above 40 ms, 14 observations showed that latch and
one showed Metal; the counts measure observations, not time spent waiting.
The longest host interval occurred separately at pump 3964, with 440.38 ms
in presentation. The host also had active simulator and model workloads.

Keeping GPU compute enabled and selecting scalar triangle rows on the
same binary left a 61.84 ms DMEM wait and 178.40 ms of missing audio.
The parallel run missed 861.69 ms of audio. Both reproduced the 822
recorded decisions and 720 guest events through batch 240, and both
failed the 4,300-pump playback gate. Wall-time differences between these
two launches do not establish a tuning gain. The signed runtime reported
a 4,096-pixel cutoff even though its inherited study settings requested
8,192. The older private cutoff experiments used a different executable.
See `worker-state/join-replay/{same-batch-gpu-b,same-batch-serial-gpu-b}/`
for the signed runtime identities, logs, joined stacks and grades.

A private timing build then measured elapsed time inside the triangle
row dispatch and the triangle pipeline's indexed and readback polls.
Pump 3322 had the longest host interval (79.83 ms) and largest DMEM
wait (68.77 ms). Its one worker completion shared the exact CPU duration
of batch 3486. Six row dispatches occupied 63.26 ms of that batch's
71.40 ms wall time; it issued neither kind of triangle-pipeline poll.
This measures time inside the row dispatch, including work on its peers.
With scalar rows the same build had no measured batch over 40 ms after
warmup. It still lost 248 audio sample slots (2.58 ms). Both runs
reproduced the first 240 batches. See
`worker-state/join-replay/{phase-parallel-gpu-b,phase-serial-gpu-b}/{phases,grade}.json`.

A private scheduling experiment split an eligible triangle's scanlines
between the calling render thread and one Rayon job. The existing path
submits eight-row bands. On two captured match fields (164 and 170
packets), both paths produced identical ordered guest writes, post-task
RDRAM, visual transcripts and complete 4× images. In six alternating
pairs per field, with four warmups and ten measured field replays per
process, the median paired savings in full task time were 0.71 ms and
0.99 ms. Five of six pairs improved on each field. The experiment changes
both caller participation and partition size. See
`worker-state/caller-row-scout/scout.json`.

Four 4,300-pump 4× matches on one signed binary reproduced the recorded
240-batch prefix. In candidate/control/control/candidate order, peak
pump gaps were 174.03, 53.51, 93.93 and 97.11 ms; underruns were
282.38, 129.90, 185.23 and 151.48 ms. All four exceeded the 100 ms
start-debt budget and lost audio. The candidate remains private.
In the first candidate match, a 129-member batch took 152.44 ms wall
and 6.72 ms worker CPU with zero parallel raw-triangle row dispatches
and zero measured triangle-pipeline polls. The second control provides
a contrasting 36-member batch in which six row dispatches took 77.17
of 85.28 ms. A single explanation for both tails would contradict the
scoped measurements. Host workloads varied across the launches. See
`worker-state/caller-row-scout/live.json` and the per-window host snapshots.

With per-member timing and wait-stack sampling enabled, another match
captured a second slow 129-member batch (3247). All 129 members followed
the CPU path. Their summed stage time was 76.79 ms of the batch's
77.22 ms wall time. Member 125668, six raw triangle draws with
`fcffb3ff/ff64fe7f/0008acff/00504240`, occupied 36.05 ms. The worker
used 6.28 ms of thread CPU across the whole batch. The stack observer
captured no stable waiting stack within this batch, so the primitive or
scheduling delay behind the 36.05 ms remains open. In other slow batches
of this launch the caller-participation experiment still waited on the
Rayon scope's completion latch. Two color and physical-coverage regression
tests passed ten fresh processes each on the private candidate, including
an odd 19-row triangle starting at guest row 3. See
`worker-state/join-replay/caller-on-residual/{runtime.log,joined.json,phases.json}`
and `worker-state/caller-row-scout/unit/`.

Two Studio System Trace captures measured the scheduling of these CPU
members. The private probe brackets CPU-path member execution and geometry
preparation with the raw monotonic clock and the calling thread's CPU
clock, ending before sparse checkpointing and publication. Five members
crossed 1 ms in the first capture. Instruments measured 1.15–3.65 ms of
preemption in those intervals. None had the six-draw program of member
125668, so this capture leaves its original 36.05 ms delay unattributed.

A second probe recorded member index 1 whenever it returned six draws in
a 129-member batch. All 537 observations with the target program had a
median elapsed time of 0.095 ms, a median thread CPU time of 0.094 ms,
and a maximum elapsed time of 0.292 ms. The trace fully resolved 154
target observations. The same trace captured two slow 36-member batches.
Of batch 3330's 103.70 ms, the worker ran for 18.68 ms, was runnable
for 40.83 ms, preempted for 33.09 ms, blocked for 11.06 ms and
interrupted for 0.04 ms. Its independent thread CPU clock measured
18.72 ms. In batch 3348 the runnable and preempted states accounted
for 53.18 of 67.66 ms. Both observations require a complete thread
timeline across calibrated endpoint bounds. A third batch was excluded
because 57.52 ms of its timeline were missing. The trace does not identify
which process delayed the renderer. See
`worker-state/cpu-member-scheduling/members.json` and
`worker-state/cpu-member-all-six/{members,batch-scheduling}.json`.

Four serial 4× studio matches then changed only the requested QoS of
the raw render thread, in default/initiated/initiated/default order.
Every window reproduced the 822 decisions and 720 guest events in its
240-batch prefix. Independent sampling showed modal running priorities
of 31/31 in both default runs and 37/37 in both initiated runs.
Each setting passed the existing playback gate once and failed it once.
In run order the worst pump gaps were 71.70, 201.61, 53.62 and 53.37 ms;
missing audio was 141.63, 112.21, 0 and 0 ms. The higher priority did
not yield a repeatable playback improvement. Keep the default. All
measurements of the six-draw shape came after the replay prefix. This is
a comparison of the same controller route and observed draw class, not
an identical sequence of timed match draws. See
`worker-state/cpu-member-all-six/qos.json`.

The Instruments process-scoped thread-state table also identifies the
thread that preempted the raw worker on some transitions. A streaming
reader recovered all 121 expected scheduler rows across the two calibrated
batches. In batch 3348, 66 of 92 preemptions named a `clippy-driver`
process; one named `cargo`. Batch 3330 instead had four transitions
attributed to GameRuntime, eight to other processes and four without a
named preemptor. These are transition counts. A thread named at switch-out
need not run for the rest of the interval. The original trace sufficed,
without a new game recording. See
`worker-state/cpu-member-all-six/occupancy-review/batch-actors.json`.

The installed Studio app then ran three consecutive 4,300-pump 4× match
windows with its ordinary renderer settings. The first two passed with
zero missing or dropped audio slots. The third reached match read 1549
but lost 946.46 ms of audio and dropped 76,824 slots. Peak start debt
was 1,015.93 ms at pump 760; the longest interval was 114.45 ms at
pump 745, including 112.25 ms in the game pump and 1.57 ms in presentation.
No build process appeared in 126 samples of this failed window, while
40 of 127 samples of the first passing window observed build processes.
Dependencies inside the installed app's long pump remain unresolved.
A separate 1,250-pump profile did not reproduce it (36.79 ms worst
interval); the installed binary supplied no per-pump worker CPU/join
breakdown. Resume with the installed build's pump-745 workload and the
first audio loss between swaps 240 and 300. Private receipts and the
binary identity are in `worker-state/cpu-member-all-six/installed-4x*`
and `worker-state/cpu-member-all-six/installed-early-profile/`.
The signed app from the failed run is preserved beside those receipts in
`worker-state/cpu-member-all-six/installed-app-recovery/`. Its
`identity.json` records the runtime SHA-256 and the failed capture.

Follow-up analysis of the existing `installed-4x*` and `installed-early-profile`
logs plus scoped 1,050-pump phase/task-batch captures on the same installed
binary (`06f52055ee67...`) localized both the swap 240–300 audio loss and the
pump 700–760 tail. Guest cadence and audio output were deterministic across
all runs through pump 760. In `installed-4x-third`, debt was 0.4 ms at swap
280 (pump 605, ~74.1 ms audio ring cushion) and jumped across pumps 611–614
(80.87 and 107.40 ms pumps -> 164.8 ms debt), draining the ring between swaps
280 and 300 (`non_contention=90,860`, `contention=0`, `late_callbacks=0`).
When debt exceeded ~10 ms, skipping the ~11 ms post-even-pump sleep forced
every subsequent odd pump into synchronous `DmemDependency` waits on 13–16 ms
31-member CPU batches (including pump 745, which takes 3.3–4.9 ms when debt is
zero), climbing to 1,015.93 ms debt at pump 760 (`1015.9 - 74.1 = 941.8 ms` vs
946.46 ms underrun); debt recovery at 63–79 Hz (`reanchors=0`) then overflowed
the ~240 ms ring (76,824 dropped slots). On a quiet host (`installed-1050-quiet-control`),
pumps 607–617, 705–720, and 987–997 still run 59-member 100%-CPU batches
(27.7–37.8 ms each, `comp=0.00 ms`), pushing debt to 67.23 ms at pump 998.
Under live non-build host contention invisible to `--observe-build-contention`
(`python` at 1,307% CPU and `bfs` at 412% CPU with `0/18` build samples in
`installed-1050-baseline-monitored`), `vi_scanout`'s `scanout_pool().install`
parked the UI-priority main thread on 3 Default-QoS workers and stalled
`vi_present_ns` up to 43.61–47.13 ms (111 pumps > 3 ms in 1,050 pumps), while
single-threaded main-thread `probe_ns` stayed <= 0.43 ms and
`FN64_PARALLEL_VI_DITHER=0` stayed <= 4.70 ms (`p99=2.86 ms`). Optimizing
`restore_dither_row_typed` and `resample_bilinear_restored_row_stream`
(`crates/fn64-render/src/vi_public_filters.rs`, `crates/fn64-render-wgpu/src/vi_scanout.rs`)
and defaulting `FN64_PARALLEL_VI_DITHER` to inline reduced 480×240→479×237
inline row-stream median time from 1,974.5 µs to 649.1 µs (faster than the
prior 937.1 µs `scanout_pool` baseline) while remaining bit-identical across
all 14,400 extent cases (10/10 clean `vi_scanout` test runs). On a private
signed candidate bundle (`71b6709e57bd...`), 1,050-pump 4× playback matched
8/8 swap heartbeats against `installed-1050-quiet-control` and held
`vi_present_ms` to 1.252 ms median / 1.442 ms max (0 > 3 ms under 10/19 build
and 579% host CPU load); across 4,300 pumps under 73/73 `cargo`+`rustc`
saturation, `vi_present_ms` stayed 1.245 ms median / 2.403 ms max (0 > 3 ms
over 3,096 presentations). The remaining 4,300-pump failure frontier under
heavy build/host contention is `DmemDependency` waits on the Default-QoS
raw-DPC worker (e.g., 201.00 ms wait / 196.38 ms worker wall / 7.55 ms worker
CPU at pump 2619) plus the 31–38 ms 59-member CPU batches at pumps 607–617,
705–720, and 987–997. At pump 2619 the 188.83 ms difference between worker
wall time and its own thread CPU time has no scheduler-state breakdown in
this capture. Rayon threads accrue CPU separately. See
`worker-state/installed-745-localize/`.

A later System Trace on the same signed candidate closed four combat batches
under build contention (72 of 73 host samples). Across batches 3081, 3105
and 3132 the raw worker blocked for 73.42 ms on Rayon raster completion.
For 56 ms of that wait no Rayon worker ran and the only ready Rayon workers
had yielded to Darwin background priority. Batch 3079 instead spent 38.22 ms
preempted with no latch wait. These intervals are separate from pump 2619
and from the earlier audio loss. The calibrated timelines and waker chains
are in `worker-state/raw-dpc-wall-attribution/`.

On candidate `71b6709e`, four 4× match replays alternated parallel and
inline raw raster in ABBA order. Both inline runs passed with zero audio
loss. One parallel run passed and the other lost 20 ms. Maximum combat
DMEM waits were 7.36 and 8.94 ms inline, versus 20.20 and 23.47 ms parallel.
Host load varied. All four agreed at the 14 sampled framebuffer checkpoints
from swap 1260 through 2040; earlier transition hashes varied even between
repeats of the same mode. See `worker-state/scalar-raster-71b6709e/`.

In the early 59-member scalar raw-raster batches (pumps 607–617, 705–720,
and 987–997), `early-system-trace/sample-batches.json` attributed 385/509
on-CPU samples (75.6%) to `raster_triangle_scalar`, including 143/509
(28.1%) in `blend_fragment`, `combine_one_texel`,
`blend_and_write_pixel_with_coverage`, and `coverage_result`. A 1,050-pump
`FN64_DRAW_CENSUS=1` run on `71b6709e` showed 100% of the first 50,000
draws (58.85M pixels, 3,416 ms) used one-cycle
`combine=0xfc5196a3/0x112cfe7f` (`RGB=(Env-Texel0)*Prim+Texel0`,
`A=Texel0*Prim`, no `Shade` read) with RGBA16 source-over Noise-dither
modes `0x0008acef/0x005041c8` (`CLR_ON_CVG` + `CVG_DST_WRAP`) and
`0x0008acef/0x00504240` (`CVG_DST_FULL`). Adding an exact closed integer
program (`EnvTexelLerpSourceOverRgba16Program`, gated by
`FN64_EXACT_FRAGMENT_PROGRAMS`) and skipping dead per-pixel shade
interpolation in `crates/fn64-render-wgpu/src/targets/raw_triangle.rs`
preserved byte-identical postimage, ordered writes, and visual transcript
on the frozen 19-member control replay (60 `0x005041c8` triangles) and
byte-identical RDRAM, ordered writes, and 4× image on the frozen 164-packet
field. In ten counterbalanced scalar release pairs on the frozen control
replay, `execute` p50 fell from 15.944 to 12.986 ms (median paired saving
2.937 ms, 18.4%, 10/10 wins; triangle census dropped from 48.18 to
30.24 ns/pixel). On a private signed candidate (`03679ea7…`) with
`FN64_PARALLEL_RASTER=0`, four 1,050-pump ABBA runs (`exact=0` vs `1`,
8/8 identical swap heartbeats) cut 607–617 six-batch CPU from
168.41/167.66 to 105.99/105.29 ms (DMEM wait 134.28/124.25 to
28.52/22.37 ms), 987–997 six-batch CPU from 147.93/148.41 to
93.76/94.50 ms (wait 105.45/76.80 to 15.41/10.53 ms), and 1,050-pump peak
start debt from 34.62/26.76 ms (pump 618) to 3.19/5.77 ms. A 4,300-pump
4× scalar playback check on `03679ea7…` (`0/73` build contention) passed
all budgets: 59.81 Hz host pump, 50.97 ms max gap, 36.31 ms max start debt
(at transition pump 2476), 12.97 ms largest DMEM wait (pump 1247), zero
underrun/dropped audio slots, 30.66 distinct enhanced fields/s, 14/14
visible match checkpoints matching `71b6709e`'s scalar `rgba_hash` values.
Texture sampling (`BoundPreparedTextureSampler`, 181/509 prior samples)
and parallel-mode Rayon tail latency remain untouched; this does not
certify parallel-raster pacing under build contention. See
`worker-state/early-59m-opt/`.

The loading transition after cumulative swap 1207 recurred in all 59
saved runs examined. Align by swap count because the pump index varies.
System Trace measured 51.71 ms running in a 51.92 ms interval. The
double-precision COP1 fast paths and RDRAM store changes in candidate
`4d7a702a` reduced the mean transition interval from 52.42 to 30.00 ms
in a four-run ABBA comparison. The full Studio 4× scalar run passed with
a 33.01 ms maximum interval (pump 33), 16.75 ms peak start debt, zero
audio loss and 14 matching staged-image hashes. None of 73 host samples
observed a build. The timing series and full-match grade are under
`worker-state/transition-2475-isolate/`. The release FPU oracle initially
missed the interpreter library in Cargo's per-unit build directory. With
the integration harness locating the library and its dependencies, all 45
release oracle tests passed, including the three emitted whole-function cases.

For a renderer cross-check, one signed WM2000 executable booted with wgpu
and native RT64 on the Studio, using the original camera, 1× resolution
and the same replay. Both completed 600 host pumps. For matched pixel
inputs, replay of retail members 115983–116011 used the same captured 8 MiB
RDRAM and original terminal FullSync in both renderers. The task contained
113 textured triangles. The native 480×240 RGB555 output matched on 107,235
of 115,200 pixels. Of those RGB matches, 3,578 differed only in the low
alpha/coverage bit. Across the 7,965 RGB differences, wgpu was brighter
at 4,045 pixels and darker at 3,920 on an encoded-luma measure. Three fresh
processes per backend reproduced the output. This one pre-VI ring image
does not establish a hardware lighting target. wgpu used its CPU raster
path for these guest bytes. The signed playback log independently confirms
wgpu GPU geometry at 4×. See `worker-state/rt64-retail-field/results.json`,
`worker-state/rt64-compare/pixel-summary.json` and
`worker-state/rt64-game-comparison/{rt64,wgpu}-600/receipt.json`.

In the pinned MIT RT64 source, `src/hle/rt64_state.cpp` records native
framebuffer work on its graphics worker, waits for execution and copies
affected color/depth rows back to guest RAM when render-to-RAM is enabled.
fn64's default wgpu path uses CPU raster for guest writes. Its enhanced
path draws geometry on GPU and, since 2026-12-06, also combines that result
with the VI field on GPU: `presentation_detail_compose.wgsl` ports the CPU
reference kept in
`crates/fn64-render-wgpu/src/production/presentation_geometry/detail.rs`,
and a 4-byte status reduction replaces the full status readback. With the
shell presenter's device attached, the composed texture is copied into
presentation staging without a host round trip. Evidence: a host-GPU
byte-parity test against the CPU reference at 2× and 4× (14 of 15 shader
mutants killed; the survivor is equivalent), byte-identical frozen fields
f164/f170 at 2× and 4×, and warm 4× f164 headless Metal replay waits of
8.6/7.9 ms against 13.5/13.6 ms before (two interleaved reps of 20, forced
re-raster), plus about 1.0 ms when a caller reads the image back. A GPU
version of the guest-write raster still needs both an end-to-end timing
gain and matching pixels. The legacy RT64 game adapter also copies a full
physical RDRAM image to and from scratch in `rsp_commit/scheduled.rs`;
the 600-pump boot check is a compatibility result only.

Since 2026-12-06 the enhanced path defaults to
`PresentationComposeMode::Direct` (`presentation_direct_compose.wgsl`).
It bilinearly resamples the 4× MSAA raster along the exact VI scanout taps.
`NativeMean` preserves each native pixel's mean at 2× and 4×. The renderer
supports 8× in offline replay (`56d42d09`).

The first Direct measurement found opaque black pixels in WM2000 HUD
panels and crowd sprites where the 1× guest image skipped transparent
texels (about 4.2–4.7% of guest pixels on frozen fields f164 and f170).
The zero-coverage discard in `2582ca97` reduced those counts. The remaining
pixels are still unexplained. See the December 6 measurements above and
`<external-artifacts>/fn64/perf-structural/crisp-4x-hd/NOTES.md`.

### Reproduce and grade

- `python3 scripts/compare-wm2000-boot.py --baseline OLD.app --candidate NEW.app --out NEW_DIRECTORY`
  protects saves, verifies the ROM and boot context, and compares the 40-field
  workload. An explicitly occluded window invalidates a pair and permits
  one bounded retry with retained evidence.
- `python3 scripts/check-wm2000-playback.py verify --app GAME.app --out NEW_DIRECTORY`
  checks native/2×/4× audio, gaps, visible submitted fields and a maximum
  100 ms start debt. Saved-window grading accepts `--max-start-debt-ms 100`.
  The first 2× failure exceeds this bound on 445 rows.
  The grader records the triangle raster mode and pixel cutoff printed
  by the running renderer. An explicit parallel-mode request or a recorded
  private cutoff request must match this observation. Older receipts can
  report an observed cutoff without asserting which cutoff was requested.
  Use `record --observe-build-contention` to record once-per-second
observations of active Cargo, rustc, Clippy driver and xcodebuild processes.
The window and grade retain sample and error counts. This observation
is optional and separate from the playback budgets. It covers builds
starting after preflight, subject to the sampling interval.
- For attribution, arm `FN64_FRAME_CENSUS=1` and `FN64_PHASE_TIMING=1`
  with the bounded pump sequence. `[raw-dpc-seq]` gives timed non-VI joins,
  causes and completed raw-worker wall time by the same pump index. Its
  final columns give the scheduled CPU time on that worker and the count
  of completed batches for which the CPU clock was unavailable. A batch
  publishes its count and both clocks together. The grader reports these
  measurements for the pump with the greatest total wait on DMEM. Counts
  group completions between pump entry and exit. The `prior_interval_*`
  columns hold completions since the previous pump's exit and are never
  joined to that pump's waits. `[raw-dpc-window]` gives whole-window
  totals; the grader checks their closure and reports
  `raw_worker_window`. Worker and guest
  times overlap, and the CPU clock excludes parallel raster threads.
  `FN64_PRESENTATION_TRACE` selects native diagnostic presentation and
  cannot reproduce enhanced playout. For underruns during enhanced playout,
  set `FN64_AUDIO_UNDERRUN_SEQ=1` with the census instead. It drains the same
  bounded callback queue but leaves the presentation path selected. The
  `[audio-underrun-seq]` rows carry callback time from census `wall_origin`,
  missing slots, ring depth, reason and phase. The `[audio-underrun-window]`
  line carries telemetry loss and the rows up to the final-totals cut. The
  recorder stores the mode in `window.json` `diagnostic_modes`. The grader
  joins each row to its host pump and reports whether the rows close against
  `[fn64-audio-playback] phase=final`.
- On macOS, also set `FN64_RAW_DPC_SLOW_BATCH_US=25000` for timed raw
  worker intervals. The arming line supplies the actual process and thread
  IDs. For a late-match capture, `FN64_RAW_DPC_SLOW_BATCH_SKIP_MS` delays
  batch admission from probe arming so startup leaves the 128 slots
  available. The summarizer checks the recorded start-time cutoff and accepts
  older captures. Build `raw_worker_state` with `cargo build -p fn64-abi --example raw_worker_state`
  before playback and run the resulting binary as
  `raw_worker_state PID THREAD_ID SECONDS > samples.csv`.
  Run `python3 tools/summarize_wm2000_worker_state.py runtime.log samples.csv`
  to join fully enclosed observations. Darwin libproc groups running and
  runnable threads. Use calibrated Instruments thread states to distinguish
  time spent on CPU from time spent ready to run.
  Add `--state waiting` to find batches with an actual waiting observation
  and rank them by the difference between wall time and thread CPU time.
  This difference also includes time spent preempted.
- `scripts/review-gate.sh --playback` exercises the ROM-free gates. Local
  suites passed 552 ABI, 343 runtime and 237 shell tests. The PI, overlay,
  raw sequence and fixed headless settings regressions passed ten times each.
  The settings renderer consumes egui texture deltas before/after painting;
  its headless test explicitly discards textures after collecting shapes.

Private receipts are under `~/.local/share/fn64/verified-runs/2026-12-05-boot33/`.
Boot evidence includes `mmio-result.json`, `hardware-result.json`,
`marker-summary.txt`, `ledger-result.json`, `overlay-differential.json`,
`{production,overlay,combined}-pairs/comparison.json` and
`mbp-boot-comparison.json`. Playback evidence includes
`production-playback/verified.json`, `mbp-failed-2x/runtime.log`,
`overlay-failure-regrade.json`, `overlay-second-pass.json`,
`overlay-geometry-{2x,4x}/verified.json`, `join-4x.json`, `compare-joins.json`,
`steady-4x.sample` and `mbp-display-reserved.json`.

## Outcome

WM2000 must advance at hardware pace, present the intended video field, and
play the corresponding audio cue without starvation. The corrected WGPU
renderer must then meet the full-intro performance bar with exact output
identities. The runtime remains title-neutral and extensible: hardware-visible
state and ordering are authoritative, but host implementation mechanisms may
use AOT translation, GPU compute, SIMD, workers, deferred coherence, and PGO.

This plan is not a claim that A/V synchronization, red/flame rendering,
diagonal striping, uninterrupted audio, or the final performance bar is fixed.

## Frozen facts and current frontier

- Landing worktree: `/private/tmp/fn64-perf-landing`.
- Landing branch: `perf/wm2000-hidden-coverage-row-bins`.
- Committed frontier at plan creation: `e9532e144ef71e9d0247cdb928ede55ca08e03f6`.
- A fresh `git fetch origin main` on 2026-08-29 measured `origin/main`,
  `FETCH_HEAD`, and the merge base at `339a55d0`. The clean integration HEAD
  was `0ce4a624`, 66 commits ahead and zero behind.
  W00 still requires the remaining compiler, binary, feature, corpus, and
  environment receipts before a final build.
- The landing worktree contains a large unrelated unstaged formatter/integration
  spill. No broad reset, restore, clean, or bulk stage is allowed. Use clean
  detached worktrees for builds and certification, and import semantic patches
  narrowly.
- `b6008aba` independently retained the behavior-neutral owned task-shadow
  preflight refactor. It is no longer an unresolved dirty-file decision.
- `98f19bd2` landed the executor-owned interrupt mask, exact interrupt
  occurrence, typed HostKernel work, and measured 680-cycle SI service model.
  Its final bars were 517/517 `fn64-abi`, 352/352 `fn64-runtime`, 243/243
  `fn64-boot-harness`, 10/10 C smoke, and 21/21 each for the two named
  lifecycle interleavings. The release block replay retained exact SI
  occurrence/completion at cycle 317,813 and acknowledgement at 318,493 in
  10/10 runs.
- The fresh full-intro PGO artifact for `98f19bd2` is measured, not quoted.
  Its profile-use binary SHA-256 is
  `942e2e334a56792d9ba36da27a86295c218ad60eba6274f0b1b8d84b88af1902` (external artifact; no test re-derives it).
  The first nominal HUD-off 6000-pump run is rejected as a final performance
  comparison: a real F3 event enabled the HUD at pump 3324, leaving exactly
  2,676 later requests uncacheable as `Overlay`. This is observer
  contamination, not a production overlay admission result.
- A second untouched HUD-off run against that exact binary completed 6,000
  pumps, 2,964 swaps, and 2,963 drawn frames with zero ABI task-identity
  mismatches. Drawn-frame mean/p50/p95/p99/max was
  18.507/17.379/36.228/39.027/54.393 ms; 384 frames exceeded 33.333 ms.
  Its external log and v6 summary SHA-256 values are respectively
  `3c0ef2c4600208706609558eeab8b69bbeb714d24d5e8d23d829e8883788b4f0` (external artifact; no test re-derives it) and
  `f7e09f169f665324e45cd09a24c96e0ef6ed5a08c2fe946b5511b086ce7c6fd7` (external artifact; no test re-derives it).
  This is current evidence, not certification that the pace, content cues, or
  final performance bar is fixed.
- A fresh isolated PGO workflow for the later audio-lock-free landing completed
  its 6,000-pump training route, profile-use build, and a separate HUD-off
  visible 6,000-pump run. Its external profile and build receipts are retained
  beside the PGO artifact, and the visible summary closed all 2,963 ABI task
  identities but failed the performance and
  continuity bars: 6,000 pumps produced 2,964 swaps and 2,963 drawn frames at
  mean/p50/p95/p99/max `27.547/29.827/46.962/50.140/66.871 ms`, with 995
  frames over 33.333 ms. The final heartbeat recorded 601,100 non-contention
  underrun sample slots, 119,660 dropped slots, zero late callbacks, and a
  10.720 ms maximum callback gap. This supersedes neither the earlier binary's
  evidence nor the visual/cue gates: it is a final-source disproof that the
  lock-free callback change alone makes playback smooth.
- The untouched run confirms that audio remains open. At the final heartbeat
  it had 118,854 non-contention underrun sample slots, 99,238 dropped sample
  slots, zero late callbacks, and a 10.812 ms maximum callback gap. During the
  red/flame interval, renderer-heavy pumps delay the next guest AI admission;
  the ring empties, then wall-clock deadline catch-up overfills it and drops
  old samples. The dominant blocking seam is VI visibility synchronously
  joining renderer publication on the single emulation owner. Moving guest
  audio to an independent OS thread would violate the N64 CPU/RSP scheduling
  authority and is not the fix.
- A distinct current video cost is now localized. The faithful post-VI
  delivery introduced by `ad6d3707` and selected by `34dd538c` performs CPU
  plane loading, dither restoration, resampling, and gamma processing every
  retrace. The same pump-census authority measures mean VI presentation at
  0.131 ms/pump before that path and 1.198 ms/pump now, approximately 9.1x;
  about two pumps per drawn frame explain the current approximately 2.4 ms
  post-VI contribution. Window submission itself is not that regression.
  Any optimization must retain exact post-VI bytes and the complete live VI
  image, including field and noise-seed effects; raw framebuffer equality is
  insufficient authority.
- The exact task-batch replay adapter is branch-only. A direct timing comparison
  with a lane lacking that adapter is invalid even when final RDRAM agrees,
  because commit grouping differs.
- The host-only ACFF production row-bin route is rejected. It admitted only
  22/149 middle-capture members, changed exact identities, and slowed execution
  from roughly 12.3 to 19.6 ms. Do not retry it without first solving durable
  cross-packet TMEM authority and admission.
- Narrowing the whole-function renderer-only write observer to `NonRdpWrite16`
  events was not shown to help. This scout used a typed subscription with
  separate Range and halfword slots. Page epochs, the boundary observer and
  every halfword notification were unchanged. On the cand1 residual trace, the
  observer accounts for only part of the 12/77 pump-33 bucket. Over the whole
  trace, the observer body was leaf in 2 of 1,078 fn64 samples, and event
  construction plus the indirect call took about 9 of
  `notify_cpu_instruction_store_aligned`'s 38. The other samples were the
  thread-local lookup, the `RefCell` check and the epoch store, which stay.
  The same-source baseline and candidate shared one build, layout and
  settings. Five counterbalanced `compare-wm2000-boot.py` runs gave 51
  measured pairs. All 40 fields matched on guest tuple and present SHA, with
  zero exclusions. Pump 33 split by whole-process speed regime: pump 31 took
  0.70 ms in the fast regime and 1.72 ms in the slow one. The slow regime held
  37 baseline and 33 candidate runs, with medians of 27.50 and 27.74 ms
  (−0.24 ms). The fast regime held only 3 and 7 runs, with medians of 16.87
  and 14.36 ms. The pre-registered bar required a saving in both regimes, and
  this missed it. Running under `taskpolicy -t 0 -l 0` did not move runs out
  of the slow regime. The candidate was removed. This is not a proof of zero
  benefit: the effect is below this host's regime noise. Revisit it only with
  a regime-controlled instrument. Receipts:
  `~/.local/share/fn64/verified-runs/2026-12-05-boot33/worker-state/observer-subscription/`.
- Reverse-order intra-member copyback coalescing is rejected for the measured
  red-transition workload: approximately 0.017 ms copyback reduction. New
  evidence or a materially different population is required before reprioritizing.
- Pre-decoding texture-axis shift, origin, clamp, mask, and mirror state is
  rejected in its tested scalar form. The exact same-binary red-transition
  scout preserved both output identities but increased mean execute from
  30.027 to 32.058 ms, with paired regressions of 3.017 and 1.044 ms. The
  temporary all-wire-mode differential and executable selector were removed;
  only a structurally different addressing/sampling mechanism merits another
  trial.
- Current clean-integration relative-rate evidence showed audio at
  0.9999944256 host seconds per emulated second and video at 0.9998954337,
  approximately -99 ppm video versus audio. The generic video-minus-audio phase
  near -69 ms compares API boundaries, not corresponding content cues, and is
  not a sync verdict.
- The first game-entry device divergence is now measured rather than inferred.
  `mupen_devtrace` can baseline the public debugger at the pause before
  `0x80000400` without retaining IPL3 events. Its SI status address was
  corrected from reserved `0xA480001C` to public `SI_STATUS_REG` at
  `0xA4800018`, as defined by the public Nintendo
  [`rcp.h`](https://ultra64.ca/files/documentation/online-manuals/man/header/rcp.htm);
  the old address silently hid every SI busy edge and made the first MI edge
  look like the first device event. Ten independent corrected
  WM2000 runs reached the boundary after exactly 5,079,153 discarded pauses
  and emitted the identical sequence: SI busy start at relative cycle zero,
  SI completion and MI-SI raise at cycle 4,616, then acknowledgement at cycle
  5,296. A separate public-debugger watch localized the trigger to
  `osInitialize`: the PIF control word changed from zero to terminate-boot
  `0x08`, SI status changed from idle to DMA+IO busy, and both settled when the
  interrupt raised. A temporary lane that executed the generated
  `osInitialize` body reproduced its raw PIF write but fn64 still emitted no
  early SI event, localizing the missing mechanism to scheduled direct-PIF
  command execution rather than captured CPU boot state. The strict comparator
  therefore stops at aligned event zero, before any frame can be compared.
- A typed direct-PIF candidate now shares SI DMA's single pending-operation
  owner and monotonic device-event heap. In a release-linked shell using the
  generated `osInitialize` body, fn64's first three SI/MI wire events exactly
  matched the corrected reference: SI busy start at cycle zero, completion at
  4,616, and MI-SI raise at 4,616. The next reference event is MI-SI
  acknowledgement at 5,296; fn64 emitted no SI acknowledgement before its next
  MI event. This advances the exact frontier from missing transaction admission
  to interrupt acknowledgement/dispatch after completion. The shell used a
  private temporary host table; production host-adapter admission remains
  unresolved and the candidate is not yet a fixed claim.
- The isolated generated block lane sharpened that frontier. Its direct-PIF
  operation began at absolute emulated cycle 313,201 and completed with MI-SI
  at 317,817, preserving the exact 4,616-cycle interval, but no acknowledgement
  occurred through cycle 605,034. The exit snapshot showed `mi_pending=0x0a`
  and `mi_mask=0`. A black-box entry trace records the reference guest writing
  all six MI mask-set commands at executed PC `0x800370c8` immediately before
  the direct-PIF interval; the current block lane never enters that helper.
  The host ABI catalog replaces queue/thread primitives whose guest paths
  normally traverse the same interrupt-disable/restore sequence, while the
  block runner independently attempted guest exception entry. The first exact
  state divergence is therefore the missing MI-mask restoration caused by
  mixed host/guest kernel ownership, before the already-aligned PIF deadline.
  `KernelAuthority` now types that choice and HostKernel block dispatch no
  longer exposes MI/IP2 to guest exception code. GuestKernel remains a test
  seam until guest event tables, queues, and scheduling are authoritative
  end-to-end; HostKernel service/acknowledgement is still open.
- A per-coroutine MI-mask restoration experiment is rejected. It assigned the
  public `osCreateThread` all-enabled default to the synthetic bootstrap
  coroutine even though `BootContext` deliberately carries no host-only
  `OSThread` state, leaving the typed boot context at mask zero while the
  physical MI gate was `0x3f`. It also restored that gate at every generated
  function/checkpoint resume rather than an actual `OSThread` switch, omitted
  the legacy C mask writer and externally destroyed threads, and serialized
  orphan mask evidence without correlating it to executor lifecycle state. A
  fresh release block trace reached the direct-PIF deadline at absolute cycle
  317,813 with SI already enabled; HostKernel therefore acknowledged at the
  same completion boundary instead of retaining the reference's distinct
  completion/raise at +4,616 and acknowledgement at +5,296. No part of that
  experiment remains. The next implementation must put mask state in the
  executor-owned thread lifecycle and represent interrupt occurrence separately
  from later HostKernel service; the measured 680-cycle interval is evidence,
  not a delay constant.
- The replacement mask mechanism is executor-owned and follows logical
  `OSThread` lifecycle rather than generated function boundaries. Production
  bootstrap registration captures the physical zero mask, `osCreateThread`
  supplies libultra's all-enabled six-bit default, true A-to-B switches latch
  B's saved mask before its first instruction, explicit mask writes update the
  same owner, and destruction retires it. A fresh release trace reached the
  direct-PIF completion at cycle 317,813 with `mi_mask=0x3f`, proving that the
  missing-mask cause is closed. Deferring acknowledgement to the next completed
  guest quantum serviced at 317,973, only 160 cycles later, so that candidate
  is also rejected: the reference boot interval is 680, while later retained
  SI intervals are 596 and 672. The interval therefore includes variable IP2
  sampling plus skipped kernel-handler work; it is neither an MI/SI constant
  nor a scheduler-quantum rule. The implemented route now retains the exact
  sequence-bearing occurrence, accepts it only at an enabled architectural IP2
  sample, and parks the guest behind versioned HostKernel work. The retained
  reference trace measures MI acknowledgement at +680; the production AOT lane
  accepts at +144, so `N64RecompLibultraV1`/`DirectPifSi` derives a 536-cycle
  adapter policy duration. The prior
  520-cycle value came from the rejected +160 scheduler-quantum experiment and
  is disproven. A fresh release build retained occurrence 317,813,
  acknowledgement 318,493, and final time 319,290
  in 10/10 processes. The exact park -> outer reentry -> acknowledge/commit ->
  guest-resume interleaving passed 21/21 separate ABI processes. A legacy
  function-lane test entry independently passed its live Status/IP2 checkpoint,
  occurrence park, exact acknowledgement, MI-SI clear, and continuation path
  in 21/21 separate processes; this does not independently certify generated-C
  compiler integration. A legacy-A -> first-resume typed-B regression also
  proves that live C Status cannot leak across coroutine ownership, and a raw
  generated-C MI command survives a switch away and back through the same
  per-thread saved-mask owner; both exact interleavings passed 21/21 separate
  ABI processes. This closes
  the first Direct-PIF timing divergence only; managed interrupt sources and
  end-to-end A/V cue parity remain open.
- Restoring the authenticated `BootContext` changed neither the 120-pump event
  population nor its sequence. The fn64 trace retained one initial cycle-zero
  VI event followed by 120 fields, each exactly 1,567,042 master cycles apart.
  This disproves missing retained CPU register state and an extra-VI catch-up
  path as the cause of the first SI divergence. RCP state and scheduled device
  behavior remain separate from the authenticated CPU context.
- After that structural mismatch, diagnostic VI-only deltas also disagree:
  fn64 is exactly 1,567,042 master cycles per field, while the black-box Mupen
  Count observer measured 1,622,148--1,622,204 (median 1,622,188), a 3.519%
  longer interval. This is not silicon authority. The live registers on both
  lanes are `H_SYNC=3093`, `V_SYNC=525`, and the public terminal-counted VI
  formula yields fn64's approximately 59.826 Hz value. The Mupen observer's
  approximately 57.792 Hz result must therefore be separated into producer
  clock projection versus device cadence before it can justify a production
  timing correction. Do not apply the 3.519% delta as compensation.
- The former two-DMA CoreAudio start gate was replaced by host-stream
  preactivation plus a first-active-DMA delivery gate. This removes host
  `play()` from the guest-timed interval but does not by itself close playback
  continuity: bounded default/256/128-frame scouts observed 4/1/2 underrun
  callbacks respectively. The first shortage followed a roughly 52--53 ms
  producer gap near DMA 28; later shortages occurred at ordinary roughly
  33 ms guest production cadence. Callback-size selection and one callback of
  invented host padding are rejected as a correction.
- From DMA 1 through DMA 553, 9.976896 seconds of resampled host PCM covered
  9.977435 seconds of emulated AI starts. Repeating the comparison at roughly
  0.9-second intervals held the difference between 0.536 and 0.556 ms rather
  than growing. This is fixed resampler lookahead/phase latency, not a rate
  mismatch and not permission to steer the emulated clock from host buffering.
- A fresh device-default schema-v9 run retained 1,002 DMA queue records with
  no telemetry loss. Its exact binary digest remains in the private run
  receipt. Its only underrun
  followed a 51.094 ms DMA 28-to-29 producer gap; the nominal window submit
  nearest the callback took only 0.247 ms, so the callback's
  `window_present` phase label does not establish a long presentation call.
  Over the 18.071-second overlap the whole-trace video-versus-audio rate was
  approximately +1.5 ppm, but the stability gate correctly refused a pace
  verdict because the run was short, window estimates disagreed, and audio
  continuity generation changed.
- A bounded 80-pump phase census reproduced the startup gap as pump 29:
  65.838 ms wall, 20,317 executor steps, 64.993 ms executor time, 57.245 ms
  executor-resume gross, and only 0.308 ms graphics plus 0.338 ms audio LLE.
  It therefore localizes the startup starvation to pathological recompiled
  guest-resume volume, not RDP execution, the audio interpreter, VI scanout,
  or the nominal window submission. The actual linked-game route did not
  populate `FN64_RESUME_SPLIT` subcounters because those clocks exist only in
  the catalog/block runners, while WM2000 uses the linked whole-function lane.
- A fresh release run with the linked-lane executor census reproduced pump 29
  at 69.272 ms and 20,317 steps. Across 80 pumps, thread 6
  (`func_800222D8`, the title's overlay-loader thread) accounted for 20,994 of
  23,756 resumes: 10,380 blocking receives and 10,497 instruction
  checkpoints. The runtime separately reveals that live ROM installation
  still selects the explicit one-cycle `FixedPiTiming` compatibility policy.
  This makes the next correction target hardware-derived, length- and
  domain-sensitive PI completion timing: it can explain both compressed guest
  loading time and the host cost of thousands of completion handoffs. This is
  a localization result, not yet a pace, continuity, or performance fix.
- The ordinary live ROM route now seeds Domain 1 from the normalized cartridge
  header and uses the programmed-domain/transfer-geometry `RcpPiTiming` model.
  In ten fresh 80-pump release processes, the presentation dependency digest,
  total 23,496 resumes, and thread 6's 20,894 resumes were identical. The old
  roughly 69 ms/20,317-step pump became a distributed startup population whose
  maximum wall time ranged 26.433--30.396 ms; the original pump 29 measured
  81 steps in the first scout. This validates the intended timestamp and tail
  correction, but disproves the premise that one-cycle PI completions caused
  most coroutine crossings: thread 6's total population barely changed.
  Continuity is still open; underrun-event counts were
  `1/0/2/0/0/1/2/0/0/3`. The next CPU discriminator is whether linked
  whole-function instruction checkpoints can be coalesced at boundaries that
  retain exact device/event visibility, not another guest-clock adjustment.
- That discriminator passed in one fresh 80-pump diagnostic run from shell
  `e9f61bc7...`. Thread 6 had 11,167/11,167 instruction checkpoints at the C
  lane's synthetic 250-cycle OS-call precharge; 10,827/11,167 (97.0%) next
  yielded on a blocking receive, and 11,162/11,167 (99.96%) reached the owner
  again without another coroutine resume interposed. The leading candidate is
  therefore a typed checkpoint-plus-deferred-yield action which retains exact
  deadline advancement and scheduler arbitration while avoiding the bridge
  coroutine crossing. Directly applying the receive at the checkpoint is not
  equivalent: devices, equal-cycle timers, interrupts, and higher/equal
  priority threads may become observable before the underlying OS call.
- The resulting typed checkpoint-plus-deferred-yield candidate is rejected.
  It halved physical coroutine resumes (23,496 to 11,763 in comparable
  80-pump populations) but retained the same scheduler-turn geometry and did
  not produce a clear wall-time gain. With identical phase gates, the three
  control startup maxima were 31.764/28.865/27.393 ms and the three candidate
  maxima were 28.358/27.145/29.293 ms; the ranges overlap. All six retained
  the same canonicalized presentation sequence digest `9177d84b...`. This
  disproves physical coroutine crossing as the dominant remaining cost. Do
  not retry the shape without removing work from a scheduler turn rather than
  merely moving that work across the coroutine boundary.
- Exact raw-DPC visual-checkpoint vocabulary now binds a task-batch member to
  its live transaction, exact command-completion reads, device-order target,
  physical hidden coverage, and complete post-copyback RDRAM. The explicitly
  armed RSP task-batch route retains that authority through copyback and
  publication and then consumes a submission-keyed WGPU target snapshot. CPU
  raw-triangle publication has a native-Metal success proof; fill coverage,
  compute coverage, missing color, mismatched submission, pristine replay,
  and unknown physical coverage refuse by name. A shell/harness capture of the
  selected red/flame member is still pending, so this is wiring and authority,
  not a fidelity result.
- VI dither restoration plus bilinear resampling now uses the exact row-stream
  execution shape by default; `FN64_VI_ROW_STREAM=0` retains the whole-plane
  path as an explicit same-binary control. The exhaustive small differential
  compared 14,400 cases byte for byte. A same-binary 5,500-frame control /
  candidate / control tripwire observed no FNV lookup-key divergence through
  the late intro (FNV remains a lookup key, not an exact correctness proof).
  In seven alternating 1,200-pump late-intro processes, four controls versus
  three candidates measured median drawn-frame mean 33.823 -> 33.201 ms, p95
  43.560 -> 43.082 ms, and over-budget fraction 58.35% -> 56.76%. The phase
  discriminator localized the gain to VI presentation: roughly 2.34--2.36 ms
  -> 1.81--1.83 ms, while mean session execution remained flat. Fresh
  current-source three-control/three-candidate evidence then measured
  within-budget VI presentation means of 2.442/2.471/2.438 ms versus
  2.082/2.093/2.093 ms and over-budget means of 2.246/2.307/2.267 ms versus
  1.927/1.941/1.994 ms. Exact task-identity mismatches remained zero in all
  six runs, supporting production promotion with the whole-plane control
  retained. The previously declared four-candidate exact-output closure, W10
  visual closure, and final PGO certification remain pending; this promotion
  does not claim to fix audio discontinuities or red/flame rendering.
- A five-second macOS textual sample of the current bounded intro supplied a
  second performance perspective after the startup population. Its active
  renderer tops included VI dither restoration, bilinear resampling, TMEM
  reads/filtering, texrect blending, and scalar raw-triangle rasterization.
  The sample was not aligned to an exact flame checkpoint, so it prioritizes
  mechanism experiments but cannot attribute a visual defect or certify a
  flame-specific speedup.
- The current-source release binary after removing the rejected callback
  experiment is digest-bound in the private run receipts. Ten consecutive
  80-pump processes retained identical VI presentation and
  guest-task identity sequences (`ca04d88e...` and `68ce4fac...`) with complete
  telemetry. Continuity was not fixed: underrun-event counts were
  `0/2/4/2/3/2/2/4/2/2`, and maximum queue gaps ranged from 49.124 to
  56.808 ms. This is a deterministic-output bar for the retained startup and
  measurement mechanisms, not an audio-correction bar.
- The latest retained PMU capture attributed large inclusive populations to raw
  triangle rasterization and the audio RSP interpreter. It may predate the exact
  final sampler/cache implementation, so it selects experiments but cannot
  certify the final binary.
- A fresh 3,000-pump presentation trace localized 903 XBUS/DMEM-dependency
  joins totaling 4.347 seconds alongside 2,299 VI-visibility joins totaling
  3.148 seconds. A same-binary candidate applied the public `osDpGetStatus`
  distinction between command DMA and later DP work only after the whole RSP
  task's immutable capture: underrun slots fell from 7,492 and 10,564 in the
  two controls to 454, but expected gap-two cadence collapsed from 98.8 percent
  in both controls to 53.5 percent and the render-batch population changed from
  3,202 to 2,389. The candidate is rejected and no executable route remains.
  This proves the dependency contributes material producer starvation, but it
  also proves that post-task busy-bit release is too late and changes guest
  scheduling. A faithful correction must model command ingestion/progress at
  the RSP/DPC producer boundary, while retaining exact XBUS overwrite hazards,
  rather than infer DMA completion from immutable host ownership alone.
- A typed follow-up separated already-ingested command-source ownership from
  renderer publication. The focused runtime characterization proved the
  task-final register image could survive two renderer members and an
  interposed audio-RSP completion. Live evidence then rejected both completion
  policies. Leaving DP completion selected by host-worker readiness reduced
  underruns from 8,516 control slots to 586 but changed the 3,200-class render
  population to 2,389 and swap intervals from 1,480 to 1,202. Reserving the
  existing `SP + 1 cycle` DP compatibility deadline restored 3,199 render
  batches and 1,480 swap intervals, but forced 3,199 DP-deadline joins before
  useful audio overlap: underruns rose to 70,680 slots and pump p95 to 30.511
  ms. Both candidates are rejected and no executable selector remains. The
  missing mechanism is a workload-derived emulated RDP execution deadline:
  source ingestion, SP completion, renderer readiness, and FullSync completion
  are four authorities, and neither host readiness nor the current one-cycle
  placeholder can stand in for the fourth.
- A fresh current-source schema-v10 1,200-pump trace retained 8,618 records
  with zero telemetry loss. Five callback underruns inserted 938 silent sample
  slots. The first renderer-coupled event occurred at 1.285 seconds; all three
  VI-phase events followed a raw-DPC batch which completed immediately before
  scanout. The two non-startup batches occupied 15.982 and 16.728 ms on the
  host critical path, and their following audio DMAs arrived 1.417 and 0.411
  ms after the callback respectively. Audio task execution itself remained
  approximately 0.10--0.13 ms. This locates starvation in late admission after
  renderer publication/VI visibility, not audio computation. The same trace's
  API-boundary residual put video about 19.6 ms ahead of predicted audio
  playback while the whole-overlap rate differed by about 130 ppm; neither is
  an exact-cue verdict, and the stability gate refused the short,
  continuity-changing run.
- A temporary schema-v11 probe retained the first transition to at most two
  host callback pulls of PCM runway, including pre-drain depth, callback
  geometry, active host phase, and the preceding/following DMA join. It
  supplied the bounded diagnosis below without retiming AI or adding
  buffering. That broader trace-schema candidate is not part of this audio
  transport checkpoint; final-source instrumentation and population remain
  required.
- A joined 360-pump presentation-v11/device-v3 run closes the apparent sample-
  rate mismatch: WM2000's divisor 1,690 gives the exact NTSC rate
  `48,681,812 / 1,690 = 28,805.805917 Hz`; `28,805` is only floored telemetry.
  Fn64 and the public Mupen trace agree on 2,395,351-cycle 2,944-byte and
  1,796,513-cycle 2,208-byte DMA spans, and the resampler consumes the exact
  rational period. The live AI FIFO stayed continuous while six host callbacks
  inserted 1,218 silent sample slots. The callback was requesting a 512-frame
  future device buffer before the wall-paced guest produced its next already-
  scheduled payload, while the API-boundary residual put video 18.718 ms ahead
  of predicted audio playback. Requesting 128-frame callbacks was a useful but
  incomplete scout: three exact-binary runs observed 3/5/5 underruns and
  516/576/480 silent slots, while median API residuals improved to -5.478,
  -3.822, and -4.345 ms. The experiment is removed rather than promoted after
  the three-run reject bar. A complete correction requires a typed host
  presentation-latency mechanism which lets emulation produce future audio
  without presenting future video early (or an independently proved
  equivalent); changing the guest rate, forcing 32 kHz, or treating callback
  size alone as the fix is rejected and tabled.
- A trigger-aligned first-nonzero capture closes the RSP-output branch of the
  distortion diagnosis. Task 1,100 replayed to an all-zero 2,208-byte output;
  task 1,101 was the next dispatched task and armed the first-nonzero stream
  capture before task 1,102. Replaying task 1,101 from its exact framed
  pre-rspboot state executed 34 rspboot steps and 83,177 ucode steps, then
  committed 20 RDRAM ranges. Its final `0xddbc0+0x8a0` patch contained 1,102
  nonzero samples out of 1,104 (`min=-10032`, `max=7678`, `rms=3181.734`) and,
  after the required guest-big-endian to host-little-endian conversion,
  matched the first 2,208 live pre-resample stream bytes exactly. The first
  audible task is therefore preserved across capture, live LLE execution,
  RDRAM publication, and AI PCM admission. This evidence does not validate
  the synthesized waveform against hardware, but it rules out those seams as
  the source of the observed host static; the remaining proved discontinuity
  is downstream callback starvation and silence insertion.
- The realtime host transport no longer shares a producer mutex with cpal.
  A preallocated `ArrayQueue` carries sequenced sample slots and exact
  landmarks; split producer/consumer types make normal callback ownership
  unique, while forced overflow eviction preserves the prior drop-oldest
  policy. Callback delivery and producer eviction advance one monotonic
  retirement frontier, and a producer-owned DMA-span ledger derives host-only
  byte progress without a racy second writer. A randomized sequential
  differential matches the independent mutex/span oracle, exact two-DMA
  boundary and overflow-conservation tests pass, and the named concurrent
  delivery/eviction interleaving completed 20 clean processes with 64 races
  each. The queue is lock-free and allocation-free after construction, not
  claimed wait-free; its atomic operations may retry a CAS.
- A fresh linked release scout proves both the improvement and the remaining
  boundary. A 1,400-pump
  presentation-v11 run recorded zero producer-contention sample slots, but 48
  empty/short events inserted 18,138 slots of silence by the graphics-heavy
  audible section. Producer gaps were median 17.268 ms, p95 33.313 ms, and
  max 173.872 ms; post-queue runway had median 34.396 ms and p05 21.917 ms.
  The first 2,208 captured nonzero pre-resample bytes exactly matched the
  earlier mutex-lane capture. This closes contention as
  a distortion source without claiming continuity fixed: the surviving
  failure is insufficient shared A/V playout runway while render-heavy pumps
  consume the guest's wall-time lead.
- A one-field producer-lead scout is also rejected and removed. It primed one
  extra VI edge before establishing the wall-clock epoch and forced every
  subsequent pump to request a redraw, relying on the existing retained VI
  deliveries to hold the prior field. In one exact-binary 360-pump run it
  reduced observed silence from the control's 1,218 to 392 sample slots, but
  three underruns remained, 24 ready VI scanouts were never submitted, and
  median API-boundary video-minus-audio changed only from -18.718 to
  -18.370 ms. The retained capacity-one delivery path drops stale fields; it
  is not a one-field presentation FIFO. A later three-field shared A/V delay
  candidate added the required bounded exact-VI owner and used one immutable
  guest/wall epoch for both outputs. Its linked release scout disproved delay
  as a throughput fix: after startup, sustained graphics-heavy pumps depleted
  the runway and produced 111 empty/short callbacks with 53,024 silent sample
  slots. The candidate also bypassed the existing generation-specific redraw
  suppression because its retained field and the live dependency probe named
  different generations. It is removed rather than landed. Closure requires
  reducing sustained emulation/render cost below realtime; advancing guest
  time, retiming AI, or adding presentation latency cannot supply that work.
- The synthetic silicon-vector tool now accepts a reset-isolated RDP
  completion-timing intent plus separate four-counter observations and reduces
  a default-ten hardware series. Exact commands, setup, workload features,
  output, and conditional busy counters must repeat; per-run `DPC_CLOCK`
  remains visible because interrupt observation delay may vary. The synthetic
  gate passes and kills uncontrolled, out-of-domain, mismatched-target, and
  changed-busy mutations. No hardware capture or production deadline authority
  exists yet.
- A fresh full-intro PGO workflow and final 6,000-pump visible run are still
  required from the finalized source. Historical visible results are context,
  not current certification.
- A fresh linked release shell from the lock-free-audio landing branch ran a
  bounded 1,400-pump WM2000 trace with the phase census armed. Its 159 drawn
  frames measured 24.545 ms mean and 43.532 ms p95, with 38 frames above the
  33.333 ms field budget. The diagnostic transport was complete and recorded
  69 ring-empty/ring-short callbacks totaling 29,402 silent sample slots.
  Render-worker CPU p95 was 19.571 ms versus 3.698 ms non-CPU worker wall
  time; the independent Time Profiler ranked scalar raw-triangle raster,
  prepared texture sampling/addressing, blend/texrect work, and VI dither/
  resampling among the active CPU leaves. This is a phase-census diagnostic,
  not an authoritative performance or continuity comparison: the census and
  profiling perturb its timing, audio continuity changed, and the trace spans
  only 23.3 common emulated seconds. It nevertheless rules out callback lock
  contention, audio-RSP execution, host audio rate, and GPU wait as the first
  sustained bottleneck on this branch.

## Authorities and source boundaries

Use the fn64 device trace for internal event authority, RT64 and permissive
hardware references for renderer mechanisms and exact workload differentials,
and Mupen or N64ModernRuntime only through public documented/debugger interfaces
as black-box behavioral oracles. GPL runtime implementation code is excluded.
Measured ROM facts from reverse-engineering projects are allowed under
`AGENTS.md`; any newly used project must be recorded in `DISCOVER-PLAN.md`.

The legacy C lane is not a correctness authority while its callable-body audit
finds empty bodies. It may still inform mechanism and performance. Matching an
observed horizon in `lane-parity.sh --observe` does not promote it.

### Hardware-derived DP completion authority

The public SGI *Nintendo 64 RSP Programmer's Guide*, "Revision 1.0 Register
Descriptions" (`$c12`--`$c15`, pp. 91--93) defines four 24-bit counters:
[`DPC_CLOCK` advances every RDP clock, while `DPC_BUSY`, `DPC_PIPE_BUSY`, and
`DPC_TMEM_BUSY` advance only while the command buffer, pipeline, or TMEM load is
busy](https://bukosek.si/hardware/collection/sgi-o2/n64-rsp-programmers-guide.pdf).
Its "Profiling RSP Code" section (pp. 132--134) explicitly recommends sampling
the RDP counter on hardware, retaining the samples through DMEM/DRAM, and using
display-list markers for coarse boundaries. For any counter, the wrap-safe
delta is `(after.wrapping_sub(before)) & 0x00ff_ffff`; at the nominal 62.5 MHz
RCP clock, the 24-bit period is about 0.268435456 seconds.

[Nintendo's published clock table](https://www.nintendo.com/en-gb/Hardware/Nintendo-History/Nintendo-64/Technical-Details/Technical-Details-627050.html)
gives 93.75 MHz for the CPU and 62.5 MHz for the RCP. A measured RDP duration
therefore converts nominally to fn64 CPU cycles as `ceil(3 * rdp_gclks / 2)`.
This ratio does not establish the shared-clock phase: until that phase is
measured and modeled, the converted deadline can differ by a CPU cycle and is
not a phase-exact silicon claim.

The public Programming Tutorial's [Chapter 8, "Advanced Rendering
Techniques"](https://ultra64.ca/files/documentation/online-manuals/man-v5-1/tutorial/graphics/8/8_1.htm)
provides peak rates, not completion formulas: Fill and Copy process 64 output
bits per GCLK, 1-Cycle processes at most one pixel per GCLK, and 2-Cycle at
most one pixel per two GCLKs. Thus `ceil(pixels * bpp / 64)`, `pixels`, and
`2 * pixels` are lower bounds for those modes. The same section says actual
efficiency varies with antialiasing, Z buffering, and RDRAM placement; none of
these bounds may schedule authoritative FullSync completion.

The measurement gate is a license-clean synthetic hardware probe. From a
proven-idle DP it clears all four counters, emits one parameterized workload
ending in FullSync, and retains the four before/after values plus the exact
workload feature vector and identity in uncached memory. The corpus varies
cycle mode, clipped span/pixel population, target format and placement,
antialiasing, image reads, Z compare/update, texture-load shape, and primitive
kind. `DPC_BUSY` is the leading completion-cost observation; `DPC_PIPE_BUSY`
and `DPC_TMEM_BUSY` decompose it, while an interrupt-handler `DPC_CLOCK` sample
also contains observation delay and cannot alone identify the FullSync edge.

A versioned integer model is promoted only after ten consecutive clean
captures per retained vector, a frozen workload-disjoint holdout set, zero
event-order divergence, and a predeclared error band met by every holdout
sample. Raw samples, counter-clear/start conditions, hardware revision, memory
placement, feature extractor, fitted constants, and model identity remain in
the receipt. Exact-workload lookup can precede a general model, but neither a
fit nor a lookup grants timing authority to an unseen workload. Host RT64,
paraLLEl-RDP, or WGPU timestamps remain a separate performance plane and never
substitute for RDP GCLK evidence.

## Acceptance contract

All claims bind the exact source commit, dirty-diff digest if any, compiler,
binary digest, private corpus digest, renderer, feature set, environment,
warmup, measured population, and machine state.

### Timing and A/V

1. Guest VI, AI, timer, and scheduler events share typed monotonic emulated
   time. Host wall time never becomes guest device authority.
2. Two or more externally identified, separated video/audio cue pairs measure
   both fixed phase and relative pace. A nearest-cycle or API-return pairing is
   diagnostic only.
3. The cue trace records guest cycle, host time, video occurrence, AI DMA and
   sample offset, output-ring continuity, underrun/drop/retime state, and an
   opaque cue ID. Invalid continuity refuses a sync verdict.
4. A deterministic timing correction needs 10 consecutive clean runs. A
   stream/thread/queue correction needs 20 or more and names the exact closed
   interleaving in a fix-site comment.
5. The reference and fn64 lanes must use the same externally observed cue
   definitions. Report guest-cycle delta and predicted host-playback delta
   separately.

### Rendering and performance

1. Exact committed target identity and final RDRAM postimage remain stable.
   Optional private SHA-256 or direct-byte evidence must back exact-frame
   claims; FNV alone is a lookup key.
2. Visual gates separately cover the known diagonal stripe signature, red/fog
   severity, flame filtering/tiling, and the corresponding visible frame.
   Disabling one artifact detector cannot stand in for the others.
3. The final native WGPU/live-audio profile-use run uses 300 warmup and 6,000
   measured pumps and reports drawn-frame mean, p50, p95, p99, maximum,
   over-30 ms count, over-33.333 ms count, audio continuity, and task-batch
   identity closure.
4. The target remains drawn-frame p95 at most 25 ms, p99 at most 28 ms, no
   frame over 33.333 ms, at least 97% gap-two cadence, and 10 consecutive clean
   certification runs. Until every condition holds, report `not verified`.

### Progressive experiment policy

- Scout order is control, candidate, control.
- Stop an obvious reject after three fresh processes only when the candidate is
  at least the predeclared 1.0 ms guardrail slower than both controls.
- Otherwise complete a balanced 2+2 scout.
- Promotion uses six timed controls, six timed candidates, and four additional
  candidate identity closures: 10 independent candidate closures total.
- Concurrency changes always retain the separate 20-or-more-run bar.
- Keep one variable per A/B. Re-profile retained candidates to prove cost fell
  rather than moved.

## Hypothesis register

Each hypothesis remains open until its named discriminator runs. Mechanism
differences are localization evidence, not proof of incorrect behavior.

| ID | Hypothesis | Fast discriminator | Acceptance or rejection evidence |
|---|---|---|---|
| H01 | Live audio RSP interpretation on the emulation thread consumes material wall time and serializes guest progress. | Exact-final-binary PMU plus per-task mechanism census; digest-bound translated callback A/B. | Retain only with exact live-IMEM/overlay/entry identity, loud unknown-image fallback, unchanged audio bytes/events, and measured end-to-end gain. |
| H02 | CPU-first RDP rasterization and synchronous publication serialize work hardware performs as a coprocessor. | Join CPU/GPU timestamps to task, coherence, and VI-presentation records. | A device-resident task/burst A/B must preserve exact publication identities and reduce visible/replay critical path. |
| H03 | Coherence barriers, readbacks, and checkpoint materialization occur before any guest or VI consumer requires them. | Log every readback/coherence reason and first subsequent consumer. | Defer only boundaries proven consumer-free; reject on changed generation, queue, task, or framebuffer order. |
| H04 | Recompiled functions yield/checkpoint at a granularity that serializes work more often than N64-visible scheduling requires. | Mechanism census with function/block entry, yield reason, device cycle, and runnable-thread state. | Change only at boundaries justified by libultra or hardware authority; first-divergence trace must stay clean. |
| H05 | Scheduler or libultra event timing differs before the visible pace symptom. | Producer-neutral fn64 versus black-box trace comparator reporting the first semantic divergence. | Earliest divergence repeats for one fixed input/corpus and disappears after the correction without later drift. |
| H06 | A startup pump performs pathological recompiled guest-resume volume and exhausts marginal audio runway after delivery activates. | **PI timing correction validated; resume-cost mechanism localized.** Programmed-domain/geometry timing reduced the roughly 69 ms/20,317-step spike to 26.433--30.396 ms across ten runs while preserving exact counts and presentation identity. A fresh 80-pump transition census found all 11,167 thread-6 checkpoints were the synthetic 250-cycle OS-call precharge, 97.0% next yielded on blocking receive, and 99.96% had no interposed coroutine resume. | Implement a typed checkpoint-plus-deferred-yield action, not an eager queue operation. Retain guest-authorized first-DMA delivery, exact device/equal-cycle timer order, interrupts, priority arbitration, and the second catalog publication seam; preserve exact output/event identity and run the 20+ concurrency bar. A latency buffer remains a separate typed fallback, never a guest clock source. |
| H07 | Host event-loop scheduling or presentation stalls cause late audio and choppy heavy scenes despite acceptable pump work. | Join pump, event-loop wake, renderer completion, presentation, audio callback, and underrun timestamps. | Attribute every large wall gap; retain a change only when continuity and visible distribution improve together. |
| H08 | Current presentation timestamps observe renderer API return rather than physical/display presentation. | Trace successful presented field and, where available, backend completion/display timing. | Keep phase labels explicit; never promote API-boundary phase to physical A/V sync without an applicable timestamp. |
| H09 | Missing, fallback, or misrouted recompiled bodies change workload or scheduling relative to the intended program. | Callable-body census, dispatch mechanism trace, and existing codegen oracles. | Zero unexplained fallback for the certified route; legacy C remains non-authoritative until its audit precondition holds. |
| H10 | Runtime validation, hashing, journaling, or evidence retention remains on production hot paths. | Exact-final-binary inclusive PMU plus armed/disabled same-binary counters. | Remove or defer only redundant host work; retain the independent authority needed to detect guest-visible divergence. |
| H11 | Lazy shader/pipeline/resource creation creates heavy-scene spikes. | Per-resource first-use records joined to pump and GPU timestamps. | Prewarm/cache only content-independent keys; unchanged outputs and lower tail latency across repeated cold and warm runs. |
| H12 | Missing or stale PGO leaves significant native-code layout and branch headroom. | Supported instrument/train/merge/use workflow with full receipts. | Retain when a fresh profile-use binary improves the fixed population without identity or continuity regressions. |
| H13 | The fast lane and fidelity lane execute materially different rendering state, explaining both visual and performance differences. | Same captured task batches through exact CPU, compute, and RT64/reference observations with state-key census. | Optimize the correct programmed state; a visually wrong fast lane is not a performance control for corrected rendering. |

## Work graph

The IDs below are stable. `depends` is the minimum prerequisite set; a work
package may run beside another package only when their declared write sets do
not overlap.

| ID | Work package | Depends | Deliverable and exit evidence |
|---|---|---|---|
| W00 | Freeze latest-main-plus-perf inputs | — | **Source identity measured; other receipts pending.** Fresh fetch measured clean integration HEAD `0ce4a624`, remote main and merge base `339a55d0`, and left/right count `0/66`; emit compiler, binary, feature, corpus, and environment receipts before final timing. Do not time unmatched commit grouping. |
| W01 | Mechanism-parity census | W00 | **Mechanism implemented; live population pending.** Content-free schema v8 retains each admission-keyed guest task with CPU dispatch lane, RSP interpreted/translated/unavailable lane, RDP CPU/compute/unavailable/not-applicable state, emulated start/end, host span, thread/queue identity, terminal outcome, and coherence reason. Focused lifecycle paths passed 10/10 on v7; final-source v8 population remains W06 input. |
| W02 | First-divergence comparator | W00 | **The first mixed-kernel Direct-PIF divergence is closed at the exact reference acknowledgement boundary.** `gate_timing_diff` over the producer-neutral device-trace wire reports the first strict semantic divergence and refuses incompatible identity/schema/clock/scope, same-producer, empty, ambiguous-resolution, and truncated/aborted evidence. An explicit `0x80000400` public-debugger capture boundary aligns the two lanes before event emission. Ten corrected reference captures retained SI busy start at cycle zero, completion and MI-SI raise at 4,616, and acknowledgement at 5,296. The isolated block lane originally retained `mi_mask=0`; executor-owned per-thread saved masks now restore the selected logical thread before its first instruction. Schema v34 / DeviceState v20 retain the exact occurrence, saved-mask lifecycle, and active versioned HostKernel work. Fresh production AOT accepts the occurrence 144 master cycles after completion, parks guest execution for the derived 536-cycle `DirectPifSi` adapter policy duration, and acknowledges at +680. The release probe retained absolute occurrence 317,813 and acknowledgement 318,493 in 10/10 processes; the exact park/reentry/commit/resume interleaving passed 21/21 processes. The real legacy-C context/checkpoint path independently passed 21/21 processes and cleared the exact MI-SI occurrence before guest continuation. `KernelAuthority` still prevents HostKernel block execution from also entering the guest RCP vector, and GuestKernel remains a test seam. Migrating each remaining managed source's acknowledge-and-post route independently and validating exact A/V cues remain open. The observed Mupen VI cadence conflicts with the public register formula and remains diagnostic, not timing-policy authority. |
| W03 | Exact A/V cue records | W00 | **Instrumentation implemented; live evidence pending.** Presentation schema v8 retains the v7 exact-cue contract binding `FN64_AV_SYNC_CUE_ID` to exact video occurrence and audio DMA/sample records, captures callback continuity generation, and emits a pair only while continuity remains valid. Final-source v8 serializer/join tests and the summarizer passed 10/10 fresh invocations; callback publication, nested phase unwind, and producer-stop-before-terminal-drain tests passed 20/20. Private two-cue smoke evidence remains required. |
| W04 | Supported PGO workflow | W00 | **Complete.** The reviewed `perf/pgo-workflow` mechanism supplies manifest-owned instrument/train/merge/use and ordinary builds, isolated targets, compatibility receipts, hostile content-free tests, and CI coverage; no raw ad-hoc flags or private route enters fn64. |
| W05 | First-active-DMA stream start | W03 | **Mechanism implemented; continuity correction incomplete.** A move-only active-DMA/payload authorization replaces the two-payload threshold, host preactivation moves `play` before the wall epoch, and schema v9 separates `play` return from guest-authorized delivery. Programmed PI timing passed a ten-process deterministic identity/count bar and reduced the startup maximum to 26.433--30.396 ms, but callback traces still recorded `1/0/2/0/0/1/2/0/0/3` underrun events. The remaining thread-6 checkpoint/receive population, not PI completion latency, is the next measured CPU target. |
| W06 | Exact-final CPU/GPU profile | W01, W03, W04 | **Schema v10 mechanism and first current-source live correlation complete; exact-final profile pending.** PMU inclusive/exclusive profile, GPU timestamps, presentation join, and per-mechanism cost table must come from the same final-source candidate and population. Schema v10 retains worker-thread CPU duration, per-callback underrun reason/depth/active-host-phase, VI/window spans, ordered content-free raw-DPC member workloads and DP_END steps, the publication cycle, the committed DP deadline, and its actual MI-DP completion joined by batch ID. A clean 1,200-pump run located three VI-phase underruns immediately after renderer completion and separated late audio admission from its approximately 0.1 ms execution cost. The new DP wire passed focused unit and threaded transactional integration tests; the silicon-vector tool now owns the default-ten counter-series gate but no hardware series supplies a measured workload-to-deadline policy. Prior final-source deterministic joins passed 10/10 and callback/teardown interleavings passed 20/20; the finalized source still requires the applicable bars, and exact-final PMU/GPU evidence remains required. |
| W07 | Digest-bound translated RSP experiment | W01, W02, W06 | Private artifact binds complete live IMEM generation, entry/resume, and overlay lineage; unknown images trap or loudly use the already-authorized accuracy fallback. Exact audio/event differential plus progressive A/B. |
| W08 | Device-resident RDP/coherence experiment | W01, W02, W06 | First-consumer proof, task/burst-resident target and TMEM, bounded readback, exact generation/checkpoint publication, GPU timing, and progressive A/B. Do not revive host-only ACFF admission. |
| W09 | Event-loop and presentation closure | W02, W03, W05, W06 | Every heavy wall gap classified among guest, render, GPU wait, present, OS scheduling, and audio callback; exact cue pace/phase and continuity measured over the visible route. |
| W10 | Visual differential closure | W02, W03 | Corresponding-frame evidence for red/fog, flames/filtering, and diagonal stripes against an allowed exact authority or black-box reference. Rendering fixes keep exact task/postimage gates and 10 clean runs. |
| W11 | Incremental optimization loop | W06 | One-hotspot candidates run through progressive replay policy; retained changes include focused tests, mutation/identity evidence, paired timings, and a fresh profile. |
| W12 | Final PGO and visible certification | W05, W07, W08, W09, W10, W11 | Fresh full-intro training and profile-use build from finalized clean source; 6,000-pump visible metrics, exact A/V cue verdict, visual gates, identities, 10 deterministic runs, and 20+ for every concurrency fix. |
| W13 | Handoff and durable docs | W12 | Update behavior docs in the same commits, run `scripts/lint-docs.py`, retain compact receipts outside git where required, and record remaining nonclaims or disproved hypotheses. |

### W10 visual differential and enhancement boundary

Visual comparison uses one manifest per source: original hardware capture,
black-box emulator, RT64, or fn64. The manifest retains the source class,
region, renderer and policy identities, active VI geometry, and capture-chain
transform. Private ROM and image material stays outside git. A source with no
exact guest-frame anchor is qualitative evidence only; video timestamps and a
similar-looking pose do not establish corresponding-frame identity.

The exact lane starts from the same admitted task batch and joins guest VI
cycle, presentation stage/generation, task/postimage identity, and the native
active-image crop before comparing output. It reports, separately:

1. exact pixel/hash agreement where an exact authority exists;
2. red/fog channel distributions and spatial error, flame edge/alpha area and
   repeated-tile periodicity, and the diagonal-stripe detector;
3. temporal persistence and change rate across adjacent corresponding fields;
4. CPU execute, GPU work, copyback, presentation, and total cost for that same
   task population.

An online video can reject a gross qualitative hypothesis, but compression,
scaling, deinterlacing, unknown emulator use, and unknown region/capture timing
prevent it from closing pixel or pace parity. Hardware capture or a verified
black-box oracle aligned to exact guest state remains the closure authority.

The current evidence narrows, but does not close, the flame defect. The exact
production capture proved that the affected textured triangles programmed
Bilinear filtering while the old CPU paths sampled one point texel. The
retained prepared sampler removed the repeated rectangular flame tiles in
exact fn64 frames and preserved an unaffected control frame byte for byte.
That establishes the old blockiness mechanism; it does not establish that the
remaining red intensity, mesh, or filtered output matches hardware. Likewise,
the exact fragment specializations are byte-equal to fn64's generic path, not
to silicon, so their differential excludes specialization drift without
promoting the shared arithmetic to an external oracle.

The next W10 discriminator is deliberately two-stage:

1. Replay the exact pre-red through red-onset task batch one member and
   checkpoint at a time through WGPU and the independent reference backend,
   retaining separate visible-color and hidden-coverage identities. The first
   differing member localizes RDP state, interpolation, sampling, blending, or
   checkpoint publication without relying on a similar-looking video pose.
2. Feed the identical live VI register snapshot, source bytes, and coverage
   state to both post-VI paths and compare their output identity. Matching
   pre-VI state with different post-VI output localizes VI filtering; an
   earlier difference keeps the investigation in RDP. Record the complete VI
   filter tuple because a STATUS change can alter that conclusion.

Build this discriminator by extending the existing `raw_dpc_replay` member
loop and per-member task receipt, not by adding a second replay authority. The
backend-neutral receipt needs target geometry plus separate SHA-256 identities
for visible bytes, canonical per-pixel stored coverage (`0` unknown, `1..8`
known), and the complete postimage. Concrete diagnostic accessors may expose
WGPU's resident target/coverage projection and the reference backend's hidden
sidecar without promoting either representation into `RenderBackend`.

Four authority gaps are explicit prerequisites rather than implementation
details: the current loader hardcodes XBUS input; its per-member reads come
from one pristine guest image rather than proven temporal payloads; current
dumps do not bind all VI registers and field state to the selected member; and
WGPU VI cannot consume its warm hidden-coverage registry. The measured WM2000
AA2/resample-only field can proceed through the VI comparison without that
last capability. AA0/AA1 must refuse exact post-VI closure until coverage is
plumbed into scanout. The reference `RawDpcBatch` remains a diagnostic
localizer, not hardware certification.

The qualitative reference ladder is original-hardware footage when its
capture chain is known, a black-box Mupen capture, the pinned RT64 comparative
lane, then fn64. A public online recording may supplement the first lane but
never substitutes for an exact guest-frame anchor. The same manifest format
and scene landmarks apply to every lane so region, aspect, crop, scaling, and
deinterlacing differences remain visible rather than being normalized away.

The faithful profile always executes the programmed RDP/VI semantics. A host
implementation optimization may ship there only when it preserves the exact
output and authority gates. A visual change belongs to an explicit typed
enhancement control instead. Aggregate `upgrade` or `remaster` profiles may
select such controls, but the resolved individual fields and complete policy
digest remain the evidence identity; no title-, scene-, address-, or texture-
specific flame exception enters the runtime. Presentation-only scaling,
deinterlacing, and color transforms stay distinct from semantic changes such
as higher-precision blending, non-RDP texture reconstruction, or altered
noise/dither so each can be A/B tested and disabled independently.

The implementation boundary is one canonical faithful target plus optional
host-only derivatives. Enhancements may consume typed semantic state or the
immutable faithful image, but may not mutate guest RDRAM, hidden coverage,
task/DP ordering, framebuffer-read inputs, or canonical hashes. Existing typed
`RenderRuntimePolicy` and its canonical digest are the aggregate identity.
Faithful resolves its fields explicitly to original resolution/aspect/refresh,
one-times scale, no MSAA, faithful enhancement modes, console emulation, and
shell zoom-fill disabled; overscan remains explicit. A remaster preset is only
a resolver for those individual typed fields and any new separately typed
flame reconstruction, color grading, or higher-precision blending controls.
Existing resolution, scaler/filter, aspect, internal-format, texture-LOD, and
presentation controls should be wired before inventing another family. Any
new control must name one mechanism such as presentation color transform or
non-RDP texture reconstruction; an aggregate remaster profile is only a named
selection of those independently digestible fields.

### Execution waves

1. W00 is the sole source-freeze gate.
2. W01, W02, W03, and W04 may proceed in parallel after W00 when their write
   sets are disjoint.
3. W05 follows the cue schema. W06 follows instrumentation and PGO readiness.
4. W07 and W08 are independent architecture experiments after W06. W09 can
   proceed once audio startup and joined profiling are available. W10 can run
   alongside those packages with separate capture ownership.
5. W11 consumes the exact-final profile and repeats until its acceptance bar
   is met or every sized candidate is rejected.
6. W12 is the convergence gate. W13 publishes only what W12 actually proved.

W01's runtime mechanism is retained in host-presentation schema v8. StartGo
creates a record only after retaining `(task_offset, admission_generation)`;
yield terminates that generation, while a resumed admission gets a new key and
an optional predecessor generation. HLE continuation and LLE raw-DPC ownership
are move-only, and raw completion joins the actual backend member mechanism.
This status does not claim a private-ROM run, population parity, cost
attribution, GPU timestamps, or a performance improvement; those remain W06
measurement work.

The schema-v8 summarizer labels its generic phase as an API-boundary residual:
it compares predicted cpal playback with window-present return and therefore
does not claim content A/V phase, physical display scanout, or acoustic output.
An exact sync claim still requires two or more separated externally identified
cue pairs. Its whole-trace ppm fit is likewise diagnostic, not a pace verdict.
For a single-trace verdict it divides the observed common emulated interval
into four equal, content-neutral partitions. A first partition whose OLS
rate-ratio interval disagrees with every later partition is reported separately
as startup or debt recovery; the remaining partitions must agree with each
other. The common interval must span at least 60 emulated seconds, and each lane
needs at least three observations in every partition. The summarizer also
refuses a verdict across telemetry loss or audio-continuity generation changes.
Missing monotonic audio-DMA anchor IDs are reported as expected sampling
coverage gaps because the shell retains the latest anchor at presentation
cadence; they are not diagnostic transport loss. Ready VI fields without a
successful exact-identity window submission are likewise reported as
presentation coverage rather than automatically invalidating a rate fit. The
OLS interval is a within-trace disagreement detector, not a calibrated
independent-sample population confidence claim; final pace still requires
repeated exact cue evidence under this plan's validation bars.

The first live v8 smoke trace demonstrates why that distinction is load-bearing.
Its all-overlap diagnostic was -686.3 ppm, but the first-partition catch-up,
disagreeing later partitions, and 9.856-second common interval make the pace
verdict `refused`. The 39 sampled-away audio-DMA anchors and three
ready-but-unsubmitted VI fields remain visible coverage facts, not refusal
reasons. Removing fixed amounts of startup changed the same trace's fit from
-686.3 ppm to values near zero, so no fixed warmup cutoff is promoted into
policy. Its stable -146.739 ms median remains only an API-boundary offset; no
exact cue was requested.

## Measurement loop

For every candidate, write the following before running it:

1. exact hypothesis ID and predicted affected metric;
2. source/binary/corpus identities and one control population;
3. correctness oracle and mutation that would make it fail;
4. fixed reject threshold and maximum process budget;
5. possible mechanism, visual, continuity, and instrumentation confounders.

Then run the smallest discriminator first. An obvious regression stops after
three processes. Ambiguous scouts reach balanced 2+2. Only promising work pays
the 6+6 timing and 10-candidate identity bar. Re-profile a retained candidate
before choosing the next hotspot. Do not aggregate away individual receipts.

## Orchestration target

The completed tooling should expose one content-free command that:

1. verifies a clean, frozen source and no competing Cargo/rustc process;
2. builds or selects the exact binary and records its digest;
3. runs trace/cue/profile/replay or visible populations under an explicit mode;
4. applies the progressive decision policy;
5. checks identities, continuity, trace completeness, and required run counts;
6. writes a path-free summary plus private mode-0700 raw artifacts outside git;
7. exits nonzero on missing evidence rather than reporting a partial success.

This is an orchestration layer over existing tools, not a second authority or
a title-specific runtime policy.

## Repository hygiene and resume rule

No ROM bytes, captures, screenshots, generated game content, private cue data,
or PGO profiles enter git. Before each commit, inspect the exact staged paths
and diff; every commit records measured evidence plus nonclaims and carries
no `Co-Authored-By` or `Claude-Session` trailers (see `AGENTS.md`).

At resume, read this document, run `git status`, verify W00's identities, and
start the lowest-numbered unblocked package. Update this document when a work
package changes status, a hypothesis is rejected, or an acceptance criterion
changes. Investigation transcripts belong in private receipts or historical
evidence docs; this file retains the current decision and the evidence needed
to reproduce it.
