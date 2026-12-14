# RT64 parity: how closely does fn64's shipping renderer match the oracle?

[![RT64 oracle parity](https://github.com/fn64/fn64/actions/workflows/rt64-oracle.yml/badge.svg?event=schedule)](https://github.com/fn64/fn64/actions/workflows/rt64-oracle.yml)


> **PROVENANCE WARNING.** This document's stated authority is
> angrylion-rdp-plus, which `AGENTS.md:26-45` EXCLUDES from fn64's clean-room
> protocol (`docs/DISCOVER-PLAN.md:2260` records the exclusion). Its
> observations about WM2000 and about fn64's own behaviour remain valid --
> measured facts about a ROM are explicitly allowed -- but **any claim here
> about what HARDWARE does, sourced only to angrylion, is not admissible as
> fn64 authority.** Re-ground such a claim on pinned RT64 (MIT), the public
> libultra headers, or a fresh measurement before acting on it.

This project has reported renderer progress as *ported module counts* and as
*per-card results*. Neither is a parity measurement. This doc defines one,
reports its current value, and — the part that matters most — states plainly
what the number **cannot** prove.

Every claim below is marked **CONFIRMED** (measured on this run) or
**HYPOTHESIS** (read, inferred, or quoted from another doc).

Companion docs: [`RT64-GUARD-AUDIT.md`](RT64-GUARD-AUDIT.md) (the coverage
caveat this metric is built around), [`RT64-WM2000-THREE-WAY.md`](RT64-WM2000-THREE-WAY.md)
(the real-content three-way that already exists),
[`RT64-WM2000-HARNESS-TRAPS.md`](RT64-WM2000-HARNESS-TRAPS.md).

---

## 1. The metric, stated so it cannot be inflated

> **Of N replayed cases in which RT64 is an authority, M produce a
> byte-identical committed guest framebuffer under `fn64-render-wgpu` and
> under `fn64-render-rt64`.**

Four properties make it defensible:

1. **Byte-identical, not "close".** No tolerance, no PSNR, no
   percentage-of-pixels credit. A case counts only when the two committed
   guest framebuffers are equal byte for byte.
2. **A refusal is never agreement.** If exactly one backend refuses the
   stream, that is the most consequential kind of disagreement and is counted
   as one. If *both* refuse, that is **not** parity either — neither rendered
   anything. This is pinned by `only_byte_identical_counts_as_parity`, because
   counting double refusals is the single easiest way to manufacture a
   flattering number.
3. **The denominator is stated, not implied.** See §3 for its provenance.
4. **The partitions are never summed.** See §2.

---

## 2. The partition: RT64 is not an oracle everywhere

This is the metric's load-bearing claim, and it comes from
[`RT64-GUARD-AUDIT.md`](RT64-GUARD-AUDIT.md).

**RT64 is the oracle for** command semantics, geometry, combiner and texture
behaviour. It is a genuinely separate lineage — separate authors, separate
source tree, a real GPU pipeline rather than a CPU model — which is exactly
what makes its agreement worth something.

**RT64 is NOT usable as a reference downstream of coverage.** CONFIRMED by the
guard audit, quoting RT64's own source:

- Memory alpha is hardcoded to `1.0f` under the comment **"Coverage is not
  emulated"** (`hle/rt64_blender.h:355-357`).
- There is no hidden-bits sidecar, so the RDP's real 3-bit coverage count
  stored in the RGBA16 alpha bit has nowhere to live.
- `AA_EN` and `ALPHA_CVG_SEL` are modelled **only in debugger text**.
- RGB and alpha dither are applied at a different stage with different
  arithmetic than angrylion's, and the guard audit records the authority
  question as **UNSETTLED** (its U2/U3).

**angrylion is the sole authority there.**

So a wgpu-vs-RT64 difference in a coverage-dependent case is evidence about
**RT64's modelling gap**, not about wgpu — it would look exactly like a wgpu
defect while being the opposite. A single blended percentage would therefore
be measuring the wrong thing. The runner declares an authority per case,
tallies the two partitions separately, and never adds them.

The partition is enforced in code, not by convention: a case that sets
`AA_EN` while claiming RT64 authority fails
`authority_matches_the_commands`, and any RT64-authoritative case whose
`SetOtherModes` word drifts from the no-AA/no-dither encoding fails
`authoritative_cases_use_the_no_coverage_other_modes_word`.

---

## 3. The numbers

**CONFIRMED**, measured this run. Target 320x240 RGBA16, one fill-cycle
display list per case, staged in an 8 MiB RDRAM image at `0x100` with the
color image at `0x100000` and `GUARD` half-words either side of the target.

### 3.1 Partition A — RT64 authoritative

| | count |
|---|---|
| cases (**the denominator**) | **10** |
| byte-identical wgpu vs RT64 | **9** |
| differs (both completed, bytes unequal) | **1** |
| one backend refused | **0** |
| both refused | 0 |

**9 of 10.**

*Was 6 of 10 when this document was first written.* The three
`one backend refused` cases were wgpu refusing partial-target fills
(`cannot become resident from partial initialization`); the fill lane closed
that by seeding a partial fill from the guest's own framebuffer, and closed
the scissor gap alongside it. All three now render and match the oracle
byte-for-byte. That is the first time a change in this project was **scored**
rather than asserted -- the instrument moved, and the number moved with it.

One integration defect surfaced only where the two lanes met, and is worth
recording because it looked exactly like a renderer regression: the fill work
added a `guest_rdram` field to `ConformanceReplay`, and this runner -- merged
from a separate lane -- did not set it. Setting it to `None` compiled, but then
the replay supplied 0 sources for the 1 read a partial fill now declares, so
every partial fill was refused and parity read **2 of 10**. The runner already
built an RDRAM image two lines above; it simply was not passing it. A parity
drop is not automatically a backend finding.

### 3.2 Partition B — RT64 NOT authoritative (coverage / AA / dither)

| | count |
|---|---|
| cases | **2** |
| byte-identical | 1 |
| one backend refused | 1 |

**Reported, never added to Partition A.** A difference here is not a wgpu
finding.

### 3.3 The denominator's provenance — read this before quoting §3.1

**The 10 is hand-authored.** Every case is a display list this lane wrote to
probe one specific behaviour. **A number over ten hand-chosen cases is nearly
meaningless as a fidelity estimate**, and it is not offered as one. It is a
*regression instrument* with an honest partition and a real oracle behind it.
Hand-chosen fixtures test what the author imagined; only captured content
tests what the game actually draws. See §5.

---

## 4. Ranked disagreements

Disagreements are **output, not work** — this lane does not fix them.

### 4.1 `scissor-top-rows-only` — wgpu ignores the scissor on Y. CONFIRMED.

**The strongest finding here, and it is corroborated three ways.**

A fill asks for the whole 320x240 target while `SetScissor` admits only the
top 120 rows. **38,400 pixels differ — exactly 320x120, the whole
scissored-out region.** At the first excluded pixel (x=0, y=120) RT64 leaves
the seeded `0xffff` and wgpu paints `0x07c1`.

Both **RT64 and `fn64-render-reference` match the hand-derived key; wgpu alone
does not.** Two independent lineages plus an independently derived key all
agree against wgpu, so this is not a key error.

Note that `scissor-narrower-than-rect` — the same shape on the **X** axis —
is byte-identical. **wgpu honours the scissor horizontally and ignores it
vertically.** That asymmetry is the actionable detail for whoever fixes it.

### 4.2 Partial-target fills are refused by wgpu. CONFIRMED.

`top-left-quadrant`, `single-pixel`, and `last-column-last-row` — every fill
that does not cover the whole target — are completed by RT64 and refused by
wgpu:

```
color target ... cannot become resident from partial initialization
TargetRectangle { x: 0, y: 0, width: 160, height: 120 }
```

RT64 renders all three and matches the key on all three. **This is one guard,
not three defects**, and it is the largest single contributor to the 4
non-identical cases in Partition A.

> **Owned by another lane.** The fill/scissor path
> (`crates/fn64-render-wgpu/src/targets/fill.rs`) was live under a different
> card while this measurement ran. Both 4.1 and 4.2 land in that path.
> Reported here, deliberately not touched.

### 4.3 `scissor-narrower-than-rect` — the key is the outlier, not the backends. CONFIRMED.

RT64 and wgpu are **byte-identical**, and **both disagree with the
hand-derived key**, which `fn64-render-reference` matches.

This is the one row where the oracle *vindicates* wgpu, and it is why the
runner reports per-backend key agreement rather than just a pairwise count.
The guard audit records (its §on scissor rounding) that RT64 and angrylion
genuinely disagree on **subpixel scissor rounding** — angrylion clips exactly,
RT64 snaps outward with `(x + 3) >> 2`. **HYPOTHESIS:** that disagreement is
the cause here. Settling it needs angrylion, which this lane did not run.

---

## 5. Corpus provenance, and whether real captured streams are reachable

**Yes — and the path is already committed. CONFIRMED.**

- `FN64_GBI_PACKET_DUMP` emits `entry \t lane \t pc \t w0 \t w1` TSV from
  `fn64-render-reference`'s `gbi::census::packet`, hooked into the decoder at
  `crates/fn64-render-reference/src/gbi/stream.rs:266`. That is exactly a
  `Vec<(u32, u32)>` plus the RDRAM address it was read from.
- `FN64_XBUS_STREAM_DUMP_DIR` writes big-endian `xbus-NNNN.bin` streams and
  optional full RDRAM images (`crates/fn64-abi/src/task_dispatch/rsp_commit/diagnostics.rs:121`).
- The production wgpu plan/execute/publish session does not traverse that
  legacy XBUS hook. `FN64_RAW_DPC_STREAM_DUMP_DIR` captures its owned raw-DPC
  submissions instead, with `FN64_RAW_DPC_STREAM_DUMP_SKIP` and
  `FN64_RAW_DPC_STREAM_DUMP_COUNT` selecting a bounded index window and
  `FN64_RAW_DPC_STREAM_DUMP_RDRAM` selecting the sole index allowed a full
  RDRAM image. Each stream is canonical big-endian words plus a source/range
  metadata sidecar. All outputs remain outside git.
- The parity runner now reads the TSV form directly (`FN64_WM2000_PACKET_TSV`,
  `FN64_WM2000_PACKET_ENTRY`) and reports the captured packet's size, command
  count, and **its own** target extent and destination — read from the
  packet's `SetColorImage`/`SetScissor`, never guessed. Guessing the width is
  the documented cause of "striping" misreported as a renderer defect three
  times ([harness traps](RT64-WM2000-HARNESS-TRAPS.md)).

**Nothing is committed, and that is deliberate.** A game's own RDP command
words are game content, which `README.md`'s "no game content ships in this
repo" rule covers. With the variable unset the report says
`captured_corpus.available: false` and gives the reason, rather than quietly
presenting a synthetic number as though real content backed it.

**A ROM run is required to produce a capture, and this lane did not perform
one** — one ROM at a time is a hard rule and another lane may need it. **Left
for the controller to schedule.**

**Prior art, and it is strong.** [`RT64-WM2000-THREE-WAY.md`](RT64-WM2000-THREE-WAY.md)
already replayed a **real captured WM2000 frame-0 packet** through all three
backends and reports **0 of 115,200 pixels differing for all three pairings**,
with `alpha_dither` controlled to `Disabled`. **HYPOTHESIS (quoted, not
re-measured here):** on real WM2000 frame-0 content wgpu and RT64 are already
at exact parity. That result and §3.1's 6-of-10 are not in tension — they
probe different things, and §6 says why.

---

## 6. What this number CANNOT prove

The most important section. The temptation to over-read a clean partition is
exactly the failure mode this doc exists to prevent.

1. **It is not a fidelity estimate.** Ten hand-authored fill-cycle cases are
   not a sample of anything. They were chosen to probe specific behaviours, so
   the ratio reflects the author's imagination, not the renderer's coverage of
   real content.
2. **Agreement with RT64 is not agreement with silicon.** RT64 is a separate
   lineage, which makes its agreement meaningful, but it is still an
   implementation. Both could be wrong together — §4.3 shows both disagreeing
   with a hand-derived key on the very same row.
3. **It says nothing about anything downstream of coverage.** Anti-aliasing,
   coverage-dependent blending, and dither are excluded *by construction*. A
   perfect Partition A score would leave those entirely unmeasured. Only
   angrylion can settle them.
4. **It covers fill cycle only.** No triangles, no textures, no combiner
   modes, no TMEM, no multi-cycle blending, no VI. The overwhelming majority
   of what a real frame does is outside this corpus.
5. **It is a single-frame, single-packet comparison.** No frame history, no
   inter-frame state, no swap behaviour.
6. **A refusal counted against parity is not automatically a wgpu defect.**
   A guard may be correctly protecting a real invariant; the harness traps
   record several refusals that were right. §4.2 is reported as a
   disagreement to investigate, not a proven defect.
7. **It cannot distinguish "not implemented" from "implemented differently"**
   for a refused case, because a refused case produces no pixels to compare.

---

## 7. What CI proves

[`.github/workflows/rt64-oracle.yml`](../.github/workflows/rt64-oracle.yml)
runs this gate nightly (07:40 UTC) and on `workflow_dispatch`, on a hosted
Linux runner with Lavapipe as the Vulkan device for both backends, against a
recursive clone of RT64 at the gated oracle pin `f0728a25` — which
`fn64-render-rt64/build.rs` re-asserts against
[`rt64-port-authority.json`](rt64-port-authority.json), so a drifted or dirty
checkout fails the build rather than silently comparing against a different
RT64. What a green badge proves is narrow and worth stating exactly: on that
night, over the **hand-authored, committed corpus compiled into the parity
runner itself**, every rt64-authoritative case was byte-identical between
`fn64-render-wgpu` and the RT64 C++ build except the four §4 divergences,
each of which was still failing in precisely the recorded way — same verdict,
same key attribution, same differing-pixel count. That last clause is the
point: the checker asserts the known divergences rather than skipping them, so
a case that *improves* turns the job red until this document is updated, and
the corpus cannot shrink to nothing and still pass. What it does **not** prove
is everything in §6, unchanged by having run in CI: no ROM bytes and no
captured game command streams enter this job (`AGENTS.md:169`; §5 records the
captured-corpus path as deliberately unset, `captured_corpus.available:
false`), so CI covers the same ten-ish hand-chosen behaviours a developer
covers locally — it establishes that they are *still* covered, not that more
of the renderer is.

**Caveat, unresolved until the first Actions run: the adapter differs.** Every
number in this document, including the exact `differing_pixels` counts the
checker pins for the §4 divergences — 38,400, 12 and 8 — was derived on a
**Metal** device. CI runs both backends on **Lavapipe**, a software
rasterizer. Both backends share the one adapter within a run, so an adapter
difference should not by itself make them disagree; but that is an argument,
not a measurement, and byte identity on Lavapipe is **unproven** until the
first scheduled run lands. If that run is red on one of those three rows with
a *near* count, read it as an adapter difference to record here — not as a
renderer regression. Until then the badge is evidence about the instrument,
and a red first run is not a §4 finding.

**Status after the first Actions runs (2026-09-06, PR #172) — CONFIRMED.**
The job builds end to end on `ubuntu-latest`: the RT64 C++ oracle configures
and compiles (it needs `libgtk-3-dev` for RT64's bundled file-dialog contrib,
and `build.rs` links GTK 3 on Linux), and every feature-gated runner binary
compiles and links, which is how two real breaks were caught (a trait import
missed by the `RenderBackend` split, and a stale macOS-only gate on the parity
runner). The gate itself exited with a segmentation fault immediately after
`running three-way differential`, before any case ran.

### 7.1 Lavapipe, measured (2026-09-06, Task 1.4b) — CONFIRMED, and still red

The startup fault is understood and fixed, two further Lavapipe-only faults
were found behind it, one of those is fixed, and the last one is **open**. No
Lavapipe `differing_pixels` count exists yet, so the adapter caveat above
stands: **nothing in §3 or §4 has been reproduced on Lavapipe.** Every number
in this document is still a Metal number.

The three faults, in the order they were uncovered — each backtraced on a
hosted runner, none of them worked around by catching a fault:

**(1) FIXED — RT64 dereferenced an uninitialised X11 `Display*`.** The
`ubuntu-latest` runner has no `DISPLAY`. `fn64_rt64_shim.cpp` left
`Application::Core::window` at its default on Linux (it filled the field only
under `__APPLE__`), so `Application::setup` took RT64's own
`ApplicationWindow::setup(windowTitle, ...)` helper. That helper's
`assert((sdlWindow != nullptr))` is compiled out — `build.rs` configures CMake
with `CMAKE_BUILD_TYPE=Release` — so a null `SDL_CreateWindow` fell through to
`SDL_GetWindowWMInfo(nullptr, &wmInfo)`, leaving `SDL_SysWMinfo` uninitialised,
and `windowHandle.display` became garbage that `detectRefreshRate` handed
straight to XRandR:

```
Program received signal SIGSEGV, Segmentation fault.
#0  _XFlush ()                                    from libX11.so.6
#1  _XGetRequest ()                               from libX11.so.6
#2  XQueryExtension ()                            from libX11.so.6
#3  XInitExtension ()                             from libX11.so.6
#4  XextAddDisplay ()                             from libXext.so.6
#5  ??                                            from libXrandr.so.2
#6  ??                                            from libXrandr.so.2
#7  RT64::ApplicationWindow::detectRefreshRate ()
#8  RT64::Application::setup (unsigned int) ()
#9  fn64_rt64_create ()
#10 <fn64_render_rt64::ffi::context::Context>::create ()
#11 <fn64_render_rt64::Rt64Backend as RenderBackend>::create ()
#12 fn64_render_conformance_parity_runner::rt64_bytes ()
```

(run [34050242098](https://github.com/fn64/fn64/actions/runs/34050242098);
the original failure is run 34048416797.)

RT64 is the pinned MIT oracle and is never patched, and its Linux
`detectRefreshRate` calls `XRRGetScreenResources` unconditionally with no null
check — so a real X server is a hard requirement, not a preference. The fix is
therefore on fn64's side of the boundary and in the environment: the shim
grew `create_hidden_x11_surface`, the exact Linux counterpart of the existing
`create_hidden_metal_surface`, which creates its own hidden SDL window and
publishes the X11 `Display*`/`Window` into `core.window`; and the workflow runs
the gate under `xvfb-run`. Every failure in that path now returns through the
C ABI as a named Rust error instead of faulting, including a non-x11 SDL video
driver — `SDL_VIDEODRIVER=dummy` was tested and is refused by name, because it
produces no X11 handles for XRandR to use.

**(2) FIXED — the wgpu backend panicked on an expected YUV deferral.** With a
display available, the runner reached the corpus and
`push_tmem_load` panicked on `.expect(...)` when
`bind_tmem_transfer` returned `YuvExecutionDeferred`. That is not a bug
condition: `textured-rect-yuv16` is the documented capability gap §4 records,
and `scripts/check_rt64_parity.py` pins it to `wgpu_outcome="refused"`. The
parity runner's `catch_unwind` converted the panic into that refusal on Metal;
on Lavapipe the unwind dropped the in-flight wgpu device under llvmpipe's
worker threads and the process took SIGSEGV. `push_tmem_load` now returns
`PushDecodedRawDpcError::TmemLoadBinding` and the case refuses through the
return type, with no unwind on any platform. The verdict is unchanged
(`one-refused`) and the checker still passes on Metal.

**(3) OPEN — a fault inside Lavapipe's JIT-compiled rasterizer code.** After
(1) and (2), the runner completes **38 of the 39 cases** and faults while
building the RT64 device for the last one:

```
FN64-CASE   end coverage-aa-enabled-fill
FN64-CASE begin coverage-alpha-dither-enabled
FN64-CASE   key coverage-alpha-dither-enabled

Thread 1561 "llvmpipe-0" received signal SIGSEGV, Segmentation fault.
#0  0x00007fffe956b726 in ??? ()
#1  0x0000000000000000 in ??? ()
```

(run [34053364020](https://github.com/fn64/fn64/actions/runs/34053364020).)
The faulting frame is an anonymous executable mapping with a null return
address — LLVM-generated rasterizer code inside Lavapipe, which carries no
unwind information, so the backtrace cannot be deepened without a debug Mesa
build. The process reaches ~1,500 live threads by that point, because the
runner creates and destroys one RT64 Vulkan device and one wgpu device **per
case**, ~39 times in one process, and Lavapipe's per-device worker pools do not
retire promptly. Thread-pool exhaustion was the obvious hypothesis and was
**tested and disproved**: pinning `LP_NUM_THREADS=1` did not change the
outcome (run
[34054166872](https://github.com/fn64/fn64/actions/runs/34054166872), same
fault at the same point). The remaining candidates — a per-process device
churn limit in Lavapipe, or a genuine Lavapipe defect — are not distinguished
by any evidence collected so far.

**2026-12-14 update (#310).** The scheduled gate has never passed: 0 of 97 runs since 2026-09-07. Four
environment variants were tried on the hosted runner and all four still exited 139 about three minutes
into the gate: `LP_NATIVE_VECTOR_WIDTH=128`, `GALLIVM_PERF=nopt`, both of those with `LP_NUM_THREADS=1`,
and the stock configuration; a second run on the stock Ubuntu 26.04 Mesa 26.2.4 (LLVM 22.1.2, already the
newest packaged Mesa, the kisak PPA offered nothing newer) failed the same way. No Mesa pin exists to
try. The job now carries the name `known-failing (tracked) wgpu vs RT64 C++ oracle (#310)` so it stays
red without counting as main's health. The remaining ideas are the ones above: a symbolised debug Mesa,
or one process per case, or the Metal runner.

**What this means for the gate.** The workflow stays build-only on pull
requests and runs the gate on the schedule and on dispatch, unchanged, because
the gate still cannot pass on Lavapipe and a check that cannot pass gates
nothing. The gate itself was **not** weakened, and no fault is caught or
ignored: fixes (1) and (2) are real defects removed, and (3) is recorded here
open rather than papered over. The two obvious next moves, in order, are a
debug/asserts Mesa build to get a symbolised frame for (3), or — if Lavapipe
proves unable to host 39 sequential device lifetimes in one process — moving
this gate to a macOS runner, where the whole corpus already runs clean.

The job is scheduled rather than per-PR because it clones RT64, configures
CMake across ~16 submodules and builds a static C++ renderer; it lives in its
own workflow file because `ci.yml`'s `cancel-in-progress` concurrency group is
keyed on `github.ref`, and a push to `main` would otherwise cancel a nightly
mid-build. It does additionally run on pull requests that touch the gate, the
checker, the oracle pin, or either renderer crate, so a change to the
instrument is proven on its own PR.

## 8. Reproducing

**CONFIRMED**: deterministic — three consecutive runs produced a
byte-identical JSON document.

```sh
# RT64's C++ build needs its MIT source tree. The crate default resolves
# relative to the crate manifest and does NOT resolve from a /private/tmp
# worktree; this is a worktree-location fact, not a missing dependency.
export FN64_RT64_DIR=<RT64_DIR>
export CARGO_TARGET_DIR=/private/tmp/fn64-parity-target   # keep out of the repo

cargo build -p fn64-render-conformance --features parity-runner \
  --bin fn64-render-conformance-parity-runner

# stderr carries RT64's native device banners; stdout is pure JSON.
"$CARGO_TARGET_DIR/debug/fn64-render-conformance-parity-runner" 2>/dev/null \
  | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["parity"], indent=1))'
```

With a capture available, add:

```sh
export FN64_WM2000_PACKET_TSV=/path/to/packet-dump.tsv
export FN64_WM2000_PACKET_ENTRY=0
```

---

## 9. Verification

| Check | Result |
|---|---|
| `cargo nextest run --workspace --offline` | **8664 passed / 13 skipped** — the stated baseline, unchanged |
| Parity runner unit tests | **18 passed** |
| Feature off (default features, `FN64_RT64_DIR` unset) | crate builds and tests clean; the runner compiles to nothing |
| Determinism | 3 consecutive runs, identical output digest |

### 9.1 Mutation evidence

The instrument's ability to **detect** a disagreement was mutation-tested
rather than assumed — including the arms kept, not only the ones changed. All
six mutants were killed.

| Mutant | Expected kill | Observed |
|---|---|---|
| M1: `wgpu_bytes` returns RT64's bytes | every case becomes identical | Partition A went 6/10 → **10/10**, all refusals vanished (measured against the 6/10 baseline of the day; the mutant's meaning is unchanged at 9/10) |
| M2: invert the `scissor-top-rows-only` key | parity tally **unchanged**; only key attribution moves | tally identical (6/10 at the time, 38,400 px); `rt64_matches_key` true → **false** |
| M3: declare the AA case RT64-authoritative | the partition guard refuses it | **two** tests failed independently |
| M4: count `BothRefused` as parity | the parity definition refuses it | `only_byte_identical_counts_as_parity` failed |
| M5: drop the packet-dump contiguity check | a gapped dump must be refused | `captured_parser_refuses_a_gap` failed |
| M6: `walk` gives `G_TEXRECT` 8 bytes instead of 16 | the stream desynchronises | `captured_walk_gives_texrect_sixteen_bytes` failed |

**M2 is the one that matters most.** Inverting the key left the reported
parity numbers *completely unchanged* while flipping which backend the key
blesses. That proves the parity number depends only on the two backends and
that the key is a genuinely independent third authority used purely for
attribution — not something derived from either backend to make it look good.
