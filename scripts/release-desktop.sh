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
#                              forbidden-extension, allowlist, and symlink checks.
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
output_dir="$(cd "$output_dir" && pwd -P)"

# Verify output directory safety and collision policy before building.
python3 - "$output_dir" "$version" "$force" <<'PY'
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location(
    "package_desktop_app",
    pathlib.Path("scripts/package-desktop-app.py"),
)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
out = pathlib.Path(sys.argv[1])
version = sys.argv[2]
force = sys.argv[3] == "1"
try:
    mod.check_output_dir_not_per_game(out)
except ValueError as err:
    print(f"release-desktop: {err}", file=sys.stderr)
    sys.exit(2)
if not force:
    for dest in (out / "fn64.app", out / f"fn64-{version}-macos-arm64.dmg"):
        if dest.exists() or dest.is_symlink():
            print(
                f"release-desktop: destination already exists: {dest} (pass --force to replace)",
                file=sys.stderr,
            )
            sys.exit(2)
PY

build_log="$output_dir/build.log"

# Portable, content-free build stamped with the exact git HEAD commit revision
# (strip any native-CPU or linked-game env vars first).
unset RUSTFLAGS
unset CARGO_ENCODED_RUSTFLAGS
unset CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS
unset CFLAGS
unset CXXFLAGS
unset FN64_AOT_CACHE_REVISION
unset FN64_BUILD_SHA
unset RECOMPILED_DIR
unset RECOMP_H_DIR
unset ROM
unset FN64_RECOMP
unset FN64_APP_TITLE
unset FN64_BOOT_CONTEXT

release_revision="$(git rev-parse --verify HEAD)"
export FN64_BUILD_SHA="$release_revision"
export FN64_AOT_CACHE_REVISION="$release_revision"

# Remap builder host paths (cargo home, rustup home, repo root, target dir, home dir)
# without adding any CPU flags. Also pass -ffile-prefix-map to C/C++ build scripts.
cargo_home_dir="${CARGO_HOME:-$HOME/.cargo}"
rustup_home_dir="${RUSTUP_HOME:-$HOME/.rustup}"
sep=$'\x1f'
remap_rustflags="--remap-path-prefix=${cargo_home_dir}=/cargo"
remap_rustflags+="${sep}--remap-path-prefix=${rustup_home_dir}=/rustup"
remap_rustflags+="${sep}--remap-path-prefix=${REPO_ROOT}=/src"
remap_rustflags+="${sep}--remap-path-prefix=${portable_target}=/target"
remap_rustflags+="${sep}--remap-path-prefix=${HOME}=/home"
export CARGO_ENCODED_RUSTFLAGS="$remap_rustflags"

prefix_c_flags="-ffile-prefix-map=${cargo_home_dir}=/cargo"
prefix_c_flags+=" -ffile-prefix-map=${REPO_ROOT}=/src"
prefix_c_flags+=" -ffile-prefix-map=${portable_target}=/target"
prefix_c_flags+=" -ffile-prefix-map=${HOME}=/home"
export CFLAGS="$prefix_c_flags"
export CXXFLAGS="$prefix_c_flags"

# Never reuse objects built without the current remapping flags (including C/C++
# build-script artifacts whose flags Cargo does not always track across cleans).
mkdir -p "$portable_target"
remap_stamp_file="$portable_target/.remap-stamp"
current_remap_stamp="$(printf '%s\n%s\n%s\n' "$CARGO_ENCODED_RUSTFLAGS" "$CFLAGS" "$CXXFLAGS" | shasum -a 256 | awk '{print $1}')"
if [[ ! -f "$remap_stamp_file" || "$(cat "$remap_stamp_file")" != "$current_remap_stamp" ]]; then
  echo "release-desktop: clearing portable target dir to guarantee remapped objects"
  CARGO_TARGET_DIR="$portable_target" scripts/cargo-slot.sh clean
  mkdir -p "$portable_target"
  printf '%s\n' "$current_remap_stamp" >"$remap_stamp_file"
fi

echo "release-desktop: building portable aarch64-apple-darwin fn64 (version $version, signing=$signing_mode)"
# Clean only fn64-shell in the dedicated portable target dir so build.log always
# captures a live rustc invocation for the fn64 binary to verify no -Ctarget-cpu=native.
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
# and that the fn64 binary crate itself was compiled in this log.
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
fn64_bin_rustc = [
    line
    for line in text.splitlines()
    if "rustc" in line and re.search(r"--crate-name\s+fn64(?:\s|$)", line)
]
if not fn64_bin_rustc:
    print(
        f"release-desktop: FAIL -- no exact '--crate-name fn64' rustc invocation found in {log_path}; "
        "cannot assert absence of -Ctarget-cpu=native",
        file=sys.stderr,
    )
    sys.exit(1)
print(
    f"release-desktop: verified {len(fn64_bin_rustc)} exact '--crate-name fn64' rustc invocation(s) "
    f"in {log_path} with zero -Ctarget-cpu=native flags"
)
PY

binary="$portable_target/aarch64-apple-darwin/release/fn64"
if [[ ! -x "$binary" ]]; then
  echo "release-desktop: expected binary not found at $binary" >&2
  exit 1
