# Motion Qualification — Tier 4 Slice 1E + 1F

This document specifies the automated qualification contract, V1 prerequisites,
threshold policy, reproduction commands, and current measured status for
fn64's Presentation-only 120 Hz guarded 3D transform interpolation
(`MotionInterpolation::Guarded3d`).

## Scope and Nonclaims

- **Admitted V1 scope (Slice 1):** Unclipped flat-shaded opaque rigid 3D
  triangles submitted through admitted `F3DEX2` HLE display lists at `2×`
  Crisp HD (`Direct`) with `MSAA Off` on a visible shared-device `wgpu` Metal
  surface targeting `120 Hz`.
- **Explicit user consent:** `MotionInterpolation::{Off, Guarded3d}` defaults
  to `Off` (`SettingScope::Presentation`). Selecting `--frame-rate 120hz`,
  pressing `F6`, or choosing a Visuals preset never enables smooth 3D motion
  silently. Both `F1` → `Video` and the Couch Drawer → `Visuals & Mods` expose
  the `"Smooth 3D motion"` toggle with the `17–50 ms` visual latency
  disclosure and a truthful inactive reason whenever V1 prerequisites or
  automatic suspend guards are active, without rewriting user settings.
- **Automatic suspension:** Capture and 120 Hz subframe wakes suspend
  immediately when `Off`, F1 settings/pause is open, the Couch Drawer is open,
  the window is occluded, online netplay is active, fast-forward is active,
  diagnostic every-field delivery is enabled, or deadline pressure triggers
  (2 consecutive missed slots or 3 misses in 120 slots → 120 completed guest
  fields cooldown).
- **Nonclaims (hard stop-line before Slice 2):**
  - Fast3D / F3DEX microcodes, articulated bone hierarchies / skinning,
    clipping, lighting/fog/UV motion, `4×` / `8×` scale, and `4×` MSAA remain
    declined or native-fallback in Slice 1.
  - Interpolated subframes never synthesize a guest `FramePayload`, never emit
    a second `PreparedRecord`, and never tick guest CPU, VI, audio, input, or
    saves.
  - Headless or 60 Hz hosts are **unqualified** for the live 120 Hz Metal
    cadence gate and fail closed (`status: "unqualified"`, exit `3`). Live
    Apple Silicon 120 Hz ProMotion qualification requires running on a
    MacBook Pro with a visible 120 Hz ProMotion display.

## Architecture and Ownership

- **Renderer & GPU replay (`crates/fn64-render-wgpu`):**
  - `crates/fn64-render-wgpu/src/hle/provenance.rs`: bounded HLE provenance
    capture and ordinary HD depth-completeness clearing on depth-compared
    draws without a fresh Z clear (`SharedOrAliasedZ`).
  - `crates/fn64-render-wgpu/src/production/presentation_geometry/worker.rs` and
    `crates/fn64-render-wgpu/src/production/presentation_geometry/motion.rs`:
    dedicated `motion_epoch` on `worker::Shared` (separated from ordinary-HD
    `Epoch::scene` so motion toggles, suspends, and `PairRejected` cuts never
    starve ordinary HD jobs or wipe committed HLE passes), typed
    `MotionEndpointKey::{Hle, Bank}` worker-cached 2× Direct endpoints,
    separate fenced scratch attachments within shared 384 MiB attachment and
    64 MiB auxiliary budgets, and nonblocking GPU status acquisition.
- **Shell & UI (`crates/fn64-shell`, `crates/fn64-ui`):**
  - `crates/fn64-shell/src/game/window/motion.rs`: pending-free 120 Hz
    deadline scheduler, monotonic `A → A+¼ → A+½ → A+¾ → B` frame-B deferral
    (preventing `B` flash ahead of `A→B` subframes while snapping immediately
    to whole-curr `B` on cuts, fallback, suspend, or active HUD/overlay),
    V1 prerequisite/suspend gate, enqueue-failure backoff, pressure cooldown,
    and distinct guest-frame vs interpolated-subframe telemetry
    (`SubframeInterpolationState::Active` only after a real interior
    `0 < alpha < 1` submission).
  - `crates/fn64-ui/src/overlay.rs`, `crates/fn64-ui/src/couch/drawer.rs`,
    `crates/fn64-ui/src/settings.rs`: `"Smooth 3D motion"` control,
    `17–50 ms` disclosure, truthful inactive reason, and Presentation-scoped
    setting declaration.
