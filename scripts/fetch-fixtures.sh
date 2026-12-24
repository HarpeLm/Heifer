#!/usr/bin/env bash
# Downloads sample HEIF/HEIC files into tests/fixtures/.
# These files are not committed: check each source's license before redistributing.
set -euo pipefail
cd "$(dirname "$0")/../tests/fixtures"

NOKIA=https://raw.githubusercontent.com/nokiatech/heif/gh-pages/content/nokia
CONFORMANCE=https://raw.githubusercontent.com/nokiatech/heif_conformance/master/conformance_files
# pillow-heif (BSD-3-Clause) test samples, copied by name with `/` replaced by `__`.
PILLOW=https://raw.githubusercontent.com/bigcat88/pillow_heif/b16be1196dfa465a342d68894696e685ca3655cb
fetch() { [ -f "$2" ] || curl -fsSL --retry 8 --retry-all-errors "$1" -o "$2" && echo "ok  $2"; }

mkdir -p real

fetch "$NOKIA/autumn_1440x960.heic"            single_image.heic
fetch "$NOKIA/grid_960x640.heic"               grid.heic
fetch "$NOKIA/alpha_1440x960.heic"             alpha.heic
fetch "$NOKIA/random_collection_1440x960.heic" collection.heic
fetch "$NOKIA/bird_burst.heic"                 burst.heic
# Image sequences: animations with keyframes, and a burst with a thumbnail track.
fetch "$NOKIA/candle_animation.heic"           candle_animation.heic
fetch "$NOKIA/sea1_animation.heic"             sea1_animation.heic
fetch "$NOKIA/rally_burst.heic"                rally_burst.heic
fetch "$CONFORMANCE/C042.heic"                 mirrored.heic
fetch "$CONFORMANCE/C008.heic"                 iden_rotated.heic
fetch "$CONFORMANCE/C039.heic"                 iden_nested.heic
fetch "$CONFORMANCE/C034.heic"                 zero_length_nal.heic
fetch "$CONFORMANCE/C044.heic"                 predicted.heic
fetch "$CONFORMANCE/C041.heic"                 hidden_first_sample.heic
fetch "$CONFORMANCE/C029.heic"                 edit_list_repeat.heic
fetch "$CONFORMANCE/C030.heic"                 edit_list_delay.heic
fetch "$CONFORMANCE/C036.heic"                 edit_list_loop_3.heic
fetch "$CONFORMANCE/C037.heic"                 edit_list_loop_1_5.heic
fetch "$CONFORMANCE/C038.heic"                 edit_list_loop_forever.heic
fetch https://raw.githubusercontent.com/strukturag/libheif/master/examples/example.heic libheif_example.heic
# A Samsung photo with an ISO 21496-1 gain map (tmap item).
fetch "$PILLOW/tests/images/heif_special/aux_YCbCr.heic" real/heif_special__aux_YCbCr.heic
# Uncompressed images (ISO/IEC 23001-17), from libheif's (LGPL-3.0) test data.
LIBHEIF_UNCOMPRESSED=https://raw.githubusercontent.com/strukturag/libheif/bb5e04a1c93d5e421e0936374fc11e01930f6768/tests/data
for name in uncompressed_comp_RGB uncompressed_comp_RGB_tiled uncompressed_pix_RGB_tiled \
            uncompressed_row_RGB_tiled uncompressed_tile_RGB_tiled uncompressed_comp_ABGR \
            uncompressed_comp_M uncompressed_comp_B16R16G16 uncompressed_comp_YUV_420; do
  fetch "$LIBHEIF_UNCOMPRESSED/$name.heif" "real/libheif__$name.heif"
done
# AVIF test files from AOMediaCodec/av1-avif (BSD-2-Clause), for reading AVIF container info.
AVIF=https://raw.githubusercontent.com/AOMediaCodec/av1-avif/bf4c18d1f3971069b75e87d6ee469790589f4f09/testFiles
mkdir -p avif
for name in fox.profile0.8bpc.yuv420 fox.profile0.10bpc.yuv420.monochrome fox.profile1.8bpc.yuv444 \
            fox.profile2.12bpc.yuv422.odd-width; do
  fetch "$AVIF/Link-U/$name.avif" "avif/$name.avif"
done
for name in Summer_in_Tomsk_720p_5x4_grid bbb_alpha_inverted Ronda_rotate90 reduced_still_picture_header; do
  fetch "$AVIF/Microsoft/$name.avif" "avif/$name.avif"
done
