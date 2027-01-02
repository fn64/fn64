# Desktop release packaging for v0.1.0

[fn64.app](https://fn64.app) is live. For now, [build from source](../README.md#install-from-source)
on macOS while Apple Developer ID signing and notarization are pending.
The portable packages below provide compatibility fallback only (no bundled native compiler). The [source installer](../scripts/install-desktop-app.sh)
also builds the local Native engine and installs a standalone executable at
`~/.local/bin/fn64`. It does not register a macOS URL handler.
Paste invites into **Multiplayer → Join**.

## Players and cover art

The profile chip opens **Your Profile**. Choose a player or add one, edit the
name, avatar and accent, then save to switch. The household shares games, added
folders, covers, native engines and compiled games. Each player has separate
saves, states, favorites, recent games and settings. Rooms start with the
saved name. A host plays from the same player's saves shared at match start.
Guests use temporary copies of those saves. The original player keeps the
existing directories. An explicit `--profile-dir` confines the installation.

**Fetch Box Art Automatically** in Home settings defaults on per player.
The shell downloads the index from `https://fn64.app/art/index.json` and
matches identifiers locally. After 24 hours, the shell tries to refresh
the index and keeps the last working copy if the request fails. The shell
requests only the index and matching image URLs. Custom covers, adjacent images and cached art take precedence.
When no art exists, offline play can supply a nonblank frame as a thumbnail.
Reset Cover removes the shared override. Local PNG works directly. The
macOS picker also supports JPEG, WebP and HEIC through the system converter.

## Local diagnostic reports

Choose **Export Diagnostic Zip** in the **F1** Quick Drawer or full **Settings**,
including before play. The shell saves a new file in the active player's
`bug-reports` folder and displays its path. No recorder, debug mode or network
connection is required. The shell never uploads the report. Review it before
attaching it to a public issue.

The archive is limited to 1 MiB. Its four entries contain only selected facts.

- `build.json` gives the package version, build features, OS and architecture,
  plus the engine revision when it matches the build commit.
- `runtime.json` gives the engine and renderer, display settings, GPU backend,
  device type and numeric vendor and device IDs, and controller family.
- `controllers.json` shows connection and rumble status for each of four ports.
- `events.jsonl` holds up to 256 event codes from the last 60 seconds of this
  process, with relative times. An empty event list is valid.

The report excludes raw logs, paths, game names and identifiers, device names,
network addresses, room and invite details, chat, input values, saves and images.
The separate debug flight recorder bundle can contain game and replay data.

## First run and offline play

Check input with the keyboard or a connected gamepad, then select **Add Games
Folder…** or drop a game. Stick calibration appears for analog controllers.
Home shows the selected game above the library. Use **Settings** for automatic
cover lookup, native builds and auto-save.

First-time users with zero local ROMs can also choose **Try Free Open-Source
Games** (or **+ Free Games** in Library) to browse a curated open-source
catalog at `https://fn64.app/homebrew/index.json` on demand. No catalog
requests happen at startup; each download streams over HTTPS from pinned GitHub
hosts and verifies SHA-256 before moving into the shared ROMs folder.

**Quick Launch** tries to restore the last verified title snapshot for this
game and player. It checks the simulation protocol, connected controller ports
and saved progress before applying it. Without a usable snapshot the game
starts from the beginning, muted and at increased speed for up to 600 fields
or ten seconds. Sustained controller polling and a visible picture are a
heuristic for reaching the title. Input ends acceleration immediately.

Use **…** for **Cold Boot** to start from the beginning at normal speed or
**Manage Saves** to open the Saves drawer. Online matches, input recording,
playback and loading a save bypass Quick Launch. Its snapshot is separate
from auto-save and manual slots. Saving to an occupied manual slot requires
a second save request for the same slot within five seconds.

## 3-platform preview release

Run [Desktop preview release](../.github/workflows/release-preview.yml) manually
on GitHub Actions (`workflow_dispatch`) to build and audit unsigned preview
archives for `aarch64-apple-darwin` (`fn64-macos-arm64.dmg`),
`x86_64-pc-windows-msvc` (`fn64-windows-x64.zip`), and
`x86_64-unknown-linux-gnu` (`fn64-linux-x64.tar.gz`).

The workflow defaults to `tag: preview`, `draft: true`, and `prerelease: true`
so maintainers can test the downloads before publishing the GitHub Release.
Each platform job runs with `contents: read`, scrubs linked-game and `FN64_*`
environment variables, remaps Rust and native C/C++ build paths, audits the
staged payload before archiving, and uploads its archive for the final
`publish` job (`contents: write`, `id-token: write`, `attestations: write`).
The Linux preview job is pinned to `ubuntu-22.04` (glibc 2.35) for Steam Deck,
Debian 12+, and Ubuntu 22.04+ compatibility. The `publish` job writes sorted
`SHA256SUMS.txt`, appends sizes and SHA-256 digests to the workflow summary,
attests SLSA build provenance for the archives via
`actions/attest-build-provenance@v2` (verifiable with
`gh attestation verify <archive> --repo fn64/fn64`), and creates or updates the
target release with `--clobber`. Because this repository is public, any
signed-in GitHub user can download workflow run artifacts while retained.
GitHub-hosted runners do not carry the private title denylist, so hosted
`draft: true` builds emit an explicit preview warning and record
`denylist_audited=false`. Dispatching `draft: false` fails closed in both the
build jobs and `publish` unless the private title denylist audit actually ran
and passed for all three platforms; publish a draft release only after local
denylist verification against the exact checksummed assets.

Every desktop archive ships `THIRD-PARTY-NOTICES.txt` (generated and checked by
[scripts/generate-third-party-notices.py](../scripts/generate-third-party-notices.py))
alongside `LICENSE-MIT`, `LICENSE-APACHE`, `LICENSE-ares`, and the bundled UI
font `OFL-*.txt` files. Generated release notes state that packaged previews
provide compatibility fallback only (Native AOT currently requires a source install on
macOS or Linux; Windows Native AOT and Path B JIT are in progress), explain
macOS Gatekeeper and Windows SmartScreen first-run steps, state the Linux
`glibc >= 2.35` floor, note that save states do not carry across versions while
battery saves are preserved, and include SHA-256 and provenance verification
commands.

### Linux x64 preview

[The Linux packager](../scripts/package-linux.py) checks the ELF64 little-endian
`x86_64` header and enforces a maximum `GLIBC_2.35` symbol version floor from
`.gnu.version_r`, verifies `--print-build-info` reports explicit null
`linked_title`, exact git HEAD `engine_revision`, and `runtime-rom`, stages `fn64` (`0755`),
`README.txt`, `THIRD-PARTY-NOTICES.txt`, both fn64 licenses, the cartridge
accessory data license and three font licenses (`0644`), and runs the shared
content-free allowlist, host-path and private title-denylist audits. It writes a
deterministic `.tar.gz` with sorted entries, zeroed tar/gzip timestamps and
ownership, and reads the archive back byte for byte before replacing the output
path. [Its unit tests](../scripts/test-package-linux.py) cover clean packaging,
permissions, determinism, `THIRD-PARTY-NOTICES.txt` lock verification, missing
binaries, invalid ELF headers, glibc version-floor enforcement, host-path leaks,
denylist rejections, and `release-preview.yml` workflow safety invariants.

## Windows x64 preview

Run [Windows x64 desktop preview](../.github/workflows/release-windows.yml) manually
on GitHub Actions. It targets `x86_64-pc-windows-msvc` only. Leave `upload`
unchecked (the default) for verification. The job summary reports the audited
zip's SHA-256 and size in bytes even when the zip stays on the runner.

**Any signed-in GitHub user can download an uploaded zip** because this
repository is public. Enable `upload` only when the build is cleared for
distribution. To run an uploaded build, verify `fn64-windows-x64.zip` against
`SHA256SUMS.txt` (`Get-FileHash fn64-windows-x64.zip -Algorithm SHA256`),
extract all files, and open `fn64.exe`. If Windows Defender SmartScreen prompts
on this unsigned preview, choose **More info -> Run anyway**. Choose a local
image or drop it onto the home window. The unsigned build provides compatibility fallback
only and includes no installer or game data.

[The release build](../scripts/build-windows.py) uses `-Ctarget-feature=+crt-static`
and remaps source paths for both Rust and native code. Native dependencies
use `clang-cl` with `-ffile-prefix-map` so C and C++ `__FILE__` strings omit
the build paths. The maps cover long names and the 8.3 aliases returned by
Windows, including the short source directory used by `aws-lc-sys`.
The linker records only the PDB basename.

The packager reads the PE import and delay-load directories
and refuses VCRUNTIME, MSVCP and api-ms-win-crt dependencies before trying
to run the executable, even if the builder has those DLLs installed.

The first run must pass the Windows workspace check, actual write-watch lifecycle
and mutation tests, picker tests, recorded observations and fresh-process replay.
It must link the release binary, run the staged binary with `--print-build-info`,
then audit and verify the zip regardless of `upload`. Cross-checking from
macOS exercises none of the Windows system calls.

[The packager](../scripts/package-windows.py) checks the x64 GUI header, requires
explicit null linked title, exact git HEAD engine revision, and the runtime-ROM feature,
and reuses the macOS file, host-path and private name audits. It stages the executable,
`README.txt`, `THIRD-PARTY-NOTICES.txt`, both fn64 licenses,
the cartridge accessory data license and three font licenses. A host-path failure reports counts by staged
file, PE section, encoding and path category without printing path values.
The zip is read back and compared byte for byte
with that set. The hosted runner has no private denylist. Only an unsigned
`--ci-preview` on Actions can proceed with a warning when it is absent. A hit
always fails. Recheck with the private list before distribution. These checks
do not compare against any private image bytes.

On a clean x64 PC without a development toolchain, verify DLL availability,
console-free launch, picker cancellation and selection from a Unicode path,
drag and drop, relaunch, DX12 presentation, WASAPI, keyboard and controller,
and exit. Compare a fixed input recording and checkpoints with default write
watch and with `FN64_MPROTECT_BARRIER=0`. Measure boundary cost on the same
machine before claiming a speedup.

## macOS Apple silicon

The following sections cover the portable, content-free `fn64.app` and `.dmg` for Apple silicon (`aarch64-apple-darwin`).

## Boundary: Desktop App vs. Per-Game Bundles

`fn64.app` is the content-free desktop shell (`CFBundleIdentifier`: `app.fn64.desktop`, default `runtime-rom` feature, compatibility fallback only, no linked title, no embedded ROM). Only linked builds support the scripted field-capture flag, environment variable and configuration key.

Per-game bundles are built separately by [`scripts/package-macos-game.py`](../scripts/package-macos-game.py) (`CFBundleIdentifier`: `org.fn64.game.<sha256>`). The two pipelines **never** share an output directory:

- `scripts/release-desktop.sh` defaults to `<build-root>/desktop-release/<version>/`.
- [`scripts/package-desktop-app.py`](../scripts/package-desktop-app.py) explicitly refuses to write into any `--output-dir` that already contains a per-game `.app` bundle (`org.fn64.game.*`).

## Bundle Metadata Notes

- **Publisher & copyright metadata (`Magic Factory, LLC`)**: `Info.plist` sets `NSHumanReadableCopyright` to `Copyright © 2026-2027 Magic Factory, LLC` and `CFBundleGetInfoString` to `fn64 <version>, Copyright © 2026-2027 Magic Factory, LLC`.
- **Minimum OS (`LSMinimumSystemVersion`: `13.0`)**: macOS 13 Ventura is the Apple silicon baseline for the current `wgpu` 30 (Metal 3), `winit` 0.30, and `objc2` stack without maintaining legacy macOS 11/12 fallbacks.
- **Room invites** — `CFBundleURLTypes` registers the `fn64` scheme for macOS URL events. The shell also accepts `fn64://join/...`, legacy `fn64://room/...`, and `https://fn64.app/join/...` as bare launch arguments or with `--room-invite`. All open Invite Preflight. Modern links carry secrets in the fragment, and a custom relay requires explicit confirmation before joining.
- **Microphone / voice chat & zero-JIT posture** — `Info.plist` declares `NSMicrophoneUsageDescription`. Both ad-hoc and Developer ID signatures request only `com.apple.security.device.audio-input` for optional online room voice chat and explicitly omit `com.apple.security.cs.allow-jit`. Capture defaults to muted until the user unmutes or holds Push-to-Talk. Before assembling a bundle, [`scripts/package-desktop-app.py`](../scripts/package-desktop-app.py) runs a crate-name denylist firewall against `cargo tree --locked -p fn64-shell --target aarch64-apple-darwin --edges no-dev` across both default features and `--all-features` (also runnable standalone with `python3 scripts/package-desktop-app.py --check-zero-jit` and verified in [`scripts/test-package-desktop-app.py`](../scripts/test-package-desktop-app.py)). Matching normalizes crate names to lowercase with `_` converted to `-` and enforces crate-name boundaries against JIT compiler/emitter families (`cranelift`, `dynasm`/`dynasmrt`, `wasmtime`, `wasmer`, `inkwell`, a conservative `llvm`/`llvm-*` prefix ban, `iced-x86`, `keystone`, `asmjit`, `sljit`, `gccjit`/`libgccjit`, `xbyak`, and standalone `jit` segments) without flagging unrelated crates such as `windows_x86_64_gnullvm`, `iced`, `jitter`, or `fn64-cpu-runtime-codegen`.

## How to Build

### Unsigned (Ad-Hoc) Dry-Run Build

Run from a clean git checkout on Apple silicon macOS:

```bash
scripts/release-desktop.sh --dry-run --version 0.1.0
```

What this does:

1. Verifies the git working tree is clean and the output directory is safe.
2. Builds `fn64` for `aarch64-apple-darwin` through [`scripts/cargo-slot.sh`](../scripts/cargo-slot.sh) with linked-game and native-CPU environment variables stripped, `FN64_BUILD_SHA` and `FN64_AOT_CACHE_REVISION` stamped to git HEAD, and `CARGO_ENCODED_RUSTFLAGS` (`--remap-path-prefix`) and `CFLAGS`/`CXXFLAGS` (`-ffile-prefix-map`) remapping Cargo home, rustup home, repo root, target dir, and builder home paths.
3. Asserts from `build.log` that the exact `--crate-name fn64` binary was compiled with zero `-Ctarget-cpu=native` flags.
4. Runs the v1 zero-JIT `cargo tree --locked` dependency firewall and stages `fn64.app` (with `Magic Factory, LLC` publisher/copyright metadata in `Info.plist`) and `fn64-<version>-macos-arm64.dmg` via [`scripts/package-desktop-app.py`](../scripts/package-desktop-app.py) in a temporary directory, ad-hoc signed with `codesign --force --sign - --entitlements entitlements.plist` so Apple silicon can execute it locally.
5. Verifies `fn64.app/Contents/MacOS/fn64 --print-build-info` reports `linked_title: null`, `engine_revision` matching git HEAD, and `"runtime-rom"` in `features`.
6. Scans every file in `fn64.app` and fails if any builder home directory, username-in-path, or repo root path leaked into the bundle.
7. Runs [`scripts/clean-ip-bundle-audit.py`](../scripts/clean-ip-bundle-audit.py) (`--content-free`, enforcing an exact allowlist of bundle files plus `Contents/MacOS/fn64`, and optionally `--rom <PATH>` if `--audit-rom <PATH>` is passed) and requires exit code 0.
8. Runs the private title-denylist string check (reusing [`scripts/lint-clean-room-names.py`](../scripts/lint-clean-room-names.py)'s loader, reporting only the match count and never any string): warns clearly on `--dry-run`, and fails closed (refuses missing denylist or non-zero matches) on a real release.
9. Promotes `fn64.app` and the `.dmg` into `--output-dir` only after every check passes; on any failure, nothing is left in `--output-dir`.

Pass `--force` to replace existing artifacts in `--output-dir`, or `--version <X.Y.Z>` to override the workspace version from [`Cargo.toml`](../Cargo.toml). There is no upload or publish step in this script.

### Embedded source and font checks

WGSL comments ship in the executable. After editing comments in the combined
fragment shader, compare the non-comment source and refresh the exact byte
count and both hashes in `shader_manifest.rs` using the ignored
`triangle_pipeline_fragment_fixture_freeze_prints_digests` test. The freeze
continues to cover every byte submitted to the GPU.

The bundle scan discounts one four-byte ID match at offset 167286 in the
`glyf` table of `epaint_default_fonts` 0.36.1's `Hack-Regular.ttf` only when
all 309408 bytes match the SHA-256 pinned in the packager. A changed or
truncated font receives no exemption. Every other match still counts,
including any title in the same printable run. The packaging tests use the
locked font from the local Cargo registry.

### Signed and Notarized Release Build (Deferred Until Company Developer ID Is Active)

Once the `Magic Factory, LLC` Apple Developer ID Application certificate (`Developer ID Application: Magic Factory, LLC (<TEAMID>)`) is installed in the release machine's keychain and a `notarytool` keychain profile is stored via `xcrun notarytool store-credentials`:

```bash
scripts/release-desktop.sh --version 0.1.0 \
  --sign-identity "Developer ID Application: Magic Factory, LLC (<TEAMID>)" \
  --team-id "<TEAMID>" \
  --notary-profile "<notarytool-keychain-profile>"
```

Without `--dry-run`, the script requires all three arguments and refuses loudly if any are missing. It explicitly rejects any `Apple Development:` identity so a personal development certificate can never be used or fallen back to by accident.

## What Is Currently Unsigned

The dry run produces local test artifacts only.

- `fn64.app` is **ad-hoc signed** (`codesign -s -`) only. Apple silicon requires at least an ad-hoc signature to launch a binary.
- `fn64.app` does **not** carry a Developer ID Application signature, hardened runtime flag, Apple timestamp, notarization ticket, or stapled ticket.
- The `.dmg` is unsigned and unnotarized.
- The Developer ID sign/notarize/staple code path in [`scripts/package-desktop-app.py`](../scripts/package-desktop-app.py) is implemented and argument-validated, but has not been executed end to end against Apple's notary service yet.

## What a Tester Sees on First Open (Unsigned Build)

For normal use, build from a clean checkout with `./scripts/install-desktop-app.sh`.
Keep the ad-hoc DMG for internal testing until the signed release passes verification.

On macOS 15 and later, copy the test app into Applications and try to launch it.
If Gatekeeper cannot verify the developer, first verify the origin and integrity
of the test build. Only for a trusted copy, follow [Apple’s instructions](https://support.apple.com/en-us/102445)
and choose **System Settings → Privacy & Security → Open Anyway**, then confirm
the prompt. Stop if macOS reports damage or malware.

## What Changes Once Signing Works

When built with `--signing developer-id` (the default without `--dry-run`):

1. `fn64.app` is signed with `--options runtime --timestamp --entitlements entitlements.plist` carrying `com.apple.security.device.audio-input` (`<true/>`) for optional online room voice chat (no JIT entitlement is requested).
2. `codesign --verify --deep --strict` validates the bundle signature.
3. `fn64.app` is zipped with `ditto`, submitted to Apple via `xcrun notarytool submit --wait`, stapled with `xcrun stapler staple`, validated with `xcrun stapler validate`, and checked with `spctl --assess --type execute --verbose`.
4. The `.dmg` is built from the stapled `fn64.app`, signed with the same Developer ID identity, submitted to `notarytool`, stapled, and validated.
5. On a second Mac, download the DMG in a browser, drag `fn64.app` to Applications and confirm that it opens without a Gatekeeper override.

## Build Info Inspection

Any packaged or local `fn64` binary prints its build metadata as JSON:

```bash
fn64 --print-build-info
```

Expected fields when the workspace version is `0.1.0` and the build is a
release-packaged desktop build stamped to git HEAD (unstamped local `cargo build`
builds report `"engine_revision": null`).
The packaging flag `--version` sets the bundle version. Verify the compiled version
separately before release.

```json
{
  "engine_revision": "<40-char git HEAD SHA>",
  "features": [
    "runtime-rom"
  ],
  "linked_title": null,
  "version": "0.1.0"
}
```

## Native AOT Layer 1 & Layer 2 CI Packs

Native AOT splits downloadable assets into two independently cached layers so
app updates never re-download the pinned Rust compiler toolchain:

- **Layer 1 (per fn64 release revision `<rev>`):** packaged by
  [`scripts/package-aot-layer1.py`](../scripts/package-aot-layer1.py) inside
  [`.github/workflows/release-preview.yml`](../.github/workflows/release-preview.yml)
  as deterministic `.tar.zst` archives (`PAX` tar, sorted entries, `uid=0`,
  `gid=0`, `mtime=0`, zero symlinks/hardlinks/traversal):
  - `aot-engine-<rev>-windows-msvc.tar.zst` (`x86_64-pc-windows-msvc`)
  - `aot-engine-<rev>-windows-gnullvm.tar.zst` (`x86_64-pc-windows-gnullvm`, built with `clang` + `lld` + UCRT `mingw-w64` link stubs)
  - `aot-engine-<rev>-macos-arm64.tar.zst` (`aarch64-apple-darwin`)
  - `aot-engine-<rev>-linux-x64.tar.zst` (`x86_64-unknown-linux-gnu`)
  - Internal layout: `aot-engine/<rev>/` containing `engine.json`
    (`fn64.aot-engine.v2` with relative `discover_bin`, `shell_jsonl`,
    `rlib_dir`, and `toolchain_root: null` / `toolchain_bin: null`),
    `fn64-discover[.exe]`, relativized `shell.jsonl`, `target/...` `.rlib`s,
    and `THIRD-PARTY-NOTICES.txt`.
  - Release manifest: `aot-engine-<rev>-manifest.json` (`schema: "fn64.aot-engine-packs.v1"`)
    and `aot-engine-<rev>-manifest.sha256`. Each `artifacts.<pack_id>` entry
    carries `pack_id`, `abi_lane`, `target_triple`, `os`, `arch`, `filename`,
    `sha256`, `size_bytes`, `uncompressed_bytes`, `file_count`, `extract_subdir`
    (`aot-engine/<rev>`), `engine_manifest_schema` (`fn64.aot-engine.v2`),
    `rustc_version`, and optional `url`.

- **Layer 2 (per `rust-toolchain.toml` compiler pin, e.g. `1.100.0`):** packaged
  by [`scripts/package-aot-layer2.py`](../scripts/package-aot-layer2.py) via the
  manual [`Layer 2 compiler toolchain packs`](../.github/workflows/release-toolchain-packs.yml)
  workflow (`workflow_dispatch`, unconditionally published as a draft prerelease
  so public release flips remain owner-only) when `rust-toolchain.toml` bumps:
  - `toolchain-1.100.0-windows-gnullvm.tar.zst` (self-contained `rustc` + `rust-std` + bundled `rust-lld.exe` + ZPL-2.1 `mingw-w64` UCRT link stubs; zero Visual Studio Build Tools or external `clang` required — `fn64-discover` links directly with `-C linker-flavor=ld.lld -C linker=<sysroot>/lib/rustlib/x86_64-pc-windows-gnullvm/bin/rust-lld.exe -C link-self-contained=yes`)
  - `toolchain-1.100.0-windows-msvc.tar.zst` (minimal `rustc` + `rust-std` for hosts with MSVC SDK)
  - `toolchain-1.100.0-macos-arm64.tar.zst`
  - `toolchain-1.100.0-linux-x64.tar.zst`
  - Internal layout: `toolchains/rustc-1.100.0-<target_triple>/` matching
    `setup_plan.rs`'s cached Layer 2 probe, plus `THIRD-PARTY-NOTICES.txt`.
  - Release manifest: `toolchain-1.100.0-manifest.json` (`schema: "fn64.aot-toolchain-packs.v1"`)
    and `toolchain-1.100.0-manifest.sha256`. Each `artifacts.<pack_id>` entry
    carries `pack_id`, `abi_lane`, `target_triple`, `os`, `arch`, `filename`,
    `sha256`, `size_bytes`, `uncompressed_bytes`, `file_count`, `extract_subdir`,
    `rustc_relpath`, `bundles_linker`, and optional `url`.

### Direct `https://fn64.app/aot/` Static Object Paths (Zero Redirects)

Both [`.github/workflows/release-preview.yml`](../.github/workflows/release-preview.yml)
and [`.github/workflows/release-toolchain-packs.yml`](../.github/workflows/release-toolchain-packs.yml)
pass `--base-url "https://fn64.app/aot"` when generating pack manifests, and the
packagers reject any `--base-url` or manifest `url` outside `https://fn64.app/aot/...`
on standard HTTPS port 443. The in-app installer
([`crates/fn64-shell/src/aot_manager/installer.rs`](../crates/fn64-shell/src/aot_manager/installer.rs))
pins `MANIFEST_ALLOWED_HOSTS` and `PACK_DOWNLOAD_ALLOWED_HOSTS` to `fn64.app`
with `max_redirects: 0`, so GitHub `/releases/download/...` HTTP 302 redirects
are rejected by design. GitHub draft prereleases retain the checksummed CI
archives and SLSA attestations; mirroring those files to the `fn64.app` static
origin (R2/CDN) with direct HTTP 200 responses and any public release flip remain
owner-only manual steps. The object paths under `https://fn64.app/aot/` match the
CI filenames 1:1:

- **Layer 1 (per 40-char commit `<rev>`):**
  - `https://fn64.app/aot/aot-engine-<rev>-manifest.json`
  - `https://fn64.app/aot/aot-engine-<rev>-manifest.sha256`
  - `https://fn64.app/aot/aot-engine-<rev>-linux-x64.tar.zst`
  - `https://fn64.app/aot/aot-engine-<rev>-macos-arm64.tar.zst`
  - `https://fn64.app/aot/aot-engine-<rev>-windows-gnullvm.tar.zst`
  - `https://fn64.app/aot/aot-engine-<rev>-windows-msvc.tar.zst`
- **Layer 2 (per pinned `rust-toolchain.toml` version `<ver>`, e.g. `1.100.0`):**
  - `https://fn64.app/aot/toolchain-<ver>-manifest.json`
  - `https://fn64.app/aot/toolchain-<ver>-manifest.sha256`
  - `https://fn64.app/aot/toolchain-<ver>-linux-x64.tar.zst`
  - `https://fn64.app/aot/toolchain-<ver>-macos-arm64.tar.zst`
  - `https://fn64.app/aot/toolchain-<ver>-windows-gnullvm.tar.zst`
  - `https://fn64.app/aot/toolchain-<ver>-windows-msvc.tar.zst`

### Clean-IP & Verification Commands

Every Layer 1 and Layer 2 pack ships `THIRD-PARTY-NOTICES.txt` (including
Section 7 notices for Rust `MIT OR Apache-2.0`, LLVM/LLD/Clang
`Apache-2.0 WITH LLVM-exception`, and `mingw-w64` UCRT link stubs `ZPL-2.1`) and
is audited by [`scripts/clean-ip-bundle-audit.py`](../scripts/clean-ip-bundle-audit.py)
(`--aot-layer1` / `--aot-layer2`) to forbid proprietary MSVC/Windows SDK files
(`link.exe`, `cl.exe`, `msvcrt.lib`, `ucrt.lib`, `kernel32.lib`), GPL-licensed
toolchain binaries (`gcc`, `ld.bfd`, GPL-only `libgcc*`), symlinks, and ROM
extensions:

```bash
# Audit staged trees
python3 scripts/clean-ip-bundle-audit.py --aot-layer1 --bundle <layer1-stage-dir>
python3 scripts/clean-ip-bundle-audit.py --aot-layer2 --bundle <layer2-stage-dir>

# Verify packed archives and manifests (SHA-256, tar safety, layout, notices, toolchain pin)
python3 scripts/package-aot-layer1.py verify --manifest aot-engine-<rev>-manifest.json --dir <dist-dir>
python3 scripts/package-aot-layer2.py verify --manifest toolchain-1.100.0-manifest.json --dir <dist-dir>
```

### Clean Windows `windows-gnullvm` End-to-End Verification (Zero Visual Studio / Clang on PATH)

On a clean Windows x64 host (or a scrubbed PowerShell session with `PATH=C:\Windows\System32;C:\Windows` and MSVC/VS/MSYS2/clang absent):

```powershell
$ErrorActionPreference = "Stop"
$PSNativeCommandUseErrorActionPreference = $true
# 1. Stage/pack (on builder with MSYS2 CLANG64 CRT) or verify prebuilt packs, then extract into FN64_DATA_DIR
# python scripts/package-aot-layer2.py stage-sysroot --pack-id windows-gnullvm --sysroot <sysroot> --mingw-lib-dir C:\msys64\clang64\lib --stage-dir <stage>
python scripts/package-aot-layer1.py verify --archive <dist>/aot-engine-<rev>-windows-gnullvm.tar.zst
python scripts/package-aot-layer2.py verify --archive <dist>/toolchain-1.100.0-windows-gnullvm.tar.zst
zstd -d -c <dist>/aot-engine-<rev>-windows-gnullvm.tar.zst | tar -xf - -C <data-dir>
zstd -d -c <dist>/toolchain-1.100.0-windows-gnullvm.tar.zst | tar -xf - -C <data-dir>

# 2. Run fn64-discover with ONLY the extracted Layer 2 bin/ on PATH (zero VS/MSVC/clang)
$env:PATH = "<data-dir>\toolchains\rustc-1.100.0-x86_64-pc-windows-gnullvm\bin;C:\Windows\System32;C:\Windows"
$env:RUSTC = "<data-dir>\toolchains\rustc-1.100.0-x86_64-pc-windows-gnullvm\bin\rustc.exe"
& "<data-dir>\aot-engine\<rev>\fn64-discover.exe" build-aot-probe `
  --host shell --overlays native --profile play `
  --rom <rom.z64> `
  --probe-artifacts "<data-dir>\aot-engine\<rev>\shell.jsonl" `
  --out <out\game.exe>
```

### Zero-Dev-Tool Sandbox & Windows Defender Pre-Flight

See [Zero-Dev-Tool Sandbox & Windows Defender / SmartScreen Pre-Flight Guide](ZERO-DEV-SANDBOX-AND-DEFENDER.md)
for the automated stripped-PATH sandbox verifier
([`scripts/test-zero-dev-sandbox.py`](../scripts/test-zero-dev-sandbox.py)),
Tier 2 virgin macOS/Windows VM checklists, Windows Defender rename-lock
hardening, `MpCmdRun` / `Get-MpThreatDetection` pre-flight commands, and the
owner-only Authenticode / SmartScreen release checklist.
