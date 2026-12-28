# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,181+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,326 | 25 | 1,352 |
| `hevc` | 1,119 | 0 | 1,119 |
| `decode` | 1,030 | 0 | 1,030 |
| `container` | 1,027 | 0 | 1,027 |
| `cabac` | 1,021 | 0 | 1,021 |
| `parallel` | 1,020 | 0 | 1,020 |
| `encode` | 926 | 0 | 926 |
| `preview` | 900 | 21 | 921 |
| `gain_map` | 879 | 21 | 900 |
| `info` | 807 | 20 | 827 |
| `image_decoder` | 807 | 16 | 823 |
| `av1_encode` | 815 | 0 | 815 |
| `webp` | 208 | 0 | 208 |
| `webp_encode` | 125 | 0 | 125 |
| `tiff` | 111 | 0 | 111 |
| `png` | 58 | 0 | 58 |
| **Total** | **12,181** | **104** | **12,285** |
<!-- fuzz-hours:end -->
