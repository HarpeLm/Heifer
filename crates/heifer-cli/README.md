# heifer-cli

Convert HEIC/HEIF photos to and from PNG, JPEG, WebP, TIFF, BMP and GIF, from the command line.
Pure Rust: no libheif, no ffmpeg, nothing to install besides the binary.

```sh
cargo install heifer-cli
```

```sh
heifer IMG_1234.heic photo.jpg               # one file; formats from the extensions
heifer "*.HEIC" --to jpg -o converted         # expand the pattern on any platform
heifer photos --to jpg -o converted           # HEIC/HEIF, AVIF and WebP files directly in photos
heifer screenshot.png screenshot.heic -q 70   # to HEIC, quality 0-100 (default 80)
heifer screenshot.png screenshot.heic --format 444   # full-resolution chroma
heifer screenshot.png screenshot.heic --lossless     # pixel-exact
heifer IMG_1234.heic photo.png --depth        # with photo.depth.png next to it
heifer portrait.heic portrait.png --aux       # every auxiliary image as PNG
heifer burst.heics frames.png --frames        # frames-001.png, frames-002.png, ...
heifer burst.heics burst.gif --frames         # one animated GIF (or .apng)
heifer animation.gif animation.heics -q 70     # a GIF, APNG or HEIF sequence as .heics
heifer photo.png photo.webp -q 75             # lossy WebP; lossless without -q
heifer animation.gif animation.webp --frames -q 75   # animated WebP
heifer frame_*.png burst.heics --fps 24 --b-frames 3 --speed fast   # PNG/JPG frames -> .heics
heifer info IMG_1234.heic                     # size, tiles, camera, auxiliary images, metadata
heifer info IMG_1234.heic --json              # the same fields, as one JSON array
```

- `--format 420|422|444|lossless` picks the HEIC or `.heics` coding: 4:2:0 by default, 4:2:2
  (half width) or 4:4:4 for graphics and text, or lossless (4:4:4 GBR, no quantization, so 8-bit
  and 10-bit input decodes unchanged). `--lossless` is a shortcut, and `-q` has no effect on lossless
  output. HEIC holds 10 bits per sample at most: lossless output of 16-bit input is an error, unless
  `--bit-depth 10` accepts the loss. `.png` and `.tif` output keep 16 bits.
- `--bit-depth 8|10|12` sets the bits per sample of HEIC (8 or 10) and AVIF output.
- `.webp` output is lossless by default, and lossy with `-q`. `--sharp-yuv` keeps sharper edges between
  vivid colours in lossy files; `--near-lossless 60` makes lossless pictures smaller, with pixels that
  differ by at most 3 (1 at level 80, 7 at 40).
- `.tif` output is lossless, on 8 or 16 bits per sample, compressed with LZW. Of a `.tif` input with
  several pages, the first one is converted; floating-point samples become 16-bit ones.
- `--speed fastest|fast|medium|thorough|slow` selects the speed/compression preset for HEIC, AVIF, WebP and
  `.heics` output (`thorough` codes HEIC like `medium`, `fastest` is for HEIC images).
- `--keyframe-interval <n>`, `--b-frames <n>` and `--fps <n>` control `.heics` sequence GOP
  structure and timing. B-frames make `.heics` files smaller (`--b-frames >= 3` makes them
  hierarchical), but macOS does not show these files: there are none by default.

- `--partial` also converts truncated or damaged HEIC and AVIF photos, with black in place of the
  tiles that are lost, and says how many there are. It needs a photo made of tiles, as those of
  iPhones are.
- `--aux` writes every auxiliary image next to the output as PNG: `photo.depth.png`,
  `photo.gain-map.png`, `photo.alpha.png`, and `photo.aux-<id>.png` for other refinements.
  `--depth` and `--gain-map` select one type and fail when the file has none. Depth maps, alpha
  planes and gain maps are written in grayscale at their coded bit depth, ISO 21496-1 gain maps
  (`--gain-map` only) on 16 bits with a gamma of 2.2; other refinements keep RGBA. `info` lists auxiliary images with their URN, size and bit depth, the depth representation
  information, the HDR gain map headroom when known, and reports IPTC presence.

- `--frames` writes every frame of an image sequence (bursts, animations, `.heics`) in display
  order, numbered after the output name, instead of the main image. With a `.gif`, `.apng`
  or `.webp` output it writes one animated file instead, with each frame's duration (APNG is
  lossless, and WebP too without `-q`; GIF is limited to 256 colours per frame). A file that also holds a
  sequence gets a note when converted without it, and `info` shows its frames, duration and
  keyframes.

- EXIF data and ICC colour profiles are kept, and photos are written upright.
- Existing files are never overwritten unless you pass `--force`.
- Grid photos (iPhone, Samsung…) are decoded and encoded on all cores.

Part of [Heifer](https://github.com/memsafe-codecs/Heifer), which also provides the
[`heifer`](https://crates.io/crates/heifer) library and an
[in-browser converter](https://memsafe-codecs.github.io/Heifer/).

HEVC is covered by patents; you are responsible for any licensing your use requires.

Licensed under MIT or Apache-2.0, at your option.
