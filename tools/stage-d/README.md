# stage-d

The Stage D (playable) probe. `docs/STAGE-D.md` defines the tiers; this page
covers how to run it.

Nothing here names a title or holds a ROM, frame or trace. Outputs go outside
git (default `~/.local/state/pm/fn64-stage-d/sample`, dirs 0700).

## Pieces

- `src/` is the Rust bin `fn64-stage-d`. It boots with corpus-reel's
  `boot.rs` and reuses its `capture.rs` helpers (`#[path]` modules, so there is
  one boot wiring). It runs unpaced in virtual time and drives port 1 through
  `fn64_abi::ControllerReadOverride`. It writes `run.json`: per-field frame
  hash, flags and controller reads; every hold with its reason and read count;
  per-second audio counters; a crash record if it panicked. With
  `--snap-every-s` and `--ffmpeg` it also saves PNG snapshots for spot checks.
- `src/driver.rs` is the adaptive driver, and `policy/explore.toml` is its
  data. Holds are clocked in emulated fields and depend only on observations
  and the seed.
- `criteria.toml` holds the verdict thresholds.
- `stage_d.py` selects ROMs and runs three captures per ROM (driven, no-input
  control, late probe). It writes `verdicts.json` and `summary.json`, and can
  write the Stage D fields of the shared scoreboard.

## Run

    python3 tools/stage-d/stage_d.py build
    python3 tools/stage-d/stage_d.py select --sweep SWEEP.jsonl --index INDEX.json --n 20
    python3 tools/stage-d/stage_d.py run          # resumable; analyze runs at the end
    python3 tools/stage-d/stage_d.py analyze
    python3 tools/stage-d/stage_d.py scoreboard --summary-json LATEST-SUMMARY.json

`run` keeps at most `--max-parallel` (2) captures going under `nice -n 10`.
It starts a new one only while the 1-minute load average is under
`--load-ceiling` (14). Each capture also holds one Studio `run` slot
(`build-slot.mjs exec --pool run`) for its whole life, so the pool's FIFO
and shared cap apply. The wall backstop adds twice the slot wait, because the
pool may wait that long for load admission and again for a slot; a capture
the pool never admits (exit 75) leaves no `run.json`, so a resumed `run`
retries it.
`FN64_RUN_SLOT_CLI` points at another `build-slot.mjs`, and `FN64_RUN_SLOT=off`
runs without the pool on hosts that have none. `--cap-secs` (900) is a per-run
cap on emulation-thread CPU time. The control and probe runs happen only when the driven run makes
them meaningful: no control without delivered input, no probe without D1.

Three more flags on the bin:

- `--stop-on-divergence-from RUN.json` ends the run at the first field whose
  frame differs from that earlier run. `run` uses it for the no-input
  control, which only needs the first divergence.
- `--device-trace` keeps the full device trace and writes
  `device-cadence.json`: per emulated second, SI DMA starts by direction, SI
  completions, MI SI/VI interrupts and OS notifications. With
  `FN64_EXECUTOR_YIELD_CENSUS=1` it also records per-thread resume and yield
  counts. It is for short diagnostic runs only, because the trace grows
  without bound.
- `--diag-census` arms `fn64-diag` and writes `diag-census.json` at exit
  (after the render worker is joined) or from the panic hook. Its `timing`
  section holds per-emulated-second event rates in bounded space; its
  `entries` are the unmodeled-path counters (`docs/UNMODELED-CENSUS.md`).
  `run` passes it on
  driven runs, and `analyze` scores it with
  `scripts/check-timing-invariants.py` (see `docs/TIMING-FIDELITY.md`).

One capture by hand:

    tools/stage-d/target/release/fn64-stage-d --rom ROM --out-dir DIR \
        --policy tools/stage-d/policy/explore.toml --seconds 180 [--mute-from-s 0]

## Tests

    cargo test --release --manifest-path tools/stage-d/Cargo.toml
    python3 tools/stage-d/test_stage_d.py

## Portability

Paths go through `std::path`/`pathlib`, and `ffmpeg` is found on PATH or set
with `FN64_STAGE_D_FFMPEG`. `nice` and `os.getloadavg` are used only where they
exist. Without a per-thread CPU clock, the cap falls back to wall time.
Like corpus-reel, the bin needs the dynamic-mapped runtime, so it runs only
where that runtime does.
