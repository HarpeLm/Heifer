# Fuzzing

Sixteen fuzz targets run continuously on CI: **13,003+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,406 | 25 | 1,432 |
| `hevc` | 1,201 | 0 | 1,201 |
| `decode` | 1,071 | 0 | 1,071 |
| `container` | 1,069 | 0 | 1,069 |
| `cabac` | 1,063 | 0 | 1,063 |
| `parallel` | 1,061 | 0 | 1,061 |
| `encode` | 1,006 | 0 | 1,006 |
| `preview` | 941 | 21 | 963 |
| `gain_map` | 920 | 21 | 942 |
| `info` | 849 | 20 | 869 |
| `image_decoder` | 848 | 16 | 864 |
| `av1_encode` | 857 | 0 | 857 |
| `webp` | 290 | 0 | 290 |
| `webp_encode` | 166 | 0 | 166 |
| `tiff` | 152 | 0 | 152 |
| `png` | 100 | 0 | 100 |
| `jpeg_encode` | 2 | 0 | 2 |
| `jpeg` | 2 | 0 | 2 |
| **Total** | **13,004** | **104** | **13,108** |
<!-- fuzz-hours:end -->
