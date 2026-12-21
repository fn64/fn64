# Cluster Factory Loop & Stage 1 Diagnostic Brief Contract

This document defines the 5-stage **Cluster Factory** operating loop for pushing
`fn64` toward strict AOT playability across the authorized corpus with low token
burn, clean-room hygiene, and zero per-title hacks.

## 1. The 5-Stage Loop

```text
[Stage 0: $0 Nightly & Cluster Packet]
  tools/corpus-ledger/nightly.py (--identity reuse + aot-600f parity) -> ledger.sqlite
  -> tools/cluster-packet.py (>=5 distinct ROMs floor, 3 fastest reps, <10s repro)
       |
       v
[Stage 1: $0 Local Triage (Studio qwen4:latest)]
  Reads private packet + targeted crate slices -> emits <=40-line Diagnostic Brief (0600)
       |
       v
[Stage 2: Surgical Build (wip_limit: 2, fresh thread/card)]
  Synthetic <1s unit test -> 3 packet reps (<30s) -> canaries -> scripts/local-gate.sh
       |
       v
[Stage 3: Cross-Family Review (Hard 2-round cap)]
  Round 1 fix -> Round 2 verify (or ship passing core + split residual follow-up)
       |
       v
[Stage 4: Hands-Free Land & Overnight Proof]
  scripts/land.sh -> scripts/land-train.py (receipt reuse) -> Stage 0 nightly
```

### Stage 0 — Zero-Token Nightly & Cluster Packets

- `tools/corpus-ledger/nightly.py` runs `census-default`, `stage-d`, `stage-a`,
  and `aot-parity` (`aot-600f`, priority 42) with complete `--identity` keys so
  an unchanged `main` commit reuses cached main rows instead of re-executing the
  corpus.
- Candidate A/B census arms, `perf-aot`, and `cohort` support
  `"skip_if_sha_unchanged": true` so unchanged commits finish in seconds.
- `crates/fn64-discover/src/commands/gate_rom_recompile.rs` emits an additive,
  bounded `unsupported_destination_reasons` breakdown inside
  `FN64_RECOMPILE_REPORT` (counts by `DestinationReason`, incoming edge kind,
  and unmapped hardware domain; zero titles, paths, hashes, or addresses).
- `tools/cluster-packet.py` bundles nightly failures into private
  `fn64.cluster-packet.v1` JSON packets (minimum cluster floor `>= 5` distinct
  ROMs while such clusters exist; 3 smallest/fastest deduplicated
  representatives per cluster) and writes a sanitized `ranking-public.md`.

### Stage 1 — Local `qwen4:latest` 40-Line Diagnostic Brief

Before opening a cloud builder thread, a single bounded local triage pass on
Studio (`opencode/ollama/qwen4:latest`) reads only the private cluster packet
and targeted 80-line source slices around `suspected_sites`. It writes a
**hard-capped 40-line Diagnostic Brief** (`0600`) to
`<packets-dir>/<cluster-id>.brief.md` using the schema in §2.

### Stage 2 — Surgical Build (`wip_limit: 2`)

- **WIP cap:** `wip_limit: 2` across `fn64` (typically 1 Stage A lane + 1 Stage D
  or parity/infra lane). Never fan out speculative parallel build lanes.
- **Fresh thread per card:** Launch a fresh short-lived builder thread per card
  receiving only the 40-line Diagnostic Brief and the private packet path.
  Escalate reasoning effort or model tier only when Stage 1 sets
  `Escalate: true`.
- **Fast `<60s` inner loop:** Add a synthetic `<1s` unit test (zero retail ROM
  bytes), verify all 3 packet representatives via
  `python3 tools/cluster-packet.py repro <packet> --all-reps`, run gate canaries,
  and finish with `scripts/local-gate.sh` (producing a signed receipt under
  `scripts/main-watch.py`). Never run full 350-ROM sweeps inside a feature card;
  Stage 0 verifies the full corpus overnight for zero cloud tokens.
- **Monolith guard ("Split Touched Helper"):** When a card touches a source file
  exceeding 3,000 lines and would add more than 80 net lines, extract the
  touched helper into a sibling submodule in the same PR.

