# HEVC decoder: speed and checks

heifer decodes HEVC, the codec of HEIC photos, faster on average than the thirteen other software decoders
measured here, on each processor and in each format. Measured on 27 December 2026 with the code of
1.12.0, which takes about a third less time than 1.11.0 on x86-64, and a quarter less on an Apple M5.

<picture><source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/memsafe-codecs/Heifer/main/docs/images/heatmap-hevc-decoder-dark.svg"><img src="images/heatmap-hevc-decoder-light.svg" alt="Time of thirteen HEVC decoders divided by that of heifer, on an Apple M5, an AMD EPYC and an Intel Xeon. All the averages are above 1. The closest: ffmpeg, 1.06 on one thread of the Xeon, 1.10 on the EPYC, 1.36 on the M5, and hpvcd, 1.28 on the M5. Under Windows, ffmpeg: 1.07 on one thread, 1.44 on four."></picture>

Each number is the time of the other decoder divided by that of heifer. `1.36` means that it takes 36% more time.

## Where the lead is small

- **One thread on x86-64.** ffmpeg, with its assembly, is close: 6% behind on the Xeon, 8% on the EPYC. At
  medium quality and in 4:4:4 it is level with heifer on the Xeon. Under Windows it is 7% behind, and only 2 to
  4% at medium quality.
- **Picture by picture**, ffmpeg still wins on one in three on the Xeon and one in six on the EPYC, on one
  thread.
- **Hardware decoders** are another category. Apple's reads the 13 files of the
  [benchmarks](BENCHMARKS.md#decoding) in 135 ms; heifer takes 351 ms on one thread and 87 ms on ten.
- **Not measured**: commercial decoders, such as those of MainConcept and Spin Digital; an Intel processor under
  Windows.

## Method

- **Pictures.** 1,056 public pictures (photos, screenshots, textures, icons, cutouts, frames of videos), each
  coded by x265 `slow` at CRF 40, 25 and 8, then in 10 bits and in 4:4:4 at CRF 25: 5,280 streams. All the
  decoders are compared on 90 of them, 18 in each format. ffmpeg on four threads of the Xeon was measured on
  2,040 streams drawn at random.
- **Windows.** 64 of the pictures in the five formats, on four machines of GitHub (AMD EPYC 7763, 9V74 and 9V45,
  4 threads), against ffmpeg only. For the photos, heic-rs takes 1.84 times the time of heifer on one thread and
  2.11 on four, libheif 1.78 and 2.26.
- **Photos.** Ten HEIC files of iPhone, Samsung and Sony devices, from the file in memory to RGBA.
- **Timing.** The decoders take turns on each picture, in an order that changes each time, and each opens a new
  decoder for each picture. The figures are geometric means of the ratios.
- **Same pixels.** The luma of every decoder was compared with that of heifer, except for `heic-rs`, which does
  not give it out: all are identical.
- **Versions.** ffmpeg 9.1 (9.0.2 on the M5), libheif 1.23.7 with libde265 1.1.3, libhevc of 27 December 2026,
  `heic-rs` 0.2.0, `heic` 0.2.1, `hpvcd` 0.3.11, `rust_h265` 0.5.0, `rusty_h265` 1.0.0, `oxideav-h265` 0.0.23,
  `dcmnorm-video` 0.48.1, gen2brain/h265 0.3.4, go-avkit/h265 0.24.2, hi265 0.6.2. A dash marks decoders that
  use one thread only.
- **Machines.** Apple M5; AMD EPYC 7B12 and Intel Xeon at 2.2 GHz under Linux, on virtual machines with 8
  threads. heifer is built as cargo builds it by default, without options for the processor.

## What is checked

- CI fails when a change makes the decoder run over 1% more instructions, on x86-64 or ARM.
- The 220 official streams (version 1, Range Extensions, MV-HEVC, Screen Content Coding) decode exactly, on
  five systems, on each change.
- Random streams, made to mix the options of the format, give the samples of the reference software: 5,000 on
  each change to the decoder, 100,000 new ones each week.
- Damaged files return an error. Fuzzing runs [several times a day](FUZZING.md), and there is no `unsafe` code.
