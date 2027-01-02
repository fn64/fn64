# WM2000 exact compute-raster execution plan

Status: **Retired** by owner Decision #32 on 2027-01-02. The plan and
measurements below are historical. The opt-in triangle compute path and
its controls were removed after the 240-batch replay routed all 4,740
members through the CPU. The separate GPU tile rasterizer remains in use.

## December 5, 2026 WM2000 task replay

The 240-batch Studio guest-timing replay also permits a matched comparison
of task-compute settings during boot and the intro. Both runs reproduced
the same 240 guest interrupts and 240 submitted framebuffer hashes. The
recorded batches contained 4,740 members. The backend census attributed
all 4,740 to CPU in both runs, including the one requesting task compute.
The largest group (2,641) was rejected for program bits
`fc5196a3/112cfe7f/0008acef/00504240`. A separate 1,069 required unavailable
prior coverage with other-mode low `005041c8`. These are different program
states. The zero count applies to guest raster only, not enhanced 4× GPU
geometry. See `worker-state/join-replay/raster-comparison.json` and the
same-input publication experiment in `WM2000-TIMING-PERFORMANCE-CLOSURE.md`.

Batch 108 supplies a bounded retail fixture for the larger group. Its 24
captured command members (792–815) and 8 MiB RDRAM snapshot come from the
same admission. They reproduce the live command digest and the logical
payloads of all 1,396 declared guest reads, including their command moments.
All 100 triangles use the target program. This fixture needs three-nearest
filtering over an IA8 tile with an RGBA16 palette. The current compute
triangle shader point-samples. Keeping untouched pixels' hidden coverage
across publication is a separate requirement. Batch 108 sets the target,
fills its entire visible extent and loads the palette and sampled texture
region before the draws. For the trailing 60 textured rectangles, the current
wgpu executor derives memory coverage from resident RGBA16 color. Their
visible output can be compared across CPU and GPU trials. The same snapshot
cannot certify the physical hidden plane for later partial-coverage triangles.

On Metal, the shared three-nearest sampler used to reject a valid texture
sample when the unused diagonal corner was absent. It now fetches only the
selected three texels. The hardware-backed regression removes each of four
texels individually in each triangle half and at the diagonal, comparing
all successful colors to the prepared CPU sampler and checking errors for
every missing selected texel. This corrects the shared sampler without
admitting a new compute program. See
`worker-state/join-replay/batch108-audit/{facts,read-results}.json`.

The patched signed game reproduced both 240-batch histories' guest events
and submitted framebuffer hashes. The live 4× heartbeat at read 244 showed
two different hashes on repeat launches of the original binary, so that
heartbeat cannot identify a field for pixel comparison on its own. For two
frozen 4× fields (164 and 170 submissions), original and patched replays
matched byte-for-byte on the output image, guest RAM, ordered writes and
visual transcript. The renderer library suite with `host-gpu-tests` passed
1,771 tests (11 ignored). The sparse-corner regression passed ten separate
Metal runs. No frame-rate improvement has been measured for this change.
See `worker-state/three-nearest-game/field-replay/results.json`.

In a private Metal replay of batch 108, admitting its exact full-coverage
program with three-nearest sampling moved 21 of 24 members to GPU compute.
The final 8 MiB RDRAM image and all 2,649 ordered writes matched the CPU
baseline byte-for-byte. With capture disabled, six fresh processes per
setting each ran two warmups and twelve measured repetitions. The median
of process medians for the entire task fell from 13.434 to 12.239 ms.
Execution fell from 11.172 to 8.482 ms, while publication rose from
0.404 to 1.864 ms. These timings cover this task with color-only GPU
publication. They exclude hidden-coverage readback and live game pacing.
See `worker-state/three-nearest-game/compute-clean/results.json`.

The color-only candidate lost coverage information at all 21 compute
checkpoints. A second diagnostic shader exported the destination sample
count only when a pixel was actually written, including writes that left
the color unchanged. Its per-member write masks agreed at every pixel with
an independent integer evaluation of the 100 captured triangles' eight
sample positions. Comparing consecutive CPU checkpoints found 64 cells
where the CPU published a count of eight despite no triangle sample at
that pixel. Each cell had unknown prior coverage and lay in a declared
write range. Replaying the CPU's visible-bit reconstruction for unknown
cells within those ranges reproduced its full coverage plane at all 21
checkpoints. Across the checkpoints 86,115 CPU coverage changes left the
RGBA16 bytes unchanged. An RGB diff cannot identify these writes.

For a preservation check, the diagnostic build seeded the first published
color target with counts 5, 6 and 7 (38,400 cells each), all consistent
with its visible RGBA16 bit. The recorded command streams stayed identical.
Merging the measured GPU write deltas onto that seed reproduced every
cell of every CPU checkpoint across all 21 compute members. After the
last triangle, 9,631 unsampled cells retained their original non-full
counts. Guest writes and final RDRAM matched the unseeded retail replay.
The original capture lacks the hidden RDRAM bits needed to establish
physical counts for the 64 unsampled cells.
See `worker-state/three-nearest-game/coverage-proof/{result,edge-comparison,ranges}.json`
and `worker-state/three-nearest-game/coverage-seeded/result.json`.

A private backend then carried the GPU coverage results through its
actual publication path, including the CPU's existing treatment of
unknown cells in declared ranges. With both captured and synthetic
starting coverage, ten fresh GPU processes per input reproduced all 24
CPU color and coverage checkpoints, the ordered guest writes, the final
RDRAM and the visual snapshot responses. A separate timing build removed
all per-checkpoint file captures and the synthetic seed. Its sparse path
matched the captured-input write journal, RDRAM and visual responses in
ten further processes.

The same timing binary exercised all six permutations of three settings,
with two warmups and twelve measurements per fresh process. The entries
below are medians of process medians, in milliseconds. Sparse publication
uses the backend's existing exact journal ranges for the color and
coverage writes of each generation.

| Batch 108 on M5 Max | Execution | Publication | Complete task |
| --- | ---: | ---: | ---: |
| CPU | 11.734 | 0.557 | 14.387 |
| GPU, entire target per checkpoint | 9.925 | 2.757 | 14.948 |
| GPU, journal ranges per checkpoint | 10.312 | 0.557 | 12.926 |

The median process p95 for the complete task was 14.793 ms on CPU,
15.904 ms with full GPU publication and 13.996 ms with sparse GPU
publication. These are single-task replay times on the Studio. The
production program admission and the early-DMA setting remain unchanged.
See `worker-state/three-nearest-game/coverage-timing/{results,flake-check}.json`
and `worker-state/three-nearest-game/coverage-sparse/correctness.json`.

The signed experimental app passed the 240-batch boot/intro replay with
compute disabled. Enabling the candidate exposed a second bug beyond the
frozen fixture. In three launches the first rejected replay record was
batch 197 at guest cycle 688,011,940. The 53 command streams matched,
while the digest of the captured guest reads differed. A frozen replay
of batch 196 on the same input isolated two writes of the same incorrect
byte among 4,160 ordered writes. At pixel (172, 154), CPU RGBA16
`0401` became `0441` on Metal. All coverage checkpoints matched.
The differing byte also appeared in the next live RDRAM capture at
`0x3ebed9`.

At the affected triangle the interpolated texture planes were
`S=115728032, T=164113792, W=1074461696`. CPU and Metal selected raw
texture coordinates (3529, 5005) and (3529, 5004), yielding green texels
139 and 141. The exact scaled T quotient is 5004.999951395196, inside
the binary32 rounding interval for 5005. The previous shader subtracted
one from an integer GPU result whenever the exact quotient was below it.
Removing just that adjustment in a diagnostic build reproduced all 4,160
writes and the full postimage. This isolates the cause for this pixel.
See `worker-state/coverage-live/frontier.json`.

The shared compute shader now determines whether the exact ratio falls
below the midpoint between the candidate integer and the preceding
binary32 value. A direct Metal regression reproduced 5004 before this
change and matched the Rust CPU conversion for 745 different signed input
pairs afterward. The test passed in ten fresh processes. The host-GPU
renderer suite passed 1,772 tests with 11 ignored. With this correction,
the experimental GPU backend reproduced the CPU journals, postimages,
reported color and coverage checkpoints in both frozen tasks (108 and
196). See `worker-state/coverage-corrected/frozen/{frozen108,frozen196}.json`.

Repeating the three-setting batch 108 measurement after the coordinate
correction gave 14.519 ms CPU, 13.602 ms full-target GPU publication, and
11.523 ms sparse GPU publication. These are complete raw-task medians
with enhanced presentation disabled. See
`worker-state/three-nearest-game/coverage-timing-corrected/results.json`.

The corrected signed Studio app matched all 720 guest events for each of
the two recorded histories, including every one of the first 240 submitted
framebuffer hashes per history. In both runs the compute census attributed
2,641 of 4,740 raw members to Metal and 2,099 to CPU. A 4,300-pump visible
4× run continued into the match and passed the existing playback gate.
It reached controller read 1,574, averaged 59.812 host pumps and 30.445
distinct enhanced fields per second, and recorded zero audio underruns or
dropped slots. Its longest pump interval was 51.719 ms. The first 240
batches had their recorded host-poll outcomes enforced. The rest of the
match used ordinary worker polling. The admission and sparse GPU
publication were enabled only in this diagnostic app.
See `worker-state/coverage-corrected/game-results.json`.

The same-binary CPU match control also passed, reached read 1,574 and
recorded zero audio underruns. Its longest pump interval was 53.995 ms
and it delivered 30.158 distinct enhanced fields per second. One pair
does not establish a change in the frequency of long stalls. The match
gate also missed a loss of enhancement earlier in the intro. At controller
read 244 in the same recorded history, the CPU run had 75 eligible fields
and 70 enhanced fields. The compute run had zero of either. A frozen
presentation comparison applied the same captured VI configuration to
batch 196 in both modes. Native post-VI bytes matched. CPU guest raster
delivered the 2560×948 image and compute returned no enhanced image.
The native reference for this diagnostic field was generated by the
CPU replay. See `worker-state/coverage-corrected/playback-pair.json`
and `worker-state/coverage-corrected/field-probe/before.json`.

Deferred compute completion now hands the presentation stage its ordered
triangles and per-draw texture memory when enhanced geometry is requested.
The diagnostic draw queue skips these already-rasterized members. A
two-member regression loads texture memory in the first member and draws
from it in the second, before publication. Both draw into disjoint screen
regions. Its 2× pixels and guest output match the CPU path, and the
compute path issues no duplicate diagnostic draw. The batch keeps its
prepared presentation inputs local until its last fallible check succeeds.
A second regression forces a late diagnostic failure after compute and
CPU draws and verifies that neither geometry nor color publication is left
pending. Both tests passed ten fresh processes. The final renderer library
suite passed 1,774 tests (11 ignored).

Repeating the frozen batch 196 comparison with that fix restored the
2560×948 image. The field comparison receipt records matching RGBA8
digests for the CPU and GPU paths. Native output also matched.
The same presentation configuration on batch 108
remained ineligible for enhanced output in both paths. See
`worker-state/coverage-display/field-results.json`.

On the final private build the first 240 guest interrupts and submitted
framebuffers matched both recorded histories. At controller read 244 the
GPU playback had submitted 112 enhanced 4× fields in each history. All
three 4,300-pump windows reached the match, but all three failed at least
one existing playback budget.

| Final signed build on Studio | Longest pump interval | Maximum start debt | Missing audio at 48 kHz stereo |
| --- | ---: | ---: | ---: |
| CPU control | 54.90 ms | 86.95 ms | 18.65 ms |
| GPU | 115.91 ms | 1,828.90 ms | 1,756.06 ms |
| GPU repeat | 74.68 ms | 149.70 ms | 81.65 ms |

The longest interval in the first GPU run included 108.37 ms waiting on
the DMEM dependency and 0.25 ms presenting. The worker occupied 118.43 ms
wall time and accumulated 2.90 ms on its own thread CPU clock. The GPU
repeat's longest interval included a 44.34 ms DMEM wait and a worker
completion of 96.99 ms wall and 4.44 ms thread CPU. The first GPU run
also overlapped other host activity, including a separate Xcode build.
These observations identify where the game thread waited. They
cannot apportion all remaining worker time among device waits, other
threads and host scheduling. The experimental program stays out of the
default runtime.
See `worker-state/coverage-final/{match-comparison,longest-joins}.json`.

The local Rust runtime captured 133 consecutive render submissions from a
match, ending at FullSync. The preceding 20 submissions initialized renderer
state. Of the measured submissions, 95 carried 722 triangles using
`fc15fe2b/fffff3f9/0008acff/0f0a7008`. On an Apple M5 Max, 12 fresh CPU
processes produced the same guest output. Median execution took 6.504 ms and
the complete replayed task took 9.739 ms, excluding process setup and priming.
Turning on task compute sent zero of those 133 submissions to Metal.

An earlier 19-submission task exposed an error in the opt-in replacement
for `fc5196a3/112cfe7f/0008acef/005041c8`. Metal handled 12 submissions.
The two paths issued writes in the same order to the same addresses and
lengths. Payloads differed in 1,391 of the 8,508 writes including priming,
and the final 8 MiB RDRAM images differed in 4,163 bytes. In packet 735,
pixel (0, 18) differed in the coverage bit and pixel (97, 23) differed in
RGB. This mode uses image read, coverage wrap and color-on-coverage.
The CPU uses the resident physical sample count to decide whether to update
RGB. The color-only GPU checkpoint lacks two of those three coverage bits.

The replacement now refuses modes that need the prior coverage count and
keeps that count when a CPU draw follows a declined replacement request.
The 19-submission task then ran entirely on the CPU. For each fixture, ten
fresh CPU runs and ten fresh compute-enabled runs matched the original CPU
write transcript, final memory image and visual observation file. All 133
match submissions yielded exact color and coverage snapshots. The earlier
19-submission task reported incomplete coverage in both configurations.
An independent Metal strip test distinguished two covered samples from four
under the match program's opaque texture input. A general accelerated
replacement still needs correct filtering and a way to carry physical
coverage between draws.

