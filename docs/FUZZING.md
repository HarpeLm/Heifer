# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,278+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,336 | 25 | 1,362 |
| `hevc` | 1,129 | 0 | 1,129 |
| `decode` | 1,035 | 0 | 1,035 |
| `container` | 1,032 | 0 | 1,032 |
| `cabac` | 1,026 | 0 | 1,026 |
| `parallel` | 1,025 | 0 | 1,025 |
| `encode` | 936 | 0 | 936 |
| `preview` | 905 | 21 | 926 |
| `gain_map` | 884 | 21 | 905 |
| `info` | 812 | 20 | 832 |
| `image_decoder` | 812 | 16 | 828 |
| `av1_encode` | 820 | 0 | 820 |
| `webp` | 218 | 0 | 218 |
| `webp_encode` | 130 | 0 | 130 |
| `tiff` | 116 | 0 | 116 |
| `png` | 63 | 0 | 63 |
| **Total** | **12,279** | **104** | **12,383** |
<!-- fuzz-hours:end -->
