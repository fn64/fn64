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
| `unmodeled` | `fn64-abi` `pi/timing.rs` raw-access fallbacks, unpopulated VI origins, and SP DMA past installed RDRAM and XBUS DPC ranges longer than DMEM (`dispatch_lle.rs`) to a default, open bus, a discard or an empty fetch | `read.rdram_unpopulated_zero:<1 MiB region>`, `read.vi_unpopulated_zero:<1 MiB region>`, `write.rdram_unpopulated_drop:<1 MiB region>`, `read.rsp_dma_unpopulated_zero:<1 MiB region>`, `write.rsp_dma_unpopulated_drop:<1 MiB region>`, `write.xbus_dpc_end_past_dmem_fetches_nothing`, `read.pi_open_bus.*`, `write.pi_dom1_discard` (absent Address 3 only since cartridge write readback), `write.pi_dom2_addr2_discard`, `*.absent_n64dd` |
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
  others. A GPR prints 64 bits. An FPR prints `slot` (the physical 64-bit
  register), `s` (its low word) and `d` (the double the current FR selects:
  with FR=0, the even/odd pair).

`word` is read from memory when the exception is entered. If something rewrote
it after it was fetched, it is not the word that ran.

Two more switches write an `exception_forensics` section in the same JSON.
Both are off unless set, and the section is then absent:

- `FN64_EXC_VECTOR_WATCH=1` records writes that start in physical
  `0..0x200`, where the exception vectors are. `first` holds the first 16
  (a value above 1 sets the count), with writer, address, length, first four
  bytes, thread, and `guest_exceptions_before`, the number of synchronous
  exceptions entered by then. libultra's own install is 16 word stores and can fill `first`, so
  `last_by_word` also names the last writer of each of the 16 vector words,
  including `00000184`, at any point in the run. A CPU store has its `pc`; in
  the AOT lane a store in a delay slot has `delay_slot_before`, the PC the
  branch continued at, instead. `undeclared` is a change that no declared
  writer covered, found at the next exception or declared write.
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
