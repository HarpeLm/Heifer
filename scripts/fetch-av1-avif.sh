#!/usr/bin/env bash
# Downloads the 172 AVIF files of the AOMediaCodec/av1-avif test set (BSD-2-Clause) into
# tests/av1-avif/, about 340 MB: dav1d_corpus.rs and dav1d_rgb.rs read them with
# HEIFER_AVIF_DIR=$PWD/tests/av1-avif. Fails if one is missing.
set -euo pipefail
cd "$(dirname "$0")/.."
commit=bf4c18d1f3971069b75e87d6ee469790589f4f09
count() { find tests/av1-avif -name '*.avif' | wc -l; }
mkdir -p tests/av1-avif
if [ "$(count)" -ne 172 ]; then
  source=$(mktemp -d)
  trap 'rm -rf "$source"' EXIT
  curl -fsSL --retry 8 --retry-all-errors \
    "https://codeload.github.com/AOMediaCodec/av1-avif/tar.gz/$commit" | tar xz -C "$source"
  find "$source" -name '*.avif' -exec cp {} tests/av1-avif/ \;
fi
[ "$(count)" -eq 172 ] || { echo "$(count) files instead of 172" >&2; exit 1; }
