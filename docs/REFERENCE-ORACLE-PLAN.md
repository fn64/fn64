# Reference oracle plan: one runner, one divergence driver

**Nothing here has been executed.** This is a design for the CoS to schedule.
It covers three gaps from the December 2026 triage waves: no unattended
reference runner, first divergences found by hand, and a timing oracle whose
parts exist but that nothing runs end to end.

## What exists

- **mupen64plus-core debugger build** (`tools/mupen-trace/`). Headless and
  scriptable, but single-stepped on the interpreter. Its clock is that core's
  own model. `FN64_WATCH_WORD` watches one word, and `mupen_devtrace.c` writes
  device events.
- **ares** (ISC). More accurate, but its GDB stub
  (`tools/mupen-trace/ares_gdb_trace.py`) needs a desktop session, External
  volume access and, without PIF firmware, `Boot/Fast=true` (HLE boot). The
  stub has no CP0 registers, so Count must be read through guest code.
- **fn64** side: `FN64_WATCH_WRITE` watches one address, with a backtrace.
  The device trace (`FN64_DEVICE_TIMING_TRACE`) exists only in the fn64
  shell, not in k10-probe.
- **Comparators:** `fn64-discover gate-timing-diff` compares device-event
  order and cycle bands. `fn64-diff` compares register checkpoints but has
  no feeder, and savestate transplant is a wall (docs/PARITY-METHOD.md).

## Design

**1. One probe request, two executors.** A JSON request names the ROM, a
stop condition (retired steps, a PC hit count, or seconds) and the probes:

- watched words: an address list;
- PC breakpoints that read registers;
- anchor snapshots: hashes of 64 KiB RDRAM blocks at the k-th hit of an
  anchor PC;
- the device trace, on or off.

`k10-probe --probe-request` runs it in fn64. `tools/reference-runner` runs it
on a reference backend: mupen by default, ares when asked. Both write the
same JSONL. Each record carries the producer's identity (core, build, mode,
HLE or full boot) and the ROM's 12-character prefix, never ROM bytes. On
ares, Count is read through a three-word `mfc0 v0, $9; jr ra; nop` stub
written over GDB `M` into memory the guest is not using. Choosing that memory
safely is an open risk.

**2. Divergence driver (`ref-diff`).** It runs both executors on one request
and aligns records by guest events, never by instruction position:

- a watched word by the ordinal of its writes;
- a breakpoint by its hit ordinal;
- an anchor snapshot by its k.

It reports the first disagreement, with both sides' context: fn64's
executor step, field and thread PC, and the reference's retired count.
Automatic mode starts from anchor snapshots: find the first k where a block
differs, watch that block's words from snapshot k − 1, then report the first
write that differs. Device traces go to `gate-timing-diff` unchanged.

**3. Timing oracle.** This is the same request with the device trace on: k10-probe
emits the trace (new), mupen emits it with `mupen_devtrace.c`, and
`gate-timing-diff` compares them. Single-stepped reference cycles are model
cycles: report order first and bands second, per the oracle's own design.

## Second-0 device-answer diff for 4721c09d2f5e

This game faults in second 0 on a null queue head, before any pad input, so
the first wrong device answer is the prime suspect. Two questions: does the
first SI read return the same 64 PIF RAM bytes, and does the guest write the
same device registers in the same order?

**Verdict: the ingest path supports neither today.** `fn64-timing-trace` v3
holds DMA start and complete, MI raise and ack, and VI retrace. It has no
payload bytes and no register writes, and neither k10-probe nor stage-d writes
that format. Part A below needs no new code and no ingest. Part B needs the
three additions listed there.

`$MUPEN` is `mupen_trace <core.dylib> <rom.z64> <rsp.dylib> <new out.jsonl>
<steps> <trace id> <new boot-context.json>`; build the core with
`tools/mupen-trace/build-core.sh`. Keep every output outside git. Do not set
`FN64_INPUT_PLUGIN` for the first pass; if the PIF bytes show no controller,
repeat with one neutral pad on the ports the fn64 run connects. Start with
100,000 steps to learn the step rate and to run `classify-trace.py`: a trace
stuck in a small loop is an instrument limit (`tools/mupen-trace/README.md`),
not a result.

**A. PIF RAM after the first SI read.** An SI read copies PIF RAM to RDRAM, so
the RDRAM copy is compared.

