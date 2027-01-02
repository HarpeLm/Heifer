# Fuzzing

Sixteen fuzz targets run continuously on CI: **13,344+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,424 | 25 | 1,449 |
| `hevc` | 1,234 | 0 | 1,234 |
| `decode` | 1,088 | 0 | 1,088 |
| `container` | 1,086 | 0 | 1,086 |
| `cabac` | 1,080 | 0 | 1,080 |
| `parallel` | 1,078 | 0 | 1,078 |
| `encode` | 1,023 | 0 | 1,023 |
| `preview` | 958 | 21 | 980 |
| `gain_map` | 937 | 21 | 959 |
| `info` | 866 | 20 | 886 |
| `image_decoder` | 866 | 16 | 881 |
| `av1_encode` | 874 | 0 | 874 |
| `webp` | 324 | 0 | 324 |
| `webp_encode` | 183 | 0 | 183 |
| `tiff` | 169 | 0 | 169 |
| `png` | 117 | 0 | 117 |
| `jpeg` | 19 | 0 | 19 |
| `jpeg_encode` | 19 | 0 | 19 |
| **Total** | **13,344** | **104** | **13,448** |
<!-- fuzz-hours:end -->
