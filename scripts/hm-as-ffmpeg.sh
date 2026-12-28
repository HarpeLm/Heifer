#!/bin/sh
# Stands in for ffmpeg in crates/heifer-hevc-enc/tests/corpus.rs: HM, the reference software of
# HEVC, decodes the stream of stdin. ./scripts/random-hevc.sh builds it. If HM fails, or finds
# something wrong, the planes are missing, and the test fails.
#
# Usage: HEIFER_FFMPEG=$PWD/scripts/hm-as-ffmpeg.sh HEIFER_RANDOM="20000 0" \
#          cargo test --release -p heifer-hevc-enc --test corpus
set -eu
hm=$(dirname "$0")/../tools/random-hevc/hm/TAppDecoder
d=$(mktemp -d)
trap 'rm -r "$d"' EXIT
cat > "$d/stream"
"$hm" -b "$d/stream" -o "$d/planes" -d 0 > "$d/log" 2>&1 || { cat "$d/log" >&2; exit 1; }
if grep -qi 'error\|warning\|mismatch' "$d/log"; then cat "$d/log" >&2; exit 1; fi
cat "$d/planes"
