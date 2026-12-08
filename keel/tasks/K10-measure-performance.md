---
covers: [C4, B5]
depends: [K07, K09]
pitch: "Establish an admitted post-fix performance baseline before selecting further renderer or runtime optimization work."
---
measure the actual 30 Hz rendered-frame budget and split guest, join, raster,
TMEM, upload, copyback, presentation, and audio-underrun costs.

deliverables:
- reproducible post-fix performance receipt ([`docs/PERF-BASELINE.md`](../../docs/PERF-BASELINE.md))

verification:
- T5

evidence:
- Post-wave (`3b547cb3`) multi-ROM and live-audio headless `scripts/check-rom-perf.py`
  baseline and macOS `sample` top-5 active CPU hotspots recorded in
  `docs/PERF-BASELINE.md` across World Tour (`NWNE`, dense-AOT, 600f PASS and
  1200f 3D attract FAIL at 17.0–21.1 ms p95), Super Mario 64 (`NSME`),
  Snowboard Kids 2 (`NK2E`, 360f PASS), Snowboard Kids (`NSKE`), and
  WrestleMania 2000 (`NWXE`, cold-boot dynamic). Visible-window presentation
  timing, `.app` idle/contended re-verification, and full phase-split closure
  remain open under B5.
