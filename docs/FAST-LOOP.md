# Fast loop: cache what's deterministic, share the build

Two tooling levers cut per-job time (measured 2026-07-16):

## Local native CPU recompilation

From the workspace root, capture the locked release build's Cargo messages
once. The generic ROM gate uses their artifact paths to link the emitted Rust
against the same runtime build, including on Cargo 1.100's split build layout.
Keep the messages in a private run directory and refresh them when rebuilding
the tool. The macOS build uses the system linker by default.

Use a dedicated AOT shell. On Studio, `FN64_AOT_ROOT` defaults to
`/Volumes/External/fn64-builds/aot`. The Pipeline Steward manages the parent
`/Volumes/External/fn64-builds/`, worktree target migration and sccache.
To override the AOT root, set `FN64_AOT_ROOT` to a private directory
outside the checkout before calling `fn64_aot_env`.
The helper creates private directories under that root, sets `TMPDIR` to
the shared `tmp` directory and selects a Cargo target under
`targets/<checkout-path-hash>`. Run it again after changing worktrees.
An explicit `CARGO_TARGET_DIR` outside that target tree takes precedence,
followed by `CARGO_BUILD_TARGET_DIR`. The helper leaves host Cargo settings
and sccache alone.
On hosts without the Studio build pool, set `FN64_BUILD_SLOT=off` before
running these commands.

```sh
umask 077
source scripts/aot-env.sh
fn64_aot_env || exit 1
run_dir=$(mktemp -d "$TMPDIR/gate.XXXXXXXX")
export FN64_DISCOVER_ROM="${FN64_DISCOVER_ROM:?set a private ROM path}"
nice -n 10 scripts/build-aot-gate.sh > "$run_dir/cargo.jsonl" &&
gate_bin=$(python3 -c '
import json, sys
binary, = (m["executable"] for m in map(json.loads, sys.stdin)
           if m.get("executable") and m["target"]["name"] == "fn64-discover")
print(binary)
' < "$run_dir/cargo.jsonl") &&
FN64_CARGO_ARTIFACTS="$run_dir/cargo.jsonl" \
FN64_RECOMPILE_REPORT="$run_dir/receipt.json" \
nice -n 10 scripts/pipeline-slot.sh -- "$gate_bin" gate-rom-recompile
```

The default gate build sets `CARGO_PROFILE_RELEASE_LTO=off` so the separate
Stage A driver can link native runtime objects. Cargo fingerprints the profile
and shard keys hash the runtime archives. The K10 and desktop shell builds
keep their own profiles. If linking fails, the gate saves raw stderr beside
`FN64_RECOMPILE_REPORT` as `<report>.link.<pid>.log`. Keep this file private.
Without a report path the gate prints the full diagnostic.

