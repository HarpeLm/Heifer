# Changelog

## Unreleased

**Changed**

- **Features (`heifer`, breaking — 2.0)**: no codec is enabled by default (`default = []`), `encoder` is renamed to `heic-encoder`, and each encoder feature (`heic-encoder`, `avif-encoder`, `webp-encoder`, `tiff-encoder`, `png-encoder`) stands on its own without pulling in HEVC or its format's decoder feature.
- **Optional container and processing features (`heifer`, breaking — 2.0)**: `heifer-isobmff` is now optional behind the internal `_heif` feature (enabled only by `heic`, `heic-encoder`, `avif` and `avif-encoder`), so WebP, PNG, TIFF, JPEG and empty builds no longer compile the HEIF container crate. Colour management (`color`), metadata parsing/editing (`metadata`), and HDR gain maps/transfer curves (`hdr`, which enables `color`) are now opt-in features; `decode()` and `Image::to_rgba8()` still work without `color`, and calling disabled `color`, `metadata`, `hdr`, or HEIF APIs returns `Error::Unsupported` naming the missing feature.
- **Internal layout (`heifer`)**: source files are organized into `heif/`, `color/`, `metadata/`, `hdr/`, and `encode/` folders with per-codec files (`heif/hevc.rs`, `heif/av1.rs`, `heif/jpeg.rs`, `heif/unci.rs`), `error.rs`, `format.rs`, `dispatch.rs`, and `picture.rs` replacing `no_hevc.rs` and `layers.rs`.
- **Compressed `unci` items (`heifer`, breaking — 2.0)**: `heifer-deflate` now reads the Deflate and zlib ones instead of `miniz_oxide`, and `brotli-decompressor` is removed (`brot` items return `Error::Unsupported` until a pure safe-Rust `heifer-brotli` crate is added). Data that expand past the limit give `Error::Unsupported` instead of `Error::Invalid`.

## 1.13.0 - 2027-01-02

**Added**

- **JPEG thumbnails (`heifer`)**: `decode_thumbnail` and the functions like it read the thumbnails of Fujifilm cameras, which only store JPEG ones and gave `Error::Unsupported`. They give the smallest one with the shape of the photo, since the others have black bars, turned as the photo is. Files with HEVC thumbnails give the same ones as before. The new `jpeg` feature is off by default: enable it to read these thumbnails.
- **`heifer-jpeg`**: a JPEG decoder and encoder in safe Rust, with the pixels of libjpeg-turbo, for these thumbnails and for the JPEG data of TIFF files.
- **Zoom in large photos (`heifer`)**: a `Viewer` opens a HEIC or AVIF photo once, gives the small image stored in it, then any part of the photo at any smaller size, and keeps the tiles it decoded (256 MiB by default) for the next views. A view can be cancelled when the user moves on, and what it decoded is kept. Pixels are those of `decode_srgb_rgba8`. On ten threads of an Apple M5, the whole of a photo of 48 megapixels shows in 1920x1080 in 64 ms, then again in 6 ms, and moving at full size takes less than 1 ms. One of 200 megapixels shows in 0.2 s, then again in 0.15 s, or 0.04 s with a cache that holds it whole (1 GiB).
- **Spatial videos (`heifer`)**: `decode_sequence_views` gives both views of the MV-HEVC videos of iPhones and Apple Vision Pro, and `SequenceInfo::views` tells which eye each one is for. `decode_sequence` still gives the first view.
- **Transparency of Apple videos (`heifer`)**: frames of `hevc_alpha.mov` files, whose alpha plane is a second layer of the video, now have it. They came out opaque.
- `heifer-hevc-dec` tells what the layers of a stream hold (`SequenceDecoder::alpha_layer`, `view_layers`, `alpha_channel_info` and `stereo_view_ids`), and `heifer-isobmff` which view is for which eye (`Track::eyes_reversed`).
- **Screen Content Coding (`heifer-hevc-dec`)**: pictures and videos made with these tools of HEVC for screenshots (palettes, copies of blocks of the same picture, the adaptive colour transform and vectors of whole pixels) are now decoded, in every format and up to 16 bits. The 15 official streams match their MD5.
- **Colour planes coded apart (`heifer-hevc-dec`)**: 4:4:4 streams with `separate_colour_plane_flag` are now decoded. 8-bit ones come in `u16` samples.

**Changed**

- **Faster AVIF encoding (`heifer-av1-enc`)**: `Medium`, the default, takes less time for lossy still pictures, on 13 photos of 3 to 39 megapixels 37% less on one thread and 32% on ten, and 22 to 34% fewer instructions on textures, drawings, icons and screenshots: no block is cut in two halves any more, and it tries fewer chroma modes and transform sizes. At equal quality, files are on average 1.5% larger in 4:2:0 and 1.9% in 4:4:4: they are now 7.4% smaller than those of `avifenc -s 6` at equal SSIM, 3.8% on photos. On these photos and an Apple M5, it takes 0.84 times as long as libheif with its default settings (libaom, speed 6) on one thread and as long on ten, where it took 1.3 and 1.4 times as long. Everything else gives the same files as before, in less time: about 9% less for `Fast` on one thread.
- **Smaller HEIC files that look the same (`heifer-hevc-enc`)**: in pictures with loss, but in 4:2:2, errors in fine details count less than in the mean of a block, as they do for the eye, and deblocking is weaker. On pictures that were not used to tune it, files of `Fast`, `Medium` and `Slow` are 3 to 4% smaller at equal SSIMULACRA2, level at equal SSIM and PSNR, and take 3 to 4% less time. `Fastest` gives the same files as before.
- **`Slow` for HEIC takes about half the time (`heifer-hevc-enc`)**: still pictures use the engine of `Medium` with a wider search.
- **`Thorough` for HEIC (`heifer`, `heifer-hevc-enc`)**: it was the same as `Medium`. It now takes a third to a half more time than `Medium` for files 1 to 2% smaller with better colours. In 4:2:2, in sequences and without loss, it still is `Medium`. `heifer-hevc-enc` has a new `SpeedPreset::Thorough`.
- **Faster 4:4:4 HEIC (`heifer-hevc-enc`)**: `Medium` takes a third of the time on one thread.
- **Faster AV1 video decoding (`heifer-av1-dec`)**: on an Apple M5, 14 clips take 1.02 times as long as dav1d on one thread, where they took 1.08, 0.73 times on four and 0.74 on ten. The one with film grain takes 4% less time on one thread from its grain alone. On x86-64, videos take a few percent less too. On several threads, memory that past frames used is kept for the next ones: the peak is 10 to 18% higher. Videos with warped motion no longer take up to 1.8 times as long when the stack happens to start at an unlucky place. Still pictures take the same time as before, and every picture is the same.
- **Faster animations (`heifer`)**: the pictures of AVIF and HEIC animations are converted to RGB on several threads, and 8-bit AVIF ones are no longer widened to 16 bits first. Five AVIF animations of 30 to 60 pictures take 25 to 39% less time on four threads of an Apple M5, 27 to 41% on ten and about 2% on one.
- **Less memory for HEIC previews (`heifer`)**: `decode_preview_rgba8` and the functions like it only keep the rows of the preview that some tiles have begun and others not finished, and draw single pictures as their rows are decoded instead of whole first. On ten threads of an Apple M5, a preview of 1920 pixels takes 52 MB instead of 101 for a photo of 12 megapixels, and 18 ms instead of 32; for a single picture of 33 megapixels, 165 MB instead of 272, and 18 ms instead of 91. Pixels are the same.
- **Less memory for HEIC photos with large tiles or none (`heifer`, `heifer-hevc-dec`)**: rows are converted to RGB as soon as they are decoded, and a tile or a picture of more than a megapixel decoded on one thread is never held whole. A photo of 33 megapixels, 131 MB of RGBA, takes 188 MB on ten threads instead of 299 with tiles, and 158 MB on one thread instead of 246 as a single picture, in the same time. `decode_hdr` decodes 8-bit photos into 8-bit samples: 260 MB instead of 309 for 12 megapixels.
- **Faster HEVC videos (`heifer`, `heifer-hevc-dec`)**: pictures predicted from others are computed in 16 bits instead of 32 up to 12 bits, straight into the picture, and 8-bit videos stay in 8 bits from one end to the other. On one thread of an Apple M5, three clips in 1080p take 47 to 51% less time than with 1.12.1, and a 10-bit one in 4K 43% less, for 44 to 55% less memory: pictures wait for their turn to be shown as decoded, not as RGB. On x86-64, two clips take at least 46 and 51% less time, and two 10-bit ones 24 and 27% less from filters in 16 bits alone. `SequenceDecoder::decode_native_or_skip` lends the decoder's own pictures as `SequencePicture`, in 8 bits when they have no more, instead of copying them.
- **HEVC videos on several threads (`heifer`, `heifer-hevc-dec`)**: several pictures are decoded at once, each as soon as the lines that it refers to are ready. With the gain above, reading these clips with `decode_sequence` takes 62 to 72% less time than with 1.12.1 on four threads, and 61 to 76% less on ten. Each picture is held once, next to the few lines still being decoded, and leaves its memory to the next ones. On four threads, clips that have groups of pictures to decode side by side take 80 and 99 MB instead of 469 and 683, the others 85 MB instead of 88 and 90 in 1080p, and 404 instead of 464 in 4K. On ten, the first two take 156 and 176 MB instead of 590 and 921, but the others take more: 130 and 141 MB instead of 109 in 1080p, and 607 instead of 501 in 4K. With `Options::max_memory_bytes`, only as many as it has room for are decoded at once. Pictures are the same. In `heifer-hevc-dec`, `SequenceDecoder::decode_ahead` starts a picture before it is asked for, and `pictures_ahead` counts them. `SequencePicture::view_at` lends the lines around a row without putting the picture together, and `crop` tells the part of it to show.
- **Faster conversion to RGB (`heifer`)**: chroma is enlarged in 16 bits before it is multiplied, and without AVX2, x86-64 converts rows in small blocks that the compiler makes vectors of. The conversion alone takes 15 to 22% less time on an Apple M5, and about half the time on x86-64 for 8-bit pixels. On x86-64, a photo then takes 3 to 8% less time in all. In 4:2:0 and 4:2:2, about one sample in 50,000 changes by 1.
- **Faster HDR photos (`heifer`)**: `decode_hdr` computes the light on several threads, and reads the curves from tables. On ten threads of an Apple M5, a 12-megapixel iPhone photo takes 26 ms instead of 85, and a 33-megapixel 10-bit photo without a gain map 26 instead of 122.
- The repository moves to <https://github.com/memsafe-codecs/Heifer>, and the in-browser converter to <https://memsafe-codecs.github.io/Heifer/>.

**Security**

Ways for a small crafted file to make a decode very expensive or its result wrong, found by an audit before this release. All of them were in 1.12.1.

- **Regions and previews (`heifer`)**: the alpha plane of a grid could escape the limits on the pixels and images decoded: a region of one pixel took 10 s for a file of 2 KB, and could take hours. Tiles made of other images are now held to `Options::max_pixels` there, as in whole images.
- **Small tiles repeated by a grid (`heifer`, `heifer-isobmff`)**: the limit on the data read left out what compressed `unci` tiles expand to and what joining the pieces of a tile copies. A file of 130 KB took 8 s. Both now count.
- **Damaged AV1 pictures (`heifer-av1-dec`)**: intra block copy could read samples that were not decoded yet, on one thread those of an earlier picture of the same decoder. Such pictures are now refused.
- **HEVC pictures of very many slices (`heifer-hevc-dec`)**: the time grew with the square of their number, up to a minute for 13 MB. It no longer does, and pictures of more than 65,536 slices are refused.
- **HEVC bit depths over 16 (`heifer-hevc-dec`)**: a video parameter set could ask for up to 23, which panicked with overflow checks and gave a wrong picture without. They are now refused.
- **JPEG strips of TIFF files (`heifer-tiff`)**: one that held the same component several times passed for complete, with the others at zero. It is now an error.
- **Cancelling `decode_hdr` (`heifer`)**: this had no effect while the gain map of an Apple photo was decoded.

**Fixed**

- **Extreme colours in 16 bits (`heifer`)**: in limited range, some colours far outside RGB came out wrong instead of being clipped, or panicked with overflow checks.
- **Headers of images of more than 268 megapixels (`heifer`)**: `item_info` and `read_info` refused them, even for programs that allow more with `Options::max_pixels`. They decode nothing and now have no limit on pixels. Decoding keeps its own.
- **Highlights of iPhone photos (`heifer`)**: `decode_hdr` stopped at 4 times the SDR white, where macOS 27 goes up to 8. It now does the same (`APPLE_MAX_HEADROOM` is 8), reads the headroom that photos since iOS 17 store next to their gain map, and so keeps the highlights of those whose EXIF was removed.
- **Regions of HDR photos in sRGB (`heifer`)**: a region of a PQ or HLG photo that does not tell its peak luminance came out lighter than the same part of the whole image, since the peak was that of the pixels decoded. It is now 1,000 cd/m² for both.
- **Animations that FFmpeg writes to loop forever (`heifer-isobmff`)**: the largest duration that a version 1 track header can hold was read as a number of repetitions, up to 262,144 pictures for a file of a few. It now means no end, and `decode_sequence` gives each picture once.
- **QuickTime files of Apple devices (`heifer-isobmff`)**: those whose list of boxes ends with a zero, as QuickTime allows, were refused as cut short.
- **Videos whose groups of pictures are open (`heifer`)**: decoding one frame shown just before a keyframe failed or gave the next one, and so did a video that starts with such frames. The frame is now decoded from the keyframe before, and a video that starts with them skips them, as players do.
- **Reordered frames from a reader (`heifer`)**: `decode_sequence_reader` decoded a group of pictures again for each frame shown out of decoding order, and gave up on long groups. It now decodes each frame once.
- **Base layer of 3D-HEVC streams (`heifer-hevc-dec`)**: it is a plain HEVC stream, but was refused.
- **SHVC streams whose layers differ in size (`heifer-hevc-dec`)**: `decode_layers` could give wrong pictures for the upper layer. It now refuses them as not supported.

## 1.12.1 - 2026-12-29

**Security**

Four ways for a small HEIC or AVIF file to crash a decode or make it very expensive, reported by Lockbook. Times are those of a picture of 16384x16384 from a file of 60 KB, on ten threads of an Apple M5.

- A grid with a tile outside the image, whose tiles have an alpha plane, panicked. New in 1.11.0. Such tiles are now skipped.
- Each rotation or mirror of an image copied it, and a file can ask for 255 of them: 250 took 62 s. They are now added up and done in one or two copies: 0.4 s.
- Overlays held all their layers in memory: they now hold one at a time. An overlay of eight 67-megapixel layers takes 0.4 GB instead of 2.3 GB.
- ICtCp pictures computed the curves of PQ and HLG for each pixel: they now read them from tables. A PQ picture takes 0.7 s instead of 5.7 s. Colours differ by at most 0.2 of a 16-bit step, 1.1 in the eight darkest.

## 1.11.1 - 2026-12-29

**Security**

Five ways for a small HEIC or AVIF file to crash a decode or make it very expensive, reported by Lockbook. Times are those of a picture of 16384x16384 from a file of 60 KB, on ten threads of an Apple M5.

- A grid with a tile outside the image, whose tiles have an alpha plane, panicked. New in 1.11.0. Such tiles are now skipped.
- Each rotation or mirror of an image copied it, and a file can ask for 255 of them: 250 took 62 s. They are now added up and done in one or two copies: 0.4 s.
- Overlays held all their layers in memory: they now hold one at a time. An overlay of eight 67-megapixel layers takes 0.4 GB instead of 2.3 GB.
- ICtCp pictures computed the curves of PQ and HLG for each pixel: they now read them from tables. A PQ picture takes 0.7 s instead of 5.7 s. Colours differ by at most 0.2 of a 16-bit step, 1.1 in the eight darkest.
- A forged `cu_qp_delta_abs` of 2^31 in HEVC panicked in builds with overflow checks, and one close to 2^32 was taken for a small negative value: both are now refused, as in 1.12.0.

## 1.12.0 - 2026-12-28

**Changed**

- **Faster HEIC encoding (`heifer-hevc-enc`)**: blocks that are clearly better split in the source are no longer tried whole, and `Medium` compares fewer modes. In 4:2:0, `Medium` takes about 35% less time for still pictures, with files 1.3% larger at equal SSIM: they stay 8% smaller than those of x265 `medium`. `Fast` takes 18 to 20% less time for the same size at equal SSIM, 1% more at equal PSNR, and 16% less time in 4:4:4. Grey pictures change too. Apart from the fix below, `Fastest`, `Slow`, 4:2:2 and lossless pictures, sequences, and `Medium` in 4:4:4 do not.
- **Faster HEVC decoding (`heifer-hevc-dec`)**: measured on 1056 public pictures, each coded by x265 at three qualities, in 10 bits and in 4:4:4. On x86-64 under Linux they take about a third less time (34% on an AMD EPYC, 35% on an Intel Xeon), and on an Apple M5 26% less on one thread and 28% less on ten. On average they now take less time than ffmpeg with its assembly in each of the five formats, on the three processors: 0.92 of its time on one thread of the EPYC, 0.94 on the Xeon and 0.73 on the M5; 0.74 and 0.80 on four threads of the first two, 0.63 on ten of the M5. Under Windows, on AMD EPYC processors: 0.93 on one thread and 0.69 on four. On x86-64 with one thread the lead is small: 4:4:4 on the Xeon is level with ffmpeg (0.995), and one picture in six on the EPYC and one in three on the Xeon still take more.
- **Faster AV1 decoding, above all on x86-64 (`heifer-av1-dec`)**: on an AMD EPYC, 14 photos take about 32% less time on one thread and 21% less on four and eight, and 4 videos 27%, 14% and 12% less. Against dav1d, which has AVX2 code, that is 1.5 times its time for photos and 1.8 for videos on one thread, about the same and 0.8 on four. Built with `-C target-cpu=x86-64-v3`, for processors with AVX2, it is 1.4 times for photos and 1.75 for videos on one thread. On an Apple M5, still pictures take 2 to 3% less time and videos about 2% less.

**Fixed**

- **AV1 streams at the limits of the format (`heifer-av1-dec`)**: every stream of the Argon suite for the main, high and professional profiles, 2763 of them, now decodes to its reference MD5, on one thread, on four, and with `decode_ahead`. Before, 846 did: the others, made to reach the corners of the standard, gave wrong pixels or an error. This concerns very large coefficients, film grain taken from a picture that shows none, references that a stream drops, segment numbers of skipped blocks, and temporal units without a picture of the chosen layers, for which `FrameParser::parse` returns an empty vector.
- **Coefficients out of range in AV1 (`heifer-av1-dec`)**: damaged streams, or streams of careless encoders, whose transforms overflow give the same pixels as dav1d on ARM, and nearly always as libaom. The standard forbids such streams, and dav1d itself gives other pixels on x86-64.
- **Narrow AV1 pictures with super-resolution (`heifer-av1-dec`)**: those less than 32 samples wide came out wrong, in ordinary files of aomenc too.
- **Frames lost without an error in damaged AV1 streams (`heifer-av1-dec`)**: a frame whose only header is marked as a copy was skipped. It is now read, as dav1d does.
- **Same answer from memory and from a reader (`heifer`)**: in damaged files, a box too short for its own header ended the file in memory, but functions that take a reader went on after it, and could give another brand and file kind.
- **A neighbour file could be lost (`heifer-cli`)**: converting to `photo.jpg` overwrote and removed an existing `photo.partial`, even without `--force`. Temporary files now have a name of their own and never replace a file.
- **HEIF sequences keep their bit depth (`heifer-cli`)**: a 10-bit sequence written again as `.heics` or `.avis` went through 8 bits, even with `--lossless`. With `--lossless`, a `.webp` output, which has 8 bits, is refused.
- **Options that `--frames` and `--frame` ignored (`heifer-cli`)**: `--region` crops every image of `--frames`. For an animated output, `--region` and `--frame` are now errors, like `--color-space` and `--tone-map` with `--frame`, `--frames` or a sequence output.
- **Long delays in APNG (`heifer-cli`)**: those above 65.535 seconds were cut to it.
- **Colours of 10-bit 4:4:4 HEIC at the best quality (`heifer-hevc-enc`)**: at QP 0, `Medium` and `Slow` quantized chroma for another QP than decoders use, which left larger errors than it should in very contrasted blocks.
- **HEVC sequences after a damaged picture (`heifer-hevc-dec`)**: when a picture came with a new SPS and a damaged PPS, the other PPS kept values computed for the previous picture size, and the next pictures could decode wrongly.
- **Forged QP changes in HEVC (`heifer-hevc-dec`)**: a `cu_qp_delta_abs` close to 2^32 was taken for a small negative value instead of being refused, and one of 2^31 panicked in builds with overflow checks.

