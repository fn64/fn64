# Multi-ROM & Live-Audio Performance Baseline (K10)

Post-fix performance baseline receipt for Keel task
[`keel/tasks/K10-measure-performance.md`](../keel/tasks/K10-measure-performance.md)
after the `#97`/`#86`/`#98`/`#99` performance wave.

For current app measurements see the [desktop performance recorder](PERF-RECORDER.md).

## Baseline Identity

| Field | Value |
|---|---|
| Commit SHA | `3b547cb3f2db9a97ba20e8f5e09ebd1bd81934e3` (`main`) |
| Date | `2026-12-08` |
| Host | Apple M5 Max, 18 cores, 128 GiB RAM, macOS 27.2.1 (`26B131`) |
| Contention guard | `scripts/benchmark-wm2000-render.zsh --check-contention` clean before each suite |
| Renderer | `fn64-render-wgpu` (`FN64_RENDER=wgpu`, headless post-VI delivery, `FN64_PARALLEL_RASTER=1` default) |
| Write barrier | `FN64_MPROTECT_BARRIER=1` |
| Audio backend | Live CoreAudio via `fn64-audio` `CpalBackend` (32 kHz guest -> 48 kHz stereo device-default with band-limited resampling), plus `FN64_NO_AUDIO=1` control on World Tour |
| Gate script | `scripts/check-rom-perf.py` (`--self-test`: 18/18 passed; default budgets `--max-p95-ms 16.7`, `--max-underrun-pct 0.0`, `--warmup-fields 60`) |

### Execution Lanes Measured

Two distinct execution lanes were exercised against `3b547cb3`, both built in
`--release` with `debug = 1` and `codegen-units = 1` on the hot handwritten
`fn64` crates (`fn64-abi`, `fn64-audio`, `fn64-cpu-runtime`,
`fn64-render-wgpu`, `fn64-runtime`):

1. **Dense-AOT (`production-aot`)**: out-of-tree `worldtour-shell`
   (`worldtour-block-boot` with `--features shell`, `FN64_SHELL_HEADLESS_FRAMES`,
   `FN64_ABSENT_N64DD=1`).
2. **Cold-boot dynamic (`dynamic-mapped-runtime`)**: out-of-tree zero-config
   headless runner emitting the exact `scripts/check-rom-perf.py` heartbeat
   grammar with live `CpalBackend` audio, `InteractiveConstantSpace` retention,
   host-boundary history disabled, and optional 60 Hz real-time VI pacing
   (`16.667 ms` per field).

## Multi-ROM `check-rom-perf.py` Receipts

All timings below are from **unsampled** runs (no `sample` profiler attached)
on a quiet machine. Steady-state spans exclude `vi_field <= 60` warmup.

