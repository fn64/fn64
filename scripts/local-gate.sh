#!/usr/bin/env bash
# Local landing gate: runs the commands .github/workflows/ci.yml runs, on this host.
# fn64 lands on main from local branches (scripts/land.sh); GitHub CI is a
# post-push signal for Linux, not a merge blocker (Windows CI is paused, docs/CI.md).
#
# The command list is derived from ci.yml by scripts/pipeline-ci-steps.py, so a
# check added to CI runs here without editing this file. Order: python lints
# and cargo deny (cheap, fail fast), clippy, workspace nextest, desktop tests.
#
# Usage: scripts/local-gate.sh [--fast] [--holder NAME]
#   --holder  name for the gate's pidfile (default $FN64_LANE, else the branch); the gate
#          runs in its own process group, see scripts/pipeline-gate-run.py
#   --fast  skip the full workspace nextest and the Metal GPU suite (python lints + clippy +
#          desktop tests + the fast feature lanes)
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

fast=0
holder="${FN64_LANE:-$(git rev-parse --abbrev-ref HEAD)}"
args=("$@")
while [[ $# -gt 0 ]]; do
  case "$1" in
    --fast) fast=1; shift ;;
    --holder) holder="$2"; shift 2 ;;
    *) echo "local-gate: unknown arg: $1" >&2; exit 2 ;;
  esac
done

# Own process group + <git-common-dir>/fn64-gate-runs/<holder>.pid; stop only your own gate
# with `kill -TERM -- -"$(head -1 <pidfile>)"`, never `pkill -f local-gate.sh`.
if [[ -z "${FN64_GATE_RUN:-}" ]]; then
  exec python3 "$PWD/scripts/pipeline-gate-run.py" --holder "$holder" -- "$PWD/scripts/local-gate.sh" ${args[@]+"${args[@]}"}
fi

# One Studio build slot for the whole gate (see scripts/pipeline-slot.sh).
if [[ -z "${FN64_BUILD_SLOT_HELD:-}" && "${FN64_BUILD_SLOT:-}" != "off" ]]; then
  exec "$PWD/scripts/pipeline-slot.sh" -- "$PWD/scripts/local-gate.sh" ${args[@]+"${args[@]}"}
fi

# A full pass on a clean tree records the same receipt land.sh checks, so gating a branch
# and then landing it runs the full gate once, not twice. The receipt carries the tree, step count,
# exit status, this run's log path and an HMAC; land-train.py rejects a receipt that lacks them,
# so never write one by hand.
gate_tree=""
if [[ $fast -eq 0 && -z "$(git status --porcelain --untracked-files=no)" ]]; then
  gate_tree="$(git rev-parse 'HEAD^{tree}')"
fi

export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-6}"
export NEXTEST_TEST_THREADS="${NEXTEST_TEST_THREADS:-6}"

# Per-step wall time: one JSON line per step in $FN64_GATE_TIMINGS (set by
# pipeline-gate-run.py, next to the pidfile), slowest steps printed on exit.
mode=full; [[ $fast -eq 1 ]] && mode=fast
export FN64_GATE_MODE=$mode FN64_GATE_RUN_ID="$(date +%Y%m%dT%H%M%S)-$$"
export FN64_GATE_TIMINGS="${FN64_GATE_TIMINGS:-$(git rev-parse --git-common-dir)/fn64-gate-runs/$(printf %s "$holder" | tr -c 'A-Za-z0-9._-' _).timings.jsonl}"
mkdir -p "$(dirname "$FN64_GATE_TIMINGS")" 2>/dev/null || echo "local-gate: step timings unavailable at $FN64_GATE_TIMINGS" >&2
gate_log_dir="$(git rev-parse --git-common-dir)/fn64-gate-logs"
gate_log="$gate_log_dir/$(printf %s "$holder" | tr -c 'A-Za-z0-9._-' _)-$FN64_GATE_RUN_ID.log"
if mkdir -p "$gate_log_dir" 2>/dev/null && : >"$gate_log" 2>/dev/null; then
  find "$gate_log_dir" -name '*.log' -mtime +7 -delete 2>/dev/null || true
  exec > >(tee -a "$gate_log") 2>&1
else
  gate_log=""
fi
gate_started=$(date +%s)
gate_passed=0
light_pid="" light_log="" light_rc="" light_steps=0
gate_report() {
  local rc=$? verdict=pass
  set +e
  trap '' PIPE
  if [[ -n "$light_pid" ]] && kill -0 "$light_pid" 2>/dev/null; then
    pkill -TERM -P "$light_pid" 2>/dev/null; kill -TERM "$light_pid" 2>/dev/null
  fi
  [[ $gate_passed -eq 1 ]] || verdict="did not pass (status $rc; a signal stop can show 0)"
  python3 scripts/gate-timings.py top
  printf '== gate wall %ds, %s gate %s\n' "$(( $(date +%s) - gate_started ))" "$mode" "$verdict"
  return "$rc"
}
trap gate_report EXIT
step() { python3 scripts/gate-timings.py run --step "$1" -- "${@:2}"; }

