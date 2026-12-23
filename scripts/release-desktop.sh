#!/usr/bin/env bash
# Build, package, and audit the portable, content-free macOS fn64.app and .dmg.
#
# Usage:
#   scripts/release-desktop.sh --dry-run [OPTIONS]
#   scripts/release-desktop.sh --sign-identity "Developer ID Application: ..." \
#     --team-id TEAMID1234 --notary-profile PROFILE [OPTIONS]
#
# Options:
#   --dry-run                  Ad-hoc sign (unsigned for distribution) for local testing.
#   --version VERSION          Override bundle version (default: Cargo.toml workspace version).
#   --output-dir DIR           Output directory (default: <build-root>/desktop-release/<version>).
#   --sign-identity IDENTITY   Company "Developer ID Application: ..." identity.
#   --team-id TEAM_ID          10-character Apple Developer Team ID.
#   --notary-profile PROFILE   xcrun notarytool keychain profile name.
#   --audit-rom PATH           Optional reference .z64 for 4-ordering byte scan in addition to
#                              forbidden-extension and symlink checks.
#   --force                    Replace existing fn64.app / .dmg in --output-dir.
#
# There is deliberately NO upload or publish step in this script.
set -euo pipefail
unset CDPATH

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
cd "$REPO_ROOT"

dry_run=0
version=""
output_dir=""
sign_identity=""
team_id=""
notary_profile=""
audit_rom=""
force=0

need_value() {
  [[ $# -ge 2 && -n "$2" ]] || { echo "release-desktop: $1 requires a value" >&2; exit 2; }
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) dry_run=1; shift ;;
    --version) need_value "$@"; version="$2"; shift 2 ;;
    --output-dir) need_value "$@"; output_dir="$2"; shift 2 ;;
    --sign-identity) need_value "$@"; sign_identity="$2"; shift 2 ;;
    --team-id) need_value "$@"; team_id="$2"; shift 2 ;;
    --notary-profile) need_value "$@"; notary_profile="$2"; shift 2 ;;
    --audit-rom) need_value "$@"; audit_rom="$2"; shift 2 ;;
    --force) force=1; shift ;;
    -h|--help)
      sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "release-desktop: unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "release-desktop: macOS is required to build fn64.app and .dmg" >&2
  exit 1
fi

signing_mode="developer-id"
if [[ "$dry_run" -eq 1 ]]; then
  signing_mode="adhoc"
fi

# Validate signing arguments before taking a build slot or compiling anything.
python3 - "$signing_mode" "$sign_identity" "$team_id" "$notary_profile" <<'PY'
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location(
    "package_desktop_app",
    pathlib.Path("scripts/package-desktop-app.py"),
)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
mode, ident, team, prof = sys.argv[1:5]
try:
    mod.validate_signing_args(
        mode,
        ident or None,
        team or None,
        prof or None,
    )
except ValueError as err:
    print(f"release-desktop: {err}", file=sys.stderr)
    sys.exit(2)
PY

if [[ -n "$(git status --porcelain)" ]]; then
  echo "release-desktop: refusing dirty checkout; commit or clean working tree first" >&2
  exit 2
fi

if [[ -z "$version" ]]; then
  version="$(python3 -c '
import importlib.util, pathlib
spec = importlib.util.spec_from_file_location("pkg", pathlib.Path("scripts/package-desktop-app.py"))
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
print(mod.read_workspace_version())
')"
fi

# Resolve the workspace build root so portable artifacts stay off the system volume
# when FN64_BUILD_ROOT is mounted, and never collide with per-game bundle paths.
# shellcheck source=pipeline-build-root.sh
source "$REPO_ROOT/scripts/pipeline-build-root.sh"
fn64_build_root_setup
base_target="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
portable_target="$base_target/desktop-release-portable"

if [[ -z "$output_dir" ]]; then
  output_dir="$base_target/desktop-release/$version"
fi
mkdir -p "$output_dir"
build_log="$output_dir/build.log"

# Portable, content-free, unstamped build: strip any native-CPU or linked-game env vars.
unset RUSTFLAGS
unset CARGO_ENCODED_RUSTFLAGS
unset CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS
unset FN64_AOT_CACHE_REVISION
unset FN64_BUILD_SHA
unset RECOMPILED_DIR
unset RECOMP_H_DIR
unset ROM
unset FN64_RECOMP
unset FN64_APP_TITLE
unset FN64_BOOT_CONTEXT

