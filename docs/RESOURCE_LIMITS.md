# Resource limits

Heifer decodes untrusted files. Applications handling uploads should configure limits rather than
relying only on process-level memory protection.

## Defaults

`Options::new()` uses:

- all available cores for parallel tile or sequence work;
- a maximum of `2^28` pixels (268,435,456, approximately a 16,384 × 16,384 canvas);
- no additional byte budget beyond the pixel limit;
- strict colour conversion, returning an error for an unsupported ICC or `nclx` conversion.

The pixel limit is not a complete peak-memory guarantee. Derived images, codec scratch buffers,
decoded alpha or gain-map images, and parallel workers can require additional memory.

## Recommended server configuration

For a service processing one upload at a time, start with an application-specific pixel and byte
budget, and use one decoding thread when a strict peak-RAM limit matters:

```rust
let options = heifer::Options::new()
    .with_max_pixels(50_000_000)
    .with_max_memory_bytes(512 * 1024 * 1024)
    .with_max_threads(1);
let image = heifer::decode_with_options(&bytes, &options)?;
```

`max_memory_bytes` limits the decoded output and derived-image pixel buffers that are held
together: 4 bytes per pixel in 8-bit RGBA and 8 in 16-bit, so 512 MiB are enough for a photo of 48
megapixels at 16 bits. It applies across single images, grids (with or without alpha),
`decode_all` (cumulative held images), `decode_hdr` / `decode_hdr_reader` (accounting for the
linear RGB buffer alongside the decoded image), and sequences (both full iteration and single-frame
random access). Overlays add their layers, separate alpha planes their size, and rotations of
single pictures a second copy. Image sequences, WebP, TIFF and PNG images count three times their
size. Internal codec scratch space, the DPB, parallel workers and the operating system still need
headroom, so leave a margin below the process limit, pair with `with_max_threads(1)` for strict
peak-RAM control, and avoid running many unconstrained decodes concurrently.

With several threads, HEVC videos have several pictures decoded at once, which takes more memory: on
ten threads, 0.3 GB for 1920x1080 and 1 GB for 3840x2160 in 10 bits. With a `max_memory_bytes`, only
as many as it has room for are, down to one.

An image over `max_pixels` or `max_memory_bytes` gives `Error::LimitExceeded`: the file can be
valid, unlike with `Error::Invalid`. It can still be shown with a region or a preview, below.

## Large grids and previews

Use `decode_preview` / `decode_reader_preview_rgba8` or `decode_region` / `decode_reader_region`
for large camera grids, including transparent and nested grids, when the application does not need
the full canvas. These APIs skip unnecessary tiles and preserve partial reading on `Read + Seek`
inputs while bounding their output and coded-data work by the configured options.

The detailed hostile-input bounds, including derived-image walks, alpha, gain maps and sequences,
are maintained in [SECURITY.md](../SECURITY.md). Keep that document authoritative when changing a
limit in code.
