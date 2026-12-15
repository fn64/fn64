#!/usr/bin/env bash
# Install the once-a-minute pipeline utilization sampler as a per-user LaunchAgent.
#
# Copies scripts/pipeline-util-log.py to ~/.config/fn64/ (a worktree can be removed under a
# running agent) and loads dev.fn64.pipeline-util-log, which appends one record a minute to
# ~/.local/state/pm/fn64-util.jsonl. Idempotent. Read the log with
#   python3 scripts/pipeline-util-log.py summary --hours 1
#
# Usage: scripts/pipeline-install-util-log.sh [--no-load] [--uninstall]
#   FN64_LAUNCH_AGENTS_DIR and FN64_UTIL_LOG_HOME override the plist and script directories (tests).
set -euo pipefail

label="dev.fn64.pipeline-util-log"
agents_dir="${FN64_LAUNCH_AGENTS_DIR:-$HOME/Library/LaunchAgents}"
home_dir="${FN64_UTIL_LOG_HOME:-$HOME/.config/fn64}"
plist="$agents_dir/$label.plist"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
load=1
for a in "$@"; do
  case "$a" in
    --no-load) load=0 ;;
    --uninstall)
      launchctl bootout "gui/$(id -u)/$label" 2>/dev/null || true
      rm -f "$plist"; echo "removed $label"; exit 0 ;;
    *) echo "unknown argument: $a" >&2; exit 2 ;;
  esac
done

python3_bin="$(command -v python3)"
mkdir -p "$agents_dir" "$home_dir" "$HOME/.local/state/pm"
install -m 0755 "$here/pipeline-util-log.py" "$home_dir/pipeline-util-log.py"
cat > "$plist.new" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$label</string>
  <key>ProgramArguments</key>
  <array>
    <string>$python3_bin</string>
    <string>$home_dir/pipeline-util-log.py</string>
  </array>
  <key>StartInterval</key><integer>60</integer>
  <key>RunAtLoad</key><true/>
  <key>ProcessType</key><string>Background</string>
  <key>StandardErrorPath</key><string>$HOME/.local/state/pm/fn64-util.err</string>
</dict>
</plist>
PLIST
mv "$plist.new" "$plist"
plutil -lint "$plist" >/dev/null
if [[ $load -eq 1 ]]; then
  launchctl bootout "gui/$(id -u)/$label" 2>/dev/null || true
  launchctl bootstrap "gui/$(id -u)" "$plist"
  echo "loaded $label (every 60 s -> ~/.local/state/pm/fn64-util.jsonl)"
else
  echo "wrote $plist (not loaded)"
fi
