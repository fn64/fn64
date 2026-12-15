#!/usr/bin/env bash
# What did GitHub CI say about main? fn64 lands without waiting on CI
# (scripts/land.sh), so this is how lanes and the CoS read the post-push signal.
#
#   scripts/ci-main-status.sh            latest completed, non-cancelled run per workflow on main
#                                        (a cancelled run is a push that superseded it, not a result)
#   scripts/ci-main-status.sh --issues   also list open cross-platform issues
#
# Needs an authenticated `gh`. Exit status 1 when a latest required run failed;
# the "known-failing (tracked)" jobs are expected red and are reported apart.
set -euo pipefail
repo="${FN64_REPO:-fn64/fn64}"

show_issues=0
[[ "${1:-}" == "--issues" ]] && show_issues=1

status=0
for wf in "CI" "Portable tests" "Scheduled main CI" "RT64 oracle parity"; do
  runs="$(gh run list --repo "$repo" --branch main --workflow "$wf" --limit 30 \
    --json databaseId,status,conclusion,headSha,createdAt,url)"
  run="$(jq -c '[.[] | select(.status=="completed" and .conclusion!="cancelled")][0] // empty' <<<"$runs")"
  if [[ -z "$run" ]]; then
    echo "== $wf: no completed, non-cancelled run among the last 30 on main"
    continue
  fi
  newer="$(jq -r --argjson r "$run" '[.[] | select(.createdAt > $r.createdAt and .conclusion=="cancelled")] | length' <<<"$runs")"
  [[ "$newer" == 0 ]] || echo "   ($newer newer run(s) cancelled by later pushes, skipped)"
  id="$(jq -r .databaseId <<<"$run")"
  echo "== $wf: $(jq -r '.conclusion' <<<"$run") @ $(jq -r '.headSha[0:8]' <<<"$run") ($(jq -r .createdAt <<<"$run"))"
  echo "   $(jq -r .url <<<"$run")"
  gh run view "$id" --repo "$repo" --json jobs --jq '
    .jobs[] | select(.conclusion=="failure")
    | "   " + (if (.name | test("known-failing")) then "TRACKED " else "FAILED  " end) + .name + "  " + .url' || true
  if gh run view "$id" --repo "$repo" --json jobs \
      --jq '.jobs[] | select(.conclusion=="failure" and (.name|test("known-failing")|not)) | .name' | grep -q .; then
    status=1
  fi
done

if [[ $show_issues -eq 1 ]]; then
  echo "== open cross-platform issues"
  gh issue list --repo "$repo" --label cross-platform --state open --limit 100 \
    --json number,title,labels --jq '.[] | "   #\(.number) [\([.labels[].name | select(. == "linux" or . == "windows")] | join(","))] \(.title)"'
fi
exit $status
