# Desktop Release Packaging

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

## First run and offline play

Check input with the keyboard or a connected gamepad, then select **Add Games
Folder…** or drop a game. Stick calibration appears for analog controllers.
Home shows the selected game above the library. Use **Settings** for automatic
cover lookup, native builds and auto-save.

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

## Windows x64 preview

Run [Windows x64 desktop preview](../.github/workflows/release-windows.yml) manually
on GitHub Actions. It targets `x86_64-pc-windows-msvc` only. Leave `upload`
unchecked (the default) for verification. The job summary reports the audited
zip's SHA-256 and size in bytes even when the zip stays on the runner.

**Any signed-in GitHub user can download an uploaded zip** because this
repository is public. Enable `upload` only when the build is cleared for
distribution. To run an uploaded build, download `fn64-windows-x64.zip`,
extract all three files and open `fn64.exe`. Choose a local image or drop
it onto the home window. The unsigned build runs the
runtime-ROM lane. It ships no native build engine, installer or game data.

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
explicit null linked title and engine revision plus the runtime-ROM feature,
and reuses the macOS file, host-path and private name audits. Only the executable
and both licenses are staged. A host-path failure reports counts by staged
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

`fn64.app` is the content-free desktop shell (`CFBundleIdentifier`: `app.fn64.desktop`, default `runtime-rom` feature, Instant Play only, no linked title, no embedded ROM). Only linked builds support the scripted field-capture flag, environment variable and configuration key. The planned distribution site is `https://fn64.app` (not registered or live yet).

Per-game bundles are built separately by [`scripts/package-macos-game.py`](../scripts/package-macos-game.py) (`CFBundleIdentifier`: `org.fn64.game.<sha256>`). The two pipelines **never** share an output directory:

- `scripts/release-desktop.sh` defaults to `<build-root>/desktop-release/<version>/`.
- [`scripts/package-desktop-app.py`](../scripts/package-desktop-app.py) explicitly refuses to write into any `--output-dir` that already contains a per-game `.app` bundle (`org.fn64.game.*`).

## Bundle Metadata Notes

- **Minimum OS (`LSMinimumSystemVersion`: `13.0`)**: macOS 13 Ventura is the Apple silicon baseline for the current `wgpu` 30 (Metal 3), `winit` 0.30, and `objc2` stack without maintaining legacy macOS 11/12 fallbacks.
- **Room invites** — `CFBundleURLTypes` registers the `fn64` scheme for macOS URL events. The shell also accepts `fn64://join/...`, legacy `fn64://room/...`, and `https://fn64.app/join/...` as bare launch arguments or with `--room-invite`. All open Invite Preflight. Modern links carry secrets in the fragment, and a custom relay requires explicit confirmation before joining.
- **Microphone / voice chat** — `Info.plist` declares `NSMicrophoneUsageDescription`. Both ad-hoc and Developer ID signatures request only `com.apple.security.device.audio-input` for optional online room voice chat. Capture defaults to muted until the user unmutes or holds Push-to-Talk.

## How to Build

### Unsigned (Ad-Hoc) Dry-Run Build

Run from a clean git checkout on Apple silicon macOS:

```bash
scripts/release-desktop.sh --dry-run
```

What this does:

1. Verifies the git working tree is clean and the output directory is safe.
2. Builds `fn64` for `aarch64-apple-darwin` through [`scripts/cargo-slot.sh`](../scripts/cargo-slot.sh) with linked-game / AOT-revision / native-CPU environment variables stripped, and with `CARGO_ENCODED_RUSTFLAGS` (`--remap-path-prefix`) and `CFLAGS`/`CXXFLAGS` (`-ffile-prefix-map`) remapping Cargo home, rustup home, repo root, target dir, and builder home paths.
3. Asserts from `build.log` that the exact `--crate-name fn64` binary was compiled with zero `-Ctarget-cpu=native` flags.
4. Stages `fn64.app` and `fn64-<version>-macos-arm64.dmg` via [`scripts/package-desktop-app.py`](../scripts/package-desktop-app.py) in a temporary directory, ad-hoc signed with `codesign --force --sign - --entitlements entitlements.plist` so Apple silicon can execute it locally.
5. Verifies `fn64.app/Contents/MacOS/fn64 --print-build-info` reports `linked_title: null`, `engine_revision: null`, and `"runtime-rom"` in `features`.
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

