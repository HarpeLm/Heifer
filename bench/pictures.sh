#!/usr/bin/env bash
# Pictures in $1, from public phone photos of heifer's corpus: 12 MP HEIC as the phones wrote them, the same photos as AVIF
# by avifenc, and two very large ones. Needs ffmpeg, avifenc (libavif) and heif-convert (libheif).
set -euo pipefail
out=$(mkdir -p "$1" && cd "$1" && pwd)
base=https://raw.githubusercontent.com
while read -r name path; do
  curl -fsSL --retry 4 -o "$out/$name.heic" "$base/$path"
  heif-convert -q 100 "$out/$name.heic" "$out/$name.png" > /dev/null
  avifenc -s 6 -q 60 -d 8 -y 420 "$out/$name.png" "$out/$name.avif" > /dev/null
  avifenc -s 6 -q 60 -d 8 -y 420 --tilerowslog2 1 --tilecolslog2 1 "$out/$name.png" "$out/$name-tiles.avif" > /dev/null
  avifenc -s 6 -q 60 -d 10 -y 420 "$out/$name.png" "$out/$name-10bit.avif" > /dev/null
  rm "$out/$name.png"
done < "$(dirname "$0")/photos.txt"
for size in 12800x10000 13000x13000; do
  ffmpeg -v error -y -f lavfi -i testsrc2=size=$size -frames:v 1 "$out/$size.png"
  avifenc -s 10 -q 60 -d 8 -y 420 "$out/$size.png" "$out/$size.avif" > /dev/null
  rm "$out/$size.png"
done
ls -l "$out"; for f in "$out"/*.avif; do avifdec --info "$f" | grep -iE "Resolution|tile" | tr '\n' ' '; echo "$f"; done
