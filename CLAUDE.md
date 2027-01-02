# heifer

Pure, safe Rust HEIC/HEIF/AVIF decoder and encoder. Details and rules: `CONTRIBUTING.md`, `README.md`. Copy-paste commands: `COMMANDS.md`.

## Layout

- `crates/heifer-core`: types shared by the codecs (`Image`, `Sample`, `DecodeControl`), no dependencies.
- `crates/heifer-isobmff`: HEIF/ISOBMFF container parser (boxes, items, properties).
- `crates/heifer-hevc-dec` / `heifer-hevc-enc`: HEVC decoder and encoder.
- `crates/heifer-av1-dec` / `heifer-av1-enc`: AV1 decoder and encoder (AVIF).
- `crates/heifer-webp-dec` / `heifer-webp-enc`: WebP decoder and encoder. `crates/heifer-tiff`: TIFF, both. `crates/heifer-jpeg`: JPEG, both. `crates/heifer-png`: PNG and APNG, both. `crates/heifer-deflate`: Deflate for these two.
- `crates/heifer`: public API, colour conversion, `image` integration. `crates/heifer-cli`: CLI.
- `fuzz/`: cargo-fuzz targets; `scripts/`: fixtures, conformance, fuzzing, benchmarks.

## Commands (same gates as CI)

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo clippy -p heifer --no-default-features --features heic --all-targets -- -D warnings   # decode-only build
cargo clippy -p heifer --no-default-features --features avif --all-targets -- -D warnings   # without HEVC
cargo clippy -p heifer --no-default-features --features avif-encoder --all-targets -- -D warnings   # AVIF encoder
./scripts/feature-crates.sh | diff -u scripts/feature-crates.txt -   # crates that each feature brings in
./scripts/fetch-fixtures.sh            # tests needing real files skip when missing
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps
cargo build --workspace --target wasm32-unknown-unknown
./scripts/fuzz.sh 30m <target>         # after touching a parser
```

## Never

- Add C/C++ dependencies, build scripts needing system libs, or `unsafe` (workspace forbids it).
- Panic on untrusted input: malformed files return an `Error`.
- Change an existing public signature in a patch release (API is additive).
- Commit sample photos, `.DS_Store` or `repomix-*.xml`.
- Add `#[allow(...)]` without a comment saying why; leave a public item without a doc comment.
- Batch files in one commit: one commit (and push) per file.
- Mention Claude or add a Co-Authored-By trailer in commits or PRs.

## Speed work

Read `docs/PERF_DEAD_ENDS.md` before trying anything: what it lists failed already, and is only tried again
when its last column says so, or for a new reason. Add a line to it for each change you undo, the same day.

## Hooks (`.claude/hooks/`)

`fmt.sh` runs rustfmt after each edit, `git-guard.sh` enforces the git rules above,
`clippy-stop.sh` runs clippy on touched crates before a turn ends.
