---
covers: [C1, C3, C4, C5]
depends: [K03, K08, K10]
pitch: "Separate current product truth from historical design evidence without migrating the Markdown corpus into Keel."
---
make README and short current-state docs authoritative; mark or relocate
superseded plan sections while preserving citations and history.

deliverables:
- concise current-state documentation

verification:
- T1
- T7

evidence:
- This sync updates README, `docs/DESIGN.md` §1, ROADMAP, the WM2000 closure
  plan, and Keel to reflect main `fe3f320c`. Superseded plans and snapshots
  carry banners. K03, K08, and K10 still track release policy, compatibility
  evidence, and the performance baseline.
