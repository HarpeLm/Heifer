# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,966+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,405 | 25 | 1,430 |
| `hevc` | 1,198 | 0 | 1,198 |
| `decode` | 1,069 | 0 | 1,069 |
| `container` | 1,067 | 0 | 1,067 |
| `cabac` | 1,061 | 0 | 1,061 |
| `parallel` | 1,059 | 0 | 1,059 |
| `encode` | 1,004 | 0 | 1,004 |
| `preview` | 939 | 21 | 961 |
| `gain_map` | 918 | 21 | 940 |
| `info` | 847 | 20 | 867 |
| `image_decoder` | 847 | 16 | 862 |
| `av1_encode` | 855 | 0 | 855 |
| `webp` | 286 | 0 | 286 |
| `webp_encode` | 164 | 0 | 164 |
| `tiff` | 150 | 0 | 150 |
| `png` | 98 | 0 | 98 |
| **Total** | **12,966** | **104** | **13,070** |
<!-- fuzz-hours:end -->
