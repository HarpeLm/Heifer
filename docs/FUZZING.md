# Fuzzing

Sixteen fuzz targets run continuously on CI: **11,605+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,269 | 25 | 1,294 |
| `hevc` | 1,062 | 0 | 1,062 |
| `decode` | 1,001 | 0 | 1,001 |
| `container` | 998 | 0 | 998 |
| `cabac` | 992 | 0 | 992 |
| `parallel` | 991 | 0 | 991 |
| `preview` | 871 | 21 | 892 |
| `gain_map` | 850 | 21 | 871 |
| `encode` | 869 | 0 | 869 |
| `info` | 779 | 20 | 798 |
| `image_decoder` | 778 | 16 | 794 |
| `av1_encode` | 787 | 0 | 787 |
| `webp` | 151 | 0 | 151 |
| `webp_encode` | 96 | 0 | 96 |
| `tiff` | 82 | 0 | 82 |
| `png` | 29 | 0 | 29 |
| **Total** | **11,605** | **104** | **11,709** |
<!-- fuzz-hours:end -->
