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
