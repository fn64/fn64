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

- `--audio-stages` writes `audio-stages.json`, counts that suggest where to
  look when guest PCM is silent (next section).

One capture by hand:

    tools/stage-d/target/release/fn64-stage-d --rom ROM --out-dir DIR \
        --policy tools/stage-d/policy/explore.toml --seconds 180 [--mute-from-s 0]

## Silent audio (`--audio-stages`)

`trace.audio_nonzero` counts the samples fn64 copies from guest RAM when the
guest writes `AI_LEN`. The copy is counted before the host backend sees it, and
this probe's backend only stores it, so host playback and host underruns cannot
make a run `audio_silent`. A silent second means one of two things: the guest
submitted no buffer, or every buffer it submitted was all zeros in RAM.
`--audio-stages` tells those apart and gives leads on the second. It does not
prove a cause. It changes no guest state and no verdict
input: `run.json`'s `trace` must be identical with and without the flag. Check
that first on each ROM.

`audio-stages.json` holds `columns` and one `cumulative` row per completed
60-field bucket, so a 180 s run has 180 rows. It holds counts only: no samples,
addresses, paths, titles, hashes or IDs. Subtract two rows to get a window. The
first four columns repeat `fn64_abi::AudioOutputStats`, and `ai_buffers` and
`nonzero_samples` must equal the `run.json` arrays row for row. `audio_tasks`
and `other_tasks` count RSP runs started by either path.
`crates/fn64-abi/src/ai_stages.rs` defines the rest.

Each buffer adds one to exactly one of six counts, so their sum equals
`ai_buffers`: `loud_rsp`, `loud_not_rsp`, `silent_rsp_zero`,
`silent_rsp_overwritten`, `silent_rsp_partial` and `silent_not_rsp`. They
describe the buffer at the `AI_LEN` write.

The recheck columns are separate and are not part of that sum.
`silent_rechecked_at_start` and `silent_rechecked_at_complete` count silent
buffers read a second time, when fn64 reports that their DMA started or
completed. `filled_by_start` and `filled_by_complete` count those that held a
nonzero sample by then. A recheck lands in the bucket where the report arrives,
which can be later than the bucket that counted the buffer.

Each row below is a lead to follow, not a finding:

| Growth in a silent bucket | Suggests | Look next at |
|---|---|---|
| `ai_buffers` flat | no PCM was submitted | the audio thread's wait and `ai_*` events in `--diag-census` |
| `filled_by_start` or `filled_by_complete` close to `silent_rechecked_*` | PCM arrived after the `AI_LEN` write, or the guest reused the buffer | which PCM the later write belongs to (`FN64_WATCH_WRITE`), then when hardware reads each part of the buffer |
| `silent_rsp_overwritten` | the RSP put nonzero bytes in that memory and something zeroed them before the `AI_LEN` write | whether those bytes were PCM, and what zeroed them (`FN64_TRACE_AI_BUFFERS` prints the address, `FN64_WATCH_WRITE` names the writer) |
| `silent_rsp_zero` | the RSP wrote zeros over the whole buffer | gains, envelopes and the final mix in the command list, the microcode, or whether the guest started any voice |
| `silent_not_rsp`, `audio_tasks` and `other_tasks` flat | no audio task ran | what stopped the guest from starting audio tasks |
| `silent_not_rsp` or `silent_rsp_partial`, tasks growing | the RSP's output went somewhere else, or did not fill the buffer | the submitted address, or a CPU copy or mixer |

Compare against the same ROM's loud counts, or a passing run, before following
a lead:

- `loud_not_rsp` growing means this guest normally builds PCM on the CPU or
  copies it, so `silent_not_rsp` says nothing new there.
- A paused, faded or quiet game writes the same zeros as a bug does. No column
  tells them apart. Only a reference core driven to the same point can.
- "Written by the RSP" means any byte any RSP task wrote with an `SP_WR_LEN`
  DMA since AI last took that memory. The census does not know what the bytes
  were for. If the guest used the memory for other RSP work first, that work can
  make a buffer `loud_rsp`, `silent_rsp_overwritten` or `silent_rsp_partial`.
  Replaying a buffer counts as `silent_not_rsp`.
- `silent_rsp_overwritten` also covers a guest that clears old buffers, or
  scales finished PCM to zero, on the CPU.
- `rsp_audio_halfwords` and `rsp_audio_nonzero_halfwords` cover everything
  written by runs that started with an audio `OSTask` in DMEM, including decoder
  and filter state. Growth in the nonzero count shows that such a run wrote
  nonzero data. It does not show that a voice was audible, or that the data was
  headed for a silent buffer. Memory a run writes again after a poll counts
  again.
- fn64 can report a DMA's start or completion late, by which time the guest may
  have refilled the buffer with its next PCM. So `filled_by_start` and
  `filled_by_complete` can both grow with nothing lost. A DMA that starts at its
  own `AI_LEN` write is reread at once and never counts as filled by start.
- A silent buffer is not reread if the registered RDRAM allocation changed or
  no longer covers it, or if its record was dropped (`dropped_dmas` above 0).
  Buffers still queued have not been reread yet. In each case
  `silent_rechecked_*` falls short of the four silent counts.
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
