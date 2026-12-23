//! What a photo's EXIF says (DESIGN §5): its orientation, and the CAMERA
//! and LOCATION rows of the viewer's info panel.
//!
//! Read with kamadak-exif on a worker (the decode thread), trying the
//! first [`HEADER_PROBE`] bytes and reading up to [`HEADER_CAP`] only
//! when that prefix has no EXIF: the JPEG APP1 segment, the PNG eXIf
//! chunk, the WebP EXIF chunk or a TIFF's first IFDs. A file that is
//! broken, truncated or not a photo at all just has no metadata; nothing
//! here panics or reads past the cap. HEIC/HEIF photos keep EXIF as an
//! item in the ISOBMFF container, which kamadak-exif reads too. RAW, XMP
//! and IPTC are not read.

use std::io::Read;
use std::path::Path;

use exif::{In, Tag, Value};

/// First pass: a JPEG's APP1 segment is at most 64 KiB and comes first,
/// so most photos don't need more than this.
pub const HEADER_PROBE: u64 = 64 * 1024;
/// Fallback cap when the probe has no EXIF (a TIFF or WebP can keep it
/// further in). Never read more than this.
pub const HEADER_CAP: u64 = 512 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Photo {
    /// EXIF Orientation, 1 (upright) to 8; 1 when absent or nonsense.
    pub orientation: u8,
    /// CAMERA's rows, in order, only those with data.
    pub camera: Vec<(String, String)>,
    pub location: Option<Location>,
    /// The picture shown is a RAW file's embedded preview, so the info
    /// panel marks its Dimensions "(preview)".
    pub preview: bool,
}

