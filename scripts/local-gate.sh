#!/usr/bin/env bash
# Local landing gate: runs the commands .github/workflows/ci.yml runs, on this host.
# fn64 lands on main from local branches (scripts/land.sh); GitHub CI is a
# post-push signal for Linux, not a merge blocker (Windows CI is paused, docs/CI.md).
#
# The command list is derived from ci.yml by scripts/pipeline-ci-steps.py, so a
# check added to CI runs here without editing this file. Order: python lints
# and cargo deny (cheap, fail fast), clippy, workspace nextest, desktop tests.
#
# Usage: scripts/local-gate.sh [--fast] [--full] [--exhaustive] [--base REF] [--holder NAME] [--stale-ok] [--allow-regression CARD REASON] [--allow-hd-picture-change CARD REASON]
#   --holder  name for the gate's pidfile (default $FN64_LANE, else the branch); the gate
#          runs in its own process group, see scripts/pipeline-gate-run.py
#   --full  gate the full workspace (`clippy --workspace --all-targets`, `nextest --workspace`,
#          `build --workspace --all-targets`, Windows MSVC check, and all fast hygiene/policy lints)
#          while applying conservative, fail-closed diff-aware path gating to heavy optional suites,
#          `cargo hack`, standalone tool workspaces, and heavy Python script self-tests, and
#          deduplicating strictly redundant default-feature nextest reruns. The default (without
#          `--full`) gates the crates this branch changed plus their reverse dependencies
#          (scripts/pipeline-affected.py); GitHub CI and the scheduled run stay full
#   --exhaustive  (or FN64_GATE_EXHAUSTIVE=1) force every step unconditionally with no
#          deduplication or path gating (main-watch sets this automatically)
#   --base  compare against REF instead of the merge-base with origin/main
#   --fast  skip the full workspace nextest and the Metal GPU suite (python lints + clippy +
#          desktop tests + the fast feature lanes)
#   --stale-ok  gate a branch land.sh would refuse as stale (a deliberate diagnostic run); without
#          it a branch not on origin/main is refused before it queues for a slot and again once it
#          holds one (scripts/gate-fresh-preflight.sh). --fast (the train's gate) skips the check
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

fast=0
force_full=0
exhaustive=0
exhaustive_reason=""
stale_ok=0
plan_base=""
holder="${FN64_LANE:-$(git rev-parse --abbrev-ref HEAD)}"
flagship_args=()
args=("$@")
while [[ $# -gt 0 ]]; do
  case "$1" in
    --allow-regression)
      [[ $# -ge 3 ]] || { echo "expected --allow-regression CARD REASON" >&2; exit 2; }
      flagship_args+=(--allow-regression "$2" "$3"); shift 3 ;;
    --allow-hd-picture-change)
      [[ $# -ge 3 ]] || { echo "expected --allow-hd-picture-change CARD REASON" >&2; exit 2; }
      flagship_args+=(--allow-hd-picture-change "$2" "$3"); shift 3 ;;
    --fast) fast=1; shift ;;
    --full) force_full=1; shift ;;
    --exhaustive) exhaustive=1; force_full=1; exhaustive_reason="--exhaustive"; shift ;;
    --base) plan_base="$2"; shift 2 ;;
    --holder) holder="$2"; shift 2 ;;
    --stale-ok) stale_ok=1; shift ;;
    *) echo "local-gate: unknown arg: $1" >&2; exit 2 ;;
  esac
done

case "${FN64_GATE_EXHAUSTIVE:-0}" in
  1|true|TRUE|yes|YES|on|ON)
    exhaustive=1
    force_full=1
    [[ -z "$exhaustive_reason" ]] && exhaustive_reason="FN64_GATE_EXHAUSTIVE=${FN64_GATE_EXHAUSTIVE}"
    ;;
  0|""|false|FALSE|no|NO|off|OFF) ;;
  *) echo "local-gate: invalid FN64_GATE_EXHAUSTIVE=${FN64_GATE_EXHAUSTIVE} (expected 0/1/true/false)" >&2; exit 2 ;;
esac

if [[ "$holder" == "main-watch" || "${FN64_MAIN_WATCH:-0}" == "1" || "${FN64_GATE_CLASS:-}" == "watch" ]]; then
  exhaustive=1
  force_full=1
  [[ -z "$exhaustive_reason" ]] && exhaustive_reason="main-watch post-land full gate"
fi

