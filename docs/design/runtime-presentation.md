# Runtime, presentation, and interactive inspection

> Modular subsystem design extracted from [`docs/DESIGN.md`](../DESIGN.md) (§1).

### Interactive inspection

`fn64-inspect` accepts physical RDRAM snapshots up to the runtime's 8 MiB
device extent in either supported layout. A live host with appended MMIO
storage supplies its physical RDRAM slice. Each successful live callback
commits one frame of memory, display-list roots, symbols and traces together.
An error leaves the last successful frame available for capture and refinement.

A live step accepts up to 32 frames, which bounds staged RDRAM copies to
256 MiB per request at the maximum device extent. Replay bundles accept up
to 3600 recorded entries per step. Callbacks must stage retry-sensitive
effects in the supplied `LiveGuestState`. Changes to captured host counters
and external I/O survive a failed frame.

The stdio bridge admits up to 32 JSON-RPC items in a batch and 4 MiB of
encoded reply JSON, including MCP text and structured content. IDs may
occupy up to 4096 encoded bytes. An oversized ID receives `-32600` with a
null ID before dispatch. Each request reserves room for a correlated error.
Batch items execute in order.

A state-changing request reserves 2048 bytes for fixed acknowledgement
fields plus room for any echoed name before executing. Saving diff
candidates also requires the complete encoded result to fit before the set
is stored. A reply-budget refusal (`-32001`) leaves the requested mutation
unapplied. An admitted mutation that succeeds delivers its success reply.
The step acknowledgement contains `status.frame` and the optional snapshot
summary. Clients can read the full status through `fn64/session_status`.
A guest error during a multi-frame step reports the last committed frame.
Notifications execute without a reply.

MCP initialize, tool calls and resource reads take named parameter objects.
Initialization requires a string protocol version, a capabilities object
and a client name and version. NDJSON uses JSON whitespace (space, tab,
CR and LF). Length-framed messages accept one Content-Length header.

Hook scans walk each distinct physical display-list root once and report
the number of repeated or aliased inputs as `deduplicated_roots`. All roots
and recursive calls share the 16,384-command budget. The report admits
4096 entries across builders, callers, matrices, rectangles, clusters and
their member lists. Exceeding either limit fails the scan. An unresolved
`G_DL` call or branch fails traversal with the command address and target.