## 1.11.0 - 2026-12-26

**Added**

- **PNG and APNG (`heifer-png`, `heifer` features `png` and `png-encoder`, off by default)**: the functions that take a whole file read PNG too, like TIFF, and its animations as sequences. Those about what only HEIF has, regions included, return `Error::Unsupported`. `EncodeCodec::Png` writes lossless files of 8 or 16 bits, and animations with `encode_sequence`, with ICC, EXIF and XMP. New `FileKind::Png` and `Error::Png`.
- **`heifer-png`, new crate**: reads every PNG file, interlaced ones, animations and metadata included, and writes them in the smallest colour type that keeps every sample, on four levels and every core. Without `unsafe` or third-party dependencies.
- **`heifer-deflate`, new crate**: the Deflate and zlib code of `heifer-tiff`, now shared with `heifer-png`. TIFF files do not change.
- **MV-HEVC (`heifer-hevc-dec`)**: `SequenceDecoder::decode_layers`, `decode_layers_in_display_order` and `flush_layers` return every view of a stream, with their `layer_id` and `view_id` (`LayerFrame`). The 9 official MV-HEVC streams match their MD5 on every view. `heifer` still shows the base view.
- **Timing of HEVC streams (`heifer-hevc-dec`)**: the time scale and buffering parameters of the VPS and SPS (`TimingInfo`, `HrdParameters`), and the field or frame structure of each picture (`PicTiming`).
- **`Error::LimitExceeded` (`heifer`)**: an image over `max_pixels` or `max_memory_bytes`, which gave the `Error::Invalid` of damaged files.
- **Cancelling inside a picture (`heifer`, `heifer-hevc-dec`, `heifer-core`)**: a cancelled `DecodeControl` stops a large HEVC picture, still or in a sequence, at the next row of blocks: a 16384×16384 image returned up to 0.7 s later. New `DecodeControl::cancel_flag`, and in `heifer-hevc-dec` `DecodeWorkspace::set_cancel`, `SequenceDecoder::set_cancel` and `Error::Cancelled`.
- **Truncated and damaged photos (`heifer`, `heifer-core`, CLI)**: `DecodeControl::with_damaged_tiles`, off by default, keeps the tiles of a grid that decode, as after an interrupted download, with black in place of the others; `damaged_tiles` counts them. In the CLI, `--partial`. Images made of a single picture still give an error, and so do truncated grids whose description comes after the tiles, as in the files that heifer writes.
- **`HdrImage::gain_map_failed` (`heifer`)**: see the damaged gain maps below.
- **Conformance on CI**: every picture of the 205 official HEVC version 1, Range Extensions and MV-HEVC streams is compared with its reference MD5, on Linux (x86-64, 32-bit x86, ARM), Windows and macOS, and a missing stream fails the run.
- **`--bit-depth 8|10|12` (CLI)**: for HEIC and AVIF files.
- **`Exif::referenced_len` (`heifer`)**: where the data that the tags refer to ends. The `image` hooks open `.heics` and `.heifs` files.
- **`exif_tiff`, `is_image_profile` and `HeifWriter::add_orientation` (`heifer-isobmff`)**: also, `Error` is `Clone`.
- **Random HEVC streams on CI**: 167 small streams with random settings and data, from 8 to 16 bits, decode to the samples of the reference software. New ones are compared with it every week, and 5000 after each change to the decoder (`scripts/random-hevc.sh`).
- **Test corpus on CI**: 1519 pictures of other projects and of our own, ordinary, odd and damaged ones, decode to the same samples on Linux (x86-64, 32-bit x86, ARM), Windows and macOS, and 2960 generated pictures encode to the same HEVC streams, which ffmpeg decodes to the same samples.
- **av1-avif on CI**: the 210 AV1 items and 172 files of the test set are compared with dav1d. The counts given before, 238 and 180, counted 8 files twice.

**Changed**

- **AVIF stills (`heifer-av1-enc`)**: drawings, screenshots and icons are coded with palettes of up to 8 colours and with copies of blocks already coded, transforms are chosen with their real cost, and `Medium` tries every intra mode. At equal SSIM, 4:2:0 files of `Medium` are 12% smaller than those of 1.10.0 on photos, 39% on screenshots, 34% on captures of games, 32% on cut-out images, 29% on icons and 9% on textures (62 pictures kept apart until the end); synthetic test patterns can grow. Those of `Fast` are 9% smaller on photos and 17 to 53% on the rest. Part of it is the thumbnail that images over 1024 pixels lose (see below): without this, photos would be 6% smaller with `Medium` and 2% with `Fast`, and screenshots and captures of games 5 or 6 points less. Lossless files are 2% smaller on photos and 11 to 38% on the rest.
- **Time of AVIF stills**: `Medium` takes 8 to 12% longer on photos and about 30% on textures, but 50 to 80% longer on drawings, screenshots and captures of games, and lossless images 1.5 to 2.4 times longer. `Fast` runs 5% more instructions on photos and 21 to 49% more on the rest. `Slow` runs 34 to 43% of the instructions that it did, for files 13 to 28% smaller on 36 pictures.
- **`EncodeSpeed::Thorough` for AVIF**: `Medium` now does the search that it did; it adds every transform on photos: about 20% slower for files about 2% smaller. On drawings it is the same as `Medium`.
- **AVIF sequences**: at equal PSNR, files of `Medium` are 5 to 8% smaller on three clips and 2% larger on a fourth; those of `Fast` 4 to 13% smaller on the four.
- **AVIF thumbnails (`heifer`)**: like HEIC images, AVIF images of less than 4 megapixels no longer get a thumbnail, for which `decode_thumbnail` now returns `None`: `decode_preview` reads a small version of any image.
- **`Options::max_memory_bytes` (`heifer`)**: HEIF images count for what is held with them, no longer for three times their size: 512 MiB now accept a photo of 48 megapixels at 16 bits, where 24 megapixels were refused.
- **Regions and previews of grids with alpha (`heifer`)**: they only read and decode the tiles that they need, as without alpha: a 256×256 region of a 108-megapixel image takes 6 MB instead of 1.8 GB, and its preview 15 MB instead of 900 MB.
- **EXIF orientation in `HeifEncoder` (`heifer`)**: HEIC and AVIF files get it as `irot` and `imir`, where the tag was reset and the photo stayed on its side. If you already turned the pixels, reset the tag first. The EXIF data that the `image` decoder gives now have an orientation of 1, as its pixels are upright.
- **HEIC sequences (`heifer`, CLI)**: no B-frames by default: macOS does not open sequences that have some. Files are slightly larger; `EncodeOptions::with_b_frames` and `--b-frames` bring them back. AVIF sequences do not change.
- **Lossless HEIC of more than 10 bits (`heifer`, CLI)**: an error instead of a silent reduction to 10 bits, unless a bit depth of 10 is asked for. 10-bit images widened to 16 bits are still written exactly.

**Fixed**