| Cart | Title (Engine / uCode) | Lane & Mode | Fields | Steady `pump_ms` p50 | Steady `pump_ms` p95 | Steady `pump_ms` max | Worst Audio Underrun | Nonzero PCM Samples | Unique Presents | Gate Verdict |
|---|---|---|---|---|---|---|---|---|---|---|
| `NWNE` | WCW vs. nWo: World Tour (AKI / `F3DEX`) | Dense-AOT, unpaced, `FN64_NO_AUDIO=1` (3 runs) | 120..600 | 9.2–9.4 ms | 10.8–11.5 ms | 11.0–12.5 ms | n/a (`DISABLED`) | 0 (flag) | 270 (3/3) | **PASS** (hash `600=13c65b1784947bb3` 3/3) |
| `NWNE` | WCW vs. nWo: World Tour (AKI / `F3DEX`) | Dense-AOT, unpaced, live CoreAudio (3 runs) | 120..600 | 9.3–9.5 ms | 10.8–11.0 ms | 11.1–11.6 ms | 0.00% (`0/48,128`)* | 0 (logos) | 270 (3/3) | **PASS** (hash `600=13c65b1784947bb3` 3/3) |
| `NWNE` | WCW vs. nWo: World Tour (AKI / `F3DEX`) | Dense-AOT, unpaced, live CoreAudio (3 runs, 3D attract) | 120..1200 | 15.3–15.5 ms | 19.0–21.1 ms (`#720`); 17.0–17.9 ms (steady 3D) | 64.9–69.9 ms (`#720`) | 0.00% (`0/48,128`)* | 368,381 | 533 (3/3) | **FAIL** (`p95 > 16.7 ms`, `OVER-16.7ms`) |
| `NSME` | Super Mario 64 (Nintendo EAD / `Fast3D`) | Cold-boot dynamic, unpaced, live CoreAudio | 120..600 | 238.1 ms (`#420`); 9.0–9.6 ms (`#300..#360`); 14.9–18.0 ms (`#480..#600`) | 341.4 ms (`#420`); 15.0–15.1 ms (`#300..#360`); 183.7–190.4 ms (`#480..#600`) | 385.2 ms (`#420`) | 90.20% (`#420`); 0.00% (`#240..#360`); 82.4–82.7% (`#480..#600`) | 414,501 | 333 | **FAIL** (`p95 > 16.7 ms`, underrun) |
| `NSME` | Super Mario 64 (Nintendo EAD / `Fast3D`) | Cold-boot dynamic, 60 Hz paced, live CoreAudio | 120..600 | 245.5 ms (`#420`); 9.9–10.5 ms (`#300..#360`); 13.2–19.3 ms (`#480..#600`) | 365.6 ms (`#420`); 16.1–16.6 ms (`#300..#360`); 189.6–192.7 ms (`#480..#600`) | 393.1 ms (`#420`) | 92.18% (`#420`); 0.00% (`#300..#360`, `0/192,512`); 83.6–83.8% (`#480..#600`) | 414,501 | 333 | **FAIL** (`p95 > 16.7 ms`, underrun) |
| `NK2E` | Snowboard Kids 2 (Racdym/Atlus / `F3DEX2`) | Cold-boot dynamic, unpaced, live CoreAudio | 120..360 | 8.5 ms | 9.6 ms | 10.2 ms | 0.00% (`0/50,176`)* | 0 (logos) | 70 | **PASS** |
| `NK2E` | Snowboard Kids 2 (Racdym/Atlus / `F3DEX2`) | Cold-boot dynamic, unpaced, live CoreAudio | 120..600 | 79.2 ms (`#540`); 7.7–8.6 ms (`#120..#420`) | 190.0 ms (`#540`); 9.3–10.4 ms (`#120..#420`) | 205.0 ms (`#540`) | 76.96% (`#540`); 0.00% (`#120..#420`) | 76,720 | 117 | **FAIL** (`p95 > 16.7 ms`, underrun) |
| `NK2E` | Snowboard Kids 2 (Racdym/Atlus / `F3DEX2`) | Cold-boot dynamic, 60 Hz paced, live CoreAudio | 120..600 | 78.8 ms (`#540`); 7.9–8.9 ms (`#180..#420`) | 186.1 ms (`#540`); 9.7–10.1 ms (`#180..#420`) | 207.5 ms (`#540`) | 76.96% (`#540`); 0.00% (`#180..#420`, `0/480,256`) | 76,720 | 117 | **FAIL** (`p95 > 16.7 ms`, underrun) |
| `NSKE` | Snowboard Kids (Racdym/Atlus / `F3DEX`) | Cold-boot dynamic, unpaced, live CoreAudio | 120..360 | 21.4 ms | 23.8 ms | 260.7 ms (`#120`) | 36.42% (`54,828/150,528`, `#300`) | 0 (logos) | 45 | **FAIL** (`p95 > 16.7 ms`, underrun) |
| `NSKE` | Snowboard Kids (Racdym/Atlus / `F3DEX`) | Cold-boot dynamic, 60 Hz paced, live CoreAudio | 120..360 | 21.8 ms | 24.1 ms | 267.2 ms (`#120`) | 38.19% (`59,438/155,648`, `#300`) | 0 (logos) | 45 | **FAIL** (`p95 > 16.7 ms`, underrun) |
| `NWXE` | WWF WrestleMania 2000 (AKI / `F3DEX2`) | Cold-boot dynamic, unpaced, live CoreAudio (`FN64_ABSENT_N64DD=1`) | 120..300 | 51.4 ms (`#120`); 5.9–6.2 ms (`#180..#300`) | 206.8 ms (`#120`); 53.5–59.4 ms (`#180..#300`) | 220.9 ms (`#120`) | 69.14% (`#120`); 41.2–49.2% (`#180..#300`) | 0 (logos) | 35 | **FAIL** (`p95 > 16.7 ms`, underrun) |

