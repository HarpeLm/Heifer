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
megapixels at 16 bits. Overlays add their layers, separate alpha planes their size, and rotations
of single pictures a second copy. Image sequences, WebP, TIFF and PNG images count three times
their size. Internal codec scratch space and the operating system still need headroom, so leave a
margin below the process limit and avoid running many unconstrained decodes concurrently.

An image over `max_pixels` or `max_memory_bytes` gives `Error::LimitExceeded`: the file can be
valid, unlike with `Error::Invalid`. It can still be shown with a region or a preview, below.

## Large grids and previews

Use `decode_preview` or `decode_region` for large camera grids, with or without alpha, when the
application does not need the full canvas. These APIs avoid materialising unnecessary tiles, but their output and coded-data
work are still bounded by the configured options.

The detailed hostile-input bounds, including derived-image walks, alpha, gain maps and sequences,
are maintained in [SECURITY.md](../SECURITY.md). Keep that document authoritative when changing a
limit in code.
