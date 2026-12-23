//! HEIC/HEIF stills (DESIGN §5), decoded with the pure-Rust heif-oxide.
//!
//! The file is opened through open_regular and read whole, but never
//! more than MAX_HEIC_BYTES. The declared display size is checked
//! against Robin's limits before any pixel is decoded, and matching
//! limits are handed to the decoder. heif-oxide applies the container's
//! own irot/imir transforms, so EXIF Orientation is applied afterwards
//! only when the primary item carries neither (see container_oriented).

use std::io::Read;
use std::path::Path;

use image::RgbaImage;

use crate::picture::{open_regular, Why, MAX_PIXELS, MAX_SIDE};

/// Largest HEIC/HEIF file read into memory. Phone photos are a few MB,
/// and even a 48 MP HEIC stays well under 50 MB; 128 MiB leaves room for
/// big exports while a sparse or corrupt file, or a phone mount that
/// reports a huge size, can't fill memory.
pub const MAX_HEIC_BYTES: u64 = 128 * 1024 * 1024;

/// Whether path is named as a HEIC/HEIF still.
pub fn is_heic(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("heic") || e.eq_ignore_ascii_case("heif"))
}

/// The chip on a HEIC/HEIF thumbnail: HEIF for .heif, else HEIC.
pub fn badge(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("heif") {
        Some("HEIF")
    } else if ext.eq_ignore_ascii_case("heic") {
        Some("HEIC")
    } else {
        None
    }
}

fn limits() -> heif_oxide::Limits {
    let mut l = heif_oxide::Limits::default();
    l.max_pixels = MAX_PIXELS as usize;
    l
}

/// The whole file, refused when it is longer than MAX_HEIC_BYTES.
pub fn read_bytes(path: &Path) -> Result<Vec<u8>, Why> {
    let file = open_regular(path)?;
    if file.metadata().map_err(|_| Why::Unreadable)?.len() > MAX_HEIC_BYTES {
        return Err(Why::Unreadable);
    }
    let mut data = Vec::new();
    file.take(MAX_HEIC_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|_| Why::Unreadable)?;
    if data.len() as u64 > MAX_HEIC_BYTES {
        return Err(Why::Unreadable);
    }
    Ok(data)
}

/// The display size, checked against the limits before decoding.
fn check_size(data: &[u8]) -> Result<(u32, u32), Why> {
    let meta = heif_oxide::read_metadata(data).map_err(|_| Why::Unreadable)?;
    let (w, h) = (meta.width, meta.height);
    if w > MAX_SIDE || h > MAX_SIDE || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(Why::TooLarge(w, h));
    }
    Ok((w, h))
}

fn to_rgba(img: heif_oxide::DecodedImage) -> Result<RgbaImage, Why> {
    let (w, h) = (img.width, img.height);
    if w > MAX_SIDE || h > MAX_SIDE || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(Why::TooLarge(w, h));
    }
    RgbaImage::from_raw(w, h, img.to_rgba8()).ok_or(Why::Unreadable)
}

fn decode_full_bytes(data: &[u8]) -> Result<RgbaImage, Why> {
    let decoded = std::panic::catch_unwind(|| heif_oxide::decode_bytes_with(data, &limits()))
        .map_err(|_| Why::Unreadable)?
        .map_err(|_| Why::Unreadable)?;
    to_rgba(decoded)
}

/// Turn by EXIF Orientation unless the container already oriented it.
fn orient(img: RgbaImage, data: &[u8], exif_orientation: u8) -> RgbaImage {
    if container_oriented(data) {
        img
    } else {
        crate::photo::upright(img, exif_orientation)
    }
}

/// Decode the whole picture at path, turned upright: by the container's
/// irot/imir when it has them, otherwise by its EXIF Orientation.
/// Returns the EXIF for the info panel too.
pub fn full(path: &Path) -> Result<(RgbaImage, crate::photo::Photo), Why> {
    let data = read_bytes(path)?;
    check_size(&data)?;
    let img = decode_full_bytes(&data)?;
    // The file is already in memory: parse its EXIF from there instead
    // of opening it a second time (slow on phones and gvfs mounts).
    let photo = crate::photo::parse(&data);
    Ok((orient(img, &data, photo.orientation), photo))
}