\* Unpaced runs with `pump_ms < 16.7 ms` outrun CoreAudio's 48 kHz real-time drain
(`fn64-audio` logs `output ring exceeded 24000 samples; dropped ... oldest`), so
their `0.00%` underrun proves throughput exceeds 1x real time rather than proving
zero starvation under 60 Hz pacing. The 60 Hz paced `NSME` (`#300..#360`:
`0/192,512` slots) and `NK2E` (`#180..#420`: `0/480,256` slots) windows confirm
true real-time `0.00%` CoreAudio underrun whenever `pump_ms` stays under 16.7 ms.

## Top-5 Active CPU Symbols (`sample <pid> 3 1`)

Captured live via `scripts/check-rom-perf.py --sample-on-regression` (which runs
macOS `sample <pid> 3 1` at the first steady-state regression). Parked-thread
idle wait syscalls (`__psynch_cvwait`, `semaphore_wait_trap`,
`__workq_kernreturn`, `semaphore_wait_signal_trap`, `semaphore_timedwait_trap`)
are listed as context and excluded from the top-5 active CPU leaves below.

### 1. WCW vs. nWo: World Tour (`NWNE`) — Dense-AOT, 3D Ring Attract (`vi_field` #720+)

Excluded idle waits: `__psynch_cvwait` (7519), `semaphore_wait_trap` (4877),
`__workq_kernreturn` (3820), `semaphore_wait_signal_trap` (1904).

| Rank | Samples | Active CPU Symbol (demangled) |
|---|---|---|
| 1 | 211 | `<fn64_render_wgpu::tmem::sample::BoundPreparedTextureSampler<fn64_render_wgpu::tmem::physical::PendingTmemPrefixImage>>::sample` |
| 2 | 209 | `_platform_memcmp` |
| 3 | 148 | `fn64_render_wgpu::targets::raw_triangle::raster_triangle_scalar::<fn64_render_wgpu::tmem::physical::PendingTmemPrefixImage>` |
| 4 | 127 | `<fn64_abi::recompiled::CanonicalExecutableMutationStateV1>::changed_ranges_from_view` |
| 5 | 120 | `fn64_render_wgpu::vi_scanout::restore_dither_row_typed` |

*(6th active leaf: `_platform_memmove`, 119 samples.)*

### 2. Super Mario 64 (`NSME`) — Cold-Boot Dynamic, Press Start Screen (`vi_field` #420+)

Excluded idle waits: `__psynch_cvwait` (8325), `semaphore_wait_trap` (8274),
`__workq_kernreturn` (4170), `semaphore_wait_signal_trap` (2083).

| Rank | Samples | Active CPU Symbol (demangled) |
|---|---|---|
| 1 | 1003 | `fn64_abi::recompiled::runners::run_catalog_block_program_dynamic` |
| 2 | 117 | `sha2::sha256::compress256` |
| 3 | 103 | `fn64_cpu_runtime::decoder::dispatch::decode` |
| 4 | 68 | `_xzm_free_tc` |
| 5 | 64 | `_xzm_malloc_tc` |

*(6th active leaf: `fn64_abi::write_barrier::guard::disarm_and_capture`, 48 samples.)*

### 3. Snowboard Kids 2 (`NK2E`) — Cold-Boot Dynamic, Intro Scene (`vi_field` #480+)

Excluded idle waits: `__psynch_cvwait` (8343), `semaphore_wait_trap` (8323),
`__workq_kernreturn` (4174), `semaphore_wait_signal_trap` (2086),
`semaphore_timedwait_trap` (389).