if [[ $fast -eq 1 && $exhaustive -eq 1 ]]; then
  echo "local-gate: --fast and exhaustive mode ($exhaustive_reason) cannot be combined" >&2
  exit 2
fi

if [[ $exhaustive -eq 1 && -n "${FN64_GATE_PLAN:-}" ]]; then
  echo "local-gate: FN64_GATE_PLAN and exhaustive mode ($exhaustive_reason) cannot be combined" >&2
  exit 2
fi

if [[ -z "${PM_SLOT_CLASS:-}" ]]; then
  if [[ "$holder" == "main-watch" || "${FN64_MAIN_WATCH:-0}" == "1" ]]; then
    export PM_SLOT_CLASS=ci
  else
    export PM_SLOT_CLASS=land
  fi
fi

check_fresh=0
[[ $fast -eq 0 && $stale_ok -eq 0 ]] && check_fresh=1
# Only a standalone gate is checked: land.sh checks before it gates, and the train re-stacks what
# it lands (a main-watch revert lands through land.sh). FN64_GATE_FRESH carries the choice across
# the two re-execs below.
if [[ -z "${FN64_GATE_RUN:-}" ]]; then
  export FN64_GATE_FRESH=$check_fresh
  [[ $check_fresh -eq 1 ]] && scripts/gate-fresh-preflight.sh "before the slot wait"
fi

# Own process group + <git-common-dir>/fn64-gate-runs/<holder>.pid; stop only your own gate
# with `kill -TERM -- -"$(head -1 <pidfile>)"`, never `pkill -f local-gate.sh`.
if [[ -z "${FN64_GATE_RUN:-}" ]]; then
  exec python3 "$PWD/scripts/pipeline-gate-run.py" --holder "$holder" -- "$PWD/scripts/local-gate.sh" ${args[@]+"${args[@]}"}
fi

# Lifecycle and CPU records, once per gate (scripts/gate_measure.py), inside the supervisor so a
# standalone gate's pid is still the supervisor's. The wrapper only measures: it stays in the
# gate's process group, leaves stops to that group and exits as the gate did.
if [[ -z "${FN64_GATE_KEY:-}" && -f "$PWD/scripts/gate_measure.py" ]]; then
  exec python3 "$PWD/scripts/gate_measure.py" wrap --holder "$holder" -- "$PWD/scripts/local-gate.sh" ${args[@]+"${args[@]}"}
fi

# One Studio build slot for the whole gate (see scripts/pipeline-slot.sh).
if [[ -z "${FN64_BUILD_SLOT_HELD:-}" && "${FN64_BUILD_SLOT:-}" != "off" ]]; then
  exec "$PWD/scripts/pipeline-slot.sh" -- "$PWD/scripts/local-gate.sh" ${args[@]+"${args[@]}"}
fi
# Lifecycle record (scripts/gate_measure.py): the slot is held from here on.
python3 scripts/gate-timings.py event admitted target_dir="${CARGO_TARGET_DIR:-}" jobs="${CARGO_BUILD_JOBS:-6}" ||
  echo "local-gate: the admitted record was not written" >&2
# Main may have moved past the limit while this gate waited for its slot.
if [[ "${FN64_GATE_FRESH:-0}" == 1 ]]; then
  export FN64_GATE_FRESH=0
  scripts/gate-fresh-preflight.sh "after the slot wait"
fi

# A full pass on a clean tree records the same receipt land.sh checks, so gating a branch
# and then landing it runs the full gate once, not twice. The receipt carries the tree, step count,
# exit status, this run's log path and an HMAC; land-train.py rejects a receipt that lacks them,
# so never write one by hand.
gate_tree=""
if [[ ( $fast -eq 0 || ${FN64_GATE_CLASS:-} == train ) && -z "$(git status --porcelain --untracked-files=no)" ]]; then
  gate_tree="$(git rev-parse 'HEAD^{tree}')"
fi

export CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-6}"
export NEXTEST_TEST_THREADS="${NEXTEST_TEST_THREADS:-6}"
nextest_default="$NEXTEST_TEST_THREADS"
# While the build-pool concurrency trial runs (scripts/pipeline_trial.py), refresh_jobs matches
# nextest's threads to the jobs it picks; the trial removes this file when it rolls back.
trial_flag="$(git rev-parse --git-common-dir)/fn64-gate-runs/trial-nextest-match"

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
affected_plan="" full_scope_plan="" skipped_lanes_file="" step_reason_file="" lane_count_file=""
ran_standalone_file="" step_standalone_file="" flagship_receipt=""
gate_report() {
  local rc=$? verdict=pass
  set +e
  [[ -n "$flagship_receipt" ]] && rm -f "$flagship_receipt"
  [[ -n "$affected_plan" ]] && rm -f "$affected_plan"
  [[ -n "$full_scope_plan" ]] && rm -f "$full_scope_plan"
  [[ -n "$skipped_lanes_file" ]] && rm -f "$skipped_lanes_file"
  [[ -n "$step_reason_file" ]] && rm -f "$step_reason_file"
  [[ -n "$lane_count_file" ]] && rm -f "$lane_count_file"
  [[ -n "$ran_standalone_file" ]] && rm -f "$ran_standalone_file"
  [[ -n "$step_standalone_file" ]] && rm -f "$step_standalone_file"
  trap '' PIPE
  # The light stream ends its own process group, what its steps started included; the gate
  # only asks, by file, and never signals it by pid (kill -0 is a probe). The stream exits
  # only once that group is swept: its last SIGKILL takes the stream along.
  if [[ -n "$light_pid" ]]; then
    : > "$light_dir/stop"
    for _ in {1..80}; do kill -0 "$light_pid" 2>/dev/null || break; sleep 0.1; done
  fi
  [[ $gate_passed -eq 1 ]] || verdict="did not pass (status $rc; a signal stop can show 0)"
  python3 scripts/gate-timings.py top
  printf '== gate wall %ds, %s gate %s\n' "$(( $(date +%s) - gate_started ))" "$mode" "$verdict"
  return "$rc"
}
trap gate_report EXIT
# CARGO_BUILD_JOBS was picked once, when this gate got its slot; the slots held and the host
# load change over a gate's 15 minutes, so pick again before each cargo step
# (scripts/pipeline-slot-jobs.sh). Only when the slot wrapper chose the value itself.
refresh_jobs() {
  [[ "${FN64_BUILD_JOBS_AUTO:-}" == 1 && -n "${FN64_BUILD_JOBS_CLI:-}" ]] || return 0
  local picked
  export NEXTEST_TEST_THREADS="$nextest_default"
  picked="$(scripts/pipeline-slot-jobs.sh "$FN64_BUILD_JOBS_CLI" --pick 2>/dev/null)" || return 0
  [[ "$picked" =~ ^[0-9]+$ ]] || return 0
  export CARGO_BUILD_JOBS="$picked"
  [[ -f "$trial_flag" ]] && export NEXTEST_TEST_THREADS="$picked"
  return 0
}
step() { refresh_jobs; python3 scripts/gate-timings.py run --step "$1" -- "${@:2}"; }

# Scope: the changed crates plus their reverse dependencies, or the whole workspace. The plan
# file also goes to scripts/ci-feature-lanes.py, so every cargo step sees the same crate set.
python3 scripts/pipeline-affected.py --self-test >/dev/null
affected_plan="$(mktemp "${TMPDIR:-/tmp}/fn64-gate-plan.XXXXXX")"
if [[ -n "${FN64_GATE_PLAN:-}" ]]; then
  # Replay a saved plan, to time what a past commit's scope would have cost on this tree.
  # Such a run proves nothing about the tree, so it records no receipt.
  cp "$FN64_GATE_PLAN" "$affected_plan"
  gate_tree=""
else
  plan_args=(plan --out "$affected_plan")
  [[ $force_full -eq 1 ]] && plan_args+=(--full)
  [[ -n "$plan_base" ]] && plan_args+=(--base "$plan_base")
  python3 scripts/pipeline-affected.py "${plan_args[@]}" >/dev/null
fi
flagship_step="$(python3 scripts/pipeline-affected.py rewrite --plan "$affected_plan" -- "python3 scripts/flagship-card.py")"
if [[ -z "${FN64_GATE_PLAN:-}" ]]; then
  # Without a live main-watch backstop, affected Rust gates escalate to full workspace gating
  # (land-train.py rejects --scope affected when main-watch is down). Strictly non-Rust diffs
  # touch zero Rust/Cargo/C/shader/vendor or crate-referenced files, so they still run the fast
  # non-Rust gate unless --full or --exhaustive was passed explicitly.
  if [[ $force_full -eq 0 && "$(python3 scripts/pipeline-affected.py describe --plan "$affected_plan")" != non-rust:* ]] \
      && ! python3 scripts/main-watch.py alive >/dev/null 2>&1; then
    echo "local-gate: main-watch is not running, so nothing re-gates main in full after a landing: gating every crate" >&2
    force_full=1
    plan_args=(plan --out "$affected_plan" --full)
    [[ -n "$plan_base" ]] && plan_args+=(--base "$plan_base")
    python3 scripts/pipeline-affected.py "${plan_args[@]}" >/dev/null
  fi