The match combiner selects texel RGB multiplied by interpolated shade alpha
and passes through texel alpha. Its Rust specialization retained the existing
sampler, blend and coverage operations. All 65,536 channel and shade-alpha
pairs matched the generic evaluator. In 32 interleaved blocks of fresh
processes the before/after median task execution times were 6.478/6.374 ms.
The corresponding whole-task medians were 9.598/9.616 ms. This fixture
establishes byte equivalence and leaves the effect on whole-task time within
the observed variation.

The rebuilt native game completed a 7,400-pump controller replay with 3,682
drawn-frame intervals. Frame work had a 20.79 ms p95. The wall-clock interval
between swaps had a 34.05 ms p95, 50.16 ms p99 and 750.30 ms maximum.
Thirteen of fourteen pump intervals longer than 100 ms spent more than half
their time inside presentation. The longest pump interval spent 4.96 ms in
game work and 593.36 ms in presentation. The final audio heartbeat reported
428,990 underrun sample slots and zero late callbacks. Of 58 comparable
sampled swap hashes, 57 matched the earlier visually inspected match run.
Swap 1200 matched the earlier timed run, whose hash at that point also
differed from the visually inspected run. Fresh code generation into a
different directory produced 65 identical Rust files, an identical Cargo
manifest and an identical gap report.

A private 4,200-pump follow-up timed field preparation, texture upload,
surface acquisition, command encoding, submission and presentation. The
Apple M5 Max Metal adapter presented 2,574 times including prewarm and
returned `Occluded` on 1,686 acquisitions. All 34 sampled swap hashes
matched the same window of the previous run. The longest presentation in
the follow-up took 12.87 ms. The earlier window had eight presentations over
100 ms. A later visible-window run isolated that stall.

### Visible-window pacing and audio

The Metal drawable acquisition in a 4,600-pump run took 1,002.53 ms.
The subsequent queue submission took 0.038 ms. The stall was at pump 20,
before the usual 60-pump warmup. The shell now acquires one drawable at a
time on a worker. A busy surface can miss a host presentation while the
guest continues running. AppKit visibility and resize events stay on the
main thread. The shell records a submitted field only after queuing it.
Consecutive identical cropped VI images can reuse that submission.

In a controlled one-second drawable hold on the same WM2000 input route,
the blocking build advanced zero guest fields and zero AI buffers. With
worker acquisition, fields advanced from 122 to 184 and AI buffers from
112 to 170 during the hold. A separate resize, hide and reveal run with
Apple's Main Thread Checker enabled completed without a checker report.

Two 7,400-pump match runs kept the real window visible and sampled Cocoa
visibility every second. Times below measure intervals between guest
fields. Audio counts are cumulative empty output sample slots at the last
heartbeat. At 48 kHz stereo, 96 slots are one millisecond of output.

| Run | p95 | p99 | Longest | Gaps over 100 ms | Longest shell presentation | Empty audio slots |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Visible match | 17.64 ms | 18.23 ms | 71.19 ms | 0 | 2.27 ms | 1,986 |
| Visible match with phase timing | 17.66 ms | 22.10 ms | 119.27 ms | 1 | 1.17 ms | 6,264 |

The first run submitted 3,454 fields and suppressed 3,743 identical
post-VI images. Nine presentations found the surface busy. Both runs still
had audio gaps. In the phase-timed run, the longest guest-side join
lasted 109.57 ms. The guest waited for the previous graphics task to
release shared RSP state. Preserving the ordering of that task and its
published writes is part of the correctness gate for further optimization.
The earlier 428,990-slot result came from a different window run.
The private `2026-12-05-pacing` directory retains the controller route
receipts, stage timings, visibility samples and field series.

`tools/summarize_wm2000_pump_census.py` reports guest-field intervals and
game-swap intervals separately. In the first run above, two of the 3,654
swap intervals exceeded 100 ms (184.20 and 279.26 ms). The last observed
audio heartbeat was at swap 3,638. It reported 1,986 underrun sample slots
and zero dropped sample slots, equivalent to 20.69 ms of empty stereo
output in total. The report retains the observation point and distinguishes
missing audio telemetry from a measured zero.

The packaged game also ran the route through its public
`--controller-replay` option. The port consumed inputs at completed Joybus
reads. An F2 capture showed two wrestlers in the ring, health bars and a
running 01:01 clock. This heavily instrumented run included concurrent
development work. It isolated an expensive completed task at pump 2459:
the pump took 475.94 ms, the graphics worker spent 471.98 ms in execution
and CPU fallback members accounted for 471.92 ms. The existing hot-member
selector attributed zero time at that pump. The 7,400-pump run had 20
intervals over 100 ms and its longest shell presentation took 1.17 ms.
Use uninstrumented visible runs for the normal-play pacing gate.

A separate 3,300-pump native run recorded the slowest CPU member of each
completed graphics task whose CPU members took at least 35 ms combined.
Of 31 such tasks, 29 named the same draw state
(`fc15fe2b fffff3f9 0008acff 0f0a7008`). The most expensive had
128.164 ms of CPU-member work, including 60.977 ms in a five-triangle
member. The private `2026-12-05-pacing/retail-cpu-members-3300` run
retains its submission hash and timings for targeted replay.

The 29-member real task exercised a specialized CPU blender. Across 48
paired release replays, median CPU execution fell from 7.895 to 6.642 ms and
whole-task time from 10.017 to 8.799 ms. Ten replays preserved the ordered
guest writes, resident coverage and full RDRAM image. See
`acff-cpu-profile-8mtokud4/final-bench.json` in the private task evidence.

The stereo resampler now computes each filter coefficient once for both
channels. A twelve-second recording from each native binary produced identical
guest PCM and identical host PCM (1,152,000 output sample slots). Replaying the
recording in ten counterbalanced release pairs reduced median resampling time
from 249.53 to 126.20 ms. The recordings and timings are in
`2026-12-05-pacing/audio-sinc-ab`. Device startup accounts for the first
callback's requested sample slots separately from its playback reserve.
Later starvation remains visible in the underrun counter.

For these checks, use a fresh `raw_dpc_replay` process per lane with
`FN64_RAW_DPC_REPLAY_TASK_BATCH=1`, `FN64_RAW_DPC_REPLAY_WARMUP=0` and
`FN64_RAW_DPC_REPLAY_REPEAT=1`. Point `FN64_RAW_DPC_REPLAY_WRITES`,
`FN64_RAW_DPC_REPLAY_POSTIMAGE` and `FN64_RAW_DPC_REPLAY_VISUAL` at
separate private output files. Compare the ordered guest writes, final RDRAM
and the per-publication device-color and physical-coverage observations.
Check the reported compute member count before attributing results to the GPU.
A visual observation can return an explicit reason exact coverage was unavailable.
Each lane reads the same frozen RDRAM image. Proving the original live
texture inputs also requires comparing each deferred read against its RSP
DMA epoch.