fi

# Stage fn64.app and .dmg in a hidden temp directory; only promote them into
# $output_dir after every post-package check passes.
stage_dir="$(mktemp -d "$output_dir/.release-stage.XXXXXX")"
cleanup_stage() {
  rm -rf "$stage_dir"
}
trap cleanup_stage EXIT

pkg_args=(
  --binary "$binary"
  --output-dir "$stage_dir"
  --version "$version"
  --expected-revision "$release_revision"
  --signing "$signing_mode"
)
if [[ "$signing_mode" == "developer-id" ]]; then
  pkg_args+=(
    --sign-identity "$sign_identity"
    --team-id "$team_id"
    --notary-profile "$notary_profile"
  )
fi

pkg_out="$(python3 "$REPO_ROOT/scripts/package-desktop-app.py" "${pkg_args[@]}")"
echo "release-desktop: staged $pkg_out"

staged_app="$stage_dir/fn64.app"
staged_dmg="$stage_dir/fn64-$version-macos-arm64.dmg"

# 1. Verify --print-build-info on the packaged executable inside fn64.app.
build_info="$("$staged_app/Contents/MacOS/fn64" --print-build-info)"
python3 - "$build_info" "$release_revision" <<'PY'
import json, sys
info = json.loads(sys.argv[1])
expected_rev = sys.argv[2]
assert info["linked_title"] is None, f"expected linked_title null, got {info!r}"
assert info["engine_revision"] == expected_rev, (
    f"expected engine_revision {expected_rev!r}, got {info!r}"
)
assert "runtime-rom" in info["features"], f"expected runtime-rom feature, got {info!r}"
print("release-desktop: build-info verified:", json.dumps(info))
PY

# 2. Fail if builder $HOME, username-in-path, or repo root appears in ANY bundle file.
python3 - "$staged_app" "$REPO_ROOT" <<'PY'
import importlib.util, os, pathlib, sys
spec = importlib.util.spec_from_file_location(
    "package_desktop_app",
    pathlib.Path("scripts/package-desktop-app.py"),
)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
bundle = pathlib.Path(sys.argv[1])
repo_root = pathlib.Path(sys.argv[2])
home_dir = pathlib.Path(os.environ["HOME"])
violations = mod.scan_bundle_for_host_paths(
    bundle,
    home_dir=home_dir,
    repo_root=repo_root,
)
if violations:
    print("release-desktop: FAIL -- leaked builder host paths in bundle:", file=sys.stderr)
    for v in violations:
        print(f"  {v}", file=sys.stderr)
    sys.exit(1)
print("release-desktop: host-path check PASS (0 builder home/username/repo path matches in bundle)")
PY

# 3. Clean-IP bundle audit on fn64.app.
if [[ -n "$audit_rom" ]]; then
  python3 "$REPO_ROOT/scripts/clean-ip-bundle-audit.py" --content-free --bundle "$staged_app"
  python3 "$REPO_ROOT/scripts/clean-ip-bundle-audit.py" --rom "$audit_rom" --bundle "$staged_app"
else
  python3 "$REPO_ROOT/scripts/clean-ip-bundle-audit.py" --content-free --bundle "$staged_app"
fi

# 4. Private title-denylist check on fn64.app (count only; never prints matched strings).
python3 - "$staged_app" "$dry_run" <<'PY'
import importlib.util, pathlib, sys
spec = importlib.util.spec_from_file_location(
    "package_desktop_app",
    pathlib.Path("scripts/package-desktop-app.py"),
)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
bundle = pathlib.Path(sys.argv[1])
is_dry_run = sys.argv[2] == "1"
present, matches = mod.scan_bundle_for_title_denylist(bundle)
if not present:
    if is_dry_run:
        print(
            "release-desktop: WARNING -- private title denylist not found; "
            "skipping title-string check on --dry-run (real release fails closed)",
            file=sys.stderr,
        )
    else:
        print(
            "release-desktop: FAIL -- private title denylist not found; "
            "refusing real release without title-string verification",
            file=sys.stderr,
        )
        sys.exit(1)
elif matches > 0:
    if is_dry_run:
        print(
            f"release-desktop: WARNING -- bundle contains {matches} title-denylist string match(es) "
            "(allowed on --dry-run; refused on a real release)",
            file=sys.stderr,
        )
    else:
        print(
            f"release-desktop: FAIL -- bundle contains {matches} title-denylist string match(es); "
            "refusing real release",
            file=sys.stderr,
        )
        sys.exit(1)
else:
    print("release-desktop: title-denylist check PASS (0 matches)")
PY

# All checks passed: atomically promote staged artifacts into $output_dir.
app_path="$output_dir/fn64.app"
dmg_path="$output_dir/fn64-$version-macos-arm64.dmg"
if [[ "$force" -eq 1 ]]; then
  rm -rf "$app_path" "$dmg_path"
fi
mv "$staged_app" "$app_path"
mv "$staged_dmg" "$dmg_path"

echo "release-desktop: PASS"
echo "  app:       $app_path"
echo "  dmg:       $dmg_path"
echo "  build_log: $build_log"
echo "  signing:   $signing_mode"
