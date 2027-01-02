# Fuzzing

Sixteen fuzz targets run continuously on CI: **13,445+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,429 | 25 | 1,454 |
| `hevc` | 1,244 | 0 | 1,244 |
| `decode` | 1,093 | 0 | 1,093 |
| `container` | 1,091 | 0 | 1,091 |
| `cabac` | 1,085 | 0 | 1,085 |
| `parallel` | 1,083 | 0 | 1,083 |
| `encode` | 1,028 | 0 | 1,028 |
| `preview` | 963 | 21 | 985 |
| `gain_map` | 942 | 21 | 964 |
| `info` | 871 | 20 | 891 |
| `image_decoder` | 871 | 16 | 886 |
| `av1_encode` | 879 | 0 | 879 |
| `webp` | 334 | 0 | 334 |
| `webp_encode` | 188 | 0 | 188 |
| `tiff` | 174 | 0 | 174 |
| `png` | 122 | 0 | 122 |
| `jpeg` | 24 | 0 | 24 |
| `jpeg_encode` | 24 | 0 | 24 |
| **Total** | **13,445** | **104** | **13,549** |
<!-- fuzz-hours:end -->
