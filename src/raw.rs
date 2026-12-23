//! RAW photos (DESIGN §5): DNG, CR2, CR3, NEF, ARW, RAF, RW2 and ORF,
//! shown from the preview the camera embeds, decoded with rawler.
//!
//! The file is opened through open_regular and read whole, but never
//! more than MAX_RAW_BYTES, and handed to rawler from memory
//! (RawSource::new_from_slice), never memory-mapped. The embedded
//! preview (or, failing that, the embedded thumbnail, or a JPEG preview
//! a TIFF-style RAW keeps in one of its IFDs) is what the viewer and the
//! tiles show: it is already developed by the camera, so it is fast and
//! needs little memory, where demosaicing the sensor data would be slow
//! and allocate several full-size float buffers. A RAW with no embedded
//! image at all is unreadable here and shows the error state.
//!
//! rawler returns embedded images as stored, in sensor orientation, so
//! the file's EXIF Orientation (parsed from the bytes already in memory)
//! turns them upright, once.

use std::io::{Cursor, Read};
use std::path::Path;

use image::RgbaImage;
use rawler::decoders::{RawDecodeParams, WellKnownIFD};
use rawler::formats::tiff::IFD;
use rawler::rawsource::RawSource;
use rawler::tags::ExifTag;

use crate::picture::{open_regular, Why, MAX_PIXELS, MAX_SIDE};

/// Largest RAW file read into memory. Most camera RAWs are 20–80 MB and
/// large medium-format or pixel-shift DNGs stay under 200 MB; 256 MiB
/// leaves room for those while a sparse or corrupt file, or a phone
/// mount that reports a huge size, can't fill memory.
pub const MAX_RAW_BYTES: u64 = 256 * 1024 * 1024;

/// The RAW extensions Robin previews, lowercase.
pub const EXTENSIONS: [&str; 8] = ["dng", "cr2", "cr3", "nef", "arw", "raf", "rw2", "orf"];

/// Most IFDs walked while looking for a JPEG preview rawler's decoder
/// doesn't extract itself (ORF keeps it in its Exif or MakerNote IFD).
const MAX_IFDS: usize = 256;

fn extension(path: &Path) -> Option<String> {
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

/// Whether path is named as a RAW photo Robin previews.
pub fn is_raw(path: &Path) -> bool {
    extension(path).is_some_and(|e| EXTENSIONS.contains(&e.as_str()))
}

/// The chip on a RAW thumbnail: RAW.
pub fn badge(path: &Path) -> Option<&'static str> {
    is_raw(path).then_some("RAW")
}

/// The chip on a still's thumbnail, HEIC/HEIF or RAW.
pub fn still_badge(path: &Path) -> Option<&'static str> {
    crate::heic::badge(path).or_else(|| badge(path))
}

/// The info panel's Type for a RAW photo: "RAW image (DNG)".
pub fn type_name(path: &Path) -> Option<String> {
    let ext = extension(path)?;
    EXTENSIONS
        .contains(&ext.as_str())
        .then(|| format!("RAW image ({})", ext.to_ascii_uppercase()))
}

/// The whole file, refused when it is longer than MAX_RAW_BYTES.
pub fn read_bytes(path: &Path) -> Result<Vec<u8>, Why> {
    let file = open_regular(path)?;
    if file.metadata().map_err(|_| Why::Unreadable)?.len() > MAX_RAW_BYTES {
        return Err(Why::Unreadable);
    }
    let mut data = Vec::new();
    file.take(MAX_RAW_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|_| Why::Unreadable)?;
    if data.len() as u64 > MAX_RAW_BYTES {
        return Err(Why::Unreadable);
    }
    Ok(data)
}

fn check_size(w: u32, h: u32) -> Result<(), Why> {
    if w == 0 || h == 0 {
        return Err(Why::Unreadable);
    }
    if w > MAX_SIDE || h > MAX_SIDE || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(Why::TooLarge(w, h));
    }
    Ok(())
}

