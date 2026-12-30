# Contributing

Thanks for helping heifer. This guide covers what a good change looks like here, and how to check
it before opening a pull request.

## Scope

heifer decodes and encodes HEIC, AVIF and WebP files: still images, `.heics` and `.avis` image
sequences, and WebP animations. It is deliberately narrow:

- **Pure Rust.** No C or C++ dependency, no system library, no build script that needs one.
  `#![forbid(unsafe_code)]` is a workspace lint, and the workspace must build for
  `wasm32-unknown-unknown`.
- **HEVC, AV1 and WebP only.** VVC, AVC, JPEG-in-HEIF (but thumbnails) and JPEG 2000 are other codecs and out of scope.
  Uncompressed (`unci`) items are the one deliberate exception.
- **Additive API.** Existing public signatures do not change in a patch release. New behaviour
  goes behind a new function, an option field with a default, or a new type.
- **No panic on untrusted input.** A malformed file returns an `Error`, as described under
  "Robustness" in the README.

If a change is larger than a bug fix, open an issue first so that the design can be discussed.

## Before opening a pull request

Run the same gates as CI:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
./scripts/fetch-fixtures.sh          # tests that need real files skip when they are missing
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps
cargo build --workspace --target wasm32-unknown-unknown
```

The last command needs `rustup target add wasm32-unknown-unknown`. For a change to the HEVC
decoder, also run the conformance suite (see "Conformance" in the README) and `./scripts/random-hevc.sh`,
which compares random streams with the reference software. When its patch of the parser no longer
applies, adapt `tools/random-hevc/generator/syntax.patch`. CI also fails when the decoder runs over 1 % more
instructions than the commit in `scripts/speed-reference.txt`: see `scripts/speed-check.sh`. For a change to the
HEVC encoder, have the reference software read its streams with `scripts/hm-as-ffmpeg.sh`. For a change to the
AV1 decoder, fuzz it with `./scripts/fuzz.sh 15m av1`, and compare its output with dav1d's by
setting `HEIFER_DAV1D` to a `dav1d` binary before running the tests (the tests that need it skip
without it). For a change to the WebP codecs, have `cwebp`, `dwebp`, `webpinfo` and `webpmux` in the
`PATH`: their tests compare with these and skip without them. For a change to a parser, fuzz the affected target with
`./scripts/fuzz.sh 30m <target>` (nightly toolchain and `cargo install cargo-fuzz`).

## Crates and features

Each codec lives in its own crates, one for decoding and one for encoding (`heifer-hevc-dec`,
`heifer-hevc-enc`, `heifer-av1-dec`, `heifer-av1-enc`, `heifer-webp-dec`, `heifer-webp-enc`), except `heifer-jpeg`, `heifer-tiff` and `heifer-png`, which do both, the last two with the Deflate code of `heifer-deflate`. Types that every codec shares and that need
no codec (`Image`, `Sample`, `DecodeControl`) live in `heifer-core`, which has no dependencies.
`heifer` ties them together, and each codec crate is an optional dependency behind its own feature:

- the decoder feature is named after the format (`heic`, `avif`, `webp`, `tiff`, `png`);
- the encoder feature adds `-encoder` and enables the decoder feature (`avif-encoder`,
  `webp-encoder`, `tiff-encoder`, `png-encoder`; `encoder` is the older HEIC name and stays for compatibility);
- a new codec is off by default until it has been fuzzed and released once;
- every codec crate gets `opt-level = 3` under `[profile.dev.package.<crate>]` in the workspace
  `Cargo.toml`, so that debug builds and tests stay fast.

CI checks each feature on its own (`--no-default-features --features <feature>`): add the new
feature to that job.

## Tests

- Put unit tests next to the code, in a `#[cfg(test)] mod tests`.
- Put end-to-end tests in `crates/heifer/tests/`. Build synthetic files with the encoder when you
  can; do not commit sample photos.
- Test the failure path as well: truncated input, impossible sizes, unsupported colour spaces.
- A decoder change should say what it was compared against (a conformance hash, ffmpeg, ImageIO,
  littleCMS) and the observed difference.
- A test that needs a file from `scripts/fetch-fixtures.sh` must skip, not fail, when it is
  missing, like the existing tests do.

## Style

- `rustfmt` and `clippy` decide formatting and lints. Do not add `#[allow]` without a comment
  saying why.