The Stage A gate counts [static trap stubs](DISCOVER-PLAN.md#transfers-into-memory-that-holds-no-code)
separately. Its headline and `unsupported_destinations` count blocking
targets only. The closure scoreboard includes the stubs.

For a validated boot capture with blocking unsupported destinations, the gate emits
the same source digest, scoreboard and version 1 refusal report, then exits
1 without compiling, linking or running probes. Both `rustc_compiles` and
`harness_runs` are false. The compatibility panel counts the unsupported
verdict and leaves generated Rust untested. This can leave compile errors
in a refused capture undiscovered until its unsupported count reaches zero.
Cold runs and captures with zero unsupported destinations still compile
and run the probes.

A completed probe receipt covers discovered CPU code and bounded native execution probes.
Its runner hash identifies emitted source. Comparing final executables also
requires the same compiler, runtime artifacts, target and flags. The gate
remaps its per-run temporary source directory before compiling shards and the
probe driver so that embedded source locations are stable.

The shard cache hashes each emitted compile unit, compiler identity, flags
and the linked `fn64_cpu_runtime` archive. Inside the build slot, the script
resolves the physical checkout and Cargo target paths, including symlinks.
It remaps those paths to `/fn64` and `/fn64/target` with stable Rust. A
separate literal `CARGO_BUILD_BUILD_DIR` gets the same virtual path as the
target because it hosts generated sources under Cargo's `OUT_DIR`. Use the
executable recorded in the Cargo messages even when the slot sets the
target directory only for its own children.

The shared cache lives under `$TMPDIR/r1`.
On Unix the gate creates new cache and staging directories with mode 0700.
It leaves existing permissions unchanged. Avoid a shared system temporary
directory.

Only identical compile units can hit, including across ROMs. A shard hit
still requires discovery, emission, driver linking and probe execution.
The gate calls rustc directly, bypassing Cargo's sccache wrapper. Run
`scripts/test-build-aot-gate.sh` for a ROM-free two-path check. Set
`FN64_BUILD_SLOT=off` on hosts without the Studio pool.

### Comparing resident AOT and dynamic fields

`build-aot-probe` uses the generic gate's discovery, block pack, shard
planner, dispatch tables and validated compile cache. The field build enables
the dense emitter's live instruction-word checks and links against the K10
runtime. Those inputs distinguish its cache keys from the zero-filled
arbitrary-PC probes. The field adapter accepts only cold discovery with
one composed and emitted resident bank and zero unsupported destinations.
Unset `FN64_BOOT_CAPTURE_RECEIPT` before building. An unreached overlay still
counts as a composed bank. The normalized ROM digest binds the executable
to its input. The adapter installs no overlay generations and makes no
generation activation decision.

`--overlays dynamic` lifts the one-bank rule: it compiles the resident bank and
leaves every overlay, and any unsupported destination, to the dynamic runtime.
Such a build measures a mixed run, so never file it as a resident AOT row.
`--overlays native` also compiles the overlays ([below](#native-overlays)).
`--host shell` links the desktop shell instead of K10, from the records of
`scripts/build-aot-gate.sh --shell`, for the app's local native builds
([DESIGN](DESIGN.md)). `--progress` prints a `fn64.aot-probe.stage.v1` line per
phase before the final record.

The K10 library supplies the boot transaction, host bindings, threaded
wgpu renderer, raw DPC session, input schedule and field trace to both
paths. The live driver registers
its generated bank in the canonical block program and boots with
`boot_thread0_validated_catalog_generation_program_with_dynamic_mapped_v1`
(see `crates/fn64-abi/src/recompiled/execution.rs`). This permits dynamic
execution at uncovered destinations. The AOT record includes the number of
instructions charged by the generated dispatcher alongside K10's dynamic
counters. Zero generated instructions fails the run. Only the dynamic
control withholds its entry. If that control stalls, the comparison reports
an incomplete run and retains the AOT evidence.

Keep the generated executable and trace files in a private directory outside
Git. From the workspace root, with `run_dir` and `TMPDIR` as above, build
the K10 library and its matching dynamic binary in one invocation. On Studio, the
gate, generated build and canaries use the build pool. Pass the slot CLI to
the comparison so each probe takes its own run slot. Omit `--run-slot`
on hosts without the Studio pool.

```sh
CARGO_TARGET_DIR="$CARGO_TARGET_DIR/k10" nice -n 10 scripts/build-aot-gate.sh --k10 > "$run_dir/k10.jsonl" &&
nice -n 10 scripts/pipeline-slot.sh -- "$gate_bin" \
  build-aot-probe --rom "$FN64_DISCOVER_ROM" --probe-artifacts "$run_dir/k10.jsonl" \
  --profile gate --out "$run_dir/aot-probe" > "$run_dir/build.json" &&
nice -n 10 python3 scripts/compare-aot-fields.py --run-slot "$HOME/.config/pm/bin/build-slot.mjs" \
  --dynamic "$CARGO_TARGET_DIR/k10/release/fn64-k10-probe" --aot "$run_dir/aot-probe" \
  --rom "$FN64_DISCOVER_ROM" --fields 600 --measure --out "$run_dir/pair"
```

The paired run retains the two K10 records and logs, the per-pump traces,
and the first VI/frame and full-trace differences. Exit 0 requires matching
complete traces, exit 1 means a trace difference, and exit 2 flags incomplete
or incomparable inputs. Skipped, timed-out and unsupported presentation
records are incomplete. The file and normalized ROM digests must both match.
A pump without a VI interrupt can advance K10's
field counter. The comparison checks for one interrupt per pump, relative
to the count at the start of the loop. It compares absolute interrupt counts
between runs so a boot-time difference is visible.
The text trace retains K10's most recent frame hash. Traced JSON records also
include `frame_hashes`, one 16-digit RGBA hash per pump or `null` if no
frame was delivered. Repeated deliveries and missing frames compare
differently. The rate uses observed VI interrupts divided by field-loop
seconds, excluding exit diagnostics. A successful comparison requires a
stamped revision, every requested VI and positive generated work on the
AOT side. Truncated records and skipped interrupts count as incomplete. A readable
trace prefix remains available for diagnosis. With `--measure`, complete
pairs repeat in reverse order without the RDRAM trace or the dispatch and
yield censuses. Each `run.json` includes the K10 record plus the process
exit code, run kind, trace flag and any diagnostic and census lines.
Each `run.json` is also a single JSONL row. For completed AOT probes, use
`aot-60f` or `aot-600f` as appropriate and record the generated executable
with `--binary` as described in [the corpus ledger](CORPUS-LEDGER.md#build-identity).
The ledger field `fields_per_s` repeats the measured rate. `non_uniform`
records whether any frame was non-uniform, even if the final frame was blank.
The summary reports the two rates separately. The untraced pair measures throughput for one run
of each binary. Repeat and interleave timings before drawing conclusions.

### Native overlays

`build-aot-probe --overlays native` compiles three kinds of code that
`--overlays dynamic` leaves to the dynamic runtime. Discovery supplies every
address, and `overlay_banks.rs` plans the images:

- **Overlay images.** Each overlay's declared text, or the hull of its proven
  blocks, is cut into runs of code pages, at most 64 KiB each. A page with an
  undecodable word or few control transfers counts as data and is left out.
- **Resident gaps.** Pages between two proven resident blocks that pass the same
  test. They usually hold functions reached only through pointers.
- **Called functions.** Boot functions that the proven code or a gap calls or
  jumps to directly, `bal` included, wherever they are in the boot copy, and the functions those
  call. The page test never sees one behind the last proven block, and refuses a
  whole page for one word of data. `called_functions.rs` takes the words from the
  target to the first return or jump that no earlier branch passes. A function
  that holds an undecodable word, has no end, or enters code pages that this
  build compiles for an overlay is refused. These functions are gaps too, and count as unproven everywhere. The
  code around them compiles as before, for the same extent.

The generated driver stages the images with
`fn64_abi::recompiled::stage_generated_overlays_v1` before it boots. The next
catalog install with the same resident artifact identity adopts them, and each
image becomes one generation of `BackedPrecompiledGenerationCatalogV1`. The
runtime selects an image by the SHA-256 of live memory. A declared write to an
active image retires it. Renderer, RSP and save-state copies declare only the
bytes the mutation journal watches, so each one also compares the active images
with live memory and retires those that differ. An image that does not match
runs in the dynamic runtime.

**One native turn is one dynamic basic block.** Both lanes book pipeline stalls
when a turn ends, so a load and its use must share a turn in both or in neither.
`fn64_cpu_runtime_codegen::TurnBlock` applies the dynamic lane's rules: a block
ends after 64 instructions, at a 4 KiB page, after a transfer pair or a system
instruction. Contiguous resident packs share one layout, so a pack cut
between a store and a load cannot drop the interlock. A live driver marks its
entry bank with `CodeBank::with_dynamic_turns`. When execution falls back to
the dynamic lane, its only static stop is the withheld boot entry, just as in
a dynamic-only session. A runner compares every word with live memory before
the turn starts. A mismatch sends the whole turn to the
dynamic lane. After each load or store, the runner rechecks the remaining words
if a write could have reached them. A device callback always triggers this
comparison. If a word changed, execution resumes at the first unretired
instruction with the cycles for the prefix already charged.

The dynamic lane also takes every entry that native code can't reproduce for
certain:

- The block holds an instruction that is not on the list in `native_form`, or
  not allowed in a delay slot there. `break`, `syscall`, the conditional traps
  and COP2 are not listed. Neither are static jumps to an address without a
  device or COP0 moves the runtime doesn't support.
- The block has 63 instructions and the next word is not compiled. That word
  decides whether the block takes one more. A branch doesn't fit, because its
  delay slot would be the 65th. Where the word is compiled, a turn of 63 ends
  before the branch and compares the branch too, at entry only.
- The block would run past the compiled words.
- RDRAM ends before the last word to compare.
- The block ends in a COP1 branch while Status.CU1 is clear, or the CPU is not in
  kernel mode. The runner tests both when it is entered.

`every_native_form_runs_natively_and_matches` in
`crates/fn64-cpu-runtime/tests/native_turns.rs` runs every listed form in both
lanes, and fails for one that it never saw run natively. The other tests there
compare fixed and generated programs turn by turn, with patches, warm caches and
unusual register and Status values. Add a form to the list only when they cover
it. A field trace from `native` must also match one from `dynamic` exactly.

**A turn never chains into an image it replaced.** Native turns link to each
other without returning to the host. A guest store into an image's backing memory
asks for a lookup, and so does a renderer, RSP or save-state copy that retires an
image. The dispatcher then returns at the end of the running turn, and the host
retires the image before it looks the next entry up. A commit in the middle of the
turn doesn't cancel the request. This adds no instruction boundary, so the turns
stay those of the dynamic build. The write observer and the block dispatcher with
this lookup are separate instances of the same code, chosen when the catalog is
installed. A build without overlays runs the ones without it.

**Native code starts after the scan its dynamic block would start after.** The
dynamic lane revalidates host bindings before every block, and a scan can move the
running-thread global that the block then reads. An image or a gap can be entered
without a call: by a jump, a thread start, an exception return or a linked turn.
So the host scans before it enters one, and the dispatcher returns at the end of a
turn whose next entry in an image or a gap still needs a scan
(`LateHostBindings::entry_unsettled`). Entries of proven code need none, as in a
dynamic build.

**Overlays need the dynamic runtime.** Native code leaves some entries to it.
Booting an install with overlays without that runtime is refused, and a build that
doesn't link it skips the staged images. A stage with no images and no gaps is
consumed and changes nothing.

**Resident code stays resident.** No image holds an address of proven resident
code, even when an overlay loads over it. That address takes the path it takes
in a dynamic build: the resident runner checks its live words, and the dynamic
lane runs whatever replaced them. An image is cut into pieces around such code.
A piece shorter than 64 words, the longest dynamic block, is dropped: each piece
adds a digest and an entry to a search that runs on transfers between images.
The build receipt counts the words lost in `overlays.lost_words`:

| Field | Overlay words |
|---|---|
| `under_resident_code` | at an address of proven resident code |
| `in_short_pieces` | in a dropped piece |
| `in_open_tails` | behind the last native turn of its image |

A possible later step, not built, is to let an active image override resident
code and fall back to the resident bank when no image matches. It would recover
`under_resident_code`. It needs a resolver that consults generations before the
resident bank, and images that reproduce the dynamic build's turns at those
addresses even when only part of a block has been replaced.

Two images that live memory could match at once are never both compiled. An
overlay that is TLB-mapped or lies under the IPL3 RSP writeback is left out. So
is one whose ROM bytes are not the code that runs, because it is compressed or
relocated as it loads. The `overlays` object in the build receipt lists each
exclusion and counts words. `called` counts the targets that became functions and
their words, the refused ones, and in `over_limit` those met but left out at
65,536 words. What only a function left out leads to isn't counted.
The build also says the last on stderr. `staged_words` and `staged_gap_words` are all words of
the images and the gaps, including those only the dynamic lane runs.
`native_words` and `native_gap_words` are the ones that a native turn runs. None of
them says how much a game runs. For that, the probe writes machine-readable
`native_by_origin` (every `CodeOrigin`: `proven_resident`, `proven_overlay`,
`resident_gap`, `boot_capture`, `play_observed`, with `instructions` and
`staged_words`, whose instructions sum to `generated_instructions`) and
`native_images` (one row per staged image in plan order) into its K10 JSON
record, and still prints `[aot-overlays] gap_instructions=N overlay_instructions=N images=[…]`.
`scripts/compare-aot-fields.py` fails a row missing any origin count (including
`staged_words`) and marks a matching run `inconclusive` (exit 3) when a compiled
origin staged words but retired zero instructions. Pass `--build-record <path>`
to cross-check staged words from the build receipt's `overlays` and
`capture_report` objects against the run record. If the install can't use the
images, it says so on stderr with the reason, and they run in the dynamic runtime.

With `--overlays native`, lab builds also accept `--boot-capture <receipt>`
(optionally capped by `--capture-words <N>` and `--capture-images <N>`,
defaulting to 32,768 words and 64 images, executed-root pages first). The
receipt is validated after cold discovery finishes and never enters discovery or
mutates proven overlays, gaps, or proven compile-unit boundaries. Direct-mapped
KSEG0 code pages become guarded `BootCapture` images (TLB-mapped KUSEG/KSEG2
spans are excluded as `not_direct_mapped`); `--boot-capture` requires
`--overlays native` and is ineligible for `--driver-cache`. Unset
`FN64_BOOT_CAPTURE_RECEIPT` regardless: the environment variable remains refused
so a capture receipt can never leak into cold discovery.

A native build turns off execution-destination history, because the adopted
program replaces the one `--sample-wait-pc` configured.

### Fast C99 shard backend (default via `auto`)

`build-aot-probe` defaults to `--shard-backend auto` (overridable via
`--shard-backend c|rust|auto` or `FN64_SHARD_BACKEND=c|rust|auto`). On a
Block-clock host with `--overlays native` and without `--driver-cache`, `auto`
probes for a verified host C99 compiler and compiles proven resident code,
gaps, overlay images, and guarded captures as C99 shards linked into the Rust
Block-clock host. When no compatible C compiler is available (for example
Windows MSVC with bare `cl.exe`, or `--overlays refuse`/`dynamic`, or
`--driver-cache`), `auto` falls back cleanly to Rust shards. Passing
`--shard-backend c` (or `FN64_SHARD_BACKEND=c`) forces C shards and fails
loudly if `--overlays native` is missing, `--driver-cache` is set, or no
verified C compiler is found. Passing `--shard-backend rust` (or
`FN64_SHARD_BACKEND=rust`) forces Rust shards without probing for a C compiler.

Supported host C99 compilers are smoke-verified with a freestanding C99 probe
checking native object format before compilation:

- **macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`):** Apple CLT `clang`
  (resolving `/usr/bin/clang` / `/usr/bin/cc` shims via `xcrun --find`).
- **Linux (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`):** `clang`,
  `cc`, or `gcc` (GCC omits Clang's `--no-default-config` flag).
- **Windows MSVC (`x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc`):**
  `clang.exe` (with `--target=<arch>-pc-windows-msvc`) or `clang-cl.exe` (with
  MSVC `/O2`, `/c`, `/Fo<out>`, and `/clang:` pass-through flags). Bare MSVC
  `cl.exe` is never invoked with GCC/Clang flags and cleanly triggers Rust
  shard fallback under `auto`.
- **Windows gnullvm (`x86_64-pc-windows-gnullvm`):** `clang.exe` targeting
  `<arch>-pc-windows-gnu`; falls back to Rust shards when absent.

The session refuses generated programs with `--exact-cache` before dispatch.
Exact caches require the stepper (`fn64-session/src/start.rs`). Both C and Rust
shard backends hash the same canonical backend-independent
`ProgramArtifactIdentity` (`fn64.program-artifact-identity.v2`) so cross-platform
netplay peers (for example macOS C shards and Windows Rust fallback shards)
agree on program identity.

The C99 emitter follows this repository's `TurnBlock`, dense `emit/mod.rs`,
`ops.rs` and `semantic/mod.rs`. Shard cuts, lookahead and turn boundaries
follow the Rust emitters. Fixed entries check the full turn before starting
and recheck the suffix after writes.

The generated loop in `turns/hot.h` borrows GPRs 1 through 31, the installed
RDRAM slice and clock cells synchronously. Its direct accesses follow
`runtime/host.rs`: aligned, sign-extended kernel KSEG0 addresses within both
the backing and device bounds, native words, halfword XOR 2, byte XOR 3 and
high word first in a doubleword. Unobserved stores advance the same global
and page epochs. Installed write observers require a synchronous Rust
notification after commit, including the halfword value. Read observers,
watched stores, unaligned and device accesses use the checked path.
Short resident blocks can specialize constant operation indices. A dense
bank of at most 262,144 words can index static shard descriptors directly.
C compile units cap the number of shards at 96 in addition to the word cap.

Only the dispatcher can authorize an internal direct edge. It caches the
admitted span and accounting origin on each successor link. The target must
also be in the same C shard. Destination history, unresolved late bindings,
pending lookups and interrupt requests prevent chaining. Raw runner calls
retain a single turn. Calls, indirect targets, trapping operations, COP0,
COP1 and crossed shard boundaries return to Rust. The C loop charges
completed turns using the Block-clock prefix and I-cache rules in `cpi.rs`
and spends those stalls before admitting the next turn. Rust applies the
accumulated Random advance, preserves the current turn's offset on a checked
exit and credits all completed blocks and native entries. No dynamic block
runs inside the adapter.

For `CACHE`, the checked path passes the current turn's start to
`semantic/mod.rs`. The fetch includes the instruction at the current PC
or, in a delay slot, the word after the branch. Fixed turns refuse a
branch with `CACHE` in its slot, leaving the pair to the dynamic lane.
The raw tests invalidate the line containing the last word in both cases
and check the final tags and stall charges. They also catch an observer
panic across the generated C frame, built with `-funwind-tables`.

The private shard cache holds C objects beside the Rust archives. The key
covers the generated source, exact C flags, compiler path and binary digest,
host architecture, OS and selected toolchain environment variables. A key
and object digest sidecar must validate before reuse. A hit skips Clang,
while discovery, source generation and driver linking still run. A miss
compiles in a private staging directory on the cache filesystem.

Run the synthetic differential and the separate benchmark with a linkable
release runtime. The harness locates the dev-interpreter rlib by its symbols.

```sh
CARGO_PROFILE_RELEASE_LTO=off scripts/cargo-slot.sh test --locked --release \
  -p fn64-cpu-runtime --test native_turns -- --nocapture
CARGO_PROFILE_RELEASE_LTO=off scripts/cargo-slot.sh test --locked --release \
  -p fn64-cpu-runtime --test native_turns c_turn_benchmark -- --ignored --nocapture
```

#### Original fixed-turn pilot

On an Apple M5 Pro with Apple Clang 21 and rustc 1.100.0, one cold 4,096-word
unit (32 shards, 256 sixteen-word turns with integer dependencies, loads,
stores, multiply, branch and slot) took 0.145 s for `clang -std=c99 -O2 -c`
and 9.089 s for a single-CGU rustc O2 rlib. This excludes emission and the
common driver link. Median execution took 11.91 and 6.27 ns per guest
instruction respectively over seven alternating samples of 4,194,304
instructions per lane after warmup.

Two local K10 probes used `--profile play-o2`, 12 jobs and fresh temporary
directories (zero shard hits). Build time includes discovery through link
with the gate and K10 libraries already built. Runtime is the median of
three untraced, unpaced 120-field runs with audio output disabled.

| Key | Fixed words staged | Rust shards / build (s) | C mixed shards / build (s) | Rust fields/s | C fields/s |
| --- | ---: | ---: | ---: | ---: | ---: |
| `c2e8d6f62dc7` | 61,658 | 32.64 / 35.54 | 11.39 / 14.38 | 84.43 | 66.44 |
| `49acd3885f13` | 1,722 | 12.09 / 16.87 | 11.83 / 16.51 | 162.72 | 162.17 |

Separate `--field-trace` runs with `--cpu-trace` matched all 120 pump rows
byte for byte on each key. Only the header's artifact-dependent policy digest
differed (`tools/k10-probe/src/lib.rs` adds the native artifact after computing
the paired policy). The runs charged 39,740,851 and 421,760 gap instructions
respectively. Neither exercised a proven overlay image. The synthetic
dynamic-block comparison normalizes equivalent transfer exits, so a separate
test compares raw Rust and C `BlockRun` results, including faults and refusals.
These samples do not establish a corpus-wide time bound, complete game
parity or a runtime-speed improvement.

#### Resident and fixed C pilot

On the same machine and compiler versions, the 4,096-word benchmark above
took 0.382 s to compile with C v2 and 9.034 s with Rust O2. Execution medians
were 6.488 and 6.331 ns per guest instruction over seven alternating samples.
The larger C unit now includes cost metadata, integer runs and local loops.

For the two probes, Rust O2 and C v1 used the original pilot tools. C v1
still compiled proven residents with Rust. C v2 used rebuilt gate and K10
libraries. Each lane used `play-o2`, native overlays and 12 jobs. Times cover
one build from an empty private shard cache and one with that same cache
and a new output path, including discovery and linking. All cold builds
reported zero hits. Throughput is the median of six untraced, unpaced
120-field runs per lane in rotating order with audio output disabled.

| Key | Lane | Cold (s) | Warm (s) | Warm hits / units | Fields/s |
| --- | --- | ---: | ---: | ---: | ---: |
| `c2e8d6f62dc7` | Rust O2 | 34.20 | 2.91 | 17 / 17 | 84.94 |
| `c2e8d6f62dc7` | C v1 | 14.26 | 3.29 | 2 / 18 | 67.99 |
| `c2e8d6f62dc7` | C v2 | 4.59 | 3.84 | 17 / 17 | 47.56 |
| `49acd3885f13` | Rust O2 | 16.11 | 4.56 | 2 / 2 | 170.02 |
| `49acd3885f13` | C v1 | 16.05 | 4.66 | 2 / 3 | 168.70 |
| `49acd3885f13` | C v2 | 5.86 | 5.43 | 2 / 2 | 149.39 |

The C v2 shard phase fell from 0.685 to 0.055 s and 0.482 to 0.054 s
respectively. Warm builds still paid for driver compilation and linking.
Separate `--field-trace` runs with `--cpu-trace` matched all 120 data rows
byte for byte between each C lane and Rust on each key. Headers agreed
after removing only the artifact policy digest. The origin counts matched,
including 108,319,283 and 15,998,075 proven resident instructions plus
39,740,851 and 421,760 gap instructions respectively. Neither probe ran
a proven overlay image.

The synthetic tests compare 960 raw Rust/C exits and 288 local dispatch
cases across fixed and resident code. Separate instrumentation of the
synthetic loop observed up to 83 callbacks in a single C invocation for
each form. The original resident comparisons against dynamic blocks recorded a
Count difference in delay slots (#1122).

C v2 improved cold builds and missed the Rust throughput target on both
keys. Sampling `c2e8d6f62dc7` showed active C chain frames, with the largest
non-wait leaf count in `c_turn::Shard::run`. The loop still crosses into
the Rust dispatcher on every linked turn. Moving more work into generated
code while preserving those boundaries remains open.

#### Inline C turns

The C v3 loop removes the checked-dispatcher callback on admitted local
edges. In the synthetic direct loop, a budget of 257 ran more than 50
blocks with fewer than eight runner entries for both resident and fixed
code. Enabling destination history restored one entry per block. The
paired tests compare 2,520 raw Rust/C exits and 792 local dispatch cases
(11 programs, two forms, three dispatcher modes and 12 budgets), including
observer timing and native entry counts. The generated fixed-turn sweep
checked 97,415 turns without a difference, of which 46,709 ran natively
and 8,373 exercised chaining. Under protocol 37, resident and dynamic tests also require Count and
Cause reads in a delay slot to sample the prefix before the pair (#1295).

The three lanes repeat the previous pilot protocol on the same machine.
Rust O2 used the original pilot gate, C v2 used its release gate, and
C v3 used a freshly rebuilt release gate and K10 libraries. Build times
exclude building those tools. The cold runs start with separate empty
shard caches. Warm runs reuse the cache and link a new executable.
The fields/s medians use six rotating, untraced 120-field runs per lane.

| Key | Lane | Cold (s) | Warm (s) | Warm hits / units | Fields/s |
| --- | --- | ---: | ---: | ---: | ---: |
| `c2e8d6f62dc7` | Rust O2 | 39.79 | 3.53 | 17 / 17 | 81.11 |
| `c2e8d6f62dc7` | C v2 | 4.55 | 3.89 | 17 / 17 | 46.28 |
| `c2e8d6f62dc7` | C v3 | 5.05 | 3.93 | 28 / 28 | 76.74 |
| `49acd3885f13` | Rust O2 | 17.40 | 5.14 | 2 / 2 | 164.56 |
| `49acd3885f13` | C v2 | 6.04 | 5.54 | 2 / 2 | 145.09 |
| `49acd3885f13` | C v3 | 5.63 | 5.42 | 10 / 10 | 165.84 |

Separate CPU and field traces matched all 120 data rows byte for byte
on each key across all three lanes. Headers agreed after removing only
the artifact policy digest. All runs matched Rust's instruction counts
by origin. Neither key executed a proven overlay image.

Both C v3 cold builds took under six seconds. Relative to the Rust runs
in this sample, C v3 trailed by 5.4% on `c2e8d6f62dc7` and led by 0.8%
on `49acd3885f13`. Neither reached the earlier 84.94 and 170.02 fields/s
respectively. A separate 1 ms sampling profile of the first key found
245 leaf samples in thread-local access (`_tlv_get_addr`), 141 in
`run_hot`, 140 in `Shard::finish_turn` and 117 in `Shard::run`. This
identifies remaining work on checked exits and host access, without
attributing the throughput gap to a single function.

### Reuse an exact field link

For an inter-worktree baseline use [probe-at-main](PIPELINE.md#aot-field-baseline).
It passes `--driver-cache --cache-only` for a lookup. An absent or invalid
shard or driver yields `status=cache_miss` and no executable. Admission
refusals stay distinct and never trigger a retry as a cache miss.

Build discover and K10 once from the same clean revision as above. With
`fn64_aot_env` active, add `--driver-cache` to `build-aot-probe` and use a
new `--out` each time. Without the flag the driver always links. Use a
fresh private `TMPDIR` for a completely cold study. Stage A always uses
the O1 gate preset and never reads this executable cache.

The opt-in cache requires a clean non-PGO stamp from both tools. It runs
after discovery, live emission and shard validation. Its key covers the
revision, normalized ROM, driver and ordered shard content, preset and
flags, linked runtime, K10 and dependency libraries, native inputs and host
toolchain. Changing a library search path or adding an unrelated archive
there may conservatively miss. Boot captures remain ineligible.

On Unix, `$TMPDIR/fn64.aot-driver.v1` holds the newest 32 published
executables and their receipts, private to the owner. A key lock covers
lookup through publication. A verified copy goes to the requested output.
A missing or corrupt receipt or digest forces a new link. Measure
`driver_cache.hit` separately from shard `cache_hits`: `driver_secs` is zero
on a hit, and `driver_cache.cache_secs` includes validation and lock wait.
The build receipt also reports preparation, shard emission and compilation
times. Always run the resulting binary for current performance evidence.

### Field build census

After argument parsing, `build-aot-probe` writes a
`fn64.aot-probe.build.v1` JSON record on stdout. Keep stderr separate for
private diagnostics. Count the `refusal.reason` field only when `status` is
`refused`. A refusal, a tooling `error` and `interrupted` (a signal ended a
compiler, which says nothing about the ROM) all exit 1. A successful build
exits 0 with `status` set to `built` and `rom_sha256` set to the digest of the
normalized ROM it compiled. A missing or malformed record is a tooling failure.
`timing_revision`, `fn64_sha`, `dirty`, `profile`, `overlay_policy` (the value
of `--overlays`), and `capture` (`"none"` or
`"receipt:<words>:<images>:<receipt_sha256>"`) say how it was built. When
`--observed-store <dir>` (with optional `--observed-words` / `--observed-images`
caps) is passed under `--overlays native`, the record also carries
`observed_plan_digest` (bound into `fn64-shell`'s `CacheIdentity`) and
`observed_report` (plan digest, limits, page count, missing/corrupt blobs,
staged/native word counts, exclusions, and lost words). The shell
stores a game only if its build identity matches all of them (including any
bound `observed_plan_digest`). When an attended solo session flushes a newer `observed/plan.json` on clean
exit, the shell preserves any intact `Untried` build of the same engine so its
trial finishes first, keeps any trial-passed working native build active under
`Standing::RefreshObserved` / `Standing::RefreshUntried`, stages and trials the
upgraded build in `refresh/`, promotes it atomically only on trial pass, binds
build/trial failure records in `failed.json` to the exact `observed_plan_digest`
that was built, and stores active-build early-crash verdicts separately in
`crashed.json`. The `cold` object preserves cold-discovery counts
(`composed_banks`, `unsupported`), `overlays` counts proven overlays and
resident gaps, and `capture_report` (present when `--boot-capture` is passed)
records the receipt digest, limits, staged/native/Tier-A word counts,
`failed_root_walks`, exclusions, and lost words. A test in fn64-discover writes
[one report of each kind](samples/aot-build-report.jsonl) through the code above,
and a test in fn64-shell reads the same file as its builder's output.
The same test compares the driver it renders for the shell with
[a sample driver](samples/aot-shell-driver.rs). fn64-abi compiles and runs that
sample to show that a game's overlays are adopted. After a change to the driver,
write the new text to the sample.

| Refusal reason | Meaning |
| --- | --- |
| `boot_capture_not_supported` | `FN64_BOOT_CAPTURE_RECEIPT` was set in the environment (cold discovery refuses env receipts; use `--boot-capture` with `--overlays native` for guarded post-plan captures). |
| `rom_too_large` | The input exceeds the size limit. |
| `discovery_rejected`, `preparation_rejected` | Discovery or gate preparation rejected the input. |
| `unsupported_destinations` | The scoreboard has a nonzero unsupported `count`. |
| `unreached_overlays` | The resident bank was the only emitted bank, but composition included others. |
| `multiple_banks` | The pack has multiple emitted banks. |
| `missing_resident_bank`, `nonresident_bank` | No bank was emitted or the sole bank differs from the resident image. |

### Generated code profiles

`gate-rom-recompile` always uses the gate profile. The field command
`build-aot-probe` accepts one `--profile` preset from
`crates/fn64-discover/src/commands/gate_rom_recompile/build_profile.rs`.
The field baseline defaults to `gate`. Each play candidate selects the
same optimization level for the generated shards and driver. The driver
always uses four codegen units, except for `play-native`, which uses one and adds
`target-cpu=native`. Build its host library with the same target CPU.

| Preset | Optimization | Shard codegen units | Cross-crate LTO |
| --- | --- | --- | --- |
| `gate` | O1 | 1 | off |
| `play-o2`, `play-o3` | O2, O3 | 1 | off |
| `play-o2-cgu4`, `play-o3-cgu4` | O2, O3 | 4 | off |
| `play-o2-thin`, `play-o3-thin` | O2, O3 | 1 | ThinLTO |
| `play-o2-cgu4-thin`, `play-o3-cgu4-thin` | O2, O3 | 4 | ThinLTO |
| `play-native` | O1 | 1 | off |

Build the K10 runtime once with `scripts/build-aot-gate.sh --k10` and
reuse its Cargo messages for every candidate. That build embeds LLVM
bitcode throughout the runtime dependency graph. The ThinLTO presets
also retain bitcode in the shard archives and request ThinLTO at the
driver link. The other play presets (including `play-native` and the
`--shell` desktop runtime) disable local and cross-crate LTO and omit
embedded bitcode. The gate preserves its existing rustc arguments and
cache keys.

The field builder prints a JSON receipt with the source revision, preset,
actual compiler arguments, cache hits, shard compilation and driver times,
total build time, unique shard archive bytes and executable bytes. Archive
bytes exclude sidecars. The shard key includes its actual compiler flags.
Use a fresh private cache for each cold measurement and reuse the published
executable for repeated field runs. Match the revision and preset in each
AOT record to the build receipt. Compare the traces against the O1 baseline
before using interleaved untraced rates to select a play profile.

### Pinned AOT canaries

Any change that can alter emitted code must also pass the three pinned cold
Stage A canaries at the release opt-level. These are the smallest, median and
90th-percentile passing ROMs by emitted pack words. The ROM digests stay out
of git: the set lives in a local `fn64.gate-canaries.v1` file whose schema is
documented in `scripts/gate-canaries.py`. The script fails loudly if that file
is missing, and it records the file's own sha256 in its receipt.

```sh
nice -n 10 scripts/pipeline-slot.sh -- python3 scripts/gate-canaries.py \
  --canaries "$FN64_GATE_CANARIES" --binary "$gate_bin" \
  --cargo-artifacts "$run_dir/cargo.jsonl" --jobs 6 --out "$run_dir/canaries.json"
```

A canary that fails its gate fails the run. Runner-digest drift against the
pinned value is reported but does not fail the run, because a commit that
changes codegen changes runner bytes on purpose.

### Field-indexed replay

A linked shell and K10 accept the same nonempty JSON array of port-one
inputs. Each row is `[buttons, stick_x, stick_y]` with an unsigned 16-bit
button mask and signed 8-bit axes. For example, `[[0,0,0],[32768,20,-10],[0,0,0]]`
drives three fields. The pad stays fixed across all reads in a field, even
when the game polls more than once or skips a poll. Both diagnostics use the
K10 pump. It stops at the VI edge, so guest work awakened by that edge
sees the following row. The interactive shell retains its own pacing and
post-retrace drain. The Stage D probe plays the same array on its own field
clock ([STAGE-D.md](STAGE-D.md#fixed-input-scripts---field-scripts)). The shell's separate
`--controller-replay` advances on successful reads.

Run these commands from the repository root with matching private inputs
and a linked shell. Use a new output path for the shell. K10 requires
`--fields` to match the array length and rejects `--press-a-at` during replay.

```sh
scripts/pipeline-slot.sh --pool run -- "$SHELL_BIN" --rom "$ROM" --boot-context "$BOOT" \
  --render wgpu --field-replay "$PADS" --field-record "$OUT/shell.json"
scripts/pipeline-slot.sh --pool run -- "$K10_BIN" --rom "$ROM" --fields 3 \
  --field-replay "$PADS" --record "$OUT/probe.json"
```

For each completed field, `field_cpu_ns` records the calling emulation
thread's CPU nanoseconds around the pump. Boot, pacing sleeps, render-worker
CPU, hashing and JSON output are excluded. The diagnostic requires a thread
CPU clock and one VI interrupt per pump. Compare only complete runs with
matching normalized ROM and input file digests (`rom_sha256` and
`field_replay_sha256`), equal field counts and zero unsupported presents.
Each `frame_hashes` entry is the last ready post-VI RGBA FNV-1a hash from
that pump or `null` if none arrived. As in K10, an initial ready field with
zero extent keeps the initial hash `0000000000000000`. Compare the full vector before using
timings. Two all-null vectors alone establish no visual parity.

On a wgpu host, `python3 -I scripts/test-shell-field-replay.py` builds and
runs the synthetic cold shell twice: with a guest that returns, and with one
that leaves an idle thread running. Neither renders, so the test expects three
ready fields with zero extent. If play uses the issue clock, `--input-probe`
then runs three fields of play. The block clock's pump needs VI running before
its first field, which neither guest does. The fixtures have no recognized IPL3
and cannot pass K10 boot discovery. Stage A block receipts do not supply
the linked shell inputs described in [DESIGN.md](DESIGN.md).

## Mechanical discovery feedback

For a previously built `fn64-discover` binary, use the compact feedback path
before requesting a full JSON artifact. It runs the same selected mechanical
strategy and trace fold, but deliberately skips the byte-granular ledger and
the full fact-log serialization. The wrapper compares a content-free summary
receipt across runs, enforces a per-run wall-clock bound, and emits only a
path-free timing receipt:

```sh
scripts/profile-discovery-loop.zsh \
  --bin /path/to/fn64-discover \
  --rom /path/to/local/game.z64 \
  --runs 3 --max-seconds 120
```

`--bin` can instead be supplied through `FN64_DISCOVER_BIN`. Optional evidence
and trace files are passed with `--evidence` and repeated `--trace`. The
underlying `fn64-discover --summary` output is observation-only: it contains a
normalized-ROM digest, strategy outcomes, coverage, and a self-hash, but no
paths, ROM bytes, fact log, ledger, or admission authority. Use the normal
`--out facts.json` route whenever downstream work needs the complete artifact.
`--summary --prove-owners` is the heavier schema-v2 corpus path: it composes
bank snapshots and retains only content-free owner/blocker, executable-range,
and indirect-resolution aggregates. `rom-frontier.py` records per-ROM wall
time and samples direct-process RSS once per second; that peak is a lower
bound between samples, not an enforced limit. Its default of two concurrent
owner-proof children is intentionally independent of CPU count, and should be
raised only after measuring memory headroom.
The automatic strategy pass normalizes the ROM once, evaluates each mechanical
Phase-2 recovery once, then runs Phase-3 candidate harvest only on the selected
database. Strategy outcomes and the selected fact log remain deterministic;
losing strategies no longer pay the harvest cost merely to report their
mapping counts.

### Cold function-training loop

Build a sealed ROM-only training workspace once, then reuse its validated
identity for attribution experiments:

```sh
mkdir -m 700 /absolute/private/new-cold-workspace
cargo run -p fn64-discover --bin fn64-discover -- produce-snapshot-workspace \
  --training /absolute/private/game.z64 /absolute/private/new-cold-workspace

cargo run -p fn64-discover --bin fn64-discover -- validate-training-workspace \
  /absolute/private/new-cold-workspace

mkdir -m 700 /absolute/private/new-attribution-workspace
cargo run -p fn64-discover --bin fn64-discover -- attribute-known-functions \
  /absolute/private/new-cold-workspace \
  /absolute/private/dump.toml \
  EXPECTED_NORMALIZED_ROM_SHA256 EXPECTED_DUMP_SHA256 \
  /absolute/private/new-attribution-workspace
```

The output directory must be a new private workspace outside Git. The producer
publishes the schema-v4 workspace envelope with snapshot wire v6, a v3
address-space-aware candidate receipt, cold provider-set algorithm v3, and no
answer key. Candidate receipt v3 adds the typed
`SemanticCallableArgument` detector derived during composed authority closure;
it does not turn other structural candidates into authority. Run
`validate_training_workspace` before giving any later process a
label path; it streams the candidate receipt and each bank once and prints only
counts, elapsed time, and binding digests. A 2026-07-30 cached OoT sample
produced the pre-handler-provider schema-v3 baseline of 471 banks and a roughly
106 MiB workspace in about 46 seconds at 448 MiB peak RSS. The historical
snapshot-v4 handler-provider run retained the same 471 banks, peaked at 469 MiB, and its
cached key-free validation visited 5,721,664 bank bytes, 115,434 facts, and
13,196 candidates in 1.04 seconds. Reuse the sealed
workspace for scoring and miss-cluster iteration instead of rerunning ROM
discovery. The attribution command validates the entire cold workspace before
opening the digest-pinned label file, writes one create-new bounded report, and
uses `candidate_matched` rather than `found`: an exact cold candidate is not
yet proof of a function owner or extent.

The 2026-07-30 handler-table increment was also applied key-free to held-out
SM64 before its digest-pinned key was admitted: it added 30 exact bodies from
37 new candidates (two interiors and five outside) at 296 MiB producer peak
RSS. This is the minimum standard for adopting a learned detector: a target
key cannot influence the application artifacts, and the report must retain
both the gain and the newly introduced candidate errors.

The subsequent bounded prologue-prefix refinement recovered seven additional
OoT bodies and two held-out SM64 bodies with no matched-to-missed transition.
It also removed 99 and 33 interior candidates respectively by relocating the
same prologue evidence to an independently structural boundary; it did not
change proof state. Strict digest-pinned A/B artifacts retain the private
evidence; repository tests do not retain or recheck those artifacts.

Snapshot v5 then publishes typed semantic callback/thread entry claims that
the earlier closure retained only as roots. A fresh key-free OoT application
recovered one additional body and reduced `ProvenCodeNoEntry` from three to
two without another candidate error; held-out SM64 had no status or population
change. The focused semantic recovery passed ten consecutive clean runs. This
is a narrow authority repair rather than a reason to continue optimizing
candidate-entry recall ahead of executable-source and writer closure.

Do not use `gate_decomp_functions` as the cold producer: that historical gate
derives `code_end` from the answer key before it discovers candidates. It
remains useful for regression comparisons. For generalization claims, train on
the labeled corpus, freeze the mechanism, and validate it on a separately
sealed held-out ROM; the application run itself receives no target key or
target-specific constants.

For a repeatable corpus fold, use `scripts/cold-training-fold.py`. Its three
create-new phases are `prepare`, `freeze`, and `grade-heldout`; `--help` lists
the required manifest and digest pins. `prepare` creates and validates every
cold workspace, but admits labels only for the declared training IDs.
`freeze` binds a canonical mechanism receipt to that training receipt.
`grade-heldout` accepts the held-out label only through a separate,
freeze-bound admission receipt. The receipts bind stable private copies of the
ROMs, labels, and exact tool executables; subprocesses have bounded output and
run in isolated process groups owned and sampled directly by the orchestrator.
Each child group defaults to a 2,048 MiB aggregate-RSS ceiling and a 40%
system-free floor, sampled immediately after launch and then every 1,000 ms;
sampling failures, either threshold, or any same-group
descendant left after a successful leader exit kill the exact group and fail
the phase. `prepare` accepts `--max-rss-mib` and `--min-free-percent`, records
the selected limits in its receipt, and `freeze` carries them forward.
`grade-heldout` must use exactly those frozen values, so a later invocation
cannot silently loosen the envelope. The RSS/free signals are sampled rather
than kernel-enforced, so short overshoot between samples remains possible.
Before either attribution receipt is accepted, the frozen attribution
executable reparses the staged cold workspace and staged answer key, rebuilds
the exact report, and rejects any typed, relational, counter, or byte mismatch.
It returns only a bounded path-free validation summary containing the exact
report-byte digest; the orchestrator compares that digest with a stable,
streaming post-validation hash instead of parsing the potentially 128 MiB
report again. Final directory publication uses macOS exclusive rename and
fails if any destination appears before the rename completes.
Prepare and grade publish by atomic directory rename. This proves only
`held_out_key_admitted_by_orchestrator=false` through freeze; it is not a claim
that some process outside the orchestrator could not read the key. Exercise
the no-ROM adversarial harness with:

```sh
python3 scripts/test-cold-training-fold.py
```

### Rank the next discovery mechanism

After producing a digest-pinned attribution report, derive a bounded local
opportunity ranking without rerunning discovery:

```sh
python3 scripts/mechanism-opportunity-ranking.py single \
  --report /absolute/private/known-function-attribution.json \
  --expected-report-sha256 REPORT_SHA256 \
  --evidence-id oot --family zelda \
  --output /absolute/private/new-opportunity-ranking.json
```

The create-new, mode-0600 artifact is answer-derived diagnostic evidence for
training the *next* mechanism only. It cannot feed discovery on the current or
evaluated ROM. It ranks opaque ROM-local section/bank clusters by distinct
bodies and declared function bytes, retains full totals under `--top`, and
reports physically contiguous missed runs and matched-function bracketing.
Candidate proximity is explicitly an unbanked addressed approximation because
the addressed candidate identity has no bank. Single-report validation checks the
pinned file digest, strict ASCII schema/geometry/totals, and the report's
serde-compatible canonical digest, but does not reconstruct the report from
the cold workspace; that boundary is recorded in the output. Exercise it with:

```sh
python3 scripts/test-mechanism-opportunity-ranking.py
```

### Compare two attribution experiments

When an experiment changes a frozen mechanism, compare its two independently
produced, digest-pinned reports before promoting the result:

```sh
python3 scripts/mechanism-opportunity-ranking.py ab \
  --baseline-report /absolute/private/baseline-known-function-attribution.json \
  --expected-baseline-report-sha256 BASELINE_REPORT_SHA256 \
  --followup-report /absolute/private/followup-known-function-attribution.json \
  --expected-followup-report-sha256 FOLLOWUP_REPORT_SHA256 \
  --output /absolute/private/new-attribution-ab.json
```

The mode reuses strict report validation for both inputs, then rejects a ROM,
answer-key, answer-denominator, or non-marker body-denominator mismatch. Its
create-new mode-0600 JSON stays outside Git and contains only binding digests,
baseline/follow-up totals and deltas, body-status transition counts,
candidate-status deltas, and opaque detector population/addition counts. It
never publishes function names, addresses, source paths, or raw detector
labels. The report remains answer-derived diagnostic evidence, not discovery
input for either compared ROM.

The A/B v2 receipt records each input envelope and candidate-receipt identity.
Same-schema comparisons are labeled as such. An exact historical V1 baseline
may be compared with a current V2 report, but the result is explicitly
`cross_schema_unprojected_total_delta`: it measures the total observed change
and cannot by itself attribute that change to one mechanism or authorize
discovery.

### Discovery code test tiers

Use the smallest test artifact that covers the edit. A nextest expression still
asks Cargo to prepare every test target in the package; for `fn64-discover`
that currently means 134 targets even when the expression selects one test.
The supported loops are therefore:

```sh
# Unit/data-flow iteration: builds and runs only the core library test binary.
scripts/guarded-cargo-test.zsh -p fn64-discover-core --lib FILTER

# One integration-test binary.
scripts/guarded-cargo-test.zsh -p fn64-discover --test TEST_TARGET FILTER

# Milestone/package gate: prepares and runs the complete nextest inventory.
scripts/guarded-nextest.zsh -p fn64-discover-core -p fn64-discover
```

Both wrappers serialize Cargo compilation explicitly and execute inside a
sampled 4 GiB process-group/40%-free-memory envelope. The test wrapper also
serializes libtest. The nextest wrapper binds `CARGO_BUILD_JOBS=1` because
nextest's own `-j1` controls test processes, not Cargo compiler concurrency.

## 1. `scripts/native-emit.sh` — cache the deterministic whole-ROM emit

The cache captures the ROM, config, referenced symbol dump, optional profile,
and workspace executable reported by Cargo. It hashes those exact bytes and
the ROM path recorded in the gap report. Each hit verifies the SHA-256 of the
manifest, report, crate root, and every source shard. A fresh emit reads
private copies of the captured inputs and publishes the complete generation
under `$FN64_EMIT_CACHE` (default `/tmp/fn64-emit-cache`). Callers receive
its directory on stdout. Concurrent misses for the same key share one emit.

```sh
./scripts/native-emit.sh --selftest
./scripts/native-emit.sh --dry-run
RECOMP_RS_DIR="$(./scripts/native-emit.sh)"
./scripts/native-emit.sh --force   # compare one fresh emit with any verified generation
./scripts/native-emit.sh --audit   # compare two fresh emits and any verified generation
```

The driver build and each fresh emit run in separate guarded process groups
with a 2048 MiB limit and 40% minimum free memory. The Cargo build uses
`-j1`. A failed or divergent emit preserves the previous generation.
`scripts/lane-parity.sh` uses this cache when `RECOMP_RS_DIR` is unset.
The WM2000 play launcher manages its own emission and reuse receipt.

On the local NWXE cartridge, two fresh snapshot-mode emits and the retained
ordinary emit matched across all 67 generated files (42,080,005 bytes).
The next ordinary cache lookup reused the audited tree. The private receipt
is `2026-12-05-widescreen/installed-native/rom-emit-snapshot-audit/verified.json`.
The fast local review gate runs the cache tests with a synthetic cartridge.

## 2. Shared `CARGO_TARGET_DIR` — reuse compiled deps across worktrees
Every worktree cold-compiles the same deps into its own `target/` (GBs, minutes).
A shared target dir lets jobs reuse each other's builds. Measured: a fresh
worktree building `fn64-runtime` with the shared target = **0.05s (full reuse)**
vs a cold compile. Set it for every job build:
```
export CARGO_TARGET_DIR=/tmp/fn64-shared-target
```
The boot and shell manifests now select live-IMEM LLE without translated-ucode
dependencies, so their lockfiles do not cross-pin a sibling fn64-audio checkout.

## The combined fast rs-boot loop
```
export FN64_GAME_DIR=/path/to/your/rom-derived/workspace  # no default: set it
export CARGO_TARGET_DIR=/tmp/fn64-shared-target
export RECOMP_RS_DIR="$(./scripts/native-emit.sh)"
export FN64_RECOMP=rs
# build via recomps/wm2000/packages/oot-boot/rs/Cargo.toml (crate emit compiles in parallel,
# incremental after the modcrate fix) -> run ./oot
```

## Late gameplay state/task differential

`OOT_STATE_TRACE=1` revalidates the live `Play_Main` allocation on every swap
and reports control, player, and generated-C-grounded `RoomContext` load state.
To compare selected RT64 task indices without committing game data, add:

```sh
export FN64_GFX_TASK_DUMP=4149,4289
export FN64_GFX_TASK_DUMP_DIR="$PWD/.eyegate/r6"
```

Each report contains the `OSTask`, independent reference triangle count, full
F3DEX2 command walk, resolved segment/DL targets, and bounded content
fingerprints. `.eyegate/` is evidence-only and remains untracked.
Dispatch every rs-lane job with these exports; it reuses the cached
emit + the shared compiled deps instead of redoing both.

## Which post woke the boot thread?

Replay two synthetic fields in HostKernel order without a ROM. The test runs with
`FN64_DEBUG_SEND` off and on and compares executor state and the default trace.

```sh
cargo test -p fn64-runtime --lib retrace_delivery_replay -- --nocapture
```

In `Shared`, three sources post `0x31` to `0x1000` at cycle 1000.
VI (event code 7, logged as `OsEvent(7)`) wakes thread 7.
`ViManager` fills the slot and `Timer(8)`
(armed by thread 8) finds it full. This follows the integrated clock order
in `fn64-abi/src/host.rs`. The standalone executor ticker runs timers first.

For a boot capture, set `FN64_DEBUG_SEND=1` at launch to log posts to stderr.
Unregistered and skipped targets produce no post. Use a temporary probe
like the fixture to sample `event_registration(OS_EVENT_VI)`,
`vi().evidence_snapshot()` and `control_evidence_snapshot()` immediately
before two VI deadlines. Check the run queue and pending resumes after
delivery, before scheduling.

- No VI target? Check registration. A divisor of two with phase 0 → 1 → 0
  should post once on the second field.
- `Full` leaves the existing messages in place. Check the consumer.
  For `Enqueued`, compare the destination with the blocked receiver's queue.
- `Woke(id)` hands the message straight to a waiter. If it stays pending,
  check scheduling. Confirm `ThreadSwitch(Woken)` and the receive return
  before following the guest toward task submission.

## RDRAM layout, writer topology, and live timing loops

The recurring native-word/guest-byte layout class has a sub-second structural
gate. Run both modes when touching any host/device/RDRAM boundary:

```sh
scripts/lint-rdram-layout.py --selftest
scripts/lint-rdram-layout.py
scripts/lint-writer-channel-topology.py --selftest
scripts/lint-writer-channel-topology.py
scripts/lint-compiler-memory-safety.py --selftest
scripts/lint-compiler-memory-safety.py
recomps/wm2000/scripts/lint-wm-shard-dependencies.py --selftest
recomps/wm2000/scripts/lint-wm-shard-dependencies.py
```

The writer-topology sweep locks the sealed `DmaMemory` implementation
denominator, the sole SI/SP device write sites, and the canonical ABI's exact
PI/SI/SP producer-to-notification mapping. It is intentionally structural: it
does not complete a writer channel because the installed program model still
does not bind host-function identities and effects strongly enough to prove
that every reachable device path uses the canonical adapter.

The WM shard sweep resolves every production-root dependency path to its leaf
package and requires exact agreement with the shared generator and prepared
materializer inventories. Its negative fixtures reject both a missing
resident-tail package and the obsolete pre-split `wm2000-block-shard-15`
identity without running Cargo or reading a ROM.

For a cold, compiler-side measurement of one generated WM2000 shard without
touching accumulated Cargo targets, use:

```sh
recomps/wm2000/scripts/profile-wm2000-shard.zsh --selftest
recomps/wm2000/scripts/profile-wm2000-shard.zsh --dry-run
ROM=/path/to/local/NWXE.z64 recomps/wm2000/scripts/profile-wm2000-shard.zsh
```

The default is the historically worst overlay shard. The real run uses a fresh
retained target, one Cargo job, and the common 2 GiB/40%-free guard defaults.
Its summary is path-free and reports cold graph-plus-shard wall time, peak RSS,
generated source shape, and rlib size; the retained sanitized log contains the
finer build-script phase timings. The JSON also reports exact semantic-body
slot totals at the current 2 KiB subrunner boundary and the candidate 64 KiB
artifact boundary, so block-reuse ideas can be rejected before changing or
compiling an emitter. It never removes old targets or prints the ROM pathname.

Static-frontier and current-scorecard host binaries default dev debug info to
line tables (`CARGO_PROFILE_DEV_DEBUG=1`). Full debuginfo was measured at a
2,160 MiB process-tree sample and was terminated by the 2 GiB guard; line
tables completed the identical static producer at a 1,414 MiB peak. This does
not change generated guest code or receipt content, and an explicit caller
value still overrides the feedback-loop default.

The compiler-memory sweep fixes ordinary scoped production build/profile
defaults at 2048 MiB aggregate process-group RSS and a 40% system-free floor,
and rejects an unguarded Cargo compiler command in those entrypoints. Generic
local wrappers still accept explicit `FN64_GUARD_MAX_RSS_MIB` and
`FN64_GUARD_MIN_FREE_PERCENT` overrides; generated-build authority does not.
Its v5 contract binds a 4096 MiB/40% envelope. The sweep also covers
`native-emit.sh` and `lane-parity.sh`: their emitter, authority-test, C-lane,
and Rust-lane phases are independently guarded and remain sequential. Use
their `--selftest` and `--dry-run` modes for a no-ROM/no-Cargo contract check.
The WM selected-build exception is exactly two Cargo jobs; its verifier clears
the ambient environment and binds the explicit CLI/environment job count into
the v5 build authority.

The emitted-runner compile-and-run tests select their dev-interpreter rlib by
an artifact marker stored in a feature-gated source module. Keep the literal
out of cfg-disabled items in `lib.rs`: rustc metadata can retain those tokens
in an AOT-only rlib and make a mixed-feature target choose the wrong artifact.
The separate module makes ordinary shared targets reliable again; an isolated
target remains the cleanest feature-graph diagnostic.

The supported private acquisition path for one reproducible executable-image
group is likewise bounded and serialized:

```sh
recomps/wm2000/scripts/capture-wm-executable-image-group.zsh --selftest
recomps/wm2000/scripts/capture-wm-executable-image-group.zsh \
  --producer /absolute/path/to/mupen_trace \
  --core /absolute/path/to/libmupen64plus.dylib \
  --rsp /absolute/path/to/rsp-plugin.dylib \
  --rom /absolute/private/path/NWXE.z64 \
  --out-dir /absolute/private/path/new-vector-captures \
  --group-name FN64_EXECUTABLE_IMAGE_GENERAL_EXCEPTION \
  --image-id general-exception-preamble \
  --capture-pc 0x80000180 --first-pc 0x80000180 \
  --start 0x80000180 --word-count 4 \
  --steps 400000 --timeout-seconds 600
```

It defaults to three independent runs, the canonical minimum. Each producer
owns a fresh 2048 MiB/40%-free guarded process group and receives only the
allowlisted public-debugger capture environment under `env -i`. A zero exit
without both `image.json` and `boot-context.json` is still failure. After all
runs, a guarded `cargo run -j1` invokes the canonical
`parse_reproducible_executable_image_group` parser and binds the result to the
requested ROM, group, image identity, and geometry. Success prints one
path-free receipt; paths, captured words, producer output, and diagnostics stay
inside the caller-owned mode-0700 directory. Supply `--runs N` for more than
three observations. The output directory must be absent and outside this
repository.

### Build and compare one exactly withheld WM entry

Build the pure-AOT and `dynamic-withheld` hosts from one private input set with
two guarded, lane-isolated Cargo targets under one reusable private root:

```sh
ROM=/absolute/private/NWXE.z64 \
FN64_BOOT_CONTEXT=/absolute/private/boot-context.json \
FN64_EXECUTABLE_IMAGE_GROUPS=FN64_EXECUTABLE_IMAGES \
FN64_EXECUTABLE_IMAGES=/absolute/private/image-1.json:/absolute/private/image-2.json:/absolute/private/image-3.json \
recomps/wm2000/scripts/build-wm2000-withheld-pair.zsh \
  /absolute/private/new-wm-withheld-build
```

The destination must not exist and must remain outside the repository. The
builder checks both feature graphs, then runs the AOT and dynamic `--locked`
builds serially under a 4,096 MiB/40%-free,
one-hour-per-lane default guard. It retains distinct executables, sanitized
logs, per-lane guard JSONL, and a path-free build-local receipt. The receipt
binds private-input, capture-group, manifest, lock, guard, checker, and binary
digests, but deliberately carries no release or static-discovery authority.
The targets live at `cargo-target/aot` and
`cargo-target/dynamic-withheld`. Keeping their Cargo fingerprints separate
prevents either feature graph from evicting the other's freshness state.
Receipt v4 omits the former standalone dynamic `cargo check`: the retained
dynamic build compiles the same source and feature graph and additionally links
the executable, while avoiding a dynamic-to-AOT-to-dynamic Cargo feature flip.
The comparator accepts retained v3 receipts under their exact legacy field set
and v4 receipts under the smaller exact field set; fields cannot be mixed
between versions.

The retained attempt-17 v4 pair, seeded from the completed attempt-16 Cargo
cache, built AOT in 33 seconds at 755 MiB peak tree RSS and dynamic-withheld in
32 seconds at 751 MiB. Its receipt is
`/private/tmp/fn64-wm-exact-entry-pair-20260731-17/receipt.json`; this is one
private build measurement, not a repeat-count performance result.

Persistent-cache attempt 22 populated both lane caches in 1,354 seconds AOT
and 1,335 seconds dynamic-withheld, peaking at 1,480 and 1,482 MiB. With no
source or input change, attempt 25 then completed the same builds in one and
two seconds, emitted zero shard `Compiling` lines, and produced byte-identical
binaries. Its receipt is
`/private/tmp/fn64-wm-exact-entry-pair-20260731-25/receipt.json`. These are one
cold pair and one warm pair, not repeat-count performance evidence.

After an interrupted or failed attempt, seed a new immutable attempt from its
retained private Cargo target root:

```sh
FN64_WM_PAIR_CARGO_CACHE_SEED=/absolute/private/prior-attempt/cargo-target \
ROM=/absolute/private/NWXE.z64 \
FN64_BOOT_CONTEXT=/absolute/private/boot-context.json \
FN64_EXECUTABLE_IMAGE_GROUPS=FN64_EXECUTABLE_IMAGES \
FN64_EXECUTABLE_IMAGES=/absolute/private/image-1.json:/absolute/private/image-2.json:/absolute/private/image-3.json \
recomps/wm2000/scripts/build-wm2000-withheld-pair.zsh \
  /absolute/private/new-wm-withheld-build
```

The builder APFS-clones each lane into the matching new lane and still executes
both feature gates and both builds. A legacy flat target is cloned into both
lanes so older attempts remain usable. The seed is recorded only as
caller-provided, untrusted acceleration; its path and contents carry no receipt
authority.

For repeated local iteration, keep the lane targets at stable absolute paths
instead of relocating a copied target on every attempt:

```sh
mkdir -m 700 /absolute/private/wm-pair-cache
FN64_WM_PAIR_CARGO_CACHE_ROOT=/absolute/private/wm-pair-cache \
ROM=/absolute/private/NWXE.z64 \
FN64_BOOT_CONTEXT=/absolute/private/boot-context.json \
FN64_EXECUTABLE_IMAGE_GROUPS=FN64_EXECUTABLE_IMAGES \
FN64_EXECUTABLE_IMAGES=/absolute/private/image-1.json:/absolute/private/image-2.json:/absolute/private/image-3.json \
recomps/wm2000/scripts/build-wm2000-withheld-pair.zsh \
  /absolute/private/new-wm-withheld-build
```

The cache root must be an existing non-symlink directory outside the
repository. The builder takes an atomic cache-root lock, builds directly in
its `aot` and `dynamic-withheld` lanes, then APFS-clones both into the fresh
result's `cargo-target` snapshot. An interrupted run retains progress at the
same cache paths. The persistent cache is untrusted acceleration: both Cargo
commands still execute, only newly retained binaries enter the comparison, and
the cache path is redacted from logs and receipts. Do not set the persistent
root and `FN64_WM_PAIR_CARGO_CACHE_SEED` together. The lock is released before
failure-log sanitization so an early guard failure cannot strand it.

Run the operational comparison with a deterministic controller schedule:

```sh
ROM=/absolute/private/NWXE.z64 \
FN64_BOOT_CONTEXT=/absolute/private/boot-context.json \
FN64_WM_PAIR_RECEIPT=/absolute/private/new-wm-withheld-build/receipt.json \
FN64_WM_AOT_BINARY=/absolute/private/new-wm-withheld-build/wm2000-block-boot.aot \
FN64_WM_DYNAMIC_BINARY=/absolute/private/new-wm-withheld-build/wm2000-block-boot.dynamic-withheld \
recomps/wm2000/scripts/wm2000-withheld-rdram-diff.zsh \
  /absolute/private/controller-schedule.json 100000 2000000
```

Both binaries retain the complete static catalog and must report the same
canonical program and resolver-install identities. The wrapper leaves the AOT
lane unchanged and sets `FN64_DYNAMIC_WITHHOLD_CANONICAL_ENTRY=1` only for the
dynamic lane. That
token selects the already validated installed entry `ExecutionKey`; no other
catalog member is accepted. The operational unified dispatcher redirects that
entry to dynamic mapped execution once, without removing a bank or changing
static program identity. The guard clears only after that attempt charges
positive dynamic work; normal static dispatch budgets and executable-mutation
reconciliation then resume. The dynamic lane must reach the baseline's exact
global guest-work count and report
one per-attempt proof naming the installed entry with
`charged_instructions > 0` and `unsupported_exits == 0`, report zero dropped
identities, and match full logical RDRAM plus canonical device, executor, and
ABI-host digests. Telemetry schema
`fn64.wm2000.dynamic-withheld-telemetry.v2` records the selected `bank` and
`pc`, selection basis, that one attempt, and unchanged program/resolver
identities. Aggregate dynamic totals remain diagnostics and cannot prove that
the selected attempt charged work. The program-identity line and comparator
bind `resolver_install_sha256` as well as the canonical program identity. CPU
and continuation digests are compared only
when both lanes publish the same complete non-opaque thread set; otherwise the
comparison records `null` for those fields and does not call the result full
machine state. Publication digest v2 makes that operational comparison
partition-invariant by excluding only the validated most-recent slice charge;
it still binds cumulative work, CPU state, pending exit, and prepared
continuation. A one-instruction final slice may retire a straight instruction,
while an indivisible branch/delay pair fails loudly and produces no comparison
receipt. Exercise both wrappers without private inputs using
`recomps/wm2000/scripts/test-build-wm2000-withheld-pair.zsh` and
`recomps/wm2000/scripts/test-wm2000-withheld-rdram-diff.zsh`. The current exact-entry builder
and comparator wrapper contracts passed 10/10 consecutive runs after the
schema migration on 2026-07-31. The canonical ABI
publication and boot-harness digest suites independently passed the
deterministic bar.
One real-ROM v3 diagnostic reached 100,001 charged instructions in both lanes.
The exact withheld key `(0x81bf2e27273b27db, 0x80000400)` executed dynamically
once for one instruction with zero unsupported exits. RDRAM, CPU, device,
executor, ABI-host, continuation, scheduler steps, and simulation time matched.
Both publication diagnostics reported the same pending `ExecutableWrite`,
five-instruction last charge, cumulative charge 100,001, and no prepared
continuation. Evidence is retained at
`/private/tmp/fn64-wm-exact-entry-diff-20260731-25/{comparison.json,dynamic-telemetry.json,aot.log,dynamic.log}`.
This is one operational diagnostic only, not a ten-run parity claim.

For a ROM-bearing static-recompilation checkpoint, aggregate the gate-owned
receipts without rerunning discovery or Cargo:

```sh
scripts/static-recomp-scorecard.py \
  --closure-audit /private/tmp/fn64-score/nwxe.closure-audit-v3.json \
  --source-frontier /private/tmp/fn64-score/source.json \
  --writer-denominator /private/tmp/fn64-score/writers.json \
  --evidence-label historical
```

The scorecard is a read-only diagnostic aggregator. It rejects unknown schemas,
malformed fixed denominators, inconsistent headline counts, and receipts whose
ROM or program-model digests do not bind to one another. It cannot mint or
restore an authority. Existing receipt schemas do not bind the Git worktree,
so `--evidence-label current` additionally requires the explicit
`--ack-current-is-caller-attested` acknowledgement and remains labeled as a
caller assertion. Use `--format json` for comparisons. Static progress stays
multi-axis: zero `unsupported`, zero `dynamic_mips` for pure static execution,
a source/catalog frontier without known open findings, and eight completed
writer channels are reported separately rather than collapsed into a weighted
percentage. A verifier-owned writer-audit bundle can retain selected-build
series for all eight fixed channels:
Bootstrap/CPU/HostAbi/PI/RDP-renderer/RSP/SI/SP. The denominator atomically
accepts exactly the represented subset, including all eight rows when every
model-bound series is present. RSP audit mode selects LLE and arms immediately
before scheduling; a data-only writeback may prove the typed producer without
fabricating an executable-byte change. No private exact-ten series has run, so
these remain structural capabilities rather than production completion
evidence.

The retained outcome-8 checkpoint is a useful shape check for this loop: its
caller-attested current scorecard reports 1,823 unique destination VAs (1,810
`block_aot` / 7,240 bytes, 13 `dynamic_mips` / 12 bytes, 0 `unsupported`). The
dynamic bucket contains 3 concrete destinations and 10 indirect sites; the
concrete VAs are `0x8010211c`, `0x8013b744`, and `0x8013c3c0`.

Relative to outcome 6, the denominator contracted by 515 destinations, AOT by
503 destinations / 2,012 bytes, and dynamic by 12 destinations because
unsound ambiguous-generation authority was removed. The dynamic reduction is
a denominator artifact, not 12 coverage wins. Outcome 6's direct sources
comprised boot (2,800), overlay 2 (552), and overlay 3 (215); outcome 8 retains
only the boot source closure. The six previously unique targets are absent,
not closed. Thirteen prior concrete dynamic destinations disappeared with
those source closures, `0x8010211c` remains, and `0x8013b744` plus `0x8013c3c0`
newly appear as dynamic. Soundness improved, but admitted coverage regressed
pending typed activation-compatibility authority.

The sibling transfer inventory is 2,800 entries (2,660 guest, 137 host, 3
open), with 12 closed indirect sites. The source receipt differs from outcome
6 because its authority-derived inventory changed; the writer receipt remains
byte-identical. Compare the retained JSON sets rather than subtracting only
headlines.

The 2026-07-30 delay-entry-alias regeneration leaves outcome 8's scoreboard
identical: 1,810 `block_aot`, 13 `dynamic_mips`, and 0 `unsupported`. That is
the expected result while overlapping-generation activation remains outside
the authority set. It does improve the proof frontier at `0x8013b744`: the
overlay-2 block proof now preserves the predecessor pair starting at
`0x8013b740` instead of inventing a four-byte block at the delay entry, and the
spurious owner-missing/partition-ambiguity row for that entry disappears. The
destination remains dynamic for the narrower, honest
`entry_not_authoritative` reason.

The catalog-bound transfer slice now replaces overlapping-VA fanout with a
move-only capability that binds the normalized ROM, dense manifest, diagnostic
topology, backed runtime catalog definition, exact source generation/bank/site,
transfer kind, destination, and selected target generation. A target
generation can be excluded only by an exact conflicting physical byte while
the source generation's complete invalidation interval has catalog backing;
the control/delay pair must also be proven not to write catalog-backed memory.
Composition rechecks the complete identity before consuming the capability.
Calls confer callable authority; direct jumps confer reachability only. Zero
compatible generations is a typed activation miss, while multiple compatible
generations remain ambiguous. Geometry states and runtime observations cannot
construct this authority. Its bounded fixed point is wired into
`gate_wm2000_recompile`: it consumes the shared ROM-derived backed catalog,
emits path-free typed dispositions and authority totals, and feeds the
resulting validated snapshots directly to block-pack emission and the
scorecard. The WM build uses the same catalog constructor; runtime
reconstruction must match its canonical digest before external captured images
are appended. The eight fixed-point tests and all thirteen gate tests each pass
10/10 guarded runs.

A read-only characterization against the caller-owned NWXE image on 2026-07-30
measured the three outcome-8 concrete transfers. `0x800e1bcc` is a `jal` to
`0x8013b744` and selects exactly `recovered_overlay_2`. `0x800f1de4` is a
direct `j` (not a call) to `0x8010211c` and has zero compatible catalog
generations, so it is a typed activation miss and creates no target
reachability. `0x800e1bb4` is a `jal` to `0x8013c3c0`, but its delay word at
`0x800e1bb8` is `sh`; the current proof therefore rejects it as a possible
catalog-backed write. That third edge remains unauthorized unless a later
address proof shows the exact store cannot touch catalog backing. This closes
one callable edge and classifies one guaranteed miss; it does not claim loader
reachability, all-path coverage, or authority for the third edge.

The first newly wired ROM-bearing run on 2026-07-31 reached two rounds with one
authorized target root, one activation miss, nine ambiguous selections, and
seven rejected requests. Admitting overlay 2 expanded the scorecard from the
prior 1,810 `block_aot` / 13 `dynamic_mips` / 0 `unsupported` denominator to
2,047 / 19 / 0; covered AOT bytes increased from 7,240 to 8,188. The six added
dynamic destinations are newly exposed by the larger authority closure. The
result remains caller-attested and incomplete: the source frontier has 16
direct-transfer blockers, six open exception vectors, and all eight writer
channels open.

Those values are a unique-VA diagnostic denominator, not ROM/code/path
coverage and not generation closure. The outcome-8 artifacts stay in the
caller-owned private output directory outside git; do not copy their path into
docs or logs. The `current` label remains explicitly caller-attested because
the receipt schema does not bind the worktree.

A denominator containing `writer_audit_bundle` rows is inadmissible to the
scorecard by itself. Supply its sibling `writer-audit.json` with
`--writer-audit`; aggregation then requires all eight rows to be complete from
one bundle and binds the audit to the exact denominator bytes, normalized ROM,
program model, bundle schema, and bundle authority. It also requires the frozen
series/build contract: 10 runs per channel, 8 channels, completion bitmap 255,
and the 4096 MiB/40%-free build guard. A missing or mismatched companion fails
closed rather than presenting copied denominator rows as completed evidence.

To regenerate the three receipts against one current WM2000 ROM and aggregate
them in order, use the guarded wrapper. It requires absolute readable ROM and
ROM-bound BootContext paths plus an explicit absent output directory outside
the repository:

```sh
export FN64_DISCOVER_NWXE_ROM=/absolute/path/to/NWXE.z64
export FN64_BOOT_CONTEXT=/absolute/path/to/boot-context.json
scripts/current-static-scorecard.zsh \
  --output /private/tmp/fn64-score-current
```

The wrapper refuses an existing output directory rather than guessing whether
partial private evidence is safe to resume. It creates the directory mode
0700, retains producer diagnostics and the fixed receipts there, and runs the
canonical WM static-frontier producer once under the existing memory guard
with one Cargo job. That producer emits the closure audit, source frontier,
and open writer denominator from one exact discovery/composition snapshot;
the wrapper then prints only the path-free caller-attested scorecard. It clears
unrelated ROM, dump, executable-image capture, and optional block-source
emission variables. The current label still does not bind the Git worktree;
the wrapper supplies the scorecard's explicit caller-attestation
acknowledgement and does not convert that assertion into authority. Preview
the redacted stage list without creating the directory with `--dry-run`; run
the ROM-free fake-command coverage with `--selftest`.

The default wrapper mode intentionally retains the fast, open writer
denominator. To replace that input for the final aggregation with verifier-
owned completion evidence for all eight writer channels, opt into the much
more expensive selected-build audit and declare every reproducible executable-
image group explicitly. Each group needs at least three absolute readable
captures; names use the `FN64_EXECUTABLE_IMAGE_*` namespace:

```sh
scripts/current-static-scorecard.zsh \
  --full-writer-audit \
  --image-group FN64_EXECUTABLE_IMAGE_MAIN /private/a.json /private/b.json /private/c.json \
  --max-build-seconds 7200 \
  --output /private/tmp/fn64-score-current-full
```

Full mode still runs the one-pass static producer first. It then launches the
feature-gated `run_wm_writer_audit` CLI through the memory guard. The verifier
owns an exact two-job selected build, binds that job count into its v5 build
authority digest and the v3 path-free audit receipt, requires a new private
`full-writer-audit` subdirectory, and aggregates
against that CLI's completed `writers.json` and co-produced
`writer-audit.json`. The static producer's open
denominator remains retained alongside it for diagnosis. Any missing group,
failed build/series, missing fixed receipt, duplicate group name, or existing
audit directory stops before aggregation. The ordered image-group names and
capture paths are projected from the command line into both the static
frontier and the selected-build audit; ambient capture selectors are still
removed, so both stages validate the same explicit groups against the same
ROM. Because the static-frontier wire is a Unix path list, capture paths
containing `:` are rejected before either stage starts. Omitting
`--max-build-seconds` uses the CLI's 7200-second build ceiling; accepted values
are 2400 through 7200.

The wrapper streams only fixed, path-free `writer-progress` records from that
CLI and retains the same records in `writer-progress.log`; child output and
failure diagnostics remain private. Progress reports the verified-build
boundary and each exact-ten channel-series start, completion, or failure with
wall time. A channel failure does not discard the expensive selected build or
prevent the other independent series from running. The CLI exits unsuccessfully
after attempting all eight, retains bounded per-channel error diagnostics in
`full-writer-audit/diagnostics`, and writes
`partial-writer-audit.json`. When at least one series succeeds, the in-process
move-only partial bundle is consumed into `partial-writers.json`: successful
rows are complete projections of that one validated bundle and failed rows
remain open against the common program model. The partial audit file contains
only diagnostic hash references and binds the partial denominator bytes; it is
not a serialized capability. If every series fails, no bundle or program model
exists and no partial denominator is minted. A failed run never creates the
complete `writers.json` or `writer-audit.json`, and the scorecard rejects a
partial denominator without the complete companion as well as the distinct
partial audit schema. Timings are observational and do not enter build,
series, bundle, or scorecard authority.
Full mode has three numbered stages; inventory-only mode retains two. The
verified build still compiles from a fresh target, so a build start without an
immediate completion record is expected compiler work rather than evidence
that a writer series has begun.

The v4 two-job selected-build attempt compiled all 35 shards and the root, then
the guard terminated the process group at 2,050 MiB against its 2,048 MiB cap;
system free memory was still 77%. It therefore produced no verified-build,
writer-audit, or scorecard receipt. An earlier full graph measurement peaked at
3,194 MiB. The v5 protocol retains exactly two jobs but raises its single fixed
owned-build envelope to 4,096 MiB/40%; the outer full-audit wrapper uses the
same ceiling so it cannot preempt the nested authority owner.

The first complete v5 selected build finished in 854,608 ms and produced its
verified-build authority. The subsequent all-channel attempt retained one
successful exact-ten CPU series (23,932 ms) and a one-of-eight partial bundle;
it did not produce a complete writer audit or scorecard. Bootstrap run zero
reached its semantic report after emitting 8,214,477 bytes of ordinary runtime
diagnostics, exceeding the former 1 MiB transport cap. Host ABI, PI, RDP
renderer, RSP, SI, and SP each reached the unchanged 600-second child watchdog
without a completion receipt. Those are seven exact failures, not seven
unsupported-channel conclusions. The transport now remains bounded at 16 MiB,
extracts exactly one protocol-prefixed report capped at 1 MiB, and sends only
that envelope to the unchanged nonce/build-bound semantic parser. Timeout and
over-limit diagnostics retain byte counts, full-output digests, and bounded
tails in the private diagnostic path.

For the packed-lane size gate, skip rustc and profile the exact recovered WM
inventory directly:

```sh
cargo run --quiet \
  --manifest-path recomps/wm2000/packages/wm2000-prepared-shard-producer/Cargo.toml \
  --bin fn64-wm-static-micro-op-profile -- \
  --rom /absolute/private/path/NWXE.z64
```

The probe prints only a fixed schema, package/instruction/byte counts, the
12 MiB ceiling, and an inventory digest; no path, address, instruction word, or
ROM byte is emitted. It shares the shard resolver but does not construct the
legacy generated Rust. The current V2 complete-WM result is 516,688 owned
records and 4,135,951 bytes; ten consecutive real-ROM runs returned the
identical digest and counts. V2's optional delay-only span lookahead admits
all 35 packages without creating another owned entry. This is a representation
and feedback-loop gate, not execution or `production-aot` authority.

The live shell heartbeat is also a bounded timing probe now. Alongside the
decoded-frame hash it reports windowed retrace Hz and interval, guest pump,
and present median/p95. A slow `pump` with a cheap `present` is an executor or
renderer-work budget problem; a slow `present` is the window/GPU blit path.
The cumulative `retrace_hz` remains useful for long-run drift but must not be
used to locate a phase transition by itself.
The same heartbeat reports cumulative and per-window callback underrun samples,
AI submission count, current-DMA `AI_LEN`, guest/device rates, and host frame
depth. For live audio acceptance, wait past startup/title and require stable
depth with neither an overflow warning nor new per-window underruns; a single
point-in-time depth or a nonzero-sample count is not an audible-health test.

To split synthesis/AI decoding from host resampling, set
`FN64_DUMP_AUDIO_STREAM_PCM=/tmp/fn64-guest.pcm`. It records at most 12 seconds
of consecutive pre-resample stereo `s16le` plus a `.meta` sidecar. Convert the
local evidence without committing it:

```sh
ffmpeg -f s16le -ar 32006 -ac 2 -i /tmp/fn64-guest.pcm \
  -ar 48000 /tmp/fn64-guest-hq.wav
```

If the WAV is clean while live output buzzes, the host resampler is the fault;
if both buzz, continue upstream at AI decoding/RSP synthesis.

For an exact A/V cue measurement, arm `FN64_AV_SYNC_PROBE=1` (plus its quiet
interval/sample threshold controls) and select a rendered cue with
`FN64_AV_SYNC_VIDEO_HASH=<16-hex-digit-rgba-hash>`. If that image repeats,
`FN64_AV_SYNC_VIDEO_OCCURRENCE=N` selects its one-based occurrence. The shell
reports the chosen image's exact VI-edge guest cycle only after its host
presentation succeeds, then joins it to the audio landmark's predicted DAC
instant. Positive `video_minus_audio` means the video cue follows the audio
cue. A dropped or live-retimed audio landmark is diagnostic, not a phase
verdict. Hashes and any optional `FN64_AV_SYNC_FRAME_DUMP` images are private
run evidence and must not enter git.

The OoT boot harness normally keeps both graphics and audio on `LleAccuracy`
because it is also a release/parity runner. If an unrelated graphics-LLE
frontier prevents a bounded audio-only validation from reaching later AI
buffers, set `FN64_AUDIO_VALIDATION_SKIP_GRAPHICS=1`. This explicitly skips
the graphics microcode phase, synthesizes the DP FullSync completion required
to advance the game scheduler, and leaves audio on live-image LLE. The harness
rejects that setting in every release or discovery mode, labels it in stdout,
and does not permit the result to claim graphics or whole-run parity.
The `recomps/wm2000/packages/oot-boot/oot run` wrapper propagates the boot process's failure
status even though its output is filtered.

For task-level RSP replay, set `FN64_DUMP_AUDIO_TASK=/tmp/fn64-task.rdram`.
By default this captures the first submitted audio task; use one-based
`FN64_DUMP_AUDIO_TASK_INDEX=N` to capture the task aligned with a later audible
event. Capture occurs at the common task-kick boundary before either translated
or live-image LLE execution, so both policies expose the same immutable task
input. The sidecar records `task_offset`, `task_index`, and `rdram_len`.
Pair it with `FN64_TRACE_AI_BUFFERS=1` when checking whether the AI consumes the
same RDRAM address/length range the replayed task's `A_SAVEBUFF` commands
produced.

For generated-vs-interpreter RSP checks:

```sh
RSP_TRACE_WRITE_RDRAM=/tmp/interp.rdram \
  cargo run -p fn64-audio --bin rsp_trace -- \
  --task-dump /tmp/fn64-task.rdram /tmp/fn64-task.meta 2000000

RSP_TRACE_WRITE_RDRAM=/tmp/generated.rdram \
  cargo run --manifest-path recomps/wm2000/packages/oot-boot/audio-ucode/Cargo.toml \
  --bin replay_task -- /tmp/fn64-task.rdram /tmp/fn64-task.meta

cmp /tmp/interp.rdram /tmp/generated.rdram
```

`RSP_TRACE_DMA=1` logs every RSP DMA read/write with decoded length and a source
checksum in both paths. Use it to find the first divergent hardware seam before
looking at instruction traces. `RSP_TRACE_DMA_LIMIT=N` bounds the process-wide
DMA stream to its first `N` operations. `RSP_TRACE_DMA_WORDS=N` adds the first
`N` native-storage words from each read source; keep it bounded because command
buffers are game data and the diagnostic can be large.

RSP DMA/CP0 trace settings are launch-time configuration: set them before the
process starts, because each setting is parsed once on first use. Disabled or
limit-exhausted DMA tracing neither constructs the source checksum nor formats
the source-word payload. Message-delivery diagnostics (`FN64_DEBUG_SEND` and
optional `FN64_DEBUG_SEND_WORDS=N`) follow the same launch-time rule so normal
queue operations never lock or scan the process environment. The legacy
bootstrap queue trace (`FN64_DEBUG_BOOT`) is likewise fixed on first use.

`RSP_TRACE_EXEC=1` logs every interpreter PC and raw instruction word. Like
the DMA/CP0 settings above, execution tracing is parsed once on first use;
when it is disabled, its dependent limit/register settings are not read.
`RSP_TRACE_EXEC_LIMIT=N` bounds that process-wide stream to the first `N`
instructions. The trace is intentionally verbose and disabled by default.
`RSP_TRACE_EXEC_GPRS=9,11,13` adds the named scalar-register values to each
emitted instruction record; indices are decimal and comma-separated.
`RSP_TRACE_CP0=1` logs RSP-side CP0 writes, including the scalar values which
program SP DMA and DPC registers.
`RSP_TRACE_DPC_WORDS=N` prints the first `N` logical command words from each
completed LLE DPC range before it is submitted to the renderer. Its limit is
also launch-time configuration, and tracing a prefix borrows the owned command
buffer without allocating a second vector.

Other runtime trace switches at high-frequency seams are launch-time settings
for the same reason: `FN64_RECOMP_RS_SHIM_TRACE`, `FN64_TRACE_CONT`,
`FN64_TRACE_AI_BUFFERS`, `FN64_DUMP_AUDIO_STREAM_PCM`,
`FN64_DUMP_AUDIO_PCM`, and the XBUS dump/diff family. The CI hot-path-env lint
rejects direct environment reads from the registered interpreter, C-shim,
controller, AI-buffer, and raw-DPC functions; new diagnostics must parse
through a typed `OnceLock`-backed helper outside the repeated operation.
`RSP_TRACE_RDRAM_WORDS=OFFSET:COUNT` prints native-storage words from one
hexadecimal RDRAM offset when an LLE task begins; `COUNT` is decimal.
`RSP_TRACE_DMEM_WORDS=OFFSET:COUNT` prints big-endian logical DMEM words at
task admission and after every completed IMEM overlay DMA, tagged with the
overlay generation and resumed PC.
`RSP_TRACE_DMEM_WRITES=OFFSET:COUNT` watches a hexadecimal DMEM offset and a
decimal byte count, logging scalar/vector writes which overlap that logical
range. Pair it with `RSP_TRACE_DMA=1`, since bulk SP DMA uses the backing image
directly and is reported by the DMA trace instead.
`FN64_TRACE_PI_DMA=1` logs every managed/raw PI request at the shared timing
boundary with direction, cartridge address, RDRAM destination, and length.
`FN64_TRACE_PI_RAW=1` logs the PI device itself: every `PI_WR_LEN`/`PI_RD_LEN`
start the device admits, every accepted `PI_STATUS` command (naming the
in-flight transfer whose completion a reset cancels), and every live
completion, shim-started or raw. Use it when the guest writes the PI length
registers directly, which `FN64_TRACE_PI_DMA` cannot see.

`FN64_DISCOVER_REPORT_PROJECTION_STATS=1` prints the bank count, aggregate
bank-indexed fact rows, compact serialized fact bytes, and truly global rows
per bank after snapshot composition's projection preflight. It does not change
composition limits or authority; use it to distinguish fact-scope growth from
CFG/owner work.

For crackle that survives stable ring depth and zero underruns, capture the
post-resample stream too:

```sh
FN64_DUMP_AUDIO_OUTPUT_STREAM_PCM=/tmp/fn64-output.pcm
ffmpeg -f s16le -ar 48000 -ac 2 -i /tmp/fn64-output.pcm /tmp/fn64-output.wav
```

The heartbeat also reports `late_callbacks` and `max_callback_gap_us`. A clean
pre/post PCM pair with late callbacks points at host output delivery; crackle
already present in the pre-resample file points upstream at AI decoding/RSP
synthesis. Compare it with a black-box recording of the same scene: a clean
reference and a crackle confined to newly triggered voices means the RSP read
sample memory before a PI transfer filled it.

## Execution regression screen

The [landing switch](CI.md#runtime-replay-receipts) starts off. The
manual screen below works in either position. Before the runner lands,
use the [isolated benchmark origin](CI.md#first-adoption-only).

Run `python3 scripts/runtime_scope.py --base origin/main --head HEAD` to
count commits that can change execution. This check is independent of the
Cargo scope in `scripts/pipeline-affected.py`. The three existing root
Markdown files, Markdown under `docs/`, and the named presentation
files in `runtime_scope.py` skip replay. So do the Stage D and corpus
ledger READMEs and standalone test modules, and the static dashboard.
Each view exemption records its purpose. The overlay emits restart and audio commands, and the shell HUD
anchor writes guest matrices. Both are in scope, along with every other
shell path, input adapters, settings, module wiring and unknown paths.
The classifier counts both ends of renames, each commit and the net
change from the merge base. A stale docs lane excludes changes made only
on main. An ours merge still exposes the main work it removed.
The train requires linear history. **The Stage D probe
does not exercise shell code.** The receipt records `shell_exercised: false`.
Check shell behavior separately when changing it.

Reserve the Studio replay window and run `python3 scripts/runtime_screen.py`
in a clean environment. The command fetches main and screens committed HEAD
(or `--head`) against it. It warns about local edits and leaves them alone.
To start without using any lane files, use the fetched launcher directly.

```sh
git show refs/remotes/origin/main:scripts/runtime_screen.py | python3 -I -S - --window-hours 24
```

Only fetched main's runner executes, in a fresh private detached worktree
with isolated Python and the standard library first. A signed change to
the runner is screened by the old version and takes effect after landing.
The issuer requires an unmodified main checkout and checks that every
Python module loaded from it is on the protected list. The receipt and cache
bind the Git modes and object IDs of all protected paths on that main.
The command serializes foreground screens, builds uncached binaries through
probe-at-main and cargo-slot, and uses nightly's whole authorized census
index. The 341 distinct raw keys and the SHA-256 of the exact index file
are pinned. Changes to the index, runner, scorer, policy or criteria
require a [signed CoS decision](CI.md#runner-approvals) before screening.
Guard edits can be measured before review. With enforcement on, landing a guard edit still
requires the decision, even with a passing receipt. Short runs use the
paired Stage D probe's driven role for 1,500 fields. Add `--benchmark`
to measure 600 independently first. Both arms observe controller reads
as described in STAGE-D.md and use the frozen explore policy.

Full guards use paired replay's driven, control and probe roles and unchanged
D0–D2 scorer. A new crash, a crash at fewer VI fields in any role,
or loss of graphics tasks, nonblank output, polling or a tier fails
(exit 1). Other trace differences are reported by channel and first
differing array index. For two complete short traces, hold for a named
CoS decision if the base stays active and the candidate loses frame
changes or nonblank output, all polling or growth in nonzero audio
over the final five seconds. A hold, missing evidence, timeout or wrapper
abort is inconclusive (exit 2). Both outcomes withhold the receipt.

Only the screen's full guards get 1,500 CPU seconds per role. On
December 23 the pinned `c2d408a2b5b2` reached 8,559 driven fields in
900.036 CPU seconds. That projects to 1,136 seconds for 10,800 fields,
the slowest rate in the December 20–23 saved runs. The cap leaves 32%
headroom. Short runs and nightly keep 900 seconds. The neutral hardware profile
matches the nightly. Every invocation keeps a fresh private directory under
`~/.local/state/pm/fn64-corpus-audit/runtime-screen` with pinned binaries,
bindings, new captures, phase timings, diffs and the first confirmed
failing input. No replay runs as part of a normal Cargo test.

A normal run starts with full guards, then completes the short census.
Within each phase, longer jobs go first, estimated from the previous
authenticated candidate and saved December 23 nightly captures. Ties
keep priority, history, then the other guards. Estimates affect order
only. The full driven trace supplies the short window when its field
1,500 boundary was recorded under the short cap. Shorter traces, missing
boundaries and ambiguous crashes get independent short runs. Sampled
controls use only fresh captures. A failing or incomplete pair stops new
work. Already running captures drain. The report records partial coverage
and no stopped run earns a receipt.

### Reviewed windows

Collect reviewed changes on a dedicated linear branch based on fetched
main. Start at or after 14:00Z once the nightly has released the machine.
Run `python3 scripts/runtime_screen.py --window-hours 24` once a day.
The daily cutoff remains 00:00Z. The 12-hour option changes the cutoff
but two cold trains exceed the ordinary daily budget. This foreground
command includes the backlog through the last closed boundary, stopping
before the first commit dated at or after it by committer time. A rebase
can move every runtime commit past the cutoff. An empty window with
runtime changes pending exits 2 without a receipt. Use the next window
or screen the reviewed HEAD explicitly in a reserved slot. A pending
suffix stays on the lane. Only the closed tip is screened. A window containing
runner, policy or guard edits requires a CoS signature for the exact
closed tip. A loss stops that window before ejection. Review the failure,
assemble a replacement and sign its new tip. No scheduler is installed.

A confirmed loss triggers a repeat of that witness and a binary search of
the prefixes against the same base, input and failing window. Each midpoint
runs only that input. A missing reproduction or inconclusive step stops.
At the adjacent boundary the binaries must differ. Replay both again
against the original control. Require a clean parent and the same loss
at the culprit before writing `ejection.json`. Each survivor receipt
includes the original run, input digest, panel, loss and ejected commit
in its signed failed-attempt history. With
interacting changes or nonmonotone losses this need not be the first loss.
The command creates a survivor branch in a second temporary worktree,
picks the remaining commits and screens that exact combination from scratch.
It prints the branch and tip. The lane stays on its original branch.
Further losses repeat the process. Conflicts require manual review and a
new screen. The original branch and failed evidence remain available.
Review the surviving diff and check out the printed passing tip in a clean
worktree before running `scripts/land.sh`. Carry forward only the pending suffix to the next window.
The train can land a covered prefix after checking
that prefix's own gate. A different combination of runtime changes needs
a screen of that combination.

To stop a screen, send SIGINT or SIGTERM to the launcher. Closing the
terminal also stops it on SIGHUP unless the launcher inherited an ignored
SIGHUP, as with `nohup`. Wait for it
to stop the build or replays and remove both temporary worktrees. The
active run records `stopped.json`. A stopped screen leaves no receipt
and appends a stopped attempt to the failure history. Benchmarks never
write receipt history. After a hard kill, inspect
`git worktree list` for a private `runner-*` or run's `survivor` directory.
Confirm the screen and its children have exited and check for local edits
before removing only that worktree with `git worktree remove`. Keep the
run evidence and any survivor branch. A retry always uses a new directory.

### Replay budget

Plan for **4.10 hours of cold replay, 4.24 hours including builds** for
one ordinary day. The six-hour target includes days with protected edits.
`python3 scripts/runtime_budget.py 2026-12-22 --ref ef32ff56a` prices
33 commits, 31 in scope, eight touching protected files. One approved
tip needs one screen. Two cold windows would cost 8.22 hours of replay.
The 2.32-hour warm projection assumes an intact preceding cache.

The model schedules six workers longest first, preserving the phase
barrier, guard union, fallback shorts, four new full guards and slowest
possible resamples. It uses December 23 wall seconds for 334 driven
records, substituting means for the remaining seven inputs. Scale shorts
by the smaller of one and 1,500 divided by observed fields. Extrapolate
timeouts to the full target. Assume four minutes per clean build, no
identical skips and no slot waits.

A lost game may exceed six hours. For an unsigned train of the same size
and panel, the model drains dispatched work, repeats one witness at the
tip, runs up to six midpoints and two boundary confirmations, then runs
one cold survivor screen. It projects 8.26 hours for a median guard loss,
8.63 for a median short-only loss and 12.44 for the slowest case, including
builds. A signed tip stops for review instead of automatically ejecting.

The CLI refuses to start before 14:00Z or if projected completion reaches
the next 06:00Z nightly. Reserve at least six hours for an ordinary screen.
For automatic ejection also reserve the slowest projected partial run and
diagnosis before that survivor allowance. With the panel above, an unsigned
33-commit train reserves 14.2 hours. Start between 14:00Z and about 15:48Z.
At 100 commits the latest start moves to about 14:59Z. An ordinary signed
train can start from 14:00Z until just before 00:00Z. Different panels can
change these estimates. A benchmark budgets separate 600, 1,500 and full
captures. Missing timing data for the entire baseline blocks admission.

The deadline stays fixed across midnight, diagnosis and retries. The runner
rechecks the forecast before builds, each replay phase and diagnosis. It
limits slot waits to leave room for a full capture and checks again while
waiting for local load to drop. When time runs out it stops dispatching,
lets active captures finish and exits 2 without publishing a receipt.
The final check runs after proof generation. A suspended machine can still
delay an active capture past 06:00Z. Coordinate the reserved slot and
measure elapsed time before adoption.

### Identical probes

The foreground lock reserves one fixed private source and target path.
Each build starts empty so a backdated archive cannot reuse a newer local
crate. After an interruption, retry the screen. It acquires the build
owner lock inherited by the probe and checks the private `screen-build`
tree with `lsof` for orphaned writers and working directories. Any holder,
unsafe path or uncertain scan blocks recovery. Wait for the old build to
exit and resolve scan errors before retrying. Never remove a live tree.
The next attempt renames an unused tree into a private `abandoned-*`
directory for inspection and creates an empty fixed path. The screen keeps the binaries separately with the evidence.
Only equal, nonempty binary hashes, the pinned index, unchanged runner
and policy files, and identical verified raw and normalized inputs under
the shared replay context qualify. Both arms use the same union of guard
rotations. A changed guard file or approved index change forces replay.
Invalid inputs still block the screen. The signed report records
`identical binary and replay inputs` instead of claiming any captures.
It covers the measured pair and supplies no warm captures. Benchmarks
always execute both arms.

### Reusing a screened main

A complete normal pass binds the candidate manifest and source inputs to
the receipt. When its in-scope content becomes the next base, the screen can copy
that authenticated executable and read its candidate records as controls.
The cache checks raw and normalized digests, window, binary hash, policy,
criteria, scorer, runner, hardware and save-manifest identity, platform,
slot command, limits and a fingerprint of the clean capture environment.
Captures keep HOME, the resolved Node and system paths, C locale, UTC
and the optional slot CLI override. A different checkout's PWD has no
effect. Uncached rotating guards and every candidate run fresh.

Each panel samples hits without replacement before dispatch. Up to three
short and one full base rows run again. Every record field must match except
host wall and emulation CPU seconds. Corrupt records or a sample mismatch
invalidate the cache pointer and stop the run. Keep the original directory
for investigation. A retry then rebuilds and replays the base. Per-input
diffs identify fresh, reused and sampled controls. The report separates
elapsed phase seconds from summed fresh capture wall seconds by arm and role.

The paired runner permits six workers. Its load ceiling stays at 20 and
every fresh capture still goes through the Studio run pool. Full guards
start from boot because the short driven capture has no resumable state.
The existing Stage D replay decides when to omit a control or late probe
and stops the control at its first divergence.

### Guard selection and historical benchmark

The full panel in `.github/ci/runtime-guards.json` pins 44 prior losses,
watch cases and failure sentinels from the December 16, 22 and 23, 2026
nightly reports, Stage D captures and Wave 6 forensics. Append new
regressions to `history` by raw census key, mapping normalized keys through
the captured digest. Variety uses the microcode column in docs/compat.toml,
Wave 6 outer-295 hardware coverage and the two December 23 kernel censuses.
These labels select inputs. The replay still uses the neutral nightly
hardware and kernel, so it does not test forced host or declared hardware.
For each of base and candidate, rotate four additional inputs by sorting
the remaining keys on SHA-256 of the concatenated commit and raw digest.
Both arms run the union of both panels, usually 56 inputs. Removing a
guard cannot omit it from the screen of that change. Missing or ambiguous
prefixes stop the screen.

A normal pass records the exact measured commits. Replay identity includes
each in-scope path, mode and Git object ID on both sides. The verifier
can reuse the measured pair across out-of-scope differences if every
intervening main commit is also outside scope. It verifies the original
rotations and evidence. A retry retires the previous receipt before
starting. The next receipt includes the failed attempts for that pair of
content hashes. A linear restore matching the complete in-scope tree of
an earlier first-parent main commit logs that commit and skips replay.
Commit messages cannot establish a match. The runner change restriction
still applies.

The diagnostic `--benchmark` mode allows historical ranges, uses the
current guard data for both rotations, disables reuse and continues
through losses to measure all windows. It never issues a receipt.
To measure the 43-commit December 23 range in an allocated replay
window, run this command from this checkout.

```sh
python3 scripts/runtime_screen.py --benchmark --base c80e932f5 --head 5665be425
```

Compare the 600, 1500 and full entries in the private report. Check
`run-1500/diff.json` for a driven crash on `7247b79c4947` and
`run-0000/diff.json` for a probe crash on `f35d2423ebcb` (0053). Those are
expected witnesses from the saved nightly. The range cannot establish
which commit caused a crash. Budget for every phase even after an early
loss. The foreground lock covers this command
only. Coordinate the window with other replay owners before running.

## Diff-aware `--full` local gate

`scripts/local-gate.sh --full` keeps every workspace-wide safety invariant on
every landing while skipping strictly redundant or untouched heavy suites:

- **Always runs on every `--full` pass:** `git diff --check`,
  `git diff --cached --check`, all fast hygiene/policy lints
  (`scripts/lint-docs.py`, `scripts/lint-per-rom.py`,
  `scripts/lint-clean-room-names.py`, `scripts/knob-registry.py`,
  `cargo deny check`, and the light policy checks),
  `cargo clippy --workspace --all-targets -- -D warnings -A clippy::all`,
  `cargo nextest run --workspace`, the no-op rebuild check,
  `cargo build --workspace --all-targets`, and the Windows MSVC cross-check.
- **Sound deduplication:** untouched package-specific default-feature
  `nextest` / `build` passes (outside `affected_nb | affected_dev` for tests
  or `affected_nb` for production builds) and exact duplicate standalone passes
  of the same root set in the same gate are skipped; affected packages always
  keep their standalone pass so `--workspace` feature unification (including
  transitive external dependencies) never masks a non-unified break.
- **Conservatively path- and dependency-gated (`scripts/gate-light.py`):**
  optional feature suites (`motion-qualification`, `wasm-extensions`,
  `field-costs`/`play-recording`, `tools/stage-d`, `scripts/hardware-suite.py`,
  per-crate optional feature matrices, standalone tool workspaces parsed via
  `tomllib`, `cargo hack --each-feature`, and heavy Python script self-tests)
  run whenever any selected package is in `affected_nb | affected_dev` (with
  `affected_nb` reserved strictly for `--lib`-only checks) plus additive path
  triggers.
- **Fail-closed to exhaustive:** any workspace-wide trigger (`Cargo.toml`,
  `Cargo.lock`, `rust-toolchain.toml`, `.github/workflows/**`, gate/landing
  scripts, `vendor/**`, or any unclassified path), a missing `origin/main`, a
  git/cargo/`git grep` error, an empty diff, `main-watch` (`FN64_MAIN_WATCH=1`,
  `FN64_GATE_CLASS=watch`, or `--holder main-watch`), `--exhaustive`, or
  `FN64_GATE_EXHAUSTIVE=1` forces every step unconditionally and rejects
  `--fast` or `FN64_GATE_PLAN`.
- **Light stream concurrency:** `scripts/local-gate.sh` runs independent
  `# local-gate: light` checks in `scripts/gate-light.py` with bounded
  parallelism (`FN64_GATE_LIGHT_JOBS`, default `3`, while `gate-light.py stream`
  defaults to `1` when invoked directly). Any worker exception fails closed and
  never emits a passing verdict.
- **Receipts:** diff-scoped `--full` runs record an HMAC-signed
  `fn64.gate-receipt.v3` receipt with `exhaustive: false` (`--scoped`), which
  `scripts/land.sh` and `scripts/land-train.py` accept for landings while
  `scripts/main-watch.py` (`has-receipt --full --exhaustive`) requires an
  explicit HMAC-signed `exhaustive: true` receipt so scoped or legacy receipts
  never suppress the post-land exhaustive gate. Verify the scoping and receipt
  rules with `python3 scripts/test-local-gate-scope.py`.
