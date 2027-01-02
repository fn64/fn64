# Threading model and coroutine scheduler

> Modular subsystem design extracted from [`docs/DESIGN.md`](../DESIGN.md) (§2).

## 2. Threading model

### The invariant this model exists to enforce

**Exactly one game thread runs at a time.** This is not an optimization
choice, it is dictated by the ABI: `recomp_context` (per
`ABI-SURFACE.md` section (b), from `recomp.h`, MIT) is a plain mutable
struct of MIPS register state with no synchronization of its own, and
every `RECOMP_FUNC` receives `uint8_t* rdram` -- one shared, unsynchronized
byte buffer -- as raw pointer, not behind any lock. Real N64 hardware ran
one CPU; the recompiled C was generated assuming exactly that. A host
implementation that lets two "logical" OSThreads' recompiled C actually
execute concurrently on two host threads is not parallelizing a
parallel-safe program -- it is inventing a race the original program never
had and the ABI gives no tools to guard against.

### The evidence this is a real, not theoretical, failure mode

`aki-recomp/games/CART-ID/profile.toml`'s rung 18 / 18b writeup (boot-ladder,
2026-07-14) is the definitive case study, cited here as our own evidence
(not GPL code -- we read our own debugger output, not vendor source):

- The crash: `EXC_BAD_ACCESS` inside `thread_queue_pop`, dereferencing a
  popped queue head that a caller-side `!thread_queue_empty()` guard had
  just certified non-empty, "with nothing else executing in THIS thread" --
  i.e. the queue's own head vanished between check and pop.