/// A tile-sized picture (longest side side): the embedded thumbnail
/// when there is one big enough, otherwise the full decode, but only
/// when the picture is at most TILE_SOURCE_PIXELS.
pub fn tile(path: &Path, side: u32) -> Result<RgbaImage, Why> {
    let data = read_bytes(path)?;
    let (w, h) = check_size(&data)?;
    let thumb = std::panic::catch_unwind(|| {
        heif_oxide::decode_thumbnail_with(&data, side, &limits())
            .ok()
            .flatten()
    })
    .ok()
    .flatten();
    let img = match thumb {
        Some(t) => to_rgba(t)?,
        None => {
            if u64::from(w) * u64::from(h) > crate::picture::TILE_SOURCE_PIXELS {
                return Err(Why::TooLarge(w, h));
            }
            decode_full_bytes(&data)?
        }
    };
    // The thumbnail carries its own orientation, like the picture. When
    // the container already turned it, EXIF isn't read at all.
    let exif = if container_oriented(&data) {
        1
    } else {
        crate::photo::parse(&data).orientation
    };
    let img = orient(img, &data, exif);
    Ok(if img.width() > side || img.height() > side {
        image::DynamicImage::ImageRgba8(img)
            .thumbnail(side, side)
            .into_rgba8()
    } else {
        img
    })
}

// ---- Container orientation -------------------------------------------------
//
// heif-oxide 0.4 doesn't report whether it applied irot/imir, so the
// primary item's properties are read here from the meta box. Every read
// is bounds-checked against the box that holds it, and the walk is
// capped, so a corrupt file costs a false, never a panic or a long scan.

/// Most boxes looked at while finding the primary item's properties.
const MAX_BOXES: usize = 4096;

struct Cursor<'a> {
    data: &'a [u8],
    boxes: usize,
}

#[derive(Clone, Copy, Debug)]
struct Bx {
    kind: [u8; 4],
    /// Body start and end (after the header).
    start: usize,
    end: usize,
}

impl Cursor<'_> {
    /// The boxes in from..to; stops at the first bad box.
    fn boxes(&mut self, from: usize, to: usize) -> Vec<Bx> {
        let mut out = Vec::new();
        let mut at = from;
        while at + 8 <= to && self.boxes < MAX_BOXES {
            self.boxes += 1;
            let d = self.data;
            let size = u32::from_be_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]]);
            let kind = [d[at + 4], d[at + 5], d[at + 6], d[at + 7]];
            let (size, header) = match size {
                1 => {
                    if at + 16 > to {
                        break;
                    }
                    let mut b = [0u8; 8];
                    b.copy_from_slice(&d[at + 8..at + 16]);
                    (u64::from_be_bytes(b), 16usize)
                }
                0 => ((to - at) as u64, 8),
                n => (u64::from(n), 8),
            };
            if size < header as u64 || size > (to - at) as u64 {
                break;
            }
            let end = at + size as usize;
            out.push(Bx {
                kind,
                start: at + header,
                end,
            });
            at = end;
        }
        out
    }

    fn u8(&self, at: usize, end: usize) -> Option<u8> {
        (at < end).then(|| self.data[at])
    }

    fn u16(&self, at: usize, end: usize) -> Option<u16> {
        (at + 2 <= end).then(|| u16::from_be_bytes([self.data[at], self.data[at + 1]]))
    }

    fn u32(&self, at: usize, end: usize) -> Option<u32> {
        (at + 4 <= end).then(|| {
            u32::from_be_bytes([
                self.data[at],
                self.data[at + 1],
                self.data[at + 2],
                self.data[at + 3],
            ])
        })
    }
}

/// Whether the primary item carries an irot that turns it or an imir,
/// i.e. whether the decoder already oriented it. An irot of 0 turns
/// nothing, so EXIF Orientation still applies then.
pub fn container_oriented(data: &[u8]) -> bool {
    std::panic::catch_unwind(|| oriented(data)).unwrap_or(false)
}