fi
gate_scope="$(python3 scripts/pipeline-affected.py describe --plan "$affected_plan")"
gate_crates="$(python3 scripts/pipeline-affected.py describe --plan "$affected_plan" --crates)"
non_rust_mode=0
[[ "${gate_scope%%:*}" == "non-rust" ]] && non_rust_mode=1
printf '== gate scope: %s\n' "$gate_scope"
python3 scripts/gate-timings.py event started mode="$mode" scope="$gate_scope" run_id="$FN64_GATE_RUN_ID" ||
  echo "local-gate: the started record was not written" >&2
scope_cmd() { python3 scripts/pipeline-affected.py rewrite --plan "$affected_plan" --family "$1" -- "${@:2}"; }

python3 scripts/pipeline-ci-steps.py --self-test >/dev/null
python3 scripts/pipeline-gate-run.py --self-test >/dev/null
python3 scripts/gate-timings.py --self-test >/dev/null
python3 scripts/gate_measure.py --self-test >/dev/null
python3 scripts/pipeline_trial.py --self-test >/dev/null
python3 scripts/gate-light.py --self-test >/dev/null

# When running `--full` (or when `pipeline-affected.py` resolved to `full`) outside `--fast`
# and outside a replayed `FN64_GATE_PLAN`, compute the conservative, fail-closed diff-aware
# full-gate plan. In `--exhaustive` mode (or whenever a workspace-wide trigger / missing base /
# empty diff hits), `full_scope_plan` resolves to `exhaustive: true` and every step runs
# unconditionally.
use_full_scope=0
if [[ $fast -eq 0 && -z "${FN64_GATE_PLAN:-}" && "${gate_scope%%:*}" == "full" ]]; then
  full_scope_plan="$(mktemp "${TMPDIR:-/tmp}/fn64-full-scope.XXXXXX")"
  full_plan_args=(plan-full --out "$full_scope_plan")
  [[ -n "$plan_base" ]] && full_plan_args+=(--base "$plan_base")
  if [[ $exhaustive -eq 1 ]]; then
    full_plan_args+=(--exhaustive --reason "$exhaustive_reason")
  fi
  python3 scripts/gate-light.py "${full_plan_args[@]}"
  full_scope_desc="$(python3 scripts/gate-light.py describe-full --plan "$full_scope_plan")"
  printf '== full-gate plan: %s\n' "$full_scope_desc"
  if [[ "$full_scope_desc" == "full (diff-scoped:"* ]]; then
    use_full_scope=1
  fi
fi

# Light steps (`# local-gate: light` in ci.yml) are Python checks that start no cargo. They run
# in a background stream while the cargo steps hold the build slot, so their CPU-light wall time
# overlaps the builds. FN64_GATE_LIGHT=off runs them inline, in order.
if [[ $fast -eq 1 ]]; then
  skip=(--skip test --skip full --skip lightfull); light_families=(--only light)
else
  skip=(); light_families=(--only light --only lightfull)
fi
if [[ "${FN64_GATE_LIGHT:-on}" == "off" ]]; then
  listing=$(python3 scripts/pipeline-ci-steps.py --with-family ${skip[@]+"${skip[@]}"})
  light_listing=""
else
  listing=$(python3 scripts/pipeline-ci-steps.py --with-family ${skip[@]+"${skip[@]}"} --skip light --skip lightfull)
  light_listing=$(python3 scripts/pipeline-ci-steps.py "${light_families[@]}")
fi
[[ -n "$listing" ]] || { echo "local-gate: no steps parsed from ci.yml" >&2; exit 1; }

if [[ $use_full_scope -eq 1 && -n "$light_listing" ]]; then
  light_listing="$(python3 scripts/gate-light.py filter-light --plan "$full_scope_plan" <<< "$light_listing")"
fi

