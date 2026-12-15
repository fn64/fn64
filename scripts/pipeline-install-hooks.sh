#!/usr/bin/env bash
# Install the shared post-checkout hook (once per host; every worktree of this repository uses
# the common git dir's hooks). `git worktree add` runs it with the new worktree as the working
# directory, so T3-created, lane-created and train worktrees all get ./target -> External.
# The hook calls scripts/pipeline-post-checkout.sh from the checked-out tree, so it is a no-op
# for a branch that predates it. A foreign post-checkout hook is left alone and reported.
set -euo pipefail
common="$(git rev-parse --git-common-dir)"
hook="$common/hooks/post-checkout"
mark="# fn64-pipeline-post-checkout"
mkdir -p "$common/hooks"
if [[ -e "$hook" ]] && ! grep -qF "$mark" "$hook"; then
  echo "install-hooks: $hook exists and is not ours; chain scripts/pipeline-post-checkout.sh from it by hand" >&2
  exit 1
fi
cat > "$hook" <<HOOK
#!/bin/sh
$mark
top=\$(git rev-parse --show-toplevel 2>/dev/null) || exit 0
[ -x "\$top/scripts/pipeline-post-checkout.sh" ] && "\$top/scripts/pipeline-post-checkout.sh" "\$@"
exit 0
HOOK
chmod +x "$hook"
echo "install-hooks: installed $hook"