fn oriented(data: &[u8]) -> bool {
    let mut c = Cursor { data, boxes: 0 };
    let top = c.boxes(0, data.len());
    let Some(meta) = top.iter().find(|b| &b.kind == b"meta") else {
        return false;
    };
    if meta.start + 4 > meta.end {
        return false;
    }
    // meta is a full box: version and flags first.
    let inner = c.boxes(meta.start + 4, meta.end);
    let mut primary = None;
    let mut props: Vec<Bx> = Vec::new();
    let mut ipma = None;
    for b in &inner {
        match &b.kind {
            b"pitm" => {
                let version = c.u8(b.start, b.end).unwrap_or(0);
                primary = if version == 0 {
                    c.u16(b.start + 4, b.end).map(u32::from)
                } else {
                    c.u32(b.start + 4, b.end)
                };
            }
            b"iprp" => {
                for p in c.boxes(b.start, b.end) {
                    if &p.kind == b"ipco" {
                        props = c.boxes(p.start, p.end);
                    } else if &p.kind == b"ipma" {
                        ipma = Some(p);
                    }
                }
            }
            _ => {}
        }
    }
    let (Some(primary), Some(ipma)) = (primary, ipma) else {
        return false;
    };
    associated(&c, ipma, primary).into_iter().any(|index| {
        let Some(p) = index.checked_sub(1).and_then(|i| props.get(i)) else {
            return false;
        };
        match &p.kind {
            b"irot" => c.u8(p.start, p.end).is_some_and(|a| a & 3 != 0),
            b"imir" => true,
            _ => false,
        }
    })
}

