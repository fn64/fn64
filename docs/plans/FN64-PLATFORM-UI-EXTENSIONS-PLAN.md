# `fn64` Platform, `fn64-ui`, Recomp Extensions, Multi-Title Cross-Platform Runtime & Netplay Master Plan (v3)

> **Status:** Active execution plan (v3), promoted from architecture alignment and
> Claude Opus 5.5's adversarial review against the live codebase.
> **Base branch:** `feat/presentation-coverage-aa` (`0e415fa8`), which already
> includes the landed WM2000 performance phases (`e4cb3a30`), off-main-thread
> emulation (`crates/fn64-shell/src/game/window.rs`), shared `wgpu::Device`,
> 4× MSAA, Direct Crisp 4×/8× HD, 2D sprite smoothing + FXAA (`a77b6cf7`),
> larger HUD/overlay typography (`194c2185`), and TMEM stride clamping
> (`0e415fa8`).
>
> **Live worktree audit notes (verified on checkout):**
> - `FN64_WM2000_CAPTURE_DIR` is already routed through `crates/fn64-shell/src/cli.rs`
>   `Knobs` (no stray `std::env::var` read remains in `main.rs`).
> - External game harnesses (`recomps/wm2000`, including `wm2000-block-boot` and
>   `revenge-block-boot`) live in a separate repository outside this checkout;
>   extracting `crates/fn64-ui` gives both `fn64-shell` (workspace + rs-lane) and
>   external harnesses one path-dependency UI crate instead of fragile `#[path]`
>   includes.
> - `docs/plans/rom-content-in-shipped-artifact.md` records both the ~1.82 MiB
>   `WORDS`/`code_bank()` audit and the subsequent geometry substitution on
>   `wm2000-block-shards`; Stage 2 closes remaining in-repo ROM-less build and
>   packaging gaps and adds the automated clean-IP scanner gate.

---

## 1. Non-Negotiable Core Principles

1. **Foundations before feature polish (Stages 0–3 first):** Extract `crates/fn64-ui`
   with typed `UiSnapshot`/`UiCommand`, compile `TitleManifest` + declarative
   settings, verify zero-ROM-byte builds and packaging
   (`docs/plans/rom-content-in-shipped-artifact.md`), migrate saves from file-stem
   to ROM-SHA keying, add local P1–P4 + audio device-loss recovery, and prove the
   dual-run determinism gate *before* networking or visual/mod extensions.
2. **Strict `Presentation | Simulation | BootOnly` separation:**
   - Every setting/extension declares its scope as data (`&'static [SettingDecl]`).
   - Presentation-only enhancements (`2×/4×/8×`, 60/120 Hz interpolation, HD
     texture packs, post-processing, custom audio packs, input visualizer,
     read-only Rich Presence) can toggle freely — even during lockstep netplay —
     and must be empirically cleared by the dual-run determinism gate.
   - Simulation-affecting hooks (widescreen camera/HUD patches, draw-distance/LOD
     overrides, ROM data patches) automatically fold into the mechanical
     handshake & replay digest.
   - **No cheats** in `fn64-ui` (UI-thread RDRAM writes race emulation and bring
     third-party provenance issues).
3. **One `TitlePlugin` serves both standalone apps and a Multi-Title Library app:**
   - Standalone build (1 `TitlePlugin`): launches directly into that title (or
     its pre-boot ROM linker).
   - Library build (N statically linked `TitlePlugin`s): opens a **100%
     gamepad-navigable Library UI** — mandatory for **tvOS / iOS** (no JIT, no
     dynamic `.dylib`, zero multi-app sideloading pain) and great for Steam Deck
     / couch desktop.
4. **Zero ROM bytes in shipped artifacts & git:** Verified mechanically by a
   clean-IP build-gate scanner on every packaged artifact.
5. **Agent-first observability:** Recomp inspection & discovery tools expose
   deterministic, headless CLI + structured JSON outputs (and optional local
   IPC/MCP wrapper) so AI agents can inspect display lists, TMEM textures, RDRAM
   watches, and camera/HUD matrices programmatically when porting games #2–#50.