light_poll() {
  [[ -n "$light_rc" && -s "$light_rc" ]] || return 0
  printf '\n== light step failed: %s' "$(cat "$light_rc")"
  cat "$light_log"
  exit 1
}
light_jobs="${FN64_GATE_LIGHT_JOBS:-$(python3 scripts/gate-light.py light-jobs)}"
[[ "$light_jobs" =~ ^[1-9][0-9]*$ ]] || { echo "local-gate: invalid FN64_GATE_LIGHT_JOBS=$light_jobs" >&2; exit 2; }
if [[ -n "$light_listing" ]]; then
  light_dir="$(mktemp -d)"; light_log="$light_dir/log"; light_rc="$light_dir/rc"
  light_steps=$(grep -c . <<< "$light_listing")
  printf '\n== %d light steps start in the background (scripts/gate-light.py, jobs=%s)\n' "$light_steps" "$light_jobs"
  python3 scripts/gate-light.py stream --log "$light_log" --rc "$light_rc" --parent $$ \
    --stop-file "$light_dir/stop" --jobs "$light_jobs" <<< "$light_listing" &
  light_pid=$!
fi

count=0
# Fast working-tree hygiene check (conflict markers / trailing whitespace in uncommitted edits).
# Separate lines so `set -e` enforces both checks independently.
if [[ $fast -eq 0 ]]; then
  git diff --check
  git diff --cached --check
fi

workspace_nextest_ran=0
cover_shell=0
step_reason_file="$(mktemp "${TMPDIR:-/tmp}/fn64-step-reason.XXXXXX")"
ran_standalone_file="$(mktemp "${TMPDIR:-/tmp}/fn64-standalone.XXXXXX")"
step_standalone_file="$(mktemp "${TMPDIR:-/tmp}/fn64-step-standalone.XXXXXX")"
while IFS=$'\t' read -r family ci_cmd; do
  : > "$step_standalone_file"
  if [[ "$family" == flagship ]]; then
    if [[ -z "$flagship_step" ]]; then
      echo "== skipped private play (no engine or app changes)"
      continue
    fi
    flagship_receipt="$(mktemp "${TMPDIR:-/tmp}/fn64-flagship.XXXXXX")"
    printf '\n== %s\n' "$ci_cmd"
    step "$ci_cmd" python3 scripts/flagship-card.py --receipt "$flagship_receipt" ${flagship_args[@]+"${flagship_args[@]}"} </dev/null
    count=$((count + 1))
    continue
  fi
  if [[ $use_full_scope -eq 1 ]]; then
    filter_args=(filter-step --plan "$full_scope_plan" --family "$family" --reason-out "$step_reason_file" --ran-standalone-file "$ran_standalone_file" --record-standalone-out "$step_standalone_file" --workspace-build-planned)
    [[ $workspace_nextest_ran -eq 1 ]] && filter_args+=(--workspace-nextest-ran)
    cmd="$(python3 scripts/gate-light.py "${filter_args[@]}" -- "$ci_cmd")"
    if [[ -z "$cmd" ]]; then
      reason="$(cat "$step_reason_file" 2>/dev/null || echo "diff-scoped")"
      printf '\n== skipped (%s): %s\n' "$reason" "$ci_cmd"
      continue
    fi
  else
    cmd="$(scope_cmd "$family" "$ci_cmd")"
    if [[ -z "$cmd" ]]; then
      if [[ $non_rust_mode -eq 1 ]]; then
        printf '\n== skipped (non-rust gate scope): %s\n' "$ci_cmd"
      else
        printf '\n== skipped (no affected crate): %s\n' "$ci_cmd"
      fi
      continue
    fi
  fi
  # Workspace feature unification differs. Defer the standalone run until the
  # portable lane proves identical shell features or executes the fallback.
  if [[ $workspace_nextest_ran -eq 1 && "$cmd" == "cargo nextest run -p fn64-shell" ]]; then
    cover_shell=1
    continue
  fi
  printf '\n== %s\n' "$cmd"
  step "$cmd" bash -c "$cmd" </dev/null
  if [[ "$cmd" == "cargo nextest run --workspace" ]]; then
    workspace_nextest_ran=1
  fi
  if [[ -s "$step_standalone_file" ]]; then
    cat "$step_standalone_file" >> "$ran_standalone_file"
  fi
  count=$((count + 1))
  light_poll
done <<< "$listing"

