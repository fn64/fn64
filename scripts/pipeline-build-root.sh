# Sourced by pipeline-slot.sh: keep cargo's target dir off the Data volume.
#
# Each worktree gets its own target dir under $FN64_BUILD_ROOT/targets/<worktree>/target
# (default /Volumes/External/fn64-builds), so isolation stays as it was; only the
# disk changes. A caller that sets CARGO_TARGET_DIR / CARGO_BUILD_TARGET_DIR keeps it.
# A migrated worktree's ./target symlink is resolved to its physical path.
# A real, non-empty ./target is left alone until scripts/pipeline-migrate-targets.sh
# moves it: redirecting it here would orphan a warm build and force a cold one.
# Volume not mounted: ./target, with a warning.
fn64_build_root_setup() {
  [[ -z "${CARGO_TARGET_DIR:-}" && -z "${CARGO_BUILD_TARGET_DIR:-}" ]] || return 0
  local top root
  top="$(git rev-parse --show-toplevel 2>/dev/null)" || return 0
  root="${FN64_BUILD_ROOT:-/Volumes/External/fn64-builds}"
  if [[ -L "$top/target" ]]; then
    # A migrated worktree: build in the symlink's physical directory. fn64-release-harness
    # refuses an executable whose path has a symlink component, and cargo records
    # ./target/... as that path if it is left to follow the link itself.
    local physical
    physical="$(cd "$top/target" 2>/dev/null && pwd -P)" || {
      echo "pipeline-slot: warning: $top/target is a dangling symlink (volume not mounted?)" >&2
      return 0
    }
    export CARGO_TARGET_DIR="$physical"
    return 0
  fi
  if [[ ! -d "$root" ]]; then
    echo "pipeline-slot: warning: $root is not mounted; building in $top/target on the system volume" >&2
    return 0
  fi
  if [[ -d "$top/target" && -n "$(ls -A "$top/target" 2>/dev/null)" ]]; then
    echo "pipeline-slot: note: $top/target is still on the system volume; run scripts/pipeline-migrate-targets.sh" >&2
    return 0
  fi
  mkdir -p "$root/targets/$(basename "$top")"
  export CARGO_TARGET_DIR="$root/targets/$(basename "$top")/target"
}
