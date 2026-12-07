# AGENTS.md — the fn64 operating contract

You're an agent (or a human — same rules) landing in an agent-forward codebase.
Most of this project is built by AI agents in orchestrated waves; the reason
that works is that the norms are explicit and nobody gets to skip them,
including you. This file is short on purpose. Read it all.

## Read order

1. `README.md` — what this is and why.
2. `keel/README.md`, `keel/context.md`, and `keel/tasks/` — the compact current
   authority for outcomes, launch blockers, and dependency order. Keel links
   to the detailed evidence; it does not replace the docs that carry it. When
   the CLI is available, `keel tasks ./keel` is the live punch list.
3. `docs/DESIGN.md` — architecture, threading model, A/B migration plan.
4. `crates/fn64-abi` and its tests — the extern surface recompiled code links
   against. `tests/c_smoke.rs` is the live oracle: it compiles a real C caller
   against the staticlib and runs it, so the ABI shape is proven by a test that
   runs, not by prose. Read the code, not a description of it.
5. The docs referenced by whatever you're touching. Docs here are load-bearing:
   if you change behavior, you change its doc in the same commit.

`ABI-SURFACE.md` (in the legacy aki-recomp checkout) is cited ~45 times across
this repo as clean-room provenance — "this claim came from that allowed
source." Those citations are history and stay honest whether or not you can
reach the file. It was a live oracle while the surface was being transcribed;
it is not one now, and you do not need it to work here. Don't go hunting for
it (see ROADMAP Phase H).

## Clean-room protocol (non-negotiable)

fn64 is a clean-room reimplementation. Allowed sources:

- Our own design docs and behavioral specs in `docs/` (they cite their
  provenance — keep it that way).
