# Fuzzing

Sixteen fuzz targets run continuously on CI: **11,790+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,287 | 25 | 1,313 |
| `hevc` | 1,080 | 0 | 1,080 |
| `decode` | 1,011 | 0 | 1,011 |
| `container` | 1,008 | 0 | 1,008 |
| `cabac` | 1,002 | 0 | 1,002 |
| `parallel` | 1,001 | 0 | 1,001 |
| `preview` | 880 | 21 | 902 |
| `encode` | 887 | 0 | 887 |
| `gain_map` | 859 | 21 | 881 |
| `info` | 788 | 20 | 808 |
| `image_decoder` | 787 | 16 | 803 |
| `av1_encode` | 796 | 0 | 796 |
| `webp` | 169 | 0 | 169 |
| `webp_encode` | 106 | 0 | 106 |
| `tiff` | 91 | 0 | 91 |
| `png` | 39 | 0 | 39 |
| **Total** | **11,790** | **104** | **11,894** |
<!-- fuzz-hours:end -->
