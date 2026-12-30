#!/usr/bin/env bash
# Compares heifer with HM, the reference software of HEVC, on random streams.
#
# Usage:
#   ./scripts/random-hevc.sh              # 2000 streams
#   ./scripts/random-hevc.sh 30000 5000   # 30000 streams, from seed 5000 on
#
# Streams with other samples go to tools/random-hevc/different/. A seed gives the same stream until
# the generator changes, or the parser of the decoder, which it is made from.
# Requires: git, cmake, a C++ compiler. HM is a separate program, built the first time, in its version
# with the tools for screen content. hm.patch builds it on ARM, and corrects what it does not do as H.265
# says: use_integer_mv_flag and the slice_act_qp_offsets of dependent segments, the palette predictor of a
# tile one CTB wide with wavefronts, references after pictures of both kinds, overflows of escape values.
set -euo pipefail
cd "$(dirname "$0")/../tools/random-hevc"
decoder=../../crates/heifer-hevc-dec/src

# The generator is the decoder with another arithmetic decoder, which draws the bins and codes them.
rm -rf generator/src
cp -R "$decoder" generator/src
marker='^/// The arithmetic decoding engine'
grep -q "$marker" "$decoder/cabac.rs" || { echo "cabac.rs has changed: adapt $0" >&2; exit 1; }
{ sed "\\#$marker#,\$d" "$decoder/cabac.rs"; cat generator/engine.rs; } > generator/src/cabac.rs
patch -s -F0 -d generator -p0 < generator/syntax.patch

if [ ! -x hm/TAppDecoder ]; then
  echo "building HM 16.21 with SCM 8.8..."
  rm -rf hm
  git init -q hm/source
  git -C hm/source fetch -q --depth 1 https://vcgit.hhi.fraunhofer.de/jvet/HM.git \
    f9f83a027b4bc33b60ebac4ed72a00d3fe2a6d93
  git -C hm/source checkout -q FETCH_HEAD
  git -C hm/source apply ../../hm.patch
  { cmake -S hm/source -B hm/build -DCMAKE_BUILD_TYPE=Release -DHIGH_BITDEPTH=ON \
    -DCMAKE_POLICY_VERSION_MINIMUM=3.5 &&
    cmake --build hm/build --target TAppDecoder -j 4; } > hm/log 2>&1 ||
    { tail -n 40 hm/log >&2; exit 1; }
  find hm/source/bin -type f -name 'TAppDecoder*' -exec mv {} hm/TAppDecoder \;
  rm -rf hm/source hm/build
fi

# Threads are not used for small pictures, but with this cfg.
RUSTFLAGS="--cfg fuzzing" cargo build --release
./target/release/random-hevc hm/TAppDecoder "${2:-0}" "${1:-2000}"
