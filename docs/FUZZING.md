# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,982+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,405 | 25 | 1,431 |
| `hevc` | 1,199 | 0 | 1,199 |
| `decode` | 1,070 | 0 | 1,070 |
| `container` | 1,068 | 0 | 1,068 |
| `cabac` | 1,062 | 0 | 1,062 |
| `parallel` | 1,060 | 0 | 1,060 |
| `encode` | 1,005 | 0 | 1,005 |
| `preview` | 940 | 21 | 962 |
| `gain_map` | 919 | 21 | 941 |
| `info` | 848 | 20 | 868 |
| `image_decoder` | 847 | 16 | 863 |
| `av1_encode` | 856 | 0 | 856 |
| `webp` | 288 | 0 | 288 |
| `webp_encode` | 165 | 0 | 165 |
| `tiff` | 151 | 0 | 151 |
| `png` | 99 | 0 | 99 |
| `jpeg` | 1 | 0 | 1 |
| `jpeg_encode` | 1 | 0 | 1 |
| **Total** | **12,983** | **104** | **13,087** |
<!-- fuzz-hours:end -->
