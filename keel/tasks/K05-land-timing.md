---
status: retired
covers: [C2, C4, B2]
depends: [K04]
pitch: "Land typed deadlines, renderer barriers, VI presentation, trace integrity, and PGO tooling without mixing later audio policy."
---
split correctness from observability and retain disproof commits where they are
the evidence that an optimization premise was wrong.

deliverables:
- runtime timing and presentation landing units

verification:
- T2

retired 2026-12-06: the whole performance tip landed as `92c4f076` on
2026-09-06, so this extraction unit is moot. Validation of the landed code
is K02/T1; see B2 for the per-group review.
