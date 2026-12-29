# Fuzzing

Sixteen fuzz targets run continuously on CI: **12,376+ hours** accumulated so far. They feed damaged and
random files to the parsers, decoders and encoders. A malformed file must return an `Error`, never a
panic. The crashes found are kept in `fuzz/regressions/` and replayed by the tests.

CI hours are measured from the runs of the `Fuzz` workflow, which updates this page. Local hours are
those declared with `./scripts/fuzz-hours.py --add`. How to run the targets: [COMMANDS.md](../COMMANDS.md).

<!-- fuzz-hours:start -->
| Fuzz target | CI | Local | Total |
|---|---:|---:|---:|
| `av1` | 1,346 | 25 | 1,371 |
| `hevc` | 1,139 | 0 | 1,139 |
| `decode` | 1,040 | 0 | 1,040 |
| `container` | 1,037 | 0 | 1,037 |
| `cabac` | 1,031 | 0 | 1,031 |
| `parallel` | 1,030 | 0 | 1,030 |
| `encode` | 946 | 0 | 946 |
| `preview` | 910 | 21 | 931 |
| `gain_map` | 888 | 21 | 910 |
| `info` | 817 | 20 | 837 |
| `image_decoder` | 817 | 16 | 833 |
| `av1_encode` | 825 | 0 | 825 |
| `webp` | 228 | 0 | 228 |
| `webp_encode` | 135 | 0 | 135 |
| `tiff` | 120 | 0 | 120 |
| `png` | 68 | 0 | 68 |
| **Total** | **12,376** | **104** | **12,480** |
<!-- fuzz-hours:end -->
