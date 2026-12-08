---
status: retired
covers: [C2, C4, B2, B5]
depends: [K05, K06]
pitch: "Remeasure the audio-priority presentation and early-DMA-idle experiments before choosing defaults or retirement."
---
the early-DMA-idle result is promising but remains default-off; decide whether
its state transition is architecturally valid before performance admission.

deliverables:
- admitted or retired experiment decisions

verification:
- T2
- T5

retired 2026-12-06: the experiments' code landed in `92c4f076`, then
`fc9763d9` made early DMA idle unconditional and replaced the bounded VI
join with deterministic retirement deadlines, and `e4cb3a30` presents the
committed front buffer concurrently. B5 tracks the remaining measurement.