| Rank | Samples | Active CPU Symbol (demangled) |
|---|---|---|
| 1 | 930 | `fn64_abi::recompiled::runners::run_catalog_block_program_dynamic` |
| 2 | 111 | `sha2::sha256::compress256` |
| 3 | 109 | `fn64_cpu_runtime::decoder::dispatch::decode` |
| 4 | 75 | `_xzm_free_tc` |
| 5 | 69 | `_xzm_malloc_tc` |

### 4. Snowboard Kids (`NSKE`) — Cold-Boot Dynamic (`vi_field` #120+)

Excluded idle waits: `__psynch_cvwait` (8228), `semaphore_wait_trap` (8195),
`__workq_kernreturn` (4114), `semaphore_wait_signal_trap` (2054),
`semaphore_timedwait_trap` (2027).

| Rank | Samples | Active CPU Symbol (demangled) |
|---|---|---|
| 1 | 494 | `fn64_abi::recompiled::runners::run_catalog_block_program_dynamic` |
| 2 | 120 | `_platform_memmove` |
| 3 | 94 | `_xzm_free_tc` |
| 4 | 81 | `sha2::sha256::compress256` |
| 5 | 76 | `_xzm_malloc_tc` |

### 5. WWF WrestleMania 2000 (`NWXE`) — Cold-Boot Dynamic (`vi_field` #120+)

Excluded idle waits: `semaphore_wait_trap` (8134), `__psynch_cvwait` (8095),
`__workq_kernreturn` (4098), `semaphore_wait_signal_trap` (2046).

| Rank | Samples | Active CPU Symbol (demangled) |
|---|---|---|
| 1 | 873 | `fn64_abi::recompiled::runners::run_catalog_block_program_dynamic` |
| 2 | 137 | `sha2::sha256::compress256` |
| 3 | 77 | `_xzm_free_tc` |
| 4 | 67 | `_xzm_malloc_tc` |
| 5 | 66 | `fn64_cpu_runtime::decoder::dispatch::decode` |

*(6th active leaf: `_tlv_get_addr`, 51 samples.)*

## Key Findings for Next Optimization Wave

