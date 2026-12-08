# context

scope: prepare fn64 for a public developer preview while preserving clean-room
provenance, loud unsupported frontiers, and measured compatibility claims.

current state at main `fe3f320c`: local workspace Clippy with
`-D warnings -A clippy::all` and workspace nextest (9,531 passed, 0 failed)
are green. B1 tracks hosted T1 confirmation. The 134-commit performance
integration tip landed as `92c4f076` (B2). Main includes `LICENSE-MIT` and
`LICENSE-APACHE` (B4).

workspace cleanup: 16 merged worktrees totaling 41 GiB and the
`feat/fn64-platform-ui-extensions` and `feat/fn64-platform-phase-b` branches
were retired. The remaining cleanup items are **docs/sync-current-truth**
(integrated by this change) and 17 historical stashes (B6).

release posture: preview, not universal compatibility or a stable consumer
release. A ROM-stage result never implies a later stage passed.

source of truth: code and executable checks decide behavior; `docs/` retains
the evidence; this graph decides which result is current and what blocks launch.
README and `docs/DESIGN.md` §1 carry the current user-facing and architecture
summary; dated plans keep their history.
