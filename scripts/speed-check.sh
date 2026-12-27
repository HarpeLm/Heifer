#!/usr/bin/env bash
# Counts the instructions that the HEVC decoder runs on a few photos, in five formats, and compares them with
# those of the commit in scripts/speed-reference.txt. Fails when a format takes over 1 % more.
#
# Usage: ./scripts/speed-check.sh
#
# The count hardly changes from one run to the next, unlike time, but says nothing of memory or of threads.
# After a gain, or for a loss that is accepted, put the new commit in scripts/speed-reference.txt.
# Requires: Linux, git, valgrind, ffmpeg with libx265, curl. The reference is built with the same compiler.
set -euo pipefail
cd "$(dirname "$0")/.."
work=target/speed-check
reference=$(cat scripts/speed-reference.txt)
example=crates/heifer-hevc-dec/examples/still.rs
mkdir -p $work/pictures

for photo in 01 08 15 23; do
  png=$work/pictures/$photo.png
  [ -s $png ] || curl -fsSL --retry 8 --retry-all-errors "https://r0k.us/graphics/kodak/kodak/kodim$photo.png" -o $png
  while read -r name format crf; do
    out=$work/pictures/$photo-$name.h265
    [ -s "$out" ] || ffmpeg -v error -y -i $png -pix_fmt "$format" -c:v libx265 -preset slow -crf "$crf" \
      -x265-params log-level=error -frames:v 1 -f hevc "$out" < /dev/null
  done <<< "low yuv420p 40
medium yuv420p 25
high yuv420p 8
10-bit yuv420p10le 25
444 yuv444p 25"
done

git cat-file -e "$reference^{commit}" 2> /dev/null || git fetch -q --depth 1 origin "$reference"
rm -rf $work/reference
mkdir -p $work/reference
git archive "$reference" | tar x -C $work/reference
cp $example $work/reference/$example
build() { cargo build -q --release -p heifer-hevc-dec --example still --manifest-path "$1/Cargo.toml" --target-dir "$work/$2"; }
build . now
build $work/reference before

count() { # build, format
  valgrind --tool=cachegrind --cache-sim=no --cachegrind-out-file=/dev/null \
    "$work/$1/release/examples/still" $work/pictures/*-"$2".h265 2>&1 | awk '/I *refs/ { gsub(",", "", $NF); print $NF }'
}
status=0
echo "| Format | Reference, millions | Now | Change |"
echo "|---|---:|---:|---:|"
for format in low medium high 10-bit 444; do
  before=$(count before $format)
  now=$(count now $format)
  awk -v f=$format -v b="$before" -v n="$now" 'BEGIN {
    printf "| %s | %.1f | %.1f | %+.2f %% |\n", f, b / 1e6, n / 1e6, (n / b - 1) * 100; exit !(n <= b * 1.01) }' || status=1
done
[ $status = 0 ] || echo "The HEVC decoder runs over 1 % more instructions than at $reference: see $0" >&2
exit $status
