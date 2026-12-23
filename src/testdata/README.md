# Test fixtures

- `flat_red_64.heic`, `libheif_grid.heic`, `libheif_1024.heic`: copied
  unchanged from the `testdata/` directory of the
  [`heif-oxide`](https://github.com/dan335/heif-oxide) crate 0.4.0
  (crates.io), which is licensed **MIT OR Apache-2.0**. `libheif_grid.heic`
  is a grid of tiles with EXIF Orientation 6 written as an `irot`
  rotation and a small embedded thumbnail.
- `cmyk.jpg`: a CMYK JPEG used by the tile decoder tests.
- `preview.dng`, `oriented.dng`, `nopreview.dng`: tiny synthetic DNGs
  written from scratch by a small Python script, using only Python and Pillow for the JPEG preview. Each is a
  little-endian TIFF/DNG: IFD0 holds a 64x48 16-bit RGGB Bayer image
  plus the DNG version, colour matrix and level tags rawler needs to
  recognise it. `preview.dng` and `oriented.dng` also carry a 320x240
  JPEG preview (left half red, right half blue) in a SubIFD with
  NewSubfileType 1; `oriented.dng` has EXIF Orientation 6, and
  `nopreview.dng` has no preview at all. The script lays out the header, IFD0, the
  preview SubIFD, the Bayer strip and the JPEG in that order.
- `broken.dng`: the first third of `preview.dng` (truncated).
