# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,473+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,356 | 25 | 1,381 |
| `hevc` | 1,149 | 0 | 1,149 |
| `decode` | 1,045 | 0 | 1,045 |
| `container` | 1,042 | 0 | 1,042 |
| `cabac` | 1,036 | 0 | 1,036 |
| `parallel` | 1,035 | 0 | 1,035 |
| `encode` | 956 | 0 | 956 |
| `preview` | 914 | 21 | 936 |
| `gain_map` | 893 | 21 | 915 |
| `info` | 822 | 20 | 842 |
| `image_decoder` | 822 | 16 | 837 |
| `av1_encode` | 830 | 0 | 830 |
| `webp` | 238 | 0 | 238 |
| `webp_encode` | 140 | 0 | 140 |
| `tiff` | 125 | 0 | 125 |
| `png` | 73 | 0 | 73 |
| **Total** | **12,474** | **104** | **12,578** |
<!-- fuzz-hours:end -->
