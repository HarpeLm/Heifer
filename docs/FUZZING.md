# Fuzzing

Sixteen fuzz targets run continuously on CI: **11,888+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,297 | 25 | 1,323 |
| `hevc` | 1,090 | 0 | 1,090 |
| `decode` | 1,015 | 0 | 1,015 |
| `container` | 1,012 | 0 | 1,012 |
| `cabac` | 1,006 | 0 | 1,006 |
| `parallel` | 1,006 | 0 | 1,006 |
| `preview` | 885 | 21 | 907 |
| `encode` | 897 | 0 | 897 |
| `gain_map` | 864 | 21 | 885 |
| `info` | 793 | 20 | 813 |
| `image_decoder` | 792 | 16 | 808 |
| `av1_encode` | 801 | 0 | 801 |
| `webp` | 179 | 0 | 179 |
| `webp_encode` | 110 | 0 | 110 |
| `tiff` | 96 | 0 | 96 |
| `png` | 44 | 0 | 44 |
| **Total** | **11,888** | **104** | **11,992** |
<!-- fuzz-hours:end -->