# In non-rust gate scope, also run the gate-scope regression suite so changes to
# pipeline-affected.py / local-gate.sh / gate-light.py / cargo-slot.sh are always pinned.
if [[ $non_rust_mode -eq 1 && -f scripts/test-local-gate-scope.py ]]; then
  printf '\n== python3 scripts/test-local-gate-scope.py\n'
  step "python3 scripts/test-local-gate-scope.py" python3 scripts/test-local-gate-scope.py </dev/null
  count=$((count + 1))
  light_poll
fi

# The workspace nextest above just built every test target, so building them again must
# compile nothing. A crate that rebuilds has a build script whose rerun inputs never
# settle, and every gate step that touches it pays again (scripts/check-fresh-build.py).
if [[ $fast -eq 0 && $non_rust_mode -eq 0 ]]; then
  python3 scripts/check-fresh-build.py --self-test >/dev/null
  fresh_cmd="$(scope_cmd test cargo test --workspace --no-run)"
  if [[ -n "$fresh_cmd" ]]; then
    printf '\n== no-op rebuild check\n'
    # shellcheck disable=SC2086 -- the rewritten command is shell-quoted tokens
    step "no-op rebuild check" python3 scripts/check-fresh-build.py -- $fresh_cmd
    count=$((count + 1))
  fi
fi

# Portable feature-configuration lanes (portable-tests.yml), on this host:
# scripts/ci-feature-lanes.py reads .github/ci/feature-lanes.json, the same data
# CI fans out, so a lane added there runs here. --fast is the cheap subset.
# In diff-scoped `--full` mode, gate-light.py run-lanes runs only touched/rdep feature lanes
# and deduplicates pure default-feature passes already executed by `cargo nextest run --workspace`.
# In non-rust gate scope, all feature lanes are skipped (zero Rust/Cargo/C/shader changes).
skipped_lanes_file="$(mktemp "${TMPDIR:-/tmp}/fn64-gate-skipped.XXXXXX")"
if [[ $non_rust_mode -eq 1 ]]; then
  : > "$skipped_lanes_file"
  printf '\n== skipped feature lanes (non-rust gate scope)\n'
elif [[ $use_full_scope -eq 1 ]]; then
  : > "$skipped_lanes_file"
  lane_count_file="$(mktemp "${TMPDIR:-/tmp}/fn64-lane-count.XXXXXX")"
  run_lane_args=(run-lanes --plan "$full_scope_plan" --ran-standalone-file "$ran_standalone_file" --count-out "$lane_count_file")
  [[ $cover_shell -eq 1 ]] && run_lane_args+=(--cover-shell)
  [[ $workspace_nextest_ran -eq 1 ]] && run_lane_args+=(--workspace-nextest-ran)
  refresh_jobs
  printf '\n== python3 scripts/gate-light.py %s\n' "${run_lane_args[*]}"
  python3 scripts/gate-light.py "${run_lane_args[@]}"
  lane_ran="$(cat "$lane_count_file" 2>/dev/null || echo 1)"
  [[ "$lane_ran" =~ ^[0-9]+$ && "$lane_ran" -gt 0 ]] && count=$((count + lane_ran)) || count=$((count + 1))
else
  lane_args=(local --plan "$affected_plan" --skipped-out "$skipped_lanes_file")
  [[ $cover_shell -eq 1 ]] && lane_args+=(--cover-shell)
  [[ $fast -eq 1 ]] && lane_args+=(--fast)
  refresh_jobs
  printf '\n== python3 scripts/ci-feature-lanes.py %s\n' "${lane_args[*]}"
  python3 scripts/ci-feature-lanes.py "${lane_args[@]}"
  count=$((count + 1))
fi

