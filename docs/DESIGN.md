# fn64 design — architectural map

Status: pre-alpha. fn64 boots OoT on RT64 and plays WM2000 on the all-Rust
stack (see `README.md`). This document is the compact architectural map
`AGENTS.md` requires at session start: crate layout, thread/memory boundaries,
and A/B migration invariants. Detailed per-subsystem specifications and dated
evidence live in modular files under `docs/design/` — open only the subsystem
doc(s) for the area you touch.

Every claim follows the clean-room protocol (`docs/CLEAN-ROOM.md`): our own
boot-ladder evidence, the mechanically extracted ABI surface, public libultra
manuals, public hardware documentation, and license-verified permissive N64
references. No GPL runtime implementation code was read.

## Subsystem design index

| Subsystem | Read when touching | Document |
|---|---|---|
| Runtime, presentation & inspection | `fn64-shell`, `fn64-app`, `fn64-ui`, `fn64-inspect`, `fn64-session` | [`docs/design/runtime-presentation.md`](design/runtime-presentation.md) |
| Render integration | `fn64-render*`, `fn64-certification`, `fn64-rt64-characterization` | [`docs/design/render-integration.md`](design/render-integration.md) |
| Toolchain boundary & two lanes (§1.0–§1.1) | `fn64-cpu-runtime*`, `fn64-recomp`, `fn64-boot-harness`, `fn64-release-harness`, `fn64-discover*` | [`docs/design/toolchain-and-lanes.md`](design/toolchain-and-lanes.md) |
| Threading model & scheduler (§2) | `fn64-runtime`, `fn64-abi`, `OSMesgQueue`, PI/SI/VI/AI/SP/DP | [`docs/design/threading-and-scheduler.md`](design/threading-and-scheduler.md) |
| Memory model & RDRAM (§3) | `rdram`, `MEM_*`, `RdramAddr`, watch/diagnostic hooks | [`docs/design/memory-model.md`](design/memory-model.md) |
| A/B migration, waves & provenance (§4–§6) | `fn64-diff`, `fn64-timing-trace`, trace comparators, wave history | [`docs/design/ab-migration-and-waves.md`](design/ab-migration-and-waves.md) |

## 1. Crate layout

```
fn64-runtime              core: scheduler, OSMesgQueue, timers, PI/SI/VI/AI plumbing, rdram model, overlays
fn64-abi                  the extern "C" surface recompiled code links against
fn64-boot-harness         shared generated-section bridge/registration and ABI-sized rdram allocation
fn64-release-harness      release-gate, certification, private-series, and generated-runner build machinery
fn64-title                per-title manifests, ROM identities, and controller-input schedules
fn64-rom-intake           ROM normalization, bounded archive extraction, header decoding, and canonical cache
fn64-session              boots any recognized ROM at runtime with no linked title: discovery, bootstrap import, thread 0
fn64-app                  platform-agnostic multi-title app core: title registry, launch policy, AppFlow state machine
fn64-ui                   host-neutral settings overlay, HUD, and typed UiSnapshot/UiCommand state machine
fn64-shell                window, input, audio out, ROM intake, and dedicated guest emulation
fn64-render-ir            GPU/runtime-independent render semantics, bounded replay records, move-only effect ownership
fn64-render-conformance   Rust-decoded replay fixtures and private-authority evaluation
fn64-render               backend-neutral render seam, exact microcode admission, diagnostic raw-DPC inspection
fn64-render-reference     deterministic pure-Rust ReferenceBackend
fn64-render-rt64          FFI bridge to RT64 (C++)
fn64-render-wgpu          pure-Rust production renderer: exact CPU/compute raster + host-GPU HD presentation
fn64-rt64-characterization inert RT64 literal-port portfolio for parity evidence
fn64-certification        executable behavioral evidence gates over the public renderer seams
fn64-cpu-runtime          linked typed execution runtime for generated VR4300 Rust runners
fn64-cpu-runtime-codegen  build-side Rust emitter and whole-ROM driver (§1.1 `rs` lane)
fn64-recomp               N64Recomp adapter for the comparison lane
fn64-audio                RSP audio ucode execution
fn64-diff                 first-divergence comparator, pure/no-I/O (§4 comparator lane)
fn64-timing-trace         producer-neutral typed device-timing wire and DeviceFabric capture adapter
fn64-discover-core        ROM discovery library: symbol/section metadata without a decomp (Phase D)
fn64-discover             ROM discovery CLI; re-exports fn64-discover-core
fn64-inspect              headless CLI, library, and MCP/JSON-RPC bridge for DL, TMEM, RDRAM diff, and hook inspection
fn64-net                  netplay session identity, all-peer admission, four-seat relay rooms, two-party runner bridges
fn64-relay-local          self-hostable WebSocket relay, WS/Direct LAN lockstep transport, and test proxy
fn64-save-format          versioned save-state container, schema/fixture discipline, explicit migration chain
fn64-extension-host       capability-scoped, fuel-metered WebAssembly extension host (opt-in feature)
fn64-diag                 diagnostic helpers and gated environment parsing (`diag_env`)
fn64-clock-fixtures       deterministic clock/timing test fixtures
```

