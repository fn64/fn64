# fn64

[fn64](https://fn64.app) is a clean-room Rust desktop app for playing your own N64 games.
It supports static ahead-of-time (AOT) recompilation, four-player online rooms and voice chat.
The code is available under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE);
see [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt) for bundled data, font, and crate notices.
fn64 ships no ROMs, BIOS files or game assets.
Recompiled and `--romless` bundles contain recompiled game code and are for personal use only; do not redistribute them.

## Quickstart

### Install from source

Install Git and [rustup](https://rustup.rs/). The checkout [pins Rust 1.100.0](rust-toolchain.toml).
For the native installer, you also need Bash, Python 3, and several GB of free disk space.
Preview builds remain draft and unsigned, and packaged desktop previews provide
**Instant Play** only. Build from source on macOS or Linux for the **Native AOT**
recompiler (Windows Native AOT and Path B JIT are in progress). Save states do
not carry across different fn64 versions; battery saves are preserved.

- **macOS:** Install the Xcode Command Line Tools with `xcode-select --install`. Apple Developer ID signing and DMG notarization are pending.
- **Linux:** Install a C/C++ toolchain, pkg-config, and ALSA, udev, Vulkan, Wayland, and X11 development libraries. [Debian and Ubuntu packages](#linux-packages) are listed below.
- **Windows:** In Visual Studio Build Tools, select **Desktop development with C++** for MSVC and the Windows SDK, then use the Cargo build below.

On macOS or Linux, run the [native installer](scripts/install-desktop-app.sh) from a clean Git checkout.

```sh
git clone https://github.com/fn64/fn64.git
cd fn64
./scripts/install-desktop-app.sh
~/.local/bin/fn64
```

Drop a local `.z64`, `.n64`, or `.v64` file or a single-game ZIP onto the library window.
The installer adds the **Native** engine alongside **Instant Play** (which runs games dynamically).
Interactive launches default to `play-while-building`: you play on Instant Play right away while
Native compiles in the background, and use Native on the next launch. Pass `--build-first` or
disable [Play while building](docs/SETTINGS.md#launching) to wait first.

Interactive desktop launches default to `Auto` HD 3D internal resolution, with a 1-click
**Remaster** preset in **Display & Latency**. Headless, capture, and test runs stay at `1x`.

During play, **F1** opens the Quick Drawer for **Game Volume**, **Mute**, and full **Settings**.
**Esc** exits fullscreen first, otherwise toggles the Quick Drawer (matching **F1**), and
never silently quits a game or drops an online seat. Quitting an active online match prompts
for confirmation.

For **Instant Play only** on any of the three systems, run `cargo build --release -p fn64-shell`
from the checkout. Open `target/release/fn64` (`target\release\fn64.exe` on Windows).

For a bug report, choose **Export Diagnostic Zip** in the **F1** Quick Drawer
or full **Settings**. The window shows where the file was saved. You decide
whether to share it. See [what the report contains](docs/RELEASE-DESKTOP.md#local-diagnostic-reports).

### Free open-source games

Home includes a curated Free Games shelf (**Try Free Open-Source Games** on an empty
library, or **+ Free Games** in Library). Nothing is fetched on startup until you click it.
Downloads stream over allowlisted GitHub HTTPS and verify SHA-256 before entering the
shared ROMs folder. See [first run and offline play](docs/RELEASE-DESKTOP.md#first-run-and-offline-play).

### Open a single-game ZIP

Drop a ZIP on Home, add its folder to the library, or run `fn64 game.zip`.
The archive must contain exactly one `.z64`, `.v64`, or `.n64` file. Safe
sidecars are ignored. A lone unnamed or `.rom` member no longer qualifies.
Standalone raw `.rom` files still work with `--rom`.

The library checks Stored and Deflate archives in memory before listing them.
It accepts up to 129 MiB on disk, 256 entries, a 2 MiB directory, 128 MiB per
file, 160 MiB total declared output and 100:1 expansion. Encrypted, split and
ZIP64 archives, links and unsafe paths are rejected. The original archive
stays in place. Its filename supplies the display title and adjacent cover
path. Equivalent raw and archived copies share one library entry, cover key,
save and state identity, online match digest and native cache key through
SHA-256 of the normalized big-endian image.

### Saves and cross-emulator migration

`fn64 saves show`, `import`, and `export` inspect and convert battery saves and
Controller Paks across RetroArch `.srm`, Project64, Mupen64Plus, Ares, EverDrive,
and SummerCart64. Home and the Quick Drawer include **Show Save Files** and a
per-game **Save Chip** selector. See [save conversion](docs/CLI-RECOMP.md#convert-battery-saves)
and [cartridge saves](docs/SETTINGS.md#cartridge-saves).

### ROM hacks, mod profiles, and texture packs

`--patch` (`.bps`/`.ips`) and pinned `--mod-profile` patches (including `.xdelta`
and VCDIFF) compile into isolated Native AOT cache entries
(`aot-cache/<derived-sha256>`) without touching the base ROM. `fn64 mod init` and
`fn64 mod validate` scaffold and check profiles, and `--isviewer` streams homebrew
debug output to stdout offline.

`--dump-textures <dir>` exports RT64 v5 original tiles, and `--watch-textures`
hot-reloads local PNG or KTX2 overrides live during wgpu play. See
[mod profiles](docs/MOD-PROFILES.md#author-and-validate-a-profile),
[CLI tooling](docs/CLI-RECOMP.md#edit-hd-textures-during-play), and
[live texture workshop](docs/TEXTURE-IMPORT.md#live-texture-workshop).

### Cheats

GameShark codes (including `50` repeaters and offline `88`/`89` GS-button codes)
run offline per game at VI boundaries. Online rooms default to **Cheats: Off**;
only the host can enable deterministic host-synced cheats in the lobby, which
rejects `88`/`89` and code-patching opcodes. Every guest sees the exact active
cheat names and must confirm before joining or starting. See
[online cheats](docs/SETTINGS.md#online-cheats) and [memory rules](docs/MEMORY-RULES.md).

### Save a clip

Instant replay is off by default. Turn it on with `--instant-replay` or in
**Display & Latency**. With replay on, **F10** (when unbound) or
**Save Last 15s Clip** in the Quick Drawer saves up to 15 seconds of gameplay
at up to 320x240 and 15 fps with 48 kHz stereo audio. **F9** stays Load State.

Saving requires `ffmpeg` on PATH with libx264 and AAC support. Wait for the
save notice before quitting or turning off replay. Either action cancels an
unfinished export. Find the MP4 in `screenshots/` or your `--screenshot-dir`.

## Status and capabilities

The v0.1.0 preview has separate checks for boot, play and online synchronization.

- [Compatibility](docs/COMPATIBILITY.md) covers 317 titles verified through deterministic boot. In a separate Stage D run, 295 of 336 images sustained an input-responsive loop. A moving menu can pass that test.
- [Online play](docs/NETPLAY.md#live-relay-verification) was verified with four peers across 22 games on `wss://relay.fn64.app` with zero reported desyncs. Cross-platform determinism remains unverified.
- [Hardware accuracy](docs/CI.md#hardware-test-suite) is measured with the pinned `n64-systemtest` suite. The [standard baseline](.github/ci/hardware-suite-baseline.json) passes 4,676 of 4,715 checks. The separate [exact-cache baseline](.github/ci/hardware-suite-exact-baseline.json) passes all 4,715. Normal play uses the standard cache behavior.

For online play, each player needs the same ROM revision. Open **Play Online** and select
**Public -> Host Room** to list a game, or paste an invite into **Join** and select **Join Room**.
Voice starts muted. The room uses Native only when all players
have matching eligible builds. Otherwise everyone uses Instant Play.

See [Settings and command-line options](docs/SETTINGS.md) for controls, saves, display options
and recording. See [Desktop releases](docs/RELEASE-DESKTOP.md) for packaging and signing status.

### Linux packages

```sh
sudo apt install build-essential pkg-config git python3 libasound2-dev libudev-dev \
  libvulkan-dev libwayland-dev libxkbcommon-dev libx11-dev libxi-dev libxrandr-dev
```

### Updating a native install

The installer builds the app and engine for this CPU. Keep the pinned Rust toolchain and
linker installed for future game builds. After updating the checkout, rerun the installer
to give the new app its matching engine.

## Contributing

Start with [CONTRIBUTING.md](CONTRIBUTING.md) and the [clean-room rules](docs/CLEAN-ROOM.md).
Use the [security policy](SECURITY.md) to report vulnerabilities privately.
The [design](docs/DESIGN.md), [roadmap](docs/ROADMAP.md) and [release gate](docs/RELEASE-GATE.md)
explain how the project fits together and what remains open.

<details>
<summary>Workspace crates by purpose</summary>

| Area | Crates |
| --- | --- |
| Desktop, library and input | `fn64-shell`, `fn64-app`, `fn64-ui`, `fn64-title`, `fn64-rom-intake`, `fn64-extension-host` |
| Save format | `fn64-save-format` |
| ROM discovery and recompilation | `fn64-discover`, `fn64-discover-core`, `fn64-cpu-runtime-codegen`, `fn64-recomp` |
| Execution and audio | `fn64-session`, `fn64-boot-harness`, `fn64-abi`, `fn64-runtime`, `fn64-cpu-runtime`, `fn64-audio` |
| Rendering | `fn64-render`, `fn64-render-ir`, `fn64-render-wgpu`, `fn64-render-reference`, `fn64-render-rt64` |
| Online play | `fn64-net`, `fn64-relay-local` |
| Diagnostics and inspection | `fn64-diag`, `fn64-inspect`, `fn64-timing-trace`, `fn64-diff` |
| Verification | `fn64-certification`, `fn64-release-harness`, `fn64-render-conformance`, `fn64-rt64-characterization` |

</details>