# Windows compiles here, not on GitHub (docs/CI.md): type-check the workspace for
# the MSVC target. It does not link or run anything, so it needs no Windows host.
# Full mode only; the first build of a checkout is cold, later ones take seconds.
if [[ $fast -eq 0 && $non_rust_mode -eq 0 ]]; then
  win_target=x86_64-pc-windows-msvc
  rustup target list --installed | grep -qx "$win_target" \
    || { echo "local-gate: missing rust target $win_target; run: rustup target add $win_target" >&2; exit 1; }
  win_cmd="$(scope_cmd clippy cargo check --workspace --target "$win_target" -q)"
  if [[ -n "$win_cmd" ]]; then
    printf '\n== %s\n' "$win_cmd"
    (
      if [[ "$(uname -s)" == Darwin ]]; then
        # The relay's native TLS dependency needs MSVC headers even for cargo check.
        clang_cl="$(command -v clang-cl || true)"
        if [[ -z "$clang_cl" ]] && command -v brew >/dev/null; then
          clang_cl="$(brew --prefix llvm 2>/dev/null || true)/bin/clang-cl"
        fi
        archiver="$(dirname "$clang_cl")/llvm-lib"
        if [[ ! -x "$clang_cl" || ! -x "$archiver" ]]; then
          echo "local-gate: install LLVM (brew install llvm) with clang-cl and llvm-lib" >&2
          exit 1
        fi
        xwin="${FN64_XWIN_ROOT:-$HOME/Library/Caches/cargo-xwin/xwin}"
        includes=""
        for header in crt/include/vcruntime.h sdk/include/{ucrt/stdlib.h,um/Windows.h,shared/winerror.h,winrt/roapi.h}; do
          if [[ ! -f "$xwin/$header" ]]; then
            echo "local-gate: missing $header in $xwin. Install cargo-xwin and provision the MSVC SDK (docs/CI.md)." >&2
            exit 1
          fi
          includes+=" -imsvc$xwin/${header%/*}"
        done
        export CC_x86_64_pc_windows_msvc="$clang_cl" CXX_x86_64_pc_windows_msvc="$clang_cl"
        export AR_x86_64_pc_windows_msvc="$archiver"
        export CFLAGS_x86_64_pc_windows_msvc="--target=$win_target$includes"
        export CXXFLAGS_x86_64_pc_windows_msvc="$CFLAGS_x86_64_pc_windows_msvc"
      fi
      step "$win_cmd" bash -c "$win_cmd" </dev/null
    )
    count=$((count + 1))
  fi
fi

if [[ -n "$light_pid" ]]; then
  printf '\n== waiting for the light steps\n'
  wait "$light_pid" || true
  light_pid=""
  light_poll
  python3 scripts/gate-light.py verdict --rc "$light_rc" || { cat "$light_log"; exit 1; }
  cat "$light_log"
  count=$((count + light_steps))
fi

printf '\n== local gate steps passed at %s (%d steps)\n' "$(git rev-parse --short HEAD)" "$count"
if [[ -n "$gate_tree" && "$(git rev-parse 'HEAD^{tree}')" == "$gate_tree" \
      && -z "$(git status --porcelain --untracked-files=no)" ]]; then
  [[ -n "$gate_log" ]] || { echo "local-gate: no gate log, so no receipt can be recorded" >&2; exit 1; }
  skipped_lanes="$(cat "$skipped_lanes_file")" \
    || { echo "local-gate: cannot read the skipped lanes, so no receipt can be recorded" >&2; exit 1; }
  receipt_scope="${gate_scope%%:*}"
  receipt_scoped=0
  receipt_non_rust=0
  if [[ $use_full_scope -eq 1 ]]; then
    receipt_scoped=1
  elif [[ $non_rust_mode -eq 1 ]]; then
    # Record a scoped non-Rust receipt (`exhaustive: false`, `non_rust: true`) so plain
    # `land.sh` accepts strictly non-Rust commits without Rust compilation, while both
    # `land.sh --full` (`has-receipt --full`) and `main-watch` (`--exhaustive`) reject it.
    receipt_scope="full"
    receipt_scoped=1
    receipt_non_rust=1
  fi
  receipt_cmd=(python3 scripts/land-train.py record-receipt --tree "$gate_tree" --head "$(git rev-parse HEAD)"
    --steps "$count" --holder "$holder" --run-id "$FN64_GATE_RUN_ID" --log "$gate_log"
    --scope "$receipt_scope" --crates "$gate_crates" --skipped-lanes="$skipped_lanes")
  [[ -n "$flagship_receipt" ]] && receipt_cmd+=(--flagship "$flagship_receipt")
  [[ $fast -eq 1 ]] && receipt_cmd+=(--train)
  [[ $receipt_scoped -eq 1 ]] && receipt_cmd+=(--scoped)
  [[ $receipt_non_rust -eq 1 ]] && receipt_cmd+=(--non-rust)
  "${receipt_cmd[@]}" \
    || { echo "local-gate: could not record the receipt" >&2; exit 1; }
  printf '== receipt recorded for tree %s\n' "$gate_tree"
fi
gate_passed=1
printf '== local gate PASS\n'
