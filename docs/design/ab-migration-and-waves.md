# A/B migration, work packages, and provenance

> Modular subsystem design extracted from [`docs/DESIGN.md`](../DESIGN.md) (§4, §5, and §6).

## 4. A/B migration: link-time swap over identical `RecompiledFuncs`

### The core mechanism

Both the reference runtime and fn64 link against the byte-identical
`libRecompiledFuncs.a` that N64Recomp emits for a given game/profile — per
`README.md`: "Both runtimes link the *identical* recompiled code, so every
fn64 behavior gets A/B'd against reality before the swap." The swap is a
**link-time choice of which library provides the `_recomp`/`recomp.h`
extern surface** (`ABI-SURFACE.md` section (a)'s full inventory) that the
same, unmodified `RecompiledFuncs/*.c` object files call into — nothing
about the recompiled game code changes between the two configurations, only
which implementation of `osCreateThread_recomp`/`osRecvMesg_recomp`/etc. the
linker resolves those undefined symbols against. This is exactly the
`nm`-based "truly-external undefined symbol" completeness gate
`ABI-SURFACE.md` already runs per game/archive — the same gate doubles as
the A/B build's correctness precondition (if the symbol set fn64-abi
exports isn't a superset of what a given game's archive needs, the swap
fails to link, loudly, before ever running).

### Shared event-trace format

The machine-readable fixed-cycle digest and minimum-scenario closure format
built on this trace is specified in `docs/RELEASE-GATE.md`. Its current live
ledger proves typed observations and absence of a reached loud trap only for
the exercised scenario; it is not full-runtime semantic closure. The digest deliberately
excludes the process-global diagnostic sequence number from timing digests:
the event order is retained, while unrelated tests or earlier tracing in the
same process cannot perturb release evidence.

DMA closure does not use the executor trace's legacy unqualified `Dma`
variant. `DeviceFabric` already owns a second typed transition trace at the
actual device boundary; the ABI copies it without translation. Schema v12
domain-separates and hashes PI/SI/AI/raw-SP start plus commit/completion events
and synchronous `SpTaskAdmitted`, binds each path's serialized observation
count into the report SHA, and hashes the complete future-affecting state of
the modeled `DeviceFabric`: its internal memories, queues, event ordering,
timing policy, and cartridge-save/programming state. DeviceState v10 extends
that projection with every AI latch and DPC register plus the complete pending
DPC transaction/source, so equal visible BUSY bits cannot hide distinct
DACRATE or START/range futures. It also hashes the
executor-owned PIF identities/input/rumble and all four retained Controller
Pak, Transfer Pak, and VRU slots; their complete authoritative storage,
semantic metadata, mapper/RTC/timing state; high-level VI/retrace state; and
the ABI manager's pending PI/SI delivery and VI-latch metadata. DeviceState v9
added the owner-local executor control and complete modeled ABI HostState
projections described below. Retained report schema v22 and DeviceState v9
artifacts are historical only; they cannot satisfy current v37 verification.

