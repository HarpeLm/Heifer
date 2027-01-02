# Fuzzing

Sixteen fuzz targets run continuously on CI: **13,456+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,429 | 25 | 1,454 |
| `hevc` | 1,246 | 0 | 1,246 |
| `decode` | 1,094 | 0 | 1,094 |
| `container` | 1,091 | 0 | 1,091 |
| `cabac` | 1,086 | 0 | 1,086 |
| `parallel` | 1,084 | 0 | 1,084 |
| `encode` | 1,029 | 0 | 1,029 |
| `preview` | 963 | 21 | 985 |
| `gain_map` | 943 | 21 | 965 |
| `info` | 872 | 20 | 892 |
| `image_decoder` | 871 | 16 | 887 |
| `av1_encode` | 879 | 0 | 879 |
| `webp` | 336 | 0 | 336 |
| `webp_encode` | 188 | 0 | 188 |
| `tiff` | 175 | 0 | 175 |
| `png` | 122 | 0 | 122 |
| `jpeg_encode` | 25 | 0 | 25 |
| `jpeg` | 24 | 0 | 24 |
| **Total** | **13,457** | **104** | **13,561** |
<!-- fuzz-hours:end -->