---

## 2. System Architecture

```mermaid
flowchart TD
    subgraph Titles["Compiled Title Crates (1 for standalone, N for Library)"]
        T1["TitlePlugin (TitleManifest, sections, widescreen/HUD/LOD/audio hooks, &'static [SettingDecl])"]
    end

    subgraph Core["Platform-Agnostic Rust Core"]
        Intake["fn64-rom-intake (.z64/.v64/.n64/.rom, .zip/.7z/.gz, Shift-JIS, 64 MiB cap)"]
        UI["crates/fn64-ui (egui 0.36, 100% gamepad + mouse/key, Library/Linker/Settings/HUD/Netplay/Debug)"]
        App["fn64-app (Session teardown/reset, Knobs, SHA saves, P1-P4, Octagonal stick, Rumble, Flight Recorder)"]
        Ext["Recomp Extension Seams (60/120Hz interp, HD textures, HUD anchors, WGSL post-chain, Audio packs, Inspectors)"]
        Net["fn64-netplay (Lockstep coordinator owning InputIngress, WS Relay + Direct LAN)"]
        Sim["fn64-runtime + fn64-abi + fn64-render-wgpu + fn64-audio"]
    end

    subgraph Hosts["Thin Native Platform Hosts & Unified Packager (fn64-pack)"]
        Desk["macOS / Windows / Linux (winit + wgpu Metal/DX12/Vulkan)"]
        Apple["iOS & tvOS shared Swift/MetalKit XCFramework + GameController"]
        And["Android (GameActivity + cargo-ndk + Vulkan)"]
        Web["Web R&D (WebGPU + Web Workers / JSPI)"]
    end

    subgraph Relay["Dedicated Game-Blind Relay (Separate from aki-web-game)"]
        CF["infra/fn64-relay (Cloudflare Workers + Durable Objects WS)"]
        Local["fn64-relay-local (self-hostable / CI Rust WS mirror)"]
    end

    subgraph Tools["Agent-Accessible Recomp & Discovery Tooling"]
        Inspect["fn64-inspect CLI (headless JSON dumps: DL/RDP, TMEM, matrix/HUD finder, RDRAM watch)"]
    end

    T1 --> App
    Intake --> App
    App -->|"UiSnapshot"| UI
    UI -->|"Vec<UiCommand>"| App
    App <--> Ext
    Ext <--> Sim
    App --> Net
    Net -->|"bounded InputIngress"| Sim
    Net <-->|"WSS / LAN"| Relay
    Hosts --> App
    Inspect --> Sim
```

---

## 3. Approved Extensions & Where Each Lives

