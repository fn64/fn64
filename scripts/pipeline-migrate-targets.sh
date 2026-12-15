#!/usr/bin/env bash
# Move each idle worktree's ./target to $FN64_BUILD_ROOT/targets/<worktree>/target and leave
# a symlink, so tools that hard-code ./target still work. One worktree at a time.
#
#   scripts/pipeline-migrate-targets.sh [--dry-run] [--worktree PATH]...
#
# Idle = no process has the worktree path in its command line, and nothing in the
# first levels of target/ changed in the last 10 minutes. Anything else is skipped
# and reported; re-run later. Never deletes a worktree, a branch or a source file.
# Run from any checkout of the repository; only this script's own PID is excluded
# from the busy check, and it kills nothing.
set -euo pipefail

root="${FN64_BUILD_ROOT:-/Volumes/External/fn64-builds}"
dry=0
only=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) dry=1; shift ;;
    --worktree) only+=("$2"); shift 2 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done
[[ -d "$root" ]] || { echo "migrate: $root is not mounted" >&2; exit 1; }

if [[ ${#only[@]} -gt 0 ]]; then worktrees=("${only[@]}")
else
  worktrees=()
  while IFS= read -r w; do worktrees+=("$w"); done < <(git worktree list --porcelain | sed -n 's/^worktree //p')
fi

moved=0 skipped=0
for wt in "${worktrees[@]}"; do
  name="$(basename "$wt")"
  [[ -d "$wt/target" && ! -L "$wt/target" ]] || { echo "skip  $name: no real target/"; continue; }
  if ps -axo command | grep -F -- "$wt" | grep -v -e grep -e "pipeline-migrate-targets" -q; then
    echo "busy  $name: a process has the worktree in its command line"; skipped=$((skipped + 1)); continue
  fi
  if [[ -n "$(find "$wt/target" -maxdepth 3 -mmin -10 -print -quit 2>/dev/null)" ]]; then
    echo "busy  $name: target/ written in the last 10 minutes"; skipped=$((skipped + 1)); continue
  fi
  dest="$root/targets/$name/target"
  if [[ -e "$dest" || -e "$dest.partial" ]]; then
    echo "skip  $name: $dest already exists"; skipped=$((skipped + 1)); continue
  fi
  size="$(du -sh "$wt/target" 2>/dev/null | cut -f1)"
  if [[ $dry -eq 1 ]]; then echo "would move $name ($size) -> $dest"; continue; fi
  mkdir -p "$root/targets/$name"
  mv "$wt/target" "$dest.partial"
  mv "$dest.partial" "$dest"
  ln -s "$dest" "$wt/target"
  echo "moved $name ($size) -> $dest"
  moved=$((moved + 1))
done
echo "migrate: moved $moved, skipped $skipped"