impl Default for Photo {
    fn default() -> Self {
        Self {
            orientation: 1,
            camera: Vec::new(),
            location: None,
            preview: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Location {
    /// Degrees, north positive.
    pub lat: f64,
    /// Degrees, east positive.
    pub lon: f64,
    /// Metres above sea level (negative below).
    pub alt: Option<f64>,
}

impl Location {
    /// "23.0225° N, 72.5714° E".
    pub fn coords(&self) -> String {
        let ns = if self.lat < 0.0 { 'S' } else { 'N' };
        let ew = if self.lon < 0.0 { 'W' } else { 'E' };
        format!("{:.4}° {ns}, {:.4}° {ew}", self.lat.abs(), self.lon.abs())
    }

    /// "53 m", or "12 m below sea level".
    pub fn altitude(&self) -> Option<String> {
        let a = self.alt?;
        let m = a.abs().round() as i64;
        Some(if a < 0.0 && m > 0 {
            format!("{m} m below sea level")
        } else {
            format!("{m} m")
        })
    }

    /// LOCATION's rows once revealed: Coordinates, then Altitude if known.
    pub fn rows(&self) -> Vec<(String, String)> {
        let mut rows = vec![("Coordinates".into(), self.coords())];
        if let Some(a) = self.altitude() {
            rows.push(("Altitude".into(), a));
        }
        rows
    }
}

/// Read `path`'s metadata, never more than [`HEADER_CAP`] bytes of it.
/// The first [`HEADER_PROBE`] bytes are tried first, and the rest of the
/// cap is read only when that prefix has no EXIF, so a phone JPEG does
/// not pull in half a megabyte. Anything unreadable is an empty [`Photo`].
pub fn read(path: &Path) -> Photo {
    let Ok(file) = crate::picture::open_regular(path) else {
        return Photo::default();
    };
    let mut head = Vec::new();
    let mut probe = file.take(HEADER_PROBE);
    if probe.read_to_end(&mut head).is_err() {
        return Photo::default();
    }
    if let Some(photo) = try_parse(&head) {
        return photo;
    }
    if (head.len() as u64) < HEADER_PROBE {
        return Photo::default();
    }
    let file = probe.into_inner();
    if file
        .take(HEADER_CAP - HEADER_PROBE)
        .read_to_end(&mut head)
        .is_err()
    {
        return parse(&head);
    }
    parse(&head)
}

/// Parse a file's first bytes. Never panics: a parser bug on a hostile
/// file costs the metadata, not the viewer.
pub fn parse(head: &[u8]) -> Photo {
    try_parse(head).unwrap_or_default()
}

/// `Some` when the prefix contains an EXIF block, even if every tag is
/// empty. `None` when there is no EXIF (or the parser panicked), so the
/// reader can try a larger cap.
fn try_parse(head: &[u8]) -> Option<Photo> {
    std::panic::catch_unwind(|| {
        let mut cursor = std::io::Cursor::new(head);
        exif::Reader::new()
            .read_from_container(&mut cursor)
            .ok()
            .map(|exif| from_exif(&exif))
    })
    .ok()
    .flatten()
}

fn field(exif: &exif::Exif, tag: Tag) -> Option<&Value> {
    exif.get_field(tag, In::PRIMARY).map(|f| &f.value)
}

fn text(exif: &exif::Exif, tag: Tag) -> Option<String> {
    let Value::Ascii(parts) = field(exif, tag)? else {
        return None;
    };
    let s = String::from_utf8_lossy(parts.first()?);
    let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!s.is_empty()).then(|| s.to_string())
}

fn uint(exif: &exif::Exif, tag: Tag) -> Option<u32> {
    field(exif, tag)?.get_uint(0)
}

fn rational(exif: &exif::Exif, tag: Tag, i: usize) -> Option<f64> {
    match field(exif, tag)? {
        Value::Rational(v) => v.get(i).filter(|r| r.denom != 0).map(|r| r.to_f64()),
        Value::SRational(v) => v.get(i).filter(|r| r.denom != 0).map(|r| r.to_f64()),
        _ => None,
    }
    .filter(|x| x.is_finite())
}

fn from_exif(exif: &exif::Exif) -> Photo {
    let orientation = uint(exif, Tag::Orientation)
        .filter(|o| (1..=8).contains(o))
        .unwrap_or(1) as u8;
    let mut camera = Vec::new();
    if let Some(c) = camera_name(text(exif, Tag::Make), text(exif, Tag::Model)) {
        camera.push(("Camera".into(), c));
    }
    if let Some(lens) = text(exif, Tag::LensModel) {
        camera.push(("Lens".into(), lens));
    }
    let exposure = exposure_line(
        rational(exif, Tag::ExposureTime, 0),
        rational(exif, Tag::FNumber, 0),
        uint(exif, Tag::PhotographicSensitivity),
    );
    if let Some(e) = exposure {
        camera.push(("Exposure".into(), e));
    }
    if let Some(f) = focal_line(
        rational(exif, Tag::FocalLength, 0),
        uint(exif, Tag::FocalLengthIn35mmFilm),
    ) {
        camera.push(("Focal".into(), f));
    }
    // Bit 0 of Flash: it fired. Nothing is said when it didn't.
    if uint(exif, Tag::Flash).is_some_and(|f| f & 1 == 1) {
        camera.push(("Flash".into(), "Fired".into()));
    }
    if let Some(t) = text(exif, Tag::DateTimeOriginal).and_then(|t| taken(&t)) {
        camera.push(("Taken".into(), t));
    }
    Photo {
        orientation,
        camera,
        location: location(exif),
        preview: false,
    }
}

/// "Canon EOS R6": the model, with the make in front unless the model
/// already names it ("Google" + "Pixel 8" is "Google Pixel 8").
pub fn camera_name(make: Option<String>, model: Option<String>) -> Option<String> {
    match (make, model) {
        (Some(make), Some(model)) => {
            let brand = make.split_whitespace().next().unwrap_or("").to_lowercase();
            if model.to_lowercase().contains(&brand) {
                Some(model)
            } else {
                Some(format!("{make} {model}"))
            }
        }
        (None, Some(model)) => Some(model),
        (Some(make), None) => Some(make),
        (None, None) => None,
    }
}

/// A number with at most one decimal, trailing zeros dropped: 4, 2.8.
fn short(x: f64) -> String {
    let s = format!("{x:.1}");
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

/// "1/250 s · f/4 · ISO 400", from whichever parts are known.
pub fn exposure_line(time: Option<f64>, f: Option<f64>, iso: Option<u32>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(t) = time.filter(|t| *t > 0.0) {
        parts.push(if t < 1.0 {
            format!("1/{} s", (1.0 / t).round() as u64)
        } else {
            format!("{} s", short(t))
        });
    }
    if let Some(f) = f.filter(|f| *f > 0.0) {
        parts.push(format!("f/{}", short(f)));
    }
    if let Some(iso) = iso.filter(|i| *i > 0) {
        parts.push(format!("ISO {iso}"));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// "50 mm", or "6.9 mm (26 mm equiv.)" when the 35mm figure differs.
pub fn focal_line(focal: Option<f64>, equiv: Option<u32>) -> Option<String> {
    let equiv = equiv.filter(|e| *e > 0);
    match focal.filter(|f| *f > 0.0) {
        Some(f) => {
            let mm = short(f);
            match equiv {
                Some(e) if e.to_string() != mm => Some(format!("{mm} mm ({e} mm equiv.)")),
                _ => Some(format!("{mm} mm")),
            }
        }
        None => equiv.map(|e| format!("{e} mm equiv.")),
    }
}

/// EXIF's "2026:10:30 15:41:07" as "2026-10-30 15:41". Blank or zeroed
/// stamps ("0000:00:00 00:00:00") are dropped.
pub fn taken(raw: &str) -> Option<String> {
    let b = raw.as_bytes();
    if b.len() < 16 || b[4] != b':' || b[7] != b':' || b[13] != b':' {
        return None;
    }
    let digits = |r: std::ops::Range<usize>| -> Option<u32> {
        let s = raw.get(r)?;
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse().ok())?
    };
    let (y, mo, d, h, mi) = (
        digits(0..4)?,
        digits(5..7)?,
        digits(8..10)?,
        digits(11..13)?,
        digits(14..16)?,
    );
    if y == 0 || !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 {
        return None;
    }
    Some(format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}"))
}

fn degrees(exif: &exif::Exif, tag: Tag) -> Option<f64> {
    let d = rational(exif, tag, 0)?;
    let m = rational(exif, tag, 1).unwrap_or(0.0);
    let s = rational(exif, tag, 2).unwrap_or(0.0);
    Some(d + m / 60.0 + s / 3600.0)
}

fn location(exif: &exif::Exif) -> Option<Location> {
    let mut lat = degrees(exif, Tag::GPSLatitude)?;
    let mut lon = degrees(exif, Tag::GPSLongitude)?;
    if text(exif, Tag::GPSLatitudeRef).is_some_and(|r| r.eq_ignore_ascii_case("S")) {
        lat = -lat;
    }
    if text(exif, Tag::GPSLongitudeRef).is_some_and(|r| r.eq_ignore_ascii_case("W")) {
        lon = -lon;
    }
    // Out of range, or the 0,0 a camera without a fix writes.
    if lat.abs() > 90.0 || lon.abs() > 180.0 || (lat == 0.0 && lon == 0.0) {
        return None;
    }
    let alt = rational(exif, Tag::GPSAltitude, 0).map(|a| {
        if uint(exif, Tag::GPSAltitudeRef) == Some(1) {
            -a
        } else {
            a
        }
    });
    Some(Location { lat, lon, alt })
}

/// `img` turned upright by EXIF `orientation` (1–8).
pub fn upright(img: image::RgbaImage, orientation: u8) -> image::RgbaImage {
    match image::metadata::Orientation::from_exif(orientation) {
        Some(o) if orientation != 1 => {
            let mut d = image::DynamicImage::ImageRgba8(img);
            d.apply_orientation(o);
            d.into_rgba8()
        }
        _ => img,
    }
}

/// Fixture photos for tests and `--render`: EXIF written with
/// kamadak-exif's writer into a real JPEG, PNG or WebP.
pub mod fixture {
    use exif::experimental::Writer;
    use exif::{Field, In, Rational, Tag, Value};

    /// What a fixture photo's EXIF says. `None` leaves the tag out.
    #[derive(Clone, Debug, Default)]
    pub struct Exif {
        pub make: Option<&'static str>,
        pub model: Option<&'static str>,
        pub lens: Option<&'static str>,
        /// (numerator, denominator) seconds.
        pub exposure: Option<(u32, u32)>,
        /// Tenths: 40 is f/4.
        pub f_tenths: Option<u32>,
        pub iso: Option<u16>,
        /// Hundredths of a millimetre.
        pub focal_cmm: Option<u32>,
        pub equiv: Option<u16>,
        pub flash: Option<u16>,
        pub taken: Option<&'static str>,
        /// Degrees, minutes, hundredths of seconds, and the ref letter.
        pub lat: Option<([u32; 3], &'static str)>,
        pub lon: Option<([u32; 3], &'static str)>,
        /// Metres, and below sea level.
        pub alt: Option<(u32, bool)>,
        pub orientation: Option<u16>,
    }

    impl Exif {
        /// The full CAMERA and LOCATION set (Canon EOS R6 in Ahmedabad).
        pub fn canon() -> Self {
            Self {
                make: Some("Canon"),
                model: Some("Canon EOS R6"),
                lens: Some("RF24-105mm F4 L IS USM"),
                exposure: Some((1, 250)),
                f_tenths: Some(40),
                iso: Some(400),
                focal_cmm: Some(5000),
                equiv: Some(50),
                flash: Some(0x0f),
                taken: Some("2026:10:30 15:41:07"),
                lat: Some(([23, 1, 2100], "N")),
                lon: Some(([72, 34, 1704], "E")),
                alt: Some((53, false)),
                orientation: None,
            }
        }

        /// A phone: no lens model, a 35mm figure that differs, no flash.
        pub fn phone() -> Self {
            Self {
                make: Some("Google"),
                model: Some("Pixel 8"),
                exposure: Some((1, 120)),
                f_tenths: Some(17),
                iso: Some(64),
                focal_cmm: Some(690),
                equiv: Some(26),
                flash: Some(0x10),
                taken: Some("2026:11:02 09:12:44"),
                ..Self::default()
            }
        }
    }

    fn ascii(s: &str) -> Value {
        Value::Ascii(vec![s.as_bytes().to_vec()])
    }

    fn dms(v: [u32; 3]) -> Value {
        Value::Rational(vec![
            Rational::from((v[0], 1)),
            Rational::from((v[1], 1)),
            Rational::from((v[2], 100)),
        ])
    }

    /// The TIFF structure EXIF is stored as (APP1's payload after "Exif\0\0").
    pub fn tiff(e: &Exif) -> Vec<u8> {
        let mut fields = Vec::new();
        let mut put = |tag, value| {
            fields.push(Field {
                tag,
                ifd_num: In::PRIMARY,
                value,
            })
        };
        if let Some(v) = e.make {
            put(Tag::Make, ascii(v));
        }
        if let Some(v) = e.model {
            put(Tag::Model, ascii(v));
        }
        if let Some(v) = e.orientation {
            put(Tag::Orientation, Value::Short(vec![v]));
        }
        if let Some(v) = e.lens {
            put(Tag::LensModel, ascii(v));
        }
        if let Some(v) = e.exposure {
            put(Tag::ExposureTime, Value::Rational(vec![v.into()]));
        }
        if let Some(v) = e.f_tenths {
            put(Tag::FNumber, Value::Rational(vec![(v, 10).into()]));
        }
        if let Some(v) = e.iso {
            put(Tag::PhotographicSensitivity, Value::Short(vec![v]));
        }
        if let Some(v) = e.focal_cmm {
            put(Tag::FocalLength, Value::Rational(vec![(v, 100).into()]));
        }
        if let Some(v) = e.equiv {
            put(Tag::FocalLengthIn35mmFilm, Value::Short(vec![v]));
        }
        if let Some(v) = e.flash {
            put(Tag::Flash, Value::Short(vec![v]));
        }
        if let Some(v) = e.taken {
            put(Tag::DateTimeOriginal, ascii(v));
        }
        if let Some((v, r)) = e.lat {
            put(Tag::GPSLatitude, dms(v));
            put(Tag::GPSLatitudeRef, ascii(r));
        }
        if let Some((v, r)) = e.lon {
            put(Tag::GPSLongitude, dms(v));
            put(Tag::GPSLongitudeRef, ascii(r));
        }
        if let Some((m, below)) = e.alt {
            put(Tag::GPSAltitude, Value::Rational(vec![(m, 1).into()]));
            put(Tag::GPSAltitudeRef, Value::Byte(vec![u8::from(below)]));
        }
        let mut w = Writer::new();
        for f in &fields {
            w.push_field(f);
        }
        let mut out = std::io::Cursor::new(Vec::new());
        w.write(&mut out, false).expect("fixture EXIF encodes");
        out.into_inner()
    }

    /// `jpeg` with an APP1 EXIF segment right after its SOI marker.
    pub fn jpeg_with(jpeg: &[u8], e: &Exif) -> Vec<u8> {
        let tiff = tiff(e);
        let len = (2 + 6 + tiff.len()) as u16;
        let mut out = Vec::with_capacity(jpeg.len() + tiff.len() + 10);
        out.extend_from_slice(&jpeg[..2]);
        out.extend_from_slice(&[0xff, 0xe1]);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(b"Exif\0\0");
        out.extend_from_slice(&tiff);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    /// A `w`×`h` JPEG of a left-to-right gradient (red on the left), so a
    /// turn is visible in a test.
    pub fn plain_jpeg(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, _| {
            let t = (x * 255 / w.max(1)) as u8;
            image::Rgb([255 - t, 40, t])
        });
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut out, image::ImageFormat::Jpeg)
            .expect("fixture JPEG encodes");
        out.into_inner()
    }

    /// A WebP container with an EXIF chunk and no image data: enough for
    /// the metadata reader, which is all the WebP tests need.
    pub fn webp_with(e: &Exif) -> Vec<u8> {
        let tiff = tiff(e);
        let mut chunk = Vec::new();
        chunk.extend_from_slice(b"EXIF");
        chunk.extend_from_slice(&(tiff.len() as u32).to_le_bytes());
        chunk.extend_from_slice(&tiff);
        if tiff.len() % 2 == 1 {
            chunk.push(0);
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((4 + chunk.len()) as u32).to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(&chunk);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{jpeg_with, plain_jpeg, tiff, webp_with, Exif};
    use super::*;

    fn rows(p: &Photo) -> Vec<(&str, &str)> {
        p.camera
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect()
    }

    #[test]
    fn a_full_camera_reads_in_designs_order_and_wording() {
        let p = parse(&jpeg_with(&plain_jpeg(16, 8), &Exif::canon()));
        assert_eq!(
            rows(&p),
            [
                ("Camera", "Canon EOS R6"),
                ("Lens", "RF24-105mm F4 L IS USM"),
                ("Exposure", "1/250 s · f/4 · ISO 400"),
                ("Focal", "50 mm"),
                ("Flash", "Fired"),
                ("Taken", "2026-10-30 15:41"),
            ]
        );
        let loc = p.location.clone().unwrap();
        assert_eq!(loc.coords(), "23.0225° N, 72.5714° E");
        assert_eq!(
            loc.rows(),
            [
                (
                    "Coordinates".to_string(),
                    "23.0225° N, 72.5714° E".to_string()
                ),
                ("Altitude".to_string(), "53 m".to_string()),
            ]
        );
        assert_eq!(p.orientation, 1);
    }

    #[test]
    fn missing_fields_drop_their_rows_and_never_show_a_dash() {
        let p = parse(&jpeg_with(&plain_jpeg(16, 8), &Exif::phone()));
        assert_eq!(
            rows(&p),
            [
                ("Camera", "Google Pixel 8"),
                ("Exposure", "1/120 s · f/1.7 · ISO 64"),
                ("Focal", "6.9 mm (26 mm equiv.)"),
                ("Taken", "2026-11-02 09:12"),
            ],
            "no lens, flash didn't fire"
        );
        assert!(p.location.is_none());
        let only_iso = parse(&jpeg_with(
            &plain_jpeg(8, 8),
            &Exif {
                iso: Some(800),
                ..Exif::default()
            },
        ));
        assert_eq!(rows(&only_iso), [("Exposure", "ISO 800")]);
        for p in [&p, &only_iso] {
            assert!(p
                .camera
                .iter()
                .all(|(_, v)| !v.contains('—') && !v.is_empty()));
        }
    }

    #[test]
    fn a_png_without_exif_has_no_camera_or_location() {
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::new(4, 4))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        assert_eq!(parse(&png), Photo::default());
    }

    #[test]
    fn webp_and_bare_tiff_exif_are_read_too() {
        let e = Exif {
            model: Some("X100VI"),
            make: Some("FUJIFILM"),
            orientation: Some(6),
            ..Exif::default()
        };
        let p = parse(&webp_with(&e));
        assert_eq!(rows(&p), [("Camera", "FUJIFILM X100VI")]);
        assert_eq!(p.orientation, 6);
        assert_eq!(parse(&tiff(&e)).orientation, 6);
    }

    #[test]
    fn truncated_and_garbage_files_read_as_nothing_without_panicking() {
        let jpeg = jpeg_with(&plain_jpeg(16, 8), &Exif::canon());
        let webp = webp_with(&Exif::canon());
        let tif = tiff(&Exif::canon());
        for whole in [&jpeg, &webp, &tif] {
            for cut in (0..whole.len().min(600)).step_by(7) {
                let p = parse(&whole[..cut]);
                assert!(p.orientation >= 1 && p.orientation <= 8);
            }
        }
        // The APP1 segment cut short inside the TIFF data.
        assert_eq!(parse(&jpeg[..40]), Photo::default());
        let mut noise = 0x2545_f491_u32;
        let mut junk = Vec::new();
        for _ in 0..4096 {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            junk.push(noise as u8);
        }
        for head in [
            &b"\xff\xd8\xff\xe1"[..],
            b"II*\0",
            b"MM\0*",
            b"RIFF\0\0\0\0WEBP",
        ] {
            let mut f = head.to_vec();
            f.extend_from_slice(&junk);
            assert_eq!(parse(&f).camera, Vec::new());
        }
        // An IFD claiming a huge count, and offsets pointing past the end.
        let evil = b"II*\0\x08\0\0\0\xff\xff\x0f\x01\x02\0\xff\xff\xff\x7f\xf0\xff\xff\xff";
        assert_eq!(parse(evil), Photo::default());
        assert_eq!(parse(&[]), Photo::default());
    }

    #[test]
    fn a_file_is_read_only_up_to_the_cap() {
        let dir = std::env::temp_dir().join(format!("robin-photo-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // EXIF that only starts past the cap is never reached.
        let mut late = vec![0xff, 0xd8];
        late.extend(std::iter::repeat_n(0u8, HEADER_CAP as usize + 16));
        let canon = jpeg_with(&plain_jpeg(16, 8), &Exif::canon());
        late.extend_from_slice(&canon[2..]);
        std::fs::write(dir.join("late.jpg"), &late).unwrap();
        assert_eq!(read(&dir.join("late.jpg")), Photo::default());
        std::fs::write(dir.join("ok.jpg"), &canon).unwrap();
        assert_eq!(read(&dir.join("ok.jpg")).camera.len(), 6);
        assert_eq!(read(&dir.join("missing.jpg")), Photo::default());
        assert_eq!(read(&dir), Photo::default(), "a folder is not a photo");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exif_past_the_probe_is_still_read() {
        let dir = std::env::temp_dir().join(format!("robin-photo-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let canon = jpeg_with(&plain_jpeg(16, 8), &Exif::canon());
        // EXIF starts after the 64 KiB probe but inside the 512 KiB cap.
        let mut mid = vec![0xff, 0xd8];
        mid.extend(std::iter::repeat_n(0u8, HEADER_PROBE as usize + 16));
        mid.extend_from_slice(&canon[2..]);
        std::fs::write(dir.join("mid.jpg"), &mid).unwrap();
        assert_eq!(read(&dir.join("mid.jpg")).camera.len(), 6);
        // And a normal JPEG is still found in the probe, not only after.
        std::fs::write(dir.join("ok.jpg"), &canon).unwrap();
        assert_eq!(read(&dir.join("ok.jpg")).camera.len(), 6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn formatting_rules() {
        assert_eq!(
            exposure_line(Some(2.5), Some(2.8), None).unwrap(),
            "2.5 s · f/2.8"
        );
        assert_eq!(
            exposure_line(Some(1.0 / 8000.0), None, None).unwrap(),
            "1/8000 s"
        );
        assert_eq!(exposure_line(Some(0.3), None, None).unwrap(), "1/3 s");
        assert_eq!(exposure_line(None, None, None), None);
        assert_eq!(
            focal_line(Some(50.0), Some(75)).unwrap(),
            "50 mm (75 mm equiv.)"
        );
        assert_eq!(focal_line(Some(23.0), Some(23)).unwrap(), "23 mm");
        assert_eq!(focal_line(None, None), None);
        assert_eq!(taken("0000:00:00 00:00:00"), None);
        assert_eq!(taken("    :  :     :  :  "), None);
        assert_eq!(taken("2026:13:01 10:00:00"), None);
        assert_eq!(
            camera_name(Some("NIKON CORPORATION".into()), Some("NIKON Z 6".into())).unwrap(),
            "NIKON Z 6"
        );
        assert_eq!(camera_name(Some("Apple".into()), None).unwrap(), "Apple");
        let south = Location {
            lat: -33.8568,
            lon: -151.2153,
            alt: Some(-12.4),
        };
        assert_eq!(south.coords(), "33.8568° S, 151.2153° W");
        assert_eq!(south.altitude().unwrap(), "12 m below sea level");
    }

    #[test]
    fn orientation_turns_pixels_upright() {
        // Red on the left; orientation 6 means "turn 90° clockwise".
        let img = image::RgbaImage::from_fn(4, 2, |x, _| {
            image::Rgba(if x == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 255, 255]
            })
        });
        let up = upright(img.clone(), 6);
        assert_eq!(up.dimensions(), (2, 4));
        assert_eq!(
            up.get_pixel(1, 0).0,
            [255, 0, 0, 255],
            "left edge is now on top"
        );
        assert_eq!(upright(img.clone(), 1), img);
        assert_eq!(upright(img.clone(), 0), img, "nonsense is upright");
        assert_eq!(upright(img.clone(), 3).get_pixel(3, 1).0, [255, 0, 0, 255]);
    }
}
