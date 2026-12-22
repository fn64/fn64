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

More flags on the bin:

- `--stop-on-divergence-from RUN.json` ends the run at the first field whose
  frame differs from that earlier run. `run` uses it for the no-input
  control, which only needs the first divergence.
- `--device-trace` keeps the full device trace and writes
  `device-cadence.json`: per 60-field bucket, SI DMA starts by direction, SI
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

- `--audio-stages` writes `audio-stages.json`, which shows where guest PCM
  becomes silent (next section).

One capture by hand:

    tools/stage-d/target/release/fn64-stage-d --rom ROM --out-dir DIR \
        --policy tools/stage-d/policy/explore.toml --seconds 180 [--mute-from-s 0]

## Silent audio (`--audio-stages`)

`trace.audio_nonzero` counts the samples fn64 copies from guest RAM when the
guest writes `AI_LEN`. The copy is counted before the host backend sees it, and
this probe's backend only stores it, so host playback and host underruns cannot
make a run `audio_silent`. A silent second means one of two things: the guest
submitted no buffer, or every buffer it submitted was all zeros in RAM.
`--audio-stages` separates the causes. It changes no guest state and no verdict
input: `run.json`'s `trace` must be identical with and without the flag. Check
that first on each ROM.

`audio-stages.json` holds `columns` and one `cumulative` row per completed
60-field bucket, so a 180 s run has 180 rows. It holds counts only: no samples,
addresses, paths, titles, hashes or IDs. Subtract two rows to get a window. The
first four columns repeat `fn64_abi::AudioOutputStats`, and `ai_buffers` and
`nonzero_samples` must equal the `run.json` arrays row for row. `audio_tasks`
and `other_tasks` count RSP runs started by either path.
`crates/fn64-abi/src/ai_stages.rs` defines the rest.

Each buffer lands in exactly one of `loud_*` or `silent_*`, so their sum equals
`ai_buffers`. Read the first line that matches the silent buckets:

| Growth in a silent bucket | PCM was lost | Look next at |
|---|---|---|
| `ai_buffers` flat | before submission | the audio thread's wait and `ai_*` events in `--diag-census` |
| `filled_by_start` or `filled_by_complete` close to `silent_rechecked_*` | in fn64's copy: the PCM arrived after the `AI_LEN` write | when hardware reads each part of the buffer |
| `silent_rsp_overwritten` | after the RSP, before the `AI_LEN` write | what wrote zeros over it (`FN64_TRACE_AI_BUFFERS` prints the address, `FN64_WATCH_WRITE` names the writer) |
| `silent_rsp_zero`, `rsp_audio_nonzero_halfwords` growing | in the mix: the RSP wrote other nonzero data but zero PCM | gains, envelopes and the final mix in the command list, or the microcode |
| `silent_rsp_zero`, `rsp_audio_nonzero_halfwords` flat | before the RSP | whether the guest started any voice |
| `silent_not_rsp`, `audio_tasks` and `other_tasks` flat | before the RSP | what stopped the guest from starting audio tasks |
| `silent_not_rsp` or `silent_rsp_partial`, tasks growing | between the RSP's output and the buffer AI was given | the submitted address, or a CPU copy or mixer |

Compare against the same ROM's loud buckets, or a passing run, before drawing a
conclusion:

- `loud_not_rsp` growing means this guest normally builds PCM on the CPU or
  copies it, so `silent_not_rsp` says nothing new there.
- A paused, faded or quiet game writes the same zeros as a bug does. No column
  tells them apart. Only a reference core driven to the same point can.
- `silent_rsp_overwritten` also covers a guest that scales finished PCM to zero
  on the CPU.
- `rsp_audio_nonzero_halfwords` includes decoder and filter state. Growth shows
  that the RSP did audio work, not that a voice was audible.
- "Written by the RSP" means since AI last took that memory. It covers any RSP
  task and only `SP_WR_LEN` DMAs the RSP core issued. Replaying a buffer counts
  as `silent_not_rsp`.
- `filled_by_complete` reads RAM when fn64 delivers the completion, which can be
  one guest step late. The DAC may also have passed that part of the buffer
  already. Treat it as a lead, and `filled_by_start` as the stronger sign.
- `dropped_dmas` above 0 means the recheck columns missed buffers.
- The table assumes the LLE audio path, which this probe always uses.

## Tests

    cargo test --release --manifest-path tools/stage-d/Cargo.toml
    python3 tools/stage-d/test_stage_d.py

## Portability

Paths go through `std::path`/`pathlib`, and `ffmpeg` is found on PATH or set
with `FN64_STAGE_D_FFMPEG`. `nice` and `os.getloadavg` are used only where they
exist. Without a per-thread CPU clock, the cap falls back to wall time.
Like corpus-reel, the bin needs the dynamic-mapped runtime, so it runs only
where that runtime does.
