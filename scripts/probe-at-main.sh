#!/usr/bin/env bash
# Build an in-tree run tool at one commit and print the binary's absolute path.
# Corpus probes, sweeps and captures run this instead of a private checkout, so
# every lane measures the same code and picks up each landing.
#
# Usage: scripts/probe-at-main.sh [--ref REF] [--tool k10-probe|corpus-reel|stage-d]
#                                 [--aot ROM [--profile PRESET] [--receipt FILE]]
#                                 [--no-fetch] [--holder NAME] [-- TOOL-ARGS...]
#   --ref     commit-ish to build (default origin/main, fetched first). A local
#             branch works: worktrees share one object store.
#   --tool    tools/<tool> to build (default k10-probe).
#   --aot     build a generated K10 field driver in the private AOT root.
#             The profile defaults to gate. With --, supplies --rom itself.
#   --receipt save the AOT build report, including typed refusals, locally.
#   -- ARGS   run the binary with ARGS while holding one `run` slot
#             (pipeline-slot.sh --pool run, holder NAME) instead of printing
#             its path; the exit status is the tool's.
#
# Cache: <git-common-dir>/fn64-tool-cache/ (or $FN64_TOOL_CACHE), shared by
# every worktree of the clone.
#   bin/<tool>/<sha>/<binary>   one binary per tool and commit, reused until removed
#   build.lock                  OS file lock (with-file-lock.py): one build at a time;
#                               it saves duplicate work only, since each build has
#                               its own export, cargo locks target/ itself and the
#                               binary is published by rename. On Windows the
#                               lock dies with its python wrapper; a wrapper killed
#                               mid-build with a second build racing it can let
#                               the second build's executable be copied (known
#                               limitation, not reproduced)
#   work/<tool>.XXXXXX/         `git archive` export of <sha>, made fresh per build
#                               and deleted after it; nothing else is ever cleaned
#   target/<tool>/              CARGO_TARGET_DIR; registry dependencies stay built
# The build runs inside the export (its cargo config and toolchain pin, not the
# caller's), holds one build slot (pipeline-slot.sh), and stamps
# FN64_BUILD_SHA=<sha> and FN64_BUILD_DIRTY=false into tools that report them.
# Needs python3 (or python) for the lock. Cargo also merges any
# .cargo/config.toml above the cache (the default cache sits in the main
# checkout's .git): the commit's own config wins on scalar keys, arrays such
# as rustflags are concatenated.
# Without `--`, stdout is the binary path and nothing else; progress goes to stderr.
set -euo pipefail
export PM_SLOT_CLASS="${PM_SLOT_CLASS:-candidate}"

ref="origin/main"
tool="k10-probe"
fetch=1
holder=""
run=0
locked=0
aot=""
profile=""
receipt=""
value() {
  [[ $# -ge 2 && -n "$2" ]] || { echo "probe-at-main: $1 needs a value" >&2; exit 2; }
}
while [[ $# -gt 0 ]]; do
  case "$1" in
    --ref) value "$@"; ref="$2"; shift 2 ;;
    --tool) value "$@"; tool="$2"; shift 2 ;;
    --aot) value "$@"; aot="$2"; shift 2 ;;
    --profile) value "$@"; profile="$2"; shift 2 ;;
    --receipt) value "$@"; receipt="$2"; shift 2 ;;
    --no-fetch) fetch=0; shift ;;
    --locked-build) locked=1; shift ;; # internal: re-entry under build.lock
    --holder) value "$@"; holder="$2"; shift 2 ;;
    --) run=1; shift; break ;;
    -h|--help) awk 'NR > 1 && !/^#/ { exit } NR > 1 { sub(/^# ?/, ""); print }' "$0"; exit 0 ;;
    *) echo "probe-at-main: unknown argument $1" >&2; exit 2 ;;
  esac
done

stamped=0 # 1 when the tool embeds FN64_BUILD_SHA, so the binary can be checked against its commit
case "$tool" in
  k10-probe) package="fn64-k10-probe"; stamped=1 ;;
  corpus-reel) package="fn64-corpus-reel" ;;
  stage-d) package="fn64-stage-d" ;;
  *) echo "probe-at-main: unknown tool '$tool' (k10-probe, corpus-reel, stage-d)" >&2; exit 2 ;;
esac
exe=""
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) exe=".exe" ;; esac

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
common_dir="$(cd "$(git rev-parse --git-common-dir)" && pwd -P)"
top="$(git rev-parse --show-toplevel)"
cache="${FN64_TOOL_CACHE:-$common_dir/fn64-tool-cache}"
if [[ ! -d "$cache" ]]; then
  mkdir -p "$cache"
  chmod 700 "$cache"
fi
cache="$(cd "$cache" && pwd -P)"

