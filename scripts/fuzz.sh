#!/usr/bin/env bash
# Long-running fuzzing of all heifer fuzz targets in parallel, on all CPU cores.
#
# Usage:
#   scripts/fuzz.sh            # 8 hours
#   scripts/fuzz.sh 30m        # any duration: 90s, 30m, 8h, 2d
#   scripts/fuzz.sh 2h hevc    # a single target, on all cores
#
# Stop at any time with Ctrl+C. Interesting inputs accumulate in fuzz/corpus/ (reused by the next
# run), crashes are written to fuzz/artifacts/<target>/ and logs to fuzz/logs/.
# Requires: rustup nightly toolchain and cargo-fuzz (cargo install cargo-fuzz).
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT=$(pwd)

duration=${1:-8h}
only=${2:-}
case "$duration" in
  *d) seconds=$(( ${duration%d} * 86400 )) ;;
  *h) seconds=$(( ${duration%h} * 3600 )) ;;
  *m) seconds=$(( ${duration%m} * 60 )) ;;
  *s) seconds=${duration%s} ;;
  *)  seconds=$duration ;;
esac

command -v cargo-fuzz >/dev/null || { echo "cargo-fuzz missing: cargo install cargo-fuzz"; exit 1; }
rustup toolchain list | grep -q nightly || { echo "nightly missing: rustup toolchain install nightly"; exit 1; }

cores=$(sysctl -n hw.ncpu 2>/dev/null || nproc)
echo "Fuzzing for $duration on $cores cores"

cd fuzz
if [ -n "$only" ]; then
  echo "Building fuzz target: $only..."
  cargo +nightly fuzz build -O -s none "$only"
else
  echo "Building fuzz targets..."
  cargo +nightly fuzz build -O -s none
fi

# Seed corpora (existing corpora are kept and grow across runs).
mkdir -p corpus/{decode,container,parallel,hevc,cabac,encode,info,image_decoder,preview,gain_map,av1,av1_encode,webp,webp_encode,tiff,png,jpeg,jpeg_encode} logs artifacts
seed() { [ -e "$2" ] && find "$2" -type f -size -400k -exec cp -n {} "corpus/$1/" \; 2>/dev/null || true; }
for t in decode container parallel info image_decoder preview gain_map; do
  seed "$t" "$ROOT/tests/fixtures"
  seed "$t" "$ROOT/fuzz/seeds/libheif"
done
# Every input that ever crashed a target, reduced to the smallest set that keeps its coverage.
for t in decode container parallel hevc cabac encode info image_decoder preview gain_map av1 av1_encode webp webp_encode tiff png jpeg jpeg_encode; do
  seed "$t" "$ROOT/fuzz/regressions/$t"
done
[ -d "$ROOT/tests/conformance" ] && find "$ROOT/tests/conformance" \( -name '*.bit' -o -name '*.bin' \) -size -100k \
  -exec cp -n {} corpus/hevc/ \; 2>/dev/null || true
# Larger conformance streams (most inter ones: B frames, long-term references, RDPCM) are cut
# to their first 30 KB, a few pictures: whole streams make each run slow.
[ -d "$ROOT/tests/conformance" ] && find "$ROOT/tests/conformance" \( -name '*.bit' -o -name '*.bin' \) -size +99k \
  | while read -r f; do
      out="corpus/hevc/head30k-$(basename "$f")"
      [ -e "$out" ] || head -c 30000 "$f" > "$out"
    done
# Small x265 streams with B frames, lossless and AMP, and the test data of the crates.
seed hevc "$ROOT/fuzz/inter-seeds"
seed hevc "$ROOT/crates/heifer-hevc-dec/tests/data"
# The random streams are one file, whose layout tests/generated.rs gives: one input for each.
rm -f corpus/hevc/generated.bin
python3 - "$ROOT/crates/heifer-hevc-dec/tests/data/generated.bin" corpus/hevc <<'EOF'
import pathlib, sys
data, n = pathlib.Path(sys.argv[1]).read_bytes(), 0
while data:
    end = 12 + int.from_bytes(data[:4], "big")
    pathlib.Path(sys.argv[2], f"generated-{n}").write_bytes(data[12:end])
    data, n = data[end:], n + 1
