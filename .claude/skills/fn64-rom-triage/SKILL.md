---
name: fn64-rom-triage
description: Take a stuck or failing corpus ROM from its ledger or Stage D verdict to a root cause and an owner. Use when a ROM refuses, traps, stalls, runs at the wrong rate, or fails in only one harness, and before you write a probe, a trace or a fix of your own.
---

# fn64 ROM triage

Each lane in the December 2026 waves built this ladder again by hand. Climb it
in order: each rung costs less than the one after it. Stop when you can name
the failing invariant, the generic hardware or libultra rule it breaks, and the
owner. That is the deliverable. The fix is a separate card.

## Ground rules

- Build tools at a commit: `scripts/probe-at-main.sh [--ref R] --holder <lane>
  -- <probe args>` (one run slot; see tools/k10-probe/README.md). Every number
  carries its `fn64_sha=`.
- Outputs go under `~/.local/state/pm/fn64-corpus-audit/` (dirs 0700, files
  0600), never git. Name ROMs by 12-character sha256 prefix only: never a title
  or cart ID in a doc, commit or issue. `ledger.py rom` prints titles; don't
  paste its output.
- Clean room (docs/CLEAN-ROOM.md). ares is ISC: run it, and read its source if
  you need to. mupen64plus-core is GPL: drive it only through its public
  debugger API (tools/mupen-trace/README.md) and never read its code.
  Angrylion is excluded, citations included.
- Fixes model generic hardware or libultra behavior. `scripts/lint-per-rom.py`
  rejects ROM-keyed product code. If a rule only works for one ROM, you have
  not found the rule yet.
- Human-flagged frames: `python3 tools/corpus-reel/reel.py pins export --kind visual_bug --status open` writes a queue (ROMs by sha12, frame and crop paths) to `~/.local/state/pm/fn64-corpus-audit/reel/triage/`.
- No allowed source settles the value you need? Record your choice in
  docs/HARDWARE-AMBIGUITY.md in the same commit.

## 1. Classify

Look the ROM up before you run anything: `python3
tools/corpus-ledger/ledger.py rom <prefix>`, then `ledger.py sig '<text>'`.
The signature may already have an issue, an owner and a root cause. Other ROMs
with the same signature usually share one mechanism, so triage the shortest
repro.

| class | verdict shape | first question |
|---|---|---|
| refusal | raw-DPC plan or execute panic (`task_batch.rs`), `unsupported:` census id, MMIO unknown register, Stage A `refuse:` | Is the refusal right? Empty or scissored-away draws are valid 0-pixel work (AGENTS.md). |
| trap/fault | guest exception, non-architectural MemoryFault, FPE | What wrong value reached the faulting instruction, and what wrote it? |
| stall | `stall:<class> waits:<events>`, a `j .` spin, a Dead thread, rc 0 with a blank screen | Which thread should run, and what event is it waiting for that never came? |
| timing | boots, but at the wrong cadence; exits a wait early or late; `check-timing-invariants.py` fails | Which clock is wrong: Count, CPI, device time, or a counter that never moves? |
| harness | fails only in one of probe, reel or Stage D, or under one input schedule; `timeout:` | Does k10-probe with default flags reproduce it at the same commit? |

Expect to reclassify. A trap is often a timing or unmodeled-read bug two links
back:

- 9ec37fba6890: CPI undercharge, then a different guest branch, a zero
  checksum, a BSS clear over live loader globals, and a MemoryFault (#412).
- c12c0f6579d9: DPC_CLOCK frozen at 0, then a 0/0 FPE (#415).

## 2. Cheapest evidence first

Read each tool's doc for its flags. Don't guess them.

1. **Ledger** (above).
2. **Unmodeled census.** `fn64-k10-probe --diag-census PATH`
   (docs/UNMODELED-CENSUS.md). Read `refusal`, `unmodeled`,
   `guest_exception` (`exc.first` gives the EPC, BadVAddr and thread),
   `message` (did the queue a thread blocks on ever get a post?) and refused
   `render_mode` ids. Blind spot: a register the RCP model knows but never
   advances reads silently. The census counts only unknown registers. When a
   guest compares or divides by a counter or status read, check that fn64
   advances that register.
3. **Stall shape.** `--thread-pcs --device-trace --sample-wait-pc`
   (tools/k10-probe/README.md) give the last PC and host call per thread and
   the last 12 device events. For scheduling, see
   docs/EXECUTOR-YIELD-CENSUS.md and the "Which post woke the boot thread?"
   section of docs/FAST-LOOP.md.
4. **Kernel A/B.** Run the same binary again with `--host-kernel` (GuestKernel
   is the default).
   - Fails only under HostKernel: suspect a host shim or the host executor.
     In #411 the executor switched threads inside an interrupt-masked window.
   - Fails only under GuestKernel: guest libultra hit a device or clock model
     that the host shims had hidden. In #412, guest `osContInit` read raw
     Count before timer init; separately, a GuestKernel run exposed an RSP
     IMEM write-DMA that copied DMEM (e28509638).
   - Fails the same way under both: suspect the device or CPU model.
5. **Device traces.** `FN64_TRACE_PI_RAW=1` logs register-level PI starts,
   resets and completions, including transfers the guest starts directly.
   `FN64_TRACE_PI_DMA=1` logs shim requests. See docs/FAST-LOOP.md. They rule
   a dropped or aborted transfer in or out in one run.
6. **Memory.** `FN64_RDRAM_DUMP_AT_STEP=N` (with `FN64_RDRAM_DUMP_DIR`) lets
   you disassemble DMA-loaded code, which the ROM's static view lacks.
   `FN64_WATCH_WRITE=<addr>` (plus `FN64_WATCH_WRITE_BACKTRACE`) names the
   writer of a bad value.
7. **Commit A/B.** One commit's `--field-trace` rows match row for row, so a
   diff between two commits marks the first field that moved. Bisect with
   `probe-at-main.sh --ref`. Prove a cause with a counterfactual: revert the
   fix and the failure must come back.
8. **Rates.** Run `scripts/check-timing-invariants.py` on a census directory
   (docs/TIMING-FIDELITY.md). For device-event order and cycle bands against a
   reference, produce traces with `tools/mupen-trace/mupen_devtrace.c` and the
   fn64 shell's `FN64_DEVICE_TIMING_TRACE`, then compare them with
   `fn64-discover gate-timing-diff <fn64.jsonl> <reference.jsonl>`.
9. **Reference core** (next section).

`fn64-diff` is a pure comparator with no live feeder. Savestate transplant is
a wall, not a missing feature (crates/fn64-diff/src/lib.rs,
docs/PARITY-METHOD.md#differential-mechanisms). Don't plan around it.

## 3. Comparing against a reference core

Compare when the question is what the hardware does and no allowed document
answers it, or when fn64 and the guest disagree about a value with no in-tree
oracle: a clock, a counter, a checksum, an event order. Don't compare when a
documented rule settles the case, and don't compare instead of reading the
guest code.

- **mupen64plus-core debugger build** (tools/mupen-trace/, `build-core.sh`).
  It runs headless and scriptable, single-stepped on the interpreter.
  `mupen_trace.c` writes the boot context at entry, and
  `FN64_CPU_SNAPSHOT_PC` snapshots registers at a PC. `FN64_WATCH_WORD`
  prints each new value of one word, with its retired count. Watch the same
  address in fn64 with `FN64_WATCH_WRITE` and compare the value sequences.
  That located 9ec37fba6890: the reference wrote `0x91ac` where fn64 wrote
  0. Its clock is an emulator model: a Count read from it is not a hardware
  measurement (#413).
- **ares.** More accurate, but it has no headless mode. Its GDB stub needs a
  human to launch the GUI session (tools/ares/README.md, driver
  `tools/mupen-trace/ares_gdb_trace.py`). Ask the CoS for one. Use it to break
  ties. Known traps, as of 2026-12-15:
  - macOS must grant ares access to the External volume where the ROMs live.
    Without it, the launch stalls and no GDB client ever connects.
  - With no PIF firmware, use `Boot/Fast=true` and label every value HLE.
  - The stub sends extra stop replies. Drain them before each register read,
    or reads come back one packet late.
  - PCs are sign-extended to 64 bits.
  - `Z0` breakpoints at a game's entry PC never fired, with or without
    `ForceInterpreter`, and the stub has no CP0 registers.
  So no Count capture has worked on ares yet (#413).
- **Hardware.** Use it when the references disagree with each other or with the
  guest's own constants. Write the capture request into the
  HARDWARE-AMBIGUITY.md entry. Raw-DPC cases go through
  docs/RDP-SILICON-VECTORS.md.

Today this comparison is manual. docs/REFERENCE-ORACLE-PLAN.md designs the
unattended runner and divergence driver that would replace it.

Give the core's name, build and mode with every reference number. Compare
values and their order, not retired-instruction positions, because the two
runtimes do not count the same thing.

## 4. Route

The owner is whatever `ledger.py owner` or
`tools/corpus-ledger/owners.json` says (the CoS edits it). Route by where the
wrong value comes from, not by where the run crashed.

| root-cause class | usual seam | evidence that pins it |
|---|---|---|
| render/RDP | `crates/fn64-render-wgpu` admission and planners | refused `render_mode` id or raw-DPC detail; does `fn64-render-reference` also reject it? |
| devices/timing | `crates/fn64-runtime/src/device` (fabric, PI, SI, DPC), `crates/fn64-audio` (RSP), CPI in `crates/fn64-cpu-runtime` | PI raw trace, timing invariants, a counter or clock read |
| kernel/OS | HostKernel shims (`crates/fn64-abi`), executor scheduling (`crates/fn64-runtime`) | kernel A/B, thread PCs, message census |
| harness/input | `tools/k10-probe`, `tools/corpus-reel`, `tools/stage-d`, boot context in `crates/fn64-session/src/context.rs` | reproduces in only one harness |
| codegen | `crates/fn64-cpu-runtime-codegen`, `crates/fn64-recomp` | dynamic vs AOT fields (docs/FAST-LOOP.md#comparing-resident-aot-and-dynamic-fields), oracle tests |

## 5. Hand back

Give the ROM prefix, `fn64_sha`, class and the chain from the wrong input to
the symptom. Mark each link measured or unverified. Add the counterfactual,
the owner and the evidence path. File one issue per mechanism, not one per
ROM. When the fix lands, add a "Behavior changes" entry to
docs/CORPUS-LEDGER.md. A documented dead end is a deliverable (AGENTS.md
"When you're stuck").