if [[ "$fetch" == 1 && "$ref" == origin/* ]]; then
  # Fetch the branch only: origin/main~1 fetches main.
  branch="${ref#origin/}"
  branch="${branch%%[~^:@]*}"
  [[ -z "$branch" ]] || git fetch --quiet origin "$branch" >&2
fi
sha="$(git rev-parse --verify --quiet "${ref}^{commit}")" ||
  { echo "probe-at-main: '$ref' does not name a commit" >&2; exit 2; }

if [[ -n "$aot" ]]; then
  [[ "$tool" == k10-probe ]] || { echo 'probe-at-main: --aot requires k10-probe' >&2; exit 2; }
  umask 077
  # shellcheck source=aot-env.sh
  source "$script_dir/aot-env.sh"
  fn64_aot_env
  exec python3 "$script_dir/probe-aot.py" "$top" "$sha" "$aot" "${profile:-gate}" \
    "$receipt" "$run" "$holder" "$@"
elif [[ -n "$profile" || -n "$receipt" ]]; then
  echo 'probe-at-main: --profile and --receipt require --aot' >&2
  exit 2
fi

bin="$cache/bin/$tool/$sha/$package$exe"
build() {
  local exe_path
  git cat-file -e "$sha:tools/$tool/Cargo.toml" 2>/dev/null ||
    { echo "probe-at-main: $sha has no tools/$tool" >&2; exit 1; }
  mkdir -p "$cache/work"
  if [[ "$tool" == stage-d && "${FN64_SCREEN_BUILD:-}" == 1 ]]; then
    # The foreground screen owns a fresh, fixed-path cache for this invocation.
    work="$cache/work/stage-d"
    mkdir "$work"
  else
    work="$(mktemp -d "$cache/work/$tool.XXXXXX")"
  fi
  trap 'rm -rf "$work"; rm -f "$bin.tmp.$$"' EXIT
  # From the top level: inside a subdirectory, git archive exports only that subtree.
  git -C "$top" archive --format=tar "$sha" | tar -xf - -C "$work"

  echo "probe-at-main: building $tool at $sha" >&2
  # Capture first, parse after: a failed build or slot wait keeps its own exit status.
  (
    cd "$work/tools/$tool"
    CARGO_TARGET_DIR="$cache/target/$tool" FN64_BUILD_SHA="$sha" FN64_BUILD_DIRTY=false \
      FN64_LANE="probe-at-main-$tool" "$script_dir/cargo-slot.sh" build --quiet --release --locked --message-format=json-render-diagnostics \
      > "$work/cargo-build.json"
  )
  exe_path="$("$python" -c '
import json, sys
exe = None
for line in sys.stdin:
    try:
        msg = json.loads(line)
    except ValueError:
        continue
    if msg.get("reason") == "compiler-artifact" and msg.get("target", {}).get("name") == sys.argv[1]:
        exe = msg.get("executable") or exe
if not exe:
    sys.exit("probe-at-main: cargo reported no executable for " + sys.argv[1])
sys.stdout.write(exe)
' "$package" < "$work/cargo-build.json")"
  exe_path="${exe_path%$'\r'}" # native Windows python under Git Bash

  mkdir -p "$(dirname "$bin")"
  cp "$exe_path" "$bin.tmp.$$"
  mv -f "$bin.tmp.$$" "$bin"
  rm -rf "$work"
  trap - EXIT
}

python="$(command -v python3 || command -v python || true)"
[[ -n "$python" ]] || { echo "probe-at-main: python3 not found (needed for the build lock)" >&2; exit 1; }
if [[ ! -x "$bin" ]]; then
  if [[ "$locked" == 1 ]]; then
    build
  else
    # Re-enter under the lock; the inner run builds only if no other caller
    # published this binary while we waited.
    FN64_TOOL_CACHE="$cache" "$python" "$script_dir/with-file-lock.py" "$cache/build.lock" -- \
      "${BASH:-bash}" "${BASH_SOURCE[0]}" --locked-build --no-fetch --ref "$sha" --tool "$tool" >/dev/null
  fi
fi
# A binary is keyed by the commit it was built from, and cargo's own JSON names the file, so a
# binary copied from some other target dir cannot get here by that path. This is the check for
# the rest: a tool that embeds its build sha must carry the sha of the commit it is filed under.
"$python" - "$bin" "$sha" "$stamped" <<'PY' >&2 || exit 3
import hashlib, sys
path, sha, stamped = sys.argv[1], sys.argv[2], sys.argv[3] == "1"
data = open(path, "rb").read()
print(f"probe-at-main: {sha[:12]} -> {path} (sha256 {hashlib.sha256(data).hexdigest()[:16]})")
if stamped and sha.encode() not in data:
    print(f"probe-at-main: {path} does not carry build sha {sha}: it was not built from that commit "
          "(a stale copy, or a target dir that moved under pipeline-slot); remove it and rebuild")
    sys.exit(1)
PY
if [[ "$run" == 1 ]]; then
  exec "$script_dir/pipeline-slot.sh" --pool run ${holder:+--holder "$holder"} -- "$bin" "$@"
fi
echo "$bin"
