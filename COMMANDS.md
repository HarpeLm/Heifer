# Commands

Copy-paste commands for working on heifer. Run them from the repository root.
Rules and context: [CONTRIBUTING.md](CONTRIBUTING.md).

## Before every push (the CI gates)

```bash
cargo fmt --all
```

```bash
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

```bash
# Decode-only builds, without the encoder: what downstream decoders depend on.
cargo clippy -p heifer --no-default-features --features heic --all-targets -- -D warnings
cargo clippy -p heifer --no-default-features --features avif --all-targets -- -D warnings
cargo clippy -p heifer --no-default-features --features avif-encoder --all-targets -- -D warnings
cargo clippy -p heifer --no-default-features --features webp --all-targets -- -D warnings
cargo clippy -p heifer --no-default-features --features webp-encoder --all-targets -- -D warnings
cargo clippy -p heifer --no-default-features --features tiff --all-targets -- -D warnings
cargo clippy -p heifer --no-default-features --features tiff-encoder --all-targets -- -D warnings
cargo clippy -p heifer --no-default-features --features png --all-targets -- -D warnings
cargo clippy -p heifer --no-default-features --features png-encoder --all-targets -- -D warnings
cargo clippy -p heifer --no-default-features --features jpeg --all-targets -- -D warnings
cargo clippy -p heifer --no-default-features --features heic,image --all-targets -- -D warnings
```

```bash
# The crates that each feature brings in. After a change that is meant, write the output to the file.
./scripts/feature-crates.sh | diff -u scripts/feature-crates.txt -
```

```bash
./scripts/fetch-fixtures.sh   # once: tests that need real files skip when they are missing
```

```bash
cargo test --workspace --all-features
```

```bash
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps
```

```bash
rustup target add wasm32-unknown-unknown   # once
cargo build --workspace --target wasm32-unknown-unknown
```

All of it in one line:

```bash
cargo fmt --all --check && cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo clippy -p heifer --no-default-features --all-targets -- -D warnings && cargo test --workspace --all-features && RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps && cargo build --workspace --target wasm32-unknown-unknown
```

## Targeted tests

```bash
cargo test -p heifer-av1-dec --test av1_streams       # small AV1 streams vs aomdec
cargo test -p heifer-av1-dec --test dav1d_corpus      # AV1 items vs dav1d
cargo test -p heifer --test dav1d_rgb                 # AVIF after RGB conversion vs dav1d
cargo test -p heifer-webp-dec -p heifer-webp-enc      # WebP codecs vs cwebp and dwebp
cargo test -p heifer --test decode <test_name>        # one end-to-end decode test
cargo test -p heifer-hevc-dec --test fuzz_regressions # replay saved HEVC fuzz crashes
cargo test -p heifer-isobmff                          # container parser
```

## Fuzzing and regressions

```bash
rustup toolchain install nightly && cargo install cargo-fuzz   # once
./scripts/fetch-fuzz-corpus.sh                                 # once: libheif seeds
ls fuzz/fuzz_targets                                           # target names
```

```bash
./scripts/fuzz.sh 30m <target>   # after touching a parser
./scripts/fuzz.sh 8h             # every target, all cores
```

A crash lands in `fuzz/artifacts/<target>/`. Replay it, shrink it, then keep it:

```bash
cd fuzz && cargo +nightly fuzz run <target> artifacts/<target>/<crash-file>
cd fuzz && cargo +nightly fuzz tmin <target> artifacts/<target>/<crash-file>
cp fuzz/artifacts/<target>/<minimized-file> fuzz/regressions/<target>/
```

Count a session run on your machine or a VPS in docs/FUZZING.md (Local column; the badge
counts CI only), then commit the two files:

```bash
./scripts/fuzz-hours.py --add <target> <hours>   # e.g. --add hevc 8 after ./scripts/fuzz.sh 8h hevc
git add -- docs/fuzz-stats.json && git commit -m "chore(fuzz): add local fuzzing hours" -- docs/fuzz-stats.json && git push
git add -- docs/FUZZING.md && git commit -m "docs: update fuzzing hours table" -- docs/FUZZING.md && git push
```

`./scripts/fuzz.sh 8h` without a target runs every target in parallel for 8 hours: add 8 to each.

```bash
for t in $(ls fuzz/fuzz_targets | sed 's/\.rs$//'); do ./scripts/fuzz-hours.py --add "$t" 8; done
```

Files in `fuzz/regressions/` seed `scripts/fuzz.sh` and are replayed by tests
(`heifer-hevc-dec/tests/fuzz_regressions.rs`, `heifer/tests/sequence.rs`).

## Conformance

```bash
# HEVC: reference MD5s, then byte comparison with ffmpeg.
./scripts/fetch-conformance.sh   # about 195 MB from itu.int
cargo test --release -p heifer-hevc-dec --test conformance
cargo build --release -p heifer-hevc-dec --example decode
./scripts/conformance.py         # optional filter: ./scripts/conformance.py <name>
```

```bash
# HEVC: new random streams against HM, the reference software, which it builds (cmake).
./scripts/random-hevc.sh              # 2000 streams
./scripts/random-hevc.sh 30000 5000   # 30000 streams, from seed 5000 on
# What the encoder writes, read by the same HM: recorded pictures, sequences and 20000 random ones.
HEIFER_FFMPEG=$PWD/scripts/hm-as-ffmpeg.sh HEIFER_RANDOM="20000 0" \
  cargo test --release -p heifer-hevc-enc --test corpus