EOF
for t in decode container parallel info image_decoder preview gain_map; do
  seed "$t" "$ROOT/crates/heifer/tests/data"
done
seed av1 "$ROOT/tests/fixtures/avif"
seed av1 "$ROOT/crates/heifer-av1-dec/tests/streams"
# Small synthetic pictures and animations, some large enough for several threads.
for t in webp decode parallel info image_decoder preview; do
  seed "$t" "$ROOT/fuzz/webp-seeds"
done
[ -n "$(ls corpus/cabac)" ] || printf '\x1a\x00\x01\x02' > corpus/cabac/seed
[ -n "$(ls corpus/encode)" ] || printf '\x10\x0c\x16\x00\x40\x80\xc0\xff\x20' > corpus/encode/seed
[ -n "$(ls corpus/av1_encode)" ] || printf '\x21\x13\x50\x00\x40\x80\xc0\xff\x20\x10' > corpus/av1_encode/seed
[ -n "$(ls corpus/webp_encode)" ] || printf '\x30\x20\x4b\x41\x05\x00\x40\x80\xc0\xff\x20\x10' > corpus/webp_encode/seed
for t in tiff decode info preview; do
  seed "$t" "$ROOT/crates/heifer-tiff/tests/data"
done
for t in png decode info preview; do
  seed "$t" "$ROOT/crates/heifer-png/tests/data/pngsuite"
done
for t in jpeg decode info preview; do
  seed "$t" "$ROOT/crates/heifer-jpeg/tests/data"
done
[ -n "$(ls corpus/jpeg_encode)" ] || printf '\x21\x13\x5a\x34\x13\x00\x40\x80\xc0\xff\x20\x10' > corpus/jpeg_encode/seed
[ -n "$(ls corpus/tiff)" ] || printf 'II\x2a\x00\x08\x00\x00\x00' > corpus/tiff/seed

# Keep corpora lean over long runs: merge redundant inputs once >4000 files accumulate.
compact_corpus() {
  local target=$1
  local count
  count=$(find "corpus/$target" -maxdepth 1 -type f | wc -l | tr -d ' ')
  [ "$count" -le 4000 ] && return 0
  echo "  $target: compacting $count corpus files..."
  rm -rf "corpus/$target.min"
  mkdir -p "corpus/$target.min"
  if cargo +nightly fuzz run -O -s none "$target" "corpus/$target.min" "corpus/$target" -- \
      -merge=1 -rss_limit_mb=2048 -timeout=10 -malloc_limit_mb=1024 \
      > "logs/$target-merge.log" 2>&1 \
      && [ -n "$(ls -A "corpus/$target.min")" ]; then
    local after
    after=$(find "corpus/$target.min" -maxdepth 1 -type f | wc -l | tr -d ' ')
    rm -rf "corpus/$target"
    mv "corpus/$target.min" "corpus/$target"
    echo "  $target: compacted $count -> $after inputs"
  else
    rm -rf "corpus/$target.min"
  fi
}