- The public libultra manuals (cite section names).
- The MIT recompiler source ([fn64/n64recomp](https://github.com/fn64/n64recomp))
  and the C it generates — that's the ABI we serve.
- Public hardware documentation.
- Permissively-licensed N64 references, licenses verified from their LICENSE
  files 2026-07-18 (`docs/DISCOVER-PLAN.md` "Research intake" records the
  verification): ares (ISC), paraLLEl-RDP (MIT — its Angrylion reference
  lineage is unlicensed and stays excluded), n64-systemtest (MIT), libdragon
  (Unlicense). Same precedent as reading MIT RT64. MAME remains excluded
  (GPL-2.0+ as a whole; its documented Lua/debugger interfaces are fine for
  black-box use). ddisasm is AGPL: cite its paper's concepts, never its code.
- By project-owner decision 2026-07-28, N64LoaderWV may be executed, reviewed,
  and maintained in a separate fork despite its repository having no declared
  license. That exception is for loader/tool engineering, not N64 behavioral
  authority: its mappings and analysis remain candidate evidence, and its code
  does not enter fn64's MIT/Apache distribution.
- By project-owner decision 2026-08-01, **measured observations about a ROM may
  be read from any decompilation or reverse-engineering project regardless of
  its declared license**, including projects with none. An observation is a
  fact about the cartridge that anyone disassembling the same bytes would
  derive identically: function boundaries and addresses, segment ROM/VRAM
  maps, overlay geometry, struct offsets, symbol names bound to addresses.
  These are not the project's expression to license, and they are how the
  discovery corpus is graded (zeldaret/oot, zeldaret/mm, SM64, Kirby 64,
  pmret/papermario).

  The distinction is what you extract, not what the repository's LICENSE says:

  - **Allowed** — reading its addresses, layout tables, and splat/linker
    configuration; citing them as answer keys, gradings, or measurements.
  - **Not allowed** — copying, adapting, or transcribing its *code* into fn64,
    or letting its implementation choices become fn64's design. GPL runtime
    implementations stay excluded outright (see below); the observation
    allowance never reopens them.

  Record each project used this way in `docs/DISCOVER-PLAN.md` "Research
  intake" with the date and what was taken. An observation still needs a
  citation like any other design claim.
- m2c is excluded from this toolchain: do not install, invoke, vendor, read, or
  build an adapter for it.

Disallowed: reading GPL runtime implementation code (ultramodern/librecomp
internals, or any GPL runtime). Not for "inspiration," not to "check one
thing." If a behavior is only knowable from that code, the answer is a
differential experiment against the reference runtime as a black box — trace
it, don't read it. Every design claim states which allowed source it came from.

## Validation bars

- Deterministic bug fix: a test that failed before and passes after,
  then 10 consecutive clean runs as a flake check when a run takes under
  a minute (3 runs if longer). Repetition detects hidden nondeterminism;
  it adds no correctness evidence beyond the first run.
- Workspace-affecting change: one clean workspace/CI run unless the task's
  narrower documented gate is the actual release authority.
- Concurrency/race fix: name the exact interleaving your fix closes, in
  a comment at the fix site, and add a test that forces that interleaving
  (a barrier, a blocking channel, or loom). Use 20+ stress runs only when
  the interleaving cannot be forced, and say so in the comment. Twenty
  clean runs rule out only races that fire on more than about one run
  in six.
- A green run proves only the gate it actually exercised. Don't report it as
  broader evidence.
- "Not verified" is an acceptable, respectable status. A false "done" is the
  one unforgivable sin here. When in doubt, report the doubt.

## Behavior rules

- **Loud traps, no silent shrugs.** Unimplemented ABI surface panics with the
  symbol name and call context. Never emit a silent no-op, a defensive
  null-guard that hides corruption, or a fallback that masks a missing
  feature. If you're tempted to guard, you haven't found the bug yet.
  *Distinguish missing features from valid hardware no-ops:* empty, reversed,
  or fully scissored-away RDP primitives are valid 0-pixel draws on hardware
  and in `fn64-render-reference` (model them via `PrimitiveClip::Empty`, never
  `Err`). Any new renderer rejection must state whether `fn64-render-reference`
  also rejects it or explicitly mark it as a temporary lane gap.
- **Differential evidence.** Behavior changes get diffed, and you attach the
  diff (or its absence) to your claim. Use a differential that actually runs:
  - `scripts/lane-parity.sh N` — first mechanically audits the c/rs generated
    callable-body sets, then compares per-swap framebuffer SHAs only if that
    authority precondition holds. The current legacy C lane has callable empty
    bodies that fn64 recompiles correctly, so default mode rejects it as an
    arbiter from swap zero. `scripts/lane-parity.sh --observe N` retains a
    labeled, non-authoritative framebuffer comparison; no observed matching
    horizon proves the missing bodies were irrelevant. See
    `docs/PARITY-METHOD.md`.
  - `cargo nextest run -p fn64-abi` — `c_smoke` links a real C caller against
    the staticlib, so the ABI shape is proven by a test, not by prose.
  - `crates/fn64-cpu-runtime/tests/oracle.rs` + friends — per-instruction
    differential of fn64's emitted bodies against N64Recomp's C. Note its
    blind spot: it compares CODEGEN, so anything applied above codegen (a
    config stub, a patch) is invisible to it.

  Diffing against the reference *runtime* (ultramodern et al.) is NOT a
  mechanism this repo has — `fn64-diff` implements a comparator but the
  savestate-transplant path it needed cannot work (see DESIGN.md: functions are
  the smallest resumable unit). Do not cite a differential you did not run.
- **Types before audits.** If an invariant can live in the type system —
  ownership of a queue, the single-runnable-thread token, an rdram address
  newtype — put it there. An invariant enforced by review is a bug with a
  delay timer.
- **One vector type per port.** A ported struct field, function parameter, or
  return value that upstream spells `float3`/`float4` is
  `fn64_render_ir::Vec3`/`Vec4` (`crates/fn64-render-ir/src/rsp_math.rs:42`
  and `:72` — `Copy`, `PartialEq`, `Default`, documented as "a backend-neutral
  N-component float vector, matching HLSL `float3`/`float4`"). This holds
  whether the C++ spelling is `hlslpp::float3` or `interop::float3`; the two
  denote the same component set, and a rule splitting them by namespace was
  reverse-engineered from a stale conflict, not decided. Three exceptions,
  each for a reason, not a preference:
  - **The shared type carries a contract your source does not define.** Prefer
    a local type and say so in Nonclaims. `Mat4` documents `mul` semantics
    (`rsp_math.rs:97`); `interop::float4x4` declares no multiplication at all,
    so `rt64_hlsl_interop.rs:819`'s `Float4x4` stays local and
    arithmetic-free. Adopting a shared type imports every claim it makes.
  - **The value is shader-local, not a ported type.** Loose `float3`/`float4`
    locals inside an HLSL body, and caller-supplied already-sampled values,
    stay bare `[f32; N]` — there is no upstream type to reuse.
  - **Independent test oracles.** An oracle written to check a `Vec3` port
    should not be built from `Vec3`; the different shape is what makes it
    independent evidence rather than a transcription of the implementation.

  `fn64-render-ir` has no `Vec2` and no 3x3 type. Their absence is not a
  license to invent a competing `Float3` — it is why a local `Mat3` or a bare
  `[f32; 2]` is correct there. Make no `repr(C)`, size, alignment, or ABI
  claim about any of these types when you reuse one; `rt64_hlsl.h` declares an
  alignment mismatch across its own HLSL/C++ boundary.
- **Mechanism over patch.** If you fix an instance of a bug class, build the
  sweep that finds the rest of the class. One-off fixes to recurring shapes
  get bounced in review. Doc drift is such a class and now has its sweep:
  `scripts/lint-docs.py` (dangling refs, README crate coverage, phantom env
  vars, a blind regen recipe). Run it alongside the tests; if you change a
  doc's shape, teach the linter rather than exempt the doc.

## Scope & hygiene

- Match the surrounding idiom. Comments state constraints the code can't —
  never narrate what the next line does, never argue the change is correct.
- Commits are evidence-cited: what you verified, how, and the run counts.
- No game content, no ROM bytes, no recompiled-game output ever enters git.
  Check what you're staging.
- If your task boundary says a path belongs to someone else, it does — even
  if your fix "would only take a second."

## Commit messages

No tool parses these — `grep -rln "git log\|commit message" scripts/*.py
tools/*.py` returns nothing. Every line is written for the next human (or
agent) reader, which means a message that has grown into a transcript of the
lane's report is serving nobody: the reader wanted a record of the change, not
a re-run of the work. A port-card message states the port's claim and the
minimum evidence a reviewer needs to trust it; everything a reviewer would need
to *extend* the port belongs in the module doc header, and everything they'd
need to *audit the process* belongs in the lane's own report, not in git log.

**Target ~20 lines for a port card, ~8 for a mechanical doc-regen commit.**
Derived from what survives when transcript is cut, not asserted: the
"what/why", the measured evidence line, nonclaims, and — when they happened —
a correction or disproof compress to that range without losing a claim a
reviewer needs. Regen commits carry only the delta, the reconciliation reason,
and the measured evidence, which is naturally shorter.

Load-bearing, keep in the commit:

- **What changed and why**, in a few lines — the claim, not the investigation.
- **Evidence, measured not quoted**: test counts before/after, the exact
  command class (unit run, 10x/20x determinism, release-profile), and any
  baseline you had to re-measure because a brief's number didn't match this
  checkout. This project has shipped stale briefed numbers before; a commit
  that states "baseline measured, not quoted" is recording that the discipline
  was followed, not padding.
- **Nonclaims**: what the change does *not* claim — unwired module, no
  production admission, no `repr(C)`/size/alignment/ABI assertion, no behavior
  change. This is the guard against the failure mode the project most fears
  (an unwired characterization port read as a shipped feature), so it stays in
  the commit even when it's also restated in the module doc.
- **Corrections and disproofs**, compressed to the claim and the proof, not
  the narrative. When a lane disproves a premise it was handed — including its
  own earlier draft — record what was believed, what disproved it, and what is
  true now. A "fix" that mutation testing disproved ships as a disproof, not
  silently as a revert; the commit is the only place that history survives
  once the module doc has been corrected to just state the truth.
- **Per-file drift disclosure for batch cards**: which files in the batch got
  no port, partial, or full credit, because the inventory credits a source
  `ported` at file granularity and a citation can over-credit a mostly-unported
  file by several times its real content. State the ratio (e.g. "4 of 68
  lines, ~6%"), not the full per-file table — see below.

Verified transcript — cut from the commit, but confirm where the fact still
lives before cutting it:

- **Per-file decision tables and full mutation tables are not transcript now —
  check first.** Reading the actual module doc headers this convention
  describes: `rt64_framebuffer_shaders.rs`'s per-file table (16 rows, each
  with a line-range citation) is already in the module's own header in more
  detail than any commit restates it, so a commit's copy is redundant and can
  shrink to the one-line ratio above. But the *mutation* tables (which
  mutation, which assertion killed it) in the same commits do **not** appear
  in the module doc headers at all — `grep -n "kill\b"` against
  `rt64_framebuffer_shaders.rs` and `rt64_render_pipeline_types.rs` finds
  nothing. If the module doc doesn't carry the mutation list, the commit is
  the only place it survives; cutting it there loses information, so keep a
  compressed form (mutation count and kill count, e.g. "16 mutations, 16
  kills") even where the per-file table can go.
- **Hazards already stated in the module doc** — restating a doc's own caveat
  in prose the commit re-derives. Cite the doc location instead of
  re-explaining it.
- **Process narrative**: what was tried first, ruled out, or re-derived by
  hand before landing on the kept form. Valuable for a post-mortem, not for
  the git log; it belongs in the lane's report, not in this repo's history.

No attribution trailers: commits carry no `Co-Authored-By:` or
`Claude-Session:` lines and no session links.

## When you're stuck

Report the precise frontier — the failing invariant, the trace, what you ruled
out — and stop. A well-documented dead end is a deliverable; thrashing isn't.
The next wave (maybe you, with fresh context) starts from your evidence
instead of your optimism.
