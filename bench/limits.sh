#!/usr/bin/env bash
# Pictures in $1 that need the most memory for their size.
set -euo pipefail
mkdir -p "$1"; cd "$1"
png() { ffmpeg -v error -y -f lavfi -i testsrc2=size=$1 -frames:v 1 -pix_fmt rgb24 -compression_level 1 $1.png; }
png 12800x10000; png 8192x8192; png 8064x6048; png 640x480
encode() { avifenc -s 10 -q 60 "$@" > /dev/null; }
encode -d 10 -y 444 12800x10000.png 128mp-10bit-444.avif
encode -d 10 -y 444 8192x8192.png 67mp-10bit-444.avif
encode -d 10 -y 444 --irot 1 8192x8192.png 67mp-10bit-444-turned.avif
encode -d 8 -y 420 --irot 1 8064x6048.png 48mp-turned.avif
encode -d 8 -y 420 640x480.png small.avif
rm ./*.png; ls -l
