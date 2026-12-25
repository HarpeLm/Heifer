# Test files

All made for these tests from formulas: no photos.

- `cmyk_444.jpg`, `cmyk_420_progressive.jpg`: 29x19 pixels, CMYK with an Adobe marker, written by
  Pillow 13.0.0. The `.raw` files are the samples that Pillow decodes: 0 for no ink.
- `metadata.jpg`: EXIF, XMP, extended XMP, ICC and IPTC data, some in several segments, put into a file
  of `cjpeg` byte by byte.
- The others: files of `cjpeg` (libjpeg-turbo 2.1.5), with the options that their names say.

They are also the first inputs of the `jpeg` fuzz target.