- **Same HEIC files on every system (`heifer-hevc-enc`)**: `Fast` and `Medium` could write slightly different files, all of them valid, from one system to another, when two choices cost almost the same.
- **Alpha of rotated, mirrored or cropped grids (`heifer`)**: when the alpha plane has its own transforms, as in files of Apple, it was turned twice, with wrong pixels or an error.
- **Alpha planes of other layouts (`heifer`)**: grids lost the alpha of their tiles, which is how `heif-enc` writes it. A plane of another size than its image was cropped or refused, and is now scaled. A plane that is a grid or an `iden` image was refused when the image is a single picture.
- **Photos too light in sRGB (`heifer`)**: `decode_srgb*`, `--color-space` and the previews in sRGB took photos of older Samsung phones, and others, for SDR video, and made them visibly lighter. The transfer characteristics 1, 6, 14 and 15 are now read as sRGB with the primaries of sRGB and Display P3, and ignored when only the HEVC stream of the tiles of a grid has them, as macOS does. `decode` does not change.
- **Colours of HEIC images (`heifer`)**: an `nclx` property with an unspecified matrix now leaves that of the HEVC stream, and the tiles of a grid or the source of an `iden` image take the `nclx` of that image when they have none. Matrix 0 with subsampled chroma, and colour primaries 0, are read as unspecified instead of giving green and purple pictures.
- **Tiles of grids (`heifer`)**: tiles with a rotation or a crop that changes their size were refused. Tiles of several sizes, some of which showed only in part, are now an error.
- **Damaged gain maps (`heifer`, CLI)**: `decode_hdr` and `--tone-map` gave an error for a photo whose gain map cannot be decoded, as some of the iPhone 15. They now give the image without it, with `gain_map_failed` set and a message.
- **Memory of `decode_all` (`heifer`)**: files with many images are refused from their headers, before the first one is decoded.
- **Chroma at the edges of AVIF pictures (`heifer-av1-enc`)**: when a transform split was tried and dropped, chroma predicted from luma could use the wrong area of a block that crosses the right or bottom edge. Files were valid, but the encoder judged, and in sequences predicted from, samples that decoders do not have.
- **HEVC pictures with dependent slices (`heifer-hevc-dec`)**: when filtering across slices is off, deblocking and SAO also stopped at the start of every dependent slice segment, with slightly wrong pixels there (#106).
- **HEVC with extended precision (`heifer-hevc-dec`)**: streams whose large coefficients use the limited binarization of `extended_precision_processing_flag` were refused.
- **Order of HEVC pictures (`heifer-hevc-dec`)**: some videos of x265 declare one picture buffer too few, and two neighbouring pictures could come out swapped from `decode_in_display_order`.
- **HEVC scaling lists (`heifer-hevc-dec`)**: those of a PPS were applied even when the SPS turns scaling off. The standard forbids such streams.
- **`hvcC` boxes of version 0 (`heifer-isobmff`)**, written before the standard was final, are read.
- **HEVC that heifer does not decode (`heifer-hevc-dec`)**: streams with screen content coding tools, separate colour planes or 3D-HEVC now give `Error::Unimplemented` with that name, instead of an unclear error or wrong pixels.
- **HEVC streams with other layers (`heifer-hevc-dec`)**: a damaged VPS, damaged parameter sets of another layer (alpha, second view) and reserved NAL units no longer prevent the base picture from being decoded.
- **Memory of Brotli `unci` images (`heifer`)**: decompression stops at the size limit instead of after it.
- **`info` and metadata of TIFF files (`heifer`)**: read from a `Read + Seek` without loading the whole file.
- **Files that other readers open (`heifer`, `heifer-isobmff`)**: data after the last box, malformed properties that the image does not need, no `pitm`, another handler than `pict` and two `meta` boxes no longer refuse the file.
- **Metadata extents of length 0 (`heifer-isobmff`)**: Apple writes them for empty metadata. `decode_reader` and the CLI refused such photos of the Vision Pro, and `read_metadata` could return megabytes of other data.
- **EXIF data of Xiaomi and Sony photos (`heifer`, CLI)**: the data of the phone after the EXIF segment are left out, and both kinds of photos keep their EXIF data in JPEG files.
- **`--color-space` and `--tone-map` (CLI)**: the pixels were turned but the EXIF orientation kept: viewers turned them twice.
- **`--gain-map` (CLI)**: also writes ISO 21496-1 gain maps.
- **CMYK profiles (`heifer`)**: neither written to nor used for RGB images: macOS did not open HEIC files made from CMYK JPEG ones.
- **Many-tile grids, overlays and `DecodeControl` (`heifer`, `heifer-isobmff`, `heifer-hevc-dec`)**: item references (`iref`) are indexed at parse time, parameter-set batches parse only the last VPS/SPS/PPS per ID and check cancellation, a still picture reads only the PPS and SPS that its slices name, images that a tile is predicted from count in the limits of derived images, shared `hvcC` parameter sets (including failures, prioritized by `uses × size` up to 64 `ParameterSets`, with uncached bytes counted in the derived-graph budget and zero slots for unshared `hvcC` boxes) and per-item alpha lookups are cached across `read_info`, VUI matrix resolution (12/13/14), per-tile alpha, nested grids, predicted items and `iovl` inputs (deduplicated), nested grids no longer multiply `max_threads`, and `DecodeControl` cancellation and `max_threads` are honoured inside grid/preview tiles, `item_info` and downscaling in previews, ICC conversions and PQ/HLG tone mapping.
- **HEVC residual context and inverse transform attribution (`heifer-hevc-dec`)**: added `NOTICE` files crediting `heic-rs` (Copyright (c) 2026 Thomas Braun, MIT) for code introduced in commit `d7e70834` (shipped in `v0.3.17`–`v1.10.0`), and rewrote the affected `syntax.rs` and `recon.rs` code from ITU-T H.265.
- **10-bit sequences (CLI)**: samples were rounded down.

## 1.10.0 - 2026-12-24

**Added**

- **WebP decoding (`heifer-webp-dec`, `heifer` feature `webp`, off by default)**: lossy, lossless, alpha and animation, with the exact pixels of `dwebp` 1.6. The functions that take a whole file read WebP too; those about what only HEIF has (regions, thumbnails, auxiliary images, gain maps, HDR, lossless metadata edits) return `Error::Unsupported`. The EXIF orientation is not applied: read it with `Exif::orientation`. New `FileKind::WebP`, `Error::WebP` and `SequenceInfo::loop_count`.
- **WebP encoding (`heifer-webp-enc`, `heifer` feature `webp-encoder`, off by default)**: `EncodeCodec::WebP` writes lossy files, lossless ones with `EncodeFormat::Lossless`, and animations with `encode_sequence`, with alpha, ICC, EXIF and XMP, on the four speed presets. New `encode_sequence_with_metadata`, `EncodeOptions::loop_count` and `Error::WebPEncode`. `EncodeOptions::sharp_yuv` and `EncodeOptions::near_lossless` do what `cwebp -sharp_yuv` and `-near_lossless` do.
- **TIFF (`heifer-tiff`, `heifer` features `tiff` and `tiff-encoder`, off by default)**: the functions that take a whole file read TIFF and BigTIFF too, like WebP: the first page, or every page with `decode_all`. Those about what only HEIF has, regions included, return `Error::Unsupported`. `EncodeCodec::Tiff` writes lossless files of 8 or 16 bits, gray ones on one channel, with alpha, ICC, EXIF and XMP. New `FileKind::Tiff` and `Error::Tiff`. The orientation is not applied: read it with `Exif::orientation`. The profile of a CMYK or CIELab file, whose pixels are converted to RGB without it, is left out.
- **`heifer-tiff`, new crate**: reads classic and BigTIFF files, in strips, tiles or planes, with every page: 1 to 64 bits, signed or not, floating point, gray, palette, RGB, CMYK, CIELab and YCbCr, any number of channels, uncompressed, PackBits, LZW, Deflate, Zstandard, LZMA, WebP, JPEG (baseline, progressive and the old form), and fax Group 3 and 4. Writes gray and RGB, with alpha or other channels, of 8 to 64 bits or in floating point, uncompressed, PackBits, LZW or Deflate, JPEG, and fax for black and white, in strips or tiles, with ICC, XMP, EXIF, GPS, orientation, resolution and texts. `Decoder` reads one region at a time and `Encoder` writes a few rows at a time, for files larger than the memory, as BigTIFF above 4 GiB. On every core, without `unsafe` or third-party dependencies.
- **CLI**: `.webp` files are read and written by heifer, animations included, and folders include their `.webp` files. `-q` makes `.webp` output lossy. New `--sharp-yuv` and `--near-lossless`. `.tif` files are read and written by heifer too: BigTIFF and every compression of `heifer-tiff` are read, EXIF data and profiles are kept, and `--color-space` converts their colours.
- **`EncodeSpeed::Fastest` and `--speed fastest`**: writes HEIC images in one pass, with decisions made on the source. Several times faster than `Fast`, for larger files. Lossless images try fewer modes than with `Fast`. The same as `Fast` for 4:2:2, sequences, AVIF and WebP. `SpeedPreset::Fastest` in `heifer-hevc-enc`.
- **`encode_bgr8`, `encode_bgra8` and `encode_gray8` (`heifer`)**: encode 8-bit pixels in these layouts, in every format, without a conversion to RGB first.
- **Fuzzing and benchmarks**: `webp`, `webp_encode` and `tiff` fuzz targets, all run on CI; small fuzzed HEIC pictures now use the code for several threads, which they were too small to reach. WebP against libwebp in [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md).

**Changed**

- **CLI**: `--frames out.webp` writes one animated file, like `.gif` and `.apng`, instead of numbered images. `.webp` output stays lossless by default, with smaller files that take longer to write: 4.8 MB in 1.1 s instead of 7.4 MB in 0.10 s on one 12 MP image. `--speed fast` is quicker. `.tif` output is compressed with LZW, and floating-point `.tif` input becomes 16-bit integers, limited to the range from black to white.
- **New crate `heifer-core`**: `Image`, `Sample`, `DecodeControl` and `DecodeProgress` moved there so that future codec crates can share them without depending on `heifer`. `heifer` re-exports them at the same paths, so no caller changes. `DecodeControl::report_progress` is new: it lets a codec crate call the progress callback.
- **HEIC encoding (`heifer`)**: images of up to 2 megapixels and 2048 pixels a side are coded as one picture instead of 1024×1024 tiles, and larger ones as tiles that share the image evenly. HEIC images of less than 4 megapixels no longer get a thumbnail, for which `decode_thumbnail` now returns `None`: `decode_preview` reads a small version of any image. A 1200×1024 photo takes 8% fewer bytes at quality 68, 19% fewer at quality 45. AVIF files do not change.
- **`heifer`**: the HEIF decoding code moved from `lib.rs` to a private `heif` module. No public item changed.
- **Versions**: a crate now gets a new version only when it, or a crate it uses, changes. `heifer`, `heifer-cli` and `heifer-js` keep one common version. `heifer-core`, `heifer-webp-dec`, `heifer-webp-enc` and `heifer-tiff` start at 1.0.0.

**Performance**

- **`Fast` HEIC files (`heifer-hevc-enc`)**: a new engine codes 4:2:0, 4:4:4 and monochrome images: it proposes sizes and modes from the source on all threads, then compares them by errors and bits in one pass. Files are about 10% smaller again at equal SSIM, with 25 to 45% fewer instructions and a better use of the cores. The same quality setting gives a slightly better image than before.
- **`Medium` HEIC encoding (`heifer-hevc-enc`, `heifer`)**: 4:2:0 and monochrome images, transparency included, are coded by the engine of `Fast` with a wider search. On seven images and an Apple M5, `Medium` is 1.2 to 1.6 times faster on one core and 1.8 to 2.2 times on ten, at quality 50 and 80. On 66 images, files are as large on average at equal SSIM: 2% smaller for screenshots, up to 1% larger for photos, textures and cutouts; colours take 3% fewer bytes, and luma PSNR 2% more. 4:4:4 images do not change, except their transparency.
- **`Medium` and `Slow` HEIC files (`heifer-hevc-enc`)**: 1 to 2% smaller again at equal SSIM for still pictures: the distortion of each 8×8 block is weighted by its activity, and smaller blocks are tried more often.
- **Speed of lossy HEIC encoding (`heifer-hevc-enc`, `heifer`)**: about 25% fewer cycles on one core for the same files. Threads code any CTU that is ready instead of waiting in their row, and join the last tiles of a grid.
- **Lossy HEIC encoding (`heifer-hevc-enc`)**: smaller files at equal SSIM: 10% for `Medium` and 9% for `Fast` in 4:2:0, 12% in 4:4:4. The adaptive QP follows SSIM, the bits are shared differently between luma and colours, and RDOQ counts the flags of empty sub-blocks. Colours take part of the cost: at equal quality of U and V, files grow by 8 to 17%. Files made with the same quality setting are not the same as before.
- **Single HEIC pictures (`heifer-hevc-dec`, `heifer`)**: a picture that is not a grid now uses several cores. Its rows of CTBs are decoded side by side when it was coded for that (`entropy_coding_sync_enabled_flag`, the default of x265 and so of libheif), and the in-loop filters run on bands of rows in any case. On an Apple M5, 28 MP written by libheif takes 65 ms instead of 336, and 2 MP 7.9 ms instead of 35. New `DecodeOptions::max_threads` in `heifer-hevc-dec`, 1 by default. SAO no longer copies whole planes, and the memory of the parser is freed before the image is converted.
- **Memory of HEIC pictures (`heifer-hevc-dec`, `heifer-isobmff`, `heifer`)**: the data of a picture are read where they are in the file, and the grids of the decoder take less: 28 MP from libheif peak at 211 MB instead of 253 on ten threads, 202 instead of 225 on one. New `decode_units_view_into` in `heifer-hevc-dec` and `hevc_nal_units` in `heifer-isobmff`.
- **HEIC sequences (`heifer-hevc-dec`, `heifer`)**: P and B pictures coded with `entropy_coding_sync_enabled_flag` are decoded by rows of CTBs side by side too, and so on several cores even when the sequence is a single group of pictures. Clips of that kind, on an Apple M5, take about 2.7 times less time on four threads and 3.4 times on ten.
- **Pictures with a `clap` property (`heifer-core`, `heifer`)**: the crop happens in place: an 11 MP photo peaks at 73 MB on one thread instead of 113. New `Image::into_cropped`.
- **HEVC decoding (`heifer-hevc-dec`)**: deblocking, SAO, both transforms and the storage of predictions work on whole rows of samples. On one thread of an Apple M5, strongly compressed photos take 16% less time, 4:4:4 ones 15%, screenshots of games 11%. The thresholds of deblocking are computed once per picture: another 2% on strongly compressed photos, up to 1% on others.
- **Speed of `Fast` and `Medium` HEIC files (`heifer-hevc-enc`)**: modes that cannot win are given up early, and flat blocks skip the search. On one thread of an Apple M5, 4:2:0 pictures and alpha planes take about 26 to 34% less time. `Medium` in 4:4:4, which has another engine, does not change. The files are the same, byte for byte.
- **HEIC encoding on Intel and AMD (`heifer-hevc-enc`)**: the costs of prediction modes are computed in an order that suits x86-64. On one thread of server processors, `Fast` takes 5 to 25% less time, `Fastest` 5 to 28% and `Medium` 6 to 33%, for the same files. On an Apple M5, about 1% less, from larger transforms made by whole rows.
- **iPhone photos (`heifer-hevc-dec`, `heifer`)**: rotated grids are converted and turned in bands that stay in cache, and coefficient levels are read without branches that the processor cannot predict: 8 to 18% fewer cycles on one core.
- **Lossless HEIC encoding (`heifer-hevc-enc`)**: a new engine decides every block from the source, on all threads at once, and codes with the cross-component prediction, implicit RDPCM and persistent Rice adaptation of the Range Extensions. Files are a third smaller than those of 1.9.0 at `Fast` on a corpus of 201 pictures (23% on photos), and written about ten times faster. libheif, ffmpeg and macOS read them; decoders without these tools do not.
- **AVIF stills (`heifer-av1-enc`)**: the search for modes and partitions of 8-bit pictures weighs bits less, and keeps more texture. At equal SSIM, files are 1.7% smaller with `Medium` and 1.0% with `Fast` on 201 pictures, and about 2% with `Thorough` and `Slow` on samples of 21 and 23. The same quality setting gives a better image than before, in a file 1 to 2% larger with `Fast` and 3 to 9% with `Medium`. The bit costs of coefficients are computed once per tile.
- **AV1 sequences (`heifer-av1-dec`)**: inter prediction, warps, compound blending and the motion field run on vectorized kernels, and inter frames are now predicted, filtered and grained on several threads. New `Decoder::decode_ahead`, which `.avis` files use, is given several frames and decodes up to 8 at once, or 16 small ones. Raw decode, one frame at a time, of 720p clips of 30 or 40 frames on an Apple M5, against 1.9.0: 5 to 8 times fewer cycles on one thread, and on ten threads `841 ms` → `73 ms`, `1042 ms` → `146 ms`, `767 ms` → `74 ms`, `401 ms` → `44 ms`, `178 ms` → `30 ms`. With `decode_ahead`, 14 clips take another 40% less time on ten threads, for more memory. Against dav1d 1.5.5 on these clips, heifer takes 10% more cycles on one thread, and 20% and 17% less time on four and ten. `.avis` files of 40 frames, RGBA conversion included, take 27 to 29% less time on ten threads than one frame at a time, for 90 to 130 MB more in 720p.
- **AV1 stills (`heifer-av1-dec`)**: loop restoration, CDEF, deblocking, film grain, directional intra prediction, coefficient contexts and the transforms of 10- and 12-bit pictures are vectorized better, and film grain is made on the threads of the decoder. Time on one thread: `-14 %` to `-30 %` on photos with loop restoration, `-17 %` on a 10-bit photo, `-14 %` on a 12 MP photo, `-44 %` to `-48 %` with film grain (ten threads: `14.4 ms` → `7.9 ms` in 8-bit, `15.6 ms` → `8.2 ms` in 10-bit), `-9 %` to `-13 %` on ordinary 2 MP photos. Intra pictures are then decoded in small tasks that threads share, and symbols, palettes, CDEF and small transforms take fewer instructions. On an Apple M5 and 17 kinds of pictures, heifer now takes less time than dav1d 1.5.5 on four and ten threads for all of them, by 9 to 20% for most; on one thread it takes less for 15 and the same for the other two. Pictures coded with super-resolution decode more than twice as fast on one thread. Pixels are unchanged. Method, dav1d comparison and what did not help: [`docs/AVIF_DECODE_PERF_EXPERIMENTS.md`](docs/AVIF_DECODE_PERF_EXPERIMENTS.md).
- **Memory of AV1 stills (`heifer-av1-dec`)**: pictures are filtered in place, and tiles only keep the blocks that the next ones read: a 21 MP photo peaks at 75 MB instead of 151 on four threads and 79 instead of 157 on ten. A 128 KB file with thousands of tiles, which took 837 MB, takes 130 at most.
- **Small HEIC images and memory (`heifer-hevc-enc`, `heifer`)**: threads are only started for the pixels that are worth it, and alpha is coded next to the colours: 64×64 icons take 0.11 ms instead of 0.35 on ten threads with `Fastest`. The engine of `Fastest`, `Fast` and lossless images reads its source one row of blocks at a time (new `encode_rows16`): encoding 1.2 MP on one thread peaks at 7.6 MB instead of 15.2 and, for a smooth picture without loss, 7.4 instead of 22.4. `encode` no longer rescales samples that already have the right depth: a 10 MP image takes 8% less time with `Fastest`, on one thread or ten.

**Fixed**

- **Names with several dots (CLI)**: `--to png` turns `photo.edit.heic` into `photo.edit.png` instead of `photo.png`, so that `photo.edit.heic` and `photo.original.heic` can be converted together (#97).
- **Premultiplied alpha (`heifer`)**: images and sequences whose colours are stored multiplied by alpha (`prem` references, as `avifenc --premultiply` writes) are now returned with straight alpha, like every other image. Their translucent pixels came out too dark.
- **Layered AVIF files (`heifer`, `heifer-av1-dec`)**: the `a1op` property, which chooses the operating point to show, is followed instead of always showing the first one. New `FrameParser::with_operating_point`.
- **AV1 super-resolution (`heifer-av1-dec`)**: some pictures more than 3345 pixels wide coded with super-resolution came out with rows shifted by one sample.
- **Truncated HEIC and AVIF files (`heifer-isobmff`, `heifer`)**: a file whose end is missing is read when the data of the image itself are all there, as in iPhone photos, where a gain map or a depth map comes last. If any of the image is missing it is still an error, never a partial picture.
- **Detection by the `image` crate (`heifer`)**: HEIC and AVIF files whose major brand is `mif1`, `mif2`, `msf1`, `hevc` or `hevx` are recognised from their content. Before, `image::load_from_memory` did not know their format.
- **`mini` files (`heifer-isobmff`, `heifer`)**: HEIC and AVIF files with a `mini` box, the low-overhead form of ISO/IEC 23008-12 (brand `mif3`), are read by every function and by the `image` decoder, with alpha, ICC, EXIF, XMP, orientation, `clli` and `mdcv`. They used to fail for want of a `meta` box. Those with a gain map or floating-point samples give `Error::Unimplemented`, and lossless metadata edits still need a `meta` box.
- **Colours at the edge of a crop (`heifer`)**: with subsampled chroma, the last column and row of an image with a `clap` property were tinted by the pixels cropped out. They are now left out of the interpolation, as macOS does. Images whose `clap` follows a rotation or a mirroring, which MIAF forbids, are not concerned.
- **DC prediction with implicit RDPCM (`heifer-hevc-dec`)**: in blocks coded without transform (`cu_transquant_bypass_flag`) of streams with `implicit_rdpcm_enabled_flag`, the DC mode lost its edge filter, which H.265 only takes from the horizontal and vertical modes. Lossless pictures using both came out wrong.
- **YCgCo-Re and YCgCo-Ro depth (`heifer`)**: since 1.9.0 `decode` gives these images their RGB depth, 2 or 1 bits below the coded one, but `read_info`, and the `image` decoder with it, still announced the coded depth. Grids whose tiles have this matrix only in their bitstream, and regions and previews of any grid with it, were refused. Found by fuzzing.
- **Contradicting parameter sets (`heifer`)**: an `hvc1` image whose data hold parameter sets, which the format does not allow there, of another size or depth than its `hvcC` is now an error, as for AV1: `read_info` announced one image and `decode` gave another.

## 1.9.0 — 2026-12-21

Timings are on an Apple M5 (4 performance + 6 efficiency cores), against heifer 1.8.0 on the same machine; details in [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md).

**Added**

- **ICC / colour conversion (`heifer`, #52)**: `decode_srgb*` now converts SMPTE ST 428-1 CIE XYZ images (`nclx` colour primaries `10`, transfer characteristics `17`) directly to the target RGB colour space using `V = (48 · L / 52.37)^(1/2.6)` from H.273 Table 3.
- **AV1 decoder (`heifer-av1-dec`, #46)**: implemented `mark_ref_frames()` (`frame_id_numbers_present_flag`), `display_frame_id` and `delta_frame_id` validation, and `ref_order_hint[]` slot invalidation in `error_resilient_mode` so lost or reordered frames return an error instead of reading a stale reference slot.
- **`EncodeSpeed::Thorough` (`heifer`, `heifer-av1-enc`, `heifer-cli`)**: a preset between `Medium` and `Slow` (`--speed thorough`). For AVIF it is `Medium` with every luma intra mode and angle deltas: on four 1920-pixel photos, files are `3.8 %` smaller at equal PSNR and `4.0 %` at equal SSIM, for `17 %` more time (`150 ms` → `176 ms` per photo, every core). HEIC codes it like `Medium`.

**Performance**

- **AVIF encoding (`heifer`, `heifer-av1-enc`)**: the thumbnail is coded on its own thread while the image is coded, RGB to YCbCr conversion runs on every core, and the trellis caches its bit costs. Files are byte-identical; `photo.png`, `Medium`, five qualities: `725 ms` → `597 ms` on every core, `2537 ms` → `2431 ms` on one thread. HEIC encoding gains about `6 %` from the parallel thumbnail.

**Quality**

- **AVIF encoder (`heifer-av1-enc`)**: twice the trellis lambda. On four photos, qualities 30 to 90 (BD-rate, negative: smaller files): `Medium` PSNR `−2.6 %`, SSIM `+0.07 %`; `Slow` PSNR `−1.5 %`, SSIM `−0.1 %`.

**Fixed**

- **Colour matrices (`heifer`, #49)**: `nclx` matrices `11` (YDzDx / SMPTE ST 2085), `14` (ICtCp, BT.2100 PQ and HLG), `16` (YCgCo-Re) and `17` (YCgCo-Ro) are now accepted instead of returning `Error::Unsupported`. Fixed the YDzDx inverse matrix, added BT.2100 HLG ICtCp decoding, and adjusted YCgCo-Re/Ro output bit depths (`coded - 2` / `coded - 1`) for exact lossless round-trips. Matrix `15` (IPT-C2) stays refused because it is reserved in ITU-T H.273 and Dolby Vision Profile 5 requires proprietary RPU reshaping metadata.

## 1.8.0 — 2026-12-21

Timings are on an Apple M5 (4 performance + 6 efficiency cores), against heifer 1.7.0 on the same machine; details in [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md).

**Performance**

- **HEIC encoding on every core (`heifer-hevc-enc`, `heifer`)**: still pictures are coded with wavefront parallel processing: each thread codes a row of CTUs, two CTUs behind the row above. The output is byte-identical for any thread count, and the code stays free of `unsafe`. HEIC tiles share the cores left by the other tiles. Default encode of a 12 MP photo: `810 ms` → `678 ms` per file; `photo.png`: `332 ms` → `232 ms`. On small images that now fit one tile, all-core encoding is slower (`graphics.png`: `66 ms` → `82 ms`).
- **HEIC encoding on one thread (`heifer-hevc-enc`)**: bit estimates and context updates come from one table, `rdoq` stops at the last level, `Medium` tries 4×4 prediction blocks only when they may win and narrows its intra mode pre-selection, and a split stops once it costs more than the whole block (12 MP photo: `3748 ms` → `2533 ms`; `photo.png`: `994 ms` → `716 ms`).
- **HEVC decoding (`heifer-hevc-dec`)**: faster CABAC refill and bypass decoding, packed residual contexts, and constant scan tables (13 HEIC files: `490 ms` → `475 ms` on one thread, `116 ms` → `110 ms` on ten).
- **AV1 decoding (`heifer-av1-dec`)**: tile decoding overlaps band merge, deblocking and CDEF (#44); deblocking and CDEF run on 16 lanes and skip constant lines; inverse transforms only touch the columns that hold coefficients, with 16-bit columns for 8- and 10-bit pictures; coefficient CDFs are packed; intra tiles are painted on a spare thread. Raw decode of the reference AVIFs: 12 MP photo `33 ms` → `14 ms` (dav1d: `21 ms`), `photo` `8 ms` → `4 ms`, `graphics` `3 ms` → `2 ms`.
- **AVIF encoding (`heifer-av1-enc`)**: packed CDFs and precomputed quantization-matrix reciprocals (`photo.png`, `Medium`: `169 ms` → `158 ms`).
- **Grid previews (`heifer`)**: output indices are computed once per tile row and column instead of once per pixel (x86-64, `decode_preview_rgba8` on three 12 MP photos fitted to 2560×1360: `97 ms` → `60 ms`, `94 ms` → `72 ms` and `97 ms` → `75 ms`).

**Quality**

- **HEIC encoder (`heifer-hevc-enc`)**: 1024×1024 grid tiles instead of 512×512, adaptive quantization per 32×32 block, chroma QP offset −2, a retuned intra lambda, and SAO decided with the slice's lambda. Against x265 (BD-rate on YUV, negative: heifer smaller): `medium` PSNR `−4.6 %` → `−2.0 %`, SSIM `+3.2 %` → `−7.5 %`; `slow` PSNR `−2.3 %` → `+0.3 %`, SSIM `+2.2 %` → `−8.6 %`. Against libheif at equal SSIM, its files were `12.9 %` smaller than heifer's and are now `8.7 %` smaller.
- **AVIF encoder (`heifer-av1-enc`)**: trellis RDOQ and perceptual quantization matrices at low and medium bitrates.

**Added**

- **Encoder threads (`heifer-hevc-enc`)**: `EncoderConfig::threads` and `EncoderConfig::with_threads` set how many threads code the rows of a still picture.
- **Filter state import (`heifer-hevc-dec`)**: `Reconstructor::import_filter_state` copies a saved deblocking state into a reconstructor.
- **CLI (`heifer info --json`, #40)**: `heifer info --json` prints one JSON array, one object per file, with the same facts as the text summary: size, codec, tile grid (`columns` and `rows`, omitted for a single image), thumbnails, auxiliary images (including depth metadata and gain-map headroom), camera, regions, IPTC and which metadata blocks are present. A colour profile is named `ICC`.
- **CLI batch conversion (#51)**: quoted `*` and `?` input patterns expand even when the shell does not expand them. With `--to`, a folder converts its HEIC/HEIF and AVIF files without descending into subfolders. Expansion skips dot-prefixed names unless the pattern starts with a dot.

**Fixed**

- **AV1 decoder panic (`heifer-av1-dec`)**: a frame with several tiles and planes narrower than 16 samples panicked in the deblocking filter of horizontal edges. Such files now decode. Update if you decode untrusted AVIF files.
- **AVIF encoder panic (`heifer-av1-enc`)**: the chroma mode search indexed chroma transform sizes in luma units and panicked on 12 MP pictures with more than one tile row.
- **AVIF `Slow` sequences (`heifer-av1-enc`)**: loop restoration units start 8 luma rows up, as decoders expect; before, later frames were predicted from a slightly wrong reference.
- **CLI colour space (#50)**: `--color-space display-p3` output (including `--tone-map` and `--region`) now embeds a Display P3 ICC profile in PNG, JPEG, WebP and other formats that carry one. Before, the pixels were Display P3 but untagged, so viewers showed them as sRGB with duller colours.
- **ICC / colour conversion (`heifer`, #37)**: `decode_srgb*` now converts images whose `nclx` colour primaries are 7 (SMPTE ST 240) like primaries 6 (SMPTE 170M), which share its chromaticities in H.273 Table 2, instead of failing with `Unsupported("colour primaries 7")`.
- **ICC / colour conversion (`heifer`, #39)**: `decode_srgb*` now converts images whose `nclx` transfer characteristics are 7 (SMPTE ST 240) with the ST 240 curve from H.273 Table 3, instead of failing with `Unsupported("transfer characteristics 7")`.
- **ICC / colour conversion (`heifer`, #38)**: `decode_srgb*` now converts images whose `nclx` colour primaries are 4 (BT.470 System M), 8 (generic film) or 22 (EBU Tech 3213-E) using their chromaticities and white points from H.273 Table 2, instead of failing with `Unsupported("colour primaries 4")` (or 8, or 22).

## 1.7.0 — 2026-12-16

**Performance**

- **ICC / colour conversion (`heifer`)**: added a multithreaded Q14 fixed-point + 16K L1 target LUT 8-bit fast path in `icc::convert` and multithreaded the `f32` fallback (`decode_srgb_rgba8` on a 12 MP Display P3 iPhone photo dropped from `~70 ms` to **`18.4 ms`**, cutting the colour conversion overhead from `~55 ms` to `~3.3 ms`).
- **AVIF encoder (`heifer-av1-enc`)**: tightened `Medium` partition/mode/transform-type pruning (`photo.png` `heifer -q 80`: `~190 ms` → `~154 ms`).
- **AVIF decoder (`heifer-av1-dec`)**: deferred frame plane allocation and dropped per-tile `FrameState` metadata before `merge_planes` to reduce multi-tile peak memory.

**Quality**

- **HEIC encoder (`heifer-hevc-enc`)**: added Psy-RD, Psy-RDOQ, and per-CTU VAQ (`cu_qp_delta`), improving BD-rate SSIM vs `x265` (`medium`: `+4.5 %` → `+3.16 %`, `slow`: `+3.4 %` → `+2.17 %`) and `libheif` (`-13.6 %` → `-12.6 %`).
- **AVIF encoder (`heifer-av1-enc`)**: added 4×4 Psy-RD and 8-segment VAQ (`segmentation_enabled`), improving BD-rate SSIM vs `svt-av1 p6` (`-8.9 %` → `-1.5 %`) and `aom s6` (`-21.0 %` → `-16.7 %`).

**API & Packaging**

- **Zero external dependencies in minimal decode-only mode**: removed `thiserror` across all workspace crates and gated `miniz_oxide` / `brotli-decompressor` behind the default-on `unci-compression` feature.
- **Native BGR/BGRA conversions (`heifer`)**: added `Image::to_bgra8`, `Image::to_bgr8`, `Image::<u8>::into_bgra8`, and `Image::<u8>::into_bgr8`.
- **Encode progress hook (`heifer-av1-enc`, #33)**: added `set_progress_hook`, `ProgressHook`, and `Stage` (`#[non_exhaustive]`) for per-superblock progress reporting.
- **`heifer-js/heic-to`** (heifer-js 1.6.0): a drop-in replacement for the `heic-to` npm package (`isHeic`, and `heicTo` to a `Blob` or an `ImageBitmap`). Migrate by changing the import. Colours are converted to sRGB, which `heic-to` does not do, and decoding runs on the calling thread.

## 1.6.2 — 2026-12-15

**API (`heifer-av1-dec`)**

- Removed the leftover `#[doc(hidden)]` attribute on `SamplePlanes` so it appears in rustdoc alongside `NativePicture` and `decode_frame_native`.

## 1.6.1 — 2026-12-14

**API & Packaging (`heifer-av1-dec`)**

- Promoted `NativePicture`, `SamplePlanes`, `decode_frame_native`, `Decoder::decode_native`, `Obu`, `ObuType`, `obus`, `SequenceHeader`, and `ColorConfig` to the documented public API.
- Excluded `tests/streams/**` from the published `crates.io` tarball (`6.1 MB` trimmed).

**Memory & Performance (`heifer-av1-dec`)**

- Stored `FrameState` palette sizes/colors sparsely on demand instead of allocating `34 B` per 4×4 unit across the entire frame whenever `allow_screen_content_tools` is set.
- Replaced per-job `Mutex<Option<T>>` slots in `filter::run` with a single `Mutex<Vec<T>>` queue and ran 1-row deblock seam passes single-threaded (`photo12_ref.avif`: `29.5 ms` → `27.8 ms`).

## 1.6.0 — 2026-12-14

**Performance**

- **AVIF encoder major speedup** (`heifer-av1-enc`, `heifer-av1-dec`):
  - `heifer-medium` `photo.png` encode improved from `327 ms` (`1.5.0`) to **`~180–185 ms`** (**~44 % faster**), and `heifer-fast` from `116 ms` to **`88 ms`** (faster than `avifenc s6` at `108 ms` and `svt-av1 p6` at `131 ms`).
  - Zero-snapshot `BLOCK_8X8` fast path in `choose_partition`, luma-only `snapshot_luma` / `restore_luma` in `encode_block`, truncated `TxBlock.levels`, `u32` 40-bit reciprocal `quantize` (`umull`), `split_first()` DC/AC `reconstruct`, `LOG2_LUT_64` in `fast_log2_u32`, and tighter `Medium` SATD/rectangular RDO pruning.
  - Direct sample-domain `V_PRED` / `H_PRED` fast paths in `heifer-av1-dec::predict::predict_intra` and vectorized `directional::interpolate` (benefiting both AVIF decode and encode).

**CI**

- Fixed idempotent `crates.io` publish check in `.github/workflows/release.yml` (explicit `User-Agent` header and `already exists` fallback) and left one CPU core free for GitHub runner agents in `scripts/fuzz.sh`.

## 1.5.1 — 2026-12-14

**Added**

- **Streaming embedded thumbnail reader & 8-bit sRGB thumbnail APIs** (`heifer`):
  - Added `decode_thumbnail_reader`, `decode_thumbnail_reader_with_options`, and
    `decode_thumbnail_reader_srgb_rgba8` (`R: Read + Seek`, `Need::Thumbnail`) to extract
    embedded `thmb` items without reading primary image bitstreams into memory.
  - Added `decode_thumbnail_srgb_rgba8` for direct 8-bit sRGB thumbnail decoding.

**Performance**

- **AVIF encoder optimizations** (`heifer-av1-enc`):
  - Native 8-bit `Plane<u8>` (`S: Sample`) across `inter`, `filters`, `tile`, and `encoder`.
  - 4-wide `[i32; 4]` SIMD path (`transform_q4_small_8bit`) for `<= 8×8` 8-bit forward transforms.
  - Reused deblock trial buffer and parallelized CDEF selection across superblock rows; hoisted
    `satd` rows and added a contiguous DC-only `reconstruct` path.
  - `photo.png` encode improved from `327 ms` to `278 ms` (`heifer-medium`) and `116 ms` to
    `93 ms` (`heifer-fast`).

## 1.5.0 — 2026-12-14

**Performance**

- **Native 8-bit `Vec<u8>` AVIF decode pipeline** (`heifer-av1-dec`, `heifer`):
  - Parameterized `Plane<S: Sample>`, `predict_intra`, `block_inter`, `film_grain::apply`,
    `FrameState`, `TileDecoder`, and all loop filters (`deblock`, `CDEF`, `LR`) over a sealed
    `Sample` trait (`u8` for 8-bit, `u16` for 10/12-bit).
  - Added `#[doc(hidden)]` `SamplePlanes`, `NativePicture`, `decode_frame_native`, and
    `Decoder::decode_native` while keeping `Picture::planes: Vec<Vec<u16>>` backwards-compatible.
  - Routed 8-bit AVIF frames in `heifer` through `Av1Frame::U8(Frame8)` directly into
    `DecodedFrameView::U8`, halving 8-bit plane memory on 12 MP (`~18 MB` vs `~36 MB`).
- **AVIF decoder hot-path optimizations** (`heifer-av1-dec`, `heifer`):
  - Precomputed deblocking `levels` and `[Strength; 64]` LUT, lazy outer edge loads in
    `filter_edge`, in-place CDEF sliding window (removing the 36 MB `self.planes.clone()`),
    and merged multi-plane loop restoration with reused `LrScratch`.
  - Branchless `SymbolDecoder::adapt`, `#[cold]` `refill_tail`, stack transform buffers for
    `<= 16x16` blocks, skipped unused `FrameState`/`RefFrame` allocations on intra-only frames,
    and 16-bit `full_range` YUV-to-RGBA fast path in `heifer::color`.
  - 12 MP `photo12` decode improved from `50.3 ms` to **`33.3 ms`** in-process 10T (`99 ms` CLI).

## 1.4.0 — 2026-12-13

**Added**

- **`heifer-av1-enc` `.avis` inter-frame quality & compression**:
  - 8-frame hierarchical GOP pyramid with leaf QP offsets, `enable_jnt_comp` distance-weighted
    compound prediction, and global motion vector hints.
  - Tuned inter RDO, weighted compound, and early skip decisions.
- **`heifer-isobmff` & `heifer` `.avis` primary-item aliasing**:
  - Allow primary AV1 items in `.avis` files to alias sequence sample 0 directly, skipping
    duplicate still + thumbnail encodes.
- **`heifer-js/avif`** (heifer-js 1.5.0): AVIF encoding in the browser and Node.js with the call
  of `@jsquash/avif`'s `encode`, in a separate WebAssembly module so that decoding-only users do
  not download it. The heifer-js size note now gives the measured 450 KB gzipped (was 330 KB).
- **`heifer-js/heic2any`** (heifer-js 1.4.0): a drop-in replacement for the `heic2any` npm package (same call,
  options, `Blob` result and error codes) backed by heifer. Migrate by changing the import.
  GIF output is not supported, and `multiple: true` returns the primary image only.

## 1.3.0 — 2026-12-08

**Added**

- **AV1 `.avis` inter-frame encoder compression** (`heifer-av1-enc`, #28):
  - Inter-frame CDF inheritance (`primary_ref_frame = 0`, end-of-frame `Cdfs` stored on
    `RefBuffer`, `disable_frame_end_update_cdf = still_picture`).
  - `skip_mode` bi-predictive frame derivation, syntax emission, and RDO candidate evaluation.
  - Inter-frame transform splitting (`tx_mode_select` / `write_var_tx_size`), matching intra/inter
    neighbor `tx_size` context and sub-8×8 inter chroma motion compensation.
- **Automated AVIF & `.avis` benchmarks** (`benchmarks/run.py`, `docs/BENCHMARKS.md`, #29):
  - Added `--avif-only` and integrated AVIF / `.avis` encode & decode suite comparing `heifer`
    against `avifenc`/`avifdec` (libavif/libaom), `dav1d`, `SvtAv1EncApp`, and `ravif`/`rav1e`.
- **Wide-gamut colour & HDR encoding** (#30):
  - Support for H.273 `YDzDx`, `ICtCp`, `IPT-C2`, and `YCgCo-Re`/`YCgCo-Ro` colour matrices.
  - Rec. 2020, Adobe RGB, and B2A custom output ICC profiles, plus direct 10/12-bit PQ/HLG and
    explicit `nclx` encoding in HEIC and AVIF.
- **Streaming `Read + Seek` sequence & HDR readers, and lossless transform remux** (#26, #27):
  - `decode_hdr_with_control`, `decode_hdr_region`, ISO 21496-1 gain map region/control support,
    and streaming `Read + Seek` sequence/HDR decoders.
  - Lossless `irot`/`imir`/`clap` transform editing and streaming remuxing in `heifer-isobmff` and
    `heifer`.
- **`unci` & ISOBMFF completeness** (#31):
  - `cmpC` compression (deflate/brotli), float/signed/little-endian samples, `block_size`, `iovl`
    overlay writer, `infe` v0/v1, open-GOP RASL seek (`decode_or_skip`), and single-frame AV1
    helpers.
- **CLI & `heifer-js` updates** (#24):
  - Exposed `--region`, `remux`, `--strip-*`, `--color-space`, `--tone-map`, and `--frame` in
    `heifer-cli`.

**Performance**

- **HEVC decoder (`heifer-hevc-dec`)**: 64-bit SWAR RBSP unescaping and Annex-B start-code scan,
  hoisted `row_iq` and single-slice deblock lookup, inverted `butterfly_x4` loop with DC/zero IDCT
  fast paths, and hoisted residual coding bounds checks.

## 1.2.0 — 2026-12-07

**Added**

- **ROI / region decoding** (`Region`, `decode_region*`, `decode_reader_region*`):
  - Decodes only grid tiles intersecting `(x, y, width, height)` in post-`clap`/`irot`/`imir` display
    coordinates (including 48–200 MP grids where the full image exceeds `Options::max_pixels`),
    with non-grid / alpha fallback.
  - `decode_reader_region*` uses a two-step `Read + Seek` plan (`Need::Info` then `Need::Region`)
    to seek and read only the intersecting `mdat` tile extents over disk or streaming readers.
  - Fixes 4:2:0 / 4:2:2 bilinear chroma boundary upsampling on cropped grid tiles to match full
    decode + crop bit-for-bit across all `D4` orientations and `clap`.
- **Cancellation & progress control** (`DecodeControl`, `DecodeProgress`, `Error::Cancelled`):
  - Lightweight zero-dependency `Send + Sync + UnwindSafe + RefUnwindSafe` handle wired into full
    decode, preview (`decode_preview_rgba8_with_control`), ROI decode, `Read + Seek` readers, and
    `.heics` / `.avis` sequence iterators (`decode_sequence_with_control`,
    `decode_sequence_frame_with_control`).
- **Configurable HDR tone mapping & Display P3 output**:
  - Selectable `ToneMapCurve` (`SoftShoulder`, `Reinhard`, `Aces`, `Hable`) on
    `HdrImage::tone_map_with`, `to_srgb_rgba8_with`, and `to_srgb_with`.
  - Display P3 output on `HdrImage` (`to_display_p3_rgba8*`, `to_display_p3*`) and at crate root
    (`decode_display_p3`, `decode_display_p3_with_options`, `decode_display_p3_rgba8`) using
    exact D65 matrices (`SRGB_TO_DISPLAY_P3` / `XYZ_TO_DISPLAY_P3`).
- **Lossless ISOBMFF metadata remuxing** (`heifer_isobmff::remux`, `MetadataPatch`,
  `MetadataAction`, `remux_metadata`, `remux_item_metadata`, `strip_exif_gps`):
  - Edits or strips EXIF, GPS (`0x8825`), XMP, and IPTC in `.heic`, `.avif`, `.heics`, and `.avis`
    without re-encoding pixel bitstreams, adjusting `iloc` and `moov` (`stco`/`co64`) offsets and
    scrubbing unshared removed bytes in `mdat`/`idat`.
- **WASM / `heifer-js` v1.2.0** (#25):
  - Exposes `readInfo`, `decodePreview`, `decodeRegion`, `decodeDisplayP3`, `readMetadata`,
    `stripGps`, and `remuxMetadata` with TypeScript definitions and Node tests.

## 1.1.0 — 2026-12-06

**Added**

- AVIF and AV1 encoding behind the `avif-encoder` feature (`EncodeOptions::with_codec(EncodeCodec::Av1)`,
  `HeifEncoder` in the `image` integration, and `.avif`/`.avis` output in `heifer-cli` with
  `--format 420|422|444|lossless`, `--lossless`, `--speed`, and `--keyframe-interval`):
  - 8-, 10-, and 12-bit depth across monochrome, YCbCr 4:2:0, 4:2:2, 4:4:4, and lossless GBR
    (`base_q_idx = 0`, WHT 4×4), with optional alpha planes and HDR ISO 21496-1 `tmap` gain maps.
  - Full RDO compression: adaptive partitions from 64×64 down to 4×4 (including rectangular/AB/4-way),
    directional/non-directional intra modes, CfL, angle deltas, filter intra, intra edge filtering,
    `tx_mode_select` across DCT/ADST/FLIPADST/IDTX/sub-blocks, deblocking, CDEF, Wiener/SGR loop
    restoration, fast integer butterfly transforms, and parallel multi-tile encoding.
  - Animated `.avis` sequences via `SequenceEncoder::encode_frame` and `encode_gop`: multi-reference
    P-frames, 8-slot DPB, 7-bit `order_hint`, hierarchical B-frame mini-GOP pyramids (`show_frame = false`
    + `show_existing_frame` OBUs), compound average prediction (`COMPOUND_AVERAGE`), and parallel
    leaf B-frame / color+alpha encoding (`dav1d` and `avifdec` verified).
- New crate `heifer-av1-enc`: pure-Rust AV1 still and sequence encoder (`#![forbid(unsafe_code)]`,
  zero C dependencies, `wasm32-unknown-unknown` ready) reconstructing identically to `heifer-av1-dec`
  and `dav1d`.
- `heifer-av1-dec`: full inter-frame sequence decoding (`Decoder` + incremental `FrameParser` for
  `.avis`) and AV1 §7.16 horizontal super-resolution (`superres`).
- Colour management (#21): CMYK (`A2B1`/`A2B0` 4D CLUT `lut8`/`lut16`/`mAB`) and Lab ICC input
  profile conversion to sRGB, plus `unci` CMYK component support (`cmpd` types 13–16).
- Advanced HDR (#23): `ContentLightLevel` (`clli`) and `MasteringDisplayColourVolume` (`mdcv`)
  ISOBMFF box parsing and writing (`heifer-isobmff`, `Metadata` fields & builders, `encode_with_metadata`),
  peak-nits-aware tone-mapping in `decode_srgb*`, and `HdrImage::tone_map`, `to_srgb_rgba8`, and
  `to_srgb`.
- HEVC extended precision (#23): `extended_precision_processing_flag` (64-bit inverse transforms and
  extended dynamic range) and 14–16-bit inter weighted prediction in `heifer-hevc-dec`.
- `heifer-isobmff`: `HeifWriter::add_av1_image`, `add_av1_alpha`, `add_content_light_level`,
  `add_mastering_display_colour_volume`, `SequenceTrack::new_av1`/`add_av1_sample`, `Av1ImageSpec`,
  `Av1Config::new`/`to_bytes`, `AVIF_ALPHA_URN`, and `avif`/`avis`/`msf1`/`miaf` brands.

**Performance**

- HEIC photos of 5 to 48 megapixels take 14 to 20% less time to decode on one thread: CABAC bins
  take fewer dependent steps, bypass bins are read together, and scaling factors are computed once
  per picture.
- AVIF images, and HEIC images without tiles, are converted to RGB on all threads: AVIF images take
  10 to 24% less time to decode to RGB on 10 cores.

## 1.0.0 — 2026-12-05

First stable release: the public API now follows semver, and later 1.x versions only add to it. These are the last breaking changes, so that later versions can add fields without breaking anyone.

**Breaking**

- `Image` and `HdrImage` are `#[non_exhaustive]`: build them with `Image::new` and `HdrImage::new`
  instead of a struct literal. Their fields stay public.
- Only `u8` and `u16` implement `Sample`.
- `HeifSequenceDecoder::from_bytes` takes `&[u8]`, like `HeifDecoder::from_bytes`. The new
  `from_vec` takes a `Vec<u8>` without copying it.
- `heifer-isobmff`: the types read from a file, `HevcConfig`, `ImageSpec` and the region types are
  `#[non_exhaustive]`. `HevcConfig::new` and `RegionItem::new` build them.
- `heifer-hevc-dec`, `heifer-hevc-enc`: `DecodeOptions`, `EncoderConfig`, `CodingOptions`,
  `EncodedPicture` and `EncodedSequenceFrame` are `#[non_exhaustive]`. `EncoderConfig` has `with_*`
  methods, and `CodingOptions` has `new`.
- `heifer-av1-dec`: `Picture` is `#[non_exhaustive]`, and the bitstream modules are hidden from the
  documentation: they are internal.

**Fixed**

- A malformed file declaring an image about 4 billion pixels wide and high no longer panics in
  builds with overflow checks, such as debug builds.
- The heifer crates require the exact same version of each other: an internal change in one can no
  longer break the build of an older `heifer`.

## 0.13.0 — 2026-12-04

Fixes for 29 defects, most of them found by a review of the whole code, and AVIF decoding about
1.8 times faster. Upgrading is recommended to anyone decoding untrusted files.

**Breaking**

- HEIC decoding is a feature, `heic`, on by default. With `default-features = false`, add
  `features = ["heic"]` to keep decoding HEIC files: without it, they are `Error::Unsupported`.
  A build with only `avif` contains no HEVC code.

**Security**

- Crafted files no longer panic: a grid wider than its tiles with several threads, and
  uncompressed YCbCr of less than 8 bits (debug builds). Encoding with an EXIF block cut inside
  its orientation no longer panics either.
- Crafted files no longer take hours or unbounded memory, through: alpha planes, gain maps and
  tiles larger than declared, large tiles or sequence frames repeated many times, AV1 images with
  many large frames, edit lists, chunk tables, and thousands of items read by a reader.
- `decode_all` limits the images together, to about 3 × `max_pixels`: raise
  `Options::max_pixels` for very large collections, or decode their images one by one.
- `HeifSequenceDecoder::set_limits` also holds when the track header has no size.

**Fixed**

- Colours: YCgCo, GBR in limited range, 4:1:1 chroma, and matrices derived from the primaries.
  ICtCp and other matrices heifer lacks are an error instead of wrong colours.
- ISO 21496-1 gain maps: BT.2020 primaries, colours declared by the tiles of the base image, and
  unusable metadata, which now gives the Apple gain map or the base image. `read_gain_map` returns
  the linear gains it documents (without the offsets, which they cannot express).
- An opaque image drawn on a transparent canvas, as in overlays, is visible.
- `decode_reader` and `read_metadata_reader` read metadata built from other items, and the gain map
  XMP attached to a tile.
- Empty XMP and IPTC are read back empty, and files of more than 65,535 items are valid.
- Depth map metadata with emulation prevention bytes is read correctly.
- Uncompressed images with luma only are decoded.
- `read_info` fails when the alpha plane of the image is malformed, as decoding does.
- AV1 images with an intra block copy from outside its tile, which the standard forbids, are an
  error.
- `check_file_type` reports `avif` as unsupported without the `avif` feature.

## 0.12.0 — 2026-12-04

The public API is tidied before 1.0: most code that decodes, or encodes with the default format, needs
no change.

**Breaking**

- The chroma format is an encoding option: `EncodeOptions::format` and
  `EncodeOptions::with_format`. The `encode*_with_format` and `encode_with_metadata_and_format`
  functions and `HeifEncoder::with_format` are removed, and `encode_to_size` no longer takes a
  format: `encode_rgb8_with_format(w, h, rgb, format, &options)` becomes
  `encode_rgb8(w, h, rgb, &options.with_format(format))`.
- `encode_hdr` and `encode_hdr_with_metadata` follow `EncodeOptions::format`; they always wrote 4:2:0.
- `decode_item` takes `&Options` instead of a recursion depth.
- Items have one path: `heifer::Metadata`, no longer also `heifer::metadata::Metadata`. Only
  `heifer::image_crate` stays a public module. `APPLE_MAX_HEADROOM` moves to the crate root.
- The `color` module, which exposes the HEVC decoder's frames, is hidden from the documentation and
  not covered by SemVer.
- `heifer_isobmff`'s `Property` and `ColorInfo` are `#[non_exhaustive]`.

**Fixed**

- Encoding an `Image` whose `bit_depth` is not from 1 to 16 is an error: 0 panicked, and larger
  values were accepted.
- `Image::to_rgba8` and `Image::to_rgb8` no longer panic on samples too large for `bit_depth`: they
  give 255.

## 0.11.0 — 2026-12-03

HDR PQ/HLG tone mapping to sRGB, IPTC writing, grey ICC profiles and a tighter memory bound on
derived images.

**Breaking**

- Removed the `heifer::heifer_hevc_dec`, `heifer::heifer_hevc_enc`, and `heifer::heifer_isobmff`
  sub-crate module re-exports from `heifer`'s crate root so internal codec and box-parser changes do
  not break `heifer` SemVer; `HeifFile`, `ItemId`, `FourCC`, `Geometry`, `RegionItem`,
  `UserDescription`, `ALPHA_URN`, and `DEPTH_URN` remain re-exported at the crate root.
- `GainMap`, `heifer_isobmff::Error`, `heifer_hevc_dec::Error`, and `heifer_hevc_enc::Error` are
  now `#[non_exhaustive]` so future fields and error variants can be added without a breaking
  release.

**New**

- IPTC writing: `Metadata::iptc` and `Metadata::with_iptc`. `encode_with_metadata` and its
  variants store the block as an `iptc` item, and `HeifWriter::add_iptc` adds one directly.
  `read_metadata` fills the field from the `iptc` item, so re-encoding a photo keeps its IPTC;
  IPTC stored inside the EXIF data stays there and is not copied a second time.
- HDR to SDR: `decode_srgb`, `decode_srgb_rgba8`, `decode_reader_srgb_rgba8`,
  `decode_all_srgb_rgba8` and sRGB previews tone-map PQ and HLG images. Values up to half the
  BT.2408 reference white are only converted; brighter ones roll off smoothly so that the
  image's brightest code reaches SDR white, scaled on the largest channel to keep hues. The
  8-bit variants tone-map at the coded depth, so 10-bit PQ does not band (previews, already
  downscaled at 8 bits, do not).
- Grey ICC profiles, as monochrome photos carry: the `kTRC` curve converts them to sRGB, where
  they stay neutral, instead of an `Error::Unsupported`.
- `Options::max_memory_bytes` / `Options::with_max_memory_bytes`: conservative byte budget for
  output and derived-image (`grid`/`iovl`) pixel buffers (12 bytes/pixel for 8-bit entry points,
  24 bytes/pixel for 16-bit entry points), combined via `min` with `max_pixels`.
- `decode_thumbnail_with_options`: decodes embedded `thmb` thumbnails under caller [`Options`]
  limits (`max_pixels`, `max_memory_bytes`, `max_threads`).
- Browser WebAssembly quick-start guide in `docs/WASM.md`.

**Fixed**

- Embedding an ICC profile (such as Display P3) during HEIC encoding now sets HEVC SPS VUI
  `colour_primaries` and `transfer_characteristics` to unspecified (`2`, `2`) instead of
  BT.709/sRGB (`1`, `13`), preventing conflicting colour metadata while keeping the YCbCr/GBR
  matrix intact.
- Overlays (`iovl`) hold their canvas and all their layers in memory at once: together they now
  stay within three 8-bit images of `Options::max_pixels`, 16-bit samples counting double. Other
  derived images may decode three times `max_pixels` instead of four.

**Changed**

- `decode_srgb*` no longer return `Error::Unsupported` for PQ and HLG transfers: use
  `decode_hdr` to keep the full range. With `Options::fallback_to_coded_color`, they used to
  return the coded PQ/HLG samples; they now return the tone-mapped image.
- CI now checks decode-only builds (`--no-default-features`, `--no-default-features
  --features image`) on MSRV Rust 1.88 and runs `cargo-semver-checks` across the published
  library crates.
- `docs/BENCHMARKS.md` refreshed for `0.10.2` with SSIM and bpp measurements against `x265` and
  `libheif`.

## 0.10.2 — 2026-12-01

Hardening against crafted files that asked for far more memory or time than their size, and
Rust 1.88 as the stated minimum.

**Security**

- Duplicate item IDs no longer copy an item's location once per `infe` box. A large `iloc`
  entry named by thousands of `infe` boxes needed gigabytes; the first declaration now wins, and
  items are looked up by ID instead of by a linear search.
- Reading from a file or reader (`decode_reader*`, `read_info_reader`, `image::open`) loads item
  extents up to twice the file size in total, like `HeifFile::item_data`. Overlapping extents
  used to read the file once per extent.
- Derived images (grid, overlay, `iden`) that repeat their inputs are refused when one walk
  would visit more than 131,072 items or decode more than four times `max_pixels`. `read_info`
  and `decode` could take billions of steps on a file of a few hundred kilobytes.
- Grid tiles whose positions exceed 2^32 samples are refused instead of panicking.
- AV1: a new sequence header empties the reference slots, so an inter frame cannot predict from
  pictures with another subsampling (an out-of-bounds read). Tiles decoded in parallel no longer
  each allocate loop restoration units for the whole frame (about 32 GB for a 16384×16384 frame
  in 4096 tiles). An AVIF item may hold at most 32 frames.
- `heifer_av1_dec::Decoder` refuses frames over 2^28 pixels by default
  (`Decoder::with_max_pixels`, `DEFAULT_MAX_PIXELS`); `decode_frame` uses the default. heifer
  passes `Options::max_pixels`.
- HEVC: more than 16 pictures in the decoded picture buffer, and slice segments that overlap or
  leave a gap, are errors. Copies of one slice used to decode the whole picture once each.
  Arithmetic on POCs, `cu_qp_delta_abs` and persistent Rice statistics no longer overflows on
  forged streams.
- Image sequences hold at most four times `max_pixels` of frames waiting for display, and 4096
  frames. Edit lists repeated over many samples no longer take quadratic time.
- Uncompressed (`unci`) images check the data length before allocating their planes.
- `image_crate::HeifSequenceDecoder::set_limits` applies `image::Limits` to sequences.
- CLI: outputs are written to a `.partial` file and renamed, so a failed write keeps the
  existing file and a symbolic link is replaced rather than written through. Two inputs that map
  to the same output in one run are refused instead of overwriting each other.

**Changed**

- `rust-version` is 1.88: the code already used let chains, so 1.85 did not build.
- Release binaries (`dist` profile) use fat LTO and one codegen unit: 2-3% faster decoding.

**Performance**

- AV1 CDEF filters in 16-bit lanes and the 4-column inverse DCT stores 32-bit lanes: about 2%
  faster single-threaded AVIF decoding. The 238 items of the av1-avif test set still match dav1d.

## 0.10.1 — 2026-12-01

Faster AVIF decoding with parallel tiles and loop filters, and in-place sRGB conversion.

**Performance**

- `decode_srgb*` converts images with ICC or `nclx` colour to sRGB in place, halving their peak
  memory. The output pixels are unchanged.
- Faster AVIF decoding. The AV1 symbol decoder reads a 64-bit window, the loop filters run on
  several threads in bands of 64 rows, and frames with several tiles decode their tiles in
  parallel. On a 10-core Mac, a 1204×800 photo decodes in 20 ms instead of 28, and a 4K photo in
  8 tiles about 2.3 times faster than with its tiles decoded one after the other. The pictures
  are the same on any number of threads, and match dav1d on 536 AV1 items.
  `Options::with_max_threads` now applies to AVIF, and `heifer_av1_dec::Decoder::with_threads`
  sets the threads of the AV1 decoder.

## 0.10.0 — 2026-11-29

AV1 film grain synthesis, AV1 quantizer matrices, `.avis` sequence support in the `image` crate,
half-memory `u32` preview accumulators, and `V4` / parallel AV1 decoding speedups.

**New**

- AV1 film grain: AVIF images that carry film grain parameters are decoded with their grain, as
  dav1d and libaom show them (the synthesis of §7.18.3 of the AV1 specification), instead of
  without it. Every sample matches dav1d on the 238 AV1 items of the av1-avif test set and on 120
  files made with all sixteen of aomenc's grain test vectors and with grain tables for the AR lags
  they do not use, at 8, 10 and 12 bits in 4:0:0, 4:2:0, 4:2:2 and 4:4:4. `heifer-av1-dec` applies
  it to the pictures `Decoder::decode` and `decode_frame` return; reference frames keep the
  picture without grain, as the specification requires.
- AV1 quantizer matrices (§7.12.3): AVIF images encoded with them, which recent libaom and
  avifenc versions do by default, are decoded instead of rejected as unsupported. They match
  dav1d on 96 film grain files encoded with avifenc's default matrices, and aomdec on 11 new
  streams covering different levels per plane, identity transforms, lossless blocks, 4:0:0,
  4:4:4, 10 bits and inter frames.
- The `image` crate integration also opens AVIF image sequences (`.avis`, `avis` brand), which
  decode to their primary image.

**Performance**

- `decode_preview_rgba8` and `decode_reader_preview_rgba8` sum their samples in `u32` instead of
  `u64`, halving the preview accumulator from 40 to 20 bytes per output pixel (125 MB instead of
  250 MB for a 12 MP photo fitted to 2880×2160). Previews where one output pixel can average more
  than 16,843,009 source pixels, which would overflow `u32`, keep `u64` sums. The output pixels
  are unchanged.

## 0.9.1 — 2026-11-29

Pure-Rust AVIF (`av01`) decoding via the newly published `heifer-av1-dec` crate (verified against
`dav1d` on all 180 files of the `av1-avif` test set), plus fuzz-hardening and 1-thread AV1 speedups.

**New APIs**

- AVIF files are described without decoding: `read_info` and `read_info_reader` give the size
  (after `clap`, `irot` and `imir`), bit depth and alpha of `av01` items and grids of them, and
  the new `FileKind::Avif` (`"avif"`, `"image/avif"`). Checked on all 172 files of the
  AOMediaCodec/av1-avif test set.
- AVIF files decode: `decode`, `decode_rgba8` and the other decode functions use the new AV1
  decoder for `av01` items, with the YCbCr matrix and range of `colr` (or of the sequence
  header), at 8, 10 and 12 bits in 4:0:0, 4:2:0, 4:2:2 and 4:4:4, grids, AV1 alpha planes, ICC
  profiles and the `clap`, `irot` and `imir` transforms. `check_file_type` reports the `avif`
  brand as supported, and the new `Error::Av1` reports corrupt AV1 data. Layered items (several
  frames, spatial layers) decode to their last shown frame, the highest layer, as dav1d does.
  All 180 files of the av1-avif test set decode to exactly dav1d's pictures put through the same
  conversion (an opt-in test, `HEIFER_DAV1D`).
- `heifer-isobmff`: new `Av1Config` (the `av1C` box) and `HeifFile::av1_config`.
- New `heifer-av1-dec` crate, a safe-Rust AV1 decoder for AVIF:
  it splits AV1 bitstreams into OBUs and parses sequence headers (profile, maximum size, bit
  depth, colour configuration, enabled tools). Checked against the `av1C` box and image size of
  all 238 AV1 items in the AOMediaCodec/av1-avif test set, and fuzzed by a new `av1` target.
  It also reads intra frame headers (frame size, superres, tiles, quantizer, segmentation,
  deblocking, CDEF, loop restoration, film grain) and cuts tile groups into tiles: the 212
  single-layer items of the test set parse to their `ispe` size, and multi-layer items stop at
  their first inter frame. The symbol decoder and its CDF adaptation are in place, with the 96
  default CDF tables generated from the specification source (`scripts/gen-av1-tables.py`, which
  also generates the other lookup tables). `decode_frame` now decodes intra frames: every intra
  prediction mode (directional with edge filtering, smooth, Paeth, filter intra, chroma from
  luma, palette), intra block copy (with its motion vector prediction and inter transform sizes
  and types), all partitions, coefficients, quantizer and segmentation deltas, and the DCT, ADST, identity and Walsh-Hadamard inverse transforms, at 8, 10
  and 12 bits in 4:0:0, 4:2:0, 4:2:2 and 4:4:4, followed by the loop filters: deblocking (with
  loop filter deltas and sharpness), CDEF, and loop restoration (Wiener and self-guided). Film
  grain is not applied. 45 small aomenc streams (`scripts/make-av1-streams.sh`), with and without
  each filter and with intra block copy, match aomdec sample for sample. The new `Decoder` decodes
  the frames of a stream in order with the eight reference slots: inter frames (motion vector
  prediction with spatial and temporal candidates, motion field projection, single and compound
  references, the 8-tap, smooth, sharp and bilinear interpolation filters, scaled references,
  global and local warped motion, OBMC, wedge, difference-weighted and distance-weighted compound,
  inter-intra prediction and skip mode), hidden frames and `show_existing_frame`. 8 more aomenc
  streams of 8 inter frames match aomdec on every shown frame, and all 238 items of the av1-avif
  test set match dav1d.

**Performance & Fixes**

- `heifer-av1-dec`: LUT + unrolled stencil in SGR `box_filter`, stack `dequant` and reusable
  `residual` buffer in `inverse_2d_into`, skipped `quant` zeroing on `txb_skip`, and inlined
  `SymbolDecoder::read_symbol` / specialized `read_bool`.
- `hdr` / `iso21496`: reject zero-dimension base or gain-map images cleanly instead of panicking
  (found by the `gain_map` fuzz target).
- `av1` / `info`: parse `SequenceHeader` from `av1C` in `av01_info` (and keep `av01_info`
  available without the `avif` feature) and reject AV1 bitstreams whose decoded dimensions or bit
  depth disagree with the container header (found by the `info` fuzz target).
- Pictures with an odd width or height in 4:2:0 or 4:2:2 had their chroma read at the wrong
  scale, which garbled the colours. HEVC photos are not affected: their coded size is even.

## 0.9.0 — 2026-11-27

Bounded-memory tile-by-tile preview decoding (`decode_preview_rgba8` / `decode_reader_preview_rgba8`),
reader sRGB decoding with graceful ICC fallback (`decode_reader_srgb_rgba8`, `Options::fallback_to_coded_color`),
ISO 21496-1 `tmap` gain-map extraction in `read_gain_map`, still-image `EncodeSpeed::Fast` (~2.2× faster
end-to-end / ~3× faster pure HEIC encoding on 12 MP), and safe-Rust encoder/decoder hot-loop speedups.

**New APIs**

- Added bounded-memory preview decoding (`PreviewOptions`, `decode_preview_rgba8`,
  `decode_reader_preview_rgba8`) that decodes grid tiles directly into a downscaled RGBA buffer
  without allocating the full-resolution image (ideal for 48–200 MP photos, galleries, and WASM).
- Added `decode_reader_srgb_rgba8` and `Options::with_fallback_to_coded_color(bool)` so callers
  can decode from a `Read + Seek` stream to sRGB and gracefully fall back to coded color when an
  unsupported ICC profile is present.
- Extended `read_gain_map` and `read_gain_map_with_options` to extract ISO 21496-1 (`tmap`) gain
  maps in addition to Apple (`urn:com:apple:photo:2020:aux:hdrgainmap`) gain maps, and re-exported
  `APPLE_GAIN_MAP`, `decode_hdr_with_options`, and `read_gain_map_with_options` at the crate root.

**Performance (100% safe Rust)**

- `heifer-hevc-enc`: wired up `SpeedPreset::Fast` / `Slow` for still-image intra encoding (12 MP
  `photo12.png` CLI encode drops from `806 ms` → `371 ms` at q=75 and `1019 ms` → `456 ms` at q=85
  with `EncodeSpeed::Fast`, ~4.7–4.9% larger files; `Medium` remains bit-exact).
- `heifer-hevc-enc`: optimized `rdoq`, `hide_signs`, even/odd butterfly `forward_transform`,
  `residual_coding`, `quantize`, `reconstruct`, and `block_sse` (`-8%` to `-10%` faster `Medium`
  encoding with byte-for-byte identical output: 12 MP q=82 `903 ms` → `823 ms` on 10 threads).
- `heifer-hevc-dec`: tightened `residual_coding` hot loops, avoided redundant prediction buffer
  copies in `transform_block_impl`, and eliminated unnecessary stack zeroing in `predict_with`
  (`-1%` to `-2.2%` faster 1-thread decoding).

**Fixes**

- A forged HEVC stream could make the decoder panic (index out of bounds) instead of returning an
  error: a dependent slice segment naming another PPS had its address checked against that PPS's
  picture size, then used the previous segment's smaller picture. Slice segments of one picture
  must now use the same parameter sets, for still images as for sequences. Found by the `hevc`
  fuzz target.

## 0.8.0 — 2026-11-27

Header-only image probing (`read_info`), lazy limit-enforcing `image` crate decoding, pre-1.0
`#[non_exhaustive]` API hardening, fused grid transforms and loop-filter speedups (200 MP multi-core
`185 ms`, down from `401 ms` in `0.7.3`), full Nokia HEIF conformance fixes (edit lists, predicted
items, zero-length NALs), and fuzzing hardening.

**Breaking / Pre-1.0 API Hardening**

- Marked `Error`, `ReadError`, `Options`, `EncodeOptions`, `Metadata`, and `DepthRepresentation` as
  `#[non_exhaustive]` and added `new()` / `with_*` builders for forward compatibility.

**New APIs**

- Added header-only `read_info`, `item_info`, and `read_info_reader` (`FileKind`, `ImageInfo`) to
  query post-transform dimensions, bit depth, alpha presence, and container kind without decoding
  pixel payloads, plus `decode_reader_rgba8`.
- Made `HeifDecoder` and seekable `HookDecoder` (`image` crate integration) lazy: metadata and
  dimensions are parsed from container headers on construction, `image::Limits` are enforced before
  decoding pixels, and 8-bit images take the direct `decode_rgba8` fast path.

**Performance (100% safe Rust)**

- `heifer`: fused `clap` + `irot` + `imir` transforms directly into grid tile placement
  (`GridTransform`, `decode_grid_with_transform`), avoiding full-image post-transform copies and
  skipping out-of-crop tiles.
- `heifer-hevc-dec`: sped up `deblock` / `SAO` loops (zero-offset CTB skip, 32-entry `band_lut`,
  row-wise 8-bit `PlaneSample::sao_eo_row`) and added a single-tile intra reference fast path
  (`try_fast` in `reference_samples_into`).
- Measured results (Apple M5): 200 MP Galaxy `185 ms` multi-core (`2.17×` faster than `0.7.3`) /
  `885 ms` 1-thread; 48 MP `106 ms` / `622 ms`; 12 MP Apple photo `83 ms` `heifer8` 1-thread
  (`1.30×` faster than `heic-rs` at `108 ms`) / `14 ms` on 10 cores; 13-file suite `582 ms`
  1-thread / `127 ms` on 10 cores; 5 MP Xiaomi `13 ms` / `64 ms`.

**Fixes & Fuzzing** (including Nokia HEIF conformance files)

- Predictively coded image items (`pred` references, `mif2` brand, Nokia C044) are decoded: the
  items they reference first, then the image, as one HEVC sequence. Decoding from a reader now
  also loads those reference items.
- Image sequence samples with a composition offset of -2^31 are decoded as references but no
  longer shown (Nokia C041: 8 frames and 0.8 s instead of 9 frames and 2,147,484 s).
- Image sequence edit lists (`edts`/`elst`) are applied: frames an edit skips are not shown,
  frames it selects again are shown again (Nokia C029: 13 frames and 1.3 s instead of 8), and a
  media rate of 0 holds one picture. Leading empty edits become
  `SequenceInfo::start_delay` (Nokia C030) and a later one keeps the previous frame on screen.
  With the repeat flag, the frames play again until the track's duration is over (C036, C037);
  an indefinite duration sets `SequenceInfo::repeats_forever` (C038). New `Track::edits`,
  `repeat_edits`, `presented_duration`, `presentation`, `start_delay` and `repeats_forever` in
  `heifer-isobmff`.
- Zero-length NAL units in item and sample data, and empty `hvcC` entries, are skipped (Nokia
  C034, #12, by @argentist).
- `heifer`: fall back to sequential sequence decoding in `closed_gops` when a container flags a
  non-random-access sample as sync (fixes parallel vs sequential divergence found by fuzzing).
- `heifer-isobmff`: bounded cumulative sample counts across all tracks in `parse_tracks`
  (`MAX_SAMPLES = 1 << 18`) and eliminated redundant `vec![uniform; sample_count]` allocations for
  uniform `stsz` (fixes 214 MB OOM on a 5.6 KB input found by 8-hour overnight fuzzing).
- `heifer-hevc-dec`: skip `view_reuse` test cleanly when optional local fixtures and conformance
  streams are absent, so `cargo test --workspace` passes on a fresh clone.
- Added differential fuzz targets `info` and `image_decoder` plus regression inputs under
  `fuzz/regressions/{parallel,container}`.

## 0.7.3 — 2026-11-26

Per-thread buffer reuse across grid tiles, direct 8-bit `Frame8` planes with zero-copy
`CropWindow` decoding, WebAssembly `.heics` sequence demo support, and improved crates.io/docs.rs
documentation.

**Performance & Memory (100% safe Rust)**

- Per-thread buffer reuse across plain grid tiles:
  - `heifer-isobmff`: added `HeifFile::hevc_bitstream_into` and `hevc_annex_b_into` helpers.
  - `heifer-hevc-dec`: added `DecodeWorkspace`, `ReconstructorBuffers`, `PictureBuffers`,
    `FilterInfo::reset`, reused SAO scratch buffers, and `decode_picture_into`.
  - `heifer`: added `ColorScratch` and per-worker `GridWorkspace`.
- Direct 8-bit (`u8` planes) and zero-copy conformance crop path:
  - `heifer-hevc-dec`: added `Frame8`, `CropWindow`, `DecodedFrameView`,
    `decode_picture_view_into`, `deblock_8`/`sao_8`, and `PictureHash::compute_like_8`, eliminating
    `Frame::cropped_into` copies and halving 8-bit plane and SAO memory bandwidth.
  - `heifer`: added zero-allocation strided tile output (`frame_view_to_rgba_strided_with_scratch`)
    when `threads <= 1` on plain grids (`decode_grid`) and preallocated tile segment vectors on
    multi-core grids.
- Measured results (Apple M5): 200 MP Galaxy (`768` tiles) multi-core `534.1 ms` (down from
  `1013 ms` in `0.7.1`) and 1-thread `1080.1 ms` best; 48 MP 1-thread `638.9 ms`; 5 MP Xiaomi
  `68.5 ms`; 12 MP iPhone `109.4 ms` best / `110.1 ms` median vs `129.8 ms` for `heic-rs`
  (`ratio 0.848`).

**WebAssembly & Sequences**

- `heifer`: avoided spawning worker threads in `encode_sequence` when `max_threads <= 1`, fixing
  sequence encoding on single-thread WebAssembly builds.
- Browser demo: added `.heics` image sequence playback, GIF/APNG/PNG-ZIP export, and
  GIF/APNG-to-`.heics` conversion.

**CI, Docs & Packaging**

- Disabled the Homebrew formula target in `dist-workspace.toml` and `.github/workflows/release.yml`
  (no `HOMEBREW_TAP_TOKEN` secret configured) so tagged Release CI can complete cleanly alongside
  crates.io Trusted Publishing.
- Updated package `Cargo.toml` descriptions/keywords, `docs.rs` crate-level docs, and `README.md`
  with a `heifer` vs `libheif-rs` / `heic-rs` / `heic` comparison, inline `Migrating from libheif-rs`
  guide, and copy-paste 5-line `image` crate hook snippet.
- Validated with a 6-target nightly `cargo-fuzz` campaign across all targets (`0` crashes, `0`
  timeouts, `0` OOMs).

## 0.7.2 — 2026-11-26

Second pass of 100% safe-Rust single-thread decoding and colour-conversion optimizations (now
~1.20× faster than `heic-rs` on 12 MP iPhone photos and ~1.18× faster across the 13-file benchmark
suite), validated bit-exact across all 114 conformance bitstreams (7,115 pictures).

**Performance**

- `heifer-hevc-dec`:
  - `cabac`: added packed `u8` context state decoding (`decode_packed`), capped bypass Exp-Golomb
    decoding (`decode_bypass_unary_capped`), inline bypass bit refill fallback, and EOF bounds guard
    in `fetch_u32`.
  - `syntax`: replaced `[bool; 64]` coded-subblock grid with a `u64` bitmask, switched
    `sig_coeff_flag` and `greater1_flag` loops to register-cached `decode_packed`, used capped
    bypass decoding and whole-row `clear_coeffs`, and deferred `Picture::motion` allocation on
    intra-only pictures.
  - `recon`: eliminated per-block intra reference sample heap copies via scratch-buffer
    `reference_samples_into`, scoped angular buffers, and added a 4-column vectorizable 2-D IDCT
    (`inverse_2d_dct_x4`) for `N >= 8`.
  - `filters`: deferred `FilterInfo::motion` vector allocation on intra-only pictures.
- `heifer`: precomputed luma bias (`y_bias`) in the fixed-point YCbCr-to-RGBA loop (`color.rs`).
- Measured 1-thread results (`heifer8`, Apple M5): 12 MP iPhone `109 ms` (`decode_rgba8`; `114 ms`
  16-bit) vs `131 ms` for `heic-rs`, and `641 ms` vs `754 ms` across the 13-file suite (`89 ms`
  vs `107 ms` on Apple's 12 MP photo).
- Refreshed [docs/BENCHMARKS.md](docs/BENCHMARKS.md) and pure-Rust decoder numbers in
  [README.md](README.md).

## 0.7.1 — 2026-11-25

Single-thread HEVC decoding and YCbCr-to-RGBA speedups (13–21% faster in 100% safe Rust,
now faster than `heic-rs` on 1 thread), refreshed public benchmarks, and crates.io Trusted
Publishing in the release workflow.

**Performance & CI**

- **Single-thread decoding & colour conversion** (`#![forbid(unsafe_code)]`, bit-exact across all
  114 conformance sequences / 7115 pictures):
  - `heifer-hevc-dec`: 32-bit `u64` CABAC refill (`cabac.rs`), precomputed `sig_coeff_flag` scan
    context lookup, split non-DC loop, zero-escape fast path & skipped pre-initialized CU grid
    fills (`syntax.rs`), 7-multiply inverse 4×4 DST-VII, unrolled `idct4`, reused 2-D transform
    scratch buffer, `i32` flat dequantization path, zero-residual bypass, `single_tile` intra
    reference fast path and direct vertical/horizontal angular modes (`recon.rs`), row-major
    deblocking & clean SAO offset LUTs (`filters.rs`), and allocation-free `merge`/`amvp` + stack
    clamping buffer in inter interpolation (`inter.rs`).
  - `heifer`: removed unused `xcs` allocation on YCbCr paths and fused horizontal chroma widening
    directly into the 4:2:0/4:2:2 pixel output loop (`color.rs`).
  - Measured 1-thread speedups (`heifer8`): 12 MP iPhone `114.6 ms` vs `129.2 ms` median for
    `heic-rs` (13-file suite `646 ms` vs `729 ms`), 5 MP Xiaomi `74.7 ms`, 48 MP `700 ms`, 200 MP
    `1.21 s` on 1 thread (`0.43 s` multi-thread).
- Refreshed public benchmarks in `README.md`, `docs/BENCHMARKS.md`, `docs/benchmark.json`, and
  `docs/images/bench-*.svg`.
- Added crates.io Trusted Publishing (OIDC via `rust-lang/crates-io-auth-action@v1`) in
  `.github/workflows/release.yml` so tagged releases `vX.Y.Z` publish all workspace crates
  automatically alongside the GitHub release.

## 0.7.0 — 2026-11-25

Video sequence encoder upgrades (TMVP, per-slice QP offsets, hierarchical B-frames,
4:2:2/4:4:4/lossless & 10-bit formats, `EncodeSpeed`/`SpeedPreset`), `ctts` v0 + `edts`/`elst`
timing alignment, full `.heics` CLI support, sequence benchmarks, and sequence fuzzing.

**Breaking**

- `heifer::EncodeOptions` adds `speed: EncodeSpeed` (use `EncodeOptions::new()` and
  `with_speed`, or `..Default::default()`).

**New**

- `encode_sequence_with_format` and `encode_sequence_to_size_with_format` support `Ycbcr422`,
  `Ycbcr444` and `Lossless` (GBR + lossless inter `cu_transquant_bypass_flag`) image
  sequences.
- `EncodeSpeed` (`Fast`, `Medium`, `Slow`) / `heifer_hevc_enc::encoder::SpeedPreset` controls
  motion search and partition/mode trials across still and sequence encoding.
- Sequence encoding enables temporal motion vector prediction (`sps_temporal_mvp_enabled_flag` /
  `slice_temporal_mvp_enabled_flag`), hierarchical referenced B-frames (`TrailR`) when
  `b_frames >= 3`, and per-slice QP offsets (`+1` for P, `+2` for referenced B, `+3` for
  non-referenced `TrailN` B-frames).
- `benchmarks` gains a `sequence` subcommand to measure sequence encode/decode speed, size and
  PSNR across presets and B-frame configurations.
- CLI: `--speed <fast|medium|slow>`, `--keyframe-interval <n>`, `--b-frames <n>`, `--fps <n>`,
  `--format 422|444|lossless` on `.heics`, and combining multiple input image files into a single
  `.heics` sequence (`heifer frames/*.png out.heics`).
- `heifer_isobmff::writer::SequenceTrack` normalizes negative `ctts` offsets to non-negative `ctts`
  v0 values paired with an `edts`/`elst` edit list so `PTS >= DTS` for every sample.
- Fuzz targets (`container`, `hevc`, `decode`, `parallel`, `encode`) cover sequence parsing,
  `ctts`/B-frame reordering, TMVP, parallel sequence decoding and sequence round trips.

## 0.6.0 — 2026-11-22

Image sequences encode B-frames (`ctts`, GOP reordering, bi-prediction) and transparent alpha
tracks (`auxi`/`auxl`), gain configurable keyframe intervals and byte-size budgets, and clean
up deprecated internal APIs.

**Breaking**

- `heifer_hevc_dec::{bitreader, filters, refs, sei}` and `heifer_hevc_enc::transform` are now
  private (deprecated since 0.5.1).
- `heifer_isobmff::boxes::Property::ComponentDescriptions` parses `cmpd` directly in
  `HeifFile::properties` instead of leaving it as `Property::Unknown`.
- `heifer::EncodeOptions` adds `keyframe_interval` and `b_frames` (use `EncodeOptions::new()`
  and `with_keyframe_interval` / `with_b_frames`, or `..Default::default()`).

**New**

- Image sequences encode B-frames (`SliceType::B` with L0/L1/bi-prediction motion search,
  merge/skip and residuals) by default (`EncodeOptions::b_frames = 2`), with GOP reordering via
  `heifer_hevc_enc::encoder::SequenceEncoder::{with_b_frames, push, flush}` and `ctts`
  composition time offsets in `heifer_isobmff::writer::SequenceTrack::add_sample_with_offset`.
- `encode_sequence` supports transparent frames (writing an auxiliary monochrome alpha track
  referenced by `auxl` with `auxi`), custom keyframe intervals via
  `EncodeOptions::with_keyframe_interval`, and size targets via `encode_sequence_to_size`.
- `decode_sequence` and `decode_sequence_frame` decode auxiliary alpha sequence tracks (`auxl`)
  and attach the alpha plane to each decoded frame.
- `heifer_isobmff::writer::SequenceTrack::set_alpha` writes an auxiliary `auxv`/`auxl` alpha
  track alongside the main sequence track, and `heifer_isobmff::track::Track::auxiliary_type`
  parses `auxi`.
- CLI: `.heics` output preserves transparency instead of flattening onto white and accepts
  `-s` / `--max-size`.

**Changed**

- Encoder: `search_motion_rect` exits early when the partial SAD plus MVD penalty already
  exceeds the best motion vector cost, speeding up sequence encoding with bit-identical output.

## 0.5.3 — 2026-11-22

Image sequence encoding (`encode_sequence`, P pictures with motion search, merge residuals and
partitions, `.heics` CLI output) and parallel sequence decoding. No breaking change.

**New**

- Image sequences decode in parallel: when a sequence is made of closed groups of pictures,
  `decode_sequence` decodes several groups at once on up to `Options::max_threads` threads,
  with the same frames as one thread. Waiting frames are kept as decoded pictures and the
  number of groups decoded at once is limited to stay under 1 GiB. About 3 times faster on a
  1080p stream with a keyframe every 30 frames (130 instead of 43 frames per second).
- `examples/seqbench.rs` measures sequence decoding.
- Image sequences can be written: `heifer::encode_sequence` encodes frames, each with its
  duration, as a HEIF file with a sequence track (and the first frame as the primary image),
  read back by heifer, libheif and ffmpeg. Every 30th frame is a keyframe; the frames between
  are P pictures predicted from the previous one: skipped blocks, merge candidates, motion
  vectors searched to a quarter sample (AMVP), residuals, or intra blocks, whichever costs
  least. Groups of pictures are encoded in parallel. A 120-frame animation takes 42 KB instead
  of 157 KB with keyframes only.
- `heifer_hevc_enc::encoder::SequenceEncoder` encodes the pictures of a sequence in order (an
  IDR picture every N pictures, P pictures between), sharing one set of parameter sets; each
  picture decodes bit-exactly to the encoder's reconstruction, with heifer and ffmpeg. `heifer_isobmff::writer::SequenceTrack`
  and `HeifWriter::set_sequence` write the track (`moov`, `pict` handler, `ccst`, 32-bit
  chunk offsets unless the file passes 4 GiB).
- CLI: a `.heics` output writes an animated GIF, an APNG or a HEIF sequence as a HEIF image
  sequence, with each frame's duration (transparency is flattened onto white).

**Changed**

- `heifer_hevc_dec::inter` is no longer deprecated: the encoder now uses its `Motion` type. It
  stays internal and hidden from the documentation.
- The SAO filter skips its per-sample checks inside CTBs: 6 to 10% faster on sequences,
  identical output.
- Motion compensation copies reference blocks that cross the picture edge row by row instead
  of sample by sample: about 14% faster on a 1080p sequence with motion near the edges.
- Encoder: image sequences correct a merge prediction with a residual, not only skipped
  blocks, so a good merge candidate with a small correction is used instead of a new motion
  vector. The two 120-frame Nokia samples get 1 to 2% smaller, and every picture still
  decodes bit-exactly to the encoder's reconstruction.
- Encoder: image sequences also code partitioned prediction blocks (2N×N and N×2N), so a unit
  whose two halves move differently is predicted by two motion vectors with one set of headers
  instead of four smaller units. The two 120-frame Nokia samples get 1 to 7% smaller (the
  candle animation 6.9%, the sea 1.1%), and every picture still decodes bit-exactly to the
  encoder's reconstruction.
- Encoder: sequences enable asymmetric partitions (AMP): a unit whose quarter moves
  differently is coded as `2N×nU/D` or `nL/R×2N`, two blocks of different sizes under one set
  of headers. The candle animation gets 0.9% smaller on top of the symmetric partitions, the
  sea 0.2%, and every picture still decodes bit-exactly.

## 0.5.1 — 2026-11-14

Fixes found by fuzzing, uncompressed primary images, and a clearer line between the stable
API and the internals. No breaking change.

**Deprecated**

- Internal modules that nothing outside their crate uses will become private in 0.6:
  `bitreader`, `filters`, `inter`, `refs` and `sei` of `heifer-hevc-dec`, and `transform` of
  `heifer-hevc-enc`. They are now `#[deprecated]` and hidden from the documentation, as are the
  other internal modules of the two codec crates (see "What semver covers" in the README).

**New**

- `Options`, `EncodeOptions` and `DecodeOptions` gain `new()` and `with_*` construction methods,
  which keep compiling when options are added, unlike struct literals.
- `heifer-hevc-dec` re-exports its stable API at the crate root: `Frame`, `DecodeOptions`,
  `decode_picture`, `decode_picture_checked`, `HashCheck`, `DEFAULT_MAX_PIXELS`,
  `SequenceDecoder`, `access_units` and `split_annex_b`.

- Uncompressed images (`unci`, ISO/IEC 23001-17) are decoded as primary images, not only as
  auxiliary ones. One to four unsigned components of 1 to 16 bits are supported, with the
  component, pixel, row, mixed and tile-component interleave modes, tiles, 4:2:2 / 4:2:0 / 4:1:1
  subsampling, and the component, pixel, row and tile alignments. RGB and RGBA are copied straight
  into the RGBA image, mono is replicated, and YCbCr goes through the same colour conversion as
  HEVC. Blocks, floating-point or signed samples, little-endian samples and generic compression
  (`cmpC`) are refused with `Error::Unsupported`.
- `heifer_isobmff::boxes::ComponentDescriptions` parses the `cmpd` box and
  `HeifFile::component_descriptions` returns it (the box stays a `Property::Unknown` in
  `item_properties`, as in 0.5.0), so an uncompressed frame can say what each
  component holds (red, green, blue, alpha, Y, Cb, Cr, mono). Without `cmpd`, the usual component
  counts are assumed (1 mono, 2 mono and alpha, 3 RGB, 4 RGBA).

**Fixed**

- A file with a few junk bytes (fewer than a box header) after its last box was rejected by
  `decode`, `read_sequence` and the other slice-based functions, while `decode_reader` read it.
  Both now ignore such a tail; a box that runs past the end of the file is still an error.
- Coefficient levels are limited to the range the spec allows. A crafted lossless block with
  levels near 2^31 overflowed when added to the prediction: a panic in debug builds, wrong
  samples in release builds. Found by fuzzing.

**Changed**

- The crates' `homepage` is now the in-browser converter, <https://harpelm.github.io/Heifer/>.
- The fuzzing CI seeds the inter decoder with B frame, long-term and RDPCM streams.

## 0.5.0 — 2026-11-07

Image sequences decode completely: P and B frames, long-term references, in display order,
from HEIF files, MP4 tracks and raw HEVC streams, verified against 114 conformance bitstreams.

**Breaking**

- Structs that only describe a decoded file are now `#[non_exhaustive]`, so later fields are
  not breaking changes: `FrameInfo`, `SequenceInfo`, `Regions`, `AuxiliaryImage`,
  `DepthInfo` and `iptc::Dataset` (heifer), `Track` and `Sample` (heifer-isobmff),
  `SliceHeader`, `LongTermRef` and `PredWeight` (heifer-hevc-dec). They can no longer be
  built with a struct literal outside their crate; reading their fields is unchanged.
- Sequence frames are numbered in display order: `read_sequence` lists them in that order and
  `decode_sequence_frame` takes a display index. This only differs from 0.4 for files with B
  frames, which 0.4 did not decode.
- New public fields: `heifer_isobmff::track::Sample::composition_offset`,
  `heifer_hevc_dec::refs::RefPic::long_term` and
  `heifer_hevc_dec::syntax::TransformBlock::explicit_rdpcm`.
- Low-level `heifer-hevc-dec` API: `PocState::next` takes whether the picture can be
  `prevTid0Pic` (a `bool`, from `PocState::is_prev_tid0_candidate`) instead of its
  `TemporalId`; `inter::merge` takes the number of active references of both lists;
  `Reconstructor::set_references` takes both lists and their weights, with a long-term flag
  per picture; `SliceRefs` gains `long_term` and `ColMotion` gains `ref_lt`.

**New**

- P frames: image sequences, bursts and animations decode every frame, not only keyframes.
  `decode_sequence` iterates over the frames, and `decode_sequence_frame` decodes one frame
  from the keyframe before it. The HEVC decoder gains `sequence::SequenceDecoder` (picture
  order count, reference picture sets, decoded picture buffer) and `nal::access_units`.
  Supported: merge and skip modes, AMVP with motion vector scaling, temporal motion vector
  prediction, all partition modes including AMP, 8-tap luma and 4-tap chroma interpolation,
  explicit weighted prediction, constrained intra prediction, and deblocking of inter blocks,
  in 4:0:0 to 4:4:4 up to 12 bits.
- B frames: `RefPicList1`, bi-prediction (default and explicit weights), combined
  bi-predictive and zero merge candidates, and the collocated picture from either list.
- Long-term reference pictures: parsed from the slice header and the SPS, kept in the DPB,
  appended to both reference lists, and handled by AMVP and temporal prediction (no scaling,
  no mixing of short- and long-term vectors).
- Explicit RDPCM (range extension) for inter blocks coded without transform.
- Frames in display order: `decode_sequence` reorders frames by the composition offsets of
  the track (`ctts`), and `read_sequence` gives each frame's display duration.
  `heifer-isobmff`'s `Track` gains `composition_times` and `display_order`.
- Raw HEVC streams in display order: `SequenceDecoder::decode_in_display_order` and `flush`
  implement the output process (C.5.2): reordering, DPB fullness and latency limits,
  `no_output_of_prior_pics_flag` and `pic_output_flag`.
- `image` crate: `HeifSequenceDecoder` reads image sequences as an `image::AnimationDecoder`
  (RGBA 8-bit frames in display order, with their durations).
- CLI: `--frames` extracts every frame of an image sequence (`out-001.png`, ...), or writes
  one looping GIF or APNG when the output is `.gif` or `.apng`; converting a file that holds a
  sequence prints a note, and `heifer info` describes the sequence.
- `check_file_type`: HEVC image sequences (`hevc`, `hevx`) are `Supported`, and generic ones
  (`msf1`) `MayBe`.
- Verified: the 300 frames of the three Nokia sequences, 12 x265 streams (several
  references, AMP, slices, WPP, CTU sizes, open GOP, lossless, transform skip, 10-bit, 4:2:2,
  4:4:4, weighted prediction) and four x265 streams with B frames (pyramid, weighted
  bi-prediction, up to 8 B frames) decode identically to ffmpeg; 114 official conformance
  bitstreams (7,115 pictures) match their MD5 picture hashes, none rejected as unsupported;
  frames and frame counts in display order match ffmpeg on 17 of them.
  `scripts/fetch-conformance.sh` fetches the inter streams, and a test decodes every picture.
- Fuzzing covers the new code, with B frame, long-term and RDPCM seeds.

**Fixed**

- Inter blocks used the intra scaling matrices: P pictures with scaling lists were wrong in
  0.4 (matrixId is 3 to 5 for inter blocks).
- POC derivation took a RADL, RASL or sub-layer non-reference picture as `prevTid0Pic`, so
  some sequences got wrong POCs, hence a wrong display order or missing references.

**Changed**

- Inter prediction is about 14% faster (references read in place, row filters, reused
  buffers).
- A PPS may now arrive before its SPS: it is parsed when the SPS arrives, and again when the
  SPS changes.
- Documentation: image sequences, regions and reading from `Read + Seek` are listed as
  supported in the migration guide.

## 0.4.0 — 2026-11-06

**Breaking**

- `EncodeFormat` gains `Ycbcr422` and `heifer_hevc_enc::encoder::ChromaFormat` gains `Chroma422`;
  both enums are now `#[non_exhaustive]`, so a `match` on them needs a wildcard arm. This is the
  only incompatible change, and future formats will not break code again.

**New**

- Decode-only builds: the encoder is now behind the `encoder` feature, on by default. With
  `default-features = false`, heifer depends only on `heifer-isobmff`, `heifer-hevc-dec` and
  `thiserror`; `image` integration still decodes, and `HeifEncoder` needs `encoder`. CI lints
  and tests this build.
- Supply chain checks: `deny.toml` and CI jobs running `cargo deny` (RustSec advisories,
  licences, banned and duplicate crates, sources) and `cargo audit`.
- Image sequences (`.heics`, bursts, animations), first part: `read_sequence` describes the
  main track of a file (size, frame durations, keyframes) from its `moov` sample tables, and
  `decode_sequence_frame` decodes its keyframes with the intra decoder. Frames predicted from
  other frames need inter prediction, not decoded yet: they return `Error::Unsupported`.
  `heifer_isobmff::track` parses tracks (`tkhd`, `mdhd`, `hdlr`, `stsd` with `hvcC`, `stsz`,
  `stco`/`co64`, `stsc`, `stts`, `stss`, `tref`), with every count checked against its box.
  Tested on the Nokia animation and burst samples, and fuzzed.
- Size targets: `encode_to_size` encodes at a high quality whose file fits in a byte budget, and
  returns the quality used; `fit_to_size` does the same search around any encoder (the CLI uses
  it with the `image` crate encoder and metadata). Quality is searched by dichotomy over the 44
  qualities that give distinct quantization parameters, about six encodes, and every candidate
  is measured, so the result never exceeds the budget. The CLI gains `--max-size` (`-s`), e.g.
  `--max-size 500K`, and prints the quality chosen.
- 4:2:2 encoding: `EncodeFormat::Ycbcr422` (and `--format 422` in the CLI) codes chroma at half
  width and full height, with the Range Extensions profile. Each transform unit has two square
  chroma blocks per component, the bottom one predicted from the top one, with their own coded
  block flags, and chroma prediction modes are mapped by Table 8-3. Odd widths are rounded up
  and cropped with `clap`, as odd sizes already were in 4:2:0. Files decode in heifer, ffmpeg
  and Apple's ImageIO; on a photo at quality 80, 4:2:2 sits between 4:2:0 and 4:4:4 in size and
  quality. The encoder round-trip tests and the encode fuzzer cover it.

- Region annotations (`rgan`, ISO/IEC 23008-12): `read_regions` and `item_regions` return the
  region items of an image with their geometries (points, rectangles, ellipses, polygons,
  polylines, referenced and inline masks) in the coordinates of their reference size, and the
  names, descriptions and tags of their `udes` properties. Referenced masks are linked to their
  mask items through the `mask` references in order, and `Geometry::mask_bit` reads inline masks.
  `HeifWriter::add_region_item` writes them, with 32-bit fields only when a value needs them.
  The syntax follows libheif; every count and size is checked against the data, and the
  container fuzzer now parses them. `heifer info` lists the region items of the primary image.

## 0.3.29 — 2026-11-05

**New**

- IPTC metadata (#4): `read_iptc` and `item_iptc` return the IPTC-IIM block of an image, from its
  `iptc` item (or a `mime` item of type `application/x-iptc`) or, failing that, from the
  IPTC-NAA tag of its EXIF data (`Exif::iptc`). `Iptc::parse` reads it, Photoshop resource
  blocks included: every dataset in file order, repeated ones kept, with `caption`, `keywords`,
  `by_line`, `copyright`, `city`, `country`, `date_created` and `time_created`. Text is UTF-8
  when the block declares it, ISO 8859-1 otherwise. Every length is checked against the data.
  `heifer info` shows the caption, by-line, place and keywords.
- Decoding from a reader (#5): `decode_reader`, `decode_reader_with_options` and
  `read_metadata_reader` take any `Read + Seek`. Only the `ftyp` and `meta` boxes and the data of
  the items the call needs are read: metadata costs a few kilobytes of a large file, and a burst
  or collection reads about a tenth of it for its primary image. The output is identical to the
  slice API, which the decode fuzzer now checks on every input. Reader failures are reported by
  the new `ReadError`.
- The existing API is unchanged: `Metadata` keeps its fields, and the slice functions are as
  before.

**Performance**

- The inverse DCT runs as a partial butterfly: the even and odd coefficients are combined
  through the symmetry of the basis, with about half the multiplications of the matrix product.
  The integer sums are only regrouped, so the output is byte-identical; a test compares both on
  random and extreme inputs for every size, and the 42 hash-verified conformance streams still
  match. About 1% faster single-threaded decoding.
- Context-coded CABAC bins are decoded without a branch: both outcomes are computed and one is
  selected with a mask, the next context state comes from a single table lookup, and the range
  is renormalized by its leading zeros. Context bins are often close to random, so the branch
  was frequently mispredicted. Byte-identical output, checked against the branching form on
  three million bins; about 3% faster single-threaded decoding of 12 MP photos.

## 0.3.28 — 2026-11-05

**Correctness**

- `iref` and `ipma` parsing bound their entry counts by the size of the box, like `iloc`, so a
  crafted count can no longer reserve memory for entries the file does not contain.

**Performance**

- Decoding is about 4% faster on the 13-file single-thread benchmark (872 ms to 838 ms), and 7%
  faster on 12 MP photos (122 ms to 113 ms): the last significant coefficient is located through
  the inverse scan order instead of scanning the whole block, and `residual_coding` reads the 4×4
  raster positions from a table. Output is unchanged.

**Tests**

- The minimized inputs that once crashed the fuzzers are kept in `fuzz/regressions/` and replayed
  at the start of every fuzzing run.

## 0.3.27 — 2026-11-04

**Security**

- `iloc` parsing bounds item and extent counts by the size of the box, rejects extents that
  carry no field at all, and caps the total number of extents. A 42 KB crafted file could
  previously make parsing allocate gigabytes (found by fuzzing).
- An HEVC PPS tile layout that does not match the active SPS is now rejected with
  `Error::Invalid` instead of indexing past the CTB tables or decoding a wrong image (found by
  fuzzing).
- A stream that enables chroma QP offsets with an empty PPS offset list no longer panics; the
  offset is zero (found by fuzzing).

**New**

- The CLI extracts auxiliary images: `--aux` writes every depth map, gain map, alpha plane and
  other refinement next to the output as PNG, while `--depth` and `--gain-map` select one type.
  Files are named after the output (`photo.depth.png`, `photo.gain-map.png`, `photo.alpha.png`,
  `photo.aux-<id>.png`); grayscale planes keep the coded bit depth; a type that the file does not
  have is an error; existing files are never overwritten without `--force`.
- `heifer info` lists the auxiliary images of the primary image with their URN, size and bit
  depth, the depth representation information of depth maps (near and far planes, disparity
  range, representation and reference view), the HDR gain map headroom when the photo carries
  it, and reports IPTC presence.
- `heifer::DepthInfo` and `heifer::DepthRepresentation` read the depth representation
  information SEI message that HEIF depth maps store in the `auxC` subtype bytes.
- `HeifFile::auxiliary_subtypes` returns the `auxC` subtype bytes of an item; `auxC` subtypes are
  parsed when the property container is read.
- `AuxiliaryImage::is_gain_map` recognises Apple and Samsung HDR gain map URNs.

## 0.3.26 — 2026-11-03

**New**

- The CLI codes HEIC in 4:4:4 and lossless: `--format 420|444|lossless`, and `--lossless` as a
  shortcut for `--format lossless`. The default stays 4:2:0.
- `HeifEncoder::with_format` selects the chroma format and coding mode of the `image` crate
  encoder; `HeifEncoder::new` and `with_options` still code 4:2:0.

## 0.3.25 — 2026-11-03

**New**

- Uncompressed auxiliary images (`unci`, ISO/IEC 23001-17) are decoded by `decode_auxiliary`
  and `decode_auxiliary_urn`, including depth maps and alpha planes stored without HEVC
  compression. Single-component unsigned frames of 1 to 16 bits are supported, with component
  alignment, pixel size and row alignment. Uncompressed images remain unsupported as primary
  images: heifer stays an HEVC codec.
- `heifer_isobmff::boxes::UncompressedConfig` parses the `uncC` frame configuration, and
  `HeifFile::uncompressed_config` returns it. `AuxiliaryImage::bit_depth` now reads it when an
  item has no `pixi` property.
- An uncompressed alpha plane is attached to its primary HEVC image by `decode`, like an HEVC
  alpha plane.

## 0.3.24 — 2026-11-03

**New**

- `heifer::auxiliary_images` lists the auxiliary images of the primary image (depth maps, alpha
  planes, gain maps and other refinements): item ID, item type, `auxC` URN, size and bit depth.
  `item_auxiliary_images` does the same for any image item. `AuxiliaryImage::is_depth` and
  `is_alpha` recognise the HEVC and CICP URNs.
- `decode_auxiliary` decodes one by item ID and `decode_auxiliary_urn` by type, with the same
  `Image` and `Options` as `decode`; the latter returns `None` when the file has no such
  auxiliary image. Each auxiliary image gets its own `clap`/`irot`/`imir` transforms, not those
  of the primary image. Monochrome items such as depth maps have their sample replicated in the
  RGB channels.
- `heifer::DEPTH_URN` and `heifer::ALPHA_URN` are the `auxC` types of depth maps and alpha
  planes, also available as `heifer_isobmff::writer` constants.
- `HeifFile::auxiliary_items` returns the auxiliary items of an image, falling back to the first
  input of a derived image as the metadata accessors already do.
- `decode_all` still returns only top-level images: auxiliary planes stay skipped.

## 0.3.23 — 2026-11-03

**New**

- The encoder writes 4:4:4 HEVC (Range Extensions profile 4, `chroma_format_idc = 3`) with
  full-resolution chroma, for graphics, text and other images where 4:2:0 bleeds colours. It
  also writes lossless pictures: GBR 4:4:4 with `matrix_coeffs = 0`, transform and quantization
  bypassed in every coding unit, deblocking and SAO off. Decoding a lossless file reproduces
  every input sample exactly, alpha included. 4:4:4 and lossless files are decoded by Apple's
  ImageIO and by ffmpeg.
- `heifer::EncodeFormat` selects `Ycbcr420` (the default, unchanged), `Ycbcr444` or `Lossless`
  through the new `encode_rgba8_with_format`, `encode_rgb8_with_format`, `encode_with_format`
  and `encode_with_metadata_and_format`. The existing functions keep their signatures and write
  4:2:0.
- The low-level encoder exposes `ChromaFormat`, `CodingOptions`, `encode_picture_with` and
  `encode_picture16_with`, so callers that build planes themselves can choose the chroma format
  and lossless coding. `encode_picture` and `encode_picture16` are unchanged.
- Thumbnails and HDR gain maps stay 4:2:0 lossy. The alpha plane follows the main image and is
  lossless when the main image is.

**Correctness**

- 4:4:4 transform trees now parse each component's coded-block flag against its own parent
  flag, as H.265 §7.3.8.8 requires, instead of against either the luma or the other chroma
  parent. Streams where only one chroma component had a coded parent block now decode without
  desynchronising.

## 0.3.22 — 2026-11-02

**Correctness**

- Range Extensions decoding now honours `cabac_bypass_alignment_enabled_flag`: the CABAC engine is
  aligned before the bypass-coded signs and remaining coefficient levels of each sub-block, as the
  reference decoder does. 16-bit High Throughput 4:4:4 streams decode correctly, including
  `WAVETILES_RExt_Sony_2`. All 66 official conformance bitstreams now decode, 42 of them verified
  against the reference decoder's picture hashes.
- The `extended_precision_processing_flag` tool remains unsupported; no conformance stream enables
  it.

## 0.3.21 — 2026-11-02

**Correctness**

- The colour primaries and transfer characteristics now fall back to the HEVC VUI when an image
  has no `nclx` colour information, for coded items and for the tiles of a grid. HDR HEIC files
  that declare PQ or HLG only in their bitstream are therefore linearised correctly by
  `decode_hdr` instead of being decoded as SDR; `nclx` still takes precedence when present.

## 0.3.20 — 2026-11-02

**New**

- `decode_srgb`, `decode_srgb_with_options` and `decode_srgb_rgba8` now apply LUT-based RGB ICC
  profiles (`A2B0`/`A2B1`), of type `lut8`, `lut16` and `lutAtoB`, with an XYZ or Lab connection
  space. The stages run in the order the ICC specification defines, the CLUT is interpolated
  tetrahedrally as littleCMS does, and a relative-colorimetric table is preferred over a
  perceptual one. Camera and capture profiles that only ship a LUT now take the same sRGB path as
  the matrix/TRC profiles already supported. The API is additive; existing signatures are
  unchanged.
- Validated against littleCMS 2.19 on synthetic `lut8`, `lut16` and `lutAtoB` profiles, including
  the legacy v2 Lab encoding of `lut16` and tetrahedral CLUT interpolation, within 2/255 at
  8 bits.
- `decode_hdr` now linearises PQ (SMPTE ST 2084, `nclx` transfer 16) and HLG (BT.2100, transfer
  18) signals. The scale is the BT.2408 reference white of 203 cd/m², so PQ reaches about 49.3
  and HLG about 4.9 at peak; the full range is returned with no tone mapping. Gain maps apply in
  the base image's own transfer, and their headroom multiplies the transfer's. `decode_srgb`
  refuses PQ/HLG with an error that points to `decode_hdr`.

**Correctness**

- Profiles whose input space is not RGB are still refused with `Error::Unsupported`, as are
  malformed LUTs and CLUTs too large to allocate.

## 0.3.19 — 2026-11-02

**New**

- `heifer::check_file_type` reports whether a file's leading bytes are a HEIC/HEIF file that
  heifer decodes, without decoding it: the equivalent of `libheif`'s `heif_check_filetype`.
  `FileTypeResult` mirrors `libheif-rs`, so a caller that gates on `check_file_type` can
  switch without changing its logic. The API is additive; existing signatures are unchanged.

## 0.3.18 — 2026-11-02

**New**

- `heifer::decode_all` and `decode_all_srgb_rgba8` decode every top-level image of a file, not
  only the primary one. Bursts, "collections" and Apple dynamic HEIF hold several; each is
  returned without its thumbnails, grid tiles or auxiliary planes. A single-image file yields
  one image, identical to `decode`.
- `heifer_isobmff::HeifFile::top_level_image_ids` and `is_image_item` expose the item list
  behind it. The API is additive; existing signatures are unchanged.

## 0.3.17 — 2026-11-02

**Performance**

- Decoding is faster, with byte-identical output. The inverse transform runs its column and row
  passes over only the non-zero rectangle of a block, with dedicated single-row and single-column
  paths, and the coefficient scaling is branchless with one 64-bit multiply.
- `residual_coding` derives the significance context of each 4×4 sub-block once instead of per
  coefficient, and reads a sub-block's sign flags in a single bypass run.
- The deblocking filter is specialised at compile time for vertical and horizontal edges, dropping
  a per-sample branch, and SAO copies a colour plane only when it actually holds edge-offset CTBs;
  a band-offset-only plane is filtered in place.

No API change: existing signatures are unchanged.

## 0.3.16 — 2026-11-01

**New**

- `decode_srgb`, `decode_srgb_with_options` and `decode_srgb_rgba8` decode the primary image with
  its samples converted to sRGB. Most iPhone and many camera photos are `Display P3`; shown as
  sRGB their colours are wrong. The API is additive; existing signatures are unchanged.
- Matrix/TRC RGB ICC profiles are read and applied: per-channel curves (`curv`, and the parametric
  `para` types), the colourant matrix (`rXYZ`/`gXYZ`/`bXYZ`), and a Bradford adaptation from the
  profile's white to D65, then the sRGB transfer. Validated against littleCMS on `Display P3`,
  `sRGB`, `Adobe RGB`, DCI-P3 and `ITU-2020` profiles (mean ≤ 0.25/255, max ≤ 0.6/255 at 8 bits).
- When a file carries neither an ICC profile nor `nclx`, the samples are returned as coded, as
  `decode` does. LUT-based (`A2B0`/`B2A0`) profiles and PQ/HLG transfers (which are HDR, see
  `decode_hdr`) are refused with `Error::Unsupported`.
- The `nclx` code points the conversion understands are BT.709, BT.601, BT.2020, DCI-P3 and
  Display P3 primaries, with sRGB, Rec.709, γ2.2, γ2.8 or linear transfers.

**Correctness**

- Encoding with an ICC profile in the metadata now attaches it to **every** image item (tiles, the
  grid, the thumbnail and the `tmap` item), as iPhone photos do, and does not write `nclx` next to
  it. Previously the profile was on one item only, and a `nclx` box claimed sRGB.

**Tests**

- Colour tests: a Display P3 fixture converts (the profile is applied), our own `nclx`-tagged
  files and files without colour information are left as coded, an sRGB profile round trips, and
  the profile replaces `nclx` on every item of a grid.
- Unit tests cross-check the conversion chain against the colourant matrix and the primaries.

## 0.3.15 — 2026-11-01

**New**

- `encode_hdr` and `encode_hdr_with_metadata` write ISO 21496-1 HDR gain maps: a monochrome,
  half-resolution gain map item referenced by a `tmap` item, an `altr` entity group, and the
  `tmap` compatible brand. The API is additive; existing signatures are unchanged.
- `heifer-isobmff` exposes the pieces: `HeifWriter::add_tmap`, `add_hidden_grid` and
  `add_alternative_group`.

**Correctness**

- Entity group IDs (`grpl`) are numbered after the last item ID, as ISO/IEC 23008-12 requires.
  ImageIO ignored an `altr` group whose ID was also an item ID, so it did not apply the gain map.

**Tests**

- Round trips of synthetic HDR images, of a half-resolution gain map grid, with metadata, and of
  invalid inputs, plus a re-encode of a Samsung Galaxy photo carrying a real ISO 21496-1 gain map
  (fetched by `scripts/fetch-fixtures.sh`).
- On macOS, ImageIO reports the declared headroom for both the synthetic file and the Samsung
  re-encode, and decodes them to 10-bit PQ.

## 0.3.14 — 2026-11-01

Contributed by [@zienag](https://github.com/zienag) in
[#2](https://github.com/HarpeLm/Heifer/pull/2).

**Correctness**

- `imir` is applied the right way round: code 0 exchanges top and bottom, as ISO/IEC 23008-12
  6.5.12 specifies. Phones write this property on upright photos, so mirrored ones showed flipped.
- Chroma is no longer interpolated into the padding past the picture's edge, which left a wrong
  line along the right and bottom of grid tiles. On a Xiaomi sample the worst error against
  libheif drops from 185/255 to 5/255.
- `iden` (identity) items decode, so files whose primary item is a transformed copy of another
  item now open (C008, C014 and C039 of the conformance set).
- A coded picture larger than `ispe` is converted at the `ispe` size, without a crop copy.

**New**

- `decode_rgba8` returns `Image<u8>`, half the memory. On 8-bit files the samples are identical
  to `to_rgba8`; on 10- and 12-bit files they can differ by one.
- `Image` is generic over its sample type, `u16` by default. `Image::filled_samples` and
  `frame_to_rgba_as` build the `u8` form; `Image::filled` and `frame_to_rgba` keep their
  signatures, so existing code compiles unchanged.
- `Image::<u8>::into_rgb8` drops alpha in place.
- `irot 0` no longer copies the image.

**Performance**

- Colour conversion runs in plain per-channel loops that the compiler vectorizes: 16% off a
  12 MP decode.

**Build**

- CI fetches the conformance and Nokia fixtures, so the tests that need them no longer skip.

## 0.3.13 — 2026-11-01

**Robustness.** Two malformed files that used to panic are now rejected with an error.

- A `grid` whose tile `ispe` declares a zero or impossible size is rejected, and tile placement
  no longer overflows on 32-bit targets, instead of panicking.
- An alpha plane with the right width but a smaller height than the image is rejected, instead of
  being read out of bounds.
- Regression tests build both files with the writer and check the errors.

## 0.3.12 — 2026-11-01

- `heifer::image_crate::register_image_decoder_hooks_with_options` registers the `image` crate
  hooks with decoding options, for example `max_threads: 1` in applications that already decode
  several images in parallel; `HeifDecoder::with_options` does the same for one decoder.

## 0.3.11 — 2026-11-01

**Faster encoding.** About 10% faster than 0.3.10 (12 MP: 0.77 s on 10 cores, 4.0 s on one),
with the same compression: heifer stays ahead of still265's Slow preset on the benchmark images.

- Whole-block trials estimate their luma distortion from the quantization errors of the levels,
  in the transform domain, and only the chosen mode is reconstructed.
- SAO is chosen on the encoder's own deblocked reconstruction, instead of decoding the picture a
  second time (the decoder gains `Reconstructor::deblocked` and block edge save and restore).
- 64×64 blocks are tried whole only when quite flat (elsewhere the split wins 96% of the time),
  and their mode search is shared with their first 32×32 block.
- Faster SAO statistics; the encoder's bin log reuses its buffers.

## 0.3.10 — 2026-11-01

**Faster encoding, same files.** Encoding is about 10% faster (12 MP: 0.8 s on 10 cores); the files are
byte-identical to 0.3.9.

- RDOQ, sign data hiding and residual coding read the scan positions and the significance
  contexts of each sub-block from tables built once, instead of recomputing them for every
  block; the cost of the last-position prefixes is computed once per block.
- Blocks whose coefficients all round to zero skip RDOQ (contributed with GitHub Copilot).
- Intra prediction skips the tile check in single-tile pictures (decoder and encoder).
- The seed files of the scheduled fuzzing are fetched from the new location of Nokia's samples.

## 0.3.9 — 2026-10-31

**Smaller files.** At equal quality, encoded files are 6 to 7% smaller than with 0.3.8, slightly
smaller than still265's Slow preset (0.3 to 0.6% on the benchmark images), 5% smaller than x265
`medium` and 3% smaller than x265 `slow`. Encoding takes about 1.5 times as long (12 MP: 0.9 s on 10 cores).

- SAO (sample adaptive offset), decided on the deblocked picture.
- 64×64 coding blocks; transform trees split up to twice (32 → 16 → 8, 16 → 8 → 4).
- More prediction modes coded for real, 4×4 blocks included; chroma mode chosen by
  rate-distortion cost.
- Transform skip for 4×4 blocks, tried where it pays (graphics, text: 4% smaller).
- RDOQ also weighs coding nothing at all; chroma distortion weighs more in decisions, as it does
  in RGB.
- Thumbnails are coded at quality 60 at most.

## 0.3.8 — 2026-10-31

- **Thumbnails**: images larger than 512 pixels get a thumbnail (`thmb` item, longest side 320
  pixels, with its alpha plane), as in iPhone photos, which file browsers can show without
  decoding the whole image. `heifer::decode_thumbnail` reads it; `heifer info` lists it.
- **Benchmarks**: [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md) compares heifer with heic-rs,
  heic, heic-decoder, zune-heic, still265, ffmpeg, x265 and Apple's ImageIO on decoding speed,
  fidelity and coverage, and on encoding size, quality and speed. `benchmarks/run.py` reproduces
  it on any Mac.

## 0.3.7 — 2026-10-31

**Colours as Apple shows them.** Decoded images now match the output of Apple's decoder
(ImageIO) within about 50 dB PSNR on Apple photos, instead of 35 to 48 dB, closer than any other
decoder measured (ffmpeg, heic-decoder, heic, heic-rs, zune-heic).

- 4:2:0 and 4:2:2 chroma is upsampled bilinearly with the chroma samples on the even luma rows
  and columns, as Apple's decoder does, instead of by nearest neighbour. About 4% slower on one
  core.
- The encoder computes its chroma on the same positions (a [1 2 1] filter in both directions):
  files are decoded more faithfully by Apple and heifer, 22 to 31% smaller than those of Apple's
  encoder at equal quality as Apple decodes them (15 to 30% before).

## 0.3.6 — 2026-10-31

**Faster encoding on each core.** A 12 MP image takes 3.5 s on one core (4.6 s in 0.3.4) and
0.7 s on a 10-core Mac (0.9 s); same files.

- The encoder gathers the reference samples of a block once for all the prediction modes it
  compares, and reconstructs coded blocks from the prediction it already computed.
- `heifer-hevc-dec`: `Reconstructor::intra_references`, `predict_from` and `reconstruct`, for
  encoders; decoding is unchanged (same output, same speed).
- RDOQ precomputes the scan positions and magnitudes of each block.

## 0.3.5 — 2026-10-31

- Encoder: trials estimate their rate instead of coding it. Their bins go to a log that adds
  up their cost from the context probabilities and updates the contexts like the arithmetic
  coder; the log of the chosen coding is replayed into the arithmetic coder once each 32×32
  block is decided. About 10% faster, same compression.

## 0.3.4 — 2026-10-31

**Faster encoding.** About 1.8× faster on one core and 30% faster on a 10-core Mac (a 12 MP
image in 0.9 s instead of 1.25 s), for files 0.5% larger on average (BD-rate vs x265 `medium`:
−0.1% on a photo, +0.5% on an image with text).

- Trials that almost never win are skipped, from statistics of the decisions: splitting blocks
  that already cost little per pixel, coding very detailed 32×32 blocks whole, coding the 2nd
  and 3rd prediction modes when their estimate is more than 10% worse than the best.
- The chroma mode is chosen once per coding unit.
- Mode estimation uses the new `Reconstructor::predict_block` of `heifer-hevc-dec`, which
  predicts without writing the picture. RDOQ reuses its buffers.

## 0.3.3 — 2026-10-31

**10-bit HEIC.** Images of more than 8 bits per sample (16-bit PNGs, 10-bit photos decoded by
heifer) are now encoded in 10 bits, HEVC Main 10, instead of being rounded to 8 bits: smooth
gradients keep their levels instead of turning into steps. Apple's ImageIO and ffmpeg read them
as 10-bit images.

- `heifer::encode`, `encode_with_metadata` and the `image` crate `HeifEncoder` (16-bit images)
  encode in 10 bits; 8-bit images are encoded as before.
- `heifer-hevc-enc`: `encoder::encode_picture16` with `Planes16` (8 to 10 bits),
  `transform::forward_transform` and `quantize_levels` take a bit depth. The `encode_yuv`
  example reads `yuv420p10le` files.
- The `encode` fuzz target covers 10-bit pictures.

## 0.3.2 — 2026-10-31

**Smaller HEIC files.** At equal quality, the encoder now makes files slightly smaller than x265's
`medium` preset (BD-rate −0.6% on a photo, −0.5% on an image with text), against +11% and +13%
before. Encoding is about 4× slower (a 12 MP image in 1.6 s on 10 cores).

- 4×4 prediction blocks in 8×8 coding units, and transform blocks split in four (with the 4×4
  DST for luma); each coding unit tries these against one transform and keeps the cheapest.
- The three most promising luma modes are coded for real and compared by rate-distortion cost;
  the chroma mode is chosen too, instead of always following luma.
- RDOQ: levels, sub-blocks and the last position chosen with bit costs estimated from the CABAC
  contexts. Sign data hiding.
- Coding units that need no residual are not split further.
- `heifer-hevc-dec`: `Reconstructor::set_reconstructed` (for encoders that try several codings of
  an area) and the `DST4` matrix are public. `heifer-hevc-enc`: `transform::forward_dst4` and
  `quantize_exact`, and an `encode_yuv` example for rate-distortion measurements.

## heifer-cli 0.3.1 — 2026-10-31

- New `heifer-cli` crate: the `heifer` command converts HEIC/HEIF to and from PNG, JPEG, WebP,
  TIFF, BMP and GIF, one file or many (`--to jpg -o dir`), keeps EXIF and ICC profiles, writes
  photos upright, and never overwrites files without `--force`. `heifer info` shows the size,
  tiles, camera, date and metadata of a file.
- Web demo: PNG, JPEG and WebP images are converted to HEIC in the browser (in a worker), with a
  quality slider and the result shown as decoded from the HEIC file.

## 0.3.1 — 2026-10-31

- `image` crate: `HeifEncoder` implements `image::ImageEncoder`, so that
  `img.write_with_encoder(HeifEncoder::new(file))` writes HEIC files. 8- and 16-bit grey and
  RGB, with or without alpha; the ICC profile and EXIF set by `image` are stored.
- `encode_with_metadata`: encoding with EXIF, XMP and the ICC profile, e.g. those of the
  original file. The EXIF orientation is reset to 1, since decoded pixels are already upright.
- `heifer-isobmff`: `HeifWriter::add_xmp` and `add_icc_profile`.

## 0.3.0 — 2026-10-31

**Encoding.** heifer now writes HEIC files, in pure Rust.

- `heifer::encode`, `encode_rgba8` and `encode_rgb8`, with `EncodeOptions` (quality 0–100,
  threads): 8-bit RGB(A) to YCbCr 4:2:0 (sRGB, BT.601 full range), 512×512 grid tiles encoded in
  parallel, alpha as a monochrome auxiliary image, any size (odd sizes cropped with `clap`). A 12 MP
  image takes about 0.4 s on 10 cores. The files are decoded by Apple's ImageIO and by ffmpeg.
- `heifer-hevc-enc`: HEVC Main intra encoder (`encoder::encode_picture`). Coding blocks of 8×8 to
  32×32 and the luma mode are chosen by rate-distortion cost; the picture is reconstructed with the
  decoder's code, so that the decoder reproduces it sample for sample (checked by the tests).
  `ArithmeticEncoder` gains `bit_count` and checkpoints.
- `heifer-isobmff`: `writer::HeifWriter` writes HEIF files: HEVC image items, grids, alpha planes,
  EXIF, `colr`, `pixi`, `clap`, shared properties.
- Decoding: alpha planes of grid images (an alpha grid referencing the image grid).
- **Container**: `iloc` construction method 2: item data built from ranges of other items
  (`iloc` references), nested or not, with limits against reference cycles and data blow-up.
- New fuzz target `encode` (encode then decode random images), and a `to_heic` example.
- `heifer_hevc_dec::recon::DCT32` is public.
- **Breaking:** `heifer_isobmff::boxes::Extent` has a new `index` field (`extent_index`);
  `heifer::Error` has a new `Encode` variant.

## 0.2.1 — 2026-10-31

- **HDR**: ISO 21496-1 gain maps stored as HEIF `tmap` items (per-channel gain, gamma, offset
  and headroom). `decode_hdr` uses them in preference to Apple gain maps when both are present.
- crates.io metadata: documentation links, a README for each crate, and keywords and
  categories per crate (the decoders are no longer listed under encoding).

## 0.2.0 — 2026-10-08

About 2× faster than 0.1.3 for `decode` + `to_rgba8`, and faster again on large photos.

- CABAC: `ivlOffset` kept scaled with bytes read ahead (one shift per renormalization) and
  branchless bypass bins.
- Grid tiles without transforms or alpha are colour-converted straight into the final image,
  each tile into its own row segments (no intermediate image, no shared lock).
- Fixed-point YCbCr → RGB: 116 of 195 million samples of the test files change by 1.
- `to_rgba8`/`to_rgb8`: plain copy for 8-bit images, lookup table otherwise.
- Intra reference samples gathered per 4×4 block; angular prediction transposed in place;
  scaling list factors from a lookup table instead of a search.
- **Breaking:** `heifer_hevc_dec::syntax::TransformBlock` has a new `coeff_bounds` field;
  `heifer::color::frame_to_rgba_into` is new.

## 0.1.3 — 2026-10-08

- **HDR photos**: Apple HDR gain maps (iPhone). `decode_hdr` returns linear-light RGB with the
  gain map applied, matching Apple's decoder (ImageIO) within 0.3% on average; `read_gain_map`
  gives the gain map and headroom to apply them yourself. `Exif::apple_hdr_headroom` reads the
  headroom from the Apple MakerNote.

## 0.1.2 — 2026-10-08

Faster again, still without any `unsafe` code and with bit-identical output.

- The inverse transform works on fixed-size, contiguous rows and the intra prediction writes whole
  rows, so the compiler vectorizes them (NEON, SSE/AVX, wasm simd128).
- About 10% faster single-threaded (12 MP iPhone photo: 208 → 187 ms on one thread, 42 → 36 ms on
  ten). In the browser, a 1280×854 photo decodes in ~80 ms instead of ~115 ms.

## 0.1.1 — 2026-10-08

Faster decoding, with bit-identical output.

- About 2.2× faster single-threaded and 2.4× faster on 10 cores (12 MP iPhone photo: 454 → 208 ms
  on one thread, 102 → 42 ms on ten). In the browser, a 1280×854 photo decodes in ~115 ms instead
  of ~260 ms.
- Inverse transform without allocations, using only the non-zero coefficients and an even/odd
  decomposition of the DCT.
- Intra prediction without allocations; neighbour availability computed once per 4×4 block.
- Table-based YCbCr → RGB conversion, cache-friendly rotation, fewer image copies.
- Fuzzing now runs almost continuously on CI.

## 0.1.0 — 2026-10-08

First release: a pure-Rust HEIF/HEIC decoder.

- **HEIF container** (`heifer-isobmff`): items, properties, references, grids, overlays, alpha,
  `clap`/`irot`/`imir`, EXIF, XMP and ICC access.
- **HEVC decoder** (`heifer-hevc-dec`): Main, Main 10, Main Still Picture and intra Range
  Extensions (8–12 bit, 4:0:0 / 4:2:0 / 4:2:2 / 4:4:4), tiles, WPP, PCM, scaling lists, deblocking
  and SAO, decoded picture hash verification. Identical to ffmpeg on 62/62 comparable conformance
  bitstreams; 41 verified against the reference decoder's hashes.
- **`heifer::decode`**: RGB(A) output with grid assembly (tiles decoded in parallel), overlays,
  alpha, transforms and YCbCr→RGB conversion; `read_metadata` for EXIF/XMP/ICC.
- **`image` integration** (feature `image`): `HeifDecoder` and hooks so that `image::open` reads
  `.heic` files.
- **Safety**: `#![forbid(unsafe_code)]`, configurable size limits, fuzzed nightly (5 targets).
- **WebAssembly**: builds for `wasm32-unknown-unknown` (≈ 250 KB demo).

Not yet supported: HDR gain maps, applying ICC profiles, extended precision (16-bit) HEVC
tools, inter-coded image sequences, encoding (`heifer-hevc-enc` only contains the CABAC encoder).