| # | Approved Feature | Scope / Authority | Target Stage | Key Design Notes |
|---|---|---|---|---|
| **1** | **Native / 60 Hz / 120 Hz Frame Rate** | Presentation-only | Stage 6 | Expose `FrameRateTarget::{Native, Hz60, Hz120}`. Interpolate camera/model/HUD transforms between guest ticks in `fn64-render-wgpu` using per-title matrix/entity interpolation hooks without altering guest tick rate or simulation state. |
| **2** | **HD Texture Replacement & Dumper** | Presentation-only | Stage 6 | Hash decoded TMEM/RDRAM textures in `fn64-render-wgpu`; load overrides from `<data_dir>/fn64/textures/<rom_sha>/<hash>.{png,ktx2}`; provide Debug-mode **Dump Textures** toggle (deduplicated, async write off render thread). |
| **3** | **Generalized HUD Anchoring (16:9 & 21:9)** | Per-title hook (`Simulation` if modifying guest matrices, `Presentation` if viewport-anchored) | Stage 6 | Extract `crates/fn64-shell/profiles/wm2000_nwxe/hud.rs` into a reusable declarative HUD-rect anchoring primitive (`Left`, `Right`, `Center`, `Top`, `Bottom`, `SafeArea`) usable across all titles and ultrawide. |
| **4** | **Post-Processing Chain** | Presentation-only | Stage 6 | Extend the already-landed FXAA + 2D sprite smoothing (`a77b6cf7`) into a composable WGSL post-pass stack: MSAA control, FXAA, VI de-blur toggle, optional CRT scanline/aperture-grille shader, integer scaling, HDR output. |
| **5** | **Per-Title Draw-Distance / LOD / Fog Hooks** | Per-title (`Simulation` if mutating guest geometry/cull state; `Presentation` if fog-uniform override) | Stage 6 | Typed optional hooks in `TitlePlugin` to override fog start/end planes and push back LOD switch thresholds; surfaced automatically via declarative `SettingDecl`. |
| **6** | **Input Upgrades + Native Rumble Pak** | Game-neutral (`Input`) | Stage 3 | Local **P1–P4** port assignment + hot-plug; **octagonal-gate N64 stick calibration** & sensitivity curves; wire `fn64-runtime` Rumble Pak to `gilrs` / Apple `GameController` / Android haptics; per-title dual-stick/mouse/gyro camera hook seam. |
| **7** | **Virtual Controller Pak (`.mpk`) Manager** | Roadmap (Deferred — no test `.mpk` fixtures yet) | Stage 9 (Roadmap) | Multi-slot virtual `.mpk` bank per game + note import/export + Transfer Pak bridge once `.mpk` test fixtures & clean-room verification cases are available. |
| **8** | **Audio Extensions** | Presentation-only | Stage 3 (core) + Stage 6 (packs) | Stage 3: Master volume, mute, mute-on-unfocus, dynamic limiter, and **audio device-loss auto-recovery** (`crates/fn64-audio/src/lib.rs`). Stage 6: per-title custom soundtrack/music pack override hook (OGG/FLAC/WAV) + Music/SFX balance. |
| **9** | **Sandboxed Mod & Patch Manager** | Roadmap | Stage 9 (Roadmap) | Declarative `.fn64mod` load-order manager supporting in-memory BPS/IPS/xdelta ROM patches (folding patched SHA into netplay handshake), asset overrides (HD textures/audio), and optional Wasm mod plugins. |
| **10** | **Replay, Offline Video & Community Tools** | Determinism / Presentation | Stage 4 (Recorder) + Stage 7 (Video/Overlay/RPC) | **Input Flight Recorder** (`{manifest, policy IDs, boot save snapshot, RecordingInputSource log}`), live **N64 Controller Input Visualizer** overlay, **frame-perfect offline MP4/WebM renderer** straight from replay logs, and **read-only memory watchers** for Discord Rich Presence / achievements. |
| **11** | **Agent-Accessible Recomp & Discovery Tools** | Dev / Authoring | Stage 4 + Stage 7 | Headless CLI + structured JSON (`fn64-inspect`) **plus** in-app Debug pane: RDP/display-list step dump, TMEM texture dump/query, RDRAM memory watch/diff, function call census, and automated **Projection/HUD Matrix Finder** so AI agents can discover widescreen, HUD-anchor, LOD, and interpolation hooks programmatically. |
| **12** | **Unified Cross-Platform Packaging (`fn64-pack`)** | Build / Distribution | Stage 3 (Desktop) + Stage 8 (Mobile/TV/Web) | Single CLI (`fn64-pack --target macos|windows|linux|ios|tvos|android --mode standalone|library`) wrapping platform bundles, code-signing hooks, and an automated **clean-IP ROM-byte scanner** gate. |

---

## 4. Prioritized Execution Roadmap (Foundations First)

> **Orchestration rule:** Do **not** skip ahead to UI polish, visual extensions,
> or netplay before **Stages 0–3** are verified green. Each stage lands with
> clean tests, `scripts/lint-docs.py`, `scripts/lint-rs-lane-manifest.py`, and
> independent adversarial diff review on risky/architectural boundaries.

### Phase A — Core Foundations & Structural Fixes (DO FIRST)