Device transition retention remains enabled by default and is required for
that release evidence. Long exploratory runs may explicitly disable retention;
`DeviceFabric` then releases the retained vector but continues updating a
constant-space typed summary of total transitions and PI/SI/AI/SP/task/VI
counts. The summary is progress telemetry only: it cannot replace the ordered
trace in a release digest. The reference-title block harness uses this mode only under
`FN64_BLOCK_PROGRESS_ONLY`, with `FN64_BLOCK_DEVICE_TRACE=1` as the explicit
opt-in when full diagnostic history is needed.
Committed RSP/RDP observations follow a separate typed retention policy because
they are release evidence rather than device-trace diagnostics. Every ROM load
starts in `CompleteEvidence`, retaining the exact ordered payloads required by
the release gate. An interactive host may then select
`InteractiveConstantSpace`; the ABI clears retained payloads, continues a
monotonic total count, and loudly rejects any later full-history request from
that ROM lifetime. Loading a new ROM restores complete retention. Thus an
interactive session cannot grow this observation vector without bound, while a
certification consumer cannot accidentally digest a truncated history.
DeviceState v11 binds the audio-task execution policy and translated artifact
identity. DeviceState v12 additionally binds DPC CLOCK, BUFBUSY, PIPEBUSY, and
TMEM. DeviceState v13 binds the ABI-owned RSP interpreter continuation:
distinct exact/compatibility/unavailable/in-flight lifecycle tags, complete
scalar and vector state, SP/DPC registers, and ordered pending DPC submissions.
DeviceState v14 additionally binds each loaded/lineage/owner admission
generation and the next process-monotonic generation so task-address reuse
cannot alias a prior commit authority.
DeviceState v15 narrows DPC CLOCK, BUFBUSY, PIPEBUSY, and TMEM to their public
24-bit domains at the runtime import boundary and rejects a noncanonical value
at release encoding. It does not close the still-open STATUS
counter-clear/transaction interleavings.
DeviceState v16 distinguishes pending PI ROM and SRAM requests with a typed
device-relative address. Live timing v2 applies the same identity to PI DMA
rows, so equal offsets in different devices cannot alias in either channel.
Fixed-cycle report construction admits only
`AudioTaskExecutionPolicy::LleAccuracy`; translated callbacks cannot prove a
match to live IMEM, and diagnostic skip is explicitly non-release.
Pointer identity is excluded while the one-process-RDRAM
invariant, buffer length, and guest-visible delivery fields are retained.
MBC3 powered-off persistence keeps this boundary deterministic: the host
explicitly injects sidecar checkpoint/resume timestamps, restore materializes
their elapsed interval into the live RTC/guest-cycle phase once, and the
runtime discards the timestamps. Evidence therefore binds the resulting
future-visible RTC/phase but no host wall-clock value. The sidecar is a
versioned fn64 host format bound to the exact Game Boy ROM SHA-256 and public
timer+battery cartridge type; Pan Docs supplies the hardware RTC/oscillator/
battery semantics, not the file format or Unix-time policy.
`SectionRegistry::evidence_snapshot` provides the corresponding typed overlay
projection: registration-order section geometry and function offset/ROM-size
metadata, canonical sorted residency/runtime-load/static-storage maps, and the
exact in-flight static-mirror cursor. Its derived lookup cache and native
function-pointer bits are intentionally absent. This runtime projection alone
does not prove callable-body identity; the program-owning ABI aggregate must
bind that identity before a release schema can claim complete program state.
The typed-Rust program owner now has that separate owner-local projection. A
function-lane install must supply a stable 256-bit identity for the actual
generated native artifact; compatibility installs still run, but evidence
capture traps loudly while they remain unidentified. A block-lane snapshot
sorts every bank/span, retains every instruction word, and derives a
domain-separated SHA-256 over that image plus the caller-supplied artifact
identity of each generated bank runner. Code words alone are not treated as
proof of runner semantics. The live ABI projection additionally requires
stable artifact identities for the entry/transfer dispatch implementation and
each registered dynamic builder, then binds those identities, the instruction
budget, sorted physical/virtual executable-region geometry, active bank and
generation counters, and the canonical union of pending executable-write
ranges. Compatibility installs without those identities still execute, but
their evidence capture traps. Runner, resolver, builder, lookup, and native
pointer values are excluded. Schema v12 aggregates this projection at the
committed VI edge when the boot harness is built with `recomp-rs`; a stable
no-typed-program tag remains explicit for C/default builds and is not callable
body identity for the legacy C archive.
`Executor::control_evidence_snapshot` supplies the owner-local scheduler
projection for the same aggregate: RDRAM registration presence and length
(never its host pointer), canonical thread/queue/event maps, exact runnable and
waiter priority/FIFO-tie order (including each cached block-time priority),
pending resume payloads, suspended waits held by stopped threads
(`stopped_waits`), stable timer firing/tie order, the
active run-token owner, virtual time, and CP0 Count/Compare/IP7 state. Snapshot
construction first validates that runnable IDs are unique and match runnable
thread state, queue waiters match blocked state, and pending resumes belong to
runnable queued threads. Diagnostic traces and native coroutine stacks/
continuations are excluded. Consequently two executors paused at different
opaque native continuation points can have equal control snapshots; this is a
fixed-cycle evidence projection for aggregation, explicitly not a whole-
executor savestate or a claim that native continuation state is portable.
Schema v12 aggregates this control projection with the raw device and ABI-owner
snapshots at the committed VI edge. The same opaque boundary freezes the
supported host target, exact four-port PIF identities, closed cartridge-save
configuration, graphics execution policy, and renderer self-report. The live
gate performs no later ambient query to construct those fields. Compatibility
save/backend registrations remain runnable but are rejected as unidentified;
RT64 evidence also binds its authoritative build identity, active settings
digest, and whether an enabled nonempty replacement-pack set was active.
Only byte-commit/completion variants and the
post-`osSpTaskLoad` admission boundary satisfy their narrowly named closure
paths. This keeps an accepted or queued request distinct from bytes that
became observable, and it does not use synchronous task loading to claim raw
timed SP DMA. VI interrupts remain VI events rather than being relabeled DMA.

