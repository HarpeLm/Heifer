# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,859+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,394 | 25 | 1,419 |
| `hevc` | 1,187 | 0 | 1,187 |
| `decode` | 1,064 | 0 | 1,064 |
| `container` | 1,061 | 0 | 1,061 |
| `cabac` | 1,055 | 0 | 1,055 |
| `parallel` | 1,053 | 0 | 1,053 |
| `encode` | 993 | 0 | 993 |
| `preview` | 934 | 21 | 956 |
| `gain_map` | 913 | 21 | 934 |
| `info` | 842 | 20 | 861 |
| `image_decoder` | 841 | 16 | 857 |
| `av1_encode` | 850 | 0 | 850 |
| `webp` | 276 | 0 | 276 |
| `webp_encode` | 158 | 0 | 158 |
| `tiff` | 145 | 0 | 145 |
| `png` | 92 | 0 | 92 |
| **Total** | **12,859** | **104** | **12,963** |
<!-- fuzz-hours:end -->