- **Qualification harness (`motion-qualification` feature & standalone tool):**
  - `crates/fn64-shell/src/game/motion_qualification.rs`: feature-gated
    synthetic oracle suite (seeds `0, 1, 17, 65537`), `>= 600`-field
    end-to-end isolation gate exercising real `WgpuBackend::process_task`
    (F3DEX2 HLE lowering, provenance capture, VI association, 2× Direct
    worker endpoint caching) + `WindowMotionController` (`poll_deadline` ->
    real `submit_motion_slot` -> real GPU worker completion outcomes), real
    `fn64-session` / `fn64-abi` `GuestKernel` format-v22 `fn64stat` save-state
    capture/restore round-trips at fields `60, 300, 540` (+ `60` post-restore
    VI fields), real `fn64_net::AdmissionGate` + `HandshakeConfig`
    admission/mismatch/auto-suspend checks, deterministic dual-root static
    `BlockProgram` + `GeneratedBankRunner` execution wired through
    `VideoConfig` -> `WindowMotionController` -> `PresentationGeometryControl`,
    and fail-closed Metal ProMotion display probe (`@ 120.00Hz` floating-point
    Hz parsing). Isolation runs the six configurations one at a time, retaining
    full field checkpoints for comparison in field order. This releases each
    software Vulkan device and its shader memory before the next one starts.
    The test build uses the CPU adapter's poll budget for worker completion.
    The qualification command keeps its 250 ms wait. Kept out of default builds.
  - `tools/motion-metal/`: standalone Rust workspace (`fn64-motion-metal`)
    providing authoritative Slice 1 threshold policy (`policy-json`),
    nearest-rank cadence/GPU/contention grading (`grade-cadence`), xctrace
    XML/JSON import (`import-xctrace`), offline RGBA8 fiducial/HUD/cut pixel
    analysis (`analyze-pixels`), and 11 negative-control mutation proofs
    (`self-test`).
  - `scripts/qualify-motion.py` and `scripts/test-qualify-motion.py`:
    synthetic-only orchestration driver, SHA-256 receipt pinning, independent
    raw-evidence recomputation verifier (`verify`), and tamper/negative-control
    unit tests.

### Diagnostic slot accounting

The planner keeps the first timestamp of each distinct scene. The renderer
refreshes endpoint and overlay data on repeated VI fields. The controller uses
the planner timestamps for the pair duration so a repeated scanout cannot
shorten a two- or three-field interval to one field.

The offscreen driver processes deadlines in `(field_start, next_field_start]`
before replacing the pair. A rounded host deadline within one nanosecond of
the guest endpoint samples that endpoint exactly. Later slots still hold.
The driver measures worker waits through retirement,
including work submitted one slot ahead, and carries the wait only for the
same slot key. Ordinary snaps have their own counter. The worker counts
`unretired_reuses` when it starts another job with retirement still outstanding.
The measured waits include host overhead and cached endpoint shortcuts.
They cannot establish visible cadence or replace correlated GPU timestamps.

The host probe requires an Aqua session and an online physical display with
a qualifying refresh rate. A four-field `SSH_CONNECTION` with two loopback
addresses and two zero ports is a local marker. Other values, including
ordinary loopback SSH logins, fail closed. Without the trace the diagnostic
still exits `3` even when the host and slot checks succeed.

## Authoritative Slice 1 Threshold Policy