/// 1-based property indices associated with item in an ipma box.
fn associated(c: &Cursor<'_>, ipma: Bx, item: u32) -> Vec<usize> {
    let mut out = Vec::new();
    let Some(version) = c.u8(ipma.start, ipma.end) else {
        return out;
    };
    let flags = c.u32(ipma.start, ipma.end).unwrap_or(0) & 0x00ff_ffff;
    let wide = flags & 1 == 1;
    let mut at = ipma.start + 4;
    let count = c.u32(at, ipma.end).unwrap_or(0) as usize;
    at += 4;
    for _ in 0..count.min(MAX_BOXES * 16) {
        let id = if version < 1 {
            let Some(v) = c.u16(at, ipma.end) else { break };
            at += 2;
            u32::from(v)
        } else {
            let Some(v) = c.u32(at, ipma.end) else { break };
            at += 4;
            v
        };
        let Some(n) = c.u8(at, ipma.end) else { break };
        at += 1;
        for _ in 0..n {
            let index = if wide {
                let Some(v) = c.u16(at, ipma.end) else {
                    return out;
                };
                at += 2;
                usize::from(v & 0x7fff)
            } else {
                let Some(v) = c.u8(at, ipma.end) else {
                    return out;
                };
                at += 1;
                usize::from(v & 0x7f)
            };
            if id == item && index != 0 {
                out.push(index);
            }
        }
    }
    out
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
        let d = std::env::temp_dir().join(format!("robin-heic-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Offset of the one irot box body in libheif_grid.heic.
    fn grid_with_irot(angle: u8) -> Vec<u8> {
        let mut d = std::fs::read(fixture("libheif_grid.heic")).unwrap();
        let at = d.windows(4).position(|w| w == b"irot").unwrap();
        d[at + 4] = angle;
        d
    }

    #[test]
    fn heic_stills_decode_upright() {
        let (img, _) = full(&fixture("flat_red_64.heic")).unwrap();
        assert_eq!(img.dimensions(), (64, 64));
        let p = img.get_pixel(32, 32).0;
        assert!(p[0] > 200 && p[1] < 50 && p[2] < 50, "red: {p:?}");
        let (img, _) = full(&fixture("libheif_1024.heic")).unwrap();
        assert_eq!(img.dimensions(), (1024, 1024));
        assert!(is_heic(Path::new("A.HEIC")) && is_heic(Path::new("b.heif")));
        assert!(!is_heic(Path::new("c.jpg")));
        assert_eq!(badge(Path::new("a.heif")), Some("HEIF"));
        assert_eq!(badge(Path::new("a.HEIC")), Some("HEIC"));
    }

    #[test]
    fn container_rotation_is_not_applied_twice_from_exif() {
        let data = std::fs::read(fixture("libheif_grid.heic")).unwrap();
        assert!(container_oriented(&data), "primary item carries irot 3");
        assert_eq!(
            crate::photo::read(&fixture("libheif_grid.heic")).orientation,
            6
        );
        // irot 3 already turned it to 136x200; EXIF 6 must not turn it again.
        let (img, _) = full(&fixture("libheif_grid.heic")).unwrap();
        assert_eq!(img.dimensions(), (136, 200));
        let t = tile(&fixture("libheif_grid.heic"), 400).unwrap();
        assert_eq!(t.dimensions(), (136, 200));
    }

    #[test]
    fn exif_orientation_still_applies_without_irot_or_imir() {
        let dir = tmp("exif-only");
        // Same file with its irot set to 0: the container turns nothing,
        // so EXIF Orientation 6 turns the 200x136 picture to 136x200.
        let zero = dir.join("irot0.heic");
        std::fs::write(&zero, grid_with_irot(0)).unwrap();
        assert!(!container_oriented(&std::fs::read(&zero).unwrap()));
        assert_eq!(crate::photo::read(&zero).orientation, 6);
        let (img, _) = full(&zero).unwrap();
        assert_eq!(img.dimensions(), (136, 200), "turned by EXIF");
        let (turned, _) = full(&fixture("libheif_grid.heic")).unwrap();
        assert_eq!(img, turned, "same picture either way");

        // And with the irot property unlinked from the primary item.
        let mut d = std::fs::read(fixture("libheif_grid.heic")).unwrap();
        let at = d.windows(4).position(|w| w == b"ipma").unwrap();
        // ipma: version/flags 4, count 4, then item 1: 4 associations,
        // the last (0x86) is the essential irot.
        let assoc = at + 4 + 4 + 2 + 1 + 4;
        assert_eq!(d[assoc + 3], 0x86);
        d[assoc + 3] = 0;
        let unlinked = dir.join("no-irot.heic");
        std::fs::write(&unlinked, &d).unwrap();
        assert!(!container_oriented(&d));
        assert_eq!(full(&unlinked).unwrap().0.dimensions(), (136, 200));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tiles_use_the_embedded_thumbnail_and_stay_upright() {
        let data = std::fs::read(fixture("libheif_grid.heic")).unwrap();
        let th = heif_oxide::decode_thumbnail(&data, 32).unwrap().unwrap();
        assert_eq!((th.width, th.height), (32, 48), "thumbnail is upright too");
        let t = tile(&fixture("libheif_grid.heic"), 24).unwrap();
        assert_eq!(t.dimensions(), (16, 24), "the thumbnail, shrunk to fit");
        // Bigger than the thumbnail: full decode, shrunk.
        let t = tile(&fixture("libheif_grid.heic"), 100).unwrap();
        assert_eq!(t.dimensions(), (68, 100));
    }

    #[test]
    fn broken_heic_and_fifos_are_unreadable_without_blocking() {
        let dir = tmp("bad");
        std::fs::write(dir.join("x.heic"), b"ftypheic").unwrap();
        assert_eq!(full(&dir.join("x.heic")).unwrap_err(), Why::Unreadable);
        let cut = std::fs::read(fixture("libheif_1024.heic")).unwrap();
        std::fs::write(dir.join("cut.heic"), &cut[..cut.len() / 3]).unwrap();
        assert_eq!(full(&dir.join("cut.heic")).unwrap_err(), Why::Unreadable);
        let fifo = dir.join("pipe.heic");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
        )
        .unwrap();
        assert_eq!(full(&fifo).unwrap_err(), Why::Unreadable, "never blocks");
        // Truncated containers never panic the orientation scan.
        let grid = std::fs::read(fixture("libheif_grid.heic")).unwrap();
        for n in 0..grid.len() {
            let _ = container_oriented(&grid[..n]);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_heic_files_are_refused_before_reading() {
        let dir = tmp("sparse");
        let p = dir.join("huge.heic");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(MAX_HEIC_BYTES + 1).unwrap();
        assert_eq!(read_bytes(&p).unwrap_err(), Why::Unreadable);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
