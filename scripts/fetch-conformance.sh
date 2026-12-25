#!/usr/bin/env bash
# Downloads the official HEVC conformance bitstreams (ITU-T H.265.1) listed in
# crates/heifer-hevc-dec/tests/conformance.txt into tests/conformance/, about 195 MB. Files are not
# committed.
set -euo pipefail
cd "$(dirname "$0")/.."
list=$PWD/crates/heifer-hevc-dec/tests/conformance.txt
mkdir -p tests/conformance
cd tests/conformance

fetch() {
  local base=https://www.itu.int/wftp3/av-arch/jctvc-site/bitstream_exchange/draft_conformance
  local name=${1##*/}
  [ -d "$name" ] && return
  curl -fsSL --retry 8 --retry-all-errors "$base/$1.zip" -o "$name.zip"
  # Without the decoded pictures and the traces, larger than the streams. Renamed once complete:
  # a run that stops must not pass for the archive.
  mkdir -p "$name.part"
  if command -v unzip >/dev/null; then
    unzip -oq "$name.zip" -d "$name.part" -x '*.yuv' '*.trc'
  else # Windows: its own tar reads zip files.
    "$SYSTEMROOT/System32/tar.exe" -xf "$name.zip" -C "$name.part" --exclude '*.yuv' --exclude '*.trc'
  fi
  mv "$name.part" "$name"
  rm "$name.zip"
}
export -f fetch
grep -v '^#' "$list" | cut -d' ' -f1 | xargs -P 4 -I{} bash -euo pipefail -c 'fetch "$1"' _ {}
echo "ok: $(grep -vc '^#' "$list") bitstreams"