Both runtimes, when built with tracing enabled, emit the same structured
  event stream so a diff tool never has to reconcile two different logging
formats:

```rust
pub struct TraceEvent {
    pub seq: u64,          // the global sequence counter from `docs/DESIGN.md` §3 (fn64 side);
                            // reference-runtime side assigns the same role
                            // to its own monotonic counter at emission time
    pub sim_time: u64,     // 93.75 MHz CPU master cycles, not wall clock or OSTime
    pub kind: TraceKind,
}

pub enum TraceKind {
    ThreadSwitch { from: ThreadId, to: ThreadId, reason: SwitchReason },
    QueueOp { queue: RdramAddr, op: QueueOpKind, thread: ThreadId }, // send/recv/block/wake
    Dma { direction: DmaDirection, dram: RdramAddr, device: PiDeviceAddress, len: u32 },
    TaskSubmit { task_kind: TaskKind, ucode: u32 }, // RSP gfx/audio StartGo handoff
}
```

The complete `TaskLog` records synchronous `osSpTaskLoad` admission, while
`TaskSubmit` is emitted only after `osSpTaskStartGo` consumes that admitted
token. A later Load can replace an unstarted task image without fabricating an
execution trace or satisfying an RSP task-execution closure path.

A guest running its own libultra skips both shims and starts the RSP by
clearing HALT through raw `SP_STATUS` MMIO. `TaskLog` classifies such a kick
from the `OSTask` libultra leaves at DMEM `0xfc0`, read before the run, and
counts it once the interpreter has run it: as a start (`RawKick`) always, and
as a submitted gfx/audio task unless an unconsumed shim admission describes the
same DMEM image and no earlier kick claimed it. Shim starts are counted only
when the start returns without the interpreter rejecting it, so a graphics
diagnostic skip is not one. `fn64_abi::task_counts()` reports submissions; `rsp_task_starts()` splits
starts by origin. No `TaskSubmit` is emitted for a raw kick.

Each event names *what changed*, not implementation-internal state, so it's
comparable across two structurally different implementations (OS-thread
model vs. coroutine model) — a `ThreadSwitch` event is meaningful whether
the "thread" underneath is a host `std::thread` being parked or a
coroutine being suspended; the comparator (below) only ever needs the
logical event stream, never runtime internals from either side.

### Comparator plan

A standalone tool (`fn64-shell`'s `--trace-compare` mode, or a small
separate binary once the format stabilizes) ingests two `TraceEvent`
streams — one from the reference runtime, one from fn64 — for the same
boot/input sequence, and asserts:

