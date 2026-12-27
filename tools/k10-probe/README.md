# k10-probe

Headless boot of one ROM, stepped in virtual time, for corpus
measurement: speed, per-field differential traces, and stall diagnostics. It
boots through the same `fn64-session` headless boot as the corpus reel and the
Stage D probe. The CLI withholds the static entry for the dynamic control.
The generated resident driver uses `fn64_k10_probe::run_generated` with the
same pump and a ROM-bound bank. See [FAST-LOOP](../../docs/FAST-LOOP.md#comparing-resident-aot-and-dynamic-fields)
for the build and comparison commands.

The shared boot code selects the console TV standard from the normalized
cartridge destination at `0x3e` using the release gate's N64brew ROM Header
table. The entry context, `$s4`, `osTvType` and device clocks use that
standard. Boot also passes it to `RenderConfig::for_tv` with the existing
320×240 dimensions. Region-free destinations (zero and `A`) retain NTSC.
Unclassified headers, including beta code `7`, keep NTSC with a warning.
Release evidence still rejects unknown codes. Both kernel modes and both
execution paths log the selected standard. The optional `--pace-60hz` and
the 16.7 ms performance warning remain fixed host benchmarks. Stage A
discovery capture retains its separate NTSC initial-state contract.

Records identify `path` and `profile`. A completed AOT run must charge
generated instructions. Dynamic execution can still cover other destinations.
`fields_per_second` uses observed VI interrupts during the pump loop.
With tracing, `frame_hashes` records the last delivered RGBA hash per pump.
A null entry means no ready delivery, even if the trace retains a prior hash.

Nothing here names a title or holds a ROM. Write outputs outside git (for corpus
work, `~/.local/state/pm/fn64-corpus-audit/`, dirs 0700, files 0600).

## Get a binary

    bin=$(scripts/probe-at-main.sh)                 # origin/main, fetched first
    bin=$(scripts/probe-at-main.sh --ref my-branch) # any commit-ish in this clone

`probe-at-main.sh` builds from a fresh `git archive` export of exactly that commit,
holding one build slot, and caches one binary per commit under
`<git-common-dir>/fn64-tool-cache/`. Every run line and record then names the
commit it measured. Use it instead of a private copy of this crate: copies drift
from main (one out-of-tree copy kept a hand-written IPL3 table after main
replaced it). `--tool corpus-reel` and `--tool stage-d` build those tools the
same way.

Or build and run in one step, holding one `run` slot (on Studio the run pool
caps heavy non-cargo processes and admits them only under a load limit):

    scripts/probe-at-main.sh --holder <lane> -- --rom ROM --fields 300 --record run.json

Everything after `--` goes to the probe and the exit status is the probe's.
Off Studio, `FN64_BUILD_SLOT=off` skips both pools.

## Flags

    --rom PATH            required
    --fields N            VI fields to pump (default 600)
    --timeout-secs S      wall-clock cap (default 120)
    --pace-60hz           sleep to real time between fields
    --press-a-at FIELD    hold START+A for 10 fields at FIELD and FIELD+60
    --save-type sram|eeprom4k|eeprom16k|flash   (default: static boot-bank inference: Flash, 4K/16K EEPROM, SRAM, or None)
    --sample-wait-pc      execution-destination history and spin telemetry
    --only-guest-kernel   exit without running when the boot is HostKernel (only with --host-kernel)
    --diag-entry-count TICKS  override entry CP0 Count (default IPL3 estimate,
                          zero for unmeasured builds, see
                          docs/HARDWARE-AMBIGUITY.md#3-cp0-count-at-game-entry)
    --diag-ipl3-stage2    diagnostic: report the installed IPL3 build's stage 2 in low RDRAM, the osCicId
                          it stores and its SP DMEM/IMEM exit state
                          (docs/HARDWARE-AMBIGUITY.md#14-low-rdram-left-by-ipl3)
    --exact-cache         the CPU caches hold their own bytes, as on hardware, and every word is stepped
                          on the issue clock (docs/HARDWARE-AMBIGUITY.md, entry 58). Slow, and for
                          checks only: play has no such mode. Refuses --host-kernel and compiled code
    --host-kernel         diagnostic: HostKernel when discovery binds a whole kernel core. The
                          default is GuestKernel, which drops every boot binding and the
                          dynamic recognizer
    --device-trace        retain device events for the stall census tail (memory grows with run length)
    --thread-pcs          spin telemetry only: census.thread_pc lines (last dispatch PC, last host call) on every run
    --no-dynamic-telemetry  time the lane as a player runs it: skip per-block
                          execution counts; dyn_units and dyn_activations print none
    --diag-census PATH    arm fn64-diag and write its census JSON (docs/UNMODELED-CENSUS.md)
    --field-trace PATH    one row per pump (below)
    --cpu-trace           with --field-trace: eight more columns of CPU state (below)
    --debug-text PATH     attach a debug port to the cartridge bus and write the text the ROM
                          prints there (without it no debug port exists, as in the app)
    --stop-after-text STRING  with --debug-text: end the run once the ROM has printed STRING
    --record PATH         JSON run record, schema fn64.k10-probe.run.v1
    --turn-cases LIMIT[,CALLS[,nolater]]
                          only with the feature `turn-check`: compare up to LIMIT turns with the
                          dynamic lane (below)
    --turn-list PATH      with --turn-cases: every case, entry and instruction form
    --turn-save N=FOLDER  with --turn-cases: the state in front of case N, with all of RDRAM

Environment: `FN64_NO_AUDIO` (no host audio device), plus the runtime's own
knobs (`FN64_MPROTECT_BARRIER`, `FN64_ABSENT_N64DD`, `FN64_DISPATCH_CENSUS`,
`FN64_EXECUTOR_YIELD_CENSUS`, ... in `docs/RUNTIME-KNOBS.md`).

## Comparing native turns

`scripts/build-aot-gate.sh --k10 --turn-check` builds the probe with taps on every turn
of either lane. `build-aot-probe --turn-check` then builds a program whose banks run
through them. A run needs `FN64_DISPATCH_CENSUS=1`. It is void (exit 101, record, trace
and list empty) if the runtime counted a turn that no tap saw.

`--turn-cases` compares native turns while the game runs. The native turn is the one the
game takes. A worker thread runs the dynamic lane from a copy of the state in front of
it, with the device values that the native turn got, and compares registers, all of RDRAM,
stores, devices, exit, count and time. Turns are chosen by the course of the game and a
fixed seed, so each run takes the same ones: rare instruction forms, the first CALLS calls
of each entry, calls after a new exit, and one later call in each doubling interval. In a
program without native code the dynamic turns are the cases, which checks the check.

| Exit | Means |
| --- | --- |
| 0 | no turn differs, or only as `Known` lists |
| 3 | a turn differs: `[turn-check] FOUND` names what |
| 4 | more than 1% of the cases were skipped, or a form every time |
| 101 | void |

Not compared: turns in mapped code, in code outside RDRAM or outside kernel mode, turns
in which another writer than the CPU stored into RDRAM, requests that a turn leaves
open, and iterations that the dispatcher retires in batches. All but the last two are
counted as skips. A turn that native code refuses or has no code for counts as `refused`
or `declined`, if the reason holds and nothing changed.

## Output

- `[fn64-k10-probe] fn64_sha=… dirty=… cart=… fields=…` at start, a
  `[fn64-shell] heartbeat: vi_field #N …` line every 60 fields, and a final
  `done:` line. Sweeps parse `done:` by key; its existing keys keep their
  order, and new keys (`fn64_sha= dirty= unsupported_presents= outcome=
  kernel_authority= pump_thread_cpu_ms_per_field=`) are appended. A binary
  built without either stamping script reports `fn64_sha=unstamped dirty=unknown`.
  `kernel_authority` is `host` or `guest` as booted. `pump_thread_cpu_ms_per_field`
  is CPU time of the pump thread (guest code and device stepping, not the
  `fn64-rdp` render worker) over the pump loop, divided by pumped fields;
  `none` off Unix or with zero fields.
- `--field-trace` rows, written after the post-VI drain and unbuffered (rows
  before a crash survive it):
  `pump= field= vi= sim= pi= si= ai= sp= gfx= aud= presents= present_hash= rdram=`.
  `field` advances by `max(1, vi delta)` per pump, so `vi` is the continuity
  check. `rdram` is FNV-1a over all of RDRAM. Two runs of one commit match row
  for row; a diff between commits is a behavior change.
- With both `--field-trace` and `--record`, `dynamic_readmissions` gives one
  object per trace row. Each counts rejected dynamic L1 candidates for the
  same physical entry. The category describes why the old block ended.
  For example, changing its first word can increment `static_entry` even
  when the static stop is unchanged. Rejections count even if decoding
  fails. Cold slots and address collisions are excluded. These counters stay
  out of the trace so cache activity cannot cause a guest-state diff.
- `--cpu-trace` appends eight digests to every row. They cover the registers a save
  state stores, as each parked guest thread holds them where the row is written, and
  change nothing else in the row or the run:

  | Column | Holds |
  |---|---|
  | `cpu_flow` | thread, how and where it goes on, instructions run so far |
  | `cpu_gpr` | GPRs, HI, LO, LLbit |
  | `cpu_fpu` | physical FPRs, FCSR, FPU condition |
  | `cpu_exc` | Status, Cause, EPC, ErrorEPC, BadVAddr, Context, XContext, and an exception or a host stop that is still to come |
  | `cpu_sys` | the other COP0 registers, the TLB, the OS interrupt mask |
  | `cpu_random` | the phase CP0 Random is read from |
  | `cpu_irq` | live Count and its phase, Compare, a pending timer interrupt, MI pending and mask |
  | `cpu_icache` | the instruction-cache tags |

  A thread's own Count, Compare, Cause.IP2 and Cause.IP7 are copies from the start of
  its last slice. Only `cpu_irq`, which reads the live ones, covers them.
  Bank numbers, how the dispatcher finds the next block, the reasons for faults about
  generated code, a prepared continuation and the last slice's length are left out, because
  they name the build and not the machine. `src/cpu_trace.rs` gives the reason for each.

  The flag refuses a HostKernel boot, where a thread can stop with its registers
  unpublished. `scripts/compare-aot-fields.py --cpu-trace` compares both sides with
  these columns and lists the first differing pump of each. It accepts only GuestKernel
  records of builds stamped `dirty=false`.
- `--debug-text` holds the ROM's own text byte for byte, written as it is printed, so a
  run that panics keeps what came before. `scripts/hardware-suite.py` reads the hardware
  test ROM's results from it.
- `--record` JSON: `outcome` is `completed`, `timed_out` (the deadline cut a
  pump short or fewer fields ran than requested; a cut pump is never counted
  or traced), `exception_storm` (only with `FN64_EXC_STORM_CUTOFF`,
  `docs/UNMODELED-CENSUS.md#exception-forensics`), `text_stop` (the ROM printed the
  `--stop-after-text` string) or `skipped_host_kernel`. `rom_sha256` is the byte-order-normalized
  ROM the run booted, matching the reel and Stage D; `file_sha256` is the file
  as given. Both come from one read, and the probe panics if boot saw different
  bytes. `kernel_authority`, `pump_thread_cpu_secs` and
  `pump_thread_cpu_ms_per_field` match the `done:` keys (null where `done:`
  prints `none`). `unsupported_presents` counts unsupported post-VI deliveries the probe
  observed; the presenter holds one pending delivery, so one overwritten
  between pumps is not seen. Once the ROM opens and every output path
  (`--record`, `--field-trace`, `--diag-census`, `--debug-text`) is validated (refused if one
  names the ROM or another output), each is truncated before boot, so a skipped or crashed run never leaves an earlier
  run's files behind; a run refused earlier leaves them untouched.
- A panic prints one stderr line before the usual `panicked at` (exit status
  unchanged):
  `[fn64-k10-probe] panic_counters: vi_fields= vi_irqs= blank= unique_presents= gfx_tasks= audio_tasks= first_gfx_field= first_nonuniform_field=`
  with the `done:` counters as of the last pumped field (the start values --
  zero counts, `blank=true`, `-1` first fields -- if it panics before the
  first field completes, so `vi_irqs=0` alone does not mean boot never
  finished). The counters are read as one consistent snapshot; if the
  pump thread is mid-update for too long the line is
  `panic_counters: unavailable (counters mid-update)` instead. `run()` and
  `run_generated()` install this process-wide panic hook once. With
  `--diag-census` the same hook counts the panic as a `refusal` and rewrites
  the census file before the usual message.
- Runs that stall (fewer than 60 fields, no VI, or a uniform last frame) also
  print a `diag:` line and `census.*` lines for threads, queues and devices.
  The device tail needs `--device-trace`; without it the line says retention
  is off. `--diag-census` prints these lines on every run, not only stalls,
  and prints
  `census.rsp_starts: shim_gfx= shim_audio= shim_other= raw_gfx= raw_audio= raw_other=`
  before `done:`. `--thread-pcs` prints one `census.thread_pc:` line on every
  run for each thread identity spin telemetry sampled: a thread that never
  ran has none, and `id=None` is a turn outside any guest thread. The census
  file is written through the handle claimed at startup, after the render
  worker is joined, and from the panic hook under the same lock, so a
  successful write leaves one complete snapshot; a failed hook write is
  reported on stderr.

`Cargo.lock` starts as a copy of the workspace lock so versions match; the crate
is its own workspace to keep `dynamic-mapped-runtime` out of root feature
unification. `src/lib.rs` holds the probe as `fn64_k10_probe::run()` so other
drivers can reuse the pump.
