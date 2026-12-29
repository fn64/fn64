# fn64

[fn64](https://fn64.app) is a clean-room Rust desktop app for playing your own N64 games.
It supports static ahead-of-time (AOT) recompilation, four-player online rooms and voice chat.
The code is available under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
fn64 ships no ROMs, BIOS files or game assets.

## Quickstart

### Install from source

Install Git and [rustup](https://rustup.rs/). The checkout [pins Rust 1.100.0](rust-toolchain.toml).
For the native installer, you’ll also need Bash, Python 3 and several GB of free disk space.

- **macOS** — Install the Xcode Command Line Tools with `xcode-select --install`. Build from source today. Apple Developer ID signing and DMG notarization are pending.
- **Linux** — Install a C/C++ toolchain, pkg-config and ALSA, udev, Vulkan, Wayland and X11 development libraries. [Debian and Ubuntu packages](#linux-packages) are listed below.
- **Windows** — In Visual Studio Build Tools, select **Desktop development with C++** for MSVC and the Windows SDK. Use the Cargo build below.

On macOS or Linux, run the [native installer](scripts/install-desktop-app.sh) from a clean Git checkout.

```sh
git clone https://github.com/fn64/fn64.git
cd fn64
./scripts/install-desktop-app.sh
~/.local/bin/fn64-preview
```

Drop a local `.z64`, `.n64` or `.v64` file or a single-game ZIP onto the library window.
During play, press **F1** to open the Quick Drawer for **Game Volume**, **Mute** and full **Settings**.
**Instant Play** runs the game dynamically. The installer also adds the **Native** engine.
It normally compiles before play. To play while it builds, [enable background compilation](docs/SETTINGS.md#launching).
The finished build runs on your next launch.

For **Instant Play only** on any of the three systems, run `cargo build --release -p fn64-shell`
from the checkout. Open `target/release/fn64` (`target\release\fn64.exe` on Windows).

For a bug report, choose **Export Diagnostic Zip** in the **F1** Quick Drawer
or full **Settings**. The window shows where the file was saved. You decide
whether to share it. See [what the report contains](docs/RELEASE-DESKTOP.md#local-diagnostic-reports).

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

### Save a clip

Instant replay is off by default. Turn it on with `--instant-replay` or in
**Display & Latency**. With replay on, **F9** saves a clip. With replay off,
**F9** loads a state. You can also use **F10** when unbound or choose
**Save Last 15s Clip** in the Quick Drawer. The clip includes up to 15 seconds
of gameplay at up to 320x240 and 15 fps with 48 kHz stereo audio.

Saving requires `ffmpeg` on PATH with libx264 and AAC support. Wait for the
save notice before quitting or turning off replay. Either action cancels an
unfinished export. Find the MP4 in `screenshots/` or your `--screenshot-dir`.

## Status and capabilities

The v0.1.0 preview has separate checks for boot, play and online synchronization.

- [Compatibility](docs/COMPATIBILITY.md) covers 317 titles verified through deterministic boot. In a separate Stage D run, 295 of 336 images sustained an input-responsive loop. A moving menu can pass that test.
- [Online play](docs/NETPLAY.md#live-relay-verification) was verified with four peers across 22 games on `wss://relay.fn64.app` with zero reported desyncs. Cross-platform determinism remains unverified.
- [Hardware accuracy](docs/CI.md#hardware-test-suite) is measured with the pinned `n64-systemtest` suite. The [standard baseline](.github/ci/hardware-suite-baseline.json) passes 4,676 of 4,715 checks. The separate [exact-cache baseline](.github/ci/hardware-suite-exact-baseline.json) passes all 4,715. Normal play uses the standard cache behavior.

For online play, each player needs the same ROM revision. Open **Play Online** and select
**Public → Host Room** to list a game, or paste an invite into **Join** and select **Join Room**.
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
| ROM discovery and recompilation | `fn64-discover`, `fn64-discover-core`, `fn64-cpu-runtime-codegen`, `fn64-recomp` |
| Execution and audio | `fn64-session`, `fn64-boot-harness`, `fn64-abi`, `fn64-runtime`, `fn64-cpu-runtime`, `fn64-audio` |
| Rendering | `fn64-render`, `fn64-render-ir`, `fn64-render-wgpu`, `fn64-render-reference`, `fn64-render-rt64` |
| Online play | `fn64-net`, `fn64-relay-local` |
| Diagnostics and inspection | `fn64-diag`, `fn64-inspect`, `fn64-timing-trace`, `fn64-diff` |
| Verification | `fn64-certification`, `fn64-release-harness`, `fn64-render-conformance`, `fn64-rt64-characterization` |

</details>