/// A decoded embedded image, and whether it is a reduced preview (true)
/// rather than a full-size rendering stored in the file.
struct Embedded {
    img: image::DynamicImage,
    preview: bool,
}

fn jpeg_size_ok(data: &[u8]) -> bool {
    let mut r = image::ImageReader::new(Cursor::new(data));
    r.set_format(image::ImageFormat::Jpeg);
    match r.into_dimensions() {
        Ok((w, h)) => check_size(w, h).is_ok(),
        Err(_) => false,
    }
}

/// JPEG previews referenced by JPEGInterchangeFormat in any IFD of a
/// TIFF-style RAW, the Exif and MakerNote IFDs included.
fn ifd_jpegs(dec: &dyn rawler::decoders::Decoder, src: &RawSource) -> Vec<image::DynamicImage> {
    let mut out = Vec::new();
    let Ok(Some(root)) = dec.ifd(WellKnownIFD::Root) else {
        return out;
    };
    let mut stack: Vec<&IFD> = vec![&root];
    let mut seen = 0;
    while let Some(ifd) = stack.pop() {
        seen += 1;
        if seen > MAX_IFDS {
            break;
        }
        if let (Some(off), Some(len)) = (
            ifd.get_entry(ExifTag::JPEGInterchangeFormat),
            ifd.get_entry(ExifTag::JPEGInterchangeFormatLength),
        ) {
            // An empty tag has no value to read; skip it rather than lean
            // on force_u64's fallback.
            if off.count() == 0 || len.count() == 0 {
                continue;
            }
            if let Ok(buf) = src.subview(off.force_u64(0), len.force_u64(0)) {
                if buf.starts_with(&[0xff, 0xd8]) && jpeg_size_ok(buf) {
                    if let Ok(img) =
                        image::load_from_memory_with_format(buf, image::ImageFormat::Jpeg)
                    {
                        out.push(img);
                    }
                }
            }
        }
        for subs in ifd.sub_ifds().values() {
            stack.extend(subs.iter());
        }
    }
    out
}

/// The embedded image to show: the largest of the decoder's preview and
/// thumbnail, else its full image, else a JPEG preview found in an IFD.
fn embedded(data: &[u8]) -> Result<Embedded, Why> {
    let src = RawSource::new_from_slice(data);
    let dec = rawler::get_decoder(&src).map_err(|_| Why::Unreadable)?;
    let params = RawDecodeParams::default();
    let mut best: Option<image::DynamicImage> = None;
    let mut too_large = None;
    let mut consider =
        |img: image::DynamicImage, best: &mut Option<image::DynamicImage>| match check_size(
            img.width(),
            img.height(),
        ) {
            Ok(()) => {
                let bigger = best.as_ref().is_none_or(|b| {
                    u64::from(img.width()) * u64::from(img.height())
                        > u64::from(b.width()) * u64::from(b.height())
                });
                if bigger {
                    *best = Some(img);
                }
            }
            Err(why @ Why::TooLarge(..)) => too_large = Some(why),
            Err(_) => {}
        };
    for got in [
        dec.preview_image(&src, &params),
        dec.thumbnail_image(&src, &params),
    ] {
        if let Ok(Some(img)) = got {
            consider(img, &mut best);
        }
    }
    if let Some(img) = best {
        return Ok(Embedded { img, preview: true });
    }
    if let Ok(Some(img)) = dec.full_image(&src, &params) {
        consider(img, &mut best);
        if let Some(img) = best {
            return Ok(Embedded {
                img,
                preview: false,
            });
        }
    }
    for img in ifd_jpegs(dec.as_ref(), &src) {
        consider(img, &mut best);
    }
    match (best, too_large) {
        (Some(img), _) => Ok(Embedded { img, preview: true }),
        (None, Some(why)) => Err(why),
        (None, None) => Err(Why::Unreadable),
    }
}

fn decode(data: &[u8]) -> Result<(RgbaImage, bool), Why> {
    let Embedded { img, preview } = embedded(data)?;
    let (w, h) = (img.width(), img.height());
    check_size(w, h)?;
    Ok((img.into_rgba8(), preview))
}