```

```bash
# HEVC: instructions counted with valgrind, against the commit of scripts/speed-reference.txt (Linux).
./scripts/speed-check.sh
```

```bash
# 1519 pictures read, 3700 encoded: the same results on every system.
./scripts/fetch-corpus.sh        # about 240 MB from GitHub
cargo test --release -p heifer -p heifer-hevc-enc --all-features --test corpus
# HEIFER_FFMPEG=$(command -v ffmpeg) also checks that ffmpeg decodes what we encode.
# After a change that is meant to change results, HEIFER_WRITE_CORPUS=1 records them again.
```

```bash
# Regenerate the small AV1 test streams (needs ffmpeg, aomenc, aomdec).
./scripts/make-av1-streams.sh
```

## Benchmarks (idle machine: no fuzzing, no build)

```bash
./scripts/fetch-real.sh
cargo build --release -p heifer --example bench
./scripts/bench.py               # writes docs/benchmark.json
```

## CLI and demo

```bash
cargo run --release -p heifer-cli -- IMG_1234.heic photo.jpg
cargo run --release -p heifer-cli -- info IMG_1234.heic
cargo run --release -p heifer-cli -- *.HEIC --to png -o out
cargo run --release -p heifer-cli -- --help
```

```bash
./scripts/build-demo.sh && python3 -m http.server -d demo/web 8000
```

npm package `heifer-js` (`npm/`):

```bash
./scripts/build-npm.sh && (cd npm && npm test)
```

## Git and releases

```bash
# One commit and push per file (git-guard blocks add -A, commit -a, push -f).
git add -- <file> && git commit -m "type(scope): message" -- <file> && git push
```

```bash
git pull --rebase --autostash origin main   # push rejected because main moved
```

```bash
gh run list --limit 5   # latest CI runs
gh run watch            # follow a run live
```

```bash
gh run list --workflow release.yml --limit 5
gh run list --workflow publish-npm.yml --limit 5
```

### Release

`heifer`, the CLI and `heifer-js` share one version; the other crates get a new one only when they
change. One tag releases everything. Details in
[CONTRIBUTING.md](CONTRIBUTING.md#releases).

```bash
# 1. Bump the version: root Cargo.toml (workspace.package.version), npm/package.json, and
#    CHANGELOG.md (Unreleased -> X.Y.Z - date). For each other crate that changed, its
#    Cargo.toml and its "=X.Y.Z" constraint in the root Cargo.toml. Then check:
./scripts/check-versions.sh
cargo test --workspace --all-features
git add -- Cargo.toml && git commit -m "chore(release): X.Y.Z" -- Cargo.toml && git push
git add -- npm/package.json && git commit -m "chore(release): X.Y.Z" -- npm/package.json && git push
git add -- CHANGELOG.md && git commit -m "docs(changelog): X.Y.Z" -- CHANGELOG.md && git push
```

```bash
# 2. Tag main and push the tag.
git checkout main && git pull --ff-only
git tag -a vX.Y.Z -m "X.Y.Z — what changed" && git push origin vX.Y.Z
```

```bash
# 3. Watch: Release (GitHub release, CLI archives, crates.io, @harpelm/heifer-cli)
#    and Publish heifer-js (npm OIDC).
gh run list --workflow release.yml --limit 1 --json databaseId,status,url --jq '.[0]'
gh run list --workflow publish-npm.yml --limit 1 --json databaseId,status,url --jq '.[0]'
gh run watch <run-id> -R memsafe-codecs/Heifer --exit-status
```

```bash
# 4. Verify crates.io, npm, GitHub release and docs.rs.
cargo info heifer
npm view heifer-js version
npm view @harpelm/heifer-cli version
gh release view vX.Y.Z
```

```bash
# 5. Retry a failed step: both publish jobs skip versions already on the registry,
#    so re-running failed jobs on the same run is safe.
gh run rerun <run-id> --failed
```

```bash
# Optional: publish heifer-js without a tag (same version-skip logic).
gh workflow run publish-npm.yml --ref main
```