### Stage 3 — Cross-Family Review (Hard 2-Round Cap)

- Route independent review to a cross-family reviewer (lightweight tier for
  additive/harness fixes, frontier tier for compiler/ABI/hardware semantics).
- Enforce a hard 2-round cap: address Round 1 findings, verify in Round 2, and
  split any non-blocking residual into a linked follow-up ticket rather than
  entering multi-round review loops.

### Stage 4 — Hands-Free Land & Overnight Proof

- Land via `scripts/land.sh` into `scripts/land-train.py` (reusing the scoped
  `scripts/local-gate.sh` receipt).
- The next Stage 0 nightly measures the landed `main` commit across the full
  corpus and runs `aot-parity` (`aot-600f`) across newly converged
  `Stage A ∩ Stage D1` ROMs, pinned canaries, and a rotating slice of 15
  `Stage A ∩ Stage D2` ROMs.

## 2. Stage 1 Diagnostic Brief Schema (Hard Cap: 40 Lines)

Every Stage 1 brief MUST stay at or under **40 lines total** and carry **zero**
retail game titles, cart IDs, or ROM bytes:

```markdown
# Diagnostic Brief: <cluster_id> (<= 40 lines total)
- **Lane / Impact:** <stage-a | stage-d | aot-parity | infra> · <N> ROMs · Verdict: <engine_bug | compiler_bug | harness_artifact | mixed>
- **Private Packet:** <private-packets-dir>/<cluster_id>.json
- **1-Command Repro (<10s):** `python3 tools/cluster-packet.py repro <packet> --slot rep1`
- **Escalate:** <false | true (concrete coupling reason)>

## Root Cause (<= 8 lines)
- Exact site(s): `crates/<crate>/src/<path>:<line>`
- Mechanism: <3-5 concrete sentences tied directly to code lines and rep telemetry; zero guesses>
- Shared invariant: <1 sentence explaining why >=N ROMs hit this site>

## Minimal <1s Unit Test Sketch (<= 8 lines)
- Target test file: `crates/<crate>/src/<mod>/tests.rs` (synthetic fixture, zero ROM files)
- Setup & Assert: <minimal struct/instruction/wire input and expected Ok or state>

## Owned Files & Monolith Guard (<= 6 lines)
- Owned: `crates/<crate>/src/<file1>`, `crates/<crate>/src/<file2>`
- Monolith alert: <none | YES: <file> is <N> LOC — extract touched helper into sibling module>

## Verification Plan (<= 5 lines)
1. `scripts/cargo-slot.sh nextest run -p <crate> <test_filter>` (<5s)
2. `python3 tools/cluster-packet.py repro <packet> --all-reps` (<30s)
3. Gate canaries + `scripts/local-gate.sh`
```

## 3. Privacy & Clean-Room Boundaries

- **Private state stays outside git:** Cluster packets, Stage 1 briefs, and
  nightly artifacts live strictly under the private PM state tree (`0700`
  directories, `0600` files). Never commit packets, briefs, ROM paths, or
  recompiled output to git.
- **Sanitized public summaries:** `ranking-public.md` and FactoryOS ticket
  descriptions may contain only aggregate counts, allowlisted normalized
  signatures, repo-relative `crates/...` or `tools/...` locations, and relative
  packet filenames. `tools/cluster-packet.py` enforces a fail-closed check
  rejecting any 12+ hex hash, absolute path, ROM extension/region tag, ROM
  filename, title stem, cart ID, or non-allowlisted diagnostic before writing
  `ranking-public.md`.
- **Sealed blind holdout (`#455`):** Both bundling and `repro` execution fail
  closed unless a valid `#455` exclusion manifest (`>= 4` distinct ROM entries)
  is loaded, resolve all blind ROM identities (raw SHA-256, aliased `rom_key`,
  and canonical paths) before counting or execution, and validate all `repro`
  arguments and environment variables before spawning any subprocess.
- **Clean-room sources only:** Follow `docs/CLEAN-ROOM.md` and `AGENTS.md` on
  every cluster fix; run `scripts/lint-docs.py` and
  `scripts/lint-clean-room-names.py` before landing.
