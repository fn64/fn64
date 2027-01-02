# AGENTS.md — the fn64 operating contract

You're an agent (or a human — same rules) landing in an agent-forward codebase.
Most of this project is built by AI agents in orchestrated waves; the reason
that works is that the norms are explicit and nobody gets to skip them,
including you. This file is short on purpose. Read it all.

## Read order

Start with the map, then open only the subsystem doc for the area you touch:

1. `README.md` — what this is and why.
2. `docs/DESIGN.md` — compact architectural map (crate graph, thread/memory
   boundaries, A/B migration overview, and index to modular subsystem docs under
   `docs/design/`).
3. `docs/ROADMAP.md` — open work and current priorities.
4. **On demand (read only for the subsystem/task you touch):**
   - The matching `docs/design/*.md` file linked from `docs/DESIGN.md`.
   - `docs/RELEASE-GATE.md` — when checking release criteria, compatibility
     claims, or running release gates.
   - `crates/fn64-abi` and `crates/fn64-abi/tests/c_smoke.rs` — when touching
     ABI, runtime, or recompiled-game boundaries (read the code, not prose
     about it).
   - Any other doc referenced by whatever you're touching. Docs here are
     load-bearing: if you change behavior, update its doc in the same commit.

Do not hunt for `ABI-SURFACE.md` — it is historical clean-room provenance from
the legacy aki-recomp checkout; before questioning its citations, read
`docs/CLEAN-ROOM.md#historical-provenance-abi-surfacemd`.

## Clean-room protocol (non-negotiable)

fn64 is a clean-room reimplementation. Every design claim states which allowed
source it came from.

- **Allowed:** our own `docs/` specs, public libultra manuals (cite section
  names), MIT [fn64/n64recomp](https://github.com/fn64/n64recomp) and the C it
  generates, public hardware docs, and license-verified permissive N64
  references (ares ISC, paraLLEl-RDP MIT excluding Angrylion, n64-systemtest
  MIT, libdragon Unlicense, MIT RT64).
- **Disallowed:** reading GPL runtime implementation code
  (ultramodern/librecomp internals or any GPL runtime) — never for
  "inspiration" or "to check one thing" (run a black-box trace instead). MAME
  source (GPL-2.0+; Lua/debugger black-box use is fine), ddisasm code (AGPL;
  paper concepts only), and `m2c` (excluded from this toolchain) are disallowed.
- Using a decomp/RE project, N64LoaderWV, or a tool not listed above? Read
  `docs/CLEAN-ROOM.md` first.

## Validation bars

- Deterministic bug fix: a test that failed before and passes after, then 10
  consecutive clean runs as a flake check when a run takes under a minute (3
  runs if longer). Repetition detects hidden nondeterminism; it adds no
  correctness evidence beyond the first run.
- Workspace-affecting change: one clean workspace/CI run unless the task's
  narrower documented gate is the actual release authority.
- Concurrency/race fix: name the exact interleaving your fix closes in a
  comment at the fix site, and add a test that forces it (barrier, blocking
  channel, or loom). Use 20+ stress runs only when the interleaving cannot be
  forced, and say so in the comment.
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
  diff (or its absence) to your claim. Do not cite a differential you did not
  run. Before running or citing a differential check, read
  `docs/PARITY-METHOD.md#differential-mechanisms`.
- **Ambiguous hardware.** Before you pick a value that no allowed source
  settles, read `docs/HARDWARE-AMBIGUITY.md`, and record your choice there in
  the same commit. To triage a stuck ROM, locate its first failing stage
  in `docs/CORPUS-LEDGER.md` and follow the replay procedure in `docs/STAGE-D.md`
  for execution failures.
- **Types before audits.** If an invariant can live in the type system —
  ownership of a queue, the single-runnable-thread token, an rdram address
  newtype — put it there. An invariant enforced by review is a bug with a
  delay timer.
- **One vector type per port.** Before porting any upstream
  `float3`/`float4`/matrix type, read
  `docs/RENDER-PORTING.md#one-vector-type-per-port`.
- **Mechanism over patch.** If you fix an instance of a bug class, build the
  sweep that finds the rest of the class. Run `scripts/lint-docs.py` alongside
  the tests; if you change a doc's shape, teach the linter rather than exempt
  the doc.

## Scope & hygiene

- Match the surrounding idiom. Comments state constraints the code can't —
  never narrate what the next line does, never argue the change is correct.
- Commits are evidence-cited: what you verified, how, and the run counts.
- No game content, no ROM bytes, no recompiled-game output ever enters git.
  Check what you're staging.
- If your task boundary says a path belongs to someone else, it does — even
  if your fix "would only take a second."

## Commit messages

Target ~20 lines for a port card, ~8 for a mechanical doc-regen commit. Keep
what is load-bearing: **what changed and why**, **evidence (measured not
quoted)**, **nonclaims**, **corrections and disproofs**, and **per-file drift
disclosure** (ratio, not full table). No attribution trailers (`Co-Authored-By:`,
`Claude-Session:`, or session links). Writing a port-card or doc-regen commit?
Follow `docs/COMMIT-MESSAGES.md`.

## When you're stuck

Report the precise frontier — the failing invariant, the trace, what you ruled
out — and stop. A well-documented dead end is a deliverable; thrashing isn't.
The next wave (maybe you, with fresh context) starts from your evidence
instead of your optimism.
