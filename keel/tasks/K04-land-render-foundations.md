---
status: retired
covers: [C2, C4, B2]
depends: [K01, K02]
pitch: "Extract renderer ownership, copyback sharing, worker reuse, and replay foundations as independently reviewable units."
---
start with the early renderer spine through exact task replay; preserve literal
RT64 arithmetic while isolating scheduling and resource policy.

deliverables:
- renderer foundation landing units

verification:
- T2

retired 2026-12-06: the whole performance tip landed as `92c4f076` on
2026-09-06, so this extraction unit is moot. Validation of the landed code
is K02/T1; see B2 for the per-group review.
