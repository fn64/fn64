# Sourced by pipeline-slot.sh: keep cargo's target dir off the Data volume.
#
# Each worktree gets its own target dir under $FN64_BUILD_ROOT/targets/<name>-<path hash>/target
# (default /Volumes/External/fn64-builds), so isolation stays as it was; only the
# disk changes. A caller that sets CARGO_TARGET_DIR / CARGO_BUILD_TARGET_DIR keeps it.
# A migrated worktree's ./target symlink is resolved to its physical path.
# A fresh worktree gets ./target as that symlink too. A real, non-empty ./target on the system
# volume is refused (FN64_TARGET_ON_DATA=allow overrides), with the migrate command to run.
# A real, non-empty ./target is left alone until scripts/pipeline-migrate-targets.sh
# moves it: redirecting it here would orphan a warm build and force a cold one.
# Volume not mounted: ./target, with a warning.
# The directory name for a worktree: its folder name plus a hash of its physical path, so two
# worktrees that share a folder name (every merge-train and main-watch checkout is `worktree`)
# never share a CARGO_TARGET_DIR. Sharing blocks each on the other's cargo lock and invalidates
# the other's path-keyed fingerprints.
fn64_build_root_key() {
  local phys
  phys="$(cd "$1" 2>/dev/null && pwd -P)" || phys="$1"
  printf '%s-%s' "$(basename "$phys")" "$(printf %s "$phys" | cksum | cut -d' ' -f1)"
}

fn64_device_id() {
  local device
  device="$(stat -L -c %d "$1" 2>/dev/null)" ||
    device="$(stat -L -f %d "$1" 2>/dev/null)" || device=""
  if [[ ! "$device" =~ ^[0-9]+$ ]]; then
    echo "cannot determine device ID for $1" >&2
    return 1
  fi
  printf '%s\n' "$device"
}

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
    # A real build dir. On the internal volume it fills the disk (a cold workspace build is
    # about 8 GB per worktree): refuse, with the fix, unless the owner opts in.
    local target_device root_device
    target_device="$(fn64_device_id "$top/target")" || return 1
    root_device="$(fn64_device_id "$root")" || return 1
    if [[ "$target_device" != "$root_device" && "${FN64_TARGET_ON_DATA:-}" != "allow" ]]; then
      echo "pipeline-slot: refusing to build: $top/target is a real directory on the system volume." >&2
      echo "  move it with: scripts/pipeline-migrate-targets.sh --idle-min 0 --worktree $top" >&2
      echo "  (run it from another shell once nothing is building here); FN64_TARGET_ON_DATA=allow overrides" >&2
      return 1
    fi
    return 0
  fi
  fn64_build_root_link "$top" "$root" || true
  local dir="$root/targets/$(fn64_build_root_key "$top")/target"
  export CARGO_TARGET_DIR="$(cd "$dir" && pwd -P)"
}

# A fresh worktree (no ./target, or an empty one): make ./target the symlink to its External dir,
# so tools that hard-code `<worktree>/target/...` read what cargo wrote. Also run by the
# post-checkout hook (scripts/pipeline-install-hooks.sh), so a worktree has the link before anything
# builds in it. Idempotent; never touches a non-empty ./target.
fn64_build_root_link() {
  local top="$1" root="$2"
  local dir="$root/targets/$(fn64_build_root_key "$top")/target"
  [[ -d "$root" ]] || return 1
  mkdir -p "$dir"
  if [[ ! -e "$top/target" && ! -L "$top/target" ]] || { [[ -d "$top/target" && ! -L "$top/target" ]] && rmdir "$top/target" 2>/dev/null; }; then
    ln -s "$dir" "$top/target" || { echo "pipeline-slot: warning: could not link $top/target" >&2; return 1; }
  fi
}
