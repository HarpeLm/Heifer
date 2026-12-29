# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,571+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,365 | 25 | 1,391 |
| `hevc` | 1,158 | 0 | 1,158 |
| `decode` | 1,050 | 0 | 1,050 |
| `container` | 1,047 | 0 | 1,047 |
| `cabac` | 1,041 | 0 | 1,041 |
| `parallel` | 1,040 | 0 | 1,040 |
| `encode` | 965 | 0 | 965 |
| `preview` | 919 | 21 | 941 |
| `gain_map` | 898 | 21 | 920 |
| `info` | 827 | 20 | 847 |
| `image_decoder` | 826 | 16 | 842 |
| `av1_encode` | 835 | 0 | 835 |
| `webp` | 247 | 0 | 247 |
| `webp_encode` | 145 | 0 | 145 |
| `tiff` | 130 | 0 | 130 |
| `png` | 78 | 0 | 78 |
| **Total** | **12,572** | **104** | **12,676** |
<!-- fuzz-hours:end -->