# Share cores: the HEVC decoder is the deepest code, the container parser the fastest.
# Leave 1 core free on CI runners so libFuzzer does not starve the GitHub Runner agent.
share() {
  local n=$(( cores * $1 / 10 ))
  if [ -n "$only" ]; then
    n=$cores
    if [ "${CI:-}" = "true" ] && [ "$n" -gt 2 ]; then
      n=$(( n - 1 ))
    fi
  fi
  [ "$n" -lt 1 ] && n=1
  echo "$n"
}
# Without -report_slow_units, inputs of 10 s are written as problems, below the timeout: CI machines
# reach that where the encoders take 0.1 s without the fuzzer.
# -malloc_limit_mb catches single huge allocations: zeroed pages that are never touched do not
# count towards -rss_limit_mb, so a 2 GB canvas from a 100-byte file went unnoticed.
started=
run() {
  local target=$1 jobs=$2; shift 2
  [ -n "$only" ] && [ "$only" != "$target" ] && return
  compact_corpus "$target"
  local left=$(( seconds - SECONDS ))
  [ "$left" -lt 60 ] && left=60
  started=1
  echo "  $target: $jobs process(es)"
  cargo +nightly fuzz run -O -s none "$target" "corpus/$target" -- \
    -fork="$jobs" -ignore_crashes=1 -ignore_timeouts=1 -ignore_ooms=1 \
    -max_total_time="$left" -rss_limit_mb=2048 -timeout=20 -report_slow_units=20 \
    -malloc_limit_mb=1024 \
    -artifact_prefix="artifacts/$target/" "$@" > "logs/$target.log" 2>&1 &
}
# Compaction counts in the duration: libFuzzer does not limit a merge, which has taken an hour for
# `av1_encode`, and CI stops a job soon after the duration.
SECONDS=0
mkdir -p artifacts/{decode,container,parallel,hevc,cabac,encode,info,image_decoder,preview,gain_map,av1,av1_encode,webp,webp_encode,tiff,png,jpeg,jpeg_encode}
run hevc          "$(share 4)" -dict=dicts/hevc.dict -max_len=200000
run decode        "$(share 3)" -dict=dicts/heif.dict -max_len=400000
run parallel      "$(share 1)" -dict=dicts/heif.dict -max_len=400000
run container     "$(share 1)" -dict=dicts/heif.dict -max_len=400000
run info          "$(share 1)" -dict=dicts/heif.dict -max_len=400000
run image_decoder "$(share 1)" -dict=dicts/heif.dict -max_len=400000
run preview       "$(share 1)" -dict=dicts/heif.dict -max_len=400000
run gain_map      "$(share 1)" -dict=dicts/heif.dict -max_len=400000
run av1           "$(share 1)" -dict=dicts/av1.dict  -max_len=400000
run cabac         "$(share 1)" -max_len=8192
run encode        "$(share 1)" -max_len=8192
run av1_encode    "$(share 1)" -max_len=8192
run webp          "$(share 1)" -dict=dicts/webp.dict -max_len=400000
run webp_encode   "$(share 1)" -max_len=8192
run tiff          "$(share 1)" -max_len=65536
run png           "$(share 1)" -max_len=65536
run jpeg          "$(share 1)" -dict=dicts/jpeg.dict -max_len=65536
run jpeg_encode   "$(share 1)" -max_len=8192
# A target without a line above would pass without a single run.
[ -n "$started" ] || { echo "nothing to run for target: $only"; exit 1; }

# Why up to 5 problem inputs fail: in fork mode, libFuzzer only logs "deadly signal". The lines have
# a prefix, for GitHub to take none as a command, and are cut, as an assertion can print whole images.
explain() {
  local file
  while read -r file; do
    echo "  $file:"
    { cargo +nightly fuzz run -O -s none "$(basename "$(dirname "$file")")" "$file" -- \
        -rss_limit_mb=2048 -timeout=20 -malloc_limit_mb=1024 2>&1 < /dev/null || true; } \
      | { grep -a -m 1 -A 3 -e 'panicked at' -e 'ERROR: libFuzzer' || echo "no failure this time"; } \
      | cut -c 1-300 | sed 's/^/    | /'
  done < <(find artifacts -type f | head -n 5)
}

trap 'echo; echo "Stopping..."; kill $(jobs -p) 2>/dev/null; wait' INT TERM
echo "Running. Follow progress with: tail -f fuzz/logs/hevc.log"
wait

echo
echo "Done. Corpus sizes:"
for t in hevc decode parallel container cabac encode info image_decoder preview gain_map av1 av1_encode webp webp_encode tiff png jpeg jpeg_encode; do
  printf "  %-10s %6s inputs\n" "$t" "$(ls "corpus/$t" | wc -l | tr -d ' ')"
done
crashes=$(find artifacts -type f | wc -l | tr -d ' ')
if [ "$crashes" -gt 0 ]; then
  echo "FOUND $crashes problem input(s):"
  find artifacts -type f | sed 's/^/  fuzz\//'
  explain
  echo "Reproduce with: cd fuzz && cargo +nightly fuzz run <target> <file>"
  exit 1
fi
echo "No crash, timeout or out-of-memory found."
