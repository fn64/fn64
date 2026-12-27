# Unmodeled-path census

Most compatibility fixes start the same way: a ROM stalls or crashes on a path
fn64 does not model, and someone traces it by hand. The census counts those
paths for every ROM in one sweep, so they can be ranked by how many ROMs reach
them instead of found one ROM at a time.

## Mechanism

`crates/fn64-diag` is the one opt-in census every probe shares. Its record
has two sections: the keyed counters described here (`entries`) and the
per-second timing rates in `timing` ([TIMING-FIDELITY.md](TIMING-FIDELITY.md)).
The keyed counters are process-wide. A counter key is a
`Kind`, a stable string id, an optional detail (up to four words, or a
normalized message), and a `Tag`. Disarmed, every call site costs one relaxed
atomic load; nothing is formatted and nothing is locked. A probe arms the
census with `fn64_diag::arm()` and writes `fn64_diag::snapshot_json()`
(`fn64.diag-census.v1`) into its run record. There is no environment variable:
the probe that owns the process decides. The two exception switches under
[Exception forensics](#exception-forensics) add to that record and have their own
variables.

Recording never changes a call site's control flow or values. A trap still
traps, an error is still returned, and a default is still substituted; the
counter only notes that it happened.

| Kind | Call site | Id |
|---|---|---|
| `refusal` | `fn64_runtime::record_unsupported_event` | `unsupported:<operation>` |
| `refusal` | probe panic hook (guest thread or render worker) | `panic:<crates/... file>: <normalized message>` |
| `refusal` | `fn64_runtime::MmioSpace` unknown-register traps | `read.mmio_unknown_register:<phys>`, `write.mmio_unknown_register:<phys>` |
| `unmodeled` | `fn64-render-wgpu` raw TMEM transfers from wholly unpopulated RDRAM, once per source row | `read.rdp_unpopulated_rdram_zero:<1 MiB region>` |
| `unmodeled` | `fn64-abi` `pi/timing.rs` raw-access fallbacks, unpopulated or odd-RGBA16 VI origins, and SP DMA past installed RDRAM and XBUS DPC ranges longer than DMEM (`dispatch_lle.rs`, and `fn64-runtime` `device/fabric_ops.rs` for a DMA that the CPU started) to a default, open bus, a discard, a halfword-floored scanout origin or an empty fetch | `read.rdram_unpopulated_zero:<1 MiB region>`, `read.vi_unpopulated_zero:<1 MiB region>`, `read.vi_unaligned_origin_mask:<bpp>`, `write.rdram_unpopulated_drop:<1 MiB region>`, `read.rsp_dma_unpopulated_zero:<1 MiB region>`, `write.rsp_dma_unpopulated_drop:<1 MiB region>`, `read.sp_dma_unpopulated_zero:<1 MiB region>`, `write.sp_dma_unpopulated_drop:<1 MiB region>`, `write.xbus_dpc_end_past_dmem_fetches_nothing`, `read.pi_open_bus.*`, `write.pi_dom1_discard` (absent Address 3 only since cartridge write readback), `write.pi_dom2_addr2_discard`, `*.absent_n64dd` |
| `unmodeled` | `fn64-render-wgpu` visible texture rectangles and combined fills selecting blender shade alpha (HARDWARE-AMBIGUITY entry 1) | `rdp.rectangle_shade_alpha_zero` once per draw |
| `unmodeled` | `fn64-render-wgpu` combined fills reading either texel (HARDWARE-AMBIGUITY entry 12) | `rdp.fill_rect_texel_zero` once per visible fill |
| `never_written` | `fn64-render-wgpu` CPU-side TMEM byte reads that find no defined value | `tmem.texel_byte`, `tmem.rank_one_*` |
| `render_mode` | `fn64-render-wgpu` raw-DPC plan of each fill, texrect and triangle | `rdp.draw:<op<<32 \| othermode_hi>:<othermode_lo>:<combine_lo>:<combine_hi>` |
| `os_call` | `fn64-abi` `call_c`, the one host-shim adapter | the C shim name, e.g. `osRecvMesg_recomp` |
| `guest_exception` | `fn64-abi` `recompiled::enter_guest_exception`, the one wrapper around every recompiled-path `CpuFault::enter_exception` | `exc:<ExcCode>`, `exc.epc:<ExcCode>:<EPC>` for the first 8 distinct EPCs of a code, then `exc.epc_other:<ExcCode>`; one `exc.first:<ExcCode>:<EPC>:<thread>[:<BadVAddr>]` sample when each EPC is first counted (`exc.first.host` without the thread word when no guest thread is active), and beside it one `exc.sample:<fields>` operand sample unless the exception is coprocessor-unusable |
| `message` | `fn64_runtime::Executor` delivery seam and registrations | `deliver.<os_event\|direct\|vi_manager\|timer>.<woke\|enqueued\|full>:<queue>[:<event>]`, `register.os_event:<event>:<queue>`, `register.vi_manager:<queue>:<retrace count>` |
| `counter_read` | `fn64-abi` `pi::read_raw_mmio_word`, the guest raw MMIO read seam, for the registers in `FREE_RUNNING_COUNTERS` (`pi/timing.rs`): DPC_CLOCK and VI_CURRENT | `counter.read:<phys>`, tagged `advanced`, `stale` or `hit` |

Memory and MMIO addresses are physical, so cached and uncached aliases
share an id. `guest_exception` EPCs and BadVAddrs are virtual.
Unpopulated RDRAM is keyed by 1 MiB region, so a guest memory sweep adds a
few keys, not one per word. Accesses served by `MmioSpace`, the RCP register
file, are not counted as unmodeled: it stores values, applies MI and DP
commands, and ignores MI_INTR writes as hardware does. Only its traps on
registers it does not know are counted, with the register address, because
the trap message alone would merge every unknown register into one id.

`never_written` counts bytes the TMEM model holds no defined value for. That
covers bytes no load ever wrote and bytes a later load left undefined. It
does not prove the guest never wrote them, and bytes a load block marks
valid from existing storage are not counted.

`fn64_diag::normalize_message` turns a refusal message into an id: the first
line, cut at 400 characters, with counts, `0x` values, bare hex runs of eight
or more digits and file paths (quoted ones may contain spaces) replaced by
placeholders. A probe also registers its ROM path with `fn64_diag::redact`,
so it becomes `<rom>`. Two ROMs that stop at the same refusal at different
addresses share one id. A number right after `register`, `reg`, `opcode`,
`cop` or `channel` is kept, because it names what failed. After `command` or
`cmd` only a `0x` value is kept (a command word); a decimal there is a stream
position and becomes `N`. Panic locations keep the repo-relative file and drop the
line, so an id survives unrelated edits to that file.

`message` counts activity, not defects: every message the executor delivers
from outside guest code while armed, split by whether it woke a waiter, was
queued, or found the queue full. The sources are OS events, direct posts (host
completions such as PI, SI/Pak and Flash), the VI manager (`osViSetEvent`) and
timers. Guest `osSendMesg` and `osJamMesg` are not counted, nor is a blocked
sender's message entering a queue when a receiver frees a slot. So a blocked
queue with no `deliver.*` entry received nothing from an OS or host source;
guest threads may still have sent to it. A registration is counted only once
it took effect. When disarmed, the delivery seam checks the arm gate once for
this counter and once for the timing record, one load per hook.

`guest_exception` counts synchronous CPU exceptions entered into guest state
(TLB misses, address errors, breaks, syscalls, reserved instructions), keyed
by Cause.ExcCode and EPC. The EPC is the fault's reported EPC
(`CpuFaultKind::Exception.epc`): the faulting instruction, or the branch
before it when the fault is in a delay slot. When EXL is already set the CPU
leaves CP0 EPC unchanged, so the handler reads the outer EPC while the census
keys the inner fault. A
game that runs its own exception handler can take a fault, park the faulting
thread and keep running, so the run ends rc 0 with a blank screen; this is
the only record of that fault. Interrupts are not counted. Some games use breaks, syscalls or TLB refills on purpose, so a count
is evidence to read, not a defect by itself.

The `exc.first` sample keeps the first BadVAddr and executor thread id seen
at each counted EPC; join the thread id to the probe's end-of-run
`census.thread` lines to see whether the handler left that thread parked. A
game whose thread scheduling runs as guest code rather than through the
runtime's OS bindings shows the executor only thread 0, which stays runnable
while the guest parks its own faulting thread; for those games read a nonzero
count on a blank run as the signal, not the thread state. BadVAddr is the
64-bit value the CPU latched, so a sign-extended KSEG address prints all 16
digits.

### Exception forensics

`exc.sample` shows what the faulting instruction was working on, once per
sampled EPC (the same eight per code as `exc.first`). Coprocessor-unusable
faults are counted but not sampled, because games take them routinely to
enable the FPU lazily. The fields are:

- `code`, `exc`: Cause.ExcCode and its name.
- `epc`, `bd`: the reported EPC, and 1 when the fault is in its delay slot.
- `exl`, `cp0_epc`: 1 when the fault hit inside a handler, and the EPC that
  handler reads. When `exl=1` that is the outer exception's.
- `status`, `fr`: CP0 Status before exception entry, and its FR bit.
- `fcsr`: CP1 FCSR, whose Cause bits name the condition of an `FPE`.
- `badvaddr`: 64 bits, or `none`.
- `word`: the RDRAM word at `epc` (`epc + 4` when `bd=1`), or `unavailable`
  when the fetch does not translate or is outside RDRAM.
- `rs`, `rt`, `fs`, `ft`: the source registers that `word` reads, and no
  others. A GPR prints 64 bits. An FPR prints `fgr`, the physical register
  that holds the value, then its 64 bits: as `d` for a doubleword, or as
  `slot` with the word used as `s`. For a word, `fgr` ends in `.lo` or `.hi`,
  the half it is in. With FR=0 an odd number names another place than its own:
  a move, load or store of `f13` uses `12.hi`, and arithmetic reads `fs` from
  `12.lo` but `ft` from `13.lo`. An odd doubleword operand of FR=0 arithmetic
  has no defined place and prints `undefined`.
- `<name>.def`: the instruction that produced that register's value, as
  `<pc>:<word>`. Plain moves are followed. A reserved COP1 encoding that
  names the register as `fd` ends the search, because the guest's handler may
  have emulated it, and nothing is printed. For a delay
  slot it can be the linking branch or jump before it.
- `<name>.mem`: when that instruction is a load whose base register still
  holds the same value, each word it took a wanted byte from, as
  `<physical>:<word now>:<last write>`. The address translates as it did for
  the faulting instruction, not for the handler.
- `<name>.lo.def`, `<name>.hi.def` and their `.mem`: the same for each half of
  a double, when two instructions wrote the halves.
- `<name>.at`: up to four words of the `FN64_EXC_RAM_WATCH` ranges that hold
  the GPR's low 32 bits now, as `<physical>:<last write>`, then `+<n>` for the
  rest. Values within 64 KiB of zero are not looked for. This is how an
  argument that a caller loaded can still be traced; an equal word is a
  candidate, not proof.
- `word.by`: the last write to `word` itself, for a fault in overwritten code.
- `field`: VI interrupts taken since the session started. It can differ by a
  field or two from the field index of `run.json`, which counts pumps.
- `ra`, `sp`, `a0` to `a3`: 64 bits each. `gpr` is the low 32 bits of all 32.
- `code`: 16 words before the faulting instruction and 8 from it, as
  `<first pc>:<word>,...`. `caller`: 16 words before `ra` and 2 from it. A
  word that cannot be read prints `--------`.
- `xfer`: the last 16 `jr`/`jalr`, oldest first, as `<from>><to>[/<link>]`.

A last write prints as `<writer>[@<store pc>]/field=<n>/thread=<n>`, `never`
when nothing wrote the word since the watch was armed (the boot image is
loaded before that), or `unwatched` when no watch covers it. The search for
`def` ends after 16 words or at the first branch, jump or delay slot, so a
missing `def` means the value came from further away, not that it was never
set. A jump into the middle of that straight line is not detected, and FR is
taken to be the same throughout.

`word` and the two windows are read from memory when the exception is entered.
If something rewrote a word after it was fetched, it is not the word that ran.

The armed census keeps `exception_forensics.first_fault` across later faults.
It excludes lazy coprocessor activation and syscalls. PC, memory word, EPC,
BD, ExcCode and FCSR on both sides of the instruction accompany the first
ERET target or reentry. Stage D marks a still-open handler at panic, cutoff
or exit. A return target alone cannot establish that the original thread
resumed. These diagnostics are outside the saved guest state.

Four more switches are off unless set. The first three extend the same
section and the fourth writes files of its own. They only read guest state: no exit, cycle
count, device state or evidence record changes. A watch sends every guest store
of the process down a slower path until the last thread that watches stops.

A save state can be written while one of the four is on, but loading one is
refused with a message that names them. Their fields, last writers and recent
history belong to one timeline. Run without the switches to load.

- `FN64_EXC_RAM_WATCH=<start>..<end>[,<start>..<end>]` records every write that
  overlaps those physical ranges as `ram_writes`. Bounds are hex, word-aligned
  and end-exclusive, for example `0x1000..0x1200`; `0x0..0x800000` watches all
  of an 8 MiB RDRAM. A bad value panics at boot. `first` holds the first 256
  writes with `writer`, `physical`, `len`, `first_bytes`, `field`, `thread`,
  `guest_exceptions_before` (the synchronous exceptions entered by then) and,
  for a CPU store, `pc`; the address and length are the writer's own, not cut
  to the range. A write that overlaps several ranges is one event, and `SWL`,
  `SWR`, `SDL` and `SDR` name only the bytes they store. `last_by_word` names the last writer of each written word, and
  is `null` when the ranges cover more than 4 KiB in total: then only the
  samples above report last writes. `writer` is one of:
  - `cpu_store`: a guest store, or with `host_helper` an fn64 host shim using
    the guest accessors.
  - `pi_dma`, `si_dma`, `sp_dma`: a DMA the CPU started.
  - `rsp_writeback`: a DMA the microcode started, or a high-level task's
    output.
  - `rdp_write`: the renderer. The range is the bytes that changed, so a
    colour write that leaves a word as it was is not seen.
  - `host_abi`, `bootstrap`: an fn64 shim's own write, and the boot image.
  - `undeclared`: a change no writer above covered. It is found by comparing
    memory, so its field is the one in which it was found. Ranges of up to 4
    KiB are compared at every watched write and exception, larger ones at each
    VI interrupt, sampled exception and renderer or RSP commit.

  A large range slows the run and costs about 20 bytes of host memory per
  watched byte. Use it for diagnostic replays only.
- `FN64_EXC_VECTOR_WATCH=1` records writes that overlap physical
  `0..0x200`, where the exception vectors are. `first` holds the first 16
  (a value above 1 sets the count), with the same fields as `ram_writes`.
  libultra's own install is 16 word stores and can fill `first`, so
  `last_by_word` also names the last writer of each of the 16 vector words,
  including `00000184`, at any point in the run. A CPU store has its `pc`; in
  the AOT lane a store in a delay slot has `delay_slot_before`, the PC the
  branch continued at, instead.
- `FN64_EXC_STORM_CUTOFF=1` flags a storm once the same exception (code, EPC
  and vector) repeats more than 100,000 times in a row without progress; a
  value above 1 sets the count. No progress means either that both faults hit
  inside a handler within 1 ms of guest time, or that the general registers
  match apart from `$k0` and `$k1`. Outside a handler, system calls, breaks,
  traps and coprocessor-unusable faults never count. `fn64-stage-d` and
  `fn64-k10-probe` then end the run and write their records:
  `stopped_by: "exception_storm"` in `run.json`, `outcome: "exception_storm"`
  in the K10 record, and `storm.tag` in the census. `fn64-corpus-reel` does
  not stop. A storm that alternates between two sites is not caught.
- `FN64_EXC_SNAPSHOTS=<folder>` writes what the whole machine was doing, in
  one `<n>-<kind>.json` per snapshot. The folder must exist, be empty, be
  readable by its owner alone and be outside every git checkout, because the
  files hold guest data. Otherwise a warning names the reason, no snapshot is
  taken and the run goes on. The folder is resolved once, at boot, and an
  existing file or link in it is never written. On systems other than Unix the
  folder cannot be checked, so this switch is always off, with that warning.
  A snapshot is taken at:
  - each `exc.sample` (`<kind>` is the exception's name), up to 32. This one
    needs the census armed.
  - `stall`: 60 fields in a row in which no RSP task, SI transfer or AI buffer
    started, after at least one had. This is the sample of a hang that raises
    no exception. Up to 8.
  - `end`: when the host ends the run. A run that panics has none.

  Times are master cycles, as the device model counts them; a time inside a
  guest slice is that of the slice's start. The fields are:
  - `cpu`: PC, Status, Cause, EPC, `sp` and `ra` the last time the dispatcher
    stood between guest slices. `pcs_last_field`: the 16 PCs it stood at most
    in the last whole field, with counts, which shows a busy wait.
  - `devices`, `scheduled`: MI, PI, SI, AI, SP, DPC and VI registers, and the
    device events still due.
  - `threads`: each guest thread resumed so far, up to 64, with its saved PC,
    `sp` and `ra`, state (1 stopped, 2 runnable, 4 running, 8 waiting), and
    for a waiting one, `wait`: which message queue, to send or to receive, and
    its counts. `wait` is `"unknown"` when the queue's fields do not agree with
    exactly one of the two.
  - `running`: the thread that runs, `null` when that is not known (see
    below). `last_confirmed` is the last one that was known to.
  - `switches`: the last 32 thread switches, oldest first. `from` is `null`
    when it was not known who ran before. `switches_at_last_activity` is that
    list as it was 16 switches after the last RSP, SI or AI start, so it shows
    both sides of a stop. It is empty when fewer switches followed.
  - `operations`: the last 32 of each of PI, SI, AI, SP DMA and RCP tasks,
    with `start` (when the device took it), `bytes` (when a DMA's data landed)
    and `end` (when the device stopped being busy). A time that has not come
    or was not seen is `null`. `bytes` can be before `start`: a PI transfer
    that waits for another one is copied when the guest asks for it.
    `interrupts`: the last 64 MI edges but VI's.
  - `cut`: how much the lists above leave out. At most 4,096 different PCs are
    counted in a field, and 64 events and 64 threads are listed.

  The first snapshot of each kind also saves `<n>-<kind>.rdram`, all of RDRAM
  as the host stores it (each word in host byte order, like
  `FN64_RDRAM_DUMP_AT_STEP`), and `<n>-<kind>.writers.tsv`, the last writer of
  every word of `FN64_EXC_RAM_WATCH` that was written. `seq` orders all watched
  writes of the run. A line joins neighbouring words with the same writer, PC,
  field and thread, and gives the lowest and highest `seq` among them, not the
  order inside the line.

  A guest kernel's threads are known by the store with which libultra marks a
  thread running before it restores it, and only when the ERET that follows
  resumes the PC and `sp` which that thread object holds. That store must be
  inside `FN64_EXC_RAM_WATCH`. `unnamed_returns` counts the other ERETs, such
  as a TLB refill's. After one of those `running` is `null` until the next
  dispatch that is recognized, because a switch the watch cannot see looks the
  same as a return to the same thread. Under the host kernel, `switches` names
  host thread ids (`host_from`, `host_to`) and `threads` stays empty.

`counter_read` counts guest reads of registers hardware advances on its own,
listed in `FREE_RUNNING_COUNTERS` with their sources: DPC_CLOCK (SGI RSP
Programmer's Guide `$c12`; whether it runs while the RDP idles is
[HARDWARE-AMBIGUITY.md](HARDWARE-AMBIGUITY.md#4-dpc-counter-rates-clock-bufbusy-pipebusy-tmem)) and VI_CURRENT (the public
VI manual's V_CURRENT). Each read is tagged against the previous read of the
same register: `advanced` when the value differs, `stale` when it is the same
although device time moved, and `hit` for a first read or one at the same
device time. A register a ROM reads only `stale` after its first read is
frozen where hardware would have moved it. VI_CURRENT reads 0 until the VI
is configured, by design, so its stale reads before then are expected. The
previous reads are kept in `fn64-diag`, so the device model's state and its
digests do not change. The nightly report ranks these as "Frozen
registers" (`docs/CORPUS-LEDGER.md#nightly`).

Each render mode is tagged by its own draw's plan: `admitted` when the raw-DPC
planner accepted it, `refused` when that draw's plan returned the error that
stopped the decode. Admission is a planning verdict, not a fidelity claim.
The planner admits some known approximations (noise endpoints and ordered
RGB-dither pass-throughs in `targets/fragment/stages.rs`) without naming
them. A failure after admission (GPU execution, publication) appears as a
`refusal` id and tags no mode.

## Probes

- `fn64-k10-probe --diag-census <path>` (`tools/k10-probe`, built with
  `scripts/probe-at-main.sh`): writes the census at exit and from its panic
  hook. Its `--field-trace` is the evidence for behavior neutrality.
  For boot-stall triage it also takes `--thread-pcs` and `--device-trace`.
  `--thread-pcs` prints, per executor thread id, the entry PC of the last
  dispatch turn and the last host call: the target and continuation PC
  supplied at the resolved host-call boundary, plus the C shim name when it went
  through `call_c` (`fn64_abi::recompiled` spin telemetry, `ThreadPcSample`).
  A turn is one dispatch recording site; a unified slice can hold several.
  `--device-trace` keeps the device-fabric trace so the run ends with its last
  12 non-VI device events.
- `tools/corpus-reel`: `fn64-corpus-reel --diag-census` writes `diag-census.json`
  beside `capture.json` from the panic hook's elected crash owner, or at exit
  after the render worker is joined.
  A failed census write is reported on stderr and never replaces the capture
  or its outcome. `full.py --diag-census` folds it into each `record.json` as
  `census` with a `census_status` (`collected`, `missing` or `corrupt: …`).
  A census sweep writes to its own `-census` output directory, so resume and
  crash signatures never mix census and plain records.
- `fn64-stage-d --diag-census` (`tools/stage-d`) writes the same record at
  exit, after the render worker is joined, or from its panic hook.
  `stage_d.py run` passes it on every driven run.

## Ranking

A sweep records one census per ROM. The ranker (out-of-tree, with the sweep
driver, beside the corpus audit outputs) gives each id its ROM count and
the furthest stage those ROMs reach (C: a non-uniform presented frame; B: live
VI; A: strict AOT gate; else none). Ids of kind `refusal`, `unmodeled`,
`never_written` and refused render modes form the work queue; render features
and OS calls are context. Strict AOT gate failures join the queue as
`refusal` ids named by their gate bucket. ROMs appear only as 12-character
sha256 prefixes. `snapshot_json` carries no execution-path label; the ranker
adds it to every output it writes.

## Nonclaims

- `fn64-k10-probe` (`run()`) runs the dynamic-mapped runtime with the static
  entry withheld; the AOT driver built by `build-aot-gate.sh --k10`
  (`run_generated()`) takes the same flags and writes the same census from
  generated code. The census JSON has no path label: the run's `--record`
  `path` field (`dynamic` or `aot`) says which, and the ranker copies it to
  every output it writes.
- Uninitialized RDRAM reads are not counted: that needs a shadow bitmap on
  every guest load.
- TMEM reads made by GPU shaders are not counted; only CPU-side reads are.
- `counter_read` sees reads through `pi::read_raw_mmio_word`, including host
  shims that read a counter for the guest. Code that reads the legacy sparse
  MMIO mirror in RDRAM (`sync_live_ai_dpc_mmio_into_rdram`) is not seen, and a
  register advancing at the wrong rate reads `advanced`.
- `os_call` sees only libultra entry points bound to host shims. Library code
  that runs as recompiled guest code has no identity to count.
- A stream decoded once for planning and once exactly counts its draws twice.
  The census ranks by ROM, not by count.