- Diagnosis ruled out the obvious suspects one at a time, with a hardware
  watchpoint as the actual tie-breaker (not a guess): four separately-named
  SI-manager candidate functions were individually cleared by full disasm
  read; a scheduler-wide `recursive_mutex` closing the check-then-pop TOCTOU
  was landed and confirmed live in the compiled binary (disassembly showed
  real `lock()`/`unlock()` bracketing) -- and the crash reproduced **20/20**
  at the identical site anyway, proving the mutex closed a real but
  different bug, not this one.
  - Prior rung's WCW_WATCH_ADDR-based diagnosis was *inconclusive/misleading*
    on this exact question (the same rdram address is reused earlier in boot
    by an unrelated function, and separately, `dladdr`'s `fn=` attribution
    on a large float-heavy function was shown to be an artifact of clang
    tail-merging near-identical slow-path stubs -- "do not trust
    WCW_WATCH_ADDR's fn= naming at face value... without cross-checking
    against a real hw watchpoint").
  - The eventual ground truth came from a **late-armed** real hardware
    watchpoint (armed only after the specific queue's creation, conditioned
    on the exact mq address) -- an env-var watch armed from process start
    could not isolate the actual writer among address reuse and other noise.
  - Final root cause identified: the field transitions via a **genuinely
    concurrent OTHER game thread's own recompiled MIPS code** executing
    `osSendMesg`'s blocking-insert path on the shared queue struct, touching
    raw rdram bytes with **no lock the scheduler API can see at all** --
    "it cannot stop two 'game' host threads from both executing arbitrary
    recompiled code that touches shared rdram bytes with no lock at all,
    which is the deeper version of the disease this rung's dispatch
    described."
- The explicit refusal on record: a "silently treat a low/implausible
  pointer as empty" guard was **drafted and reverted** -- "that would
  convert a hard, honest crash into silently losing a blocked thread
  forever."

The mechanism this whole rung exposes is upstream architectural, not a
one-off bug: giving every `OSThread` its own real host `std::thread` and
relying on a signal-then-return handoff (a semaphore signal without waiting
for the signaled thread to actually park) that has **no lock anywhere**
around `running_queue` or any `OSMesgQueue`'s blocked lists — so a second
"game" thread's recompiled MIPS code can be mid-instruction on shared rdram
at the same moment the first thread believes it has exclusive access. This
class of bug is exactly what the threading model below must make
structurally impossible, not merely less likely.

### OSMesgQueue's other invariant, independently confirmed (rung 12)

A second, independent piece of evidence about what the *data structures*
themselves assume, cited because it directly informs the `MesgQueue` design
in `docs/DESIGN.md` §3: rung 12 (`profile.toml`) found that leaving `osCreateMesgQueue`
un-named (its body still raw recompiled MIPS) meant every queue's
`blocked_on_recv`/`blocked_on_send` fields got initialized to a ROM
sentinel struct's address (`D_80048860`, a hardware dummy tail node with
`next=0, priority=-1`) instead of a real null. Runtime code that tested
"is anything blocked" via `*queue == NULLPTR` was always false against that
sentinel, so every send/recv treated it as a real blocked thread, and its
own `next` field (word `0`, reread as an in-rdram address) created a
self-loop that permanently corrupted the run queue's walk. **Lesson coded
into the design**: `osCreateMesgQueue`'s reset is not "zero some bytes," it
is "establish the empty-queue invariant these fields are load-bearing for,"
and that reset must be a single, non-bypassable constructor path — not
something any caller can reach around by writing raw fields (see the newtype
design in §2's `MesgQueue` below, and the `blocked-list ownership` point).

### Options evaluated

**(a) OS-thread-per-`OSThread` with a single-runnable baton.** One host
`std::thread`/`std::thread`-equivalent per `OSThread`, gated by a shared
token/mutex+condvar such that only the token holder may execute recompiled
code; `pause_self`/scheduler handoff releases the token and blocks on a
condvar until re-granted. This is architecturally what the reference runtime
already does (per the rung-18 evidence: "4 separate real host OS threads all
named 'game' alive simultaneously... this runtime gives every OSThread a
genuine std::thread, not a coroutine") — and rung 18/18b is the direct
demonstration of why it's fragile: the "single-runnable" property is an
*invariant maintained by convention across every call site that touches
scheduler state*, not a property the type system enforces. Every one of
`thread_queue_pop`/`insert`/`remove`/`schedule_running_thread` becomes a
place a missing lock (or a lock that's present but held over the wrong
window, per the fix that landed and still didn't close rung 18) reopens the
race, and — the harder problem — real game rdram touched by recompiled code
running on a second live host thread is *never* inside any of those guarded
functions, so no scheduler-level lock, however carefully placed, can close
it. Real preemption at the OS-thread level exists here even though the
model is trying to emulate a single core; correctness rests entirely on
every yield point being disciplined, forever.

**(b) Single executor + stackful coroutines (e.g. `corosensei`).** One real
host thread executes all game logic; each `OSThread` is a stackful coroutine
(its own machine stack, switched to and from cooperatively). "Only one game
thread runs at a time" stops being a discipline every future contributor
must maintain across N call sites and becomes **physically true** — there is
exactly one native call stack live in guest code at any instant, because
there is exactly one native thread executing it. A yield
(`pause_self`/blocking `osRecvMesg`/timer wait/scheduler switch) is a
`coroutine.yield()` back to the executor's scheduling loop, which picks the
next runnable coroutine per libultra priority rules and resumes it — all on
the same host thread, so "resume coroutine B" and "coroutine A's last write
to rdram" have a trivial happens-before relationship (sequential program
order on one thread), not a cross-thread visibility question requiring a
lock or atomic at all. `recomp_context`'s per-thread MIPS register state
naturally becomes coroutine-local (each coroutine owns its own
`recomp_context`, no shared mutable state to race on); the shared `rdram`
buffer is still shared, but now the only way two writes to it can interleave
is a yield point *the coroutine itself chose* (an explicit
`pause_self`/blocking-syscall boundary that the recompiled C emits), never
an arbitrary instruction boundary an OS scheduler picked. This makes the
rung-18 failure mode — "a second thread's recompiled code touches shared
rdram with no lock the scheduler can see" — **unrepresentable**: there is no
second thread.

The Rust recompiler lane uses the same model. Generated functions own
a safe `fn(&mut fn64_cpu_runtime::RecompContext, &mut Rdram)` ABI, while
`fn64-abi::recompiled` is the single adapter at the already-unsafe C host-shim
boundary. It marshals GPR/HI/LO/COP0 status into the legacy host context,
calls the existing queue/DMA/VI/thread shim, then copies architectural state
back. The adapter snapshots Status.BEV and rejects any shim transition before
copy-back, so an admitted legacy-C call cannot silently select the bootstrap
exception-vector family. `osCreateThread` constructs a recompiled context inside the same
`GameThread` coroutine; it does not create another executor, RDRAM image, or
host thread. Its child Status restores the generated saved SR through the
post-ERET active form, preserving only admitted CU fields and clearing BEV
independently of caller mode/vector state. Its GPRs follow libultra's first
dispatch: the coroutine's first resume (after `osStartThread`) loads the
saved GPRs from the guest `OSThread.context` (public `os_thread.h` layout at
`OSThread + 0x20`), so context words a title writes between create and start,
such as a small-data `gp`, reach the thread; then `a0` is the entry argument
and `sp` is the supplied stack top minus 16, sign-extended, which reserves the
o32 argument home area exactly as libultra's `osCreateThread` stores it. The
host shim never writes `context.sp`/`context.ra` to guest memory, so those two
slots are not read: each lane installs its own stack and thread-exit return.
An `OSThread*` that is not direct-mapped KSEG0/KSEG1 RDRAM with room for the
saved context traps at first dispatch. The generated module also exports section `(ROM, static VRAM,
size)` geometry. The existing DMA load registry records relocated heap bases,
and host-first lookup maps a relocated callback back to its static typed
function entry. Thus rs and C lanes share scheduling, peripherals, and
memory ownership without pretending their register structs are layout-
compatible.

The hardware-handoff function-lane boot path takes one validated
`BootContext` as its entry authority. It checks schema, installed normalized
ROM identity, and configured TV standard before resolving
`BootContext.entry_pc`, restoring executor Count/Compare/IP7, or creating
thread 0. The coroutine restores GPR/HI/LO and the modeled CP0 image and
compares every retained field before the first generated body executes. This
does not restore FPR/FCSR, TLB, LLbit, or device state: version 1 of
the black-box observation owns none of those fields, and the older synthetic
function-lane constructor remains only as an explicit compatibility/test API.

**(c) async (Rust `Future`s / an async runtime).** Model each `OSThread` as
an `async fn`, yielding at `.await` points, driven by a single-threaded
executor (e.g. a `LocalSet` / current-thread runtime). Shares (b)'s core
correctness property (one poller, one logical thread of control at a time)
but the ergonomic fit is poor for this specific workload: recompiled `C`
calls into `fn64-abi` are ordinary synchronous function calls with a
fixed `(rdram, ctx)` signature (per every extern surface entry in
`ABI-SURFACE.md`) — there is no natural `.await` point inside a
`RECOMP_FUNC` because the recompiled code was never rewritten to be async,
and retrofitting yield points would mean either (i) polling from inside a
non-async C call via a hand-rolled waker dance at every `pause_self`/blocking
call site (recreating stackful-coroutine mechanics on top of a strictly
worse primitive for this — Rust's stackless coroutines require the yield
point to be a syntactic `.await`, which recompiled C's call graph doesn't
have), or (ii) running each `OSThread`'s entire body as a blocking task on
a dedicated thread anyway, which collapses back into option (a)'s hazards.
Async's real strength — cheap concurrency for I/O-bound, deeply nested
call graphs with natural suspend points — doesn't match "run a fixed MIPS
call graph that suspends only at a handful of libultra API boundaries."

### Recommendation: (b), single executor + stackful coroutines

This is the load-bearing choice. Reasoning, mapped to the specific seams the
task calls out:

#### Clock and event authority

The executor owns one monotonic hardware-time domain measured in 93.75 MHz CPU
master cycles. VI, AI, PI, SI, RSP/RDP, CP0 Count, and timer deadlines are
derived from that deterministic time; the core never reads host wall time.
Interpreted RSP work is timed in 62.5 MHz RCP cycles by the table-driven
pipeline model in `fn64_audio::rsp::pipeline` (n64brew
`Reality_Signal_Processor/CPU_Pipeline`: dual issue, result latencies, the
store-after-load stall, the taken-branch bubble). `rsp_cycles_to_master` is the
one 3/2 conversion to master cycles at the SP-completion boundary. Microcode-issued DMA is
still synchronous, and the HLE task route still charges one cycle for its
microcode (#345).
The shell may wait against wall time to avoid presenting emulated work early,
but it does not advance an independent audio, video, or game clock.
`EmulatedInstant` represents a position on this monotonic timeline, while
`Cycles` represents only a duration; the types permit instant-plus-duration
and instant-minus-instant, but not instant-plus-instant or an implicit wall
conversion. The executor clock, OS-timer deadlines, device-fabric clock and
event heap, VI epoch, AI start/deadline state, and device trace timestamps use
that distinction internally. Stable evidence encoders continue to write their
numeric cycle values, preserving the versioned wire while preventing runtime
code from adding two positions or treating a duration as a deadline.
The shell retains one wall epoch and projects each exact VI deadline from its
absolute cycle position. It does not add rounded field durations or recalibrate
from cpal playback observations. A hitch of up to 50 ms is repaid by running
fast, which refills the audio ring. The epoch moves past any lag beyond that:
repaying a slow scene in full made the game later run above full speed for as
long as it had run below it, and overflowed the ring. Complete cpal anchors measure the host presentation
phase of the deterministic clock; they are never pace inputs.
Before that epoch can be established, the graphical shell submits one
content-neutral black field through the same pixels texture upload,
presentation shader, viewport, queue, and surface path used by ordinary
fields. This host-only prewarm cannot advance guest time or create a VI
observation. It prevents lazy host pipeline construction from becoming debt on
the first guest VI deadline; subsequent real stalls remain debt, repaid up to
the bound above without changing the emulated clock rate.
The shell likewise starts the host cpal stream before establishing that epoch,
while an explicit inactive delivery gate makes every early callback emit
content-neutral silence without touching queued guest PCM, underrun health, or
continuity. The first authoritative AI DMA publishes its start and presentation
metadata before a Release activates delivery; the realtime callback must
Acquire that state before it can inspect the ring. Host device activation is
therefore setup, while guest AI start remains the sole authority that admits
tracked PCM to playback.
Ring depth control (`fn64_audio::rate_control`) runs on the producer once per
AI DMA and aims for 80 ms under the `Safe` latency preset (verbatim baseline)
or 40 ms under the `Low` latency preset. It bends the resampling ratio by at
most 1%, enough for clock drift. The resampler keeps its phase and filter
history through every ratio change, including `osAiSetFrequency`.

For larger timing errors, `fn64_audio::time_splice` repeats or skips whole
signal periods to preserve pitch. Normally, if a DMA would leave less than
65 ms queued under `Safe` or 32 ms under `Low`, the controller repeats up to
three well-matched periods. Below 45 ms or 22 ms respectively, it accepts the
best available match and can repeat up to five periods. Above 130 ms or 75 ms
respectively, it can skip one well-matched period.

A long DMA can hide a producer stall from the post-push depth check. Only
`Safe` uses arrival timing for additional recovery. `Low` keeps the depth
thresholds above because even ordinary jitter on short DMAs could otherwise
extend its queue. Under `Safe`, the host arrival interval must exceed the
previous DMA's unspliced duration by more than 1/16. In addition, either
elapsed time or audio consumed since the last push must exceed 4/3 of that
duration, or the preceding three intervals must each have been within 1/16
of their expected duration. Device pulls alone cannot trigger recovery
because a punctual DMA can straddle two pulls.

For a nonempty, draining ring and a new DMA spanning at least a third of
the target depth, recovery can repeat up to twelve periods using the best
available match. It stops once the projected depth reaches the lower of the
skip threshold and the target plus 4/3 of the new DMA's duration. Recovery
cannot trigger on consecutive pushes. As the producer catches up, the
controller can skip one well-matched period per push above target to repay
the extension. Startup, idle silence and preset changes reset this history.
Guest time and `AI_LEN` remain unchanged.

When the ring still runs short, the callback takes whole frames only, fades each
channel from its last sample to silence over 5 ms, waits until the preset
reprime runway (50 ms for `Safe`, 25 ms for `Low`) is queued again, and fades
back in over 5 ms. Silence during that wait counts as underrun.
The cpal adapter uses the device's default callback geometry. Schema v9 records
the first callback size and every observed change together with each tracked
DMA's resampled payload and resulting ring depth. These are host measurements,
not N64 clock parameters. The adapter does not invent a guest-independent
padding span or use callback observations to retime emulated AI.

A CPU access to a device region stalls the guest by one shared table,
`fn64_runtime::device::access_cost::BUS_COST_TABLE`, in every CPU lane. RCP
register reads cost 6 cycles and MI reads 2 (n64brew Memory map: "5-6
PClock" and "about 2"). Cartridge reads cost the live PI domain's
`RcpPiTiming::direct_word_read_cycles`, which is 194 cycles at retail DOM1
timing. RDRAM-register and PIF reads use the RCP floor because no public
source measures them. Writes cost 0 because the VR4300 posts them, and RDRAM
is free until guest instructions are costed (#357). Generated C and typed
Rust whole functions suspend for each charged access with
`Yield::InstructionCheckpoint { stall_cycles }`. Both sample cartridge reads
before that stall. A free access does not suspend, but it is still a legacy-C
interrupt sample point.
The Rust block lanes record the stall in `fn64_cpu_runtime::charge_mmio_stall_cycles`. That
value counts against the slice budget, is included in interior CP0 Count reads,
and is charged at the runner's next checkpoint.

Guest CPU time follows `fn64_cpu_runtime::cpi` (#357), charged into the same
stall account. The base cost is one PCycle per instruction. On top of that,
each block pays three kinds of stall.

- Static stalls, from the VR4300 User's Manual, a pure function of the
  instruction words:
  - a load-use interlock, with n64brew's field-match quirk;
  - a store followed by another memory operation;
  - multiply and divide latency (Table 3-12);
  - FPU latency and dependent use (Table 7-14).
- Instruction-cache misses, from a 16 KiB direct-mapped, 32-byte-line tag model,
  checked once per line the block's retired instructions span. A miss costs 19 PCycles of refill
  plus the RDRAM access time M. M has no public measurement, so the model uses
  30 PCycles, the upper end of n64brew's "10-20+" MasterClocks. KSEG1 fetches
  pay an uncached word read per instruction instead.
- Data-cache transfers (#1121). Play keeps 512 tags for 16-byte lines. A
  successful cached RDRAM load or store pays 45 PCycles on a miss and 45 more
  for a dirty victim. The charge enters the bus account at the access. A
  writeback requested by `CACHE` also pays for a dirty line. These estimates
  and the tag transitions are in [entry 58](../HARDWARE-AMBIGUITY.md#58-contents-of-the-caches).
  KSEG1 and other uncached routes bypass the tags. DMA and host reads of the
  backing storage leave them alone.

`CACHE` runs on those tags in every bank lane (`cpi::cache_instruction`): the
invalidates, Index Load and Store Tag with TagLo, and Fill. The index comes from
the virtual address and the tag from the physical one. The operand of any `CACHE`,
one for the data cache included, is translated like that of a load word. It can
raise Address Error or a TLB exception, and then nothing has changed
([entry 57](../HARDWARE-AMBIGUITY.md#57-tags-and-operands-of-cache)). The bytes of
the lines, uncached data latency and FPU early-out are not
modeled in play.

**Exact caches are for checks only.** A session started with `CacheModel::Exact`
keeps the bytes of both caches (`fn64_cpu_runtime::primary_cache`,
[entry 58](../HARDWARE-AMBIGUITY.md#58-contents-of-the-caches)). It runs on the issue
clock and steps every word, because spans, compiled code and host functions read
and write RDRAM directly; a session with any of the last two is refused. The
semantic kernel is generic over what a load or store reaches (`DataBus`). Play
instantiates it with `Rdram`, so it has no test for the mode on an access.

The dynamic lane and the AOT bank runners (dense and sparse) charge the model
identically for the same block. `tests/cpi_parity.rs`
runs one block through all three and requires the same Count. The dynamic
lane precomputes each admitted block's stall prefix. AOT arms add the same
constants and the turn exit charges the I-cache lines of
`[entry, entry + 4 * executed)`; it takes the physical address as
`entry & 0x1FFF_FFFF`, which is exact for KSEG0 code. An interior Count read
sees earlier blocks and the bus charges so far in its own block. Both count an
instruction that faults, as the dynamic lane's attempted count does. The
legacy dense emitter can split a straight run at a shard or span end and
lose the interlock across that split.

Live field builds use `TurnBlock` for resident code, gaps and overlays.
The planner joins adjacent resident packs before computing dynamic block
ends. A turn that needs unavailable words goes to the dynamic lane in full.
The entry bank's `with_dynamic_turns` contract makes that lane stop at the
same withheld entry as a dynamic-only boot. Other resident words cannot
split a fallback block. Ordinary static catalogs retain their entry stops.
See [native turns](../FAST-LOOP.md) and the two-lane tests in
`fn64-cpu-runtime/tests/native_turns.rs`.

A `CACHE` on the instruction cache
sees and changes the tags in the middle of a turn, so the turn fetches the lines
up to that instruction first (`TurnFetch::fetch_ahead`). Its exit charges those
fetches and does not repeat them. The whole-function
Rust and generated-C lanes count no instructions (their time comes from
back-edge and OS-call charges), so the model does not apply to them. `CACHE`
does nothing there.

`FN64_PRESENTATION_TRACE` plus a unique `FN64_PRESENTATION_TRACE_ID` writes a
separate bounded JSONL stream at clean exit. It correlates continuity changes,
complete AI DMA playback anchors, and successfully presented VI fields using
both typed emulated cycles and nanoseconds from one host epoch. This host-only
stream is intentionally not part of `fn64-timing-trace`: a callback timestamp
or window-present timestamp cannot become deterministic device evidence.
Schema v8 retains each admitted guest task under the content-free key
`(task_offset, admission_generation)`. Creation occurs only after StartGo has
retained the admitted task lineage, so a record cannot claim an unretained
header. A resumable HLE graphics task moves its pending record with the owned
renderer continuation. Yield terminates that admission as `yielded`; the next
StartGo creates a new record for its new generation and names only the prior
generation in `resumed_from_admission_generation`. Completion and clean process
exit consume the record exactly once. Translated and LLE audio complete
synchronously with an RDP state of `not_applicable`; translated HLE graphics
uses `unavailable` because the backend exposes no executed CPU/compute member
census at that seam. Diagnostic routes are likewise explicit `unavailable`,
never relabeled as measured work.

LLE graphics moves its pending guest-task record into the owned raw-DPC batch.
The record completes only when that batch completes, using the backend's actual
CPU/compute member counts, queue ID, host-thread lane, and typed architectural
join reason. A clean exit may instead consume it as
`abandoned_at_process_exit` with unavailable RDP evidence; tracing does not poll
the worker or publish its writes. The shell validates every queued task by exact
batch ID and rejects duplicate task keys, invalid resume generations,
audio/RDP-applicability mismatches, or queue/thread/coherence combinations that
cannot arise from the ownership graph. Task type is the architectural
graphics/audio/other class only: no title, ROM digest, microcode digest,
function address, command bytes, pixels, or samples enter this stream.

Schema v10 records each dispatched production raw-DPC task batch as
one bounded host observation. A completed batch carries the sequential dispatch
cycle/host sample, exact publication and completion cycles, worker execution span, typed
architectural join cause and
complete request/return span, and the emulation-thread staged-write, commit,
copyback, and publication durations. It also names the CPU dispatch authority,
the interpreted RSP route that creates this batch, the backend's actual
CPU/compute member counts after admission, and the emulation or persistent-RDP
host thread. The monotonic batch ID is also the raw-DPC queue identity. A
content-free `member_timings` array preserves each member's ordinal, decimal
DPC transaction identity, structural command/wire/triangle/rectangle/sync
counts, and every interpreted DP_END byte boundary and RSP step. Triangle
counts are positional raw opcodes `0x08..0x0f`; a synthetic boundary carries
JSON `null` instead of inventing an RSP step. No command bytes, addresses,
pixels, samples, or game identity enter this array. A
compatibility backend reports the RDP lane as unavailable rather than
laundering a plan into execution evidence. The join cause is the first typed
host consumer that forces architectural coherence; it is not a claim about an
internal GPU readback. If process exit finds the one allowed
batch still pending, the terminal path consumes only its diagnostic metadata
and emits `render_batch_incomplete` with its dispatch identity and
`process_exit_before_completion`; it does not poll or resume the worker,
publish guest writes, or complete a device event for tracing.
`vi_visibility`, `later_graphics`, `dmem_dependency`, and the combined latter
two are the complete join-cause set. These timestamps flow back through the
worker's owned completion message and are drained on the same shell/emulation
OS thread that enabled the trace; no worker logs or reads a host-global trace
configuration. Enabling the trace adds clock reads at task-batch boundaries,
so instrumented absolute timings require a matched uninstrumented control.
None of these observations can create a guest deadline, complete DP, or change
which architectural barrier settles the renderer.
For a transactional batch that reaches FullSync, v10 separately binds the
typed schedule receipt `(scheduled_cycle, deadline_cycle)` to the real
DeviceFabric `RcpTaskComplete(Dp)` notification. A clean notification emits
`render_batch_dp_completion` with `completion_cycle == deadline_cycle`; clean
process exit instead emits `render_batch_dp_incomplete` without advancing the
device for tracing. Both records join by monotonic batch ID and are distinct
from renderer-worker completion. In the current implementation the bounded VI
poll uses a host timeout. Its outcome selects the guest instant at which the
batch is published and FullSync is scheduled. Identical reference-title command and
guest-read inputs produced different guest interrupt times in two default
runs; deferring one poll reproduced the later interrupt. See
[timing and performance closure plan](../DESIGN.md#timing-and-performance-closure-evidence)
for the measured case. Hardware timing remains a separate authority.
A batch without FullSync legitimately has no DP
terminal record. These records expose the current policy for measurement;
they neither justify nor select its deadline.
Schema v8 additionally brackets backend VI scanout separately from window
composition/submission and samples the current host activity in each callback
that inserts silence. Its callback-to-emulation transport is bounded and
allocation-free on the realtime producer; any dropped diagnostic record is
serialized rather than converted into a false zero-underrun or complete-
attribution claim. At terminal process exit the shell destroys the host audio
producer before the final probe drain and trace seal, closing the callback-
after-drain interleaving without blocking the realtime callback during normal
operation. These spans measure host API extents, not physical display scanout
or speaker output.
`scripts/summarize-presentation-trace.py` compares the host-minus-emulated-time
offset of each successfully presented field with the nearest complete audio
DMA playback anchor. Its residual measures the relative host phase at those
two API boundaries, not physical display scanout or speaker output latency.
Over the common emulated-cycle interval it also fits each host projection
independently and reports video-versus-audio rate in parts per million plus
phase drift in milliseconds per minute. A fixed offset and a continuing pace
error are therefore distinct observations; neither estimate feeds scheduling.
An optional opaque `FN64_AV_SYNC_CUE_ID` requires the audio and video probes
and adds one explicit exact-cue result. Its audio half names the DMA, source
frame offset, start cycle, programmed DAC rate, AI clock, predicted callback
playback instant, and continuity generation; its video half names the exact
hash occurrence, stage, presentation generation, VI edge, and successful
present return. The pair is absent—and the summarizer reports an invalid
measurement—after a drop, retime, missing half, or continuity change. The
summarizer recomputes both rational guest-cycle and signed host-time deltas
from the two halves and rejects any identity or arithmetic mismatch. Cue
semantics and reference correspondence remain external experiment inputs.
The same report summarizes worker duration, guest overlap before its join,
architectural join wait, and emulation-thread finish phases. GPU query spans
remain backend-local until they can carry the same task-batch identity without
introducing a queue wait into the ordinary path.
`vi_visibility` identifies why an architectural join occurred; it is not a
foreign key to one `vi_present` record or presentation generation. The report
therefore aggregates renderer spans and does not attribute a batch to an exact
presented field.

Libultra `OSTime` is a distinct typed domain. The public `osGetTime` and Timer
Manager manuals define it at the CP0 Count rate, one tick per two CPU master
cycles. `OsTime` therefore derives from the monotonic clock with exact integer
division, and `osSetTime` changes only a wrapping bias. It cannot move hardware
time, Count, or an already-armed deadline. `osSetTimer` converts its `OSTime`
durations back to master cycles exactly once at the ABI boundary; overflow is
a named trap. This separation prevents a title's game clock from advancing at
twice its documented rate while VI and AI remain correctly configured.

The host timer wheel owns every timer `osSetTimer_recomp` arms and never links
the guest `OSTimer`, so its `next`/`prev` words keep whatever the guest left
there. A guest-resident `osStopTimer` would unlink through those stale words:
in #372 they were display-list pointers, and the unlink overwrote the list's
`G_ENDDL`. Discovery therefore binds `osStopTimer` beside `osSetTimer` (an
optional structural recognizer over the documented `OSTimer` layout), and
`osStopTimer_recomp` returns what the guest's compiled routine leaves in `$v0`
(the manual declares it `void`; the values come from the routine's disassembly
in the #372 titles and the recognizer requires both): 0 when it cancelled a
pending timer, -1 when the timer was not active. A linked timer the host never
armed is a named trap. When `osSetTimer` is host-bound and discovery finds
more than one `osStopTimer` candidate (or fails), `choose_kernel_authority`
selects GuestKernel for the whole kernel. A guest timer family cannot run beside the
host scheduler: CP0 timer/IP7 reaches the guest under either authority, so its
timers would expire through the guest's own list and interrupt handler and
post onto message queues the host kernel owns. When discovery finds none, the
image is taken not to link `osStopTimer`, and boot keeps HostKernel. Dynamic
discovery binds `osStopTimer` only beside a host `osSetTimer` and records
every such setter as a dependency, so evicting one evicts the stop. A stop on
an `OSTimer` that a guest list links (its neighbours point back at it by
physical address, self-links excluded) is an unmodeled-census hit and a
guest crash, not an answer: mixed guest/host timer ownership is detected, not
handled (#390).

The host asks one deadline projection for the next runnable HLE continuation,
device-fabric event, or OS timer. Both idle host advancement and translated
instruction checkpoints walk every intervening combined deadline while the
guest coroutine is suspended. Each boundary advances the monotonic clock and
CP0/clock-driven state, commits hardware effects and notifications, then
delivers equal-cycle OS timers. Only after the requested target and all of its
same-cycle work are committed may the single executor choose the next guest
coroutine. A translated checkpoint is still the minimum interruptible codegen
unit: the scheduler preserves exact intermediate event times inside that unit
but cannot resume another coroutine before the checkpoint. At a checkpoint the
running thread keeps the CPU unless a higher priority became ready; equal
priorities never alternate, since libultra has no time slicing (Programming
Manual 6.2), and a preempted thread rejoins its band behind its peers
(`Executor::requeue_continuing`). Only an explicit `PauseSelf` yield rotates. Repeating timers
re-arm from their prior deadline and therefore retain phase and every elapsed
expiration rather than shifting to `now + interval`. Rendering may execute on
an owned worker, but VI
publication and all RDRAM, audio-production, queue, timer, and scheduler
authority remain on the emulation thread. This preserves hardware ordering
without making a renderer or audio callback another source of emulated time.

The dynamic catalog runner caps each dispatch at the executor's next CP0
Compare match, using the half-rate Count phase (VR4300 User’s Manual,
Count and Compare registers). It samples IP7 before the next dispatch.
Only deadlines armed at dispatch are covered. Mid-slice guest MTC0 writes
to Count or Compare affect the next dispatch budget (#979).

Only a Count that reaches Compare behind the MTC0 is a match (#1146). A Compare
behind Count, or equal to it, waits for Count to wrap. The issue clock ends the
slice at the MTC0 and applies the write when the slice is charged. The block
clock charges the slice after the write, so its Count still passes the values in
front of it. The context therefore keeps how many cycles into the slice the
write is, and the executor leaves out a match up to there. The place is the one
that an interior Count read has, including earlier turns in the same slice
(Protocol 31), so Count and Compare share one monotonic slice-relative timeline
across turns. A Count write takes effect after its MTC0 at the recorded
slice-relative offset, resetting the half-rate phase to zero. Under protocol 37
a Count write closes the block slice, including an indivisible branch and slot.
The executor can then latch a match through the reset before the guest reads
Cause or replaces Count again. A Compare write can bring the deadline into
the open slice. MFC0 and DMFC0 Cause project IP7 through the same prefix as
Count, excluding matches through the last Compare write. Status still gates
delivery at the checkpoint (VR4300 UM 6.3.3–4, HARDWARE-AMBIGUITY 31).
Boot capture uses
retired instructions for its budget, VI and
half-rate Count. It discards play-clock stalls at each instruction boundary
so they cannot accumulate across Count reads or writes. A Compare behind
Count still matches at once there.

The cap leaves room for a branch and its delay slot within the existing
instruction limit. With one cycle per instruction this puts the checkpoint
at most one cycle past the match. Fetch, execution and device stalls charged
during a block can still take that block past the deadline. The cap does
not change the initial Count or force an interrupt through a guest mask.

An inert idle spin -- `j self` or `b self` with a `nop` delay slot -- leaves
every block-runner lane with `BlockExit::Yield` after one iteration (the
whole-function emitter calls `pause_self()` instead, an explicit `PauseSelf`). The runner charges
further iterations to that same checkpoint when the next checkpoint could not
change threads: nothing above the spinner's priority is runnable, the
spinner is not at an idle-drain priority, and the compatibility retrace ticker
is off, and no unmasked interrupt is already latched. Both spin words are
re-read through the current TLB with the side-effect-free diagnostic lookup and
must land in backed RDRAM, so a TLB-mapped spin batches and an unmapped or MMIO
one never does. The batch stops at the slice budget or at the first iteration that
reaches the earliest device, OS-timer, HostKernel or Compare-match deadline.
That is where a run of one checkpoint per iteration would first see the event,
so event times, Count and Random do not move; only the coroutine round trips
go away. Idle-drain priorities stay with the host drain, which advances to the
exact event instead (`Executor::idle_spin_horizon`,
`fn64_cpu_runtime::idle_spin`). Provenance: N64Recomp MIT
`recompilation.cpp:489-496` for the idle boundary; the stopping rule is this
scheduler's own contract.

Under the experimental issue clock (#1096), each repeated inert pair in
KSEG1 costs 80 cycles (two base cycles and two uncached fetches at 39 cycles
each). A cached pair batches only when both translated lines are already
resident. A pair crossing between cache policies runs singly. Play retains
the block clock's two-cycle repetitions until the timing switch.

On the issue clock (#1087) a batch ends strictly before the horizon, so the
event finds the loop in a turn that really runs. A host never skips a thread
that can run (`host_may_skip_idle_thread`): the headless and windowed drains
step the idle thread to the VI edge, and its loop is batched like any other.
Only an empty run queue lets a host jump to the next device event. The
offline flight-video replay ends its fields at the same edge. The block clock
keeps both the rounding and the skip described above.

Play uses the block clock. A slice ends at the next event the host can name when
it begins (`host::event_horizon`), or one cycle behind if that falls between a
branch and its slot, in both the unified dynamic-mapped runner and the static
catalog runner. When a raw MMIO write during the slice moves
`host::device_deadline` earlier, the slice ends after that store so the next
slice clamps to the new horizon instead of running past the newly scheduled
device event; other events scheduled inside a slice do not shorten it, and MMIO
stalls still come on top. At direct native turn exit, the runner passes the
virtual entry PC to `cpi::charge_turn` for stalls and fetches.
It assumes a contiguous physical span starting at the entry PC masked
with `0x1fff_ffff`. Interlocks count only inside the turn. Matching the
dynamic block clock requires one native turn per dynamic block, with
the same ending rule (`fn64-cpu-runtime-codegen/src/turns.rs`). A rejected load
after a store can still leave the incoming interlock in the native stall
total on block. Dynamic charges only the completed prefix in this case.

Native dense, sparse and fixed-turn runners use the same instruction
emitter. The generator selects the turn macros from `TimingRevision::PLAY`
and stamps that revision into the driver. The session rejects an image
for another clock before installing its entry. Block runners charge the
fetched prefix directly on normal and fault exits. Issue runners exist only
inside spans, described below, and keep an account of the turn instead. The
issue build carries the predecessor over transfers. Synthetic clock fixtures compile separate
block, carry and clear runners and select one at the test boundary.

Dynamic dispatch selects a compiled variant of the same decoded loop at
each admitted block. Only the issue variant tracks fetch undo and elapsed
offsets inside the loop. Both return to the same block exit accounting.

The issue clock's second version (`issue-v2`) places every event on the
instruction it lands on, in both lanes (#1087). Recordings, build receipts,
artifact keys and online peers carry the version, so nothing made under
the first one is accepted. Until the switch, the version names an unfinished
clock: builds of two revisions can differ, so keep no issue artifact or
recording across revisions. The play clock remains Block. Its `block-v3`
name and key invalidate generated programs that sampled an entry snapshot
of the timer line or counted a branch and slot before a clock read in that slot.

The exact issue clock runs an uncertain boundary through a stepper (#1087):
one word at a time, in `fn64-abi/src/recompiled/runners/stepper.rs`
over `fn64-cpu-runtime/src/step.rs`. A step pays the word's stalls first, so
an event due in them is visited on its own cycle. In the base cycle that
follows, due events commit, the interrupt lines are sampled, one decision is
made, and then the word runs. The bus stall it causes comes last. The word
keeps the CPU through its stalls (`CheckpointPreemption::Held`) and gives way to
another thread only at that decision, where an interrupt would be taken. An
interrupted word has paid its base cycle and starts again later. An interrupt
HostKernel serves costs only its service time, which covers that cycle. A save
waits for the end of a step. MTC0 to Count or Compare lands at the end of its own
base cycle. A branch and its slot are two words, each with its own cycles and
decision. The branch retires first, so its link survives a fault or interrupt
in the slot, which names the branch in EPC with BD set. A save waits for both.
A word's own exception comes before an interrupt due in the same cycle (UM Table
6-5). An exception of the EX stage never serves the word's load-use or
multicycle stall (UM 4.7.7). Entering a handler costs two cycles (UM 4.7).
A step can end in a host call. A thread that HostKernel schedules stops at its
own exception, once the entry is paid. The peer digest names the open step:
the word, whether it has run, and where a pending slot leads.

Both lanes run on this clock in turns of one span or one step
(`fn64-abi/src/recompiled/runners/exact_turns.rs`). A span takes plain words
from native code and dynamic blocks, whichever holds them, while nothing
outside the CPU can happen or be seen. So it may end after any word and nothing
changes. Before a span the lane samples the interrupt lines, and steps if one
can be taken or a thread switch is due. The span then ends strictly before the
next event (`host::event_horizon`): Compare, an OS timer, HostKernel work, a
device deadline or an RSP wait. While the compatibility retrace ticker is armed
that instant is unknown, and every word is stepped. A branch and its slot run
together or not at all.

Not plain (`fn64-cpu-runtime/src/span.rs`) are
- a data access that is misaligned or does not land in RDRAM,
- a data miss or a store that would mark a clean line dirty. The stepper
  commits the access and visits events during its bus stall. Span checks are
  read-only, including for a slot the branch may annul,
- MTC0 to any register but EPC and Status, a write to Status that changes more
  than IE and IM or admits a line (below), and any MTC0 in a delay slot,
- DMTC0, TLBR, TLBWI, TLBWR, ERET and CTC1,
- CACHE, COP2, SYSCALL and BREAK,
- a jump to a misaligned target, and a word that cannot be fetched.

A guest shuts and opens its interrupts around every critical section, so a span
runs those writes (`span::may_write_status`). When it began, no line was pending
that its Status admitted, and no thread switch waited for one. No line changes
before the span ends. So a Status that admits only lines which that first one
admitted has nothing to answer either. One that admits another line is stepped,
and the lane then samples the lines before the next word.

Whether a word still fits is decided from the static stalls and the lines
resident now. A dynamic block asks `DynamicBasicBlockRef::fitting`. A native turn
carries `WORD_COSTS`, which holds for each word the most that a turn entered
there can take with every line cold. Only when that is more than the span has left
does it add up the real cost (`span::turn_budget`). A linked native entry asks again, with what the slice has
spent by then. Native code is not entered in a span outside kernel mode, where
its fetch would raise. A mapped native turn is left to the stepper, because its
runner derives the cache line from the virtual address.

A native turn runs in a line from its entry, and nothing sees the clock before it
ends. So it counts only its words and pays once, when it leaves
(`span::TurnAccount`): the static stalls, as a difference of two entries of
`WORD_COSTS`, the lines it fetched, Random, and the predecessor for the next turn.
A word that reads Count or Random first pays for the words up to it. Code of the
issue clock that is entered outside a span traps.

A native word translates its data address once, before it starts
(`Rdram::span_address`). A failed check ends the span. Loads use KSEG0. Stores
keep the translated alias so only uncached stores can consume MI repeat.
No turn starts while a read observer is installed, because native code does not
report its loads. The stepper does.

A plain word that turns out to raise an exception is undone: Random, FCSR, the
link and the fetched tags are as before, and the stepper runs it. In a native
turn that is `TurnAccount::abandon_word`. It puts back only FCSR and the link,
because the word is not in the account yet. A static transfer to an address that holds no
code is no fault of the jump on this clock. The target faults as a word of its
own.

A store into executable memory is plain, but it is the last word of its span.
Design v3 of #1087 has the stepper run it. That gives the same result: the
store has no effect that waits for the word after it, the span ends before that
word is fetched, and the changed image is retired at the end of the turn, as
after a step.

Devices write RDRAM only when an event commits or in a device access, so a span
sees no write but its own. A drawing batch on the renderer's worker is no
exception, because its result is published when an event joins it. When a device
*reads* RDRAM that the CPU may still change is not settled here (#1132).

Execution telemetry counts the words of spans on this clock, not the stepped
ones.

An idle or counting loop is batched after a span, up to the same instant, and
its last partial pass is stepped. The clock-exact tests run random programs in
both ways, in dynamic blocks and in the three shapes of a native bank, and
compare every state a turn ends in with the stepper's
(`tests/clock_exact/spans.rs`).
The choices no source settles are in
[HARDWARE-AMBIGUITY.md](../HARDWARE-AMBIGUITY.md), entry 33.

On the issue clock the event loop finishes a cycle before it leaves it. Each
pass runs the device queue, then the RSP, then the host kernel, then OS timers.
Work a pass inserts for the same cycle runs in another pass, so nothing is due
at the target when the loop returns, unless it holds on missing input. A cycle
still busy after 4,096 passes traps and names its deadline. Every RSP wait is a
central deadline: a paced slice, the end of a counted wait, a poll's retry, a
graphics task's next chunk.
The number of times the host stops therefore moves no event.

The experimental issue clock (#1096) fetches only after admission and
budget checks. Each word uses its translated physical tag. A boundary
lookahead, a refused entry or a misaligned jump target never fetches.
The misaligned target costs one attempted instruction in addition to
the jump and slot. An annulled likely slot spends its fetch, base cycle
and Random step but no execution latency.

Mapped native turns (#1105) need the following contract on both clocks.
The current direct-address emitters cannot derive a mapped address.
Keep each mapped turn within one 4 KiB page. Refuse a straddling pair
before issuing the branch and let dynamic execute the pair. If the slot
translation faults, dynamic counts two base cycles. Under issue timing
it also charges the branch fetch and incoming interlock, with no slot
fetch or tag (`fn64-cpu-runtime/src/fetch.rs`).

Validate the entire admitted span at each entry, including links, under
the current address space and privilege mode. Use the checked physical
start for block exit charging and `entry_pa + 4 * word_index` for issue
fetches, slots and suffix checks. After a remap, later words must use
the translation checked for them. If the mapping or remaining code
changes, retain the completed prefix and resolve the first unretired PC
afresh.

Under issue timing, refuse an unretired word or pair before fetch or
undo its fetch charges, displaced tags and interlocks. This includes
unbacked data accesses without an architectural exception. Earlier
linked turns keep their charges. An architectural fault charges through
the faulting unit. Timing rollback leaves the branch's Random step and
any link-register write in place on a rejected slot. Before allowing
a retry, #1105 must prevent or restore those effects. Never replay a
completed store or device access.

CACHE hit invalidation has a physical operand only for direct addresses.
The issue clock fetches before CACHE, so invalidating the current line
survives until its next fetch. On the block clock, dynamic and fixed
turns still charge fetch at exit and can immediately refill it. Legacy
resident dense and sparse turns still omit CACHE effects. See
`fn64-cpu-runtime/src/cpi.rs` for the experimental instruction-cache rules.

The issue clock samples Count (MFC0 and DMFC0) and device accesses from
the same elapsed cycle offset. It includes completed turns in the slice,
booked stalls, the current turn's static prefix through the incoming
interlock and one base cycle for each prior word. A slot sees the branch's
cycle. A device access sees its own issue instant before its bus stall.
Only the executor commits time. The block clock retains its turn-local
Count calculation.

Under issue timing MTC0 or DMTC0 to Count or Compare ends the slice, including
when it executes in a delay slot. The executor advances the old clock through
the entire checkpoint, including stalls, before applying the write once.
Deadlines and input waits before completion leave the write pending.
After a controller input wait the host must resume the held step with
`resume_held_controller_time_target` before advancing time further.
Saves and state digests require the write to have completed. Quitting
the session or process discards it without advancing guest time.
A Count write resets the half-rate phase and preserves IP7. A Compare write clears
IP7 even if the old Compare matched on the final cycle or the value is
unchanged. The block clock applies Count and Compare writes at their
slice-relative cycle offsets when charging the slice.
These are the experimental ordering rules for the executor clock described
in “Clock and event authority” (#1096).

The experimental issue clock keeps one previous instruction beside the
CPU's cache tags. A turn adds only its incoming interlock to the precomputed
stalls inside that turn. Generated code computes the entry charge once,
discards it on a refused entry and keeps the last retirement local until
turn exit. This state survives a checkpoint, a save and its load, same-thread
resume or lane change. A taken exception or interrupt, ERET, thread switch,
opaque host call or reset clears it. Restoring cache tags alone also
clears it. The two
experimental transfer policies either retain the last executed word (the
branch for an annul, otherwise the slot) or clear it after the pair. The
block clock keeps neither history nor an incoming charge. The choice of
transfer policy for play remains open pending the #1096 comparison.

The dynamic catalog runner also batches a self-branch whose delay slot is
`ADDIU r,r,1` or `DADDIU r,r,1` (`r` not `$zero`), under the same stopping
rule. The count is guest-visible, so the bytes alone are not enough: a longer
block can end in the loop, and the standalone pair is then refused before it
counts again if a static program reserves its bank. A batch needs a slice that both
started and ended at the pair's own content-derived bank, which means one
whole yield, resolve, dispatch round trip already ran singly. It also needs an
`AdmittedCounterLoop`, which only
`DynamicMappedUnitCatalogV1::admitted_counter_loop` issues: a read-only lookup
of the live words, TLB mapping and bank reservation that cannot admit
anything. A static entry or a pending host-binding scan at that PC declines
the batch. Each batched iteration charges its two instructions plus its
uncached (KSEG1) fetch stalls against both the horizon and the slice budget,
and the execution telemetry counts it as an activation. The static lanes do not
batch counting loops.

- **`pause_self` / yield sites.** Each libultra call that can block or
  voluntarily yield (`pause_self` itself — 3 call sites in CART-ID, 2 in CART-ID
  per `ABI-SURFACE.md`'s dispatch-helper table; `osRecvMesg_recomp` when the
  queue is empty; a blocking `osSendMesg_recomp` when the queue is full,
  the exact path rung 18b root-caused) becomes a single `yield_now()`-style
  call into the executor from inside the current coroutine. The executor's
  resume logic picks the next runnable `OSThread` by the same priority rule
  libultra specifies (see `osCreateThread`/`osSetThreadPri`'s semantics —
  highest-priority runnable thread runs) and resumes its coroutine, which
  is the *only* place execution physically transfers between "threads." No
  call site anywhere else in the runtime can accidentally run two
  `OSThread`s' recompiled code concurrently, because there is exactly one
  coroutine ever resumed.
- **VI/timer event delivery.** VI retrace and timer expiry are host-side
  events (real wall-clock/vsync driven), not guest compute — they must be
  able to interrupt/wake a blocked coroutine (e.g. a thread parked on
  `osRecvMesg` from `OS_EVENT_VI`) without themselves being a second
  "runnable game thread." Model them as executor-level scheduling inputs:
  the host VI/timer driver (in `fn64-runtime`, no coroutine of its own)
  posts to the target `OSMesgQueue`/marks the target coroutine runnable and
  returns; the *executor's* next resume decision (still made from the single
  active coroutine's yield point, or from the top-level scheduling loop
  between coroutine turns) is what actually runs the woken thread's code.
  This mirrors real hardware exactly: a VI interrupt on real N64 doesn't
  execute game code itself, it posts a message and returns to whatever the
  CPU was doing; libultra's own scheduler decides what runs next.
- **SI/PI completion messages.** Same shape: DMA completion is host-driven
  (a real disk/cart read finishing, or in fn64's case a host-file-backed
  ROM read finishing), and the correct model is "post the completion
  message to the registered `OSMesgQueue`, let the next coroutine-resume
  decision (not a new host thread) pick up the woken thread." This is
  exactly the shape `ultramodern::send_si_message`/`dequeue_external_messages`
  is evidenced to have in the rung-18b writeup — an external (non-coroutine)
  message source feeding the same queue machinery a blocking `osSendMesg`
  from guest code feeds — the design difference is only that in fn64 there
  is no second real thread that could race the queue mutation, because the
  actual mutation of "make thread X runnable" is executor-owned state
  touched only between coroutine resumes.

  The live device implementation now makes that ordering structural. Its
  RCP/MI authority exists from `HostState` construction and is not optional or
  coupled to cartridge ROM load order; a separate `rom_installed` invariant
  keeps PI DMA's missing-content path loud.
  `DeviceFabric` owns PI's sole in-flight hardware request and guest-cycle
  deadline. An ABI-side FIFO models the PI manager's accepted managed work:
  `osEPiStartDma` requests submitted while that hardware slot is occupied wait
  in order and still return success, while raw PI starts retain loud busy
  behavior. This distinction is load-bearing: exposing hardware `PiBusy` to a
  second managed caller made OoT's DmaMgr report a multi-chunk load complete
  after only its first chunk. Managed EPI, raw PI APIs, and typed-Rust PI
  register writes otherwise converge on the same fabric. Public
  `OSPiHandle` state is not an opaque host token: one ABI decoder validates
  its public type/domain/timing/base fields, including the uncached KSEG1
  base-address form shown by Chapter 27's SRAM acquisition example, publishes
  timing through that fabric's raw PI registers, and applies the documented
  KSEG1 `baseAddress | devAddr` rule for managed DMA, raw DMA, and programmed
  I/O before converting the result at the physical PI boundary.
  Handle-free `osPiStartDma`/`osPiReadIo` have no handle: libultra programs
  `PI_CART_ADDR` with `(osRomBase | devAddr) & 0x1fffffff` (measured in a
  retail `osPiRawStartDma`), so the decoder reads the IPL-installed
  `osRomBase` and a ROM offset or a full KSEG1 cartridge address reach the same
  byte. A missing `osRomBase`, or a result outside an attached device, traps.
  A managed start that fails for any reason other than the read-only ROM write
  traps instead of returning -1, because no completion would ever be posted.
  The public runtime request carries a typed device-relative
  `PiDeviceAddress::{RomOffset,SramOffset}`; storage never infers a device from
  an offset threshold. Raw MMIO alone retains the physical `PI_CART_ADDR`
  latch for register readback and snapshots, then decodes Domain 1 Address 2
  or Domain 2 Address 2 when a length write triggers the transfer. Admission
  checks the complete half-open device range without wrapping at either PI
  window boundary; typed-start failures leave every readable latch and trace
  unchanged, while an explicitly programmed raw CART latch remains readable
  after a rejected length trigger. Raw range and busy errors set PI_STATUS
  ERROR without creating another event (hardware ambiguity 67). SRAM chip addressing inside an admitted
  Domain 2 range still masks the installed power-of-two part's real address
  lines and may wrap once. Raw lengths exceeding the part set ERROR.
  On [Joybus EEPROM cartridges](../rfcs/deterministic-boot-capture.md), Domain 2
  Address 2 is unpopulated. DMA reads return AD16 open bus and writes complete
  without touching EEPROM. Neither EEPROM capacity nor programming state
  affects PI admission or completion. In the
  public PI register convention, `PI_WR_LEN` starts device-to-RDRAM and
  `PI_RD_LEN` starts RDRAM-to-device; a ROM write is a loud typed rejection.
  `fn64_runtime::pi_blocks::PiBlocks` says where every device-to-RDRAM
  transfer puts its bytes, raw or managed, from ROM, SRAM, FlashRAM or open
  bus. The PI moves at most 128 bytes at a time, ends a block at a 2 KiB RDRAM
  page, and fetches whole halfwords. It writes an odd last byte's halfword in
  full after the first block or at the end of the buffer. A misaligned first
  block loses its last two, four or six bytes, so RDRAM keeps a hole; if that
  block had fewer than eight bytes, the second loses as many. The request keeps
  the length the guest asked for. `PiDmaRequest::rdram_end` bounds what it can
  touch. A transfer into RDRAM can pass `dram_addr + len` by up to six bytes.
  In the reverse direction `PiRead` fetches aligned eight-byte words for
  each block of up to 128 bytes, ending a block at the RDRAM page boundary.
  The length alone determines the word count. A misaligned send starts
  partway into the first word and can reach bytes left in the PI buffer by
  the previous DMA. An odd SRAM write sends the final halfword in full.
  Both directions advance `PI_CART_ADDR` by the bus byte count at completion.
  `PI_DRAM_ADDR` ends on the boundary following the last word accessed, so
  a length write alone continues the transfer. The runtime and boot capture
  share these rules from the MIT
  [RDRAM-to-SRAM hardware tests](https://github.com/thelemmy/nemu64-test/blob/6bc158b7430cedd447aae4410504ff34dc541a4e/src/tests/cart_memory/dma.rs#L487-L508).
  A raw cartridge read lands block by block while `PI_STATUS` is busy (`PiBytes`). Its one
  scheduled event moves from block to block, so slices and waits end there too,
  and the last block completes the transfer. `PiBytesCommitted` is recorded once,
  with that block. Entry 60 of `docs/HARDWARE-AMBIGUITY.md` has the times. Sources:
  n64brew [Parallel Interface](https://n64brew.dev/wiki/Parallel_Interface),
  "DMA Transfers"; ISC ares `n64/pi/dma.cpp`; MIT n64-systemtest
  `src/tests/cart_memory/dma.rs`. Entry 46 of `docs/HARDWARE-AMBIGUITY.md` has
  what they leave open.
  The managed API reports that read-only rejection at submission, whereas the
  raw ABI traps at its length-register boundary; that public API distinction is
  retained rather than relabeled as timed transfer parity.
  The supported Game Pak ROM and SRAM physical spaces normalize into the
  fabric's one storage authority. A malformed handle or a documented bulk/64DD space without
  attached storage records `abi.pi.epi-handle` before trapping; it cannot be
  guessed from pointer inequality or routed into zero-filled ROM bytes.
  `osCartRomInit` and `osLeoDiskInit` write the same public handle layout
  from typed domain state. Provenance: public libultra
  Programming Manual Chapter 27, “EPI Manager” and “SRAM,” plus the public
  `osEPiStartDma` and `osEPiRawStartDma` function pages.
  At the deadline it writes the process's one RDRAM allocation, clears PI
  busy, raises MI PI pending, and only then returns an executor notification.
  `advance_virtual_time` injects that notification before it returns. The
  translated checkpoint path also suspends first, advances executor time, and
  commits the fabric in `fn64-abi::run_one_step` before any later resume. The
  ordinary ROM installation seeds Domain 1 latency, pulse width, page size,
  and release from the normalized cartridge header, then schedules completion
  with the transfer geometry and programmed domain registers. The public
  Programming Manual Chapter 27 defines those controls but not an exact
  completion equation; `RcpPiTiming` independently restates the formula from
  ares' ISC-licensed PI model at commit
  `e4217366cf01f963441a9664197c36430400e70d` and converts its RCP clocks to
  fn64's 93.75 MHz CPU-cycle domain. This is deterministic, reference-derived
  compatibility evidence, not silicon-trace certification. Synthetic hosts
  can still request an explicit `FixedPiTiming` policy without changing PI
  state or event ordering. The same fabric owns AI's complete guest
  register latches and two-slot FIFO; shim calls and raw register writes do not
  retain a second DAC-rate, source-address, or control authority.
  It derives deterministic drain deadlines from stereo-frame count, the
  93.75 MHz CPU clock, and the exact public `VI_CLOCK / (DACRATE + 1)`
  rational, with one final ceiling; the integer rate returned by
  `osAiSetFrequency` remains ABI/backend metadata rather than a device-clock
  input. The shim computes its divisor with exact integer round-to-nearest and
  admits fn64's bounded 132..=16384 range without mutating state on rejection.
  Typed starts (`DeviceFabric::start_ai_dma`) reject zero (`ZeroLengthAiDma`),
  unaligned, or out-of-field DRAM/LEN values and 24-bit range overflow; raw
  register writes apply their public masks first and wrap the 24-bit
  `AI_DRAM_ADDR` counter modulo `0x0100_0000` across the top of the 24-bit
  physical domain (reading zero from unpopulated RDRAM above installed RAM and
  wrapping into low RDRAM, matching ISC `ares/n64/ai/ai.cpp`'s 24-bit
  `dmaAddress` counter). As fn64's existing nonzero
  completion policy, every completed nonzero AI DMA raises `MI_INTR_AI` and
  delivers `OS_EVENT_AI` whether or not a successor is queued behind it, so
  single-buffered `osAiSetNextBuffer` guests wake on their completion (whereas
  ISC ares raises `MI_INTR_AI` on empty-FIFO admission and FIFO promotion
  rather than lone nonzero retirement). Live `AI_DACRATE` writes retime only
  the undrained bytes of an occupied FIFO (ISC ares `fc834543`,
  `ares/n64/ai/io.cpp` and `ares/n64/ai/ai.cpp`), while `AI_BITRATE` latches
  precision and stops the clock at zero. Non-status reads mirror LEN and
  FULL appears in bits 31 and 0 (N64brew Audio Interface, register reads). When a raw `AI_LEN_REG` write masks to
  zero (`(value & 0x0003_FFF8) == 0`), `DeviceFabric` follows ISC ares's FIFO
  occupancy and interrupt semantics (`ares/n64/ai/io.cpp` lines 36–48 and
  `ares/n64/ai/ai.cpp` lines 35–58, commit `99a40a48`) once the IPL television clock is
  configured (`AiClockUnconfigured` otherwise): a full two-slot FIFO ignores
  the write; an empty FIFO occupies slot 0 (`AI_STATUS_BUSY`, `AI_LEN == 0`)
  and asserts `MI_INTR_AI` immediately; and a one-slot FIFO occupies slot 1
  (`AI_STATUS_FULL`) without aborting slot 0, asserting `MI_INTR_AI` when slot
  0 retires and promotes slot 1. To schedule deterministic retirement in guest
  time, fn64 uses its own one-DAC-sample-tick formula
  (`ceil(CPU_CLOCK_HZ * (DACRATE + 1) / VI_CLOCK)`, at least one CPU cycle,
  including fn64's boot-default `DACRATE == 0`, whereas ISC ares initializes
  its DAC to 44,100 Hz) so `deadline > started_at` never collides with the
  `deadline == started_at` dormant sentinel. Disabling CONTROL pauses
  nonzero DMA at the rounded remaining length (hardware ambiguity 67).
  With a running clock a zero-length slot retires on its sample tick
  regardless of `AI_CONTROL`, reads zero RDRAM bytes, delivers zero PCM samples
  or host start/retime events to `AudioBackend`, records no nonzero DMA
  trace/closure completion, raises `MI_INTR_AI` directly without synthesizing
  a HostKernel `OS_EVENT_AI` completion notification, and does not re-assert
  `MI_INTR_AI` when retiring without a queued successor. Per the public
  libultra `osAiSetNextBuffer` manual, valid guest buffers are 8-byte-aligned
  multiples of 8 bytes and a full FIFO returns `-1` before any register write;
  as fn64 compatibility behavior, when a FIFO slot is free
  `osAiSetNextBuffer_recomp` routes `(size & 0x0003_FFF8) == 0` (including
  sub-8-byte sizes) through the same shared masked-zero FIFO path, enables
  `AI_CONTROL`, latches `AI_DRAM_ADDR` and `AI_LEN`, returns `0`, and pushes
  zero PCM bytes to `AudioBackend`. `DeviceFabric` also models the RCP AI
  hardware's 8 KiB (`0x2000`) delayed address carry latch (ISC
  `ares/n64/ai/ai.cpp` lines 38–45) and full-FIFO raw MMIO ignore semantics
  (ISC `ares/n64/ai/io.cpp`): whenever an accepted nonzero AI DMA ends on an
  exact 8 KiB page boundary (`(effective_addr + len) & 0x1fff == 0`), the next
  nonzero AI DMA adds `+0x2000` modulo the 24-bit AI address mask
  (`0x00ff_fff8`), while masked-zero slots and full-FIFO writes leave the carry
  latch unchanged. Raw `AI_DRAM_ADDR_REG` and `AI_LEN_REG` writes while both
  FIFO slots are occupied (`AI_STATUS_FIFO_FULL`) are ignored without mutating
  `AI_DRAM_ADDR` or `ai_dma_address_carry` (typed `start_ai_dma` /
  `accept_ai_dma` preserve `DeviceFault::AiFull`). Retail guest libultra's
  `osAiSetNextBuffer` maintains a software `hdwrBugFlag` and pre-subtracts
  `0x2000` when a buffer ends on an 8 KiB boundary so hardware carry restores
  the true buffer address. HostKernel's `osAiSetNextBuffer_recomp` tracks its
  own software workaround flag (`ai_next_buffer_bug_flag` in per-instance
  `HostState`, bound in live `fn64_abi::host` simulation digests alongside
  `ai_dma_address_carry`) independently of the RCP hardware carry latch: a
  full-FIFO call returns `-1` without mutating either flag or hardware state;
  an accepted nonzero call pre-subtracts `0x2000` (modulo `0x00ff_fff8`) iff
  `ai_next_buffer_bug_flag` is set and updates it from
  `((buf_addr & 0x00ff_fff8) + masked_len) & 0x1fff == 0`; and an accepted
  masked-zero call (`(size & 0x0003_FFF8) == 0`) neither pre-subtracts nor
  mutates `ai_next_buffer_bug_flag`, matching hardware's masked-zero FIFO path. This is deterministic reference-derived
  guest-time ordering, not a silicon-level cycle-exact AI bus or DAC-phase
  timing claim. Its DAC divisor uses the same IPL-selected NTSC/PAL/MPAL video
  clock as VI. Exact AI bus clock-domain phase, per-edge `AI_LEN` decrement
  timing, other interrupt causes, hardware counter edge behavior, and native-C
  instruction-interior observation remain open. SP, SI, VI, PI,
  AI, and DP pending bits and masks are
  one level-sensitive gate. Typed raw writes apply the acknowledgement commands
  documented by the public `rcp.h` register definitions: SP status bits 3/4,
  any VI_CURRENT/AI_STATUS/SI_STATUS write, and MI mode bit 11 for DP. In the
  same fabric, SI owns persistent 64-byte PIF RAM and schedules distinct
  DRAM-to-PIF command and PIF-to-DRAM response transfers. A DRAM-to-PIF write
  only parses the Joybus frame (clearing command bit `0x01`); the PIF runs the
  frame at every 64-byte PIF-to-DRAM read, so libultra's read-only polls see
  fresh pad state each time (public n64brew PIF-NUS "Joybus frame"; ISC ares
  `PIF::intA`/`joyRun`). Until a write carries `0x01` there is no parsed
  frame, and a read runs only a pending `0x02` challenge, otherwise just
  copying PIF RAM back. A later write without `0x01` keeps the parse. fn64
  re-walks the current PIF RAM rather than replaying the parse's channel
  offsets as ares does, so a CIC-NUS-6105 challenge write drops the parse:
  its response is not a Joybus frame. DMA retains only control bits 0 and 1.
  Direct stores retain only the boot termination bit `0x08`. Unpopulated
  SI memory reads as zero and drops writes (HARDWARE-AMBIGUITY entry 68).
  Controller Manager calls (`osContStartQuery`/`ReadData`, `osPfsIsPlug`)
  stage their own frame, and one fabric predicate decides whether an SI event
  runs the PIF for the commit, the netplay gate, and same-cycle DPC ordering.
  The netplay input gate therefore admits at the read.
  Completion order is
  `PIF/RDRAM bytes -> SI idle -> MI SI -> OS_EVENT_SI`. Hardware SI DMA latency
  (`crates/fn64-runtime/src/device/si_timing.rs`) charges the 64-byte SI-to-PIF
  serial transfer overhead (`64 us` = `6,000` master cycles) on `WR64B` and
  unconfigured `RD64B`, and adds `100 us` PIF-NUS frame dispatch plus
  per-channel Joybus wire time walked across up to 5 hardware channels in
  `pif_ram[..63]` on PIF-executing reads (`174 us` wire time per `tx=1, rx=4`
  pad read, `1,000 us` per `0xFD` or `0x40` reset channel; `240 us` for a
  CIC-NUS-6105 `0x02` challenge); `DeviceFabric::set_si_latency` retains an
  explicit fixed-cycle override for deterministic unit and shared-deadline
  tests. Direct CPU stores to the final PIF word
  share that same typed SI owner. The admitted terminate-boot control `0x08`
  makes both public SI busy bits visible immediately, then a monotonic device
  event clears the PIF control byte and SI owner before raising MI SI; it has no
  RDRAM transfer and therefore publishes no `OS_EVENT_SI` DMA notification.
  SI DMA and direct control are variants of one pending-operation enum, so
  neither overlap direction can replace the live owner. SI can become idle
  while MI SI remains pending. A new direct command can start in that state if
  the previous transfer has finished. If `MI_INTR_SI` is still pending at the
  direct command's deadline, completion still clears the PIF control byte and
  SI busy owner, then coalesces onto the already-asserted 1-bit `MI_INTR_SI`
  latch — preserving whichever prior assertion state (`Some(prior_occurrence)`
  or `None`) raised that level until acknowledged rather than trapping or
  fabricating a second rising-edge route.
  The separate 4,616
  master-cycle direct-control deadline is retained from ten identical aligned
  black-box observations; it is a compatibility policy, not silicon timing
  authority. Public Nintendo `rcp.h` establishes `SI_STATUS_REG` and the busy
  and interrupt bits but supplies no direct-control timing formula. The exact
  trace scope, hashes, and next-divergence frontier are retained in
  [timing and performance closure plan](../DESIGN.md#timing-and-performance-closure-evidence).
  Above that physical PIF authority, the
  ABI owns the public libultra Controller Manager lifecycle and polling prefix:
  `osContInit` initializes once with four channels, while a later
  `osContSetCh(ch)` limits high-level query/read copies and `osPfsIsPlug` to
  ports `0..ch`, leaving query/read caller storage beyond that prefix untouched.
  A pre-init `osContSetCh` retains the four-channel default, and a count above
  `MAXCONTROLLERS` traps. Controller initialization now validates the supplied
  initialized, exclusively idle `OS_EVENT_SI` queue, encodes all four query
  channels into the fabric-owned PIF RAM, blocks internally, and publishes its
  bit pattern/status only after the timed SI completion wakes it. Subsequent
  query/read starts validate the supplied event target and encode the manager's
  current channel prefix into that same device-owned packet. Their getters
  decode only the completed PIF RAM image: input changes after completion and
  later `osContSetCh` calls cannot rewrite or expand an already-finished poll.
  Because `DeviceFabric::start_controller_si_dma` stages the manager's
  channel-prefixed packet atomically at request admission, hardware Joybus
  wire latency scales with the active `osContSetCh` channel count (while absent
  ports still charge full RX wire time rather than per-port timeout; see
  [`HARDWARE-AMBIGUITY.md`](../HARDWARE-AMBIGUITY.md) #18). Device evidence retains the exact pending request and complete PIF
  command/response bytes without a host pointer. As elsewhere in the native-C
  lane, `osContInit`'s suspended coroutine continuation (including its guest
  output destinations) remains outside portable executor evidence; no broader
  continuation claim follows from the device transaction. `osPfsIsPlug`
  validates that its caller-created
  queue is the live `OS_EVENT_SI` target and is exclusively idle: queued
  messages and either blocked-receiver or blocked-sender role reject the call
  loudly, so an older waiter cannot steal its completion. It then enters the
  same timed `ControllerQuery` fabric. A typed transaction owns the caller
  thread, exact queue/message route, registered-RDRAM result address, and
  latched Pak bitmap across both hardware-pending and completion-posted phases.
  On a port whose accessory was swapped during play, completion replaces the
  submitted bit with what the executed query found
  ([`HARDWARE-AMBIGUITY.md`](../HARDWARE-AMBIGUITY.md) #22). Every other port keeps
  the submitted bit.
  This makes the future output fixed-cycle evidence rather than an invisible
  coroutine-stack local. Completion posts directly through that captured route;
  the coroutine consumes the matching transaction and writes the bitmap only
  after byte commit, SI-idle, MI-SI, and completion-message order are established.
  A busy SI start returns the older public function page's
  failure value `1` without touching the output; the later 5.2 page instead
  documents `-1`, so version-specific return-code parity remains bounded by
  the title's linked libultra revision.
  The manager policy is future-affecting ABI evidence; raw packets retain their
  explicit channel addressing and both paths observe the same `PifModel` port
  identities and input. Provenance: public libultra Programming Manual Chapter
  26, “Controller Manager,” plus the public `osContSetCh` function page. Raw
  controller query/read commands are implemented; a raw PIF command the
  connected device does not model sets the channel's RX error flag and records
  an unsupported event (see [`HARDWARE-AMBIGUITY.md`](../HARDWARE-AMBIGUITY.md)
  #20). The manual also describes approximate polling-time savings
  as channels are removed, but does not provide an exact transfer-cycle
  formula; the fabric's hardware Joybus wire-timing model now varies with the
  active `osContSetCh` channel prefix, while exact PIF MCU dispatch overhead
  and per-port absent timeouts remain deterministic approximations tracked in
  [`HARDWARE-AMBIGUITY.md`](../HARDWARE-AMBIGUITY.md) #18. The fabric also
  owns the RSP's persistent 4 KiB DMEM/IMEM, PC, status, atomic semaphore, and
  double-buffered SP DMA. DMA forces public 64-bit alignment, decodes
  length/count/skip rows, wraps inside its 4 KiB bank, commits CPU-initiated requests after eight RCP
  setup clocks plus one RCP clock per 64-bit beat (rounded up once to
  master cycles, [HARDWARE-AMBIGUITY.md](../HARDWARE-AMBIGUITY.md) #66), and increments an IMEM generation only
  after commit. A CPU or RSP write to `SP_MEM_ADDR` or `SP_DRAM_ADDR` changes
  only a pending latch, and every length write starts from that latch. Reads of
  the four DMA registers never return a latch. They return the transfer that is
  running, or what the last one left: each address one past the last byte moved,
  with no skip after the final row and the RSP address wrapped inside its bank;
  and in both length registers a row length of `0xFF8`, a count of 0 and the skip
  unchanged. The fabric owns the latches and these values (`SpDmaReadback`), an RSP
  phase starts from both and commits both, and `osSpTaskLoad` leaves those of the
  rspboot transfer. A CPU read during a transfer returns the values it started
  with, because the fabric moves all rows at the deadline; the console counts
  them along. Provenance: n64brew RSP interface, "Double buffering" and
  "SP_DMA_RDLEN", and ISC ares `n64/rsp`.
  RSP execution admits the installed physical RDRAM (8 MiB in
  the current console profile) plus only the static-storage ranges of overlays
  the registry proves are loaded. The latter are a static-recompiler seam:
  generated overlay code retains absolute link-time data pointers (for example
  ConsoleLogo's `G_MOVEMEM` pointer `0x80800920`) where the console's overlay
  relocation would have rewritten the instruction, and PI already mirrors the
  loaded image at that explicit static alias for CPU access. The admitted
  extent is the union of registered text geometry and bytes actually committed
  by the PI static-image mirror, so trailing overlay data is included without
  blessing the unused gap before the next section. The rest of the
  larger host allocation—including raw RCP/cartridge windows and unloaded
  overlay space—remains invisible to SP. Every rectangular DMA row must fit
  wholly inside one merged admitted range and otherwise traps with its
  descriptor and first invalid row; zero-filled host address space cannot turn
  a corrupt SP pointer into a silent transfer. The
  Scalar DMEM halfword/word accesses walk architectural big-endian bytes at
  the complete 12-bit effective address, including unaligned and bank-wrapped
  accesses; native-word backing is only a storage representation, never an
  unaligned host integer view. The public `osSpTaskLoad` sequence first polls
  `SP_STATUS` until HALT: a load issued while the previous task still runs
  spends guest time up to that task's scheduled completion, so its SP
  interrupt is raised and the kernel posts `OS_EVENT_SP` before admission.
  Each charge ends at the first deadline that could preempt the poll
  (`idle_spin_horizon`, or one back-edge stall budget when the executor names
  none), so a higher-priority thread woken mid-wait runs first; a chunked HLE
  task with no completion scheduled yet is stepped by the poll itself, one
  chunk per iteration. The poll needs a running guest coroutine and traps
  when HALT is clear with no task in flight, or with a task in flight that
  has neither a scheduled completion nor an HLE or polling LLE phase to advance. It then
  copies all 64 OSTask bytes
  to DMEM `0xfc0`, aligned rspboot bytes to IMEM zero, resets PC, and clears a
  preceding task's SIG0/SIG1 yield handshake. `osSpTaskYield` writes the public
  `SP_SET_YIELD`/SIG0 command and returns immediately. After SP completion,
  `osSpTaskYielded` observes SIG1; a real acknowledgement sets
  `OS_TASK_YIELDED` and replaces `ucode_data`/`ucode_data_size` with the task's
  yield-buffer fields, while normal completion returns zero and leaves the
  task untouched. These semantics come from the public *RSP Programmer's
  Guide*, "Task Yielding", the `rcp.h` SP signal definitions, and the
  `osSpTaskYielded` manual page. The query never dispatches a backend or ucode,
  preventing a completed task from running twice. A renderer returning
  `FrameStatus::Yielded` drives the same SIG1 state and schedules SP completion
  without a premature DP completion; missing or failed renderer operations all
  pass through one loud gate rather than synthetic-completing. Reloading the
  rewritten task then calls the backend with `OS_TASK_YIELDED` and the saved
  data range, providing cooperative HLE resume. A second, typed continuation
  protocol lets a capable backend return an opaque token only after committing
  a real chunk. The fabric keeps SP busy without inventing a deadline; the next
  host scheduling boundary checks SIG0 before consuming that token. A hit
  moves the sole token to `Suspended`, sets SIG1, and schedules SP completion;
  reload/start validates the same task address and public yield-buffer rewrite
  before consuming it exactly once. The ABI never serializes or reconstructs
  backend-local stacks.

  Graphics LLE and raw SP kicks can also give control back to the CPU.
  A short loop must read SP status or issue a read DMA and return to the
  same PC with identical registers, DMEM and queued DPC work. The ABI
  commits memory effects, retains the interpreter owner and keeps SP busy.
  At a later device or host boundary the same interpreter can see a CPU
  signal or refetch a changed RDRAM buffer. Only microcode acknowledges
  the signal and executes BREAK. The instruction bound spans all slices.
  A raw producer joins an outstanding renderer batch before committing
  new DPC registers. An audio task that submits no DP work can still run
  independently. See [RSP polling](../HARDWARE-AMBIGUITY.md#rsp-polling)
  for the scheduling policy and public register sources. On the issue clock
  the poll wakes in the cycle in which `SP_STATUS` changes, and its retry and
  each HLE chunk have deadlines instead of waiting for a host boundary.

  A raw graphics slice can exhaust its instruction budget between two
  `DPC_END` writes of one command. Before suspending, `run_segment` checks
  the captured fetches against `DramCommandStream::command_width` (SGI RDP
  Command Summary Table 11). If a command is open, the same interpreter
  runs to the next complete fetch boundary within the limit described in
  [RSP polling](../HARDWARE-AMBIGUITY.md#rsp-polling). The renderer receives
  the original words and END epochs together. A real BREAK with an
  incomplete command still faults. Simulation protocol 39 changes pacing
  without adding a partial command to suspended state or save files.

  In checkpointed raw RSP microcode (IMEM with a conditional `SP_STATUS`
  exit), `CachedImemProgram::run_checkpointed_slice` also suspends right after
  an effective `MTC0 SP_STATUS` signal or interrupt write (including in a branch
  delay slot) so the deferred signal command publishes and any intervening CPU
  RDRAM or status updates land before subsequent RSP DMAs or status reads.
  Resumed paced slices enforce `MAX_TASK_STEPS` per slice rather than
  across the lifetime of a persistent queue that runs without `BREAK`, while
  atomic, initial, and polling slices retain the cumulative bound.
  Simulation protocol 40 changes pacing without altering saved state.

  For a raw kick that reaches BREAK without suspending, the interpreter
  records each `MTC0 SP_STATUS` signal command at the end of its modeled
  issue cycle. The ABI keeps the live SIG0–SIG7 bits when committing the
  other registers. DeviceFabric queues the commands in issue order ahead
  of the same task’s SP completion, including ties. Each event applies its
  clear/set pairs to the then-current bits, so an intervening CPU command
  can affect even a repeated write. BREAK alone sets no signal. When the CPU
  sets SIG0 during such a run and the program had read SP_STATUS, the rest of the
  queue and the completion come forward to one paced slice after the request
  (`SpYieldResponse`; see
  [yield requests](../HARDWARE-AMBIGUITY.md#yield-requests-to-a-whole-rsp-run)). A reload
  discards the token and its events. The simulation digest and DeviceState
  v23 both bind the ordered pending commands. See
  [raw signal timing](../HARDWARE-AMBIGUITY.md#raw-rsp-signal-publication).

  Known graphics/audio admission is
  classified by image shape. An ordinary boot-overlay task runs admitted
  rspboot through its real scalar interpreter until control first reaches an
  IMEM range installed by read DMA. A direct task whose physical
  `ucode_boot == ucode` and whose aligned boot copy covers the complete ucode
  is already at ucode PC zero after `osSpTaskLoad`; it enters HLE there, or
  starts accuracy LLE from the live admitted image, without misinterpreting
  the ucode's terminal BREAK as a failed rspboot handoff. Equal pointers with
  an incomplete copy remain on the boot-overlay path and trap loudly rather
  than admitting truncated content. RDRAM DMA writes, DMEM, the final IMEM
  generation, SP status, and ucode entry PC commit before the HLE backend
  represents the loaded-ucode phase; BREAK, DPC submission, or a bounded
  failure before an ordinary rspboot handoff traps loudly. Exact HLE calls consume
  the public task contract, while a transactional LLE fallback carries a typed
  snapshot of all non-memory RSP state from rspboot into the interpreter.
  Audio's next migration seam can instead acquire the exact Running task
  generation as a non-cloneable `InFlight` owner before copying any state,
  then execute pure owned rspboot once and fork its proven entry into HLE and
  LLE lanes. The reference with no deferred DPC submission retains the pre-boot 8 MiB/RSP baseline,
  exact boot-plus-ucode write intent, ordered IMEM generations, final LLE
  machine state, and measured phase work without publishing an intermediate
  boot state. It carries no commit authority and is not selected by live
  policy until a concrete audio-family HLE executor compares exactly; the
  current memory-command characterization and missing DSP arithmetic keep that
  frontier loud.
  Graphics microcode selection is an explicit host policy:
  `HleOptimized` preserves the interactive compatibility path and its exact-
  digest transactional fallback, while `LleAccuracy` always continues the
  loaded graphics ucode from that same rspboot snapshot through the interpreter
  and exposes only its raw DPC submissions to the renderer. The generic
  `set_render_backend` entry point intentionally defaults to `HleOptimized`;
  release/parity harnesses must opt into `LleAccuracy` through the typed
  registration API, so an accuracy claim cannot depend on an ambient flag or
  silently change unrelated callers. Unknown
  and custom tasks execute from that persistent image through the clean-room
  scalar/vector interpreter: IMEM DMA replaces a generation and resumes at the
  saved PC. BREAK commits DMEM, RDRAM DMA writes, status (subject to the raw
  signal timing above), and DRAM/XBUS DPC submissions before the guest resumes.
  It leaves SP_PC on the instruction that would run next: the word after the
  BREAK, or the target of a taken branch whose delay slot holds it. Clearing
  HALT without a new SP_PC continues there (n64-systemtest `RSP BREAK`, ISC
  ares `n64/rsp/rsp.cpp` `instructionBranchEpilogue`). Each submission owns exactly one
  source-typed command image: logical XBUS bytes
  or canonical RDRAM words captured at CMD_END, never independently mutable
  copies of both. XBUS capture follows `DeviceFabric::validate_dpc_range`
  for DMEM. The aligned range `[CURRENT, END)` can include the last eight
  bytes at `[0xff8, 0x1000)`. An unchanged END submits nothing. Reversed
  ranges and ranges beyond the bank trap before capture.
  Deferred dispatch consumes and coalesces those owned images;
  it does not reread a command range after later RSP writes can change it.
  The release-evidence encoder derives the historical XBUS word image directly
  from those owned logical bytes while serializing, preserving its established
  wire schema without retaining a second mutable command representation.
  The interactive all-Rust shell registers `WgpuBackend` through one persistent
  owned raw-DPC worker boundary. The backend moves to that worker for each
  batch and returns on completion; the host thread itself is reused rather
  than created and joined per batch. Accuracy LLE still executes the loaded
  RSP program on the one emulation thread. Once BREAK has committed its
  DMEM/IMEM and DMA writes, the ABI activates the first reserved DPC range
  (making the modeled RDP busy), moves only sealed raw-DPC tickets and backend
  state to the worker, and schedules SP completion independently. This matches
  the public RCP programming model's separate SP and DP processors: the scheduler may run a
  later audio task after SP completes while the RDP continues rasterizing.
  It does not permit two guest OSThreads or two RSP tasks to execute together.
  If that audio task finishes while a DPC transaction is live, the fabric
  commits its independent SP register image only when the interpreter echoed
  every DPC register exactly; a DPC mutation still rejects as busy, while the
  live transaction retains its registers and rollback authority. The standard
  RSP boot itself waits when the live DP source is DMEM and DMA remains busy.
  Before entering the synchronous interpreter, the host represents that exact
  dependency by joining the typed DP owner instead of burning the interpreter's
  instruction bound in the boot's DPC-status polling loop.

  Renderer completion returns the backend and prepared tickets to the
  emulation thread. That thread alone replays guest-ordered CPU halfword
  observations, validates and copies render-target payloads, commits DPC
  registers/physical state in reservation order, and schedules DP FullSync.
  VI is the visibility barrier: if a field reaches its scanout deadline while
  the worker is outstanding, the host joins and publishes before VI borrows
  RDRAM. A join may schedule DP FullSync at the fabric's earlier current-time
  successor after the coordinator has selected the VI boundary. The
  coordinator therefore recomputes and restarts at that new minimum before
  advancing the executor; DP cannot be delivered at the later VI cycle merely
  because the worker completed during settlement. The worker never holds a
  live RDRAM pointer or device-fabric borrow.
  Worker readiness is not itself a scheduler deadline and generic host
  boundaries do not poll it. Publication occurs only at a typed architectural
  barrier: VI visibility or a later graphics/DMEM dependency. Both join
  regardless of whether the worker had already finished or finishes while
  waiting, so OS thread/GPU wall timing cannot select the emulated DP cycle.
  Guest quiescence is not an RCP observation and therefore does not force a
  join. Terminal process teardown joins the worker to recover its owned backend
  but deliberately abandons its unpublished result.
  `RenderBackend::deferred_non_rdp_write16_disposition` is capability-gated so
  a future backend with a synchronous hidden-bit sidecar cannot be threaded by
  accident; WGPU currently declares `NoRustHiddenSidecar` and deferred writes
  are replayed before publication or reuse.

  This is ordering fidelity, not cycle accuracy. The barrier that demands a
  result is not a modeled RDP completion deadline, and the model still lacks
  silicon CURRENT/counter progression,
  FIFO capacity, FREEZE/FLUSH during an outstanding batch, and multiple queued
  graphics batches. Audio/SP work can overlap the outstanding batch, while a
  later graphics task applies DPC backpressure before renderer-backed
  microcode identification; it neither overtakes the batch nor fabricates
  queue capacity. These nonclaims preserve an extension point for a later
  evidence-derived RDP timing model without coupling renderer throughput to
  guest cycles.
  Every renderer task and DRAM-backed
  raw-DPC entry receives an 8 MiB physical-RDRAM
  view. Registration must cover that complete device, including its final
  byte, while the generated-code allocation's appended MMIO/non-RDRAM backing is
  never exposed or transactionally cloned. Captured XBUS/LLE command words use
  a synthetic suffix and only the physical prefix is copied back, but RDP
  commands can address that suffix during execution. The transaction image is
  retained as thread-owned scratch after completion and completely overwritten
  before its next admission; reuse changes allocation churn, not rollback or
  evidence authority. Exact RT64 LLE captured-
  DPC execution therefore remains a release residual until the native seam
  accepts a separate command buffer and enforces physical-memory bounds. One
  fabric-owned DPC register file and typed
  pending transaction retain START, END, CURRENT, STATUS, source (RDRAM or
  DMEM), range, and ownership token until the renderer commits or cancels it;
  raw MMIO, LLE, and shim submissions cannot bypass that state. The ordinary synchronous DPC model treats
  `START == END` as the public empty-FIFO initialization and emits only each
  newly exposed `[CURRENT, END)` span, advancing `CURRENT` after consumption;
  repeated `END` writes cannot replay an already-rendered prefix. Exact
  hardware DPC latency and busy-counter decomposition, FREEZE/FLUSH
  interaction, subword register access, native execution paused
  mid-transaction, and silicon bus behavior remain open. The four DPC
  performance counters advance whenever device time moves (#415): CLOCK by
  `floor(2t/3)` RDP clocks of the absolute master-cycle timeline (93.75 MHz
  CPU, 62.5 MHz RCP, per Nintendo's published clock table), and BUFBUSY,
  PIPEBUSY, and TMEM by the same clocks while the DP is busy (a pending or
  parked submission, an outstanding retirement, or a reserved DP completion).
  The *RSP Programmer's Guide* (`$c12`-`$c15`, pp. 91-93) has each busy counter
  advance only while its own unit is busy; with no RDP-internal timing model,
  fn64 credits all three across the whole busy interval. Between two samples
  with no clear or wrap in between, each busy delta is therefore at most the
  CLOCK delta. The busy interval's length is fn64's scheduling policy (a raw
  FullSync, for example, retires after one compatibility cycle), not measured
  RDP time, so the busy values are not a hardware bound. A guest read sees the counters
  as of the fabric's last time step, so their resolution is the device
  synchronization granularity, not a single CPU instruction. Before this,
  every counter read a frozen 0, and a guest computing RDP utilization divided
  0 by 0 and took an Invalid floating-point exception. An additive phase-A scheduling seam can represent future
  evidence-derived progress without changing that production model: runtime-owned
  transaction/quantum/cursor types stop at an exact external-work barrier and
  accept only the matching acknowledgment, while the ABI owns any renderer
  continuation. Its schedules are explicit inputs used by deterministic synthetic
  tests; they grant no RDP-cycle, intermediate-CURRENT, counter, FREEZE, or FLUSH
  authority. An additive runtime-only two-stage form names command-ingested and
  effects-visible barriers on the monotonic `EmulatedInstant` timeline. The
  caller supplies the complete ordered barrier list, including same-cycle
  order. Runtime privately mints a move-only receipt for each due barrier and
  accepts it through distinct commit or failure transitions, retaining
  separate ingested and visible cursors. This is only a transactional type seam: it is
  not wired to ABI or device production, does not establish that either named
  stage matches silicon, and derives no deadline, chunking, CURRENT, counter,
  FREEZE, FLUSH, interrupt, or visibility policy.
  The production atomic path represents its existing single
  synchronous backend call as one identity-only acknowledgment through the
  same validator before shadow publication; this changes no timing, device,
  interrupt, rollback, or digest authority and does not select chunking.
  Existing backends remain on the atomic path. Graphics HLE preflight is
  transactional and content-addressed: selecting an HLE decode mode admits no
  content. Both HLE backends return `NeedsLle` when the task-entry IMEM digest
  is unregistered; the reference renderer additionally decodes admitted tasks
  against cloned RDRAM/RSP state and rejects an unadmitted `G_LOAD_UCODE`
  generation. The clone is discarded and the complete ucode phase runs from
  untouched post-rspboot memory and scalar/VU/SP/DMA/DPC state through that
  interpreter. DRAM and staged XBUS
  DPC ranges then reach either the Rust raw renderer or RT64's bounded LLE RDP
  entry with the submission boundary's explicit VI output address; no raw path
  infers it from a preceding HLE call. Each successful backend operation also
  returns typed `Reached`/`NotReached` FullSync evidence. HLE derives it from
  the admitted display-list operation stream; raw DRAM and staged XBUS ranges
  use the backend-neutral `fn64-render` inspector to walk exact public command
  widths, so a triangle coefficient that resembles opcode `0xe9` cannot
  fabricate completion. `Unidentified` is accepted only
  as a backend's pre-operation state and traps if a successful operation leaves
  it unresolved. This implements the public RDP Programming Manual's
  Sync Full command-to-DP-interrupt relationship without treating every
  graphics task or every DPC range as if it had reached FullSync. This avoids an
  impossible fabricated mid-HLE scalar/VU transplant while preserving BREAK
  and DRAM/XBUS DPC effects. The scheduler now supports actual mid-HLE SIG0
  preemption at backend-declared committed chunk boundaries. The pure-Rust
  `ReferenceBackend` now owns its decoded operation stream, active color/depth
  targets, primitive-depth registers, dirty state, and cumulative FullSync
  evidence in a typed checkpoint. It commits one `RenderOp` to RDRAM per call,
  returns a fresh opaque token while operations remain, removes that token
  before executing the next operation, and rejects stale, mismatched, or
  overlapping task ownership by name. Its atomic `process_task` entry exposes
  no continuation or guest interleaving point, so it executes the same ordered
  operations in one call and commits at color/depth target changes, FullSync,
  and task completion rather than rewriting a dirty full image after every
  operation. Atomic-vs-chunked tests require identical final RDRAM,
  framebuffer, and FullSync evidence. RT64 remains
  `Atomic` because its public native task call exposes no resumable
  continuation. Completion no longer wakes
  the scheduler from inside `osSpTaskStartGo`: the fabric schedules SP at the
  measured pre-ucode instruction count (zero for a direct image) plus one HLE
  policy cycle. It schedules the later DP event only when that operation's
  evidence says FullSync was reached. A raw CPU/RSP DPC FullSync schedules DP
  without fabricating an SP event. The DP deadline remains one cycle after the
  SP deadline, or one cycle after a raw synchronous submission, preserving
  deterministic ordering while making no hardware-timing claim. Hardware-
  derived RSP/RDP latency remains a prerequisite for exact timing. Native RT64
  chunking still requires an upstream-owned checkpoint representation; a
  yield-buffer image cannot reconstruct an arbitrary host call stack or
  renderer-local state.
  Exact task-entry and self-loaded microcode admission is likewise owned by
  `fn64-render`: catalogs bind the complete IMEM SHA-256 to an explicit public
  wire family, while release recognition can additionally bind the exact data
  image identity. Backends consume that shared mechanism rather than carrying
  independent digest maps. The admission rule follows the public GBI family
  boundaries; it does not infer compatibility from a task header or colliding
  opcode byte. The RT64 transactional preflight additionally freezes an
  immutable shared `TaskAdmissionPlan`: task entry is generation zero and
  every admitted `G_LOAD_UCODE` follows in executed order with physical
  addresses, complete text/data identities, and behavior-bearing microcode
  identity. F3DZEX2 cannot be represented there as a broad family: plan-v2
  requires its classified 2.06H, 2.08I, or 2.08J variant and hashes that tag.
  Duplicate
  addresses and `A -> B -> A` generations are deliberately retained. The
  native adapter consumes that plan at pinned RT64's pre-cache
  `loadUCodeGBI` boundary, compares the live raw recognition windows, forces
  recognition for every generation, and preserves the old active GBI through
  the self-load flush before applying the admitted replacement. Unknown or
  incompatible generations return typed `NeedsLle` before live interpreter
  mutation. Missing, extra, reordered, or changed generations after execution
  begins poison the native context and fail loudly.
  The native schema-v2 generation wire mirrors that variant in
  `expected_detail`; preflight requires NoN for all three F3DZEX2 rows and the
  variant-specific point-lighting capability. Its immutable raw pool remains
  the I/J discriminator because pinned RT64 exposes the same native flags for
  those two variants. This typed plumbing does not itself admit the F3DZEX2
  command decoder. `GeometryUcodeProfile`, backed only by the typed admission
  identity, now survives the shared inspector and reference decode state plus
  catalog-admitted self-load transitions. All three typed F3DZEX2 profiles
  apply the bounded NoN near-admission policy, while ordinary F3DEX2 retains
  its near gate and side/far clip codes keep the existing raster-clipping
  handoff. Exact clipping remains a separate trace frontier. Until point-light
  behavior and exact F3DZEX2 raw-pair self-load resolution pass their separate
  gates, the production catalog continues to select LLE.
  A non-default `f3dzex2-characterization-evidence` feature exposes one
  explicitly evidence-named RT64 method outside `RenderBackend`. It accepts no
  caller-selected identity: the exact raw task-entry pair selects 2.06H,
  2.08I, or 2.08J, the logical plan is derived from live RDRAM/IMEM, and the
  existing native schema, context-poisoning, and full RDRAM/RSP rollback
  transaction execute the entry generation. The result retains the native
  workload counter before and after execution. The repository-owned v1 suite
  expands eight fixed policy rows into two public controls plus all six
  point-light hypotheses at each 16/24/32-byte candidate transfer width. Each
  subcase receives fresh RDRAM/RSP/native state, exactly one FullSync, guarded
  synthetic inputs, and a subsequent present whose workload identity must
  equal the task's final counter. Candidate, knockout, and adaptive refinement
  vectors set `G_LIGHTING | G_POINT_LIGHTING`; the directional control sets
  only `G_LIGHTING`, and the lighting-disabled control sets neither bit.
  Admission fixes the suite; private manifests cannot select a variant,
  commands, cases, or expected results. The runner obtains its two raw windows
  only from the boot harness's typed in-process Rust loader. That loader
  revalidates current v7 scope, exact-matches the supplied readiness bytes to
  its canonical derivation, and returns the bytes captured while each window
  was read and hashed through one stable no-follow descriptor or Windows
  handle. Python remains a producer and differential oracle, never loader
  authority. This remains characterization transport only, currently
  entry-only and not yet exercised with an admitted private point-light pair;
  it neither opens production HLE nor supplies the missing wire/arithmetic
  evidence.
  Internally, the transactional inspector and reference decoder now share the
  pinned BranchW control-flow rule: opcode `0x04` selects bits 1..7, validates
  a loaded finite transformed W, compares it strictly with `float(u32 w1)`,
  and on a taken/forced path resolves persistent HALF_1 before applying the
  24-bit eight-byte command mask. Equality falls through and F3DEX2 retains
  its distinct BranchZ packing/comparison. This mechanism is testable before
  admission. The variant profile now governs the bounded NoN slice; point-light
  wire activation, layout, arithmetic, and rounding remain unimplemented and
  must be characterized without treating the capability flag as behavior.
  Native RT64 task submission returns a schema-checked result containing the
  plan identity, planned/observed generation counts, typed disposition and
  rejected generation, entry GBI availability, pre/post workload IDs, and
  initial/final microcode addresses. A complete result must exhaust the exact
  ordered plan. The adapter takes the native context out of its reusable slot
  and snapshots the complete physical RDRAM plus persistent RSP memory before
  crossing FFI. Only a schema/plan/count-validated completion commits that
  guest-memory transaction and returns the context. A valid preflight
  `NeedsLle` returns the context only after byte-for-byte proof that neither
  guest-memory resource changed. Every other native failure restores both
  resources, destroys the unrollbackable context, and clears its active
  release identity. Raw RDP execution applies the same rule to RDRAM. RT64's
  synchronous queue joins and call-scoped alias restoration are what make the
  rollback occur after the last possible foreign access, never concurrently
  with one.
  Pinned RT64 advances the workload ID only from `State::fullSync`, so the
  delta is typed native completion evidence and must agree with transactional
  public-command inspection. The address pair is diagnostic, not admission
  authority. A focused backend-neutral walker in `fn64-render` now owns the
  ordered entry/self-load plan, activation-time raw recognition windows, and
  exact FullSync count over immutable inputs. RT64 production task submission
  consumes that result directly and a structural test forbids calls into the
  reference decoder or its `RenderOp` stream. The reference renderer can
  therefore be extracted without leaving geometry-decode policy in the native
  adapter.
  The reference rasterizer owns one deterministic, explicitly seedable
  per-fragment noise stream. Every covered one/two-cycle fragment consumes one
  typed eight-bit sample before combiner/alpha/depth rejection; combiner
  NOISE and `G_AC_DITHER` use the byte, while RGB and alpha Noise use its low
  three bits. This implements the public Programming Manual's common random
  per-pixel routing and frame-varying behavior without substituting an ordered
  screen mask. SplitMix64 is a reproducible host policy for reference digests,
  not a claim about the manual's unpublished silicon generator, seed, or exact
  cycle advancement.
  The native RT64 path has a narrower exact-source overlay at the pinned MIT
  revision. It creates one typed fragment-noise sample from one
  `nextRandUint` result: combiner NOISE and `G_AC_DITHER` consume the same
  low-24-bit unit float, while `G_AD_NOISE` consumes the low three bits. The
  overlay applies the public `G_AD_PATTERN`, `G_AD_NOTPATTERN`, and
  `G_AD_NOISE` selectors only to combiner alpha after alpha compare/coverage
  rejection and immediately before blending; `G_AC_DITHER` therefore remains
  a separate earlier decision over the unmodified alpha even though its Noise
  selector shares the sample. The
  existing clean pinned-Metal synthetic raw-DPC fixture binds exact 16x16
  RGBA16 Pattern, InversePattern, Noise, and Disabled output digests, exact
  ordered 4x4 tiles, live Noise, and same-context reproduction for the
  deterministic selectors. A paired live combiner-NOISE/`G_AC_DITHER` phase
  accepts exactly 146 pixels and every survivor is grayscale at or below the
  primitive half-alpha cutoff, binding the shared route on pinned Metal. The
  complete twelve-phase, seven-repeat transcript was identical in 10/10 fresh
  native processes; its ordinary G_AC, shared control, and shared G_AC digests
  are respectively `1493e7af74f80caff7a0c645b0f522ec347ce38a198237ab3cbd802394e0c793`,
  `0268d9c2410c25067f144983829a5a091525f357e2981fc53f25e3d2c054da7f`,
  and `70289db3267cb703e806ee9ba86635ec651aab0ec56f434db1cf7988cbb34251`.
  The overlay does not alter shade, fog, or coverage alpha and does not repair
  RT64's framebuffer-wide/deferred RGB-dither selection. The reference lane
  instead exposes one full eight-bit sample to `G_AC_DITHER`; sharing topology
  does not establish identical threshold quantization or native/reference
  random-stream parity. No claim follows for the hardware random generator,
  seed or advancement, ordered matrices or ties, internal fixed-point
  precision, non-Metal APIs, MSAA, or representative full-ROM reach.
  VI is scheduled in this fabric rather than asserted after an executor ticker
  fires. Its 14-word raw register image is shared with typed MMIO;
  the programmed vertical terminal count selects field parity and line
  comparison (N64brew VI_V_INTR). Odd totals ignore target bit zero.
  Even totals alternate fields, with even targets one line early in odd
  fields. Target zero then matches the previous even field's final line.
  Unreachable targets schedule no IRQ. Writing VI_CURRENT acknowledges
  the MI source without replacing the sampled line.
  With a configured TV standard, type zero stops the beam, cancels its next
  edge and leaves an asserted interrupt pending. Enabling scanout restarts
  at line zero (#1134). An explicit `arm_vi` interval remains an override.
  `osViSetMode` decodes the public `OSViMode` structure into that same image,
  retaining both five-word field register sets. Each interrupt selects the
  set matching live field parity, and its origin is added to the queued
  framebuffer base rather than misread as an absolute address.
  `osViSetSpecialFeatures` consumes the public `u32` ON/OFF command pairs—not
  a pointer—and composes gamma, gamma-dither, divot, and bit-16 dither-filter
  changes with the queued control image before the same interrupt latch.
  `osViSetXScale` and `osViSetYScale` validate their public ranges and multiply
  the mode's low 12-bit 2.10 coefficient while retaining its subpixel offset;
  a later mode call resets earlier overrides, while later scale calls compose
  into the queued mode.
  `osViGetCurrentLine`, `osViGetCurrentField`, `osViGetStatus`, and
  `osViGetCurrentMode` query that live state; a queued mode does not become
  current until the interrupt latch.
  Device advancement stops at each due deadline rather than collecting
  multiple field notifications at the final requested cycle. At each VI
  interrupt, pending mode/scales/blanking/framebuffer state becomes
  current before the general OS_EVENT_VI target or `osViSetEvent` target can
  wake. The general event fires every field; the VI-manager target honors its
  public nonzero `retraceCount` divisor independently. Framebuffer,
  black/unblack, and special-feature transitions become visible only after
  that latch. Every field triggers the renderer, including unchanged
  progressive register images: field cadence and the retrace-cycle noise seed
  are scanout inputs in their own right. One `ViScanoutRegisters` value
  snapshots all fourteen live words after field selection; it crosses the
  renderer boundary atomically with `ViPresentation`, so origin, source width,
  timing, active H/V window, X/Y scale, STATUS filters, event cycle, and sampled
  field cannot drift independently even when one checkpoint jump spans multiple
  fields. A jointly
  zero H/V window stays an inactive live register image rather than selecting
  backend compatibility geometry. The Rust
  reference backend keeps its RDP image separate from VI scanout, presents
  black without erasing that image, implements the public `osViFade` 10-bit
  interpolation of its first two rows, implements `osViRepeatLine`, and
  restores the unmodified source when each effect is disabled. It also applies
  the public square-root gamma transfer, the three-horizontal-sample median
  divot correction at partial-coverage silhouettes, and RGBA16 dither
  restoration's signed comparison against the available 3x3 neighbors. The
  exact implemented arithmetic and the boundary between public mechanism,
  deterministic host policy, bounded hardware-unverified coverage
  AA/resampling, and post-DAC analog behavior are recorded in `VI-FILTERS.md`.
  Its post-VI allocation uses the public H start/end pixel extent and V
  start/end half-line extent independently of the RDP source dimensions; the
  same coordinate generators implement filtered modes and mode-3 replication.
  Presentation receives a move-only, retrace-scoped physical-RDRAM read
  capability together with that register image. Integrated execution creates
  the capability from the one registered process allocation only while the
  guest coroutine is suspended, without manufacturing a Rust slice that would
  alias the typed recompiler's dormant mutable view. The deterministic
  reference path rereads the exact live 24-bit origin and effective 12-bit
  stride on every field, decodes RGBA16 or RGBA32 in the generated-code storage
  layout, and never substitutes its resident RDP framebuffer. Its checked fetch
  envelope includes the vertical resampling sample and the largest active
  restoration/coverage-AA row halo; an out-of-bounds footprint or an odd
  RGBA16 origin is a named error. Inactive and blank images do not fetch source
  bytes. Source decoding, hidden-coverage inference, the full VI pipeline, and
  presentation state commit transactionally, leaving both the previous
  presented image and the resident RDP framebuffer unchanged on failure.
  RT64 receives the same current physical allocation and live VI origin/effective
  stride for each presentation. Its Rust boundary consumes `fn64-render`'s
  typed programmed footprint and validates only the rows selected by public
  coordinate arithmetic; the reference-only filter halo is not presented as
  evidence about RT64's internal or silicon bus fetches.
  Those mechanisms follow the
  public VI manual and the clean-room hardware descriptions in
  [US 6,166,748](https://patents.google.com/patent/US6166748A/en) and
  [US 5,699,079](https://patents.google.com/patent/US5699079A/en).
  Gamma dither stochastically rounds the final video value to the documented
  seven bits using a coordinate/channel hash keyed by the exact retrace guest
  cycle. The patent specifies fresh random low-bit noise but does not publish
  its generator or seed, so this is an explicit deterministic emulation policy,
  not a claim that fn64 reproduces the silicon's random stream. These two
  public functions are beyond the canonical NMR inventory but are exported
  for general N64 software in both C and Rust-recompiler host-call lanes.
  Enabling black with an effective Y scale other than the manual-required 1.0
  traps loudly, as do blacking while fade/repeat is active and enabling fade
  and repeat together. The RT64 adapter sends the complete register image
  through its quarantined C boundary and preserves the guest's origin so
  pinned RT64 applies its own one-row/odd-serrated-two-row framebuffer lookup
  normalization exactly once. Precompensating that value in fn64 cancels the
  native lookup and forces RT64's 1x scratch-upload path. The adapter retains
  the complete image when later HLE/raw submissions or resizes refresh address
  aliases. Backend-only compatibility callers have no live VI origin and name
  the color-image base, so only that explicit state synthesizes RT64's inverse
  lookup bias.
  A scoped foreign binding installs the call's RDRAM pointer in RT64 Core and
  State, waits both workload and presentation queues idle—including exception
  exits—and restores placeholder aliases before the Rust capability ends.
  Standalone backend-geometry compatibility remains available for behavior
  fixtures, but the backend records that authority and refuses to emit a
  fixed-cycle release capture until a complete live-register presentation has
  succeeded. A successful capture also binds the exact active digital output
  height from that same `ViPresentation` to its complete renderer-owned pixel
  storage. The active height is validated as nonzero and no greater than the
  stored height; native filter-extension rows remain in release evidence even
  when an interactive presenter excludes them from the visible prefix.
  Black still disables pixel type, repeat-line uses zero Y scale, and fade uses
  zero Y scale plus the 10-bit Y subpixel offset without discarding the retained
  image. The no-device adapter capture proves the first and post-submission
  24-word RT64 images are identical. A live pinned-Metal gate now observes
  twenty complete register phases over one workload at nondefault 8x6 active
  geometry: off-state restorations are byte-identical, gamma and 1.5x X/Y
  scale causally change exact pixels, and every present identity advances.
  Gamma dither, coverage-gated horizontal divot, and full-coverage RGBA16
  dither restoration are causal and restorable in the native VI shader. The
  divot gate proves that three full-coverage control rows stay unchanged while
  exactly twelve eligible pixels in the otherwise identical non-full rows
  change to the exact componentwise median over RT64's modulo-eight
  framebuffer-alpha coverage estimate. The restoration gate applies the
  shared signed available-neighbor 3x3 formula: exactly eighteen eligible
  full-coverage pixels change, all twenty-four non-full pixels and six flat
  full-coverage controls stay byte-identical, and alpha is preserved. This
  restoration claim is limited to clean pinned Metal with nearest host
  filtering, native scale, progressive scanout, and the synthetic RGBA16
  fixture. Managed-target per-pixel dither history and complete coverage,
  linear and anti-aliased-pixel-scaling filtering, enhancement resolution,
  MSAA/downsample behavior, D3D12, Vulkan, and representative full-ROM
  presentation remain uncertified. A separate eleven-phase pinned-Metal
  fixture distinguishes supplied hardware mode 0 from compatibility-only
  `Unspecified` at the native callback; a separate adapter-capture integration
  test proves the Rust/C/C++ wire distinction. The fixture applies the public
  Figure-11 AA arithmetic to deliberately generated RT64-managed codes 1-6
  with opaque code-7 controls, and proves modes 0/1 equal an independent
  per-code CPU oracle while modes 2/3 restore the baseline. Its divot oracle
  reconstructs the declared RDP source before projection; AA, divot, and
  AA-before-divot each change the six target pixels causally. This result is
  bounded to pinned Metal's nearest, progressive, synthetic RGBA16 path under
  the original-aspect (4:3) presentation policy. Pinned RT64 aliases managed
  7/8 and clamped 8/8 at code 7; natural/imported hidden coverage, code-0/save
  semantics, insufficient neighborhoods, wider sampling lattices, silicon,
  and analog parity remain explicitly bounded. A typed IPL television
  standard is the common VI/AI clock authority. Before a mode exists, VI
  retains the public television-standard clock but does not manufacture edges
  while the mode registers remain at reset. `VI_INTR` resets to the public
  0x3ff default;
  once H_SYNC, V_SYNC and the two-bit VI control type are nonzero, the
  public terminal-counted
  line/half-line units derive the next
  guest-cycle field interval from that standard's video clock after expanding
  each stored total by one. Hosts query the live interval at
  every injection point, so a latched mode changes the next deadline. The live
  shell converts that exact guest-cycle interval to its next `WaitUntil`
  deadline; it does not replace the programmed cadence with a nominal 60 Hz
  constant. VI animation and the DAC therefore retain the same television-clock
  authority even when a title programs a non-nominal NTSC mode or selects PAL.
  This formula is clean-room derived from public register definitions and the
  N64 Timing Reference section 5.1.1's U.S. Patent 6,331,856 sheets 46--47
  register diagrams; it has not yet been checked against a hardware timing
  trace. Exact VI random-stream
  identity, broader native coverage/filter-lattice certification, and
  physical-console filter capture remain open.
  Per VR4300 User's Manual chapters 3 and 6, the arbitrary-PC block lane's canonical 32-bit instruction-fetch boundary
  keeps the architectural virtual PC used by branch/J/JAL, EPC, and Cause.BD
  separate from the admitted `InstructionWordIdentity { BankId, physical
  address }`. KSEG0/KSEG1 select PA directly; KUSEG/KSSEG/KSEG3 use the
  recorded PageMask, ASID/global, and valid state. AOT translations contain
  exactly one straight word or one branch plus a separately translated slot,
  and the interpreter constructs the same unit from the physical catalog, so
  cross-page nonadjacent mappings and remaps cannot borrow virtual adjacency
  or stale bytes. Its typed unit source also admits the canonical
  `0xffff_fffc -> 0` slot wrap without relaxing the ordinary code catalog's
  non-wrapping span invariant. This is selected inside the ordinary `BlockProgram::run` and
  `dispatch` contract whenever a destination bank owns physical code; exact
  mapped AOT entries override that bank's mapped-interpreter fallback without
  creating another dispatcher. Canonical `BlockProgram` evidence binds all
  physical spans/words and every mapped entry's exact `BankId`/PA sequence,
  preflight-expected words, and generated artifact identity, independent of
  native pointers and registration order. Mapped-interpreter destination
  observations honestly retain no
  generated artifact and are operational/differential-only, not fixed-cycle
  release evidence under schema v37; artifact-identified mapped AOT retains its
  real artifact and is eligible, while compatibility AOT without one is not.
  Refill and invalid fetch faults retain exact EPC/BD, BadVAddr, Context/EntryHi,
  and refill/common vector selection. The legacy whole-function boundary,
  64-bit instruction-PC/catalog identity, and translated physical device
  routing remain loud. Data-side translation is wider: Status.KSU plus UX/SX/KX
  classify the documented XUSEG/XKSSEG/XKUSEG, XSSEG, XKPHYS, and XKSEG ranges;
  mapped spaces compare EntryHi.Region plus VA[39:13], while XKPHYS requires
  VA[58:32]=0 before using PA[31:0]. Width/privilege violations become typed
  AdEL/AdES. Extended refill entry preserves full BadVAddr and updates Context,
  XContext, and EntryHi before selecting the first-level XTLB vector; nested
  exceptions retain the common-vector rule.
  In the block
  lane, raw MI mask commands and RCP completion drive CPU IP2; the next
  instruction boundary applies the
  Status IE/IM/EXL/ERL gate, commits Cause/EPC/EXL, and resolves the BEV-selected
  handler through the active code mapping. The same boundary synchronizes the
  executor-owned half-rate Count/Compare clock: equality latches CPU IP7 and a
  handler's MTC0 Compare acknowledges it before ERET can resume. Generated-C
  translation units compile as C++ solely for `fn64_mmio_proxy.h`: its lvalue
  proxy maps zero- or sign-extended KSEG0/KSEG1 RDRAM aliases onto one
  low-29-bit physical prefix, preserves the `^2`/`^3` byte lanes, and routes
  canonical KSEG1 RCP plus KSEG0/KSEG1 PIF `MEM_W` accesses through the same
  raw handlers as the typed block lane. KUSEG, KSEG2/3, and noncanonical
  64-bit aliases never acquire implicit TLB behavior. The wrapper also
  replaces the vendor header's pre-expanded LD/SD and unaligned helpers so
  every width uses that boundary; non-word RCP/PIF operations and partial
  SWL/SWR selectors trap before a device read or write. Because N64Recomp's C
  permits `goto` to cross an initialized
  scalar declaration while C++ rejects it, the shared build boundary copies
  each generated translation unit into Cargo's `OUT_DIR`, supplies the uniform
  recompiled-function prototype for calls omitted from generated `funcs.h`, and
  splits only the exact `gpr jr_addend_<hex> = value;` shape into a declaration
  plus assignment at the same program point. The missing-prototype set is
  derived from each generated input rather than game names baked into fn64.
  The proxy's C++ `RECOMP_FUNC` keeps C linkage plus weak/noinline attributes
  but omits N64Recomp's C-specific `extern inline` spelling, whose different
  C++ semantics can suppress every externally linkable generated body.
  The out-of-tree source stays untouched and no derived game code enters git.
  Subword RCP access traps loudly. This closes
  split register authority, but not the function lane's inability to suspend
  inside one generated function; tight timed-device polling still requires
  block-lane checkpoints. Both boot lanes pass the allocation length with its
  pointer through the public `register_process_rdram` seam (also invoked by
  `boot_thread0`), and real ROM hosts (`fn64-shell`, `reference-title-census`) launch
  thread 0 at `fn64_runtime::BOOTSTRAP_THREAD_PRIORITY` (`-1`, an fn64-internal
  sentinel strictly below `OS_PRIORITY_IDLE = 0`) so `osStartThread` on the
  first created `OSThread` immediately preempts `boot()` instead of letting a
  post-`osStartThread` spin loop starve it; host retrace drains (`GuestDrain`
  and `RetraceDrain`) let pre-scheduler `boot()` run across checkpoints until a
  guest `OSThread` at or above `OS_PRIORITY_IDLE` has been started, then apply
  idle-level quiescence if a post-handoff bootstrap spin ever resurfaces. The
  executor, timed DMA
  paths, and RSP HLE/LLE task runners therefore share one explicit bounds
  authority. Re-registering the identical pointer/length is idempotent;
  replacing a live allocation traps because retained device/task authority may
  still name the original bytes. On the typed Rust lane's byte, halfword, and
  word accesses (checked 64-bit doublewords and the generated-C `fn64_mmio_proxy.h`
  RCP/PIF proxy remain unchanged), raw-MMIO interception handles RCP/SI registers
  through `0xA4900000` plus retail hardware-probe windows above the 8 MiB
  backed RDRAM ceiling (`Rdram::may_be_mmio` fast-rejects KSEG0/KSEG1 physical
  `< 8 MiB` and routes higher canonical KSEG0/KSEG1 windows to the MMIO hooks;
  SP DMEM/IMEM repeat every 8 KiB through physical `0x0404_0000` per ISC ares
  `n64/rsp/io.cpp`, so KSEG0/KSEG1 mirrors resolve to the canonical
  `0xA400_0000..0xA400_2000` word; a cached KSEG0 access reaches SP memory
  with read-merge-write subword stores outside the RDRAM cache model, while
  cached RCP registers stay unbacked):
  unpopulated RDRAM (`0x0080_0000..0x03F0_0000`, reads return `0`, writes
  discarded; an SP DMA, started by the RSP or the CPU, whose 24-bit DRAM address runs past the backing
  completes the same way, zero-filling reads and dropping writes, populated
  bytes of a straddling line still transfer, and the transfer is counted by the
  unmodeled census), Rambus RDRAM chip configuration registers (`0x03F0_0000..=0x03FF_FFFF`,
  4x 2 MiB post-IPL3 chips plus `0x03F8_0000` broadcast write window, per N64brew
  Memory Map / ISC ares), absent PI Domain 1 Address 3 (`0x1FD0_0000..=0x1FFF_FFFF`, e.g.
  IS-Viewer `0x1FF0_0000`, ISC ares AD16 repeated-halfword open-bus reads and
  discarded writes on both direct CPU accesses and `osEPiReadIo`/`osEPiWriteIo`;
  device-to-RDRAM PI DMA (raw `PI_WR_LEN` over the full PI window
  `0x1FD0_0000..=0xFFFF_FFFF`, or `osEPiStartDma` over its KSEG1-addressable
  `0x1FD0_0000..=0x1FFF_FFFF` part) reads each aligned halfword as its own low
  16 bus-address bits, and RDRAM-to-device DMA (`PI_RD_LEN`) is discarded, per
  ISC ares `pi/bus.hpp` `busRead`/`busWrite`), completely beyond-ROM 4-byte-aligned programmed I/O reads
  in PI Domain 1 Address 2 (`0x1000_0000..=0x1FBF_FFFF`, AD16 open-bus while
  partial EOF straddles stay strict; a PI DMA starting wholly beyond ROM reads
  each halfword as its own low 16 bus-address bits, per ISC ares `pi/bus.hpp`
  `busRead<Half>`, and a DMA straddling the end of ROM reads ROM up to the end
  and those open-bus halfwords after it, `PiDma::read_rom_dma_bytes`). A
  direct Address 2 store posts the first bus word without mutating the ROM.
  Rust block cart accesses and PI status reads include the current slice's retired
  instructions and accumulated stalls when checking the bus deadline.
  The next direct cart read consumes it even at another offset. PI reset or
  bus expiry also clears IO busy (MIT n64-systemtest cart memory write
  tests and [hardware ambiguity 15](../HARDWARE-AMBIGUITY.md#15-direct-cartridge-write-readback-and-expiry)).
  Other windows include direct
  PI Domain 2 Address 2 (`0x0800_0000..=0x0FFF_FFFF`) SRAM reads/writes (with
  save-operation recording), 128 KiB FlashRAM hardware CIR/status/ID/buffer/array
  MMIO and mode-aware PI DMA (`DEVICE_TYPE_FLASH = 8` admitted on `PI_DOM2_ADDR2`,
  unknown live CIR opcodes ignored), or open-bus reads / discarded writes
  when unpopulated, and
  absent 64DD ASIC/IPL windows (`PI_DOM2_ADDR1` AD16 open-bus and `PI_DOM1_ADDR1`
  `0` by default on cartridge-only boots where `configure_leo_disk` has not been
  called, counting accesses via `absent_n64dd_access_count()`, and trapping
  loudly on reads when `FN64_ABSENT_N64DD=0` is explicitly set or a 64DD handle
  is configured; any value other than `0`/`1` traps loudly). The C proxy and
  typed Rust lane share one classifier: physical RDRAM aliases use the common
  8 MiB prefix, while other canonical KSEG0/KSEG1 addresses use N64Recomp's
  sparse `low32(address) - 0x80000000` offset and succeed only when the host
  supplied that complete range. This compatibility backing is not evidence that
  a cartridge-domain device is attached; in particular, completing the cart-only
  `osDriveRomInit` or `ASIC_STATUS` probe does not claim mounted 64DD IPL-ROM
  storage or DMA support.
- **Why rung-18-class races become unrepresentable, precisely.** Rung 18's
  actual root cause was not "the mutex was in the wrong place" — a mutex
  *was* added at exactly the TOCTOU the original hypothesis named, verified
  present in the compiled binary, and the crash reproduced unchanged 20/20.
  The real cause was a second genuinely-concurrent host thread executing
  recompiled MIPS code that touches shared rdram through no queue API at
  all — a category of write no scheduler-level lock can intercept, because
  it doesn't go through the scheduler. A stackful-coroutine, single-executor
  model removes the precondition entirely: there is no second host thread
  ever executing recompiled code, so there is no "genuinely concurrent write
  to shared rdram bytes with no lock the scheduler can see" to have in the
  first place. The invariant "exactly one game thread runs at a time" is not
  maintained by discipline at N call sites (as in (a)) — it is a physical
  fact about how many native call stacks exist, enforced by the executor
  loop itself, at exactly one place in the codebase.

### `OSMesgQueue` semantics, designed from the libultra manual + rung evidence

Modeled as (all in `fn64-runtime`, no `unsafe`, no direct field access from
`fn64-abi`):

```rust
/// Owns the invariant osCreateMesgQueue is documented (libultra manual,
/// "Message Manager") and rung 12 proved load-bearing: a freshly-created
/// queue's blocked lists are EMPTY, full stop -- never a stale/sentinel
/// value, never partially constructed. The only way to get a MesgQueue is
/// through this constructor; there is no path that produces one with a
/// non-empty blocked list, matching the ROM's own real osCreateMesgQueue
/// semantics (zero both fields) and closing off the rung-12 failure mode
/// (a caller writing raw struct bytes and leaving a sentinel/garbage
/// pointer where the runtime's "is anything blocked" check expects None)
/// by construction: there is no raw-write path in this API at all.
pub struct MesgQueue {
    buffer: Box<[Mesg]>,      // count-capacity ring buffer (osCreateMesgQueue's `msg`/`count` args)
    valid_count: usize,       // validCount: how many slots currently hold a real message
    first: usize,             // ring index of the oldest valid message
    blocked_on_recv: BlockedList,  // OSThreads parked in osRecvMesg on an empty queue
    blocked_on_send: BlockedSenderList, // OSThreads + message + head/tail operation
}
```

- **Blocked-list ownership.** `BlockedList` is not a raw pointer/sentinel
  (the exact shape rung 12 found corrupting the run queue) — it is an
  `Option<CoroutineId>` chain owned exclusively by the executor's scheduler
  module, never touched by `fn64-abi` shim code directly. A shim
  (`osRecvMesg_recomp`, `osSendMesg_recomp`) calls a `fn64-runtime` method
  (`MesgQueue::try_recv`/`try_send` returning `Blocked` or `Delivered`); only
  the executor's yield/resume machinery ever mutates which coroutine is on
  a `BlockedList`. This means the field can never observe the rung-12 state
  (a queue whose blocked list "contains" a foreign, non-thread ROM address)
  because nothing outside this module's constructor and the executor's
  single mutation path can write it at all — there is no `unsafe`, no raw
  pointer cast, and no second writer to race.
- **What `osCreateMesgQueue` resets (rung 12).** `MesgQueue::new(buffer,
  count)` always produces `valid_count: 0, first: 0, blocked_on_recv: None,
  blocked_on_send: None`; the two adoption constructors (`empty_at`,
  `zero_capacity`) differ only in ring head or capacity. There is
  structurally no way to observe a freshly-created queue with a non-empty
  blocked list, which is exactly the invariant rung 12 found the real ROM's
  `osCreateMesgQueue` establishes and found catastrophic when skipped
  (a queue whose fields still held whatever raw bytes were there before,
  interpreted by the empty-check as "something is blocked").
- **A queue the host never saw created.** Under HostKernel a game can run its
  own `osCreateMesgQueue` copy while `osRecvMesg`/`osSetEventMesg` are host
  shims. On first touch the executor adopts such a queue with the capacity
  libultra keeps in the struct (`msgCount` @ 0x10): a `bzero`'d struct reads
  0 and stays zero-capacity, a guest-created one keeps its real size, so an
  OS event posted before its receiver blocks is queued instead of dropped.
  Adoption keeps the guest ring head (`first` @ 0x0C) and also happens at the
  SI/PFS completion-queue preflight (`queue_activity`), which reports `None`
  only for a struct no `osCreateMesgQueue` ever ran on. A struct that already
  holds guest-queued messages (`validCount` != 0), or whose `msgCount` is
  negative or above 0x10000 or whose `first` lies outside the ring, traps: its
  messages live in a guest `msg[]` ring the host does not model. Adoption is
  one-shot: a guest copy that re-creates an adopted queue later is not seen.
- **Send/recv as coroutine yield points, not thread ops.** `try_send`/
  `try_recv` return an enum (`Delivered(Mesg)` or `WouldBlock`); the
  `fn64-abi` shim, on `WouldBlock`, registers the current coroutine on the
  appropriate `BlockedList` and yields to the executor — this is
  `osSendMesg`'s blocking path, the exact one rung 18b root-caused as the
  actual (and previously un-suspected) source of the concurrent write. In
  this design that "concurrent write" cannot happen: registering on
  `BlockedList` and yielding are two steps of one sequential function running
  on the single executor thread, with no other coroutine able to observe or
  mutate the queue in between (nothing else is running).
- **Blocked operation identity and lifecycle.** A blocked sender retains a
  typed head/tail placement with its thread, block-time priority, and message;
  blocked receivers likewise retain block-time priority. Waiters wake in
  descending priority with FIFO ties, so a delayed
  `osJamMesg` commit cannot become an ordinary tail `osSendMesg` when another
  thread frees space. `osStopThread` and `osDestroyThread` sweep every queue's
  sender and receiver roles before changing thread state so later queue
  activity cannot revive a stopped or destroyed coroutine; `osStopThread`
  retains any suspended queue wait (or completed queue `Resume` for a thread
  stopped after wakeup) in `stopped_waits` so a later `osStartThread` retries
  the queue operation or restores its exact `Resume` value.
- **Event queue registration (`osSetEventMesg`, VI/SI/PI sources).**
  Modeled as a small `EventTable: HashMap<OsEvent, (QueueHandle, Mesg)>` in
  `fn64-runtime`, populated by `osSetEventMesg_recomp`. VI/timer/SI/PI
  completion (host-driven, §2's yield-sites discussion) posts through this
  table by calling the *same* `MesgQueue` API a blocking guest `osSendMesg`
  would use — one code path, one invariant, whether the sender is "guest
  code" or "the host VI driver," closing the asymmetry that made rung 18b's
  external-vs-game-code distinction a source of confusion in the reference
  runtime (its `dequeue_external_messages` was a structurally separate path
  from `do_send`, per the profile.toml writeup, and telling which one was
  responsible for a given mutation was part of what made that rung hard).

### Implementation notes (wave 2/3, 2026-07-14): what building it taught us

This design's recommendation (option (b), `corosensei`) is implemented as
specified — no deviation from the chosen crate or the core "one host
thread, stackful coroutines, priority-ordered run queue" shape. Three
things the implementation surfaced that this doc didn't originally spell
out, recorded here honestly per `AGENTS.md`'s "mark revisions honestly":

- **Process exit is an explicit terminal executor state, not coroutine
  unwinding.** A bounded host can legitimately stop while guest threads are
  suspended inside generated C and an `extern "C"` blocking shim. The public
  `corosensei::Coroutine` contract force-unwinds a suspended stack from
  `Drop`; Rust cannot unwind that payload through those non-unwind FFI frames.
  `fn64_abi::prepare_process_exit` therefore validates that no guest owns the
  run token, abandons any committed HLE renderer-continuation token without
  resuming it, drops renderer/audio backends while registered RDRAM is live,
  normally drops never-started and completed coroutines, and intentionally
  forgets only started/unfinished coroutine objects for the kernel to reclaim
  at process termination. It then clears every saved yielder/RDRAM pointer
  and changes the TLS owner from `Active(Executor)` to
  `PreparedForProcessExit`; subsequent executor access traps. This is neither
  guest `osDestroyThread` nor an in-process reset facility. The shell invokes
  that seal from winit's irreversible `ApplicationHandler::exiting` boundary,
  not only after `run_app` returns: on macOS `applicationWillTerminate:` can
  begin Apple TLS destruction before control reaches the statement after
  `run_app`, and an executor still live there force-unwinds guest stacks across
  their non-unwind FFI frames. The bounded-census `process::exit` path seals
  directly because it does not dispatch winit's exit callback. A panic hook
  calling `process::exit` can also trigger macOS TLS destruction inside
  the hook. In that case the active executor's TLS destructor detaches
  unfinished stacks with the executor's terminal cleanup before Rust can
  force an unwind. The process-exit test requires the hook's exit code 3.
  The normal exit tests block inside the real `osRecvMesg_recomp` or
  stop after a resumable backend returns `Continue`. Each seals the runtime,
  returns through ordinary Rust teardown, and requires exit status zero. Provenance:
  the public corosensei `Coroutine::drop`/`force_unwind`
  contract and Rust's non-unwind `extern "C"` ABI rule; no reference-runtime
  implementation behavior is used.

- **A panic in an ABI export is a guest crash, not a process abort.** Every
  `fn64-abi` export's body runs inside `guest_crash::guest_boundary`, which
  catches the panic before it reaches the export's non-unwind frame, records a
  `GuestCrashReport` (export, message, guest thread, device time, VI field,
  plus location and backtrace when the host called
  `install_crash_panic_hook`), and suspends the coroutine with
  `Yield::GuestCrashed`. The executor parks that thread for good, drops the
  run queue and pending time target, and schedules nothing else; the stack is
  reclaimed by the same `force_reset`/forget paths as any coroutine suspended
  in a shim. `try_run_one_step`, `try_advance_virtual_time`,
  `try_resume_held_controller_time_target`, `try_run_to_idle` and
  `try_inject_external_event` return the report as `Err`, including from the
  step whose thread crashed, before device time moves past the crash. Their
  older forms panic with it on the host thread, where unwinding is sound.
  Creating a guest thread on a crashed executor traps, so a late
  `boot_thread0*` fails at its call site. The shell neither settles nor
  persists save storage after a crash.
  `teardown_and_reset_session` clears the crash. An export called straight from
  the host thread has no coroutine to park, so it still aborts, after writing
  the report to stderr. `fn64_c_backedge` counts its budget outside the
  boundary and enters it only on its cold checkpoint path. `scripts/lint-abi-boundary.py` rejects
  an export without the wrapper. Provenance: Rust's `catch_unwind` and
  non-unwind `extern "C"` rules and the public corosensei `Yielder::suspend`
  contract.

- **`Yield`/`Resume` needed a `may_block` field, not just two "will
  definitely block" variants.** The original sketch modeled
  `BlockOnRecv`/`BlockOnSend` as always-blocking suspend points, with the
  `fn64-abi` shim expected to pre-check via an `Executor` method (e.g.
  `send_mesg`/`recv_mesg`) whether blocking was actually needed before
  deciding to yield. That pre-check is exactly what caused the bug below,
  so the real shape unifies `OS_MESG_BLOCK`/`OS_MESG_NOBLOCK` into ONE
  suspend point per operation: `Yield::BlockOnRecv { mq_addr, may_block }`/
  `Yield::BlockOnSend { mq_addr, msg, may_block, jam }`. The executor's
  `handle_yield` (the only place that safely holds `&mut Executor` at this
  point) does the check-then-deliver-or-block-or-drop logic uniformly; a
  new `Resume::WouldBlock` variant carries the `OS_MESG_NOBLOCK`-on-
  unready-queue outcome back to a coroutine that yielded with
  `may_block: false`, which never gets parked on any blocked list. This is
  a strictly more precise version of the same design intent (§2's
  "Send/recv as coroutine yield points, not thread ops"), not a course
  reversal.
- **First resume and blocked-send intent are explicit state.** `osStartThread`
  installs `Resume::Start` only until `GameThread` records its first resume;
  a previously resumed coroutine can never receive `Start` again. A blocked
  send stores `SendPlacement::Head` or `Tail`, and
  queue-owned waiter removal clears both sender and receiver roles for thread
  stop/destruction. These types preserve the operation across every scheduler
  interleaving rather than asking the eventual wake site to reconstruct it.
  The host shim yields after the start when a runnable thread then outranks
  the caller. This closes the caller-starts-higher-priority-target
  interleaving: the executor's ordered run queue chooses the target before the
  caller can retire its next guest instruction. When nothing outranks the
  caller (an equal or lower target, or a restarted waiter that re-blocks), the
  shim returns without a scheduling boundary, as libultra's `osStartThread`
  yields only to a higher priority.
- **A real reentrancy bug, caught by this crate's own tests, in exactly the
  shape the pre-check above created.** `fn64-abi`'s coroutine bodies run
  physically nested inside `Executor::run_one_step`'s call to
  `GameThread::resume` — which itself runs inside whatever outer call
  (`run_one_step`/`run_to_idle`) invoked it. A coroutine body that called
  back into a `RefCell<Executor>`-guarded accessor (to pre-check "would
  this send block?") hit a live "RefCell already borrowed" panic on the
  very first such call, not a theoretical race: the outer borrow was still
  open on the same call stack. The fix (previous bullet, plus `fn64-abi`
  never touching its `EXECUTOR` thread-local from inside a coroutine body
  at all — even "which thread am I" is answered from a second thread-local
  populated alongside the active `Yielder`, never by asking the executor)
  is now load-bearing, commented at the fix site in both crates. This is
  the same *category* of bug rung 18 was — a hidden caller reaching state
  through an API that looked like a safe accessor — just caught by a type
  (`RefCell`'s dynamic borrow check) instead of a debugger, and inside this
  project's own new code rather than the reference runtime's.
- **Historical limitation, now closed:** `osCreateThread` originally lacked
  real entry-point dispatch because the overlay/`get_function` lookup table did
  not exist. The current typed whole-function and block-program lanes resolve
  the requested entry through their installed program owner, create the
  stopped coroutine, publish the guest OSThread handle, and start it only when
  `osStartThread` makes it runnable. Executor evidence retains even a
  created-but-never-entered thread and its live saved RCP mask; CPU publication
  may remain absent until that coroutine actually enters.

### `Executor`/`Peripherals` module split (structure wave, 2026-07-14)

`fn64-runtime::executor::Executor` had grown into holding both its actual
job (run queue, `MesgQueue` registrations, timers, the `event_table`, and
the single `inject_event` door — the scheduling state §2's threading model
is about) AND host-side hardware-model state for three peripherals that
have nothing to do with the single-runnable-coroutine invariant: VI
(mode/y-scale/framebuffer-swap/retrace-ticker), SI/PIF (controller-probe
response shape), and RSP (task-header capture/counting). Every VI/SI/RSP
method lived directly in `impl Executor`, touching private `Executor`
fields (`vi`, `retrace`, `pif`, `tasks`) — a reviewer auditing "does this
change threaten the single-runnable-thread guarantee" had to read past
`osViSetMode`/`PifModel::query_response`-adjacent code to find the actual
scheduling logic, and vice versa.

**The fix**: a new `fn64_runtime::peripherals::Peripherals` struct now owns
those four fields and every method that only touches them
(`vi()`/`vi_set_*`/`vi_swap_buffer`/`arm_retrace`/`advance_retrace`,
`pif()`, `task_log()`/`submit_task`). Hardware RSP memory/register/DMA state
now lives separately in `DeviceFabric`; `Peripherals` retains only the OS-facing
task log. `Executor` holds exactly one
`peripherals: Peripherals` field and re-exposes the same public method
names as one-line delegations, so **no caller outside this crate changed**
— `fn64-abi`'s `with_executor(|exec| exec.vi_set_mode(...))`-shaped call
sites are byte-identical before and after this split; only where the
implementation lives moved.

Two things deliberately did NOT move to `Peripherals`, on purpose, not by
oversight:

- **`event_table`** (the `osSetEventMesg`-populated `OS_EVENT_*` →
  `(queue, msg)` table) stays on `Executor`. It is genuinely shared
  scheduling machinery — a guest `osSetEventMesg` registration and the VI
  retrace ticker's `OS_EVENT_VI` lookup both go through it, and
  `inject_event`'s `ExternalEvent::OsEvent` arm has no notion of which
  peripheral "owns" a given event code. Moving it into `Peripherals` would
  just relocate the god-object problem one file over instead of resolving
  it.
- **Trace recording** (`TraceLog`/`sim_time`) also stays on `Executor`.
  `Peripherals::vi_swap_buffer`/`submit_task` return the plain data
  (framebuffer address; task kind) the old single-body versions used to
  feed straight into `self.trace.record(...)` — `Executor`'s thin wrappers
  do that recording themselves, since `sim_time` is the executor's virtual
  clock, not a peripheral's own state.

This was a pure structural move: every `Peripherals` method's body is
character-for-character what used to be the matching `Executor` method's
body (see `peripherals.rs`'s module doc for the full mapping); no behavior,
field default, or trace-event shape changed. The existing test suite
(`fn64-runtime`'s unit tests, `rung_regressions.rs`, `fn64-abi`'s unit
tests) passes unchanged in both count and behavior — this is the gate a
pure-refactor claim like this one has to clear, not merely "it compiles."

### `ReentrantCell` audit verdict (structure wave, 2026-07-14)

The wave 2/3 implementation notes above record a real reentrancy bug fixed
by replacing `fn64-abi`'s `EXECUTOR: RefCell<Executor>` with
`EXECUTOR: ReentrantCell<Executor>`. This wave's task: is that cell still
earning its keep now that `Yield`/`Resume` (§2, `thread.rs`) already make
one whole class of reentrancy a compile-time non-issue, or was it only ever
papering over something the type system should be asked to catch instead?

**Verdict: still needed, and it guards a genuinely different hazard than
the one `Yield`/`Resume` closes — not a residual instance of the same one.**

- **What `Yield`/`Resume` + `RunToken` already prove, at compile time**: no
  second `GameThread::resume` can ever be invoked while a first is on the
  stack. `RunToken` is non-`Copy`, privately constructed, and
  `Executor::run_one_step` is the only place that both issues one and calls
  `resume` with it (`thread.rs`'s `RunToken` doc comment) — this is a
  *scheduling* reentrancy guarantee about resumes specifically.
- **What `ReentrantCell` guards, which is not a resume at all**: a
  coroutine body, once resumed and running as ordinary synchronous Rust
  code (no suspend, no yield), is free to call any `_recomp` shim as a
  plain nested function call — and several real, common shims
  (`osCreateThread_recomp`, `osSetEventMesg_recomp`, every VI setter,
  `osSetTimer_recomp`, etc.) themselves call `with_executor`. Since the
  OUTER `with_executor` call (`fn64-abi`'s own `run_one_step`/`run_to_idle`
  helpers, which wrap `Executor::run_one_step`/`run_to_idle`) is still
  nominally on the stack when this happens, the inner call is a **second,
  nested `with_executor` invocation while the first is still open** — not
  two threads, not two resumes, just an ordinary call stack `Yield`/`Resume`
  have no vocabulary for, because there is no suspend point here for either
  type to govern. `fn64-abi/src/lib.rs`'s
  `a_running_threads_own_body_can_call_os_create_thread_recomp_without_reentrancy_panic`
  test is the regression test for exactly this shape, reproducing what
  `recomps/reference-title/packages/reference-title-boot`'s boot harness hit for real on its very first
  `osCreateThread` call.
- **Why this is memory-safe despite looking like `&mut` aliasing**: the
  outer `with_executor` closure does not read or write `Executor` state
  again until the inner, nested call returns — the two "live" `&mut`
  references are simultaneously in scope on the call stack but never
  simultaneously dereferenced. A plain `RefCell` cannot express that
  distinction (its borrow tracking is purely dynamic/stack-blind: a second
  `borrow_mut()` panics the instant it happens, regardless of whether the
  first borrow is actually being touched concurrently) — which is exactly
  the "already borrowed" panic that surfaced this bug for real.
- **Why this can't be pushed into the type system the way `Yield`/`Resume`
  were**: doing so would require making "a coroutine body calls another
  shim" itself a suspend point — i.e. a stackless/async redesign where
  every shim call is an awaited yield the executor's loop mediates.
  §2 already evaluated and rejected async for this exact workload
  (recompiled C's call graph has no natural `.await` points; forcing one
  in would mean hand-rolling the same suspend machinery on a worse
  primitive, or collapsing back to option (a)'s per-OS-thread hazards).
  Short of that redesign, this residual case is a property of ordinary
  synchronous Rust call stacks, not something a coroutine-yield type can
  see.
- **What this wave DID do, per the task's option (a)**: confirmed
  `with_executor` (`fn64-abi/src/lib.rs`) is already, structurally, the ONE
  gateway — `EXECUTOR` is a private `thread_local` with no other accessor
  anywhere in the crate, so every one of the ~30 `Executor`-touching call
  sites (every `_recomp` shim, every host-facing helper, every test) already
  funnels through it; there was no second, looser path to close. What was
  missing was the audit itself living at that gateway: `with_executor`'s doc
  comment now states precisely which reentrancy shape the type system
  already closes, which dynamic shape survives, and why, so a future reader
  doesn't have to re-derive this from the bug history to trust the cell is
  still doing real work and not just historical caution left in place.

`ReentrantCell` is not removed. It is not a second, redundant guard next to
`Yield`/`Resume` — it is the only mechanism that can cover this particular
shape at all, given the design this project already committed to (single
executor, stackful coroutines, synchronous shim calls). Removing it would
not be "relying on the type system instead" — it would just reintroduce the
exact panic `recomps/reference-title/packages/reference-title-boot` hit, with no compile-time replacement
available under this architecture.
