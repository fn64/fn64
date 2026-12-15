#!/usr/bin/env bash
# Move each idle worktree's ./target to $FN64_BUILD_ROOT/targets/<worktree>/target and leave
# a symlink, so tools that hard-code ./target still work. One worktree at a time.
#
#   scripts/pipeline-migrate-targets.sh [--dry-run] [--worktree PATH]... [--skip NAME]... [--idle-min N]
#
# Idle = no build process (cargo, rustc, nextest, a gate, a land, a slot wait, a binary run from
# target/) has the worktree path in its command line or as its working
# directory (a queued gate waiting for a slot is caught by the cwd), and nothing in the
# first levels of target/ changed in the last --idle-min minutes (default 10). Anything else is skipped
# and reported; re-run later. Never deletes a worktree, a branch or a source file.
# Run from any checkout of the repository; only this script's own PID is excluded
# from the busy check, and it kills nothing.
set -euo pipefail

root="${FN64_BUILD_ROOT:-/Volumes/External/fn64-builds}"
dry=0
only=()
idle_min=10
skip=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run) dry=1; shift ;;
    --worktree) only+=("$2"); shift 2 ;;
    --skip) skip+=("$2"); shift 2 ;;
    --idle-min) idle_min="$2"; shift 2 ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
done
[[ -d "$root" ]] || { echo "migrate: $root is not mounted" >&2; exit 1; }

if [[ ${#only[@]} -gt 0 ]]; then worktrees=("${only[@]}")
else
  worktrees=()
  while IFS= read -r w; do worktrees+=("$w"); done < <(git worktree list --porcelain | sed -n 's/^worktree //p')
fi

# Build-ish processes only: an agent session sitting in its worktree is not a build.
build_re='cargo|rustc|nextest|build-slot|pipeline-slot|local-gate\.sh|land\.sh|pipeline-gate-run|target/(debug|release)/'
procs="$(ps -axo pid=,command= | grep -E "$build_re" | grep -v -e 'grep -E' -e pipeline-migrate-targets -e forma-mcp || true)"
cwds=""
while read -r pid; do
  [[ -z "$pid" ]] || cwds+="$(lsof -a -p "$pid" -d cwd -Fn 2>/dev/null | sed -n 's/^n//p' || true)"$'\n'
done < <(awk '{print $1}' <<<"$procs")
moved=0 skipped=0
for wt in "${worktrees[@]}"; do
  name="$(basename "$wt")"
  for x in ${skip[@]+"${skip[@]}"}; do
    [[ "$x" == "$name" ]] && { echo "skip  $name: --skip"; continue 2; }
  done
  [[ -d "$wt/target" && ! -L "$wt/target" ]] || { echo "skip  $name: no real target/"; continue; }
  if [[ "$(stat -f %d "$wt/target")" == "$(stat -f %d "$root")" ]]; then
    echo "skip  $name: target/ is already on the same volume as $root"; continue
  fi
  if grep -qF -- "$wt" <<<"$procs"; then
    echo "busy  $name: a process has the worktree in its command line"; skipped=$((skipped + 1)); continue
  fi
  if grep -qF -- "$wt" <<<"$cwds"; then
    echo "busy  $name: a process runs with the worktree as its working directory"; skipped=$((skipped + 1)); continue
  fi
  if [[ -n "$(find "$wt/target" -maxdepth 3 -mmin -"$idle_min" -print -quit 2>/dev/null)" ]]; then
    echo "busy  $name: target/ written in the last $idle_min minutes"; skipped=$((skipped + 1)); continue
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
