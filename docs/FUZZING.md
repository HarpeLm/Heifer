# Fuzzing

Sixteen fuzz targets run continuously on CI: **13,025+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,408 | 25 | 1,433 |
| `hevc` | 1,203 | 0 | 1,203 |
| `decode` | 1,072 | 0 | 1,072 |
| `container` | 1,070 | 0 | 1,070 |
| `cabac` | 1,064 | 0 | 1,064 |
| `parallel` | 1,062 | 0 | 1,062 |
| `encode` | 1,007 | 0 | 1,007 |
| `preview` | 942 | 21 | 964 |
| `gain_map` | 921 | 21 | 943 |
| `info` | 850 | 20 | 870 |
| `image_decoder` | 850 | 16 | 865 |
| `av1_encode` | 858 | 0 | 858 |
| `webp` | 293 | 0 | 293 |
| `webp_encode` | 167 | 0 | 167 |
| `tiff` | 153 | 0 | 153 |
| `png` | 101 | 0 | 101 |
| `jpeg` | 3 | 0 | 3 |
| `jpeg_encode` | 3 | 0 | 3 |
| **Total** | **13,026** | **104** | **13,130** |
<!-- fuzz-hours:end -->
