#!/usr/bin/env bash
# Makes the files of the benchmark in $1 from the 8-bit pictures of imagecompression.info
# (redistribution allowed with the origin). Needs curl, unzip, ffmpeg with libx265 and heif-enc.
set -euo pipefail
out=$(mkdir -p "$1" && cd "$1" && pwd)
src=${SOURCES:-$out/src}
mkdir -p "$src" && cd "$src"
[ -s rgb8bit.zip ] || curl -fsSL --retry 4 -o rgb8bit.zip https://imagecompression.info/test_images/rgb8bit.zip
for p in deer hdr cathedral flower_foveon; do
  [ -s "$p.ppm" ] || unzip -oq rgb8bit.zip "$p.ppm"
  # About the size of the pictures measured on the Mac.
  ffmpeg -v error -y -i "$p.ppm" -vf scale=1600:1200:flags=lanczos "$out/$p.ppm" < /dev/null
  ffmpeg -v error -y -i "$out/$p.ppm" "$p.png" < /dev/null
  for q in 20 50 90; do heif-enc -q $q "$p.png" -o "$out/$p-q$q.heic" > /dev/null; done
  raw() { # name pixel_format crf
    ffmpeg -v error -y -i "$out/$p.ppm" -pix_fmt "$2" -c:v libx265 -preset slow -crf "$3" \
      -x265-params log-level=error -frames:v 1 -f hevc "$out/$p-$1.h265" < /dev/null
  }
  raw q20 yuv420p 40
  raw q50 yuv420p 25
  raw q90 yuv420p 8
  raw 444 yuv444p 25
  raw 10bit yuv420p10le 25
done
ls -l "$out"