(`fn64-rt64` is an older shorthand for `fn64-render-rt64`; later subsystem notes
occasionally use the short form.)

The workspace dependency graph is strictly one-way (asterisk marks optional
dependencies; leaf crates `fn64-runtime`, `fn64-render-ir`, `fn64-cpu-runtime`,
`fn64-recomp`, `fn64-diff`, `fn64-ui`, `fn64-app`, `fn64-save-format`, and
`fn64-diag` keep minimal or zero normal workspace edges):

```
fn64-shell               ──> fn64-abi, fn64-app, fn64-audio, fn64-boot-harness, fn64-extension-host*,
                             fn64-net, fn64-render, fn64-render-reference, fn64-render-rt64,
                             fn64-render-wgpu, fn64-rom-intake, fn64-runtime, fn64-save-format*,
                             fn64-session*, fn64-timing-trace, fn64-ui
fn64-session             ──> fn64-abi, fn64-audio, fn64-cpu-runtime, fn64-discover-core, fn64-render,
                             fn64-render-wgpu, fn64-runtime
fn64-boot-harness        ──> fn64-abi, fn64-audio, fn64-cpu-runtime*, fn64-runtime, fn64-title
fn64-release-harness     ──> fn64-abi, fn64-audio, fn64-boot-harness, fn64-cpu-runtime*, fn64-runtime
fn64-title               ──> fn64-runtime
fn64-rom-intake          ──> fn64-title
fn64-abi                 ──> fn64-audio, fn64-cpu-runtime*, fn64-render, fn64-runtime
fn64-audio               ──> fn64-runtime
fn64-render-reference    ──> fn64-render, fn64-runtime
fn64-render-rt64         ──> fn64-render, fn64-runtime
fn64-render-wgpu         ──> fn64-render, fn64-render-ir, fn64-runtime
fn64-render              ──> fn64-render-ir, fn64-runtime
fn64-rt64-characterization ─> fn64-render-ir, fn64-render-wgpu  (one-way leaf; nothing depends on it)
fn64-render-conformance  ──> fn64-render*, fn64-render-ir, fn64-render-reference*,
                             fn64-render-rt64*, fn64-render-wgpu*, fn64-runtime*
fn64-certification       ──> fn64-release-harness, fn64-render, fn64-render-rt64, fn64-runtime
fn64-discover            ──> fn64-cpu-runtime, fn64-cpu-runtime-codegen, fn64-discover-core,
                             fn64-release-harness*, fn64-runtime
fn64-discover-core       ──> fn64-abi, fn64-cpu-runtime, fn64-cpu-runtime-codegen,
                             fn64-release-harness*, fn64-timing-trace
fn64-cpu-runtime-codegen ──> fn64-cpu-runtime, fn64-recomp
fn64-timing-trace        ──> fn64-runtime
fn64-inspect             ──> fn64-render-ir, fn64-runtime
fn64-net                 ──> fn64-relay-local, fn64-runtime
fn64-relay-local         ──> fn64-runtime
```

Deterministic boot capture calls the ABI’s SI command executor directly so that
the runtime and discovery answer the same PIF frames. This requires the base
`fn64-abi` dependency. Dynamic host bindings remain feature-gated.

### Runtime, presentation, and inspection boundaries

- **Guest vs host threads:** The runtime admits strictly **one runnable guest
  thread at a time**. The windowed host runs guest emulation and RDP execution
  on dedicated host threads and presents on the main thread.
- **Renderer separation:** `fn64-render-wgpu` is the production renderer (exact
  CPU raster oracle/fallback + opt-in compute raster into guest RDRAM + 2x/4x
  host-GPU HD presentation). `fn64-render-reference` is the deterministic pure
  Rust reference backend; `fn64-render-rt64` is the parity oracle;
  `fn64-rt64-characterization` is a one-way inert leaf.
- **Interactive inspection (`fn64-inspect`):** Bounded live RDRAM/DL/TMEM/hook
  inspection over stdio JSON-RPC/MCP with reply-budget enforcement and
  deduplicated display-list traversal.

Full details: [`docs/design/runtime-presentation.md`](design/runtime-presentation.md)
and [`docs/design/render-integration.md`](design/render-integration.md).

### Timing and performance closure evidence

Live FullSync, direct-PIF, and timing closure measurements live in the
[timing and performance closure plan](plans/WM2000-TIMING-PERFORMANCE-CLOSURE.md).

### 1.0 The outer boundary: fn64 owns its toolchain