1. **Same `QueueOp` sequence per queue address** (modulo interleaving from
   `ThreadSwitch` ordering that both models are free to make differently
   as long as delivery order per queue is preserved — libultra's own
   message-queue contract is FIFO per queue, not a global total order).
2. **Same `Dma`/`TaskSubmit` sequence and payload sizes** — this is the
   direct differential-testing mechanism `AGENTS.md` requires ("Runtime
   behavior changes emit the shared event trace and get diffed against the
   reference runtime over identical recompiled code").
3. A structured diff report (first divergence: sequence number, event kind,
   both sides' payloads) — not a pass/fail bit; per this project's own
   verification-contract precedent (`CLAUDE.md`'s "never a fuzzy/bbox/partial
   match"), a diff that silently drops mismatched-but-similar events is
   worse than one that fails loud.

### Milestones

- **M1 — boot-to-idle parity.** fn64, linked against a real game's
  `RecompiledFuncs`, reaches the same idle/attract-mode depth the reference
  runtime's boot ladder has already validated (the playbook's rung
  progression is the existence proof this depth is reachable at all) —
  trace-compared clean, no divergence, for the deterministic (non-input)
  portion of boot.
- **M2 — current-rung parity.** fn64 reaches whatever rung the reference
  runtime's `profile.toml` most recently closed (today: past rung 18's
  scheduler_mutex fix, at the still-open TOCTOU-adjacent frontier) — i.e.
  fn64 is never the lagging system; its bring-up is paced by and validated
  against the reference's own hard-won ladder, not a separate one climbed
  from scratch.
- **M3 — full swap + shell rewrite + relicense.** fn64-shell replaces the
  reference runtime's own executable/windowing/input entirely; the GPL-3.0
  scaffold (`aki-recomp`'s vendored/forked runtime) is retired from the
  product's runtime dependency graph (it remains, permanently, the
  differential-testing oracle in CI, never the shipping runtime); the
  shipping artifact is MIT OR Apache-2.0 end to end, matching `README.md`'s
  license goal.

## 5. Work packages, sized in waves

Sequenced by dependency; items in the same wave parallelize (independent
files/crates, no shared state):

**Wave 1 — scaffolding (this doc's own deliverable).**
- Workspace skeleton, `fn64-abi`'s first representative symbols, C smoke
  test. (Parallelizes trivially against nothing — it's the prerequisite for
  every later wave.)

**Wave 2 — `fn64-runtime` core types (parallel sub-tasks, no shared state).**
**DONE (2026-07-14).**
- `Rdram` + `MEM_*`-equivalent accessors + `RdramAddr` (`docs/DESIGN.md` §3). Landed wave 1.
- `MesgQueue` + `BlockedList` + `EventTable` (`docs/DESIGN.md` §2) — `mesgqueue.rs` (landed
  wave 1) + `executor.rs`'s `event_table` field.
- The executor/coroutine scheduler (`docs/DESIGN.md` §2) — `executor.rs`'s `Executor`,
  priority-ordered run queue, `thread.rs`'s `GameThread`/`RunToken`/
  `Yield`/`Resume`. Rung regression suite (`rung_12_*`/`rung_14_*`/
  `rung_18_*` + ping-pong/full-queue-block/timer-ordering property tests)
  in `fn64-runtime/tests/rung_regressions.rs`.
- Timer wheel (`osSetTimer`/`osStopTimer` semantics, VI-tick-driven) —
  `timer.rs`'s `TimerWheel`, driven by `Executor::advance_time`'s virtual
  clock (no wall-clock in core, per this doc's requirement).
- Differential-trace scaffolding (`trace.rs`'s `TraceEvent`/`TraceKind`/
  global sequence counter, §4) landed alongside the executor rather than
  deferred to wave 6, since every executor event needed a place to record
  to from day one.
- See "Implementation notes (wave 2/3)" above this section for what
  building it taught us (the `may_block`/`Resume::WouldBlock` unification;
  a real ABI-layer reentrancy bug and its fix).

**Wave 3 — `fn64-abi` surface, by ABI-SURFACE.md's own grouping (parallel
per group once wave 2's matching runtime API exists).**
- `recomp.h` dispatch helpers: `pause_self`/`switch_error`/`do_break`/
  `get_function` **DONE** (M1 wave, 2026-07-14). This wave discovered and
  fixed a real signature mismatch from the prior wave's implementation:
  `pause_self` is `void pause_self(uint8_t *rdram)` (ONE argument, no
  `ctx`), `switch_error`/`do_break` take no `rdram`/`ctx` at all, and
  `recomp_context` is the REAL 32-gpr/32-fpr/hi/lo/f_odd/status_reg struct,
  not the 9-field subset a prior wave modeled — verified directly against
  `aki-recomp/games/CART-ID/RecompiledFuncs/recomp.h` (N64Recomp's own
  MIT-licensed generated/vendored header) and real call sites, not
  re-derived from `ABI-SURFACE.md`'s prose alone. `get_function` is backed
  by the new `fn64-runtime::overlay::SectionRegistry` (`docs/DESIGN.md` §1's long-deferred
  overlay/`get_function` lookup table, built this wave — see below).
  The legacy corpus had no `cop0_status_*` call site per `ABI-SURFACE.md`; the
  arbitrary-PC lane now owns typed Status/Cause/EPC state because precise
  exceptions and interrupts require it independently of shim reachability.
- Thread lifecycle shims: `osCreateThread_recomp`/`osStartThread_recomp`
  **DONE** (M1 wave) — real dispatch via `SectionRegistry::resolve`, no
  longer `unimplemented!()`. `osSetThreadPri_recomp` **DONE** (prior wave,
  no dispatch-gap blocker). `osGetThreadPri`/`osGetThreadId` not yet
  reached.
- Message-queue shims: `osCreateMesgQueue_recomp`/`osSendMesg_recomp`/
  `osRecvMesg_recomp`/`osSetEventMesg_recomp`/`osSetTimer_recomp` **DONE**.
  `osJamMesg`/`osStopTimer_recomp` not yet reached.
- PI/SI/EPI DMA shims: `osCreatePiManager_recomp`/`osCartRomInit_recomp`/
  `osEPiStartDma_recomp`/`osVirtualToPhysical_recomp`/`osSetIntMask_recomp`/
  `osInitialize_recomp`/`osAiSetFrequency_recomp` **DONE** (M1 wave), backed
  by the new `fn64-runtime::rom` module (`RomStorage` trait, `PiDma`,
  `InMemoryRom`) — see `docs/DESIGN.md` §3's new "The PI/ROM seam" subsection.
  `__osSiRawStartDma_recomp`/`osSpTaskYielded_recomp` are loud, named
  `unimplemented!()`s (no real PIF-controller/RSP-task-execution model
  exists yet; see their doc comments in `fn64-abi/src/lib.rs` for why a
  silently-succeeding stub would be worse). `osEPiStartDma_recomp`'s
  `OSIoMesg` field-offset assumptions are flagged NOT YET byte-verified
  against a real ROM struct-init call site — honest "not verified," not a
  false "done," per `AGENTS.md`.
- VI/AI shims: `osAiSetFrequency_recomp` **DONE**. The `osVi*` family
  (`osViSetMode`/`osViSetSpecialFeatures`/`osViSetYScale`/`osViSwapBuffer`/
  `osViBlack`) are loud, named `unimplemented!()`s (T2 per
  `aki-recomp/runtime/M1-WORKLIST.md` — needed for the boot chain to
  complete, but no display/VI-hardware backend exists in this crate yet;
  that's `fn64-shell`'s wave-5 windowing piece). Implemented from the
  union (not either game's current subset) per this section's original
  guidance.
- `recomp_overlays.inl` consumption **DONE** (M1 wave):
  `fn64-runtime::overlay::SectionRegistry` (`Section`/`FuncEntry`, `docs/DESIGN.md` §1's
  shapes) resolves `get_function`'s `vram -> recomp_func_t*` lookup,
  correctly modeling CART-ID's REAL bank-switch overlap (sections 2/5 and 3/4
  both declare the same `ram_addr` range in the actual
  `recomp_overlays.inl` — verified by reading the generated file directly)
  via an explicit `loaded: HashSet<SectionIndex>` rather than a flat
  address map, so only the currently-PI-mapped bank's functions resolve.

**M1 gate (2026-07-14): reference-title (CART-ID) `RecompiledFuncs` links clean against
`fn64-abi`.** Per `aki-recomp/runtime/M1-WORKLIST.md`'s 23-symbol undefined
set (16 T1 + 7 T2): all 51 `RecompiledFuncs/*.c` files recompiled fresh from
source, archived, and trial-linked (`-force_load` + a stub `main`, the same
method `M1-WORKLIST.md` used to derive the 23-symbol set) against a
release build of `fn64-abi` — **zero undefined symbols remain** beyond
ordinary libc/pthread/dyld/Rust-runtime symbols (confirmed via `nm -u` on
the linked binary, grepped for any `recomp`/`os*`/`switch_error`/`do_break`/
`get_function`-shaped name: none found). T1 symbols are real, tested
implementations; T2 VI-family symbols are loud named traps by design (no
display backend exists yet), which is sufficient for THIS gate (a clean
*link*, not a clean *boot to idle* — that's M1's "boot-to-idle parity"
milestone in §4, separate and not yet attempted).

**M1 boot-host attempt (2026-07-14): `recomps/reference-title/packages/reference-title-boot`, first real boot
run against the linked archive.** Per the task's own scope (a headless boot
host taking `RECOMPILED_DIR`/`RECOMP_H_DIR`/`ROM` env vars, zero game content
in-repo — `recomps/reference-title/packages/reference-title-boot/build.rs` and the shared
`crates/fn64-boot-harness/bridge/section_bridge.c`): this is
the FIRST time the M1-linked archive was actually RUN, not just linked, and
it surfaced four real, load-bearing bugs the trial-link gate above could not
have caught (a clean link says nothing about correct runtime behavior):

1. **`fn64-abi`'s `EXECUTOR` reentrancy.** A plain `RefCell<Executor>`
   panicked ("already borrowed") the moment ANY non-blocking `_recomp` shim
   (e.g. `osCreateThread_recomp`) ran as part of `Executor::run_one_step`'s
   own coroutine resume — not a rare edge case, the NORMAL path for a
   running thread creating another thread. Fixed via `ReentrantCell`, a
   documented, single-thread-only interior-mutability wrapper (see its doc
   comment in `fn64-abi/src/lib.rs` for the full soundness argument); a new
   regression test drives the exact nested shape.
2. **`osStartThread`/`osSetThreadPri`/`osGetThreadPri` were keyed on the
   wrong identity.** A prior wave's doc comment asserted real call sites
   pass the same `OSId` to `osStartThread` that `osCreateThread` received —
   real disassembly (`funcs_0.c` asm 0x800004AC-0x800004B8) disproves this:
   both calls pass the SAME `OSThread*` handle, never the `OSId` a second
   time, and `osSetThreadPri(t=NULL, pri)` means "the calling thread," a
   documented libultra convention. Fixed via `HostState::thread_handles` (an
   `OSThread* -> OSId` map populated by `osCreateThread_recomp`) and
   `resolve_thread_arg`'s null-means-self handling.
3. **`osCreateThread_recomp` never seeded the new thread's stack pointer.**
   `entry_ctx.r29` was left zeroed; the real `sp` argument (stack-passed,
   per `osCreateThread`'s documented signature) was read but discarded. Any
   real thread entry point touching its own stack (i.e. every one) crashed
   immediately. Fixed by seeding `entry_ctx.r29` with the real `sp` value.
4. **`MEM_W`/`MEM_H`/`MEM_HU` are NATIVE-endian, not big-endian.** The
   single most consequential correction: `fn64-runtime::Rdram`'s word/
   halfword accessors and `fn64-abi`'s `read_stack_word` all used
   `from_be_bytes`/`to_be_bytes`, based on a prior wave's mistranscription
   of `ABI-SURFACE.md` section (c)'s prose summary. The generated `recomp.h`
   macro itself (quoted directly, MIT) is `*(int32_t*)(rdram + ...)` — a
   PLAIN NATIVE POINTER DEREFERENCE. The `^2`/`^3` byte-lane XOR on
   sub-word accessors exists BECAUSE the backing store is native-endian
   (little-endian on every real fn64 host); it corrects sub-word addressing
   relative to that, and would be pointless if the store were actually
   big-endian. First caught when a spawned thread's own real stack pointer
   came back exactly byte-swapped. Fixed throughout `Rdram`'s accessors and
   every `fn64-abi` call site that hand-rolled the same assumption
   (`osRecvMesg_recomp`, `read_os_task_header`, several tests).
5. **`osEPiStartDma_recomp`'s `dramAddr`/`retQueue` fields need KSEG0
   translation, and a sibling double-translation bug.** `dramAddr`/
   `retQueue` are raw vram POINTERS the game computed normally — they need
   `RdramAddr::from_gpr`'s translation like any other vram value, not
   `RdramAddr::from_offset` (no translation, silently wrong). Separately,
   the OTHER `OSIoMesg` fields were being read via `read_stack_word`, which
   itself re-applies the KSEG0 subtraction to an already-resolved
   `mb_addr.offset()` — a double subtraction producing garbage. Fixed via a
   new sibling helper (`read_offset_word`, takes an already-resolved
   offset, never re-translates) plus correcting the two vram-pointer fields
   to `from_gpr`.

**Result, honestly reported:** boot now progresses far past every prior
milestone — thread 0 (`recomp_entrypoint`) runs its real body, spawns and
starts a second real thread with a correctly-seeded stack, that thread
(id 6) runs real recompiled code three call-levels deep
(`func_800222D8` → `func_80003720` → `func_80000660`) into a REAL
`osEPiStartDma_recomp` PI-DMA call that completes without crashing. Boot
then reaches a state that runs for tens of seconds of wall-clock CPU time
inside a single `Executor::run_one_step` call with no crash and no log
output — i.e. the recompiled code is executing a real (long or unbounded)
recompiled loop inside `func_800004D0` that this milestone's stubs never
observed to terminate, most likely because our SI/PIF or PI-DMA completion
model isn't yet posting whatever the game's own poll loop is waiting for.
**Not a false "boot to idle"**: this is the honestly-reported frontier —
three `TraceEvent`s recorded, VI retrace never reached (no `osViSetMode`
call observed before the stall), zero framebuffer swaps, zero RSP tasks
submitted. `fn64-abi`'s 4 real bugs above are fixed and regression-tested;
the stall itself is a new, not-yet-root-caused frontier for the next wave,
not something papered over. The out-of-tree `reference-title_audio.cpp` (RSPRecomp's
own generated audio ucode) could not be linked at all in this wave: RSPRecomp's
codegen template unconditionally emits `#include "librecomp/rsp.hpp"`, which
lives under `N64ModernRuntime`'s GPL-3.0-licensed tree (verified: that repo's
top-level `COPYING` is GPL-3.0; `librecomp/` is not under the MIT-carved-out
`N64Recomp/` subdirectory) — a real, load-bearing clean-room blocker, not
routed around. The audio task-dispatch plumbing now owned by
`osSpTaskStartGo_recomp` now executes admitted live audio-task IMEM through
fn64's clean-room RSP interpreter. Optional translated callbacks carry an exact
artifact identity but are not release authority for arbitrary live IMEM.

**Wave 4 — `fn64-rt64` bridge (parallelizes against wave 3, converges at
the RSP task boundary).**
- RSP audio-ucode task submission (the one RESOLVED boundary per
  `ABI-SURFACE.md` (e): `games/CART-ID/rsp/reference-title_audio.toml`'s byte-verified
  `text_offset`/`text_address`/entry points).
- Gfx task handoff — explicitly blocked on real evidence per `docs/DESIGN.md` §1's rationale
  (3): do not guess the shape; wait for a profile.toml rename wave to reach
  an `osSpTaskLoad`/`osSpTaskStartGo` call site, then extract the real
  signature the same mechanical way `ABI-SURFACE.md` extracted everything
  else, before writing this wave's code.

**Wave 5 — `fn64-shell` (depends on wave 3 substantially complete).**
- Window/input/audio-out backend selection.
- ROM/`RecompiledFuncs` intake (user supplies their own recompiler output —
  no game content ships in this repo, ever).

**Wave 6 — differential harness (parallelizes against waves 2-5 once each
lands its first behavior; grows incrementally, never "done" as a single
wave).**
- `TraceEvent`/`TraceKind` types + emission call sites (§4).
- Comparator tool.
- CI wiring: boot a pinned game/profile under both runtimes, diff the trace,
  fail loud on first divergence.

## 6. Provenance appendix

Every source consulted while writing this document, and what it licensed us
to claim:

| Source | License / kind | What it informed |
|---|---|---|
| `aki-recomp/docs/BOOT-LADDER-PLAYBOOK.md` | our own method doc | §2's decision-tree framing, validation-bar language, tool-to-question map |
| `aki-recomp/games/CART-ID/profile.toml` rung 12 comment block | our own debugger/disasm evidence trail | `docs/DESIGN.md` §2 and `docs/DESIGN.md` §3's `MesgQueue`/`osCreateMesgQueue` reset invariant |
| `aki-recomp/games/CART-ID/profile.toml` rung 18 / 18 follow-up / 18 follow-up #2 comment blocks | our own lldb + hardware-watchpoint evidence trail | `docs/DESIGN.md` §2's threading-model case study; `docs/DESIGN.md` §3's watch/diagnostic-hook design (what failed and why) |
| `aki-recomp/runtime/ABI-SURFACE.md` + `runtime/abi_surface.json` | mechanically extracted from N64Recomp-generated C (both games) + `recomp.h`/`symbol_lists.cpp` (MIT) + `librecomp/include/librecomp/sections.h` (public interface header, ABI only) | `docs/DESIGN.md` §1's crate boundaries and Wave 3's symbol grouping; `docs/DESIGN.md` §3's `recomp_context`/`MEM_*` semantics; §4's link-time-swap/`nm`-completeness mechanism |
| `fn64/README.md`, `fn64/AGENTS.md`, `fn64/CONTRIBUTING.md` | our own project docs | Crate names (final, per README's table), validation bars, clean-room protocol, licensing goal |
| `aki-recomp/AGENTS.md`, `aki-recomp/PINS.md` | our own project docs | Cross-repo context: which repo is the behavioral-spec source, pinned reference commit hygiene |
| Public libultra manual (message-manager / thread-manager sections; general knowledge of `osCreateMesgQueue`/`osSendMesg`/`osRecvMesg`/`osSetEventMesg`/`osCreateThread`/`osSetThreadPri` semantics — priority-based scheduling, FIFO per-queue delivery, blocking vs. non-blocking send) | public documentation | §2's `OSMesgQueue` semantics, priority-based resume ordering |

Explicitly NOT consulted, per the clean-room protocol in `AGENTS.md`:
`vendor/N64ModernRuntime/**/*.cpp,*.hpp` (ultramodern/librecomp
implementation bodies) — every claim about the reference runtime's actual
behavior above is sourced from our own black-box observation (lldb
backtraces, hardware watchpoints, disassembly of the compiled binary, the
mechanically-extracted ABI surface), recorded in `aki-recomp`'s own
evidence trail, never from reading its GPL implementation source.
