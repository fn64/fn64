# fn64

**A Rust foundation for Nintendo 64 recompilation projects and native ports.**

fn64 connects ROM discovery, typed-Rust code generation, the N64Recomp ABI, a
libultra runtime, rendering seams, and executable evidence in one clean-room,
permissively licensed stack.

[Explore fn64](https://fn64.github.io/) ·
[Read the design](docs/DESIGN.md) ·
[See the roadmap](docs/ROADMAP.md) ·
[Contribute](AGENTS.md)

> [!IMPORTANT]
> fn64 is pre-alpha. Ocarina of Time boots through native recompiled code with
> RT64 rendering, audio-ucode execution, and input, but fn64 is not ready to
> ship a finished port. Open fidelity and release gates are tracked in public.

## Who fn64 is for

fn64 is for developers building N64 native ports who want to spend less time
rebuilding the infrastructure around a game:

- **Already using N64Recomp?** Link generated code against a strongly typed
  implementation of its ABI, backed by a Rust libultra runtime and device
  model.
- **Starting from a ROM?** Use evidence-carrying analysis to recover functions
  and sections even when a finished decompilation does not exist.
- **Trying to trust the result?** Keep ABI tests, instruction oracles,
  deterministic backends, and named release gates beside the code they grade.

fn64 does not contain game assets, ROM bytes, or recompiled-game output. Users
provide and recompile their own game content locally.

## What fn64 provides

```text
local ROM ──▶ discover ──▶ typed Rust runners ──▶ fn64 ABI + runtime
                                                        │
                                                        ▼
                                      reference or RT64 rendering ──▶ native app
```

The reusable stack covers function and section discovery, typed static
recompilation, scheduler and libultra services, DMA and overlays, input, save,
audio and RSP task dispatch, renderer integration, and certification. The core
stays game-agnostic.

## Why fn64

| | The promise | What that means here |
|---|---|---|
| **Future** | A reusable Rust foundation | Discovery, typed codegen, execution, the libultra runtime, rendering seams, and certification are designed to outlast any single port. |
| **Faithful** | Evidence over optimism | ABI smoke tests link a real C caller, instruction oracles compare emitted code, unsupported behavior traps loudly, and every known gap stays named. |
| **Friendly** | A project people can join | Humans and agentic contributors share one explicit contract; load-bearing docs preserve context; project code is MIT OR Apache-2.0. |
| **Fast** | Native execution with measurable headroom | Static recompilation produces native host code. Rust adds predictable memory behavior and zero-cost abstractions; performance claims require measurements. |

### ROM discovery without pretending every ROM is solved

`fn64-discover` recovers function and section metadata directly from a locally
supplied ROM. Structural analysis, load-image recovery, provenance-recorded
signatures, and owner-proof rules map executable code without guessing across
ambiguous boundaries.

Discovery fails honestly. Every unresolved bank keeps a named blocker, every
corpus run retains its misses, and grading against games with public answer
keys uses a strict `wrong == 0` posture. The cold, config-free CPU-recompile
gate reaches zero unsupported destinations on all five tested AKI titles,
including a first-run Japanese title with no decomp, answer key, or per-game
configuration. This is a promising result, not a universal-discovery claim;
the remaining cold-start frontier is documented in
[`docs/DISCOVER-PLAN.md`](docs/DISCOVER-PLAN.md).

### Rust is the mechanism, not the pitch

The goal is not to translate C syntax into Rust syntax. The goal is to encode
the invariants a runtime depends on: one runnable guest thread, typed RDRAM and
MMIO addresses, explicit queue ownership, deterministic device state, and
one-way crate dependencies. Where an invariant can be a type, it is. Where a
feature is missing, the runtime traps with the symbol and call context instead
of silently continuing with corrupted state.

Foreign code is bounded instead of scattered. `fn64-render-wgpu` is the
production renderer — an exact CPU rasterizer as the oracle and fallback,
plus an exact compute-raster path for admitted program keys, both writing
guest RDRAM — and it can be tested without a window or C++ toolchain.
`fn64-render-rt64` is the parity oracle, quarantined behind one explicit
crate and unsafe-code boundary; its nightly CI gate is being brought up on
Lavapipe (`docs/rt64/RT64-PARITY.md` §7.1).

## Start here

- Port builders: read the [architecture and migration plan](docs/DESIGN.md).
- Discovery contributors: inspect the [current discovery frontier](docs/DISCOVER-PLAN.md).
- Runtime contributors: start with the [ABI completeness ledger](docs/COMPLETENESS.md).
- Humans and agents: follow the same [operating contract](AGENTS.md).

## Architecture

One workspace, separate crates, each publishable alone:

| Crate | Role |
|---|---|
| `fn64-runtime` | Core: scheduler, OS message queues, timers, PI/SI/VI/AI plumbing, deterministic multiplayer-input broker, rdram model, overlays |
| `fn64-abi` | The `extern "C"` surface recompiled code links against |
| `fn64-boot-harness` | Shared generated-section bridge, registration callback, and RDRAM allocation for boot hosts |
| `fn64-release-harness` | Release-gate, certification, private-series, and generated-runner build machinery layered over `fn64-boot-harness` |
| `fn64-title` | Lightweight per-title manifest, accepted-ROM identity, and controller-input schedule types; `fn64-runtime` is its only workspace dependency |
| `fn64-rom-intake` | Clean-room ROM normalization (`.z64`/`.v64`/`.n64`), bounded archive extraction (`.zip`/`.gz`), Shift-JIS + NFKC header decoding, and canonical ROM cache |
| `fn64-app` | Platform-agnostic multi-title app core: title registry, standalone-vs-library launch policy, and the gamepad-navigable AppFlow switch state machine |
| `fn64-ui` | Host-neutral in-game settings overlay, HUD, and typed `UiSnapshot`/`UiCommand` UI state machine (`egui` 0.36) |
| `fn64-session` | Boots any recognized ROM at runtime, with no linked title, through the dynamic-mapped lane |
| `fn64-extension-host` | Optional pure-Rust capability-scoped, fuel-metered WebAssembly extension validator and deterministic interpreter (`fn64_v1` ABI; zero dependencies in default shell builds) |
| `fn64-shell` | The executable: window, input, audio out, ROM intake, and guest emulation on a dedicated `fn64-emu` thread |
| `fn64-render-ir` | GPU/runtime-independent render semantics: bounded command streams, resource effects, replay records, and move-only completion ownership |
| `fn64-render-conformance` | Rust-decoded replay fixtures, verifier-private authority evaluation, and the fail-closed RT64/Rust parity denominator |
| `fn64-render` | Backend-neutral render seam, content-addressed ordered microcode admission, and raw-DPC completion inspection |
| `fn64-render-reference` | Deterministic pure-Rust `ReferenceBackend`, geometry/object decoders, software rasterizer, and VI reference path |
| `fn64-render-rt64` | FFI bridge to [RT64](https://github.com/rt64/rt64) (MIT, C++); the parity oracle, quarantining all C++ interop; the nightly CI gate is being brought up on Lavapipe (38/39 cases execute; see `docs/rt64/RT64-PARITY.md` §7.1) |
| `fn64-render-wgpu` | The production renderer: exact CPU raster for guest RDRAM, opt-in exact compute raster for admitted program keys, and a host-GPU triangle pipeline for 2× and 4× presentation |
| `fn64-rt64-characterization` | The inert RT64 literal-port portfolio: parity evidence only. It depends on `fn64-render-wgpu` and nothing depends on it, so no port here can reach a rendered frame; excluded from workspace `default-members` (included via `--workspace` or `-p fn64-rt64-characterization`) |
| `fn64-certification` | Executable cross-backend and native RT64 behavioral evidence gates |
| `fn64-cpu-runtime` | Linked typed execution runtime for generated VR4300 Rust runners |
| `fn64-cpu-runtime-codegen` | Build-side typed-Rust emitter and whole-ROM driver; absent from generated runners' runtime dependency graph |
| `fn64-recomp` | N64Recomp adapter used by the comparison lane |
| `fn64-audio` | RSP audio ucode execution |
| `fn64-diff` | The first-divergence comparator (pure; no I/O) |
| `fn64-timing-trace` | Producer-neutral typed device-timing JSONL and `DeviceFabric` capture adapter |
| `fn64-diag` | Opt-in diagnostic census shared by probes: one arm gate, one JSON record. Timing rates (`docs/TIMING-FIDELITY.md`) and keyed unmodeled-path counters (`docs/UNMODELED-CENSUS.md`) |
| `fn64-discover-core` | ROM discovery library: symbol/section metadata without a decomp |
| `fn64-discover` | ROM discovery CLI (`fn64-discover` binary); re-exports `fn64-discover-core` |
| `fn64-inspect` | Agent-accessible headless CLI, library, and MCP/JSON-RPC bridge (`serve`) for display-list/TMEM dumps, interactive RDRAM diffing (`rdram-watch`, `rdram-diff`), call census (`call-census`), and hook/profile discovery (`scan-hooks`) |
| `fn64-net` | Netplay session identity (semantic build fingerprint v2), all-peer admission, four-seat online rooms with text chat, and the `fn64-net-bridge` loopback bridge between two-party game runners |
| `fn64-relay-local` | Self-hostable/CI Rust WebSocket relay mirroring `infra/fn64-relay`, unified WS/Direct LAN lockstep transport, session coordinator, and fault-injecting test proxy |

`fn64-recomp` was once "planned, once the runtime earns it" — it exists and
boots OoT. See `docs/DESIGN.md` §1.1 for the two lanes it introduces.

## Play WM2000 in a window, on the all-Rust stack

```sh
./scripts/play-wm2000.sh
```

That builds and launches the interactive shell on fn64's own recompiler
(`fn64-cpu-runtime`) driving fn64's own renderer (`fn64-render-wgpu`) — no
N64Recomp C bodies, no RT64 C++ adapter, and **no `--features rt64`.**
Guest execution, audio production, RDRAM publication, and device/VI ordering
run on the dedicated `fn64-emu` thread. The main thread owns the window,
presenter, settings overlay, and input. RDP command lists execute on a
persistent `fn64-rdp` worker while the committed VI field remains available
for presentation. Four `fn64-rdp-band-N` workers help rasterize large
depth-free triangles.

Keyboard and hot-plugged gamepads work out of the box. **F1** opens the
floating Quick Drawer (save states, display & latency, controllers, textures,
online room, and full **Settings** including gamepad rebinding). **F2** saves the game viewport at its displayed
pixel size, camera aspect, and filter. The screenshot includes the game's
HUD and excludes the settings overlay, shell HUD, and surrounding black
bars. **F3** toggles the stack/FPS HUD (a build with no
linked game always starts with it off unless `--hud` is given). With that HUD visible on the supported
NWXE cartridge using wgpu, **F4** cycles Native, 2×, and 4× when F4 is
unbound in the game keymap. **F5** saves the game's state to the active slot
and **F9** loads it; the Couch Drawer (**Tab**) picks one of four slots. Loading
also replaces the cartridge save, after copying the current file to
`.pre-load.bak`. Builds with a linked game and netplay have no save states.
**F6** cycles the host frame rate. **F11** toggles fullscreen and **Esc** exits.
In full Settings, **F1**/**F2**/**F3** select Input/Video/Audio, and **Esc**
cancels a key capture or closes the drawer/settings. `--frame-dump` archives raw VI
samples for renderer comparisons.

Run `./scripts/play-wm2000.sh --settings` to open the Video tab before
the first game field. Choose **Play** to start. During play, press **F1** and
choose **Display & Latency** (or **Settings** → **Video**) to change the same settings. **Display filter** controls how
the GPU scales the final game image to the window. **Sharp** preserves pixel
edges and **Smooth** blends adjacent pixels when the image is enlarged. When
the image is larger than the window, both filters average every source pixel
that a window pixel covers. The selection is saved for the
next launch. **3D resolution** controls how densely the GPU draws supported
geometry. **Native**, **2×**, and **4×** are offered for every ROM under the
wgpu renderer and saved per ROM. Menus and fields that cannot be reconstructed
use the game's own VI image, so some ROMs show no change. A single launch accepts
`--render-scale 1x|2x|4x`. The same values work for `render-scale` under
`[video]` in `fn64.toml`. A saved `8x` setting loads as 4×.
**Upscale style** chooses how that image is shown.
**Crisp HD** (the default) shows the GPU image directly. **Native Match** keeps
each original pixel's average color, at 2× and 4× only. A single launch accepts
`--upscale-style crisp-hd|native-match`, or `upscale-style` under `[video]`.
**2D HUD filter** changes how the game's pixel-art HUD and sprites look at
2× and 4×. **Edge Smooth** (the default) rounds stair-step diagonals while
straight strokes stay sharp, **Smart 2D** applies edge-aware pixel-art
upscaling (45° and 2:1 directional AA with sharp 90° corners and exact tile-edge
clamping) strictly to 2D texture-rectangle HUD, fonts, and sprites while leaving
3D perspective geometry untouched, **Smooth** blends neighboring pixels, and
**Off** keeps the console's square pixels. **MSAA** controls 4× hardware multisampling for 2× and 4× 3D geometry
(**4×** by default, or **Off** for single-sample).
**Anti-aliasing** defaults to **FXAA**, which softens jagged edges across the
whole image before it is scaled to the window (**Off** disables it).
**VI de-blur** produces a sharper native 1× picture: on wgpu titles with
presentation geometry control (such as NWXE), it bypasses the N64 VI horizontal
blur, dither restore, divot, and VI edge anti-aliasing (so raw 16-bit dither
can be visible); on other native 1× fields it sharpens blurred horizontal
transitions in a post-pass. Enhanced 2× and 4× fields keep their MSAA edges
untouched. **CRT shader** adds optional **Scanlines** anchored to the game's
vertical line grid, **Aperture Grille** (vertical RGB phosphor mask at display
pixel resolution), or **Studio Monitor CRT** (calibrated 2.4→2.2 CRT gamma,
luminance-modulated Gaussian scanlines, HiDPI integer-aligned aperture-grille
triads, and subtle bright-only phosphor halation; also selected by the drawer's
**CRT** preset). **Integer scaling** locks the viewport height
to the largest whole-number multiple of the source field height that fits the
window, falling back to the normal aspect fit when 1× does not fit.
**HDR output** (**Auto** or **Off**) uses an HDR display surface when supported
(lifting bright game highlights up to 1.5× while keeping the settings UI at
standard brightness) and falls back to SDR otherwise. **Remaster lighting**
(**Off** by default, or **Subtle**) adds optional presentation-only subtle
screen-space contact-shadow depth grounding below highlight thresholds and soft
highlight bloom (`> 0.82` luminance threshold with smooth knee), live-toggleable
at runtime with no passes and no intermediate textures when **Off**
(bit-identical to baseline). All of these are presentation-only and never alter
guest memory or simulation state.
A single launch accepts `--sprite-filter off|smooth|edge-smooth|smart-2d`
(`smart-2d` / `smart2d` applies edge-aware pixel-art upscaling strictly to 2D
texture-rectangle HUD, fonts, and sprites at 2×/4× while leaving 3D perspective
geometry untouched),
`--anisotropic-filtering off|4x|8x|16x`,
`--texture-filter authentic|nearest|bilinear`, `--color-32bit off|auto|on`,
`--geometry-precision standard|high-precision`, `--msaa off|4x`,
`--anti-aliasing off|fxaa`, `--vi-deblur true|false`,
`--crt off|scanlines|aperture-grille|studio-monitor`, `--integer-scale true|false`,
`--hdr off|auto`, and `--remaster-lighting off|subtle`, or the matching keys
under `[video]` in `fn64.toml`.
`--widescreen-mode classic|16:9|21:9` (or `[video] widescreen-mode = "classic" | "16:9" | "21:9"` in `fn64.toml`, also live-switchable from the Visuals drawer's **Aspect** control) enables presentation-only True Widescreen 3D on the HLE host HD path without modifying guest RDRAM, CPU/RSP state, save states, or netplay simulation digests. When `16:9` or `21:9` is active, genuine 3D perspective projections widen cleanly into the extended side regions using a `2×` minimum internal geometry scale, 2D HUD / `TextureRectangle` / `FillRectangle` / orthographic overlays stay unstretched and centered in the 4:3 safe region, and pure 2D/orthographic or LLE/raw-RDP scenes fall back gracefully to pillarboxed 4:3. Per-title camera profiles ignore `widescreen-mode` to prevent double-widening.
The **F1** display panel controls anisotropic filtering, color debanding, geometry
precision, remaster lighting, Smart 2D, Studio Monitor CRT and widescreen. Online
matches lock camera changes and smooth motion. **Multiplayer → Open Rooms** looks
up compatible rooms for games in your library. **Host public room** opts into
listing. Room voice starts muted and is available in the lobby and **Tab** drawer.

For split-screen play, open **F1 → Display & Latency** and choose **Solo screen**.
**F7** toggles the last selection during play. **Auto (My Seat)** follows the
local room seat, using top/bottom for two players and quadrants in reading
order for three or four. Without an assigned seat, Auto shows the full frame.
Use the manual left/right choices for vertical splits. The crop affects only
your display and stays available during online matches.

Set `solo-screen-crop = "p2"` under `[video]` or pass `--solo-screen-crop p2`
for one launch. Choices are `off` (default), `auto`, `p1`, `p2`, `p3`, `p4`,
`2p-top`, `2p-bottom`, `2p-left`, and `2p-right`. To hide divider bars, set
`crop-inset-px = 2` or pass `--crop-inset-px 2` to trim two source pixels
from each edge (default zero). Fill stretches the selection. Other aspect
settings preserve its proportions. Use `--print-config` to check overrides.

`--frame-rate native|60hz|120hz` (or `[video] frame-rate`) configures the
presentation-only `FrameRateTarget` transform-interpolation hook target in
`fn64-render-wgpu`; no linked title supplies a `TransformInterpolationHook` and
the interactive window still submits at guest VI cadence, so the Video tab hides
the selector and the flag has no visible window effect yet.
Presentation-only **HD texture overrides** load automatically from
`<data_dir>/fn64/textures/<rom_sha>/<hash>.{ktx2,png}` (`.ktx2` takes
precedence over `.png`) during 2× and 4× GPU presentation (`--hd-textures false`
disables them). Pass `--debug-ui` and toggle **Dump Textures** in the Debug
tab (or pass `--dump-textures`) to save deduplicated decoded TMEM textures as
PNGs under `<data_dir>/fn64/textures/<rom_sha>/dumps/` off the render thread;
neither feature alters guest RDRAM or simulation digests.

On the supported NWXE cartridge revision, choose **Widescreen 16:9** or
**Ultrawide 21:9** in Video settings to widen the native fn64 match camera
(21:9 HUD anchoring is implemented through `hud_anchor.rs`, though live retail
NWXE 21:9 capture is not yet verified). Choose **Original 4:3** before playing
or from **F1** during a match for the game's 4:3 view.
For a single launch, pass `--camera widescreen`, `--camera ultrawide`, or
`--camera original`.
To set the camera in `fn64.toml`, add `camera = "widescreen"`,
`camera = "ultrawide"`, or `camera = "original"` under `[video]`. The
command-line choice takes precedence over that file.

To record and check both cameras from the installed game, run
`python3 scripts/capture-wm2000-widescreen.py --app "$HOME/Applications/WrestleMania 2000.app" --out /path/to/new-private-output`.
For a standalone linked executable, use `--shell /path/to/fn64 --rom /path/to/original.z64 --boot-context /path/to/boot-context.json` in place of `--app`.
The command runs both cameras on the same controller schedule. To compare a later
build at the recorded pose, add `--baseline /path/to/earlier/pair.json`. Both
modes must reach that controller read, swap, VI origin, camera state and
submitted vertex data. The comparison requires byte-identical guest and
post-VI pixels for both cameras. To recheck
the saved evidence without launching the game, run
`python3 scripts/check-wm2000-widescreen.py /path/to/pair.json` and keep the
original ROM and schedule accessible at their recorded paths. The input
receipts retain the executable and boot-context digests for each run. The check
matches the input, swap and submitted model vertices, verifies the projection
and newly visible arena edges, then compares both health meters and the clock
at equal display height. The full check passes only when the scene and all three
HUD elements pass. Add `--render-scale 2x` or `--render-scale 4x` to record
and recheck genuine GPU detail at the selected density. The grader checks a
tagged enhanced field against its native pixels and reports whether both
cameras captured the same pose. At the verified 00:02 widescreen pose it
also measures straightness and placement of the diagonal ring rope. Use `--camera-only` for a camera-only result.
Run `scripts/review-gate.sh --playback` for the fast ROM-free capture,
grading and pacing tests. The regular local review gate also runs them.

To check a candidate on macOS, run the installed game through the same
widescreen match at Native, 2× and 4×. Allow about 4½ minutes and keep
the game visible. The run protects player saves and settings.

```sh
python3 scripts/check-wm2000-playback.py verify \
    --app "$HOME/Applications/WrestleMania 2000.app" \
    --out "$HOME/wm2000-playback-$(date +%Y%m%d-%H%M%S)"
```

The command verifies one runtime hash, stops at the first failing scale, and saves
`verified.json` with the log and launch receipt for each measured window.
Native and 2× each run for 4,300 guest fields, 4× for 7,400. The local
budgets require at least 58 fields/s, a maximum 100 ms host field interval
and zero missing or dropped audio slots. The local 2× and 4× gates also
require 48 and 28 distinct enhanced fields per second during the fight,
respectively. Repeated surface submissions do not raise this rate. Use
`record` and `check` separately to investigate one scale or regrade an
existing run. For a short diagnostic capture, pass e.g. `--pumps 600` to
`record`. Match grading requires at least 4,300 pumps and the match
checkpoint. Use `--min-pumps` on `check` to require a longer run.
The report brackets every increase in missing or dropped audio
slots between observed guest swaps, including losses after the last heartbeat.
The check grades wall-clock pump cadence and final audio loss, reports guest
swap spacing separately, and requires the requested enhanced density to reach
the surface throughout the match. At every scale the window must stay visible
from the first match heartbeat at or after controller read 1260 through the
final read. Its occlusion counter detects visibility changes between heartbeats.
Optional AppKit samples also detect a fully covered window and report boot
occlusion separately. The paired camera and HUD check above verifies the pixels.

On macOS, build a private Finder app with the same linked game and controls:

```sh
./scripts/play-wm2000.sh --package-app "$HOME/Applications"
open "$HOME/Applications/WrestleMania 2000.app"
```

The app includes your ROM, its boot context and the linked runtime. You can
move it to another folder. Finder and the Dock use the game's generated icon
and title. The ROM keeps its filename so the app opens the same saves as the
terminal launcher. Double-click the app to open Video settings, then choose
**Play**. During a match, **F1** opens the Quick Drawer (with full **Settings**
inside). The WM2000 recipe and
generic macOS packager both inherit the default banded rasterizer
(`FN64_PARALLEL_RASTER=1`). Pass `--raw-raster inline` or
`--raw-raster parallel` to `scripts/package-macos-game.py` to set the
bundle's `FN64RawRaster` metadata. An explicit runtime
`FN64_PARALLEL_RASTER` takes precedence. Pass
`--romless` (plus `--audit-rom <ref.z64>`) to produce a distributable
zero-ROM-byte bundle that links the user's own ROM via the pre-boot ROM Linker.
For cross-platform standalone bundles (`macos`, `linux`, `windows`), use
`scripts/fn64-pack.py --target <os> --mode standalone`. Building the macOS
bundle requires the macOS command line tools and an output directory without an
existing app of that name. Keep the resulting game bundle outside version
control.

For a repeatable playthrough, pass `--controller-replay /path/to/route.schedule`
to the launcher or the bundled executable. The shell reads the
`fn64.controller-input-schedule.v1` file once, then samples it for each
successful controller read on each port. The log records input changes and
final read counts. Older replay harnesses updated input between guest steps
and could miss a button edge when two reads occurred in one step. Compare a
known in-game scene and clock when replaying an archived route. With
`--settings`, choose **Play** to begin the route.

It needs the ROM, the title's rs-lane host lookup table, and an
identity-checked IPL3 boot context, none of which ship here; the script names
all three and fails loudly if any is missing. Override with `ROM=`,
`RECOMP_RS_HOST_LOOKUP=`, `FN64_BOOT_CONTEXT=`, or `FN64_RENDER=reference` to
compare against the software oracle. Any flag you pass reaches the shell
verbatim and wins over the script's own — `./scripts/play-wm2000.sh --hud`, or
`--print-config` to see what a launch resolves to without launching it. Pass
`FN64_SKIP_EMIT=1` to reuse an
already-emitted crate and skip the recompile. Reuse requires the private
scratch receipt written by the original emission; it revalidates the exact
config, ROM, recompiler, fn64 worktree, and rewritten generated tree without
putting paths, ROM bytes, or generated output in git. A missing, malformed,
stale, or mutated receipt/tree fails before the shell build. The launcher
resolves an ambient
absolute or relative `CARGO_TARGET_DIR` once and uses that exact directory for
both builds and artifact selection; it prints the selected executable's
SHA-256 before starting and rejects a file that changes before launch. Reusing
a linked shell additionally requires `FN64_EXPECT_SHELL_SHA256` to name the
exact regular, non-symlink executable rather than accepting anything left at
that path. `--check-shell-reuse` performs that content-free preflight without
loading a ROM.

**Check the banner, not the request.** The shell prints a `[fn64-stack]` block
at startup and exit naming the lane and the *resolved* renderer. If it says
`reference-fallback`, wgpu failed to construct and the reason is on the line
above. Paste that block into any symptom report.

## Running

A build with no linked game plays the ROM you give it:

```sh
cargo build --release -p fn64-shell
./target/release/fn64 --rom game.z64   # or .n64 / .v64
./target/release/fn64                  # opens a window; drop a ROM on it
```

Dropping another ROM on a running game saves, exits and starts the new one.
This lane executes the cartridge's own code dynamically, so it is slower than a
linked build, and it refuses a ROM whose IPL3 boot code fn64 does not
recognize. A cartridge does not declare its save chip: fn64 assumes FlashRAM
when the game links the Flash library and SRAM otherwise. For an EEPROM game,
name the chip in `fn64.toml`, keyed by the ROM's normalized SHA-256:

```toml
[game."<sha256>".settings]
save-type = "eeprom4k"   # none, eeprom4k, eeprom16k, sram, flash
```

`fn64 --help` lists every setting. There is one configuration surface, and it
resolves in this order — highest first:

1. **A command-line flag.** `fn64 --render reference`.
2. **`fn64.toml`.** `--config <path>` if you give one, otherwise the first that
   exists of `fn64.toml` beside the shard root, `$XDG_CONFIG_HOME/fn64/fn64.toml`,
   or `<platform config dir>/fn64/fn64.toml` — the same directory the input and
   video configs already live in.
3. **The matching `FN64_*` environment variable.** A compatibility layer, kept
   for one release so existing scripts keep working. Prefer a flag.
4. **The built-in default.**

So `FN64_RENDER=wgpu fn64 --render reference` runs the reference backend: the
flag wins.

```sh
fn64 --rom game.z64 --render wgpu --recomp rs --boot-context ctx.json
```

**`--print-config` shows what a run resolved to**, as a `fn64.toml` you can
save verbatim to make those settings the default:

```sh
$ fn64 --render wgpu --hud --print-config
# fn64 configuration. Save as `fn64.toml` next to the shard root, or at
# `$XDG_CONFIG_HOME/fn64/fn64.toml`. A command-line flag still wins.

# rom = "..."   (unset)
# shard-root = "..."   (unset)
# boot-context = "..."   (unset)
recomp = "c"
render = "wgpu"

[audio]
enabled = true
priority = true
# priority-join-budget-ms = 0   (ignored: no host join budget)

[video]
hud = true
# instant-replay = false   (unset: use the saved preference)
# overscan = 0   (unset: the persisted video config wins)
# camera = "original"   (unset: use the saved camera)
# screenshot-dir = "..."   (unset)

[boot]
cart-handle-vram = "0x80009ea0"
resident-sections = 3

[debug]
ui = false
# record-flight = "..."   (unset)
# replay-flight = "..."   (unset)

[netplay]
relay-url = "ws://127.0.0.1:8787"

[diagnostics]
# present-cache = "..."   (unset)
# frame-dump = "..."   (unset)
# demo-frames = 0   (unset: run until closed)
demo-zoom-fill = false
# input-probe = "Enter"   (unset)
# wm2000-capture-dir = "..."   (unset)
```

Commented-out settings are unset. The dump includes `input-overlay`,
`render-scale`, `upscale-style`, `sprite-filter`, `anisotropic-filtering`,
`texture-filter`, `color-32bit`, `geometry-precision`, `msaa`, `anti-aliasing`,
`vi-deblur`, `crt`, `integer-scale`, `hdr`, `remaster-lighting`, `widescreen-mode`, and
`frame-rate` only when set on
the command line or in `fn64.toml`.
Otherwise the saved video settings apply.
For example, `--render-scale 2x` adds `render-scale = "2x"` under `[video]`.
The same rule applies to the host audio overrides `volume`, `music-volume`,
and `sfx-volume` (0.0–1.0), `muted`, `mute-on-unfocus`, `limiter` (0.85-knee
soft peak compression), and `audio-pack` (custom soundtrack packs indexed from
`<data_dir>/fn64/audio/<rom_sha>/<track_id>.{flac,wav,ogg}`, with optional
`pack.json` loop points). Custom audio packs require a title plugin's
`AudioPackHook` to select active tracks (no linked title opts in yet). Both
custom audio packs and Music/Game-audio balance run on the host side only and
never alter guest AI timing or simulation digests.

**Instant replay** is off by default. Enable it for one launch with
`--instant-replay`, or persist it with `instant-replay = true` under `[video]`
or the **Instant Replay** toggle in **Display & Latency** or **Visuals & Mods**.
Press **F10** when unbound or choose
**Save Last 30s Clip** to export the available history to `screenshots/`
(or `--screenshot-dir`). Turning replay off discards the buffer.

Capture samples the game viewport without menus at up to 320×240 and 15 fps.
With the original aspect ratio, two-player Solo screen clips keep the wide
or tall shape of the selected half.
The bounded host buffer includes stereo output, with silence when unavailable.
Saving requires `ffmpeg` on PATH with libx264 and AAC support. It writes a
fast-start H.264 (yuv420p) MP4 in the background. Allow about 110 MB of
temporary disk space plus the clip. Turning replay off or quitting cancels an
unfinished export, stops the encoder, and removes the temporary files. Wait for
the save notice to keep the clip.

Gamepads use the right stick for C directions and South and West for A and B.
On an SDL mapping named with an `N64` token and no West button, East
substitutes for the missing West binding. With West and all four spare
digital controls present, North, East, LeftThumb and RightThumb give C up,
down, left and right. Explicit bindings take priority.

The `gamepad::database::stock_database_reachability` test checks 52 N64
and 28 ordinary gamepad mappings. The fixture is a selection from
SDL_GameControllerDB shipped with gilrs 0.11.2 (see the accompanying
[license](crates/fn64-shell/src/gamepad/LICENSE)). Run with `--nocapture`
to see missing controls per entry. This checks routing, not hardware.
Twenty-eight stock entries use signed right-stick halves for digital C
buttons. gilrs drops the sign, so these need a digital SDL override.
Settings cannot rebind those physical C buttons because they arrive as
axes. Other buttons can be bound to C directions.
Two Android Admiral mappings lack D-pad entries, four combined Raphnet
mappings lack L and one Windows Mayflash mapping lacks R.

**Controller calibration.** On macOS the NSO N64 mapping with SDL GUID
`030000007e0500001920000001000000` uses a fixed stick calibration. A
12-second rest and full-travel check on one Bluetooth controller gave
the following HID readings against a declared range of 0–65535. The
center is the median during the first half-second at rest.

| Axis | Negative direction | Center | Positive direction |
| --- | ---: | ---: | ---: |
| X (right positive) | 10608 | 32288 | 53536 |
| Y (up positive) | 54719 | 31471 | 8655 |

The shell centers and scales each direction before gilrs and game dead
zones. A push to 95% of the measured distance from rest reaches full
scale. Gain is limited to 2×. Another unit with the same center can
fall 5% short of the measured travel and still reach full scale. Shorter
travel undershoots. Longer travel saturates earlier, always within the
configured gate. A different center shifts those thresholds. This seed
stays fixed throughout play, recording and netplay. Other mappings keep
their usual input range. macOS cannot distinguish USB from Bluetooth by
this GUID. A USB unit with wider travel can reach full speed early. A
second controller with the same GUID shares the measured center, while a
different firmware GUID can miss the calibration entirely.

To calibrate P1, open **Input** in Settings (including standalone
`--settings`), release the stick and select **Calibrate stick**. Circle the
edge slowly and hold each direction briefly, then select **Save for next
game**. Leaving Input discards an unfinished sweep. Identical controllers
share a calibration. Each direction needs at least 40% travel from center.
The 2× gain limit means travel below 50% can still fall short of full speed.
Input suggests calibration after repeated short travel below 80%.
A sustained larger range on a calibrated pad can widen the next game's
range. This takes at least three consecutive axis reports. Calibration
never changes mid-game. Recording and netplay cannot update it. Restore
defaults clears saved calibrations for the next game.

Controller bindings live in `<config_dir>/fn64/input.toml`, supporting P1–P4
gamepad hot-plug, optional per-port binding overrides (`[port_gamepads.p2]` /
`p3` / `p4`), `stick_sensitivity` (`0.5..=2.0`, default `1.0`), and
`octagonal_gate` (default `true`, projecting circular thumbsticks onto the N64
octagonal boundary). Hold **Start+Select** for 1 second on a gamepad to open
the settings overlay without a keyboard or mouse. Enable **Show input overlay**
in the Video tab (or pass `--input-overlay true`, or set `input-overlay = true`
under `[video]` in `fn64.toml`) to draw a live N64 controller schematic in the
bottom-left corner showing the controller state and rumble bit the guest reads
for your local port. Like the F3 HUD, keeping the input overlay on runs the
egui pass every frame (bypassing the plain-blit present cache and excluding
frames from `game_surface` census checks) without changing guest memory or
simulation timing.

Title plugins can register read-only RDRAM watchers through
`TitlePlugin::rich_presence_hook` and `TitlePlugin::achievement_hook` to format
Discord `SET_ACTIVITY` JSON payloads and track edge-triggered achievement
unlocks. The shell polls registered watchers once per pump when `vi_swap_count()`
advances (coalescing multi-swap pumps), passing only an immutable RDRAM slice.
No linked title registers a watcher hook yet, and live Discord IPC socket
transport is not wired.

`--demo` opens the window on a synthetic framebuffer with no ROM and no
recompilation, which is how the UI stack stays verifiable in a checkout with
no game content.

To export an `fn64.flight-recorder.v1` replay bundle to `.mp4` or `.webm`
without opening a window, pass `--replay-flight <bundle.json>` together with
`--export-video <out.mp4|out.webm>` (plus `--rom <path>`, and
`--boot-context <path>` on the rs lane). The exporter steps the session on the
guest clock using an isolated in-memory save copy, writes every committed VI
field and guest audio buffer to `ffmpeg` (requiring `libx264`/`aac` for MP4 or
`libvpx-vp9`/`libopus` for WebM; override the binary with `--ffmpeg-bin`), and
checks any recorded state digests. Use `--export-video-max-fields <N>` to cap
long runs; missing tools, digest mismatches, or unsupported containers stop the
export with a non-zero exit status. Live `--record-flight` capture is not wired
into the interactive shell yet, so bundles must start at boot and automated
verification currently covers synthetic guests rather than a recorded retail
run.

## Status

Pre-alpha, but not speculative and no longer design-only: fn64 boots OoT with
the RT64 renderer, real audio ucode, and input, in a windowed shell. The
graded target is **Ocarina of Time** — the zeldaret decomp's 10,833 named
functions make it a rare answer key to grade discovery and recompilation
against. (The original proving ground was a WM2000/No Mercy port effort on the
AKI engine; that lineage is why `aki-recomp` appears in older docs. It is a
legacy checkout fn64 is cutting loose — see ROADMAP Phase H.)

The original runtime-level A/B design depended on an instruction-exact
savestate transplant. On the generated-function lanes, functions are the smallest resumable unit,
which rules out that transplant (see [the design record](docs/DESIGN.md)).
The boot ladder and the [available differential checks](docs/PARITY-METHOD.md#differential-mechanisms)
grade behavior. [Keel](keel/) tracks launch blockers. The roadmap still tracks
by-ear audio validation (R5) and the outdoor gameplay eye-gate (R3b).

The renderer target includes RT64's modern host features, not only stock N64
pixels. `docs/rt64/RT64-PUBLIC-FEATURE-INVENTORY.md` is the machine-generated
denominator: runtime settings, build capabilities, and the small subset that
requires game/Extended-GBI cooperation are tracked separately so base-renderer
evidence cannot silently close an enhancement claim. fn64's own runtime knobs
are tracked in `docs/RUNTIME-KNOBS.md` (generated) and `fn64 --help`.

The Rust replacement is tracked as a proof-driven program in
`docs/RENDER-WGPU-PORT-PLAN.md`. Its exact dual-pin source authority is generated
in `docs/rt64/RT64-PORT-AUTHORITY.md`. The plan keeps performance evidence as a
separate milestone; removal of the C++ FFI boundary by itself is neither a
parity result nor a speed result.

`fn64-render-wgpu` has grown past that headless fixture into the production
renderer driving the [all-Rust WM2000 shell](#play-wm2000-in-a-window-on-the-all-rust-stack):
an exact CPU rasterizer as the oracle and fallback, plus an exact
compute-raster path for admitted program keys (opt-in via
`FN64_RAW_DPC_TASK_COMPUTE`, default off; see `docs/RUNTIME-KNOBS.md`), both
writing guest RDRAM. At 2× and 4×, `TrianglePipelineRenderer` redraws
admitted geometry into a multisampled host-resolution image for presentation.
It reads guest RDRAM and leaves guest-visible writes to the exact rasterizers.
`fn64-render-rt64` is the parity oracle against `fn64-render-wgpu`. Its
nightly/dispatch CI gate is being brought up on Lavapipe — 38 of 39 corpus
cases now execute, faulting on the last inside Lavapipe's JIT-compiled
rasterizer, so no Lavapipe parity measurement exists yet
(`docs/rt64/RT64-PARITY.md` §7 and §7.1).

### Discovery corpus

Function-boundary discovery is graded against decomp answer keys under a strict
`wrong == 0` posture: a discovered boundary that splits a real answer function
fails the grade — only machine-checked evidence promotes a boundary, nothing is
guessed. The numbers below grade the ROM's **resident boot bank** (the code
present at the entrypoint before any overlay DMA — a few hundred functions per
game, not the whole ROM; OoT's 13,358 total — the count
`gate_d1_oot_overlays` asserts against its held-out dump — live mostly in
later banks and overlays). Recall on merged `main`:

| Game | Boot-bank matched / total | Recall | Wrong |
|------|---------------------------|-------:|------:|
| Ocarina of Time (primary answer key) | 119 / 137 | 86.9% | 0 |
| Majora's Mask | 402 / 486 | 82.7% | 0 |
| Super Mario 64 | 2816 / 3030 | 92.9% | 0 |
| Kirby 64 | 402 / 531 | 75.7% | 0 |
| WM2000 (AKI, NWXE) | 698 / 847 | 82.4% | 0 |
| No Mercy (AKI, NW4E) | 835 / 985 | 84.8% | 0 |

Every row above is graded, not blind: each game has an answer key only
because it already has a public decompilation project (zeldaret/oot,
zeldaret/mm, the SM64 and Kirby 64 decomps) or, for the AKI titles, a
splat-autogenerated symbol dump from the `aki-recomp` project. OoT, MM, SM64,
and Kirby 64 additionally take hand-written, cited TOML input (load tables,
DMA requests, and callback arguments not yet derived automatically) transcribed
from those same decomp projects, and
every game uses a same-engine "donor" ROM plus its answer key to seed
signature scanning (OoT and MM donate to each other; SM64 and Kirby 64 borrow
OoT's; WM2000 and No Mercy donate to each other). See
`crates/fn64-discover/reference/corpus-invocations.md` for the exact
per-game inputs. None of this weakens the `wrong == 0` grading bar, but the
recall numbers are not cold-start discovery on an unstudied ROM.

For the ROM-only breadth baseline, declare private ROM paths and expected
normalized digests in an external `fn64.cold-coverage-panel-input.v1` manifest,
then run the bounded panel tool:

```sh
python3 scripts/cold-coverage-panel.py \
  --manifest /path/to/private-panel.json \
  --binary "$PWD/target/release/fn64-discover" \
  --output /path/to/private-results.jsonl
```

The manifest must list canonical regular files explicitly; directory contents
are never inferred. Each ROM runs in an environment-cleared process group with
a timeout, a sampled aggregate-RSS watchdog, a system-free-memory floor, and
kernel-limited output files. Linux additionally receives a per-process address-
space backstop; macOS reports that no reliable hard memory limit is available.
The default ten repetitions bind the exact executable digest and emit one
path-free, digest-verified receipt per image plus content-free wall-time and
peak-RSS distributions only after the complete panel succeeds. See
`docs/DISCOVER-PLAN.md` for the measured nine-ROM baseline.

To characterize a whole local ROM corpus rather than a curated panel,
`scripts/rom-catalog.py` measures every ROM in a directory and
`scripts/rom-frontier.py` joins those measurements to live discovery outcomes:

```sh
python3 scripts/rom-catalog.py \
  --rom-dir "$FN64_ROM_CORPUS_DIR" \
  --output /path/to/private-catalog.jsonl

python3 scripts/rom-frontier.py \
  --catalog /path/to/private-catalog.jsonl \
  --binary "$PWD/target/release/fn64-discover" \
  --output /path/to/private-frontier.jsonl \
  --failures-output /path/to/private-failures.jsonl
```

`FN64_ROM_CORPUS_DIR` has no default; both tools exit rather than guess a ROM
location, and both refuse to write inside the repository.

The frontier runner requests snapshot-composed owner proof and emits
`fn64.rom-frontier.v2`. Each ROM row retains bank-local owner totals, exact
blocker-kind combinations, per-kind affected/occurrence/sole counts,
executable-range conclusion rules, indirect-resolution distributions, wall
time, the exact discovery-binary digest, and one-second sampled direct-process
RSS. The RSS value is a sampled lower bound, not a hard memory limit. Owner
composition is materially heavier
than plain discovery, so the default is two concurrent ROMs; raise `--jobs`
only after measuring available headroom. Failed inputs are retained separately
rather than disappearing from the denominator. A corpus pass is opportunity-
ranking evidence; it is not the ten-run determinism evidence required by
`AGENTS.md`.

`rom-catalog.py --dat-dir` optionally attaches developer, publisher, release
year, and genre from `libretro/libretro-database` clrmamepro DAT files
(CC BY-SA 4.0; place `developer.dat`, `publisher.dat`, `releaseyear.dat`, and
`genre.dat` in one directory). The join key is CRC32 of the whole ROM file,
computed locally, so it is verifiable rather than matched by filename.
Measured coverage on a 287-ROM corpus is 276 rows (96.2%); the misses are ROM
hacks, translations, and prototypes that No-Intro does not catalog, and they
are recorded as `dat_match: false` with empty fields rather than guessed. The
developer field gives the frontier report an engine axis: studios reused
in-house engines, so a fixture proven on one title plausibly transfers to that
studio's others. The catalog records
cartridge identity, IPL3 cluster, and per-ROM structural measures — boot-copy
entropy, the share of bytes inside long code runs, and a
`loader_stub_ratio` (distinct `jal` targets over resident `jr $ra` returns)
that separates ROMs whose code is resident in the boot bank from those whose
boot bank is only a loader stub. Recompiler-hazard counts (unaligned
`lwl`/`lwr`, `cache`, branch-likely, COP0) are taken only inside long code
runs, never over the raw bank: decoding data as instructions reports hazards
no title executes.

The frontier tool reports why load-image recovery did not produce a multi-bank
mapping, which is the measure that matters: ROMs that recover load geometry
harvest roughly ten times what boot-bank-only ROMs do (median entries by
selected strategy: `recovered_vrom` 13,158, `recovered_overlays` 4,476,
`untabled_delta_vote` 2,074, `boot_bank_only` 1,313). Each ROM gets a named
unmet condition — `no_candidate_table_found`, `candidate_table_under_mapped`,
`admitted_without_mapping`, `wrappers_examined_none_proven`, or a resource
ceiling such as `decode_limit_hit` — so a corpus of failures becomes a
histogram of specific proof-rule gaps rather than a uniform "did not work".
Resource ceilings outrank the emptier verdicts: a truncated search is a
frontier, not proven absence.

The boot-bank measures classify but deliberately do not rank. Measured across
178 resident-code ROMs, `code_run_share` correlates with actual harvest at only
r=+0.14 and `loader_stub_ratio` at r=-0.10, so ordering by them selects
candidates no better than chance.

`crates/fn64-cpu-runtime/tests/corpus_decode_sweep.rs` uses the same corpus as a
decoder coverage guard, gated by `FN64_RECOMP_SWEEP_DIR` and skipped when
unset. It selects prologue-delimited functions from each ROM's fixed boot-copy
window; it does not scan leaf/prologueless functions or recovered overlays.
That selected slice measured 23,808,397 decoded words and 289 `Unknown`
(0.0012%), strongly deprioritizing decoder widening without claiming whole-ROM
or ISA completeness.

`wrong == 0` holds across every game. The open remainder is an honest,
characterized gap — genuinely unreferenced library/dead code (Kirby 64),
struct-callback dispatch whose producer and loaded-image authority are not yet
connected (AKI), and variable-length script callbacks — not
mis-attributed boundaries.

## How we work

This is an **agent-forward** codebase: most code is written by AI agents in
orchestrated waves, humans direct and hold the gates. That's not a disclaimer,
it's the design — and it's why the norms below are written down instead of
tribal:

- **`AGENTS.md` is the contract.** Read order, scope rules, validation bars,
  clean-room protocol. Agents and humans follow the same one.
- **Evidence or it didn't happen.** Commits cite what they verified — a spec
  section, a differential trace, a run count. "Not verified" is an honest
  state we respect. A false "done" is the one sin.
- **Validation bars with teeth.** Deterministic fix: 10 consecutive clean
  runs. Concurrency fix: 20+. One green run proves nothing and we treat it
  that way.
- **Differential testing.** Behavior changes get diffed against something that
  actually runs. `scripts/lane-parity.sh` first audits whether the two generated
  callable-body sets are aligned; it currently rejects the legacy C lane as a
  semantic arbiter, while `--observe` retains a labeled, non-authoritative
  per-swap framebuffer comparison. `c_smoke` link-tests the ABI with a real C
  caller, and the recompiler has per-instruction oracle suites. Each has a
  documented blind spot in `docs/PARITY-METHOD.md` — a differential you can't
  run isn't evidence.
- **Types carry the invariants.** One-runnable-game-thread, queue ownership,
  rdram addressing — modeled so misuse fails to compile where possible, and
  fails *loudly* where not.
- **Docs are load-bearing.** Design docs and evidence trails are how the next
  agent inherits context. They get maintained like code because here, they are.

## Clean room

fn64 is written from our own behavioral specs (earned the hard way, in a
debugger), the public libultra documentation, and the recompiler's MIT source.
GPL implementation code is not read, not referenced, not laundered. The full
protocol — allowed sources, disallowed sources, citation rules — lives in
`AGENTS.md` and every design doc states its provenance.

## License

fn64 is dual-licensed under the [MIT License](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.
