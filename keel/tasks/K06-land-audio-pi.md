---
status: retired
covers: [C2, C4, B2]
depends: [K05]
pitch: "Land independently proven PI, interrupt-authority, audio delivery, and diagnostic changes before performance policy."
---
keep forensic tooling separate from fixes; retain the reversals that exonerate
RSP/resampling and locate CPU-data or scheduling causes.

deliverables:
- PI and audio correctness landing units

verification:
- T2

retired 2026-12-06: the whole performance tip landed as `92c4f076` on
2026-09-06, so this extraction unit is moot. Validation of the landed code
is K02/T1; see B2 for the per-group review.
