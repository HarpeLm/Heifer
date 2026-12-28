# Fuzzing

Sixteen fuzz targets run continuously on CI: **11,985+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,307 | 25 | 1,332 |
| `hevc` | 1,100 | 0 | 1,100 |
| `decode` | 1,020 | 0 | 1,020 |
| `container` | 1,017 | 0 | 1,017 |
| `cabac` | 1,011 | 0 | 1,011 |
| `parallel` | 1,010 | 0 | 1,010 |
| `preview` | 890 | 21 | 912 |
| `encode` | 907 | 0 | 907 |
| `gain_map` | 869 | 21 | 890 |
| `info` | 798 | 20 | 817 |
| `image_decoder` | 797 | 16 | 813 |
| `av1_encode` | 806 | 0 | 806 |
| `webp` | 189 | 0 | 189 |
| `webp_encode` | 115 | 0 | 115 |
| `tiff` | 101 | 0 | 101 |
| `png` | 48 | 0 | 48 |
| **Total** | **11,986** | **104** | **12,090** |
<!-- fuzz-hours:end -->
