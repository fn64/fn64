---
name: Main CI needs a green run
status: open
refs: [C1, C5]
---
The repairs from `fix/launch-main-gates` landed as patch equivalents.
CI passed on the tree of `a4471838` (run as `4e506897`, 2026-09-07,
before the history rewrite). The later `56d42d09` run (47744023898) failed
clippy, doc lint, and nextest.

Local workspace verification on main `fe3f320c` passed
`cargo clippy --workspace --all-targets -- -D warnings -A clippy::all`
and workspace nextest (9,531 passed, 0 failed). Main already carries the
`AtomicU64::try_update` migration, and `21e106e0` fixed the Cargo 1.100
block-pack artifact lookup and remaining clippy issues.

The current doc sync replaces the orphaned RT64 refusal citation
`f4850c00` with its patch-identical main commit `1788ff8d` and fixes the
two remaining deferral warnings. Keep B1 open until a green hosted T1
run confirms the launch candidate.