fn64 owns its entire build, discovery, recompilation, and execution toolchain
inside the workspace rather than shelling out to an external GPL runtime or
ad-hoc host binaries. Deterministic boot capture, ROM normalization, overlay
discovery, and build-time code emission all live behind explicit workspace
boundaries (`fn64-discover-core`, `fn64-cpu-runtime-codegen`, `fn64-boot-harness`,
`fn64-release-harness`), with zero commercial ROM bytes or per-title hacks in
tracked source.

Full specification (including IPL3 elapsed `Count`, boot handoff, prepared
shards, and toolchain boundaries):
[`docs/design/toolchain-and-lanes.md`](design/toolchain-and-lanes.md).

### 1.1 The two lanes: how the game arrives, and what draws it

Two orthogonal axes govern execution and rendering:

1. **Game arrival lane (`c` vs `rs`, plus runtime `dynamic` -> native AOT
   promotion):** Recompiled code can arrive via MIT `fn64/n64recomp` C output
   (`c` lane, linked through `fn64-abi`) or via fn64's pure-Rust VR4300 emitter
   (`rs` lane, `fn64-cpu-runtime-codegen` + `fn64-cpu-runtime`). At runtime,
   `fn64-session` boots unrecognized ROMs immediately and upgrades hot
   resident/overlay code to typed native execution without changing the
   guest-visible ABI contract.
2. **Render backend lane (`wgpu` vs `reference` vs `rt64`):** All renderers sit
   behind `fn64-render` and `fn64-render-ir` so display lists, RDRAM color/depth
   effects, and frame digests can be differentially compared across backends.

Full specification:
[`docs/design/toolchain-and-lanes.md#11-the-two-lanes-how-the-game-arrives-and-what-draws-it`](design/toolchain-and-lanes.md#11-the-two-lanes-how-the-game-arrives-and-what-draws-it).

## 2. Threading model

- **Core invariant:** N64 libultra runs on a single VR4300 core with cooperative
  priority scheduling plus interrupt preemption. Exactly **one** guest thread
  holds execution at any instant; two guest threads never race concurrently on
  RDRAM or `OSMesgQueue`.
- **Mechanism:** Single host executor thread + stackful coroutines (`corosensei`
  / explicit `Yield` and `Resume` tokens), keeping `fn64-runtime` pure and
  wall-clock-free while `fn64-abi` bridges extern `"C"` shims into the executor.
- **Subsystem split:** Scheduling state (`Executor`) is separated from hardware
  peripheral state (`Peripherals`), with events entering through a single
  `inject_event` door. `OSMesgQueue` owns its blocked-thread lists and preserves
  priority-ordered wakeups.

Full evidence, evaluated alternatives, `OSMesgQueue` semantics, and
implementation notes:
[`docs/design/threading-and-scheduler.md`](design/threading-and-scheduler.md).

## 3. Memory model

- **Single owned RDRAM buffer:** The runtime owns one contiguous RDRAM buffer
  (8 MiB standard / Expansion Pak extent) passed explicitly to generated code as
  `uint8_t* rdram` (`fn64-abi`) or `&mut Rdram` (`fn64-cpu-runtime`).
- **Typed addressing & `MEM_*` contract:** `RdramAddr` newtypes enforce valid
  masked physical/KSEG0/KSEG1 access and big-endian XOR byte/halfword addressing
  in the type system rather than by convention. Unpopulated RDRAM reads zero and
  discards writes.
- **First-class watch/diagnostic hooks:** Write barriers and memory-watch hooks
  sit directly on the canonical write path so code-modification invalidation,
  replay tracing, and `fn64-inspect` diffs observe every guest write.

Full specification:
[`docs/design/memory-model.md`](design/memory-model.md).

## 4. A/B migration: link-time swap over identical `RecompiledFuncs`

- **Mechanism:** Identical recompiled game code (`RecompiledFuncs`) can link
  against either the reference runtime or `fn64-abi` at link time, enabling
  byte-for-byte differential verification of runtime behavior without changing
  generated game code.
- **Shared trace & comparator (`fn64-diff`):** Both runtimes emit a canonical
  sequence-numbered `TraceEvent` stream (`TraceKind` for thread switches,
  messages, DMA, interrupts, and checkpoints). `fn64-diff` is pure/no-I/O and
  reports the exact first field that diverges.

Full event-trace schema, comparator plan, and milestones:
[`docs/design/ab-migration-and-waves.md`](design/ab-migration-and-waves.md).

## 5. Work packages, sized in waves

Historical wave-by-wave delivery breakdown and milestone inventory live in
[`docs/design/ab-migration-and-waves.md`](design/ab-migration-and-waves.md).
Active open work is tracked in [`docs/ROADMAP.md`](ROADMAP.md).

## 6. Provenance appendix

Clean-room provenance table mapping each architectural decision to its allowed
source lives in
[`docs/design/ab-migration-and-waves.md`](design/ab-migration-and-waves.md) and
[`docs/CLEAN-ROOM.md`](CLEAN-ROOM.md).