The public libultraship renderer guide describes submitting the display list,
doing CPU work such as audio, then waiting for vertical sync. This suggests
measuring those three intervals separately in fn64. The raster experiments
above use fn64's own Rust CPU oracle, existing shaders and private captures.
[libultraship frame loop](https://github.com/Kenix3/libultraship/blob/759b13401cd6903daa67a00a753066f791622e78/docs/FAST-RENDERER.md)

### Display resolution and black-box comparison

WM2000's match target is 480×240. fn64's cropped VI capture is 639×237,
which the shell fits to a 4:3 viewport. At a 1280×960 presentation size the
default nearest-neighbor sampler gives each source row about four display
rows. The Video tab's Sharp/Smooth choice controls that last sampling step.
A Metal readback of two black and white texels at four output pixels measured
red-channel values of `[0,0,255,255]` and `[0,137,225,255]` respectively.

Mupen64Plus 2.6.0 with the Rice OpenGL plugin ran the same ROM on the M5 Max.
Both runtimes reached the same static copyright screen and a Steve Austin vs
Steve Austin match at 00:16. The emulator capture is its 640×480 window.
The different input timelines placed the match cameras at different distances.
The static screen is the repeatable comparison for text and placement.
The private `2026-12-05-video-settings/emulator/comparison.json` records
the ROM identity, renderer settings, input routes and image digests.

The wide-camera unshadowed mat had median gray 144 in fn64 and 148 in
Rice, with black margins at zero in both. On the entrance platform the
direction reversed: a left-hand patch averaged RGB (178,179,170) in fn64
and was uniformly (142,146,126) in Rice. Neither capture is calibrated
original-console output. Keep the default combiner, lighting and VI gamma
under game control. Compare a fixed pose and camera with known VI settings
on original hardware before changing the native brightness baseline. An
enhanced render should preserve interior material colors when it increases
the spatial sampling density. Nintendo documents the game's control over
gamma and the risk of applying the correction twice.
[Nintendo Programming Manual, Video Interface](https://jrra.zone/n64/doc/pro-man/pro30/30-01.htm)

The Rust raw-DPC replay also renders contiguous raw triangles on a shared Metal
attachment. For the frozen WrestleMania 2000 capture, packets 72,896–72,898
primed the RDP and TMEM and filled the native target black. Packets
72,899–73,048 then drew 1,154 triangles over the same 480×240 color image at
`0x38f800`. They used draw order for occlusion. This window contains no
texture rectangles, fills, target changes or depth-enabled draws. The standalone
replay takes `--geometry-span <1|2|4> <new.ppm>`, with
`FN64_RAW_DPC_REPLAY_WIDTH=480`, `FN64_RAW_DPC_REPLAY_HEIGHT=240`,
`FN64_RAW_DPC_REPLAY_PACKET=152` and `FN64_RAW_DPC_REPLAY_WINDOW=150`.
It seeds the color attachment from the guest image after prefix publication.

The perspective vertex decoder emitted whole texels while the Metal fragment
sampler consumed S10.5 coordinates. Correcting that conversion restored the
crowd, wrestler clothing, apron lettering and shadows. Against the same native
endpoint, 1× mean absolute RGB error fell from 35.81 to 5.87 on a 0–255
scale. Exact RGB matches rose from 6,495 to 55,667 of 115,200 pixels.
At 1920×960, 61,523 guest pixel footprints contained varying color inside
their 4×4 samples. Two separate 4× processes produced identical RGB output.
All three scales matched the frozen native 758,599-byte ordered-write
transcript and final RDRAM. The private receipt records both SHA-256 digests.
The replay uses one frozen image for all deferred reads.
Private native and enhanced comparisons are in
`2026-12-05-wm2000-task/geometry-span-wuog8pyv/geometry-verification.json`
under the verified-runs directory. The next four packets (73,049–73,052)
apply a white fade with 60 fill rectangles and change 229,920 of the target’s
230,400 bytes before the game binds its other framebuffer.

A later offscreen run of the linked fn64 game captured a complete match field.
Packets 111,219–111,382 bound the 480×240 RGBA16 image at `0x3c7c00`.
Three tasks ended at packets 111,247, 111,376 and 111,382. The first task
cleared the target in 60 strips and drew 113 triangles. The second drew
1,047 triangles. The last drew five CI8 clock rectangles and eight triangles,
changing 3,806 RGB pixels within guest coordinates (47, 202)–(428, 223).
The GPU diagnostic rendered all 1,160 arena triangles on a 1920×960 target.
It rejected the first clock rectangle at packet 111,379, byte offset 448.

The native replay matched all 230,400 bytes of live guest color after the
first task and again after the last. Pump 3552 scanned that target from
`VI_ORIGIN=0x3c7fc0` and delivered a 640×237 post-VI field showing both
wrestlers, both health bars and 00:06. Replaying packets individually and
through the task-batch API produced identical ordered writes (9,487 records).
Live and replay visual checkpoints reported unknown hidden coverage at 161
members and no published target at the other three. The native image and
comparison receipt are retained in
`2026-12-05-wm2000-task/hud-field-offscreen/hud-field-verification.json`.
The subsequent `--geometry-span` replay retained command-local TMEM and
submitted all 1,178 triangles, including both halves of each clock rectangle
and the eight later HUD triangles, to one ordered GPU field. Its 480×240,
960×480 and 1920×960 images each matched the same-scale individual-packet
render byte for byte. Every scale retained the frozen native ordered writes
and all live guest target bytes. At 480×240, white clock pixels overlapped
the native clock at 238 of 249 pixels in the union, and each green health
bar overlapped at 124 of 160. The whole-field mean absolute RGB difference
was 10.02 on a 0–255 scale. The production post-VI API separately replayed the three original task
publications and selected the same VI origin using the captured registers
and retrace cycle. All 606,720 native field bytes matched the live recording;
the enhanced fields measured 1280×474 and 2560×948. The private comparison
and receipts are under `hud-field-offscreen/replays/third-hud-IgiC1S`.

The initial post-VI compositor kept every native pixel's mean within 0.5
per channel. That preserved the original staircase on high-contrast edges:
in the 00:02 widescreen field (read 1260, swap 1326), the outer ring rope
deviated from a straight line by 0.354 native pixels RMS at Native, 0.464
at 2× and 0.507 at 4×, measured at red minus green = 24.

The enhanced compositor now uses GPU sample positions at boundaries where
the local native colors match the rendered materials or a VI-filtered blend
of them. Each such output sample uses an observed neighboring native RGB
color and the source pixel's alpha. Elsewhere the original mean-preserving
rule applies. The fixed-pose grader fits the outer rope at three chroma
thresholds and checks its centerline stays within one native pixel. The
2× and 4× checks require at least 20% and 35% lower edge deviation,
respectively, at all three thresholds. Fresh packaged-game captures measured
0.252 native pixels RMS at 2× and 0.168 at 4× at threshold 24. Both retained
the native post-VI and RDRAM hashes for the original and widescreen cameras.
The captures and grader results are in `installed-native/edge-pair-2x`
and `installed-native/edge-pair-4x`.

The first window implementation waited for GPU readback during the guest
retrace. A fresh process returned the captured field in 94.42 ms at 2× and
101.05 ms at 4×. Moving this work onto a separate worker reduced that same
call to 1.44–1.47 ms. The archived native and enhanced images are
byte-identical across the two execution paths. These isolated timings
measure latency at the guest boundary. The live window gate separately
checks enhancement delivery, host cadence and audio.

The worker can replace a pending job. It keeps two finished results in order
so a fast second job cannot overwrite the first between window reads. A third
evicts the oldest. Diagnostic capture can take either by exact native identity.
The player leaves early results in the queue. It shows the first original
right away, then displays the preceding field at each new retrace. It matches
the enhanced result to the original by the original's storage identity. A
gap, resize, camera change or setting change discards incompatible work.

The shell starts sharpening after eight consecutive on-time results. A late,
unsupported or refused result returns to original pixels at once. Recovery
requires 120 consecutive on-time results. Another miss within 120 enhanced
fields doubles that requirement up to 480. A stable run restores the 120-field
threshold for the next recovery. A successful state load, undo or redo
discards the queued original and restarts the eight-field warm-up, even if
the next retrace looks continuous. These are presentation policy choices in
`geometry_playback.rs`. They do not change guest timing or the chosen scale.

The shell pairs the selected post-VI fields before delivery to the window
so a missed redraw cannot lose the other half of a picture. At a unit Y step,
a two-half-line difference in vertical start shifts the later field down one
row at native density, two at 2× and four at 4×. At a double Y step the
offset halves. Native output then interleaves the two originals in a
double-height texture. Enhanced output uses the current field alone. The
first field after a load, gap or incompatible mode change stands alone.
The window applies the same placement to host bytes and device copies.
The original VI images, frame dumps and guest hashes stay upstream of this
operation. See [hardware ambiguity 32](../HARDWARE-AMBIGUITY.md#32-interlaced-vi-placement-on-a-progressive-display).

The final `fn64-geometry-playback` line counts quality `switches` across
`shown` successful game-surface submissions. Divide the changes by elapsed
play time for switches per second. `unavailable`, `late`, `rejected` and
`warming` count original selections due to an unsupported offer, no matching
result at the deadline, a rejected result and recovery respectively.
`finished` counts successful worker publications. `ready_overwrites` counts
images evicted by a full queue while their scene and settings are still
current. `finished_unshown` subtracts distinct enhanced
submissions from publications, so it includes warm-up, stale and still-queued
images at exit. The original may still show the same game content.

In the WM2000 player, F3 opens the in-game HUD. Select Native, 2× or 4×
under 3D resolution. Select Original 4:3 to disable the widened camera, or
Widescreen 16:9 to restore it. With the HUD open, an unbound F4 cycles the
available resolutions. The readout shows the selected scale alongside the
current image dimensions and active camera. Menus can show Native while
2× is selected. Video settings also offers these controls before play and
saves the HUD visibility preference.

### Animation interpolation experiment

Private capture `hud-field-offscreen/third` contains successive 640×237
fields at guest swaps 1441 and 1442. Their post-VI images differ at 921
pixels. Comparing the two begin-of-pump memory snapshots matched 53
draws by a unique vertex-load and display-list key, exact vertex bytes,
and the expanded triangle command stream. Eleven draws moved, covering 334
referenced vertices. A deterministic offline wireframe places one
21-vertex mesh halfway between its measured clip-space endpoints. The
checker rejects a skipped delivered field.

Pumps 3552 and 3553 expose the alignment hazard directly. The two complete
post-VI images have identical SHA-256 digests, while 26 of 55 matched
draws have moving vertices in the corresponding RAM snapshots. A change
in RAM alone cannot authorize visible motion. A repeated VI scanout can
also be the ordinary gap between two 30 fps poses: with confirmed
bracketing poses, that gap is exactly where interpolation belongs.
Stationary authored poses and repeated scans of a single source frame
require separate evidence.

Task descriptors and root lists changed during the measured pumps.
Begin-of-pump memory alone cannot prove which geometry a particular RSP
task consumed. A second capture armed at task execution recorded the DMA
bytes and matched the independent DPC submission bytes for two tasks
(129/129 and 130/130 packets). Following the color target into the VI
origin bound the tracked mesh to generations 1629 and 1631. Generation
1630 repeated the first image exactly. All six native VI images also
reproduced from the recorded registers and physical memory. The tracked
mesh has 28 source triangles at both endpoints but emits 17 and 15 RDP
triangles. Matching draw packets by ordinal would lose that distinction.
Camera cuts, topology changes and ambiguous mesh identities require
native fallback. Guest timing and samples, endpoint pixels, overlay
stability and distinct on-time intermediate submissions are separate
checks. The installed HUD build has no motion interpolation setting.
Private measurements and the wireframe are in `2026-12-05-boot33/motion/`.

The selected motion policy buffers up to one source pose and samples at
the display timestamp. The renderer settings already distinguish original,
display and manual refresh rates. A private offline check interpolated the
same 21 vertices across the recorded 3,134,084 CPU cycles (33.430 ms)
at 60000/1001, 60, 90, 120, 144 and 240 Hz, and at four irregular refresh
times. Each result stayed between the same endpoints in time. Both endpoint
projections and both complete sets of sample hashes reproduced exactly.
These are computed poses; sustainable refresh requires timed live submissions
at the requested resolution. For the later execution-time capture, run
`python3 tools/check_wm2000_motion_sampling.py CLIP_PAIR --hz 60000/1001 60 120 144 240`.
It keeps a shared display-clock epoch across intervals, accepts irregular
refresh times via `--at-cycle`, and checks the source mesh before sampling
homogeneous coordinates. Two runs produced identical projected vertex
digests for the authenticated mesh. The capture is `motion/live/clip-pair.json`
and its sample receipt is `motion/refresh/authenticated-1.json`.
A repeat using the same display-clock origin also covered 90 and 165 Hz.
Across this particular source interval, 120 Hz yielded four distinct interior
projected poses, 165 Hz yielded six and 240 Hz yielded eight. Both complete
receipts were byte-identical (`worker-state/refresh-repeat-{1,2}.json`).

Re-executing the two captured RSP tasks reproduced their complete original
graphics command streams (182,160 and 182,000 bytes). Substituting only the
tracked mesh's 64-byte transform in the first task reproduced the second
mesh's 15 triangle packets exactly. Sampling that transform at quarter,
half and three-quarter times emitted 17, 17 and 16 triangles. A sample one
144 Hz tick after the first pose also produced distinct triangle bytes.
The microcode recomputed clipping and culling on each run. At native size,
the 144 Hz tick, quarter and half poses shared a coverage mask one subsample
away from the first endpoint. At three quarters, 24 subsamples changed.
Two executions produced identical `results.json` and `coverage.json` in
`motion/live/intermediate/{experiment,lead-repeat}/`.
This covers one moving mesh. Scene-wide identity, occlusion and live
presentation pacing still need separate checks.

To qualify Match display on a 120 Hz screen, replay the same match with
original motion and enhanced motion. Compare the guest event sequence,
native endpoint images and audio samples. Count distinct intermediate images
that reached presentation on time during moving shots and record their actual
display timestamps. At fixed 120 Hz each display interval is 8.33 ms.
Evaluate stalls, consecutive missed intervals, and audio loss across the
whole match. Repeat those checks for each render scale advertised as smooth.

### Enhanced playback validation

A visible 2× run exposed a gap in the replay gate. The player submitted 739
enhanced images during startup, then submitted zero more between controller
reads 1281 and 1565. In wide matches WM2000 can put all 60 framebuffer clear
strips and the first world triangle in one packet. The planner preserves the
target during a fill. Treating those reads as texture feedback rejected the
complete packet. The fixed renderer recognizes the pre-draw clear and keeps
the packet intact. Genuine target reads through TMEM remain excluded. The
real 170-packet field at read 1306 matched all 701,335 bytes of ordered
writes, the entire 8 MiB RDRAM postimage and all native VI pixels at both
enhanced densities. Artificially splitting the packet changed seven native
coverage bits. See `late-geometry-ow0uk13g` in the private task evidence.

On a separately retained 1,178-draw match field, batching immutable uploads
and reusing their bind groups reduced the warmed geometry raster and readback
median from 49.47 to 9.21 ms at 2× and from 53.38 to 12.87 ms at 4× over
eleven calls per scale. The before/after color, depth and sample-status
buffers were byte-identical. The timing receipts are in
`hud-field-offscreen/geometry-perf/timing-comparison.json`.

Three separate visible app launches each ran the 4,300-pump retail match
schedule with the same signed runtime and zero audio loss as the gate budget.
Final callbacks reported zero empty or dropped sample slots in all three
runs. The window checker also requires the requested density on successful
submissions, distinct field identities, changing submitted pixels and
continuous match visibility.

| Resolution | Guest fields/s | Longest host field interval | Distinct enhanced fields submitted during measured match |
| --- | ---: | ---: | ---: |
| Native | 59.80 | 64.07 ms | — |
| 2× | 59.80 | 63.63 ms | 1,415 |
| 4× | 59.81 | 58.21 ms | 885 |

The run starts at boot and includes the transition into the fight. Guest
swaps run at their own cadence. All three modes produced 13 different
submitted crop hashes at 13 match heartbeats. One earlier 4× run had a
2.13 ms audio shortage near swap 1208. A prior trace at the corresponding
scene found a 67.38 ms interval between host PCM submissions. The final
receipt and camera, visibility and audio counters are in
`2026-12-05-widescreen/installed-native/native-quality-release-playback/verified.json`.

A 7,400-field 4× run with that runtime caught a second audio shortage, all
456 sample slots (4.75 ms) between swaps 300 and 360. The clean and failing
4× runs started this interval with 3,576 stereo frames buffered and delivered
the same 111 guest audio buffers. Host scheduling debt peaked at 13.34 ms in
the clean run and 59.02 ms in the failing one. The device consumed one more
512-frame callback in the failing interval. Its final counters showed no
contention or dropped samples. The private log and grade are in
`installed-native/installed-quality-long-4x`.

The startup reserve now covers 75 ms after the first callback, bounded by
ring capacity. At 48 kHz the extra nominal reserve is 720 stereo frames.
A regression exercises seven consecutive 512-frame device requests across
a producer delay. The old reserve left 1,376 sample slots empty in that
test. Playback starts one callback (10.67 ms) later on the archived device
schedule. The local `verify` gate includes this longer 4× run and rejects
a shortened recording or any missing or dropped sample slot.

With that reserve, separate visible launches completed 4,300, 4,300 and
7,400 fields at Native, 2× and 4×. Each measured 59.81–59.82 host fields/s
and zero missing or dropped audio slots. The longest host intervals were
61.05, 61.17 and 58.63 ms. In the measured fight, 2× delivered 1,414
distinct enhanced fields (57.43/s), and 4× delivered 2,416 (31.62/s).
The local rate budgets of 48/s and 28/s leave room below the observed
throughput on this Mac. Each counts a distinct successful submission;
re-presenting a held field cannot raise the count. In the earlier 4× log,
substituting total submits for unique fields inflated the result from 36.00
to 59.75/s. The grader rejected it because distinct submissions exceeded
the number of newly selected fields. The final report is
`installed-native/native-quality-runway-playback/verified-with-field-rates.json`.
A second 7,400-field 4× run from the installed app measured 59.82 host
fields/s and 33.26 distinct enhanced fields/s, with a 60.44 ms longest
interval and zero missing or dropped slots across 11,589 device callbacks.
See `installed-native/installed-75ms-long-4x/verified.json`.

## 2026-12-05 WM2000 camera and HUD at 16:9

The measured NWXE revision builds a float perspective matrix at guest
address `0x8005aa40`. The private comparison receipt below records the
cartridge SHA-256. The generated function at `0x80030b40` divides the vertical field-of-view
factor by the aspect argument at `0x80030bd8` and writes the horizontal
factor at `0x80030bfc`. Two resident camera callers load 4:3 at ROM offsets
`0xe21c` and `0xe438`. A third caller takes an aspect argument. A probe
executed the original linked Rust function with RDRAM from packets 740
and 72970. At 4:3 all sixteen words matched the matrix in both snapshots.
At 16:9 only the horizontal factor changed, from 2.5319574 to 1.8989682.
The vertical factor was 3.3759434 in all four executions.

Two private ROM copies exercised the geometry on Mupen64Plus 2.6.0 with
Rice. Both booted from reset with matched cartridge profiles, empty SRAM
and the same input schedule. At frame 6630 the clock read 00:16. Changing
the two resident camera constants preserved the wrestlers' proportions
and revealed barriers, crowd and signage to either side. Against the
640×480 original, the centered 4:3 portion of the 960×540 image had mean
absolute RGB error 2.962/255 over the upper 396 reference rows. A
full-width stretch comparison gave 38.492/255 over the same rows.

The second copy also widened the logical horizontal bounds from 0..480
to −80..560 at seventeen verified orthographic calls to `0x800308c0`.
Fifteen callers copied the original left bound into the bottom bound and
needed that bottom value retained at zero. The left health meter measured
41×8 pixels at 640×480, 62×9 with the camera change alone, and 46×9 with
the orthographic change. Its final width and height match the 1.125×
increase in display height. The upper 960×460 pixels and the central
180×50 timer region were byte-identical between the two wide runs. The
timer follows a separate draw path. The legal
screen at frame 30 and roster at frame 360 also matched across the two
wide runs. This establishes the camera and meter on one match camera.
Additional camera angles, independent object culling, menus and end-to-end
fn64 presentation still need their own comparisons.

The native capture at pump 3603 identifies that separate timer path. The
guest function at `0x800e91e4` formats five glyphs and calls the sprite
builder at `0x8000ef44`. Their screen X positions are 204, 219, 232, 245
and 260. Each glyph covers a 16×16 rectangle beginning at Y=208. Replaying
the original generated builder on real match RAM gave the same command
layout for all ten digits and the colon. The title profile checks that the
submitted GBI list calls all five glyph lists, scales each rectangle around
the screen center, and adjusts its texture step to retain the full glyph.
The first trial placed two glyphs at X=224.25 and 243.75. The task
renderer could not declare their framebuffer writes and stopped at the
second rectangle. Rounding the left edges to the nearest guest pixel gave
X positions 213, 224, 234, 244 and 255, each with a 12-pixel width. With
that change the same 164 captured RDP packets replayed to completion.
The native and adjusted postimages differed in 1,501 bytes, all inside the
clock on the displayed framebuffer.
On the captured task a switch back to native restored all 8 MiB of guest
RAM exactly. A subsequent world task using the same RAM did not qualify
as a HUD submission.

The native meter correction operates on four packed matrices that the HUD
task submits immediately after the clock. Each projection has a native
horizontal scale of 273/65536 and a translation of −1. The widened scale
is 204/65536 and its translation is −0.75. In the captured task all four
matrices retained the same vertical and depth components. The next world
task restored their original bytes. The constructor-only experiment had
left the meters at their stretched widths in the displayed match field.
On the linked shell's matched controller read 1260 and swap 1326, the
854×480 wide field placed the two green meters at X=208–247 and 596–635,
and the clock at X=386–471. All three passed the centered 4:3 HUD geometry
check. The four-matrix signature covers the observed two-wrestler HUD.

The private evidence is under `~/.local/share/fn64/verified-runs/`.
`2026-12-05-widescreen/projection/` holds the original-function probe,
orthographic call sites, matched captures and `horizontal-ortho-metrics.json`.
`2026-12-05-video-settings/emulator/rice-wide.436hTk6r/` holds the
original-camera controls, comparison images and `measurements.json`.

### Native recompiled match camera

Two runs of the linked Rust game reached controller read 1282, swap 1382
and a match clock of 00:04. Both submitted 131 direct model vertex loads
with identical payloads. Of all sixteen floats in the perspective matrix,
only its horizontal scale changed, by a factor of 0.75. At equal display
height the foreground wrestler's skin occupied rows 235–364 in both images.
Centering the original 640-pixel picture in an 854-pixel-wide canvas puts
its edges at 107 and 746. The wide image shows a pink sign at x=50–83 and
red-clothed spectators at x=754–849. Both lie outside the original picture.

The optional profile identifies the exact retail image by its full digest.
It intercepts two measured camera callers, invokes the original recompiled
projection builder, and preserves the caller's aspect argument. It recognizes
the five clock texture rectangles in the submitted match display list. The
title-specific HUD hook adjusts their positions and texture sampling and
centers the health meters. On native fn64, changing an earlier orthographic
constructor left the meters 54 and 57 pixels wide, against 41 and 43 in
the centered original. The submitted HUD list loads four packed matrices
after the clock calls. The correction adjusts X scale and translation on
those four matrices, then restores the original values before a subsequent
task can reuse them. The host associates the selected projection with
the requested framebuffer and selects the presentation shape from the actual
VI field's origin and retrace time. A queued swap can name a different
framebuffer while the VI still shows its predecessor. The default camera
uses the original framing. The private native-camera experiment retains
the matched input, vertex identities, raw VI fields and captures.

The public capture command in the README boots the same native executable
twice with private in-memory cartridge saves. Its full check requires
matching executable, boot, ROM and controller schedule digests, with the
same controller read, swap, framebuffer bank and submitted model geometry.
It checks the original and wide projection, additional visible scenery,
both health meters and the clock at equal display height. A local rerun
of the pixel checks takes less than a second with retained field data.
The ROM-free tests include intentionally stretched, cropped, padded,
mirrored and tiled pictures, and a correct world with a distorted HUD.
The installed app repeated this checkpoint at controller read 1,260 and
swap 1,326. Against the earlier full pair, the original and wide cameras
each produced byte-identical 227,520-byte guest rasters and 606,720-byte
post-VI fields. The local `--baseline` check took 0.14 seconds against
the saved evidence. The capture retained roughly 2 MiB. A visible-window
run switched from wide to original to wide during a match. F2 saved
1706×960, 1280×960 and 1706×960 images in that order. The grading
covers the measured one-on-one camera and HUD.

## 2026-08-29 ACFF task-row-bin disproof

Fresh full-intro PGO telemetry attributes the red/flame interval's audible
static to producer starvation, not callback contention: 92,758 requested
sample slots underrun and catch-up discarded 72,952 old slots during the
6,000-pump run. Drawn-frame time was 18.011 ms mean, 36.029 ms p95,
37.878 ms p99, and 46.503 ms maximum, with 359 of 2,963 drawn frames over
33.333 ms. Scalar raw-triangle raster remained the dominant red-window cost.
These measurements explain the symptom but do not claim that the audio or
visual artifacts are fixed.

Historical classification of the old 149-member middle window found 134 exact
ACFF (`other_mode_high = 0x0018acff`) members and 15 other members. The first
host-only selector required every draw to have an earlier packet-local TMEM
prefix and therefore routed only 22 of 152 draws. A second experiment added
separate move-only authority for members that preserve durable TMEM and those
that advance it through packet-local prefixes. It also sealed target
generation, hidden coverage, draw state, command positions, journal accesses,
and the physical TMEM predecessor. Synthetic differentials covered preserved
TMEM, draws before and after a local load, sparse checkpoints, hidden coverage,
final RGBA16 bytes, and final physical TMEM.

The completed route was nevertheless rejected and removed. A fresh exact
106-member task replay routed 76 members and retained identical committed and
postimage identities, but execute regressed from 5.567 to 5.816 ms and total
from 8.281 to 8.640 ms. A three-process same-binary live scout measured control p95 values
of 41.360 and 42.566 ms around a 43.780 ms candidate p95. The candidate also
accumulated 522,184 underrun sample slots versus 272,012 in the first control;
drop counts moved in the opposite direction and therefore do not rescue the
continuity result. This disproves task-level host CPU row bins as the remedy
for the red/flame starvation. No selector, receipt, flag, or production route
from the experiment remains.

## Why this is now the shortest path

The retained unprofiled lane is approximately 24.3 ms mean and 38.8--39.1 ms
p95 per drawn frame. Reliable 30 Hz still needs about 5.8 ms from p95; the
extension-headroom bar needs about 14 ms and a p95 at or below 25 ms.

Fresh phase attribution places 83.4% of slow-pump excess in raw-DPC RDP work.
Over-budget drawn frames average 26.862 ms of RDP work versus 17.135 ms within
budget, while presentation differs by only 0.023 ms. The draw census further
shows that eight textured, perspective, depth-free RGBA16 state keys cover the
observed triangle workload and that the five leading keys account for 98.4%
of raster time.

The CPU alternatives have now failed their kill tests: prepared two-cycle
combining saved only about 0.45 ms p95, incremental texture planes were slower,
lowering the Rayon cutoff was slower in both pair orders, and caching coverage
sample intervals was also slower. Direct bracket experiments retained outside
git additionally leave approximately 99% of the synthetic raster cost after
sampling, combining, blending, and coordinate math are removed. The remaining
cost scales with scalar fragment visits. Another selector or bounds-check
micro-optimization cannot credibly supply 14 ms.

## Execution shape

The production path will retain one packed RGBA16 storage buffer per resident
color target. A compute submission owns a target pixel, not a triangle:

```text
ordered packet commands
        |
        v
typed admitted draw records + TMEM snapshots
        |
        v
one compute invocation per target pixel
        |
        +-- visits affecting draws in command order
        +-- coverage -> attributes -> TMEM -> combine -> blend
        +-- updates its own packed RGBA16 value only
        |
        v
one bounded target readback at effect publication
```

Pixel ownership removes write races without atomics. Iterating a pixel's
affecting draws in command order preserves painter's order and framebuffer
reads. TMEM loads do not force a color-target barrier: each draw record binds
the immutable TMEM snapshot visible at its own stream position. A fill,
texrect, target change, unsupported state, or other CPU-only color command is
a typed batch boundary until that command kind has an exact device executor.
The boundary flushes once, continues through the existing CPU path, and may
start a later batch from the resulting resident bytes. No unsupported state is
silently approximated.

The existing diagnostic triangle render pipeline is not the implementation:
its target is RGBA8 at `RenderConfig` extent and its hardware interpolation and
coverage are not the guest-visible CPU raster's exact semantics. The compute
path uses the `SetColorImage` RGBA16 extent and a storage buffer.

## Ordered implementation units

1. **Replay receipt.** Capture a bounded, game-derived packet plus its exact
   guest-read sources outside git. Repeated replay must compare complete target
   bytes and effect digests against the CPU path on every iteration. This is
   the fast optimization loop; full linked-shell LTO is reserved for retained
   candidates. The older XBUS-only dump hook was measured to emit zero files
   on the production wgpu session route, so that route now has a bounded
   owned-submission capture tap with explicit source/range sidecars and a
   single-index RDRAM snapshot selector. A bounded live run captured 2,670
   packets; packet 2659 is the selected private receipt (1,032 command bytes,
   five full shaded+textured triangles, one matching 8 MiB RDRAM image). Its
   command bytes were identical at the same index across two runs. The
   `raw_dpc_replay` example now drives that receipt through the production
   XBUS plan/execute/guest-commit/publish seam, primes durable state from a
   captured prefix, supports suffix-window bisection, reports every lifecycle
   phase, and requires committed guest bytes to stay identical across every
   repeat. No captured command or RDRAM byte enters git.
2. **Dynamic RGBA16 target.** Generalize the proven native-fill storage-buffer
   and bounded-readback mechanism to a `SetColorImage` extent. A no-op compute
   round trip must reproduce arbitrary resident bytes exactly, including odd
   widths and row ends. The transport-only pipeline is now precreated with the
   triangle device and its host-GPU gate covers both a 5x3 odd-word tail and a
   full 320x240 target; production raster arithmetic and target persistence
   remain intentionally outside this completed substrate slice. Validation on
   the native Metal adapter passed 10 consecutive runs on 2026-08-23; the
   closed-profile WGSL validation and all 42 focused triangle-pipeline tests
   also passed.
3. **Typed batch admission.** Define a move-only batch containing the target
   identity/generation, ordered draw records, per-position TMEM snapshots, and
   the exact journal accesses it can publish. Admission initially accepts only
   the census-observed textured, perspective, depth-free RGBA16 subset. The
   first closed admission type now accepts only the leading exact census key
   (`fc5196a3/112cfe7f`, `0008acef/005041c8`): target generation, strict
   command order, each draw's committed/proposed TMEM identity, and every
   render-target journal access are sealed into a non-`Clone` batch. Scheduler
   integration and GPU consumption remain open; unsupported state still
   reaches no compute executor.
4. **Integer coverage and attributes.** Port this repository's
   `triangle_span` formulas into WGSL using explicit multiword signed arithmetic
   where WGSL lacks 64/128-bit integers. Exhaustively compare every covered
   sample and plane value against the CPU implementation before color work is
   enabled. The first coverage-only slice now evaluates the exact checkerboard
   eight-subsample rule with signed 64-bit edge products represented as two
   32-bit words. Its closed WGSL validates under Naga, and three triangles
   covering live WM2000 coefficients, both major-edge polarities, and negative
   slopes matched the CPU `triangle_span::pixel_coverage` oracle for 10
   consecutive runs on the native Metal adapter on 2026-08-23. The follow-on
   slice selects the first covered subsample and evaluates all seven shade and
   texture planes with an exact signed 32-by-64-bit multiply represented in
   32-bit words. Mixed-sign and extreme coefficient fixtures matched
   `attribute_sample` and `attribute_plane` for another 10 consecutive native
   Metal runs. This completes the integer coverage-and-attributes unit; the
   differential substrate is not yet connected to production dispatch.
5. **TMEM, combiner, and blend.** Reuse the repository-owned callable WGSL
   functions where they are already CPU-differentially proven. Add packed
   RGBA16 destination decode/write and the two-cycle path required by the
   census. Every one of the eight state keys must match complete CPU target
   bytes; a mutation of any stage must fail the comparison. The first
   color-producing prototype now covers the leading one-cycle key with one
   shared immutable TMEM projection: a two-pixel invocation owns each packed
   RGBA16 storage word, visits overlapping triangles in command order, and
   reuses the existing TMEM, combiner, coverage, and framebuffer-blend WGSL
   callables. Two fully overlapping draws with distinct primitive/environment
   registers matched the CPU raw-triangle executor's complete target bytes
   for 10 consecutive native Metal runs on 2026-08-23. The oracle caught and
   rejected the initial direct-count coverage encoding before the corrected
   `count - 1` stored representation passed. The prototype is now wired to an
   explicitly enabled production replay probe: it seals each admitted draw
   from the real command-time target generation, TMEM image, tile, accesses,
   and material state, runs compute, and compares the complete target against
   the CPU result. The first game-derived run rejected the shader at packet
   2648, command 6, pixel `(95,95)`. Stage tracing proved coverage and S10.5
   coordinates agreed (`S=1997`, `T=3028`) while the CPU point sampler
   produced `[f7,f7,f7,ff]` and the shader's unconditional three-nearest path
   produced `[f1,c8,cf,ff]`. A distinct point-sampling callable fixed the
   filter-selection boundary; fractional-coordinate synthetic coverage then
   passed its 10-run native Metal differential, and the 13-packet game window
   passed 10 consecutive complete-target runs (500 admitted draws). Additional
   state keys and replacement of per-draw prototype resources/readbacks remain
   open.
6. **Production A/B seam.** The strict same-binary CPU-versus-compute control
   is implemented and runs counterbalanced `A/B, B/A` with exact committed
   guest-byte comparison. Packet-local replacement failed its performance
   gate: CPU averaged 14.221 ms total and compute averaged 17.844 ms, so the
   replacement remains opt-in. The next A/B must move the synchronization
   boundary across packets rather than add more work inside this boundary.
7. **Batch-boundary widening.** Add exact GPU fill and texrect execution so a
   whole raw-DPC packet normally incurs one upload/readback pair rather than a
   pair around every triangle run. Only measured boundary frequency decides
   this order.
8. **Certification.** Require 120 live framebuffer swaps byte-identical,
   applicable differential suites, then ten consecutive clean performance
   runs with p95 <=25 ms, p99 <=28 ms, zero frames over 33.333 ms, and at least
   97% gap-two cadence.

## Kill gates

- The dynamic-target no-op must be byte-exact before shader arithmetic lands.
- A one-state prototype must remove at least 3 ms p95 in the live lane. If it
  does not, measure upload/readback and batch-boundary counts before adding
  more shader programs.
- All eight observed states plus boundary widening must reach p95 <=25 ms.
  Merely crossing 33.333 ms is not completion because it leaves no extension
  budget.
- Any byte mismatch, effect-digest mismatch, untyped fallback, per-draw
  readback, or command-order race kills the candidate rather than weakening
  the oracle.

## Remaining-gap ledger

The certification gap is 13.8 ms at p95 (`38.8 -> 25.0 ms`). Nothing is
credited before a same-binary A/B; the rows below are measured cost pools,
not promised savings. They prevent the work list from quietly adding up to
less than the target:

| Cost pool | Current evidence | Optimization that can retire it |
| --- | ---: | --- |
| Scalar triangle execution | 7.939 ms in the 13-packet replay; 48.2% of live raster time belongs to the first admitted key and 98.4% to the first five keys | Exact pixel-owned compute for keys 1--5 |
| Declared reads + copyback + commit | 2.722 ms in the replay | Keep the packed RGBA16 target resident through the burst and read back once at publication |
| Planning | 2.232 ms in the replay | Build one sealed batch from already-decoded state and remove repeated per-packet target/TMEM preparation |
| Boundary-heavy packet 2657 | 3.27 ms of its 4.405 ms total lies outside execute | Add exact fill/texrect device execution and remove CPU/GPU batch turns |

These pools overlap at packet boundaries, so they must not be summed as a
forecast. They do show why a triangle-only shader with per-draw transfers is
insufficient: even eliminating all measured scalar execution would leave the
live 13.8 ms p95 gap underfunded. The retained order is therefore:

1. keep the exact packet-local replacement as the counterfactual oracle, but
   do not enable it: its counterbalanced A/B loses 3.623 ms;
2. prove the first real guest or VI consumer after each graphics burst and
   keep the typed packed target device-resident until that boundary;
3. widen exact color execution through the five keys covering 98.4% of live
   raster time;
4. absorb fill and texrect boundaries, starting with packet 2657's measured
   non-execute spike;
5. reprofile after every item and stop only at the ten-run certification bar.

Headroom beyond 25 ms must come from the same ledger: a lower shader time does
not authorize spending the transfer/planning savings twice. If the complete
first state misses its 3 ms kill gate, the next action is GPU timestamp and
boundary-count attribution in `raw_dpc_replay`, not adding more state keys.

## Replay baseline (2026-08-23)

On the host Metal adapter, after priming packets 0 through 2646, a 30-repeat
replay of the 13-packet suffix ending at private receipt 2659 was byte-stable
and measured 14.132 ms mean total: 7.939 ms execute, 2.232 ms plan, 1.397 ms
declared guest reads, 1.059 ms copyback, 0.266 ms commit, and 0.239 ms for the
remaining measured phases and loop arithmetic. Suffix bisection measured
1.098 ms for two packets, 5.571 ms for four, and 9.387 ms for eight. The cost
is therefore distributed across the graphics burst rather than owned by the
last five-triangle packet alone (0.953 ms total, 0.661 ms execute).

This receipt uses the final packet's matching RDRAM snapshot to satisfy every
prefix read. It is an exact deterministic optimization benchmark for the
captured command geometry and final packet, but not a claim that historical
prefix texel bytes equal the live run at each earlier packet. Live linked-shell
profiling remains the performance authority; complete guest-byte stability is
the replay's regression oracle.

Per-packet detail over the same suffix shows ten triangle-bearing packets at
roughly 0.69--0.79 ms execute each, two state-only packets at roughly 0.04 ms,
and packet 2657 at 4.4 ms total despite only 1.13 ms execute because its
plan/read/copy boundary dominates. This selects packet-local triangle batches
as the compute unit and keeps resident-target transfer removal as the next,
independently measured optimization.

The first production-probe timing intentionally includes the unoptimized
diagnostic mechanism: 10 repetitions of the same 13-packet window averaged
53.386 ms total, of which 35.697 ms was 50 per-draw compute calls creating
buffers/bind groups and synchronously reading back both the full target and a
four-word-per-pixel stage trace. This is not a candidate performance result;
it quantifies the setup/readback class the plan already requires production to
remove. The byte differential is now trustworthy enough to optimize that
mechanism without weakening correctness.

Removing that successful-path stage trace was the first isolated optimization.
The same 13-packet window, with two warmups and ten measured repetitions, kept
the exact `1ac409f336397652` effect digest and completed 500 admitted draws
without a target mismatch. Mean compute-probe time fell from 35.697 ms to
22.267 ms (-13.430 ms, 37.6%), while mean total window time fell from 53.386 ms
to 39.396 ms (-13.990 ms, 26.2%). The remaining call still creates nine GPU
buffers and two bind groups, submits and synchronously waits once, and maps the
status and target readbacks for every draw. Persistent high-water resources are
therefore the next independently measured mechanism; this result does not yet
credit the compute path with an end-to-end live-frame win.

The second isolated optimization retained one high-water set of those nine
buffers and its two bind groups. A required Metal differential proves ten
identical submissions create exactly one resource generation. On the same
two-warmup, ten-repeat game window, all 500 draws again matched and the effect
digest remained `1ac409f336397652`; mean compute-probe time fell from 22.267 ms
to 16.556 ms (-5.711 ms, 25.6%), and mean total window time fell from 39.396 ms
to 33.714 ms (-5.682 ms, 14.4%). The remaining probe still performs 50 ordered
submit/wait/status-map/target-map cycles and uploads the complete target and
TMEM for each call. Packet-local compatible batching is now the selected
mechanism; resource reuse alone is retained but is not a production A/B.

The third isolated optimization kept one builder across adjacent raw-triangle
commands and flushed only at a non-triangle command or a typed incompatibility
in target generation, program, TMEM identity/image, or tile binding. The replay
receipt now reports actual GPU batch count rather than merely whether a packet
had a receipt. The same game window reduced 50 draws to 30 batches per repeat;
all 500 draws matched, the effect digest remained `1ac409f336397652`, and mean
compute-probe time fell from 16.556 ms to 11.501 ms (-5.055 ms, 30.5%). Mean
total window time fell from 33.714 ms to 27.717 ms (-5.997 ms, 17.8%), with
p95 28.934 ms and max 29.485 ms. A mismatch still names the exact packet and
pixel, but honestly reports the sealed command/triangle range rather than
misattributing a batched result to its first draw. This diagnostic timing still
includes the complete CPU raster before compute and is not a live replacement
A/B.

The fourth isolated optimization allocates one persistent resource slot per
typed batch but encodes all of a packet's independent seeded dispatches and
readback copies into one command buffer and waits once. The receipt now
distinguishes submissions from typed batches. Across the same ten repeats this
was 100 submissions for 300 batches and 500 draws; every complete target
matched and the effect digest remained `1ac409f336397652`. Mean compute-probe
time fell from 11.501 ms to 8.339 ms (-3.162 ms, 27.5%), and mean total window
time fell from 27.717 ms to 24.652 ms (-3.065 ms, 11.1%), with p95 25.722 ms
and max 26.676 ms. This is still a diagnostic double execution. Its next gate
is a same-binary replacement A/B that removes the 7.939 ms CPU raster cost
rather than adding more prototype work around it.

The wider synchronization/transfer sweep then tested whether typed state
boundaries still required host round trips. An opt-in ordered-chain probe now
uploads the packet's initial target once, dispatches each typed batch in RDP
order, copies the target between persistent device slots, retains one status
buffer per batch, and reads the final target once. Keeping status per batch is
load-bearing: a later successful dispatch must not overwrite an earlier TMEM
refusal. A required native Metal differential ran both the ordinary two-draw
batch and a forced two-dispatch chain ten times each against the CPU target.
On the same 13-packet game replay, counterbalanced independent/chained and
chained/independent ten-repeat runs kept effect digest
`1ac409f336397652`. Independent compute means were 9.797 and 9.690 ms;
chained means were 8.533 and 8.436 ms, a paired-order average reduction from
9.744 to 8.485 ms (-1.259 ms, 12.9%). Total means fell from 24.413 to
23.337 ms (-1.077 ms, 4.4%). This proves intermediate target transport is a
real cost class and supplies the ordered device mechanism production needs;
it remains diagnostic double execution and earns no CPU-raster savings yet.

The transaction-integrated replacement gate then made compute bytes, rather
than the CPU oracle, supply the typed completion, declared guest writes,
effect digests, copyback, and publication. Ten repeated fixed-mode executions
were byte-exact. Three additional transport changes were retained in order:
dispatching only journal-proven rows reduced target-pixel work from 3,456,000
to 691,200 per burst; consolidating all batch statuses into one mapped
high-water readback reduced fixed-mode GPU work from 6.102 to 5.622 ms; and
mutating one shared device target across ordered passes removed intermediate
full-target copies and reduced it again to 5.133 ms. A bind-group cache
regressed that result to 5.316 ms and was removed; reusing an existing TMEM
projection did not improve the measured result and was also removed.

The stricter same-process alternating replacement A/B exposed the remaining
boundary cost that a continuously hot GPU loop concealed. CPU-first measured
CPU execute/total means of 8.039/14.231 ms and compute means of
11.813/17.979 ms. Reversing the order measured 8.019/14.211 ms and
11.567/17.708 ms. Every CPU and compute completion had identical committed
guest bytes, but the paired-order total averages were 14.221 ms for CPU and
17.844 ms for compute: packet-local replacement is 3.623 ms slower and fails
the kill gate. Fixed-mode compute's 5.133 ms was not representative of the
live-like alternating idle cadence, where compute work averaged about
7.67 ms.

This negative result changes the next execution boundary. Ten packet-level
upload/submit/wait/readback/copyback transactions per burst overwhelm the
shader saving; optimizing another packet-local setup term cannot fund the
remaining gap. The next mechanism must keep the target device-resident across
packets and synchronize once at the first access-journal-proven guest or VI
consumer. Correctness requires that consumer boundary to be represented in
the transaction types; timing alone cannot authorize delayed guest writes.

A task-shape census and synthetic replay control then separated transport-call
count from device lifetime. The captured task suffix contains nine consecutive
all-triangle submissions (45 draws, 27 typed batches), followed by a three-
submission state/fill boundary and one more triangle submission. Executing the
nine submissions through packet-local replacement took 13.355 ms total in a
single sizing run versus 8.540 ms on CPU. Concatenating the same nine command
streams into one non-certifying task-scoped control retained the final RDRAM
SHA-256 and reduced the GPU path to roughly 8.84 ms, recovering about 4.5 ms
of repeated synchronization while only reaching CPU parity. This is evidence
for task-scoped residency, not authority to concatenate production journals.

The first lower-level optimization after that control bounds every even-width
compute dispatch to the two-pixel-aligned horizontal union of its journal-
proven writes as well as its existing row band. Odd-width targets retain the
contiguous row-band mapping because a packed word can cross a row boundary;
two row-local invocations must never race on that word. The focused native
Metal differential matched complete CPU target bytes for 10 consecutive runs.
In counterbalanced 40-repeat legs over the nine-submission task control, the
candidate reduced GPU target-pixel visits from 10,598,400 to 2,119,680. Paired-
order GPU total fell from 8.915 to 8.329 ms (-0.586 ms, 6.6%), and candidate
GPU total was 0.752 ms below its paired CPU control. The final RDRAM SHA-256
remained unchanged. `FN64_COMPUTE_RASTER_COLUMN_BOUNDS=0` is the same-binary
measurement control; absent or `1` enables the bounded path while compute
replacement itself remains opt-in.

The 80% invocation reduction yielding only a 6.6% total improvement moves the
next profile below pixel coverage: quantify fixed uploads, bind/encode work,
GPU execution, wait, status map, and target readback across the remaining 23
typed dispatches before widening another shader state. Task residency and
horizontal bounds are retained mechanisms, but together they do not yet fund
the 13.8 ms certification gap.

`FN64_COMPUTE_CHAIN_TIMING=1` supplies that diagnostic with clocks entirely
absent when disabled. Thirty measured candidate repetitions attributed a
2.492 ms mean chain call as follows: 1.995 ms queue/GPU completion wait
(80.1%), 0.272 ms uploads, 0.138 ms command encoding, 0.037 ms submit, 0.033
ms status mapping, 0.004 ms target mapping, 0.011 ms bind-group creation, and
approximately 0.001 ms preparation/resource checks. The surrounding replay
reported 2.555 ms compute work and retained the same RDRAM SHA-256.

This rejects bind-group caching, readback removal, and host-side check deletion
as closure candidates. The next profiler must use device timestamps around the
23 ordered dispatches, if the adapter exposes the required feature, to split
shader execution from queue latency. The next optimization must then reduce
dispatch/state-boundary GPU work; host setup is too small to fund the gap.

`FN64_COMPUTE_GPU_TIMING=1` now requests `TIMESTAMP_QUERY` explicitly and
places beginning/end timestamps around every ordered compute pass. An adapter
without that feature fails with its name instead of silently substituting a
host clock. The diagnostic rejects zero or non-monotonic query pairs and
leaves unused sentinel slots at both physical ends of the query set; Metal
occasionally returned an invalid final used slot even with that padding, so
wrapping subtraction would otherwise manufacture a many-hour duration.
Disabled mode requests no extra device feature and creates no query resources.

A five-warmup, twenty-measurement native Metal run of the nine-submission task
control produced 19 fully valid traces out of 25 timestamped calls. The
23-pass span had a 1.889 ms median and 1.023--1.958 ms range; the lower mode
also reduced every pass together and is consistent with device clock changes,
not a different workload. In the dominant mode, the first one-triangle pass
cost about 0.056--0.065 ms and each following two-triangle pass clustered
around 0.079--0.085 ms despite the different draw state. The pass-local sum
accounted for almost the complete device span. No repository test can rederive
the private capture, but this run checked final RDRAM SHA-256 on every
iteration; no test owns `4af275f0aa78f5453eeb82ebc7b821b14fd994c0b8e32c041bd3f719acf954c6`.
This rules out one pathological dispatch and selects exact state-preserving
pass fusion: upload the immutable TMEM/tile state visible to each draw, retain
draw order, and scan the bounded target once. Per-pass shader arithmetic
tuning comes after that architectural candidate is byte-proven.

The state-boundary census then found 23 TMEM/tile runs across 23 dispatches,
so adjacent-state coalescing cannot reduce this receipt. The retained fusion
instead uploads all 23 immutable states and tags each triangle with its state
index. A sparse host-built worklist gives each packed RGBA16 target word one
GPU owner and lists only the triangles whose journal-proven rectangle reaches
that word, in original painter order. The shader selects the tagged state
immediately before sampling and packs the first TMEM error's state index with
its status, preserving loud per-dispatch attribution through the single pass.

A full-target one-pass prototype was byte-exact but regressed GPU execution to
2.536 ms because it evaluated every draw across all 115,200 pixels; it was
removed. The sparse form retained 105,984 pixel visits and reduced 23 passes
to one. In a same-binary counterbalanced `A/B, B/A` run with five warmups and
50 measured repetitions per leg, all 200 measured completions retained the
same private-capture identity. No test can rederive final RDRAM SHA-256
`4af275f0aa78f5453eeb82ebc7b821b14fd994c0b8e32c041bd3f719acf954c6`; no test owns that private artifact.
Paired means fell from 3.362 to 2.324 ms for compute work (-1.038 ms, 30.9%)
and from 8.794 to 7.740 ms total (-1.054 ms, 12.0%); paired p95 fell from
9.573 to 7.913 ms. That experiment used a historical same-binary multi-pass
control. The control was removed when packet-checkpoint execution adopted
sparse boundary events: the old multi-pass shape cannot produce those
boundaries through the same typed output mechanism and is no longer a runtime
mode.

The focused native differential retains three independent contracts. The
ordinary two-draw compute batch matches the CPU raster's complete target
bytes. A forced typed boundary with an observably different second TMEM state
matches the pre-fusion sequential GPU result, proving state selection and
painter order rather than merely repeating one texture. A first state with no
valid TMEM bytes followed by a successful state still reports the first
state's invalid-byte refusal and target pixel. Ten consecutive native test
processes passed; each process repeats all three GPU contracts ten times.
Splitting the valid synthetic draws into separate GPU submissions does not
match the CPU oracle even without fusion; that pre-existing sequential-
submission discrepancy is therefore not attributed to this optimization.
Game-derived replay bytes remain exact, but production task residency and a
fresh live linked-shell certification are still required before this work can
claim the 30 Hz goal.

The fresh linked-shell census explains why packet-local replacement cannot be
the shipping policy. With replacement forced for every eligible packet, 800
measured pumps averaged 13.885 ms and p95 was 36.314 ms. The same-binary CPU
control averaged 13.140 ms with a 36.388 ms p95. Phase counters attributed
7.029 s of 8.512 s raw-DPC session time to 30,745 tiny execute calls (0.229
ms/submission); the fixed synchronous GPU boundary exceeded the raster work.
The CPU draw census measured the dominant fragment classes at 31--50
ns/pixel, so removing correctness checks or tuning shader arithmetic is not
the closure mechanism for these packets.

Production replacement now admits a chain only when its exact sum of
journal-derived, column-bounded dispatch rectangles reaches 16,384 target
pixels. `FN64_COMPUTE_RASTER_MIN_TARGET_PIXELS` accepts a decimal `u32` for
same-binary crossover sweeps; absent selects 16,384. A 4,096-pixel live run
still behaved like all-GPU replacement (13.733 ms mean, 35.654 ms p95), while
16,384 returned to the CPU control population (13.177 ms mean, 35.576 ms
p95). Thus small packets retain the exact CPU path while the larger replay
chain retains access to the fused GPU mechanism. This prevents a measured
regression; it does not by itself establish 30 Hz headroom.

A decoder-journal cache was also tested and removed. Although a cache hit
still ran the authoritative decode and journal comparison, WM2000's command
payload identities include changing triangle parameters and rarely repeated.
In identical phase-counted 800-pump runs, cache-off versus cache-on plan time
was 1.379 versus 1.402 s and p95 was 35.661 versus 35.734 ms. The rejected
candidate narrows the remaining work to transaction-level residence/batching
or another measured CPU-path mechanism; content-key caching is not retained.

The texture-plane microbenchmark itself then exposed a harness defect. Its
`BenchTmem::snapshot` constructed a fresh `PhysicalTmemState` on every sampled
pixel, so the earlier roughly 500 ns/pixel result primarily measured a heap
allocation that production never performs. Giving the fixture one stable,
draw-constant snapshot identity reduced the corrected control to 5.277--5.460
ns/pixel. Exact incremental S/T/W stepping measured 5.057--5.080 ns/pixel,
confirming a small 4--7.5% isolated win rather than the prior null result. The
production toggle remains `FN64_INCREMENTAL_TEXTURE_PLANES`; live linked-shell
controls found only a modest roughly 0.34 ms all-pump p95 and 0.73 ms slow-pump
p95 improvement, so it is retained but cannot close the architectural gap.

An opt-in planning census (`FN64_RAW_DPC_PLAN_CENSUS=1`) next split the two
decoder passes from journal/ticket construction and final plan admission. In
the same audio-enabled linked-shell run as the execution census, 20,000 plans
accounted for 957.442 ms: probe prepare 31.115 ms, probe decode 142.926 ms,
real prepare 497.609 ms, real decode 167.310 ms, and admission/seal 118.483
ms. The complete 24,873-submission session attributed 1,171.6 ms to planning
and 5,511.8 ms to execution. Removing the probe decode could therefore save
only about 0.24 ms per measured pump, while the slow population spent 22.692
ms/pump in raw-DPC work. Double decode is real redundant work, but it is not
the render-starvation root cause.

Audio telemetry closes the integration diagnosis independently. The host
callback reported zero late callbacks and a maximum callback gap of 10.736
ms, yet the 250 ms output ring reached zero as the heavy scene began and
underrun sample slots rose from 2,334 to 165,224. Synthesis and resampling are
therefore not blocking the device callback; synchronous per-submission render
execution prevents the emulation producer from replenishing it. A larger ring
would postpone that sustained deficit. Closure requires task-scoped render
residency/batching that keeps every source run's journal, fabric token, guest
commit, and final FullSync identity authoritative while amortizing raster
submission and target synchronization at the task consumer boundary.

The first task-transport proof now retains the nine color-producing packet
boundaries before private packet 2657. It collects the already-typed compute
fixtures while ordinary CPU execution, guest commits, copyback, and
publication remain packet-local, encodes every packet pass and target
checkpoint copy into one command buffer, waits once, and rejects any missing
color executor or discontinuous resident postimage. Packet 2657 is rejected
loudly because its real fill/texture work is not representable by the current
triangle executor; it is the next widening boundary, not an implicit fallback.

The first correct checkpoint implementation exposed another host-side
algorithmic cost. Building and stable-sorting roughly five million
`(target-word, triangle)` pairs took 14.924 ms while timestamped GPU work took
3.225 ms. A direct word-major construction preserved painter order by
construction and reduced ten-run mean checkpoint time from 21.571 to 11.342
ms. The observed task rectangles cover the full target, so a further typed
dense mode now dispatches target words directly and indexes the five ordered
triangles without materializing any worklist. Across ten consecutive native
Metal replays, all 450 draws retained committed digest `1ac409f336397652` and
postimage SHA-256 `a1b7712dff9a3fc605aa2112849a1e7ace2d3baa7124771f3a5b12cc5d72f2a8` (not tested by the repository; this is a historical observation).
Mean checkpoint time fell again to 5.175 ms (p95 5.668 ms), versus 8.478 ms
mean CPU execution for the complete 13-packet replay. This proves a measured
approximately 3.3 ms execution advantage for the task-scoped triangle
segment even while retaining nine intermediate target images.

Packet-local replacement remains rejected. With its replay threshold lowered
to zero so the A/B actually exercised compute, ten counterbalanced GPU legs
averaged 17.926 ms total versus 14.046 ms for CPU; compute submitted ten times
per leg and averaged 7.809 ms before admission/effect overhead. A 16,384-pixel
threshold run produced zero replacement receipts and therefore was not a GPU
A/B. The evidence selects task-scoped execution and exact fill/texture
widening; it does not authorize enabling packet-local replacement.

Packet 2657's command stream also exposed the same full-buffer ownership bug
class on the CPU boundary: its long `FillRectangle` run moved the accumulated
target between commands, but `execute_fill_rectangle` immediately cloned the
entire buffer again. The production-only owned form now consumes and mutates
that allocation; the public borrowed executor remains unchanged. A pointer-
identity unit test proves allocation reuse. Ten exact replay runs with the
ownership-disabled control averaged 14.260 ms total and 8.114 ms execute;
the owned path averaged 13.638 ms total and 7.481 ms execute, retaining the
same committed digest and postimage SHA. The 0.622 ms total gain is retained,
but packet 2657 still blocks a triangle-only task chain and still needs an
exact device fill/texture executor.

The fresh linked rs+wgpu authority run retained the replay direction but
confirms that this is not closure by itself. Over 700 measured audio-enabled
pumps, mean drawn-frame time improved from 25.785 to 25.338 ms, p95 from
39.214 to 38.423 ms, and the over-33.333 ms share from 24.1% to 22.1%.
Slow pumps still averaged 22.329 ms in raw-DPC work, accounting for 84.2% of
their excess. The audio callback again had zero late callbacks and a 10.739 ms
maximum gap, while the ring reached zero and underrun sample slots climbed to
146,792. The remaining failure is still producer starvation under synchronous
render execution; the local ownership win merely narrows it.

## Local retail-ROM check (2026-12-04)

On an Apple M5 Max, the rs shell with wgpu booted WM2000 with an
identity-checked boot context. A private shell harness replayed the
`entrance-to-match.schedule` inputs by controller-read ordinal. A visual run
reached an in-ring match and observed opposing stick directions and an A press.
The separate timing run collected 4,800 pumps after 60 warmup pumps, with
image dumping off and task-compute counters on. It completed 2,324 drawn-frame
intervals. Host work was 18.02 ms median, 32.31 ms p95 and 57.70 ms p99;
112 intervals exceeded the 33.33 ms budget. Swap-to-swap wall time was
33.41 ms median and 60.42 ms p99.

At the last periodic counter report (5,670 tasks), all 256,825 task members
ran on the CPU. The same executable, with task compute enabled for a separate
440-pump run, reported 36 compute segments covering 424 of the first 3,596
members. The sampled guest framebuffer hashes matched the default route at
swaps 60, 120 and 180. These samples cover the early route only. They do not
establish a speedup or whole-match pixel parity.

The compute color shader now latches texture and shade attributes at the RDP
scanline origin. The Metal differential pins the independently derived
RGBA16 value `0xbc8f` at pixel 34 of its full-coverage fixture. The general
blend shader also applies the RT64 RGB numerator wrap before division.
All 30 `required_host_` tests passed with the `host-gpu-tests` feature.
Fractional perspective boundaries and blend selectors with zero-valued alpha
remain outside the two corrected fixtures' claims.

## Task-transport closure and live gate (2026-08-24)

The production task path now batches every coalesced raw-DPC member under one
transaction. The task-scoped compute replacement was enabled by default for
this measurement, but is now an explicit `FN64_RAW_DPC_TASK_COMPUTE=1`
diagnostic: its continuous attribute evaluator bypassed the RDP's masked
scanline latch and reproduced the WM2000 intro-transition stripe regression.
`FN64_RAW_DPC_TASK_BATCH=0` retains the task-batch same-binary control. Two
host-side mechanisms closed the remaining transport gap without weakening
guest-memory authority:

- An exact-range task arena captures one immutable RDRAM payload and digest
  once, then binds it to each independently ordered read descriptor. A phase
  census found 1,666,802,336 requested bytes but only 35,204,064 exact-unique
  bytes within tasks (97.9% duplicate). Guest capture fell from 178.1 ms to
  16.2 ms over 120 tasks, a 91% reduction; total task-batch time fell from
  1,287.6 ms to 1,133.9 ms.
- Bulk logical copyback validates the complete guest range before its first
  store, copies aligned native-word bodies in one slice operation, reverses
  each word to the canonical guest byte order, and leaves only the at-most
  three-byte head and tail on the scalar path. Copyback fell from 127.6 ms to
  39.0 ms over the same 120-task window, a 69% reduction.

The ABI no longer converts a `PhysicalRange` length into a host index merely
to allocate capture storage. `RdramView::read_logical_bytes` owns the one
checked guest-length-to-allocator conversion; task transport retains
`PhysicalRange`, `RdramAddr`, and `u32` byte lengths until that boundary.
`ValidatedGuestCopyback` likewise carries an `RdramAddr` and borrowed bytes,
not precomputed host slice endpoints.

The ordinary no-opt-in launcher path resolved wgpu, reached 68 compute
segments (1,012 compute and 514 CPU members across 120 tasks), retained swap
hashes `3686c6ccce4d3853` at swap 60 and `9f23f803b308b6b4` at swap 120, and
measured 15.521 ms p95 / 18.793 ms max. The final rebuilt-binary gate then
passed ten consecutive native Metal/CoreAudio runs. Across that streak,
180-pump p95 was 15.447--15.965 ms and max was 18.699--19.465 ms; both hashes
were identical in every run, each swap-120 audio window added zero underrun
sample slots, late callbacks remained zero, and every run reached the bounded
clean-exit path. The max remains far inside the 33.333 ms 30 Hz drawn-frame
budget.

Hash stability is repeatability evidence, not a semantic oracle. The native
Metal `required_host_hot_compute_color_matches_ordered_cpu_bytes_ten_times`
test independently compared complete compute output with the ordered CPU
raster bytes ten times, and
`task_compute_batches_two_raw_triangle_packets_and_publishes_each_generation`
proved that both private checkpoints publish in task order; both passed after
the live gate.

The broad ABI gate exposed one validation-boundary regression: optional GPU
diagnostic-draw extent and pipeline checks were running even when the backend
used the authoritative CPU raster without a prior window/device `create()`.
Renderer-neutral packet, TMEM-projection, draw-state, and blend validation
still runs unconditionally; only GPU fixture construction and
`TriangleDrawBeforeCreate` are conditional on enabling that diagnostic draw.
All 51 raw-DPC integration tests and ten consecutive direct repetitions of
the formerly failing fill+TMEM+triangle case pass. The combined ABI,
render-IR, and runtime nextest gate is 843/844; its sole failure is the
pre-existing generated `docs/COMPLETENESS.md` NMR-surface drift, while the
real C ABI smoke test passes.

The typing audit's framebuffer-clone hypothesis was measured rather than
assumed. Across 120 tasks, registry clones copied 54.6 MB in 0.991 ms total
and task-shadow commits copied 91.5 MB in 1.565 ms total, about 0.021 ms per
task combined. Removing broad `Clone` authority remains a worthwhile type-
system cleanup, but the census disproves it as material performance headroom.
`FN64_TASK_COMPUTE_CENSUS=1` retains these clocks for future ownership work.

The longer 800-pump route exposed a second admission boundary that the
180-pump gate did not reach. A packet containing raw triangles was previously
marked by a boolean as compute-shaped before the exact program, draw, access,
and ordering checks ran. Later rejection was therefore indistinguishable from
executor corruption. Task planning now carries a move-only execution
disposition. Exact admission produces the compute capability; an expected
refusal carries a stable reason into the ordered CPU member; executor errors
remain loud. The census reports member count and elapsed CPU time for every
reason. Program-bit and cycle-type rejection additionally report the exact
four RDP program words, so widening decisions can be ranked from the sustained
route rather than inferred from an earlier draw corpus.

The reporting-only taxonomy separates packets with no raw triangle, packets
mixing triangles with fill or texrect commands, disabled compute, completion
shapes that cannot be deferred, structural admission failures, and exact
program-bit failures. It does not catch a generic task error and fall back.
TMEM or tile changes that only require another dispatch are also distinct from
admission refusal. This keeps the diagnostic denominator closed without
weakening the task transaction or its command ordering.

The sustained-tail census further partitions the former `NoRawTriangle`
bucket into fill, texrect, TMEM-load, their mixed shapes, sync/state-only, and
no-op-only packets. Compute segments are attributed to their exact shader
program or to a typed mixed-program bucket, with segment, member, and elapsed
totals that close against the existing census denominator. These labels are
reporting metadata derived from the already-decoded command stream; they do
not change execution or add per-draw clocks when the census is disabled.

The first 800-pump keyed capture measured the sustained-route candidates at
task 570. The one-cycle program `fc309661/552eff7f/0008ecef/00504240` consumed
298.559 ms across 657 CPU members. Two-cycle programs consumed 287.059 ms
across 589 members for `fc1596a3/f0fffe38/0018ac8f/00504240`, 205.864 ms
across 514 members for `fc1596a3/f0fffe38/0018acef/00504240`, and 350.735 ms
across 5,095 members for `fc15fea3/f00ff23f/0018acff/0f0a7008`. The last pool
has the largest aggregate but only 0.069 ms per member, so its dispatch fixed
cost makes it a poor first widening. The measured one-cycle key is first: it
has comparable recoverable CPU time to the leading two-cycle key while reusing
the current one-cycle execution shape. Each widening still requires complete
CPU/GPU target-byte identity and a same-binary performance kill gate.

The later 1,600-pump route changed the optimization boundary. Over-budget
frames executed 32,519 CPU members of
`fc15fea3/f00ff23f/0018acff/0f0a7008`, averaging 5.733 ms per over-budget frame
but only 0.074 ms per member. An exact shader widening passed ten separate
4,300-packet production-path CPU/GPU byte differentials, but failed its live
performance kill gate: p95 rose to 63.738 ms and 59.7 percent of 792 drawn
frames exceeded 33.333 ms. The widening is therefore not admitted. This class
is a repetition problem, not an individually expensive draw problem: the
current compute chain preserves each packet generation by repeating dispatch
and checkpoint work. The next optimization must reduce that per-member cost
while retaining exact ordered packet publications; admitting more members to
the existing mechanism is known-worse. Checkpoint images are redeemed through
one move-only exact-cardinality value, so a missing or extra device result is
rejected before candidate or guest-effect mutation instead of being silently
truncated by iterator pairing.

Cross-checkpoint fusion then tested whether packet-sized GPU fixed cost was
the whole failure. The chain now emits one word-major ordered event stream,
uses checkpoint markers to capture deterministic sparse packed-word outputs,
and submits one compute pass per chain. The host reconstructs the existing
ordered full images, so packet generations and publication semantics are
unchanged. On the 800-pump instrumented route this reduced 9,876 passes to
742, GPU-valid time from 1,259 to 527 ms, and planner preparation from its
first fused implementation's 1,595 to 483 ms. The latter improvement came
from a two-pass dispatch-major planner and reusable target-sized scratch
storage rather than a word-by-dispatch scan or nested per-row vectors.

Fusion was not enough to make the many-small-member program profitable. On
the same 2,190-task/80,156-member tail, admitting it moved 43,869 members to
compute, added 10,616 ms of compute work, and removed only 3,575 ms of CPU
work: 7,041 ms more serialized task work, or 8.81 ms per drawn frame. Clean
1,600-pump p95 was 57.248 ms. Refusing only that exact program while retaining
fusion restored p95 to 43.410 ms (mean 31.069, p99 47.256, max 48.884). It
remains rejected; the next widening candidates are ranked by recovered CPU
time per member, not aggregate member count.

The next high-cost-per-member candidate,
`fc15fea3/f00ff23f/0018ac8f/0f0a7008`, also passed the native Metal
CPU/GPU byte differential ten times and one complete 4,300-packet
production-state differential. Its committed digest and final postimage hash
were unchanged. It nevertheless failed the sustained live kill gate: against
the exact id3-off 1,600-pump baseline, p95 rose from 43.410 to 45.335 ms,
mean from 31.069 to 32.161 ms, and the over-budget share from 50.7 to 57.2
percent. It is therefore not live-admitted. Exact shader support remains a
future batching primitive, not evidence that the current per-member transport
is profitable.

The task read arena now also shares immutable captured bytes across packet
bindings. Each journal access index remains distinct, while a task-local pool
interns bytes only after a typed physical-range/content-digest match and a
full byte comparison, so neither a hash collision nor equal bytes at a
different address can authorize reuse. Ordinary single-packet execution does
not retain the pool. This closes the remaining 97.9-percent duplicate-capture
ownership path without weakening per-packet ordering; its live effect must be
measured separately from the rejected-program rollback.

Planning now performs the immutable program-shape half of compute admission
before task execution. A typed definitely-CPU disposition carries the exact
refusal reason; only packets whose program shape passes can request the later
target, access, TMEM, and generation admission. Missing state remains a loud
runtime concern. This removed the speculative stage/decode followed by a
second CPU stage/decode for 63,224 of 80,156 sustained-route members. On the
clean 1,600-pump route, p95 fell from 43.410 to 40.368 ms, mean from 31.069 to
29.199 ms, and the over-budget share from 50.7 to 39.4 percent. The result is
promising but not yet the required ten-run quiet-machine gate.

Raw-DPC planning no longer runs a speculative prepare/decode followed by the
authoritative decode. A command-only seed preflight performs no placeholder
TMEM allocation; one planning-only decode derives the exact journal and a
sealed adapter pushes it into the coordinator. The planning output type owns
neither a submitted ticket nor staged execution state, while ordinary decode
still rejects any exact-journal disagreement loudly. The previous 80,000-plan
census attributed 687.249 ms to probe prepare/decode alone; the one-pass live
effect remains to be measured after the linked shell is rebuilt.

The two largest coverage/fog CPU programs now enter a closed exact-program
specialization for their combiner and terminal RGBA16 write. Every skipped
generic terminal condition is part of the fallible proof. The specialized and
generic paths matched across 131,072 alpha/channel-boundary comparisons and
six full-frame fixtures repeated ten times. Twenty alternating release
microbenchmark samples reduced a 300x220 exact-program raster from a 1.897 ms
median to 1.458 ms, a 23.1-percent reduction. This is kernel evidence only;
the sustained WM2000 gate remains authoritative. With presentation caching
disabled, the rebuilt one-pass-planning plus CPU-specialization binary
improved the clean 1,600-pump result from 40.368 to 36.126 ms p95, 29.199 to
25.649 ms mean, and 39.4 to 13.6 percent over budget. This is one clean run,
not the required repeatability gate, and leaves a 2.793 ms p95 gap to the
33.333 ms line.

The next sustained-tail profile identified
`fc1596a3/f0fffe38/0018acef/00504240` as the new dominant exact CPU program in
the slowest fields. A second closed program proof specializes only its fog
lerp combiner and deliberately retains the shared noise-dither, blend,
coverage, and packing stages. Its shortcut matched the generic combiner over
all 65,536 texel-alpha/primitive-alpha pairs with deterministic channel
variation and matched three complete-frame fixtures ten times. Twenty
alternating release samples reduced the exact-program microbenchmark median
from 0.413 to 0.309 ms, a 25.2-percent kernel reduction. Its sustained live
effect was smaller but positive: the comparable instrumented 1,600-pump p95
fell from 36.837 to 35.942 ms. In the slowest five percent of fields, the
program's CPU bucket fell from 6.830 to 5.945 ms per frame. The remaining
2.609 ms p95 gap therefore cannot be closed by this specialization alone.

That same run made the next repeated-work target explicit. In the slowest five
percent of fields, combined texrect-and-TMEM packets consumed 3.853 ms per
frame, versus 0.242 ms for texrect-only, 0.254 ms for TMEM-only, and 0.063 ms
for fill-only packets. The task-tail analyzer now understands the typed
non-triangle partition and per-segment compute program fields, correlating
both CPU and compute buckets with the exact drawn frames. A same-frame
counterfactual ranks the broader CPU triangle population ahead of that one
packet shape: removing every CPU-triangle bucket would lower p95 by at most
8.625 ms, while removing every non-triangle bucket would lower it by at most
2.725 ms and removing only combined texrect/TMEM would lower it by at most
1.328 ms. These are correlation ceilings, not predicted speedups.

The first ordered CPU triangle batching tranche is enabled by default;
`FN64_RAW_DPC_TASK_CPU_COLOR_BATCH=0` disables it for same-binary A/B
measurement. Compatible same-target,
depth-free triangle members move one full accumulator through the task instead
of cloning a seed and private shadow for every packet. Each packet still owns
an independently ordered, journal- and digest-bound sparse publication token;
typed generation reservations reject target substitution, skipped generations,
and stale or reordered publication. CPU/compute, depth, and incompatible-target
boundaries move the final accumulator into the private registry once. TMEM
staging also advances its already-validated word plan directly rather than
cloning the plan for a second scan. This tranche deliberately does not combine
the scalar triangle raster walks, so its live ceiling is the eliminated
allocation and framebuffer-copy work. The first two counterbalanced
1,600-pump pairs used one release binary and changed only this flag.
Candidate/control p95 was 34.173/34.961 ms and 34.539/35.447 ms; mean was
24.692/25.387 ms and 25.078/25.589 ms. A later clean same-binary comparison on
the optimized stack measured 30.837 ms with batching versus 31.719--31.941 ms
without it. Ten consecutive 1,600-pump batching runs then completed with all
15 framebuffer heartbeat hashes identical through swap 900: mean was
22.949--23.305 ms, p95 30.728--31.545 ms, p99 34.598--36.209 ms, and max
36.803--37.894 ms. No late audio callback was recorded. That clears the
deterministic default-on gate and proves a repeatable p95 improvement, but the
p99/max tail still exceeds the 33.333 ms field budget.

`FN64_TEXRECT_TIMING_CENSUS=1` provides the next exact specialization
ranking. It keys successful CPU texrects by the complete combiner, other-mode,
target, LUT, tile descriptor, address controls, tile bounds/parity, and axis
orientation, and reports calls, requested/clipped pixels, total/max elapsed
nanoseconds, and cost per clipped pixel. Periodic cumulative rows plus a
thread-exit tail snapshot close bounded-run evidence; an explicit flush seam
is available for backend teardown. The armed census includes its aggregation
and reporting overhead in outer task/frame clocks, so it is attribution
evidence only, never an authoritative p95 comparison. The disabled path reads
only a cached enable flag and performs no clock, key construction, locking, or
map traversal.

The first complete 1,600-pump census recorded 25,725 successful texrect calls
and 1.290 seconds in the executor. The rank-one exact program accounted for
12,680 calls and 537.8 ms: CI4 texels, RGBA16 TLUT and target, point sampling,
and the exact `fcffffff/fffdf6fb` plus `0000acef/005041c8` fragment state. A
closed admission type now specializes that exact sampler while every other
shape retains the generic path. `FN64_TEXRECT_RANK_ONE_SPECIALIZATION=0`
disables only this admission for same-binary live A/B runs. Mutating each of
the 24 admitted fields falls
back; boundary coordinates, 50,000 deterministic coordinate mutations, and
invalid source/TLUT bytes match the generic oracle. Ten alternating release
rounds reduced the sampler by 69.3 percent and a complete 64x64 texrect draw by
27.0 percent, with identical final target bytes. This is bounded kernel
evidence. Two counterbalanced 1,600-pump same-binary pairs then kept CPU color
batching enabled and changed only this specialization. Candidate/control p95
was 33.447/33.623 ms and 33.584/33.712
ms; mean was 24.233/24.398 ms and 24.319/24.394 ms. Every recorded framebuffer
hash matched through swap 900. The small positive effect repeats, but neither
run reaches the required margin or ten-run gate, so wider texrect shapes remain
subordinate to the higher-ceiling ordered CPU triangle work.

`FN64_TASK_CPU_PHASE_CENSUS=1` supplies attribution for the remaining dominant
ordered CPU program without changing its execution algorithm. It admits only
depth-free, shaded, textured RGBA16 triangle-only members whose exact program
key is `fc15fea3/f00ff23f/0018acff/0f0a7008`, and reports cumulative source
binding/load, TMEM prefix capture, schedule/decode/row-preparation/raster,
candidate seed/copy, sparse-checkpoint, guest-payload, and sparse-publication
time. The existing CPU-member clock supplies the denominator and an explicit
residual. Source/load is further closed over packet read binding, per-load
access binding, transaction/neutral validation, word staging/block validity,
and finish/projection/effect subphases, with load/source/word/destination and
materialized-byte denominators. Decode/row preparation and raster remain one
bucket because the current command loop interleaves them; separating them
would require a semantic refactor or per-draw clocks. A fixed-size task-local
accumulator is merged only after the task's final ordered publication. The
disabled path performs one cached flag check and creates no clock, map,
allocation, or program walk. As with the texrect census, an armed run is
attribution evidence and not authoritative p95/p99 evidence.

The first complete exact-key census attributed 2,015.443 ms across 43,156 hot
members: 839.597 ms to source binding/load, 747.653 ms to the combined
schedule/decode/row/raster phase, 415.877 ms to residual work, 8.770 ms to
prefix capture, and 3.546 ms to candidate seed/copy. Prefix snapshots are
therefore not the next bottleneck despite their framebuffer-like copy shape.
The first source/load tranche replaces each load's temporary source-reference
vector and repeated linear captured-read scans with one packet-sized, exact
access-indexed authority. Binding rejects missing, duplicate, out-of-range, or
descriptor-mismatched reads before execution; TMEM words and partial-fill
seeds then perform checked direct lookup. Two counterbalanced candidate/control
pairs kept every recorded framebuffer hash and logical presentation digest
identical while improving drawn-frame p95 by 0.243--0.389 ms before a profiling
boundary correction. With packet binding charged to the same source/load
bucket on both sides, one further candidate run reduced that phase from
835.27 ms in both controls to 807.93 ms, and total hot-member time from
2,019--2,023 ms to 1,991.46 ms. Its p95 was 33.313 ms, only 0.020 ms inside the
field budget; this is a retained mechanism win, not reliable-budget or
ten-run evidence.

Neutral TMEM staging also materializes each renderer-neutral transfer word
once into the private validated word plan. Validation borrows that exact plan,
which is then moved into the staged transaction; the former second conversion
and allocation are gone without changing the public staging API, word
poisoning, destination coverage, or proposal identity.

The next bounded source/load candidate keeps the generic move-only physical
word payload seam for hostile and non-production callers, but the exact
production loop now stages only the private cursor's next word. That
crate-private route accepts physical lanes but no caller-selected word,
packet/load binding, or cursor index. It still independently checks the
expected defined-lane mask and physical fragment on every word, poisons the
packet-local transaction on rejection, advances every touched lane's
generation, preserves undefined backing bytes while clearing their validity,
and leaves LoadBlock footprint promotion unchanged. This is a mechanism
candidate only: it has no performance claim until a same-binary candidate /
control census and the required live validation runs are attached.

The first counterbalanced 1,600-pump control/candidate pair at `d6322dd4` /
`304af2c7` used identical task and hot-member populations (2,190 tasks,
43,156 members, 47,324 loads, and 9,871,664 staged words). The cursor-owned
route reduced word-stage time from 346.123 ms to 98.439 ms (-71.6%) and the
attributed CPU-member total from 1,949.999 ms to 1,689.002 ms (-13.4%). Drawn
p95 fell from 33.264 ms to 32.189 ms, while all 15 sampled framebuffer hashes
through swap 900 remained identical. This is retained A/B evidence, not the
ten-run deterministic-fix bar or evidence of comfortable field-budget margin.

Every accepted destination byte in a completed TMEM load also has one packet
`next_generation`: the physical plan proves destination coverage equals the
union of every planned word's eight lanes, successful finish proves every word
staged, and staging assigns that generation before validity handling. A
private completion capability now carries that proof, so immutable projections
retain one scalar generation while durable TMEM keeps its per-byte generation
array. Render IR streams the scalar as the identical repeated big-endian field
under the frozen SHA-256 domain. The counterbalanced `304af2c7` / `f9eafb5e`
pair kept all 47,324 loads and 78,973,312 projected bytes identical while
reducing finish/project/effect time from 338.487 ms to 300.463 ms (-11.2%) and
CPU-member time from 1,698.750 ms to 1,666.406 ms (-1.9%). All 15 framebuffer
hashes through swap 900 matched. Drawn p95 moved from 31.934 ms to 32.212 ms,
so this is a retained phase/allocation win, not a frame-tail improvement claim.

Scheduled raw triangles now carry a private exact `RawTriangle`, decoded
allocation-free directly from the neutral plan's authoritative u32 wire words
during plan collection. The carrier retains a typed missing-opcode or concrete
decode failure until the existing named execution-error boundary; routing,
provenance, and raster semantics are unchanged. This removes the per-triangle
raw-word clone, temporary byte vector, and decoded-word vector. Under the
observed 43,156 single-triangle members, those represented 129,468 allocations
and about 19.76 MiB of materialized payload. Direct-u32 and byte decoding match
across all eight triangle opcodes, with mutation and malformed-route coverage;
the allocation count is structural evidence. The counterbalanced `f9eafb5e` /
`60a8dfce` pair retained identical task/member/load populations and reduced
schedule/decode/row-prep/raster time from 758.289 ms to 738.898 ms (-2.6%) and
CPU-member time from 1,668.004 ms to 1,646.786 ms (-1.3%). All 15 framebuffer
hashes through swap 900 matched. Drawn p95 was 31.498 ms for control and
31.654 ms for candidate, so this is a retained phase/allocation win rather
than a frame-tail improvement claim.

The shell also has a default-off presentation-cache experiment for the observed
two presentation requests per WM2000 swap. Unset or
`FN64_PRESENT_CACHE=0` is `disabled`; `FN64_PRESENT_CACHE=observe` captures and
compares the same exact dependencies while always redrawing; and the existing
`FN64_PRESENT_CACHE=1` value is `suppress`, where an exact hit skips the
pump-driven redraw. The observe/suppress pair therefore supplies the same
logical dependency samples on both sides of a same-binary A/B while
changing only suppression. Startup, heartbeat, and final logs name the mode.
An armed pump sequence emits one canonical `[present-dependency-seq]` receipt
for every measured pump, including the bounded final pump. `Cacheable` rows
bind VI origin, stride, output extent, blanking, exact dependency byte count,
overscan/zoom policy, and the SHA-256 computed during the
same framebuffer traversal that performs the collision-free byte comparison
against the prior successful submission.
`Uncacheable` rows retain a typed overlay, frame-trip, frame-dump, missing-
framebuffer, unavailable-surface, outside-RDRAM, or unaligned-framebuffer
reason. Mode, exact-hit result, redraw/suppress disposition, cache generation,
invalidation count, FNV heartbeat, and probe time are diagnostics rather than
dependency identity.
The dependency key owns the VI origin and geometry plus the exact word-rounded
RGBA5551 source bytes; comparison borrows live RDRAM without allocating, and
the snapshot advances only after a successful surface render. A separate
generation invalidates that authority when overlay/HUD composition closes or
toggles, overscan or zoom-fill policy changes, the window resizes or changes
scale/fullscreen, or a surface submission fails. OS redraw/expose, overlay,
tripwire, and frame-dump paths always redraw. Heartbeats and the final
`[fn64-present-cache]` row report the cumulative request/hit/miss denominator,
successful and failed submits, invalidations, and a logical dependency digest
with its sample and byte counts, so skipped submissions no longer disappear
from the experiment. One same-binary run changed p95 only from 40.368 to 40.237
ms, too small for a claim under the measured background-load noise, so it
remains opt-in pending a quiet counterbalanced A/B.

For a canonical 1,600-pump Observe/Suppress pair, run
`tools/compare_wm2000_present_dependencies.py OBSERVE.log SUPPRESS.log`. The
comparator rejects missing, duplicate, noncontiguous, mixed-mode, or malformed
rows and any per-pump dependency-identity difference; disposition differences
are the experiment rather than an identity mismatch. This receipt does not
weaken exact suppression authority: the logged SHA-256 is cross-run comparison
evidence, while suppression still requires equality of every owned dependency
byte in the current cache generation. OS expose/redraw, policy invalidation,
and failed surface-submission retry behavior remain authoritative and
unchanged.

## Sources and nonclaims

The semantic oracle is fn64's existing CPU raster and its cited allowed
sources: public N64 documentation, pinned MIT RT64, and the repository's own
behavioral specs. The plan does not read or use a GPL runtime. It does not
claim that existing RGBA8 diagnostic GPU output is guest-correct, nor that a
GPU result is portable until the same byte-identity gates pass on another
supported adapter.

## Incremental-vs-exact attribute stepping differential (2026-09-06)

The CPU raster loop this plan's GPU path is certified byte-identical against
evaluates every attribute plane two ways. Inside a run of adjacent covered
pixels it advances the previous pixel's value by the masked X slope
(`AttributeSpanRow::step`); on a run break -- the first covered pixel of a
row, or the pixel after a coverage hole -- it re-evaluates the exact span
formula from the row latch (`AttributeSpanRow::interpolate`). Nothing
asserted the two agreed, and a disagreement would sit inside the oracle
itself, invisible to a certification that compares GPU against CPU rather
than CPU against itself.

`crates/fn64-render-wgpu/src/targets/raw_triangle/tests/stepping_differential.rs`
now closes that with a proptest differential over 256 generated
shaded-and-textured (`0x0e`) triangles: rasterizing with production's
stepping and rasterizing with every pixel forced onto the exact path must
write byte-identical targets. A test-only `Stepping` enum carries the arm
through a thread-local read once per draw, so no production signature
changes; the exact arm also suppresses row parallelism, because rayon
workers do not inherit the thread-local.

**Result: the property passes.** The two paths agree over the generated
domain, including plane derivatives large enough to wrap an `i32` inside one
row and small enough to mask to zero.

Three companion tests keep it from passing vacuously, and the first of them
caught a real vacuity during development: driven under WM2000's own measured
`OtherMode` (`0x0008_acef / 0x0050_41c8`), all 256 cases rasterized
successfully while changing **zero** bytes of the target, so the property was
comparing two untouched buffers and would have passed against any stepping
bug. The harness now draws with blending off (`OtherMode::from_wire(0, 0)`),
under which 116 of 256 generated cases write pixels.

**The byte differential's measured sensitivity floor is between `1 << 5` and
`1 << 6` Q16.16 units of drift per pixel.** By hand-applied mutation of
`triangle_span.rs`: a `step` adding `1 << 20` per pixel, a `step` masking
`!0x1fff`, a `step` adding `1 << 6`, and an `interpolate` whose `x_step`
gains an `x`-proportional term are all KILLED. A `step` adding `1 << 5`, a
`step` adding an unconditional `+1` per pixel, and a `step` masking `!0x1e`
all SURVIVE it.

An earlier version of this section claimed the `!0x1e` survivor was *provably*
unobservable because the divergence fell below output quantization. **That was
wrong**, and was falsified by the unconditional `+1` result: `+1` per pixel is
a systematic divergence on every plane, every pixel, every case -- the exact
defect class the differential exists to catch -- and it passes. Quantization
(`>> 14` then `>> 4` for shade, S10.5 for texture) lowers the *rate* at which
a small delta reaches a written byte; it does not bound that rate to zero.

The gap is closed by two direct tests in the same file,
`stepping_equals_exact_evaluation_over_a_run` and
`..._over_generated_planes`, which compare `step` against `interpolate` in
their own Q16.16 units with no rasterizer in between. Their floor is one unit
-- the smallest divergence that can exist -- and they KILL every mutant above,
including all three the byte differential misses. A change to this loop
(Task 6.1 rewrites it) must be measured against BOTH.

Blast radius, for the same reason: `interpolate` is
`latched + (dx & !0x1f) * (x - base_x)` and `step` is `value + (dx & !0x1f)`,
a closed form and its recurrence over the *same* latch and the *same* masked
`dx`. This pair is an oracle for accumulation defects -- wrapping, `as i32`
truncation, run-boundary handling -- and not for formula defects in the shared
subexpressions (the mask, the `do_offset` and `x_fraction` corrections, the
row latch), which cancel exactly on both sides. Those need an oracle outside
the pair, such as the RT64 parity corpus.
