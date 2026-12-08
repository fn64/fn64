---
status: in_progress
covers: [C2, B2, B6]
pitch: "Account for every branch, worktree, and stash before integration or cleanup can discard useful work."
---
inventory: 134-commit performance tip; current five-commit WM block branch;
telemetry/closure ancestors; alternate W01/native-aspect lines; Conker and
generated-host discovery lines; dirty corpus/playable worktrees; 17 stashes.

deliverables:
- one land/superseded/archive/discard disposition per WIP lineage
- recoverable archive receipt for every unique dirty state removed

At `fe3f320c`, the performance tip had landed as `92c4f076` (B2) and
`fix/launch-main-gates` had landed as patch equivalents. Both
`fix/render-scissor` and `fix/render-artifact` still have one commit
without a patch equivalent on main. B6 records the retired worktrees
and branches. Seventeen stashes still need disposition.

verification:
- git reachability and patch-equivalence audit
- dirty tracked diff plus untracked inventory before removal