`G_SETTIMG` latches the texture source. The inspector, wgpu decoder and
render-join census use `fn64_render_ir::TmemLoadSpan` (#340). `G_LOADTILE`
truncates each 10.2 coordinate to integer texels. `G_LOADBLOCK` uses
integer S and T directly. Both compute `(high_s - low_s + 1) & 0xfff`.
A zero count, reversed tile T range or block count above 2048 moves no
data. These commands require no image, produce no texture entry and add
no census range. Other inverted S spans read forward from low S.

Each actual load requires its selected source bytes in the snapshot.
The inspector hashes each selected row in order, including repeated
bytes where rows overlap. For packed 4-bit images it hashes the bytes
containing the selected texels. A block contributes one contiguous span
from `t * image_width + s`. The census includes whole DMA words for block
and tile loads, so its ranges also cover padding outside the digest.
`G_LOADTLUT` hashes 1–1024 consecutive 16-bit entries starting at
`TL * image_width + SL` in integer texels. The reference renderer models
these spans independently in `crates/fn64-render-reference/src/gbi/tmem.rs`.

Watch diff selections accept each registered label once, up to the session's
watch limit (64 by default). Watch diffs and profile samples can cover up to
64 KiB of selected ranges per snapshot, counting overlapping ranges separately.
These bounds are defined in `crates/fn64-inspect/src/{lib,mcp,diff,session}.rs`.
The physical extent comes from `fn64_runtime::rdram::DEFAULT_RDRAM_SIZE`.

### Current runtime and presentation model

The runtime admits one runnable guest thread at a time. The windowed host
runs emulation and RDP execution on dedicated threads and presents on the
main thread.
Measurements live in the
[reference-title timing and performance closure plan](../plans/reference-title-TIMING-PERFORMANCE-CLOSURE.md).

- **Emulation thread.** The shell runs guest boot, the VI-deadline pump,
  and ABI teardown on `fn64-emu`, which owns the thread-local ABI state
  (`crates/fn64-shell/src/emulation_session.rs`). The AppKit/winit main
  thread owns the window, presenter, overlay, and input. The threads use
  a pad latch, a bounded command channel, and a latest-wins frame mailbox.
  Headless capture and `--input-probe` run emulation on the calling thread.
- **RDP worker and concurrent VI.** A persistent `fn64-rdp` worker
  executes RDP command lists
  (`crates/fn64-abi/src/task_dispatch/lifecycle.rs`). Backends implementing
  `ConcurrentViPresenter` can present committed VI fields during that work
  (`e4cb3a30`). Both `fn64-emu` and `fn64-rdp` request
  `QOS_CLASS_USER_INITIATED` on macOS.
- **Banded raster.** The exact CPU rasterizer splits eligible depth-free
  triangles spanning at least 16 rows and 8,192 covered-range pixels into
  eight-row bands. The calling thread shares the work with four
  `fn64-rdp-band-N` workers
  (`crates/fn64-render-wgpu/src/targets/raw_triangle/band_pool.rs`).
  `FN64_PARALLEL_RASTER=0` runs every draw inline as a same-binary control.
- **HD presentation.** At 2× and 4×, `TrianglePipelineRenderer` redraws
  what the RDP drew into a host-resolution image with configurable MSAA
  (`PresentationMsaa::X4` by default, or `PresentationMsaa::Off` for
  single-sample; `crates/fn64-render-wgpu/src/production/presentation_geometry.rs`).
  Each color target keeps the draws since its last scene began, and each Z
  image keeps its clear and depth writes, so depth-buffered, two-cycle,
  multi-packet and multi-target scenes all replay
  ([contract](../../crates/fn64-render-wgpu/README.md#host-resolution-replay)).
  A field the RDP drew nothing into stays at 1×.
  The exact CPU raster or opt-in compute raster still owns guest-visible
  writes. **Crisp HD** uses `PresentationComposeMode::Direct` to resample
  along the VI scanout. **Native Match** uses `NativeMean` to preserve
  each native pixel's mean color. The renderer still accepts
  `PresentationGeometryScale::X8` for offline replay (`56d42d09`).
  Playback primes with eight consecutive on-time fields. The post-VI
  generation advances once per retrace, including skipped joins. The shell
  requires adjacent ordinals and increasing ticks, so the interlaced
  comparator's alternating field durations preserve the one-field queue.
  A miss after 120 more on-time fields returns to that threshold. Shorter HD
  runs back off to 32, 64, then 128 fields to limit visible switching.
  A change to the renderer's raster revision, including a newly decoded
  texture override, returns the threshold to eight. The worker discards old
  rasters at this boundary, so a transition gap restarts the on-time count
  without increasing backoff. Matching completions retain their streak.
  The 4 Hz drawer reports the submitted scale and, during warm-up, the
  current count, threshold and last blocker. `FN64_GEOMETRY_TRACE` joins
  scanout registers, replay target, submission wait and playback selection
  by VI tick. A selection can still miss a window presentation.
- **Composable WGSL post-processing chain.** `PostProcessChain`
  (`crates/fn64-render-wgpu/src/post_process.rs`, driven by
  `crates/fn64-shell/src/zoom_fill.rs`) composes Presentation-only host
  stages downstream of guest RDRAM and VI scanout: optional VI de-blur
  (CPU VI filter/resampling bypass — which also skips dither restore, divot,
  and VI AA — on live `WgpuBackend` native 1× scanout when
  `PresentationGeometryControl` is attached, never applied on
  `ConcreteDiagnostic` delivery; clamped sRGB horizontal deconvolution in
  `post_vi_deblur.wgsl` on native 1× fields without CPU bypass so 2×/4×
  MSAA edges are never re-sharpened), luma-edge FXAA
  (`post_fxaa.wgsl`), analytic-box / Sharp / Smooth viewport resampling
  with optional integer scaling (`post_present.wgsl`), optional remaster
  lighting (`RemasterLightingMode::Off` by default, or `Subtle`: half-res
  separable 9-tap Gaussian soft highlight bloom above a 0.82 soft-knee
  threshold in `post_remaster_bloom.wgsl` plus luminance/edge-aware
  screen-space contact-shadow grounding strictly below highlight thresholds in
  `post_remaster_lighting.wgsl`, live-toggleable and skipped completely when
  `Off`), optional CRT scanlines / aperture-grille / Studio Monitor CRT
  phosphor preset (`post_crt.wgsl`), and SDR/HDR
  surface output transfer (scRGB linear, BT.2100 PQ, or extended sRGB,
  with linear-light offscreen sRGB UI composition in `post_hdr_overlay.wgsl`
  and 1.5× game highlight lift while UI white stays at SDR reference).
  `PresentationSpriteFilter` controls point-sampled 2D art in the HD
  raster (`Off`, `Smooth`, `EdgeSmooth`, and 2D-only texrect `Smart2d` via
  `presentation_smart_2d.wgsl`; shell default Edge Smooth; renderer default
  Off). None of these knobs affect guest memory or `SimulationStateDigest`.
- **HD texture replacement & async texture dumper.** `texture_pack`
  (`crates/fn64-render-wgpu/src/texture_pack/`) decodes committed TMEM tiles
  through `tmem::PreparedTexelReader` into canonical RGBA8888 images and hashes
  them with a domain-tagged 128-bit SHA-256 prefix (`TextureHash`); a matching
  `decode_rdram_texture` helper is provided for authoring and parity checks (not
  invoked on a live offline RDRAM scan path). Presentation-only overrides are
  indexed from `<data_dir>/fn64/textures/<rom_sha>/<hash>.{ktx2,png}` (`.ktx2`
  takes precedence over `.png`; clean-room PNG with auto-generated 2×2 mipmaps
  and Khronos KTX2 v2.0 decoders with strict dimension/CRC/size limits), loaded
  and decoded asynchronously off the presentation thread on
  `fn64-texture-loader` (rendering the native tile until ready), and bound
  exclusively through `@group(1)` on `PresentationPipelines`
  (`presentation_triangle_fragment_wgsl` + `HdTextureGpuCache`), leaving the
  frozen exact single-sample and compute guest-RDRAM pipelines structurally
  unable to sample HD overrides. Override replacement currently applies only to
  `CycleType::OneCycle` draws admitted to `PresentationPipelines`
  (`CycleType::Copy` and `CycleType::TwoCycle` draws render natively, while
  Copy-cycle textures are still dumped via the native dump path).
  `AsyncTextureDumper` runs off the render thread on a dedicated
  `fn64-texture-dumper` worker behind a bounded non-blocking channel,
  deduplicating in memory and on disk and writing atomically to
  `<data_dir>/fn64/textures/<rom_sha>/dumps/<hash>.png` (complete per-draw
  coverage in 1× native mode; best-effort during `resolve_for_draw` when
  2×/4×/8× presentation geometry is active, skipping superseded pending frames
  and reused cached rasters). Toggle dumping in the Couch Drawer's Visuals
  & Mods tab, the opt-in Debug tab (`UiCommand::ToggleTextureDump`) or with
  `--dump-textures`. The Couch Drawer's Local Textures section manages one
  active local directory of fn64-keyed `.png`/`.ktx2` overrides (archive
  extraction for `.zip`/`.htc`/`.hts`/`.nrm` is out of scope and reported
  explicitly): players can drag-and-drop or choose a local folder, reset to the
  default per-ROM profile folder, open or copy the active path, toggle
  overrides cleanly without altering guest RDRAM/TMEM bytes, and monitor live
  dump progress (dumped tile count, skipped existing count, error count, and
  active `dumps/` path). Re-indexing, boot validation, and folder selection run
  off the boot, window, and emulation threads via
  `PresentationGeometryControl::stage_texture_pack_dir` and
  `commit_staged_texture_pack` (`crates/fn64-render-wgpu/src/texture_pack/staging.rs`):
  startup `configure` skips scanning when overrides start disabled and never
  decodes PNG/KTX2 payloads on the boot thread (spawning a background
  `fn64-texture-boot-stage` pass that enforces the same blocking-error policy as
  reload); staging validates keys, file sizes, PNG/KTX2 headers/payloads/dimensions,
  symlink containment, and `.ktx2`-over-`.png` conflicts before an atomic
  generation swap, preserving the previous working generation intact if staging
  fails, hits a blocking integrity/safety error, or is canceled. Reload is
  available as soon as the opener starts, even if the file manager stays open.
  The preview displays matched keys, format conflicts, and per-file invalid
  reasons; GPU decoding and drawing happen later, and replacement needs an
  enhanced wgpu field.
  **Evidence-backed M3 texture import & read-only `.nrm` inspection**
  ([`docs/TEXTURE-IMPORT.md`](../TEXTURE-IMPORT.md)) builds on F1 without altering
  guest state: opt-in dumping records a bounded session-local observation
  multimap (`crates/fn64-render-wgpu/src/texture_pack/observations.rs`, capped
  at 16,384 entries / 8 MiB metadata, with overflow/loss invalidating automatic
  matching) joining original TMEM tiles before substitution via the admitted
  MIT RT64 v5 direct, split-bank and indexed layouts (`rt64_v5.rs`, using
  locked `xxhash-rust` `xxh3`). Automatic matching requires agreement on
  decoded dimensions and validity of all hashed TMEM bytes. Raw-TMEM uploads
  and GPL `texture_hasher` remain excluded. The shell importer
  (`crates/fn64-shell/src/game/window/textures/import/`) parses RT64 v3/v5
  `rt64.json`, narrow Rice PNG suffixes, explicit manual dump pairings, and
  user-selected `.nrm` archives through `fn64-rom-intake`'s bounded single-disk
  ZIP reader (`crates/fn64-rom-intake/src/archive/inspection.rs`, zero
  extraction, mixed/code `.nrm` archives strictly inspection-only). Confirmed
  proven/manual rows re-verify pinned digests, re-encode fresh `<K>.png` assets
  into `<textures-root>/<D>/imports/<tree-hash>/` (`fn64.pack.tree.v1`),
  restage with per-file SHA-256 verification on lazy override reads, and commit
  atomically through `commit_staged_texture_pack_if_generation`.
- **Drawer visual presets.** `crates/fn64-shell/src/video_config/presets.rs`
  composes existing presentation settings. Original selects 1×, 4:3 with
  Fill off, raw overscan and sharp sampling without smoothing, FXAA, MSAA,
  VI deblur, integer scaling, HDR or CRT. CRT adds the Studio Monitor CRT
  aperture-grille phosphor preset and Gaussian scanlines to that baseline.
  Crisp HD requests 2x Direct with Edge Smooth and 4x MSAA (without redundant
  FXAA). The drawer explains when 2x requires switching to wgpu.
  Resolution belongs to the current game. Other preset preferences are shared.
  Restore returns to the settings from before the first preset in a sequence
  during this session. Session overrides retain precedence and profiled
  cameras keep their simulation settings. Fill stretches the current image.
  The motion label uses `FrameRateCompatibility` independently of present FPS.
- **Per-title scene hooks and custom audio packs.** `crates/fn64-ui/src/scene_hooks.rs`
  and `crates/fn64-shell/src/title.rs` define optional typed hooks on
  `TitlePlugin` for draw distance (`DrawDistanceHook`), LOD switch thresholds
  (`LodHook`), fog start/end planes (`FogHook`, validated in public libultra
  `gSPFogPosition` `0 <= start < end <= 1000` units), and custom soundtrack
  selection (`AudioPackHook`, receiving a read-only `&[u8]` RDRAM slice).
  Each scene hook declares `SceneHookScope::{GuestSimulation, PresentationUniform}`.
  `validate_plugin_hooks` cross-checks that a plugin's `settings()` table
  includes matching `SettingDecl` scopes and kinds for every exposed hook
  (honest `GuestSimulation` vs `PresentationUniform` classification remains
  audited by the determinism gate). `crates/fn64-audio/src/audio_pack/` indexes
  `<data_dir>/fn64/audio/<rom_sha>/<track_id>.{flac,wav,ogg}` (`FLAC > WAV >
  OGG` precedence plus optional `pack.json` manifest `fn64.audio-pack.v1`),
  decodes via permissive pure-Rust codecs (`claxon` FLAC, `lewton` Ogg Vorbis,
  clean-room WAV) under a 20-minute source duration cap and a 57,600,000-frame
  post-resample cap (20 minutes at 48 kHz, scaling proportionally to 10 minutes
  at 96 kHz or 5 minutes at 192 kHz), and
  resamples via 4-tap Catmull-Rom to the live host stream rate on
  `fn64-audio-pack-loader`. `AudioPresentationControls` mixes active tracks
  with separate Music and Game-audio/SFX balance, crossfading on track switch
  and fading out on stop or host sample-rate change; retired buffers return via
  a bounded 16-slot lock-free reclaim queue drained on shell pump and UI ticks
  so the realtime cpal callback avoids deallocation under normal operation.
  `Shell::pump` polls `AudioPackDriver` against read-only RDRAM each tick and
  reloads tracks if device recovery changes the host sample rate.
  `LinkedTitlePlugin` defaults all four hooks to `None` until individual title
  profiles opt in (no renderer Presentation fog-uniform pass is wired yet).
- **60 / 120 Hz transform interpolation (`FrameRateTarget`).**
  `crates/fn64-render-wgpu/src/interpolation/` exposes Presentation-only
  `FrameRateTarget::{Native, Hz30, Hz60, Hz120}`, an exact integer-rational
  `SubframeScheduler` (drift-free across 20/25/30/50/60 Hz guest cadences),
  TRS + shortest-arc quaternion SLERP math over `fn64_render_ir::{Vec3, Vec4, Mat4}`
  (preserving mirrored negative-scale animations and snapping on camera cuts,
  projection-mode switches, teleports, or reflection parity flips, including
  column-3 jump checks on non-TRS fallback matrices), HUD transform
  interpolation with shortest-arc 2D rotation wrapping and spin-jump snapping,
  8-byte-aligned public libultra S15.16 `Mtx` readers, presentation-only
  `TriangleFixture` HUD-pivot/screen-offset helpers, and automatic
  `FrameRateCompatibility` telemetry (`Supported`, `LimitedToNativeMotion`,
  `Warning`) derived purely from runtime VI swap cadence and observed HLE 3D /
  HLE 2D / LLE graphics tasks (zero per-game hardcoding). Per-title
  `TransformInterpolationHook` implementations (exposed optionally on
  `TitlePlugin::interpolation_hook`) receive only a read-only `&[u8]` RDRAM
  slice, preventing guest memory mutation by construction.
  `PresentationInterpolationControl` is the single owner of `FrameRateTarget`,
  automatic `FrameRateCompatibilityTracker`, and hook state inside
  `PresentationGeometryControl` (updating it resets interpolation history
  buffers cleanly without invalidating cached presentation rasters or affecting
  guest VI cadence, audio, or `SimulationStateDigest`). `fn64-ui` declares
  `FRAME_RATE_TARGET_SETTING` (`SettingScope::Presentation`, `requires_restart: false`)
  and exposes the live `Native` / `30 Hz` / `60 Hz` / `120 Hz` selector plus
  automatic compatibility status in both the Video settings tab and F3 HUD.
  `fn64-shell` persists `--frame-rate` and `[video] frame-rate` /
  `[game.<sha256>] frame-rate`, decouples host display presentation cadence
  (`Native` / `33.33 ms` / `16.67 ms` / `8.33 ms`) from `EmulatedWallClock` /
  `VI_RETRACE` via drift-free `HostDisplayPacer` in `WindowApp`, and supports
  live mid-gameplay switching via UI or unbound `F6` without restarting the
  process or mutating guest VI / `fn64-audio` timing.
  **Tier 4 Slice 1E+1F guarded 3D motion & qualification:** explicit opt-in
  `MotionInterpolation::{Off, Guarded3d}` (`SettingScope::Presentation`,
  default `Off`; `--motion-interpolation`, `[video] motion-interpolation`,
  `[game.<sha256>] motion-interpolation`, and `"Smooth 3D motion"` in both F1
  Video and Couch Drawer `Visuals & Mods` with `17–50 ms` visual latency
  disclosure and truthful inactive reason). Selecting `120 Hz` alone never
  enables guarded 3D motion. `WindowMotionController`
  (`crates/fn64-shell/src/game/window/motion.rs`) drives pending-free 120 Hz
  deadline wakes against unified `worker::Shared` `SceneEpoch` and
  worker-cached 2× Direct endpoints, presents resident interpolated textures
  without synthesizing guest `FramePayload`s or `PreparedRecord`s, suspends
  immediately on pause/drawer/occlusion/netplay/fast-forward/pressure, and
  only reports `SubframeInterpolationState::Active` after a real interior
  (`0 < alpha < 1`) subframe submits. Automated synthetic, `>= 600`-field
  isolation, negative-control mutation, and fail-closed Metal qualification
  live behind the `motion-qualification` feature (`docs/MOTION-QUALIFICATION.md`,
  `scripts/qualify-motion.py`, `tools/motion-metal/`). Current nonclaims:
  Slice 1 admits unclipped flat-shaded opaque `F3DEX2` HLE geometry at 2×
  Direct / MSAA Off only; live 120 Hz ProMotion Metal cadence qualification
  requires a visible 120 Hz Apple Silicon MacBook Pro display and fails closed
  as `unqualified` on headless or 60 Hz hosts.
- **Live N64 controller input visualizer & read-only RDRAM watchers (`fn64-ui` / `fn64-shell`).**
  `crates/fn64-ui/src/input_visualizer.rs` draws a non-interactive schematic of
  the active N64 controller (L/R bumpers, Z trigger, D-pad, octagonal-gate
  analog stick sharing `N64_OCTAGON_DIAGONAL_RATIO = 0.85` with `gamepad.rs`,
  Start, A/B, C-cluster, and rumble indicator), automatically scaling down to
  fit small viewports and hiding while the Settings modal is open. `fn64-shell`
  persists `--input-overlay true|false` / `[video] input-overlay` and samples
  guest-consumed controller state on `fn64-emu` (`last_committed_controller_poll`
  for netplay/authoritative sources, `controller_replay::last_read` for routes,
  or `last_pushed_pads` for local play) mapped to the local port (`P1`–`P4`) and
  its matching `rumble_active` bit. Because the visualizer renders through the
  egui pass, enabling it disables the plain-blit present cache and excludes
  frames from `game_surface` census accounting (matching the F3 HUD).
  `crates/fn64-shell/src/rich_presence.rs` provides declarative read-only RDRAM
  watchers (`Direct` and bounded `PointerChain` addresses across scalar,
  `BitFlag`, `Bytes`, and `AsciiZ` types), `RichPresenceHook` (formatting
  Discord IPC `SET_ACTIVITY` JSON payloads), `AchievementHook` (edge-triggered
  unlocks validated upfront against watch types, bit widths, and non-empty
  combinator groups), and `RdramWatcherDriver` (polled on `&self.rdram` in
  `Shell::pump` with `reset_history()` on swap-count regression, exposed
  optionally on `TitlePlugin::rich_presence_hook` and `TitlePlugin::achievement_hook`).
  Current nonclaims: `LinkedTitlePlugin` defaults both watcher hooks to `None`,
  live Discord IPC socket transport is not wired yet, `Shell::pump` polls once
  per pump after `emu_pump` when `vi_swap_count()` advances (coalescing
  multi-swap pumps), and automated determinism verification currently runs
  against synthetic C-ABI guests rather than a live linked retail window.
- **In-process session teardown and reset (`fn64-abi` / `fn64-runtime`).**
  `fn64_abi::teardown_and_reset_session` (`crates/fn64-abi/src/host.rs`) and
  `fn64_runtime::Executor::teardown_and_reset`
  (`crates/fn64-runtime/src/executor/mod.rs`) allow a host process to boot
  Title A, tear down cleanly, and boot Title B on the same OS thread or across
  sequential `fn64-emu` threads without exiting the process. Unlike terminal
  `prepare_process_exit` (which permanently seals the executor and forgets
  suspended coroutine stacks until OS process exit), in-process teardown
  disarms and clears the `recomp-rs` write barrier, clears `THREAD_CONTEXTS`
  and active coroutine pointers, reclaims suspended `corosensei` 8 MiB stacks
  via `Coroutine::force_reset` without unwinding across non-unwind
  `extern "C"` frames (before dropping backends so a re-raised worker panic
  cannot leave suspended coroutines behind to abort on thread exit), stops and
  drops the audio stream, abandons pending render continuations, joins and
  terminates the persistent `fn64-rdp` worker while RDRAM is still live,
  replaces `Executor` and `HostState` with fresh defaults, and resets all
  session-scoped `fn64-abi`, `fn64-runtime::unsupported`, and
  `fn64-cpu-runtime` thread-local slots. Stale `AuthoritativeControllerInput`,
  `ControllerReadOverride`, and `HostExecutionPhaseGuard` guards carry a
  per-thread session epoch so dropping a prior session's guard cannot panic or
  disturb the next session. Current nonclaims: (1) `Coroutine::force_reset`
  reclaims native coroutine stacks without running stack-frame destructors —
  C-lane closures capture only `Copy` state (zero heap retention), whereas
  suspended `recomp-rs` block/catalog coroutines retain `Rc`-owned
  live-program handles (`CanonicalLiveBlockProgramV1`, `BlockProgram`,
  `BootContext`) on skipped frames until a follow-up shifts those frames to
  borrow from TLS per step; (2) `fn64_cpu_runtime::rom_image::NORMALIZED_ROM_IMAGE`
  remains a process-wide `OnceLock<Vec<u8>>` (switching between distinct
  `.z64` ROMs under `--features recomp-rs` shard recovery stays open);
  (3) process-wide `atexit` diagnostic
  counters (`render_join_census`, `dpc_copy_census`, `session_phase_census`,
  `mprotect_census`), `write_barrier::POISONED` (latched fail-closed if
  an unaccounted fault ever poisoned the process-wide signal handler), and
  `fn64_cpu_runtime`'s optional `diagnostic-targeted-checkpoint` TLS remain
  process-scoped; and (4) process-wide OS/renderer pools outside
  `fn64-abi`/`fn64-runtime` (such as macOS Metal/GCD workqueues once a GPU
  device is created or `fn64-render-wgpu`'s lazy `band_pool`) stay
  process-scoped.

**Executable write tracking.** The ABI keeps each thread's registered
physical ranges in publication order. A separate index sorts starts and
records the largest end through each start. For a write `[a, b)`, the
prefix starting before `b` overlaps the write exactly when its largest end
exceeds `a`. The journal still receives every pending write, renderer
notifications still include writes outside code, and only the boundary
decision consults residency. See
[the range index](../../crates/fn64-abi/src/recompiled/ranges.rs) and
[the write observers](../../crates/fn64-abi/src/recompiled/snapshots.rs).

The [write barrier](../../crates/fn64-abi/src/write_barrier.rs) reuses a
validated binding when the allocation base, length and shared immutable
layout all match. Otherwise it checks the new binding in full. A dirty
scan searches the canonical disjoint watch list between the lowest dirty
start and highest dirty end, then clips against the individual spans.
A request for a full scan still checks every watched range.

Windows x64 uses [VirtualAlloc](https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-virtualalloc)
with `MEM_WRITE_WATCH`. A single reader owns the reset for that mapping.
[GetWriteWatch](https://learn.microsoft.com/windows/win32/api/memoryapi/nf-memoryapi-getwritewatch)
collects and resets in one call. Its buffer covers every host page, including
unwatched pages. The guard sorts the result and clips to watched bytes before
the usual baseline comparison. A failed reset, failed query, unexpected page
size or malformed address list disables that binding. Heap storage and
`FN64_MPROTECT_BARRIER=0` also use the full scan. Dirty bits never advance
a `CodePageStamp` or enter a journal. The declared-write epochs and external
writer invalidations below remain independent of this optimization.

**Multi-title library orchestration (Stage 8b).** Following the
[Stage 8 plan](../plans/FN64-PLATFORM-UI-EXTENSIONS-PLAN.md), `fn64-app` pairs
each title with its launch handle in `TitleRegistry`. `LaunchPlan` selects
the runtime-ROM lane for zero titles, direct launch for one, or the library for two or
more. The desktop shell currently builds the registry from zero or one
linked manifest. It rejects a library launch until #439 adds the multi-title
build, desktop window, in-game trigger and production switching loop.

The desktop game shelf lives in `fn64_ui::couch`. The separate linked-title
library window and its UI exports have been removed. The switch test in
`crates/fn64-shell/src/library.rs` drives `AppFlow` directly and uses each
boot index to select a plugin. It
calls `open_library` to simulate leaving Title A, then waits for Title B's
pump to signal its own exit before joining. Each guest-free session verifies
its manifest ID, mutates ABI host state and checks that the Stage 8a reset
restores the initial host snapshot. The test compares both starting snapshots
and, on macOS and Linux, checks that the process thread count returns to
baseline after each join. Guest teardown and second-boot digest checks live
in the Stage 8a `session_teardown` suite.

Run `cargo test -p fn64-app` and `cargo clippy -p fn64-app --all-targets -- -D warnings`
alongside the shelf UI and shell checks. The app tests cover invalid
registry entries and illegal transitions that the shell switch never takes.
