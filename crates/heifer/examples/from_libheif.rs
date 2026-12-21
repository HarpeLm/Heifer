//! Side-by-side example for migrating from `libheif-rs` to `heifer`.
//!
//! Decodes the primary image to interleaved 8-bit RGBA, reads EXIF metadata, lists auxiliary
//! images, and writes a PNG through the `image` crate.
//!
//! Usage:
//! `cargo run -p heifer --example from_libheif --features image -- <in.heic> <out.png>`

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(input), Some(output), None) = (args.next(), args.next(), args.next()) else {
        return Err("usage: from_libheif <in.heic> <out.png>".into());
    };

    let bytes = std::fs::read(&input)?;

    // 1. Decode the primary image to interleaved RGBA (sRGB-converted when tagged).
    //
    // libheif-rs equivalent:
    //   let lib_heif = LibHeif::new();
    //   let ctx = HeifContext::read_from_file(&input)?;
    //   let handle = ctx.primary_image_handle()?;
    //   let image = lib_heif.decode(&handle, ColorSpace::Rgb(RgbChroma::Rgba), None)?;
    //   let plane = image.planes().interleaved.unwrap(); // RGBA bytes with `plane.stride`
    let options = heifer::Options::new().with_fallback_to_coded_color(true);
    let img = heifer::decode_srgb_rgba8(&bytes, &options)?;
    println!(
        "primary: {}x{} {}-bit alpha={}",
        img.width, img.height, img.bit_depth, img.has_alpha
    );

    // 2. Read EXIF metadata without re-decoding pixels.
    //
    // libheif-rs equivalent:
    //   let mut ids = [0; 1];
    //   if handle.metadata_block_ids(&mut ids, b"Exif") > 0 {
    //       let exif: Vec<u8> = handle.metadata(ids[0])?;
    //   }
    let meta = heifer::read_metadata(&bytes)?;
    match (&meta.exif, meta.exif_fields()) {
        (Some(raw), Some(exif)) => println!(
            "exif: {} bytes (make={}, model={})",
            raw.len(),
            exif.make().unwrap_or("-"),
            exif.model().unwrap_or("-")
        ),
        (Some(raw), None) => println!("exif: {} bytes (unparsed)", raw.len()),
        (None, _) => println!("exif: none"),
    }

    // 3. List auxiliary images (alpha, depth maps, HDR gain maps, etc.).
    //
    // libheif-rs equivalent:
    //   for id in handle.auxiliary_image_ids(None) {
    //       let aux = handle.auxiliary_image(id)?;
    //       println!("{id}: {} ({}x{})", aux.auxiliary_type()?, aux.width(), aux.height());
    //   }
    let auxiliaries = heifer::auxiliary_images(&bytes)?;
    println!("auxiliary images: {}", auxiliaries.len());
    for aux in auxiliaries {
        println!(
            "  id={:?} type={} urn={:?} {}x{} {}-bit",
            aux.id, aux.item_type, aux.urn, aux.width, aux.height, aux.bit_depth
        );
    }

    // 4. Save the interleaved RGBA buffer as PNG with the `image` crate.
    // Unlike `libheif-rs`, `heifer` returns tightly packed rows with no stride padding.
    let rgba = image::RgbaImage::from_raw(img.width, img.height, img.data)
        .ok_or("decoded RGBA buffer size does not match image dimensions")?;
    rgba.save(&output)?;
    println!("saved {output}");

    Ok(())
}
