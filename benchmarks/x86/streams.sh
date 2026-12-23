#!/usr/bin/env bash
# Makes the AV1 streams of the benchmark in $1, from public pictures and clips:
# imagecompression.info (redistribution allowed with the origin) and media.xiph.org/video/derf.
# Needs curl, unzip, ffmpeg and aomenc.
set -euo pipefail
out=$(mkdir -p "$1" && cd "$1" && pwd)
src=${SOURCES:-$out/src}
mkdir -p "$src" && cd "$src"
[ -s rgb8bit.zip ] || curl -fsSL --retry 4 -o rgb8bit.zip https://imagecompression.info/test_images/rgb8bit.zip
pictures="deer hdr cathedral leaves_iso_1600 nightshot_iso_1600 flower_foveon"
for p in $pictures; do [ -s "$p.ppm" ] || unzip -oq rgb8bit.zip "$p.ppm"; done
# The first 30 frames: a header, then 6 bytes and the samples of each frame.
for c in ducks_take_off park_joy old_town_cross; do
  [ -s "$c.y4m" ] || curl -fsSL --retry 4 -r 0-41472300 -o "$c.y4m" "https://media.xiph.org/video/derf/y4m/${c}_420_720p50.y4m"
done
y4m() { ffmpeg -v error -y -i "$1.ppm" -vf scale=out_color_matrix=bt709:out_range=pc -pix_fmt "$2" -strict -1 "$1-$2.y4m" < /dev/null; }
export -f y4m
for p in $pictures; do echo "$p yuv420p"; done > jobs.txt
printf '%s\n' "hdr yuv420p10le" "cathedral yuv420p10le" "flower_foveon yuv444p" >> jobs.txt
xargs -P 4 -L 1 bash -c 'y4m "$0" "$1"' < jobs.txt

enc() { # name source options...
  local n=$1 s=$2; shift 2
  aomenc --ivf --end-usage=q --threads=2 "$@" -o "$OUT/$n.ivf" "$s.y4m" > /dev/null 2> "$n.log" || { tail -5 "$n.log"; exit 1; }
}
export -f enc; export OUT=$out
still="--allintra --limit=1 --cpu-used=6"
ten="--bit-depth=10 --input-bit-depth=10"
clip="--limit=30 --cpu-used=5 --cq-level=32"
xargs -P 4 -L 1 bash -c 'enc "$@"' _ <<LIST
p01_deer_q20 deer-yuv420p $still --cq-level=20
p02_deer_q40 deer-yuv420p $still --cq-level=40
p03_hdr_q20 hdr-yuv420p $still --cq-level=20
p04_cathedral_q12 cathedral-yuv420p $still --cq-level=12
p05_cathedral_q30 cathedral-yuv420p $still --cq-level=30
p06_leaves_q25 leaves_iso_1600-yuv420p $still --cq-level=25
p07_night_q30 nightshot_iso_1600-yuv420p $still --cq-level=30
p08_flower_q20 flower_foveon-yuv420p $still --cq-level=20
p09_flower_444 flower_foveon-yuv444p $still --cq-level=20 --profile=1
p10_hdr_10bit hdr-yuv420p10le $still --cq-level=20 $ten
p11_cathedral_10bit cathedral-yuv420p10le $still --cq-level=30 $ten
p12_flower_grain flower_foveon-yuv420p $still --cq-level=30 --film-grain-test=1
p13_flower_lossless flower_foveon-yuv420p $still --lossless=1
p14_cathedral_lr cathedral-yuv420p --limit=1 --cpu-used=3 --cq-level=40 --enable-restoration=1
v01_ducks ducks_take_off $clip
v02_park_joy park_joy $clip
v03_old_town old_town_cross $clip
v04_old_town_10bit old_town_cross $clip --bit-depth=10
LIST
ls -l "$out"/*.ivf
