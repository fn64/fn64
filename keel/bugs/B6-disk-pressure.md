---
name: Local disk pressure obscures WIP
status: open
refs: [C2, C5]
---
At keel creation the data volume reached 93% use with 67 GiB free. An
artifact-only sweep recovered about 28 GiB. By the `fe3f320c` review,
16 merged worktrees totaling 41 GiB and the branches
`feat/fn64-platform-ui-extensions` and `feat/fn64-platform-phase-b` had
been retired. The cleanup items still awaiting disposition are the
**docs/sync-current-truth** branch (integrated by this change) and 17
historical stashes dated 2026-07-17 through 2026-08-27.