echo "release-desktop: building portable aarch64-apple-darwin fn64 (version $version, signing=$signing_mode)"
# Clean only fn64-shell in the dedicated portable target dir so build.log always
# captures a live rustc invocation for fn64-shell to verify no -Ctarget-cpu=native.
CARGO_TARGET_DIR="$portable_target" \
  scripts/cargo-slot.sh clean --release --target aarch64-apple-darwin -p fn64-shell

set +e
CARGO_TARGET_DIR="$portable_target" \
  scripts/cargo-slot.sh build --locked --release --target aarch64-apple-darwin -vv \
  -p fn64-shell --bin fn64 >"$build_log" 2>&1
build_rc=$?
set -e
if [[ "$build_rc" -ne 0 ]]; then
  echo "release-desktop: cargo build failed (exit $build_rc); tail of $build_log:" >&2
  tail -n 40 "$build_log" >&2
  exit "$build_rc"
fi

# Assert from the build log that zero rustc invocations used -Ctarget-cpu=native
# and that fn64-shell was actually compiled in this log.
python3 - "$build_log" <<'PY'
import pathlib, re, sys
log_path = pathlib.Path(sys.argv[1])
text = log_path.read_text(encoding="utf-8", errors="replace")
native_hits = [
    line.strip()
    for line in text.splitlines()
    if re.search(r"target-cpu\s*=\s*native", line, re.IGNORECASE)
]
if native_hits:
    print("release-desktop: FAIL -- found -Ctarget-cpu=native in build log:", file=sys.stderr)
    for hit in native_hits[:10]:
        print(f"  {hit}", file=sys.stderr)
    sys.exit(1)
shell_rustc = [
    line
    for line in text.splitlines()
    if "rustc" in line and "--crate-name fn64" in line
]
if not shell_rustc:
    print(
        f"release-desktop: FAIL -- no fn64 rustc invocation found in {log_path}; "
        "cannot assert absence of -Ctarget-cpu=native",
        file=sys.stderr,
    )
    sys.exit(1)
print(
    f"release-desktop: verified {len(shell_rustc)} fn64 rustc invocation(s) in {log_path} "
    "with zero -Ctarget-cpu=native flags"
)
PY

binary="$portable_target/aarch64-apple-darwin/release/fn64"
if [[ ! -x "$binary" ]]; then
  echo "release-desktop: expected binary not found at $binary" >&2
  exit 1
fi

pkg_args=(
  --binary "$binary"
  --output-dir "$output_dir"
  --version "$version"
  --signing "$signing_mode"
)
if [[ "$signing_mode" == "developer-id" ]]; then
  pkg_args+=(
    --sign-identity "$sign_identity"
    --team-id "$team_id"
    --notary-profile "$notary_profile"
  )
fi
if [[ "$force" -eq 1 ]]; then
  pkg_args+=(--force)
fi

pkg_out="$(python3 "$REPO_ROOT/scripts/package-desktop-app.py" "${pkg_args[@]}")"
echo "release-desktop: packaged $pkg_out"

app_path="$output_dir/fn64.app"
dmg_path="$output_dir/fn64-$version-macos-arm64.dmg"

# Verify --print-build-info on the packaged executable inside fn64.app.
build_info="$("$app_path/Contents/MacOS/fn64" --print-build-info)"
python3 - "$build_info" <<'PY'
import json, sys
info = json.loads(sys.argv[1])
assert info["linked_title"] is None, f"expected linked_title null, got {info!r}"
assert info["engine_revision"] is None, f"expected engine_revision null, got {info!r}"
assert "runtime-rom" in info["features"], f"expected runtime-rom feature, got {info!r}"
print("release-desktop: build-info verified:", json.dumps(info))
PY

# Clean-IP bundle audit on fn64.app.
if [[ -n "$audit_rom" ]]; then
  python3 "$REPO_ROOT/scripts/clean-ip-bundle-audit.py" --rom "$audit_rom" --bundle "$app_path"
else
  python3 "$REPO_ROOT/scripts/clean-ip-bundle-audit.py" --content-free --bundle "$app_path"
fi

echo "release-desktop: PASS"
echo "  app:       $app_path"
echo "  dmg:       $dmg_path"
echo "  build_log: $build_log"
echo "  signing:   $signing_mode"