- Public items need a doc comment: `missing_docs` warns and `cargo doc` runs with `-D warnings` in
  CI.
- Comments explain why a value or an order is what it is (a specification clause, a decoder
  quirk), not what the next line does.
- The decode path is performance-sensitive: keep allocations out of per-pixel loops and mention
  any measured change in the pull request.

## Commits and changelog

- Keep commits focused. Use an imperative subject line ("Fix ...", "Add ...") and a body that
  explains the behaviour change and how it was validated.
- User-visible changes go under `## Unreleased` in `CHANGELOG.md`, in the style of the existing
  entries.
- Update `README.md` or `docs/MIGRATION.md` when a limitation or an API changes.

## Releases

`heifer`, the CLI and `heifer-js` share the version of the release. Every other crate has its own
version, which only advances when the crate, or one it uses, changes. A release is a single tag,
`vX.Y.Z`, and nothing is published by hand, except the first version of a new crate: crates.io
accepts trusted publishing only for a crate that exists.

1. **Prepare the version commit.** Update the version everywhere it is repeated:
   - root `Cargo.toml`: `workspace.package.version`;
   - for each other crate that changed: `version` in its `Cargo.toml`, and its `=X.Y.Z` constraint
     under `[workspace.dependencies]` in the root one. `./scripts/check-versions.sh` finds those
     that were forgotten;
   - `crates/heifer-cli/Cargo.toml`: the version of `heifer`;
   - `npm/package.json` (the workflow also sets it from the workspace version);
   - `CHANGELOG.md`: turn `## Unreleased` into `## X.Y.Z - YYYY-MM-DD`.

   Run `cargo test --workspace --all-features` after the bump: the exact `=` constraints make a
   missed line fail immediately.
2. **Tag and push.**

   ```sh
   git checkout main && git pull --ff-only
   git tag -a vX.Y.Z -m "heifer X.Y.Z"
   git push origin vX.Y.Z
   ```

   Never tag an individual crate, and never move or delete a tag once a workflow has run.
3. **Watch the two workflows.**
   - `Release` (`.github/workflows/release.yml`, generated by cargo-dist from
     `dist-workspace.toml`; change that file and let `dist` regenerate the workflow instead of
     editing it by hand) builds the CLI archives and installers for the six targets, creates
     the GitHub release, publishes the crates that have a new version to crates.io in dependency order
     (`heifer-core`, `heifer-isobmff`, `heifer-hevc-dec`, `heifer-av1-dec`, `heifer-webp-dec`,
     `heifer-deflate`, `heifer-jpeg`, `heifer-tiff`, `heifer-png`, `heifer-hevc-enc`, `heifer-av1-enc`, `heifer-webp-enc`, `heifer`, `heifer-cli`) with
     crates.io trusted publishing (OIDC, `rust-lang/crates-io-auth-action`), and publishes
     `@harpelm/heifer-cli` to npm with the `NPM_TOKEN` secret.
   - `Publish heifer-js` (`.github/workflows/publish-npm.yml`) builds the wasm package, refuses a
     tag that does not match the workspace version, skips when `heifer-js@X.Y.Z` is already on
     npm, and publishes with npm trusted publishing (OIDC, environment `npm`, no stored token).
     The npm package settings must trust this workflow: repository `memsafe-codecs/Heifer`, workflow
     `publish-npm.yml`, environment `npm`, permission `npm publish`. Only the package owner can
     change that.
4. **Verify.**

   ```sh
   cargo info heifer
   npm view heifer-js version
   npm view @harpelm/heifer-cli version
   gh release view vX.Y.Z
   ```

   Also confirm that every crate's docs.rs build succeeded and that the published `heifer`
   metadata (description, features, keywords) looks right.

Both publish jobs skip a version that already exists on the registry. If one step fails after
another succeeded, fix the cause and use **Re-run failed jobs** on the same run
(`gh run rerun <run-id> --failed`); do not publish a new tag just to retry. If the code itself
is wrong once a crate is out, fix it and tag a patch release.

The release steps and copy-paste commands are also in [COMMANDS.md](COMMANDS.md).

## Security

Do not open a public issue for a vulnerability. Follow [SECURITY.md](SECURITY.md).

## License

Contributions are accepted under the project's dual MIT OR Apache-2.0 license, without additional
terms.
