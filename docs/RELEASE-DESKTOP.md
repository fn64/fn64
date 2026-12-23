# Desktop Release Packaging (macOS Apple Silicon)

This document covers building and packaging the portable, content-free `fn64.app` and `.dmg` for Apple silicon (`aarch64-apple-darwin`).

## Boundary: Desktop App vs. Per-Game Bundles

`fn64.app` is the content-free desktop shell (`CFBundleIdentifier`: `app.fn64.desktop`, default `runtime-rom` feature, Instant Play only, no linked title, no embedded ROM). The planned distribution site is `https://fn64.app` (not registered or live yet).

Per-game bundles are built separately by [`scripts/package-macos-game.py`](../scripts/package-macos-game.py) (`CFBundleIdentifier`: `org.fn64.game.<sha256>`). The two pipelines **never** share an output directory:

- `scripts/release-desktop.sh` defaults to `<build-root>/desktop-release/<version>/`.
- [`scripts/package-desktop-app.py`](../scripts/package-desktop-app.py) explicitly refuses to write into any `--output-dir` that already contains a per-game `.app` bundle (`org.fn64.game.*`).

## How to Build

### Unsigned (Ad-Hoc) Dry-Run Build

Run from a clean git checkout on Apple silicon macOS:

```bash
scripts/release-desktop.sh --dry-run
```

What this does:

1. Verifies the git working tree is clean.
2. Builds `fn64` for `aarch64-apple-darwin` through [`scripts/cargo-slot.sh`](../scripts/cargo-slot.sh) with `RUSTFLAGS` and linked-game / AOT-revision environment variables stripped so the binary is portable (no `-Ctarget-cpu=native`), content-free (`linked_title: null`), and Instant Play only (`engine_revision: null`).
3. Asserts from `build.log` that `fn64-shell` was compiled with zero `-Ctarget-cpu=native` flags.
4. Packages `fn64.app` and `fn64-<version>-macos-arm64.dmg` via [`scripts/package-desktop-app.py`](../scripts/package-desktop-app.py), ad-hoc signed with `codesign --force --sign -` so Apple silicon can execute it locally.
5. Verifies `fn64.app/Contents/MacOS/fn64 --print-build-info` reports `linked_title: null`, `engine_revision: null`, and `"runtime-rom"` in `features`.
6. Runs [`scripts/clean-ip-bundle-audit.py`](../scripts/clean-ip-bundle-audit.py) (`--content-free`, or `--rom <PATH>` if `--audit-rom <PATH>` is passed) and requires exit code 0.

Pass `--force` to replace existing artifacts in `--output-dir`, or `--version <X.Y.Z>` to override the workspace version from [`Cargo.toml`](../Cargo.toml). There is no upload or publish step in this script.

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

1. `fn64.app` is signed with `--options runtime --timestamp` and a single hardened-runtime entitlement (`com.apple.security.device.audio-input = true` for voice chat; no JIT entitlement is requested).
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
  "version": "0.0.0"
}
```