| Stage | Goal | Key Deliverables | Hard Exit Gate |
|---|---|---|---|
| **Stage 0: Extract `crates/fn64-ui` & Clean UI Boundary** | Clean UI crate boundary & decouple overlay from shell internals (F9, F10) | Extract `overlay.rs`, `HudReadout`, and typed `UiCommand`/`UiSnapshot` into `crates/fn64-ui` (keep hand-rolled mouse + modifier feed plus gated `KeyEvent::text`/editing-key translation active only when an egui widget requests keyboard input; preserve larger typography from `194c2185`). Mirror `fn64-ui` in `crates/fn64-shell/Cargo.toml` and `crates/fn64-shell/rs/Cargo.toml` (plus `rs/Cargo.lock`); expose a clean path-dependency seam for external shells. Confirm `FN64_WM2000_CAPTURE_DIR` stays exclusively in `crates/fn64-shell/src/cli.rs` `Knobs`. | `cargo build --workspace` + `fn64-ui`/`fn64-shell` tests pass; `scripts/lint-docs.py` & `scripts/lint-rs-lane-manifest.py` green; zero runtime behavior regression. |
| **Stage 1: Compiled `TitleManifest`, `TitlePlugin`, & SHA-Keyed Saves** | Enforce boot/save/setting invariants in types (F1, F2, F5, F8) | Emit compiled-in `TitleManifest` from `build.rs` anchoring on `BootContext.normalized_rom_sha256`, video profile ID, per-title `SaveType`, `cart_handle_vram`, TV standard, port count, and optional clean-room ROM transform. Boot traps loudly on mismatch. Introduce `TitlePlugin` + declarative `&'static [SettingDecl]` (`Presentation \| Simulation \| BootOnly`) replacing ad-hoc config hooks, with mechanical `Simulation` digest. Migrate saves from `<stem>.sav` to `<data_dir>/fn64/saves/<sha256>.sav` with one-time auto-migration, quit/relaunch flush, and `--profile-dir` isolation. Extend `fn64.toml` with `[game.<sha256>]` (one-time import of `video.toml`/`input.toml`). | Unit tests verify loud mismatch traps, save migration, `--profile-dir` isolation, and mechanical `Simulation` digest calculation; 10× deterministic test runs. |
| **Stage 2: Zero-ROM-Byte Builds, `fn64-rom-intake`, & Pre-Boot Linker** | Close ROM leak & ship truly ROM-less desktop apps (F2, F3, F4) | Audit & close remaining verbatim ROM-byte channels (`docs/plans/rom-content-in-shipped-artifact.md`) and bake app title/icon identity at build time (`--export-app-identity` without `--rom`, `--romless` in `scripts/package-macos-game.py` + `scripts/macos-game-launcher.m`). Create lightweight `crates/fn64-rom-intake` (kept separate from `fn64-discover` so `fn64-shell` does not pull `fn64-cpu-runtime-codegen`): accept `.z64`/`.v64`/`.n64`/`.rom`, `.zip` (Stored/Deflate, data descriptors, ignoring `__MACOSX/` & `._*`), and `.gz` (multi-member); refuse `.7z` loudly until a license-audited pure-Rust decoder is vendored; enforce `O_NONBLOCK` regular-file check and hard **64 MiB** streaming ceiling; decode 20-byte N64 headers via JIS X 0201 + common Shift-JIS NFKC subset; copy verified canonical `.z64` into `<data_dir>/fn64/roms/<sha256>.z64`. Implement **true pre-boot ROM Linker** (before `boot_thread0`), launching/relaunching via `execv` (also powering one-click **Restart now** for `requires_restart` settings). Add `scripts/clean-ip-bundle-audit.py` scanner gate wired into `--audit-rom`. | Clean-IP scanner proves zero forbidden files, bad symlinks, or 4-ordering ROM runs (`>= stride + 63 B` at any alignment) in compiled binaries & `.app` bundles; automated intake tests cover `.z64`/`.v64`/`.n64`, `.zip` (Finder data descriptors, `__MACOSX/`, forged-header zip bombs), `.gz`, FIFO rejection, Japanese JIS/Shift-JIS headers, and loud `.7z` / unimplemented-transform refusal. |
| **Stage 3: Local P1–P4, Gamepad UI, Octagonal Stick, Rumble, Audio Recovery, Windows & Linux** | Full desktop couch playability & portability | Upgrade `gamepad.rs` + shell to **P1–P4** port assignment (`ControllerPortMask` -> `fn64_abi::set_controller_port_state`), typed per-port bindings (`PlayerPort`), hot-plug, true **octagonal-gate stick mapping**, and cached infinite-repeat **Rumble Pak haptics** (`StandardControllerRumblePak` -> `fn64_abi::rumble_active` -> `RumbleLatch` -> `gilrs::ff`). Make `fn64-ui` **100% gamepad-navigable** (1.0 s Start+Select chord with Start suppression, D-pad/stick/Space/East/L1/R1 focus & tab navigation, post-close button-release suppression). Implement master volume, mute, mute-on-unfocus, smooth callback gain ramping, opt-in 0.85-knee soft peak compression, and surfaced **audio device-loss auto-recovery** (`crates/fn64-audio/src/lib.rs`, `crates/fn64-shell/src/audio_config.rs`, `[audio]` session overrides in `cli.rs`). Audit macOS-only `libc`/`objc2` gating and add cross-platform desktop CI (`.github/workflows/ci.yml`) + unified standalone packager (`scripts/fn64-pack.py` v1) for **macOS, Windows, and Linux**. | 4-controller PIF hot-plug + rumble, octagonal-gate straight-edge, gamepad-only UI, audio presentation/recovery, and `fn64-pack --self-test` tests pass; macOS verified locally and Windows/Linux wired into desktop CI matrix (pending remote Windows/Linux runner execution). |

