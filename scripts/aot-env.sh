#!/usr/bin/env bash
# Source in an AOT-only shell, then call fn64_aot_env from the checkout.
if [[ -n ${BASH_VERSION:-} && ${BASH_SOURCE[0]:-} == "$0" ]]; then
  echo 'Source this script, then call fn64_aot_env from the checkout.' >&2
  exit 2
fi

# Only the content-addressed shards are shared. Cargo writes per checkout.
fn64_aot_env() {
  local checkout aot_root target
  checkout=$(git rev-parse --show-toplevel) || return 1
  aot_root=${FN64_AOT_ROOT:-}
  if [[ -z $aot_root ]]; then
    if [[ ! -d /Volumes/External ]]; then
      echo 'Set FN64_AOT_ROOT to a private directory outside the checkout.' >&2
      return 1
    fi
    aot_root=/Volumes/External/fn64-builds/aot
  fi
  target=$(python3 - "$checkout" "$aot_root" <<'PY'
import hashlib
import os
import sys
from pathlib import Path

os.umask(0o077)
checkout, root = (Path(arg).resolve() for arg in sys.argv[1:])
if root.is_relative_to(checkout):
    sys.exit("FN64_AOT_ROOT must be outside the checkout")
key = hashlib.sha256(os.fsencode(checkout)).hexdigest()[:24]
target = root / "targets" / key
for directory in (root, root / "tmp", root / "targets", target):
    directory.mkdir(parents=True, exist_ok=True)
    info = directory.stat()
    if directory.is_symlink() or info.st_uid != os.getuid() or info.st_mode & 0o077:
        sys.exit("AOT directories must be private and owned by the current user")
print(target)
PY
  ) || return 1
  export FN64_AOT_ROOT="${target%/targets/*}"
  export TMPDIR="$FN64_AOT_ROOT/tmp"
  case "${CARGO_TARGET_DIR:-}" in
    ""|"$FN64_AOT_ROOT"/targets/*) export CARGO_TARGET_DIR="${CARGO_BUILD_TARGET_DIR:-$target}" ;;
  esac
}
