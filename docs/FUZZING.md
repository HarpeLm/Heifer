# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,650+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,373 | 25 | 1,399 |
| `hevc` | 1,166 | 0 | 1,166 |
| `decode` | 1,054 | 0 | 1,054 |
| `container` | 1,051 | 0 | 1,051 |
| `cabac` | 1,045 | 0 | 1,045 |
| `parallel` | 1,044 | 0 | 1,044 |
| `encode` | 973 | 0 | 973 |
| `preview` | 923 | 21 | 945 |
| `gain_map` | 902 | 21 | 924 |
| `info` | 831 | 20 | 851 |
| `image_decoder` | 830 | 16 | 846 |
| `av1_encode` | 839 | 0 | 839 |
| `webp` | 255 | 0 | 255 |
| `webp_encode` | 149 | 0 | 149 |
| `tiff` | 134 | 0 | 134 |
| `png` | 82 | 0 | 82 |
| **Total** | **12,650** | **104** | **12,754** |
<!-- fuzz-hours:end -->
