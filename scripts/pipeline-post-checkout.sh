#!/usr/bin/env bash
# git post-checkout hook body (installed by scripts/pipeline-install-hooks.sh): give a new
# worktree its ./target symlink to the External build dir before anything builds in it, so a
# bare `cargo`, a lint that shells out to cargo, or a lane's first build cannot start filling
# the internal disk. Cheap and idempotent on every checkout; never fails the checkout.
[[ -e target || -L target ]] && exit 0
source "$(dirname "${BASH_SOURCE[0]}")/pipeline-build-root.sh"
top="$(git rev-parse --show-toplevel 2>/dev/null)" || exit 0
fn64_build_root_link "$top" "${FN64_BUILD_ROOT:-/Volumes/External/fn64-builds}" 2>/dev/null || true
exit 0
