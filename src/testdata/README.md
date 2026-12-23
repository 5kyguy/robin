# Test fixtures

- `flat_red_64.heic`, `libheif_grid.heic`, `libheif_1024.heic`: copied
  unchanged from the `testdata/` directory of the
  [`heif-oxide`](https://github.com/dan335/heif-oxide) crate 0.4.0
  (crates.io), which is licensed **MIT OR Apache-2.0**. `libheif_grid.heic`
  is a grid of tiles with EXIF Orientation 6 written as an `irot`
  rotation and a small embedded thumbnail.
- `cmyk.jpg`: a CMYK JPEG used by the tile decoder tests.