### Phase B — Determinism, Flight Recorder, Agent Tooling & Netplay

| Stage | Goal | Key Deliverables | Hard Exit Gate |
|---|---|---|---|
| **Stage 4: Determinism Gate, Flight Recorder & Agent `fn64-inspect` CLI v1** | Prove lockstep determinism & unlock instant debugging (F6, F7, #10, #11) | Wire `ControllerInputSource` (`docs/NETPLAY.md`) into authoritative SI poll; add deterministic simulation state digest & content-free synthetic CI guest. Run **dual-run determinism gate** (`RecordingInputSource` across varying renderer, 1×/4×/8× scale, audio backend, and host load → identical digests). Ship **Input Flight Recorder & bug-report bundle** (`{manifest, policy IDs, boot save snapshot, ordinal-stamped Simulation changes, input log}`) + opt-in **Debug tab** (`Knobs`). Ship **agent-accessible `fn64-inspect` CLI** emitting structured JSON for RDP/DL step dumps, TMEM textures, RDRAM memory watches, and projection/HUD matrix candidate scanning. | Content-free synthetic guest + local WM2000 dual-run gate produce byte-identical digests; flight-recorder bundle replays deterministically on a fresh process; `fn64-inspect` recovers WM2000's known projection (`0x80030B40`) & HUD hooks automatically in a regression test. |
| **Stage 5: Dedicated `fn64-relay`, Lockstep Transport & Netplay Lobby UI** | Safe, cheap internet + LAN multiplayer | Implement versioned lockstep transport (WebSocket relay + Direct LAN behind one trait; no UDP hole punching). Build dedicated, game-blind **`infra/fn64-relay`** (Cloudflare Workers + Durable Objects WS, separate from `aki-web-game`, strict per-IP/room/payload/TTL/token/IPv6 caps) + **`fn64-relay-local`** Rust WS mirror for CI/LAN/self-hosting. Handshake binds typed policy IDs (RDP retirement, audio, widescreen digest, boot-context, declarative `Simulation` flags) + **host-pushed in-memory save** (never overwriting local save). Define session pause & audio silence/fade during `Missing` waits. Ship **Netplay Host/Join tab** (Room Code, Direct IP, configurable `--relay-url` / `[netplay] relay-url`, delay shown in **ms**, RTT/waiting banner, desync replay export, **mid-match controller port handoff**, and boot-from-start replay spectating). | Multi-process tests (isolated `--profile-dir`) through `fn64-relay-local` + fault-injecting proxy (latency, jitter, loss, reorder, disconnect): identical state digests & VI hashes, handshake rejection on mismatch, loud desync trap on 1-bit fault, port handoff without desync, multi-room memory-bound soak; gated on ≥1.0× realtime. |

### Phase C — High-Leverage Recomp Extensions & Multi-Platform Library App

| Stage | Goal | Key Deliverables | Hard Exit Gate |
|---|---|---|---|
| **Stage 6: Visual & Audio Recomp Extensions (#1, #2, #3, #4, #5, #8)** | Modern native-port visual & audio suite | 1. **60 / 120 Hz transform interpolation** (`FrameRateTarget::{Native, Hz60, Hz120}`) + per-title interpolation hooks. 2. **HD Texture Replacement & async Texture Dumper** in `fn64-render-wgpu`. 3. **Generalized HUD Anchoring** (`16:9` & `21:9` ultrawide). 4. **Composable WGSL post-processing chain** (MSAA, FXAA, sprite smoothing, VI de-blur, CRT, integer scale, HDR). 5. **Per-title Draw-Distance / LOD / Fog hooks**. 6. **Custom Soundtrack / Music Pack override hook** + Music/SFX balance. | Dual-run determinism gate confirms all `Presentation` extensions produce byte-identical simulation digests against baseline; frozen-field visual parity & GPU frame-time budget tests pass. |
| **Stage 7: Community Tools & Advanced Agent Authoring (#10, #11)** | Replays, video export, Rich Presence, agent discovery loop | **Offline frame-perfect MP4/WebM video exporter** from Flight Recorder logs; live **N64 Controller Input Overlay**; read-only RDRAM watchers for **Discord Rich Presence**; expand `fn64-inspect` with interactive RDRAM diffing & MCP/JSON-RPC server bridge so agents can drive live sessions to author new `TitlePlugin` profiles. | Deterministic replay→video export test; input overlay + Rich Presence smoke tests; agent-driven `fn64-inspect` end-to-end test. |
| **Stage 8: Multi-Title Library App, In-Process Teardown & Mobile/TV/Web Hosts (#12)** | One `fn64` app across desktop, mobile, TV, and Web | Implement clean **in-process session teardown & reset** in `fn64-abi`/`fn64-runtime` (zero leaked threads/singletons). Build **Multi-Title Library UI** over `TitlePlugin` registry. Extract `fn64-app` core + thin native hosts: shared **iOS + tvOS** Swift/MetalKit `XCFramework` (with LAN web-upload ROM intake for Apple TV Library app), **Android** `GameActivity`/`cargo-ndk` APK, and **Web** R&D (non-`corosensei` `OSThread` backend + WebGPU worker sharing `fn64-relay`). Finalize **`fn64-pack`** CLI across targets. | In-process Title A → Library → Title B switch leaks zero threads/state; clean-IP build-gate passes on every target; smoke boot + gamepad navigation on iOS Simulator / tvOS / Android Emulator. |
| **Stage 9: Roadmap — Virtual `.mpk` Manager & Sandboxed Mod Manager (#7, #9)** | Power-user & modding ecosystem | Virtual multi-slot `.mpk` Controller Pak manager (import/export notes, Transfer Pak bridge) once `.mpk` fixtures exist; declarative `.fn64mod` load-order manager supporting in-memory BPS/IPS/xdelta ROM patches, asset overrides, and optional Wasm mod plugins. | Automated `.mpk` round-trip tests; BPS/IPS patch hash-binding & netplay handshake mismatch rejection tests. |