/// Decode the embedded preview of the RAW at path, turned upright by the
/// file's EXIF Orientation. Returns the EXIF for the info panel too,
/// marked as a preview when that is what is shown.
pub fn full(path: &Path) -> Result<(RgbaImage, crate::photo::Photo), Why> {
    let data = read_bytes(path)?;
    let (img, preview) = decode(&data)?;
    // The file is already in memory: parse its EXIF from there instead
    // of opening it a second time (slow on phones and gvfs mounts).
    let mut photo = crate::photo::parse(&data);
    photo.preview = preview;
    Ok((crate::photo::upright(img, photo.orientation), photo))
}

/// A tile-sized picture (longest side side) of the embedded preview,
/// turned upright the same way.
pub fn tile(path: &Path, side: u32) -> Result<RgbaImage, Why> {
    let data = read_bytes(path)?;
    let (img, _) = decode(&data)?;
    let img = crate::photo::upright(img, crate::photo::parse(&data).orientation);
    Ok(if img.width() > side || img.height() > side {
        image::DynamicImage::ImageRgba8(img)
            .thumbnail(side, side)
            .into_rgba8()
    } else {
        img
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/testdata")
            .join(name)
    }

    fn tmp(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("robin-raw-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn reddish(p: image::Rgba<u8>) -> bool {
        p.0[0] > 150 && p.0[2] < 100
    }

    fn bluish(p: image::Rgba<u8>) -> bool {
        p.0[2] > 150 && p.0[0] < 100
    }

    #[test]
    fn every_raw_extension_is_detected_in_any_case() {
        for ext in EXTENSIONS {
            for name in [
                format!("IMG_0001.{ext}"),
                format!("IMG_0001.{}", ext.to_ascii_uppercase()),
            ] {
                let p = Path::new(&name);
                assert!(is_raw(p), "{name}");
                assert_eq!(badge(p), Some("RAW"), "{name}");
                assert_eq!(still_badge(p), Some("RAW"), "{name}");
                assert_eq!(
                    type_name(p).as_deref(),
                    Some(format!("RAW image ({})", ext.to_ascii_uppercase()).as_str())
                );
                assert_eq!(
                    crate::viewer::media(p),
                    Some(crate::viewer::Media::Image),
                    "{name} opens in the viewer"
                );
                assert!(crate::viewer::showable(p), "{name} is in the slideshow");
            }
        }
        assert_eq!(EXTENSIONS.len(), 8);
        for name in ["a.jpg", "b.heic", "c.raw", "dng", "e.tiff"] {
            assert!(!is_raw(Path::new(name)), "{name}");
            assert_eq!(type_name(Path::new(name)), None, "{name}");
        }
        assert_eq!(still_badge(Path::new("a.HEIC")), Some("HEIC"));
        assert_eq!(still_badge(Path::new("a.heif")), Some("HEIF"));
        assert_eq!(still_badge(Path::new("a.jpg")), None);
    }

    #[test]
    fn the_embedded_preview_decodes_with_its_colours_and_size() {
        let (img, photo) = full(&fixture("preview.dng")).unwrap();
        assert_eq!(img.dimensions(), (320, 240));
        assert!(reddish(*img.get_pixel(40, 120)), "left half is red");
        assert!(bluish(*img.get_pixel(280, 120)), "right half is blue");
        assert!(photo.preview, "shown from the embedded preview");
        assert_eq!(photo.orientation, 1);
        let t = tile(&fixture("preview.dng"), 160).unwrap();
        assert_eq!(t.dimensions(), (160, 120));
        assert!(reddish(*t.get_pixel(20, 60)) && bluish(*t.get_pixel(140, 60)));
    }

    #[test]
    fn exif_orientation_turns_the_preview_upright_once() {
        let (img, photo) = full(&fixture("oriented.dng")).unwrap();
        assert_eq!(photo.orientation, 6);
        // Stored 320x240, left red and right blue; orientation 6 turns it
        // 90 degrees clockwise, so red ends up on top.
        assert_eq!(img.dimensions(), (240, 320));
        assert!(reddish(*img.get_pixel(120, 40)), "top is red");
        assert!(bluish(*img.get_pixel(120, 280)), "bottom is blue");
        let t = tile(&fixture("oriented.dng"), 160).unwrap();
        assert_eq!(t.dimensions(), (120, 160));
        assert!(reddish(*t.get_pixel(60, 20)) && bluish(*t.get_pixel(60, 140)));
    }

    #[test]
    fn broken_raw_fifos_and_raws_without_a_preview_are_unreadable() {
        let dir = tmp("bad");
        assert_eq!(
            full(&fixture("broken.dng")).unwrap_err(),
            Why::Unreadable,
            "truncated"
        );
        assert_eq!(
            tile(&fixture("broken.dng"), 100).unwrap_err(),
            Why::Unreadable
        );
        std::fs::write(dir.join("x.cr2"), b"II*\0nothing").unwrap();
        assert_eq!(full(&dir.join("x.cr2")).unwrap_err(), Why::Unreadable);
        std::fs::write(dir.join("empty.nef"), b"").unwrap();
        assert_eq!(full(&dir.join("empty.nef")).unwrap_err(), Why::Unreadable);
        assert_eq!(
            full(&fixture("nopreview.dng")).unwrap_err(),
            Why::Unreadable,
            "no embedded image: the error state, not a demosaic"
        );
        let fifo = dir.join("pipe.arw");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
        )
        .unwrap();
        assert_eq!(full(&fifo).unwrap_err(), Why::Unreadable, "never blocks");
        assert_eq!(tile(&fifo, 100).unwrap_err(), Why::Unreadable);
        assert_eq!(full(&dir.join("missing.orf")).unwrap_err(), Why::Unreadable);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_raw_files_are_refused_before_reading() {
        let dir = tmp("sparse");
        let p = dir.join("huge.dng");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(MAX_RAW_BYTES + 1).unwrap();
        assert_eq!(read_bytes(&p).unwrap_err(), Why::Unreadable);
        assert_eq!(full(&p).unwrap_err(), Why::Unreadable);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn raw_files_store_an_upright_cached_thumbnail() {
        use crate::thumbs::{stamp, store_image_file, ThumbRequest, ThumbSize};
        let dir = tmp("thumb-store");
        let cache = dir.join("cache");
        for (name, upright_dims, top_red) in [
            ("preview.dng", (128, 96), false),
            ("oriented.dng", (96, 128), true),
        ] {
            let source = dir.join(name);
            std::fs::copy(fixture(name), &source).unwrap();
            let mtime = std::fs::metadata(&source).unwrap().modified().unwrap();
            let thumb = store_image_file(&ThumbRequest {
                source: &source,
                cache_home: &cache,
                size: ThumbSize::Normal,
                mtime,
            })
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert!(stamp(&thumb.path).unwrap().upright, "{name} marked upright");
            assert_eq!((thumb.width, thumb.height), upright_dims, "{name}");
            assert_eq!(
                crate::picture::cached_thumbnail(&source, &cache).as_deref(),
                Some(thumb.path.as_path()),
                "{name} is found in the cache"
            );
            let img = image::open(&thumb.path).unwrap().to_rgba8();
            assert_eq!(img.dimensions(), upright_dims, "{name}");
            if top_red {
                // Orientation 6 turns the stored 320x240 preview upright.
                assert!(reddish(*img.get_pixel(48, 16)), "{name}: red on top");
                assert!(bluish(*img.get_pixel(48, 112)), "{name}: blue at bottom");
            } else {
                assert!(reddish(*img.get_pixel(16, 48)), "{name}: red on the left");
                assert!(bluish(*img.get_pixel(112, 48)), "{name}: blue on the right");
            }
            let t = crate::picture::tile(&source, 256, Some(&cache)).unwrap();
            assert_eq!(
                t.dimensions(),
                upright_dims,
                "{name}: the tile uses the cache"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
