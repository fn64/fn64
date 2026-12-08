---
name: Performance integration tip is red
status: fixed
refs: [C2, C4]
---
`perf/wm2000-audio-lockfree-land` (tip `85db510a`, 134 commits) landed on
2026-09-06 as the single commit `92c4f076` on main. Its tree is identical to
merge `2f6fd037`, whose second parent is the tip; `git cherry` still marks
all 134 commits `+` only because the landing squashed them. Main CI passed on
the tree of `a4471838` the next day. A 2026-12-06 commit-by-commit review
found no group that still needs landing: renderer, timing, PI and audio units
are on main, the settlement policy and bounded VI join / early-DMA-idle
experiments were superseded by `fc9763d9` and `e4cb3a30`, and the measurement
and disproof commits (for example `c80c648d`, `574acfd3`, `1135b561`) are
archive evidence. Keep the branch as the per-commit record.