1. Reference, `FN64_CAPTURE_ONLY=1 FN64_WATCH_WORD=0xA4800000`: stderr lists
   each SI_DRAM_ADDR change with the pause PC and the retired count `r`. Then
   run it with `0xA4800018` (SI_STATUS), whose changes mark busy and done.
   Take the address `D` (physical, 64 bytes long) and the retired count `c`
   at which each busy period ends. A guest usually sends a command block and
   then reads the answer, so the first read is normally the second period.
   Confirm it with `0xA000003C+D`: a read changes RDRAM at `D`, a write does
   not.
2. Reference, without `FN64_CAPTURE_ONLY`, for `c` + 20,000 steps: in the
   executed-PC stream, pick the first PC after record `c` that never occurs
   before it. Call it `P`. A PC seen earlier would capture too soon.
3. Reference, with `FN64_CAPTURE_ONLY=1 FN64_STOP_AFTER_IMAGE=1` and
   `FN64_EXECUTABLE_IMAGE=<new file>`, `_PC=P`, `_START=0xA0000000+D`,
   `_WORDS=16`, `_ID=si-read-1`: the file's `words` are the 16 answer words.
4. fn64, one stage-d run of the ROM for 60 fields with `--diag-census` and
   `FN64_EXC_RAM_WATCH=D..D+0x40`. In `exception_forensics.ram_writes`,
   `first` must hold a `si_dma` write of 64 bytes at `D`. `last_by_word`
   gives each word and who last wrote it. The 16 words are the answer only
   if every row says `si_dma` with that write's `seq`. If a later write
   replaced some, dump RDRAM instead (`FN64_RDRAM_DUMP_AT_STEP`), at a step
   between the two writes.
5. Compare the 16 words. Read a difference by PIF command block: the status
   bits of each channel's receive byte, then the data bytes, then the last
   byte (the PIF control byte). No `si_dma` write at `D` is itself the first
   divergence: the two sides asked for different things.

Repeat steps 1 and 4 once each. If the reference's own values change between
runs, stop: the comparison has no fixed side.

**B. Ordered device register writes.** Today only a proxy exists: one
reference run per register with `FN64_WATCH_WORD`, merged by retired count. It
misses a rewrite of the same value and every write-only register, so it can
show a difference but cannot show that there is none. The real answer needs:

1. `mupen_devtrace.c`: at each pause, decode the instruction about to run and,
   for a branch, its delay slot. When a store's address, computed from the
   public GPR image, is an RCP, PI or SI register or PIF RAM, emit it. A
   branch-likely that is not taken discards its delay slot, and a linking jump
   changes `ra` before its delay slot runs; both must be handled.
2. fn64: emit one record per call of `pi::write_raw_mmio_word_at`, the raw
   MMIO write seam, and give stage-d a way to write the device trace.
3. `fn64-timing-trace` v4: a `register_write` record with physical address,
   value and sequence number, no timing claim, and the PC when the producer
   knows it. `gate-timing-diff` then compares the ordered `(address, value)`
   list per device first, and the merged list second, because an interrupt
   may land one instruction apart without either side being wrong.

Limit both sides to the fields before the fault. The first differing record
names the device to look at; it does not say which side is right. Settle that
from the hardware documents, not from the reference.

## Clean room

Black-box use only: mupen through its public debugger API, never its source.
ares may be read (ISC). Angrylion stays excluded. Outputs live under
`~/.local/state/pm/fn64-corpus-audit/`.

## Build order

1. k10-probe: probe-request JSONL for watches, breakpoints and anchors, plus
   the device trace (Rust, medium).
2. Reference runner with the mupen backend, extending `mupen_trace.c` to
   read requests (C and Python, medium).
3. `ref-diff`, manual mode, then anchor bisection (Python, small).
4. ares backend on `ares_gdb_trace.py` (Python, small; needs a desktop
   session).

## Acceptance

At commits before the fixes, the driver must name these on its own:

- 9ec37fba6890: the first write to the checksum word 0x8003f760 that differs
  (fixed by f24861a4b);
- c12c0f6579d9: the first DPC sample word that differs (#415).

The same request must give a byte-identical report in 10 runs.

## Nonclaims

The plan makes no instruction-exact comparison. A reference clock is a model
unless it comes from a hardware capture. An ares run needs a person to start
a desktop session.