1. **Dense-AOT (`NWNE`)**: The 600-field logo phase sits well inside budget
   (9.3–9.5 ms p50, 10.8–11.0 ms p95), but crossing into the 3D ring attract
   demo (fields 720–1020) pushes steady p95 to 17.0–17.9 ms (and 19.0–21.1 ms at
   the field #720 transition). Active CPU splits across two dominant buckets:
   - **Software raster/TMEM/VI scanout** (479 samples combined across
     `tmem::sample`, `raster_triangle_scalar`, and `restore_dither_row_typed`).
   - **Executable-memory mutation diffing** (`_platform_memcmp` 209 +
     `changed_ranges_from_view` 127 = 336 samples), which remains hot even with
     `FN64_MPROTECT_BARRIER=1` active.
2. **Cold-boot dynamic (`NSME`, `NK2E`, `NSKE`, `NWXE`)**: Every cold-boot title
   shares the same three bottlenecks once 3D/active frames begin:
   - `run_catalog_block_program_dynamic` + `decoder::dispatch::decode` dominate
     dynamic execution (expected until AOT compilation or decoded-block caching
     is enabled).
   - `sha2::sha256::compress256` accounts for 81–137 samples (~10–14% of active
     CPU) on the hot dynamic path.
   - Per-dispatch heap churn (`_xzm_malloc_tc` + `_xzm_free_tc`, 144–170
     samples combined) rivals instruction decoding.
3. **Real-time audio correlation**: In every 60 Hz paced run, CoreAudio holds
   `0.00%` underrun whenever `pump_ms` stays below 16.7 ms (`NSME` `#300..#360`,
   `NK2E` `#180..#420`) and degrades proportionally as soon as `pump_ms` exceeds
   the 16.67 ms field budget. Note also that naive `std::thread::sleep` pacing
   on macOS wakes 1–3 ms late (`vi_interval_ms` p95 18.8–19.6 ms even when
   `pump_ms` is 8–10 ms), triggering `OVER-16.7ms` on `vi_interval_ms` rather
   than `pump_ms`.

## Reproducible Commands

Verify the gate script self-test and contention guard first:

```sh
python3 scripts/check-rom-perf.py --self-test
./scripts/benchmark-wm2000-render.zsh --check-contention
```

World Tour (`NWNE`) dense-AOT 600-field and 1200-field live-audio gates (supply
private `ROM`, `FN64_BOOT_CONTEXT`, and built `worldtour-shell` paths):

```sh
FN64_RENDER=wgpu FN64_ABSENT_N64DD=1 FN64_MPROTECT_BARRIER=1 \
FN64_SHELL_HEADLESS_FRAMES=600 FN64_SHELL_HEADLESS_QUIET=1 \
python3 scripts/check-rom-perf.py \
  --cmd "$WORLDTOUR_SHELL_BIN" \
  --expected-hash 600=13c65b1784947bb3

FN64_RENDER=wgpu FN64_ABSENT_N64DD=1 FN64_MPROTECT_BARRIER=1 \
FN64_SHELL_HEADLESS_FRAMES=1200 FN64_SHELL_HEADLESS_QUIET=1 \
python3 scripts/check-rom-perf.py \
  --cmd "$WORLDTOUR_SHELL_BIN" \
  --expected-hash 600=13c65b1784947bb3 \
  --sample-on-regression
```

Cold-boot dynamic live-audio gates (`NSME`, `NK2E`, `NSKE`, `NWXE`) via an
out-of-tree `dynamic-mapped-runtime` heartbeat probe compiled against `3b547cb3`:

```sh
FN64_MPROTECT_BARRIER=1 python3 scripts/check-rom-perf.py \
  --cmd "$K10_PROBE_BIN --rom \"$SM64_ROM\" --save-type eeprom4k --fields 600 --timeout-secs 60" \
  --warmup-fields 360 --sample-on-regression

FN64_MPROTECT_BARRIER=1 python3 scripts/check-rom-perf.py \
  --cmd "$K10_PROBE_BIN --rom \"$NK2E_ROM\" --save-type eeprom4k --fields 360 --timeout-secs 60"

FN64_MPROTECT_BARRIER=1 python3 scripts/check-rom-perf.py \
  --cmd "$K10_PROBE_BIN --rom \"$NK2E_ROM\" --save-type eeprom4k --fields 600 --timeout-secs 60" \
  --warmup-fields 420 --sample-on-regression

FN64_MPROTECT_BARRIER=1 python3 scripts/check-rom-perf.py \
  --cmd "$K10_PROBE_BIN --rom \"$NSKE_ROM\" --save-type eeprom4k --fields 360 --timeout-secs 60" \
  --sample-on-regression

FN64_ABSENT_N64DD=1 FN64_MPROTECT_BARRIER=1 python3 scripts/check-rom-perf.py \
  --cmd "$K10_PROBE_BIN --rom \"$WM2000_ROM\" --save-type sram --fields 300 --timeout-secs 60" \
  --sample-on-regression
```

## Nonclaims

- **Headless post-VI only**: no visible window, AppKit/winit event loop, Metal
  swap-chain present wait, or GPU-side wgpu submit latency was measured here.
- **Unpaced World Tour CoreAudio**: `worldtour-shell`'s
  `FN64_SHELL_HEADLESS_FRAMES` mode pumps unpaced; its `0.00%` underrun does not
  prove zero audio starvation under 60 Hz pacing during the 17.0–21.1 ms 3D
  attract fields (`#720..#1020`).
- **Dynamic vs. AOT**: `NSME`, `NK2E`, `NSKE`, and `NWXE` receipts above
  exercise `dynamic-mapped-runtime` (zero per-game config), not AOT-compiled
  native shards. WM2000's AOT `rs` lane closure and `.app` idle/contended
  re-verification remain tracked in
  [`docs/plans/WM2000-TIMING-PERFORMANCE-CLOSURE.md`](plans/WM2000-TIMING-PERFORMANCE-CLOSURE.md)
  and [`keel/bugs/B5-performance-baseline-open.md`](../keel/bugs/B5-performance-baseline-open.md).
- **Phase split**: `scripts/check-rom-perf.py` measures per-field `pump_ms`,
  audio underrun, and `sample` CPU leaves; fine-grained guest/join/raster/TMEM/
  upload/copyback/presentation attribution (`FN64_PUMP_CENSUS`) was not collected
  in this pass.

## Dynamic fetch follow-up (#464, 2026-12-12 UTC)

On NSME fields 361–420, median p95 pump time fell from 426.5 to 377.2 ms
across three paired runs. The same second of guest work took 13.96 s and
12.34 s of wall time respectively. **Both builds fail the 16.7 ms and audio
budgets.** The next scene hit the existing ZMODE_INTER coverage trap in a
longer baseline probe. These results end at field 420.

Baseline commit `97c5cf7e` and the same tree with
`crates/fn64-cpu-runtime/src/fetch.rs` blob `a00d74c8` ran on an 18-core M5 Max
with 128 GiB, macOS 27.2.1 (26B131), Rust 1.100.0. The K10 dynamic probe used
headless wgpu, live CoreAudio (32 to 48 kHz), no input and 60 Hz pacing.
The repository contention guard passed before, during and after each run.
Ollama was intermittently active on both builds. Run order was AB, BA, AB,
with A the baseline. No profiler ran during these six captures.

| Fields | Build | Pump p50 / p95 / worst ms | Wall VI/s | Changed images/s | Underrun slots |
|---|---|---|---|---|---|
| 301–360 | A1 | 12.1 / 19.0 / 25.1 | 59.48 | 59.48 | 0 / 97,280 |
| 301–360 | B1 | 11.7 / 17.9 / 22.1 | 59.56 | 59.56 | 0 / 97,280 |
| 301–360 | A2 | 13.4 / 19.3 / 25.0 | 59.51 | 59.51 | 0 / 96,256 |
| 301–360 | B2 | 12.4 / 18.6 / 22.7 | 59.59 | 59.59 | 0 / 96,256 |
| 301–360 | A3 | 12.0 / 19.3 / 25.2 | 59.52 | 59.52 | 0 / 96,256 |
| 301–360 | B3 | 11.1 / 17.8 / 22.5 | 59.76 | 59.76 | 0 / 96,256 |
| 361–420 | A1 | 280.3 / 426.0 / 460.8 | 4.32 | 0.79 | 1,242,400 / 1,333,248 |
| 361–420 | B1 | 242.2 / 388.9 / 402.2 | 4.85 | 0.89 | 1,096,324 / 1,186,816 |
| 361–420 | A2 | 278.6 / 426.5 / 459.9 | 4.30 | 0.79 | 1,249,740 / 1,340,416 |
| 361–420 | B2 | 249.9 / 377.2 / 410.1 | 4.86 | 0.89 | 1,093,900 / 1,184,768 |
| 361–420 | A3 | 271.8 / 432.4 / 461.0 | 4.28 | 0.79 | 1,253,856 / 1,345,536 |
| 361–420 | B3 | 245.6 / 375.3 / 404.2 | 4.87 | 0.89 | 1,092,508 / 1,183,744 |

Each window advanced 94,022,520 master cycles (1.003 simulated seconds).
The early window charged 2,026,343 instructions and changed 60 images.
The later window charged 55,011,141 and changed 11. All 420 pumps delivered
one VI interrupt and one ready field each. Display drops are unmeasured.
All six runs matched field-by-field on cycles, charged work, task counts and
last image hash. Final logical RDRAM and pre-resample PCM SHA-256 matched
(434,688 sample slots, 224,671 nonzero). CPU receipts counted 74,583,559
dynamic entries, zero dev-interpreter or unidentified entries, zero generation
misses and zero unsupported destinations. Bounded telemetry separately
counted 74,576,257 activations including 550,307 overflow activations.

A separate baseline `sample <pid> 3 1` after field 360 found 901 active
leaf samples in `run_catalog_block_program_dynamic`, 116 in tiny allocation,
83 in free and 80 in SHA-256 compression. The dispatch symbol includes
inlined work. On 10,000 warm activations per synthetic case, stack storage
for fetched instructions and words cut allocations including reallocations
from 30,000 to 10,000 for straight instructions and 40,000 to 10,000 for
branch pairs. The owned instruction evidence still allocates. A next
experiment could isolate the cost of repeated identity lookups in
`record_dynamic_execution` while testing hit and miss counts at capacity.

Use the out-of-tree K10 probe from above with the current host symbol
inventory, CPU counters and guest PCM capture enabled. Build against each
revision in release mode. Time the pump before post-VI hashing, use sorted
index `floor((n-1)*p)` and measure wall rates between pump completions.
The perf gate checks the two image hashes. The out-of-tree `report.py`
also compared the probe's final PCM and RDRAM digests, CPU counts, audio
buffer counts and per-field records after removing host timestamps and
pump durations. To compare the final digests directly, save the first
baseline log as `$BASE_LOG` and run the same extraction on every log.

```sh
./scripts/benchmark-wm2000-render.zsh --check-contention || exit 1
FN64_MPROTECT_BARRIER=1 FN64_PARALLEL_RASTER=1 "$K10_PROBE_BIN" \
  --rom "$NSME_ROM" --save-type eeprom4k --fields 420 --timeout-secs 100 \
  --pace-60hz > "$LOG" 2>&1
grep '^digests pcm=' "$LOG" > "$LOG.digests" || exit 1
cmp "$BASE_LOG.digests" "$LOG.digests" || exit 1
python3 scripts/check-rom-perf.py --log "$LOG" --warmup-fields 300 \
  --expected-hash 360=3b7e1593a069852b --expected-hash 420=93ccea18d9926d76
```

## Dynamic identity lookups (#474, 2026-12-12 UTC)

At `b3162593`, `record_dynamic_execution` searches the aggregate map with
`contains_key`, then calls `entry` for every hit or admitted insert. The
candidate (`live_program.rs` blob `ef6e9c1d`) checks the length first and
uses one `entry` for both admission and update. At 32,768 identities it
rejects only vacant entries.

| Synthetic workload | Hits | Inserts | Rejections | Map searches before / after | Allocation calls in each build |
|---|---:|---:|---:|---:|---:|
| 8 warm identities | 2,097,152 | 0 | 0 | 4,194,304 / 2,097,152 | 0 |
| 16,384 identities from empty | 245,760 | 16,384 | 0 | 524,288 / 262,144 | 34,980 |
| Full, alternating hit and miss | 131,072 | 0 | 131,072 | 393,216 / 262,144 | 0 |
| Full, misses only | 0 | 0 | 131,072 | 131,072 / 131,072 | 0 |

Both release ABI test binaries used Rust 1.100.0 and
`dynamic-mapped-runtime`. An out-of-tree probe replayed prebuilt runs from
`synthetic_runs` in `recompiled/tests/dynamic_execution.rs`. Cycle through
the eight warm keys in order. For the other rows, step by 7,919 modulo
each set size, using 8,192 distinct keys beyond the full map for misses.
Exclude setup, prefill and snapshots. Count hits as activations beyond
the first per identity, inserts as map growth and rejections from the
dropped activation counter. Search totals follow from those counts and
the two code paths above.

Separate builds counted allocation calls on the test thread, including
zeroed allocations and reallocations. Counts and SHA-256 digests of the
complete debug-formatted telemetry matched across both builds in AB and
BA order. The boundary test compares every aggregate and dropped counter
after 32,767 and 32,768 inserts, a rejected fault and a hit after a second
journal mutation.

Studio was busy with other builds. These counts establish fewer map
searches. Runtime and frame pacing remain unmeasured.

```sh
cargo test -p fn64-abi --lib --features dynamic-mapped-runtime identity_capacity
```