| Metric | Automated Acceptance Rule |
|---|---|
| Discriminating translation midpoint (`α = 1/2`) | Exact `160 px` perspective midpoint (`≤ 1/64` native px vertex error; screen LERP `150 px` fails) |
| Rotating arm (`0° → 60°`, radius 1 at depth 4) | Preserved `40 px` projected radius (linear chord `34.641 px` fails) |
| Offline pixel fiducial / HUD / cut checks | Marker centroid `≤ 0.5 px`, consecutive displacement `≤ 1.0 px/axis`, zero stationary repeat/reversal on `≥ 2 px/slot` paths, exact protected HUD bytes, zero cut-corridor residuals |
| Simulation / save / netplay / static isolation | `≥ 600` fields per rate (`20, 30, 60, 25, 50 Hz`), zero guest diffs across 6 A/B lanes, byte-identical `GuestKernel` saves at fields `60, 300, 540` + `60` post-restore fields, identical netplay handshake + auto-suspend + sim-mismatch rejection, byte-identical dual-root static synthetic runner with `static_entry_count > 0` and `dynamic_fallback_count == 0` |
| Live 120 Hz Metal visible cadence (per run, 3 runs) | Nearest-rank `p50 ≤ 8.33 ms` (2dp), `p95 < 10.00 ms` (unrounded), `p99 < 12.00 ms`, `0` intervals `≥ 16.67 ms`, `≥ 99.9%` scheduled slots displayed |
| Live 120 Hz Metal GPU & locking (per run) | Aggregate GPU work `< 8.30 ms`, submission-to-retire `< 8.30 ms`, `0` `snatchable_lock` stalls, `0` blocking status waits, `0` timeouts, `0` unretired reuses, `0` budget overruns, `0` dropped trace events / swap-ID gaps / missing symbols |

## Negative-Control Mutation Proofs

`fn64-motion-metal self-test` (exercised by `scripts/test-qualify-motion.py`
and pinned in every `synthetic` receipt) proves all 11 deliberate defects are
caught:

1. `frozen_interior_frame`
2. `screen_space_lerp_midpoint`
3. `rotating_arm_chord_shrink`
4. `wrong_matrix_transpose`
5. `reused_old_z_occlusion_inversion`
6. `shifted_protected_hud_byte`
7. `one_frame_late_cut_corridor_residual`
8. `duplicate_display_timestamp`
9. `dropped_trace_row`
10. `fallback_only_draws`
11. `snatchable_lock_wait_fixture`

## Reproduction Commands

Set `OUT` to a fresh private directory outside the checkout:

```sh
python3 scripts/test-qualify-motion.py
python3 scripts/qualify-motion.py synthetic --slice 1 --rates 20,30,60,25,50 --out "$OUT/synthetic"
python3 scripts/qualify-motion.py isolation --slice 1 --fields 600 --out "$OUT/isolation"
python3 scripts/qualify-motion.py metal --slice 1 --scale 2 --samples 1 --hz 120 --runs 3 --out "$OUT/metal"
python3 scripts/qualify-motion.py verify --slice 1 --root "$OUT"
```

### Live 120 Hz ProMotion MacBook Pro Verification Procedure

On an Apple Silicon MacBook Pro on AC power with an active 120 Hz ProMotion
display (interactive Aqua GUI session, not SSH):

1. Confirm display refresh is set to ProMotion / 120 Hz in System Settings.
2. Run `synthetic`, `isolation`, and `metal` into a fresh private `$OUT`.
   `fn64 --qualify-motion metal` emits per-run `run-N/runtime-telemetry.json`
   and `run-N/gpu-intervals.json` alongside `events.jsonl` and `metrics.json`.
   Pass `--xctrace-dir <export_dir>` containing `run-1/`, `run-2/`, `run-3/`
   (each holding `display-surface-swap.xml`, `ca-client-presented-handler.xml`,
   `gpu-intervals.json`, `runtime-telemetry.json`, and `contention.xml`) plus
   `visual-flight.json` at the root of `<export_dir>`.
3. Run `python3 scripts/qualify-motion.py verify --slice 1 --root "$OUT"` and
   require exit `0` with `"passed": true` across all three sub-receipts.