Once the company Apple Developer ID Application certificate and `notarytool` keychain profile are configured on the release machine:

```bash
scripts/release-desktop.sh \
  --sign-identity "Developer ID Application: <Company Name> (<TEAMID>)" \
  --team-id "<TEAMID>" \
  --notary-profile "<notarytool-keychain-profile>"
```

Without `--dry-run`, the script requires all three arguments and refuses loudly if any are missing. It explicitly rejects any `Apple Development:` identity so a personal development certificate can never be used or fallen back to by accident.

## What Is Currently Unsigned

Until the company Apple Developer account is unblocked:

- `fn64.app` is **ad-hoc signed** (`codesign -s -`) only. Apple silicon requires at least an ad-hoc signature to launch a binary.
- `fn64.app` does **not** carry a Developer ID Application signature, hardened runtime flag, Apple timestamp, notarization ticket, or stapled ticket.
- The `.dmg` is unsigned and unnotarized.
- The Developer ID sign/notarize/staple code path in [`scripts/package-desktop-app.py`](../scripts/package-desktop-app.py) is implemented and argument-validated, but has not been executed end to end against Apple's notary service yet.

## What a Tester Sees on First Open (Unsigned Build)

When a tester downloads an unsigned `.dmg` via a browser or AirDrop, macOS attaches the `com.apple.quarantine` extended attribute. After dragging `fn64.app` to Applications and double-clicking it:

- Gatekeeper blocks launch with a warning that the developer cannot be verified (or that macOS cannot verify the app is free of malware).
- To open an internal unsigned test build:
  1. Right-click (Control-click) `fn64.app` and choose **Open**, or open **System Settings > Privacy & Security** and click **Open Anyway** after the first blocked attempt.
  2. Alternatively, for local command-line testing of a trusted build, clear the quarantine attribute before opening:

     ```bash
     xattr -dr com.apple.quarantine /Applications/fn64.app
     ```

Running `fn64.app` directly from the mounted read-only `.dmg` works for testing, though macOS App Translocation will isolate its launch path; dragging to `/Applications` (or a writable folder) is recommended.

## What Changes Once Signing Works

When built with `--signing developer-id` (the default without `--dry-run`):

1. `fn64.app` is signed with `--options runtime --timestamp --entitlements entitlements.plist` carrying `com.apple.security.device.audio-input` (`<true/>`) for optional online room voice chat (no JIT entitlement is requested).
2. `codesign --verify --deep --strict` validates the bundle signature.
3. `fn64.app` is zipped with `ditto`, submitted to Apple via `xcrun notarytool submit --wait`, stapled with `xcrun stapler staple`, validated with `xcrun stapler validate`, and checked with `spctl --assess --type execute --verbose`.
4. The `.dmg` is built from the stapled `fn64.app`, signed with the same Developer ID identity, submitted to `notarytool`, stapled, and validated.
5. On a second Mac, downloading the `.dmg` in a browser, dragging `fn64.app` to Applications, and opening it shows only the standard macOS first-open prompt ("fn64 is an app downloaded from the internet. Are you sure you want to open it?") with no Gatekeeper block.

## Build Info Inspection

Any packaged or local `fn64` binary prints its build metadata as JSON:

```bash
fn64 --print-build-info
```

Example output for a portable desktop release build:

```json
{
  "engine_revision": null,
  "features": [
    "runtime-rom"
  ],
  "linked_title": null,
  "version": "0.1.0"
}
```
