#!/usr/bin/env bash
# Fetch the pinned nemu64-test ROM (n64-systemtest 3.0.0, MIT) into a private
# directory outside this repository. One exact CI artifact, two exact hashes:
# anything else is refused, never used with a warning.
#
# Usage: tools/ares/fetch-systemtest.sh <out-of-tree-dir>
# Requires: gh (authenticated), unzip, shasum.

set -euo pipefail

REPO="thelemmy/nemu64-test"
COMMIT="747bf57cd015a78e08d7e28f6f01dc7808f1fa56"
ARTIFACT_ID="17752809132" # n64-systemtest-base-z64; GitHub deletes it 2027-03-24
ZIP_SHA256="e02012d4ea865faf3d726dd2a468644cab73975d7d043480f9632aea906efb12"
ROM_SHA256="ede399c109041b1358fdeee4b5961e9132770eb344a09fb7ba4eaf3f19eaec07"

OUT_DIR="${1:?usage: fetch-systemtest.sh <out-of-tree-dir>}"
ROM="$OUT_DIR/n64-systemtest.z64"

sha256_of() { shasum -a 256 "$1" | awk '{print $1}'; }

umask 077
mkdir -p "$OUT_DIR"
if [ "$(git -C "$OUT_DIR" rev-parse --is-inside-work-tree 2>/dev/null || true)" = "true" ]; then
  echo "error: $OUT_DIR is inside a git work tree; the ROM must never enter git" >&2
  exit 1
fi

if [ -f "$ROM" ]; then
  if [ "$(sha256_of "$ROM")" != "$ROM_SHA256" ]; then
    echo "error: $ROM exists and is not the pinned build; move it away first" >&2
    exit 2
  fi
  echo "$ROM"
  exit 0
fi

WORK=$(mktemp -d "$OUT_DIR/fetch.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

if ! gh api "repos/$REPO/actions/artifacts/$ARTIFACT_ID/zip" > "$WORK/artifact.zip"; then
  echo "error: artifact $ARTIFACT_ID of $REPO (commit $COMMIT) is not available." >&2
  echo "Restore the private copy, or pin a newer build in this script and regenerate" >&2
  echo "the committed baseline for it." >&2
  exit 1
fi
if [ "$(sha256_of "$WORK/artifact.zip")" != "$ZIP_SHA256" ]; then
  echo "error: artifact zip is not the pinned one ($ZIP_SHA256)" >&2
  exit 2
fi
unzip -q "$WORK/artifact.zip" n64-systemtest.z64 -d "$WORK"
if [ "$(sha256_of "$WORK/n64-systemtest.z64")" != "$ROM_SHA256" ]; then
  echo "error: ROM is not the pinned one ($ROM_SHA256)" >&2
  exit 2
fi
chmod 600 "$WORK/n64-systemtest.z64"
mv "$WORK/n64-systemtest.z64" "$ROM"
echo "$ROM"
