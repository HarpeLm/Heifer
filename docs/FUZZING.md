# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,083+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,317 | 25 | 1,342 |
| `hevc` | 1,110 | 0 | 1,110 |
| `decode` | 1,025 | 0 | 1,025 |
| `container` | 1,022 | 0 | 1,022 |
| `cabac` | 1,016 | 0 | 1,016 |
| `parallel` | 1,015 | 0 | 1,015 |
| `encode` | 917 | 0 | 917 |
| `preview` | 895 | 21 | 916 |
| `gain_map` | 874 | 21 | 895 |
| `info` | 802 | 20 | 822 |
| `image_decoder` | 802 | 16 | 818 |
| `av1_encode` | 810 | 0 | 810 |
| `webp` | 199 | 0 | 199 |
| `webp_encode` | 120 | 0 | 120 |
| `tiff` | 106 | 0 | 106 |
| `png` | 53 | 0 | 53 |
| **Total** | **12,083** | **104** | **12,187** |
<!-- fuzz-hours:end -->
