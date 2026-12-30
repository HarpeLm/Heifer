# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,663+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,374 | 25 | 1,400 |
| `hevc` | 1,167 | 0 | 1,167 |
| `decode` | 1,054 | 0 | 1,054 |
| `container` | 1,052 | 0 | 1,052 |
| `cabac` | 1,046 | 0 | 1,046 |
| `parallel` | 1,044 | 0 | 1,044 |
| `encode` | 974 | 0 | 974 |
| `preview` | 924 | 21 | 946 |
| `gain_map` | 903 | 21 | 925 |
| `info` | 832 | 20 | 852 |
| `image_decoder` | 831 | 16 | 847 |
| `av1_encode` | 840 | 0 | 840 |
| `webp` | 256 | 0 | 256 |
| `webp_encode` | 149 | 0 | 149 |
| `tiff` | 135 | 0 | 135 |
| `png` | 83 | 0 | 83 |
| **Total** | **12,664** | **104** | **12,768** |
<!-- fuzz-hours:end -->
