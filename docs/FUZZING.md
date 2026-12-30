# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,761+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,384 | 25 | 1,409 |
| `hevc` | 1,177 | 0 | 1,177 |
| `decode` | 1,059 | 0 | 1,059 |
| `container` | 1,057 | 0 | 1,057 |
| `cabac` | 1,051 | 0 | 1,051 |
| `parallel` | 1,048 | 0 | 1,048 |
| `encode` | 984 | 0 | 984 |
| `preview` | 929 | 21 | 951 |
| `gain_map` | 908 | 21 | 929 |
| `info` | 837 | 20 | 857 |
| `image_decoder` | 836 | 16 | 852 |
| `av1_encode` | 845 | 0 | 845 |
| `webp` | 266 | 0 | 266 |
| `webp_encode` | 154 | 0 | 154 |
| `tiff` | 140 | 0 | 140 |
| `png` | 88 | 0 | 88 |
| **Total** | **12,762** | **104** | **12,866** |
<!-- fuzz-hours:end -->
