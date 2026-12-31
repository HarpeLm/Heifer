# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,956+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,404 | 25 | 1,429 |
| `hevc` | 1,197 | 0 | 1,197 |
| `decode` | 1,069 | 0 | 1,069 |
| `container` | 1,066 | 0 | 1,066 |
| `cabac` | 1,060 | 0 | 1,060 |
| `parallel` | 1,058 | 0 | 1,058 |
| `encode` | 1,003 | 0 | 1,003 |
| `preview` | 939 | 21 | 960 |
| `gain_map` | 918 | 21 | 939 |
| `info` | 847 | 20 | 866 |
| `image_decoder` | 846 | 16 | 862 |
| `av1_encode` | 854 | 0 | 854 |
| `webp` | 286 | 0 | 286 |
| `webp_encode` | 163 | 0 | 163 |
| `tiff` | 150 | 0 | 150 |
| `png` | 97 | 0 | 97 |
| **Total** | **12,957** | **104** | **13,061** |
<!-- fuzz-hours:end -->
