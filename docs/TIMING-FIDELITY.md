# Timing fidelity: event rates against hardware

Stages A–D ask whether a ROM recompiles, boots, draws and responds to input.
None of them compares event *rates* with real hardware, so a path that is
deterministic but runs at the wrong cadence passes every gate. #326 is the
example: the Joybus walk ran only on PIF writes, so every ROM sampled the pad
about once per second, and nothing flagged it.

This page describes the check that catches that class of bug.

## Pieces

- **Invariants:** [`timing-invariants.toml`](timing-invariants.toml) lists each
  expected rate or ratio with its bounds, its source, a short quote, a
  confidence (`datasheet` or `heuristic`), and the lane that owns a fix.
  Structural entries (CP0 Count rate, `osSetTimer` re-arm) name the code that
  enforces them by construction instead of a measured metric.
- **Census:** `fn64_diag::timing` (crate `crates/fn64-diag`, the one
  diagnostic census every probe shares; its keyed `entries` section is the
  unmodeled-path census, [UNMODELED-CENSUS.md](UNMODELED-CENSUS.md)) counts
  events per emulated second
  (93.75 MHz master cycles, never VI fields, so a wrong VI rate cannot hide
  itself). It is off until a probe calls `fn64_diag::arm()`; there is no
  environment knob. Unarmed, each hook costs one relaxed atomic load. Armed,
  each takes the census lock once. It keeps at most `MAX_SECONDS` (4 h) of
  rows and counts later events in `beyond_horizon`. Session teardown resets
  it. `fn64_runtime::timing_census` maps runtime types onto it at existing
  single seams:
  - `DeviceFabric::record`: every accepted device transition (VI, MI, PI, SI,
    AI, SP/DP tasks), with spans for cartridge-ROM PI DMAs of at least 1 KiB,
    SI DMA reads and writes, RSP tasks, VI fields, and the RDP tail of
    graphics tasks (SP completion to the next DP full sync);
  - `Executor::deliver_or_enqueue`: every OS message post, by source, and
    whether a full queue dropped it;
  - `Executor::advance_clock_to`: each Count==Compare match, at its own
    instant, including every wrap;
  - the `InstructionCheckpoint` yield, resolved at the next resume: whether an
    equal-priority thread took the CPU while the yielder stayed runnable;
  - guest exception entry (`runners.rs`): which interrupt lines it took;
  - the PIF Joybus walk (`si/mod.rs`): walks and executed controller reads. A
    PIF read is *fresh* when a walk ran since the previous read.
- **Record:** `fn64_diag::snapshot_json()` (schema `fn64.diag-census.v1`)
  carries the timing census in its `timing` section. `fn64-stage-d
  --diag-census` writes it to `diag-census.json`, also from the panic hook
  (`timing` is `null` if the panic interrupted a census update).
- **Checker:** `scripts/check-timing-invariants.py RUN_DIR...` evaluates every
  invariant over each complete emulated second and prints the failures.
  `--jsonl OUT` writes every verdict (`pass`, `fail`, `not_applicable`,
  `no_census`) with the ROM's 12-character SHA-256 prefix, which a corpus
  ledger can ingest. `--self-test` checks the checker on synthetic censuses.

## Running it

```
python3 tools/stage-d/stage_d.py build
tools/stage-d/target/release/fn64-stage-d --rom <rom> --out-dir <dir> \
    --policy tools/stage-d/policy/explore.toml --seconds 30 --diag-census
scripts/check-timing-invariants.py <dir> --jsonl <dir>/timing-verdicts.jsonl
```

`tools/stage-d/stage_d.py run` arms the census on every driven run, and
`analyze` writes `timing-verdicts.jsonl` plus a `timing` block in
`summary.json` (with `missing_census` for runs that wrote none), so every
Stage D corpus run reports timing failures.

A panic still writes `diag-census.json` from the probe's panic hook. The
checker scores only complete seconds.

## Reading a failure

A `datasheet` failure contradicts a number from a cited document. A
`heuristic` failure leaves a plausibility envelope and is a lead, not a
verdict. Before filing an issue, group failures by cause across ROMs. One
mechanism usually explains many ROMs. File each distinct cause once, labeled
`timing-fidelity`, with per-second evidence, and route it to the `owner` lane.

## Nonclaims

- The census sees fn64's own events. It cannot see a rate that fn64 never
  models (for example, an interrupt the fabric never raises shows up only
  as a missing count).
- Bounds hold for libultra titles under the HostKernel or GuestKernel
  authorities fn64 runs today. A title with its own kernel can legitimately
  differ on OS-event invariants.
- A reference emulator cross-check is not part of this check. See the audit
  record in the `timing-fidelity` issues for what was compared.