python3 scripts/pipeline-ci-steps.py --self-test >/dev/null
python3 scripts/pipeline-gate-run.py --self-test >/dev/null
python3 scripts/gate-timings.py --self-test >/dev/null
python3 scripts/gate-light.py --self-test >/dev/null
# Light steps (`# local-gate: light` in ci.yml) are Python checks that start no cargo. They run
# one after another in a background stream while the cargo steps hold the build slot, so their
# CPU-light wall time overlaps the builds. FN64_GATE_LIGHT=off runs them inline, in order.
if [[ $fast -eq 1 ]]; then
  skip=(--skip test --skip full --skip lightfull); light_families=(--only light)
else
  skip=(); light_families=(--only light --only lightfull)
fi
if [[ "${FN64_GATE_LIGHT:-on}" == "off" ]]; then
  listing=$(python3 scripts/pipeline-ci-steps.py ${skip[@]+"${skip[@]}"})
  light_listing=""
else
  listing=$(python3 scripts/pipeline-ci-steps.py ${skip[@]+"${skip[@]}"} --skip light --skip lightfull)
  light_listing=$(python3 scripts/pipeline-ci-steps.py "${light_families[@]}")
fi
[[ -n "$listing" ]] || { echo "local-gate: no steps parsed from ci.yml" >&2; exit 1; }

light_poll() {
  [[ -n "$light_rc" && -s "$light_rc" ]] || return 0
  printf '\n== light step failed: %s' "$(cat "$light_rc")"
  cat "$light_log"
  exit 1
}
if [[ -n "$light_listing" ]]; then
  light_dir="$(mktemp -d)"; light_log="$light_dir/log"; light_rc="$light_dir/rc"
  light_steps=$(grep -c . <<< "$light_listing")
  printf '\n== %d light steps start in the background (scripts/gate-light.py)\n' "$light_steps"
  python3 scripts/gate-light.py stream --log "$light_log" --rc "$light_rc" <<< "$light_listing" &
  light_pid=$!
fi

count=0
while IFS= read -r cmd; do
  printf '\n== %s\n' "$cmd"
  step "$cmd" bash -c "$cmd" </dev/null
  count=$((count + 1))
  light_poll
done <<< "$listing"

# The workspace nextest above just built every test target, so building them again must
# compile nothing. A crate that rebuilds has a build script whose rerun inputs never
# settle, and every gate step that touches it pays again (scripts/check-fresh-build.py).
if [[ $fast -eq 0 ]]; then
  python3 scripts/check-fresh-build.py --self-test >/dev/null
  printf '\n== no-op rebuild check\n'
  step "no-op rebuild check" python3 scripts/check-fresh-build.py -- cargo test --workspace --no-run
  count=$((count + 1))
fi

# Portable feature-configuration lanes (portable-tests.yml), on this host:
# scripts/ci-feature-lanes.py reads .github/ci/feature-lanes.json, the same data
# CI fans out, so a lane added there runs here. --fast is the cheap subset.
lane_args=(local)
[[ $fast -eq 1 ]] && lane_args+=(--fast)
printf '\n== python3 scripts/ci-feature-lanes.py %s\n' "${lane_args[*]}"
python3 scripts/ci-feature-lanes.py "${lane_args[@]}"
count=$((count + 1))

# Windows compiles here, not on GitHub (docs/CI.md): type-check the workspace for
# the MSVC target. It does not link or run anything, so it needs no Windows host.
# Full mode only; the first build of a checkout is cold, later ones take seconds.
if [[ $fast -eq 0 ]]; then
  win_target=x86_64-pc-windows-msvc
  rustup target list --installed | grep -qx "$win_target" \
    || { echo "local-gate: missing rust target $win_target; run: rustup target add $win_target" >&2; exit 1; }
  printf '\n== cargo check --workspace --target %s\n' "$win_target"
  step "cargo check --workspace --target $win_target" cargo check --workspace --target "$win_target" -q
  count=$((count + 1))
fi

if [[ -n "$light_pid" ]]; then
  printf '\n== waiting for the light steps\n'
  wait "$light_pid" || true
  light_pid=""
  light_poll
  cat "$light_log"
  count=$((count + light_steps))
fi

printf '\n== local gate steps passed at %s (%d steps)\n' "$(git rev-parse --short HEAD)" "$count"
if [[ -n "$gate_tree" && "$(git rev-parse 'HEAD^{tree}')" == "$gate_tree" \
      && -z "$(git status --porcelain --untracked-files=no)" ]]; then
  [[ -n "$gate_log" ]] || { echo "local-gate: no gate log, so no receipt can be recorded" >&2; exit 1; }
  python3 scripts/land-train.py record-receipt --tree "$gate_tree" --head "$(git rev-parse HEAD)" \
    --steps "$count" --holder "$holder" --run-id "$FN64_GATE_RUN_ID" --log "$gate_log" \
    || { echo "local-gate: could not record the receipt" >&2; exit 1; }
  printf '== receipt recorded for tree %s\n' "$gate_tree"
fi
gate_passed=1
printf '== local gate PASS\n'
