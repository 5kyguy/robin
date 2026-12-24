//! Thumbnails for the browser's grid, made off the UI thread.
//!
//! Each still image in view (and a screen either side of it) gets a
//! tile-sized picture from the picture decoder, which reads a fresh
//! freedesktop thumbnail when there is one and otherwise decodes the file
//! upright within the viewer's limits. A picture decoded from the file
//! itself is written to the thumbnail cache, marked upright, so the next
//! visit, and other apps, find it there.
//!
//! GridThumbs remembers what each file showed, keyed by path and the
//! file's mtime and size from the listing, so a file that is overwritten
//! or replaced gets a new thumbnail and a file that failed stays on its
//! placeholder without being tried again until it changes. Results carry
//! the folder generation they were started for; one from a folder the
//! grid has since left is dropped.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::model::Entry;

/// Longest side of a grid thumbnail's pixels: the large cache size,
/// enough for the largest tile (208px) on a 1.5x display.
pub const GRID_SIDE: u32 = crate::thumbs::LARGE;
/// Thumbnails kept decoded; the least recently wanted are dropped past
/// this. A screen of the largest grid holds well under this many.
pub const KEEP: usize = 192;
/// Thumbnails made in one batch on the worker.
pub const BATCH: usize = 16;

/// A file's identity in the listing: its mtime in whole seconds (as the
/// thumbnail stamp records it) and its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Stamp {
    pub mtime: u64,
    pub len: u64,
}

impl Stamp {
    pub fn of(e: &Entry) -> Self {
        Self {
            mtime: e
                .mtime
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            len: e.len,
        }
    }
}

/// Whether the grid asks for a thumbnail of the entry: a still image the
/// viewer shows (JPEG, PNG, GIF, WebP, BMP, TIFF, HEIC/HEIF and the RAW
/// extensions), never a folder. Videos, PDFs and other files keep their
/// icon (or, in mock frames, their bundled sample thumbnail).
pub fn thumbnailable(e: &Entry) -> bool {
    !e.is_dir && crate::viewer::showable(Path::new(&e.name))
}

/// Pixels ready for Slint, made on the worker.
pub type Px = slint::SharedPixelBuffer<slint::Rgba8Pixel>;

/// One file to make a thumbnail of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Want {
    pub path: PathBuf,
    pub stamp: Stamp,
}

/// A batch of thumbnails for the worker.
#[derive(Clone, Debug)]
pub struct GridJob {
    pub generation: u64,
    pub wants: Vec<Want>,
    pub cache: Option<PathBuf>,
    pub size: crate::thumbs::ThumbSize,
}

/// A finished batch: per file, its pixels or None if it has none.
#[derive(Debug)]
pub struct GridDone {
    pub generation: u64,
    pub made: Vec<(Want, Option<Px>)>,
}

impl GridJob {
    pub fn perform(self) -> GridDone {
        let made = self
            .wants
            .iter()
            .map(|w| (w.clone(), make(&w.path, self.cache.as_deref(), self.size)))
            .collect();
        GridDone {
            generation: self.generation,
            made,
        }
    }
}

/// Run a batch, turning a panic in a decoder into "no thumbnail" for
/// every file in it, so the batch always reports back.
pub fn guard(job: GridJob) -> GridDone {
    let failed = job.clone();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.perform())).unwrap_or_else(|_| {
        GridDone {
            generation: failed.generation,
            made: failed.wants.into_iter().map(|w| (w, None)).collect(),
        }
    })
}

/// The thumbnail pixels of a file: from a fresh cached thumbnail, or
/// decoded from the file and then stored in the cache.
pub fn make(path: &Path, cache: Option<&Path>, size: crate::thumbs::ThumbSize) -> Option<Px> {
    let cached = cache.and_then(|c| crate::picture::cached_thumbnail(path, c));
    let img = crate::picture::tile(path, GRID_SIDE, cache).ok()?;
    if cached.is_none() {
        if let (Some(cache), Ok(meta)) = (cache, std::fs::metadata(path)) {
            if let Ok(mtime) = meta.modified() {
                let _ = crate::thumbs::store_rgba(
                    &crate::thumbs::ThumbRequest {
                        source: path,
                        cache_home: cache,
                        size,
                        mtime,
                    },
                    img.as_raw(),
                    img.width(),
                    img.height(),
                );
            }
        }
    }
    let (w, h) = img.dimensions();
    (w > 0 && h > 0).then(|| Px::clone_from_slice(img.as_raw(), w, h))
}

/// What the grid knows about its thumbnails.
#[derive(Default)]
pub struct GridThumbs {
    /// Bumped when the grid moves to another folder: batches started
    /// before land stale.
    generation: u64,
    dir: Option<PathBuf>,
    /// Decoded thumbnails by path, with the stamp they were made for.
    have: HashMap<PathBuf, (Stamp, slint::Image)>,
    /// Paths with a thumbnail, least recently wanted first.
    order: VecDeque<PathBuf>,
    /// Files whose thumbnail failed, with the stamp that failed.
    failed: HashMap<PathBuf, Stamp>,
    /// Files in the batch on the worker.
    pending: HashSet<PathBuf>,
    running: bool,
}

impl GridThumbs {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The grid shows dir. Moving to another folder bumps the
    /// generation, so batches still out for the old one land stale, and
    /// forgets what failed there.
    pub fn show_dir(&mut self, dir: &Path) {
        if self.dir.as_deref() == Some(dir) {
            return;
        }
        if self.dir.is_some() {
            self.generation += 1;
        }
        self.dir = Some(dir.to_path_buf());
        self.pending.clear();
        self.running = false;
        self.failed.retain(|p, _| p.parent() == Some(dir));
    }

    /// The thumbnail to draw for a path as stamp describes it now, if
    /// one is decoded for exactly that stamp.
    pub fn image(&self, path: &Path, stamp: Stamp) -> Option<slint::Image> {
        self.have
            .get(path)
            .filter(|(s, _)| *s == stamp)
            .map(|(_, img)| img.clone())
    }

    /// Whether a path at stamp still needs a thumbnail made.
    pub fn missing(&self, path: &Path, stamp: Stamp) -> bool {
        self.image(path, stamp).is_none()
            && self.failed.get(path) != Some(&stamp)
            && !self.pending.contains(path)
    }

    /// Start a batch of wants unless one is already out. Returns the
    /// batch to run, if any.
    pub fn start(&mut self, wants: Vec<Want>) -> Option<(u64, Vec<Want>)> {
        if self.running || wants.is_empty() {
            return None;
        }
        let wants: Vec<Want> = wants.into_iter().take(BATCH).collect();
        self.running = true;
        self.pending.extend(wants.iter().map(|w| w.path.clone()));
        Some((self.generation, wants))
    }

    /// A batch came back. Returns false, keeping nothing, if it was
    /// started for a folder the grid has left. Otherwise each result is
    /// kept only if current still lists that file with that stamp;
    /// failures are remembered for their stamp.
    pub fn land(
        &mut self,
        done: GridDone,
        mut current: impl FnMut(&Path) -> Option<Stamp>,
    ) -> bool {
        if done.generation != self.generation {
            return false;
        }
        self.running = false;
        for (want, px) in done.made {
            self.pending.remove(&want.path);
            if current(&want.path) != Some(want.stamp) {
                continue;
            }
            match px {
                Some(px) => {
                    self.failed.remove(&want.path);
                    self.remember(want.path, want.stamp, slint::Image::from_rgba8(px));
                }
                None => {
                    self.failed.insert(want.path, want.stamp);
                }
            }
        }
        true
    }

    fn remember(&mut self, path: PathBuf, stamp: Stamp, img: slint::Image) {
        self.order.retain(|p| p != &path);
        self.order.push_back(path.clone());
        self.have.insert(path, (stamp, img));
        while self.have.len() > KEEP {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            self.have.remove(&old);
        }
    }

    /// Mark a path as wanted just now, so it is dropped last.
    pub fn touch(&mut self, path: &Path) {
        if self.have.contains_key(path) && self.order.back().is_none_or(|p| p != path) {
            self.order.retain(|p| p != path);
            self.order.push_back(path.to_path_buf());
        }
    }

    #[cfg(test)]
    pub fn failed_count(&self) -> usize {
        self.failed.len()
    }

    #[cfg(test)]
    pub fn is_running(&self) -> bool {
        self.running
    }
}

/// The grid lines in view, widened by one screen either side, as a
/// range of line indices. scroll is the grid's viewport-y (0 or
/// negative), view_h its visible height and line_h one line.
pub fn nearby_lines(
    scroll: f32,
    view_h: f32,
    line_h: f32,
    lines: usize,
    columns: usize,
) -> std::ops::Range<usize> {
    let line_h = line_h.max(1.0);
    let top = (-scroll).max(0.0);
    let first = (top / line_h).floor() as usize;
    // Before the first layout the height is 0: assume a few screens'
    // worth of tiles rather than none.
    let shown = if view_h > 0.0 {
        (view_h / line_h).ceil() as usize + 1
    } else {
        (48 / columns.max(1)).max(2)
    };
    let start = first.saturating_sub(shown);
    let end = first.saturating_add(shown * 2).min(lines);
    start.min(end)..end
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(label: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("robin-gridthumbs-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/testdata")
            .join(name)
    }

    fn entry(name: &str, dir: bool) -> Entry {
        Entry {
            name: name.into(),
            is_dir: dir,
            is_symlink: false,
            len: 1,
            mtime: UNIX_EPOCH,
            mode: 0o644,
        }
    }

    fn px(done: &GridDone, i: usize) -> Option<(u32, u32)> {
        done.made[i].1.as_ref().map(|p| (p.width(), p.height()))
    }

    #[test]
    fn every_still_image_format_gets_a_thumbnail_and_other_files_do_not() {
        for name in [
            "a.jpg", "a.JPEG", "a.png", "a.gif", "a.webp", "a.bmp", "a.tif", "a.tiff", "a.heic",
            "a.HEIF", "a.dng", "a.cr2", "a.cr3", "a.nef", "a.arw", "a.raf", "a.rw2", "a.orf",
        ] {
            assert!(thumbnailable(&entry(name, false)), "{name}");
        }
        for name in [
            "clip.mp4",
            "clip.mkv",
            "song.flac",
            "doc.pdf",
            "a.txt",
            "a.tar.zst",
            "noext",
        ] {
            assert!(!thumbnailable(&entry(name, false)), "{name}");
        }
        assert!(!thumbnailable(&entry("photos.png", true)), "a folder");
    }

    #[test]
    fn png_jpeg_heic_and_raw_thumbnails_are_made_upright_and_cached() {
        let root = tmp("formats");
        let cache = root.join("cache");
        let pics = root.join("pics");
        fs::create_dir_all(&pics).unwrap();
        crate::thumbs::write_fixture_stills(&pics).unwrap();
        // A sideways phone JPEG: stored 64x32, EXIF Orientation 6 asks
        // for a quarter turn clockwise, so upright it is 32x64.
        let side = pics.join("phone.jpg");
        fs::write(
            &side,
            crate::photo::fixture::jpeg_with(
                &crate::photo::fixture::plain_jpeg(64, 32),
                &crate::photo::fixture::Exif {
                    orientation: Some(6),
                    ..crate::photo::fixture::Exif::phone()
                },
            ),
        )
        .unwrap();
        let png = pics.join("portrait.png");
        image::RgbaImage::from_pixel(60, 120, image::Rgba([200, 40, 40, 255]))
            .save(&png)
            .unwrap();
        let heic = pics.join("cantina.heic");
        fs::copy(fixture("libheif_grid.heic"), &heic).unwrap();
        let raw = pics.join("dawn.dng");
        fs::copy(fixture("preview.dng"), &raw).unwrap();
        let turned = pics.join("dusk.dng");
        fs::copy(fixture("oriented.dng"), &turned).unwrap();

        for path in [&png, &heic, &raw, &side, &turned] {
            let got = make(path, Some(&cache), crate::thumbs::ThumbSize::Normal)
                .unwrap_or_else(|| panic!("{}", path.display()));
            assert!(got.width() <= GRID_SIDE && got.height() <= GRID_SIDE);
            let cached = crate::picture::cached_thumbnail(path, &cache)
                .unwrap_or_else(|| panic!("cached {}", path.display()));
            let stamp = crate::thumbs::stamp(&cached).unwrap();
            assert!(
                stamp.robins && stamp.upright,
                "{}: {stamp:?}",
                path.display()
            );
        }
        // The sideways phone photo comes out portrait, as it is shown.
        let got = make(&side, Some(&cache), crate::thumbs::ThumbSize::Normal).unwrap();
        assert!(got.height() > got.width());
        // So does the RAW turned by EXIF Orientation 6, whose unturned
        // twin is landscape.
        let dawn = make(&raw, Some(&cache), crate::thumbs::ThumbSize::Normal).unwrap();
        let dusk = make(&turned, Some(&cache), crate::thumbs::ThumbSize::Normal).unwrap();
        assert!(dawn.width() > dawn.height());
        assert!(dusk.height() > dusk.width());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_broken_image_fails_quietly_and_is_not_tried_again_until_it_changes() {
        let root = tmp("broken");
        let bad = root.join("broken-shot.dng");
        fs::copy(fixture("broken.dng"), &bad).unwrap();
        let bad_heic = root.join("broken-photo.heic");
        let good = fs::read(fixture("libheif_1024.heic")).unwrap();
        fs::write(&bad_heic, &good[..good.len() / 3]).unwrap();
        let stamp = Stamp { mtime: 1, len: 1 };
        let done = guard(GridJob {
            generation: 0,
            wants: [&bad, &bad_heic]
                .iter()
                .map(|p| Want {
                    path: (*p).clone(),
                    stamp,
                })
                .collect(),
            cache: Some(root.join("cache")),
            size: crate::thumbs::ThumbSize::Normal,
        });
        assert!(px(&done, 0).is_none() && px(&done, 1).is_none());

        let mut g = GridThumbs::default();
        g.show_dir(&root);
        let (_, wants) = g
            .start(vec![
                Want {
                    path: bad.clone(),
                    stamp,
                },
                Want {
                    path: bad_heic.clone(),
                    stamp,
                },
            ])
            .unwrap();
        assert_eq!(wants.len(), 2);
        assert!(g.land(done, |_| Some(stamp)));
        assert_eq!(g.failed_count(), 2);
        // Unchanged, neither is asked for again; changed, it is.
        assert!(!g.missing(&bad, stamp));
        assert!(g.missing(&bad, Stamp { mtime: 2, len: 1 }));
        assert!(g.image(&bad, stamp).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_batch_from_the_folder_the_grid_left_is_dropped() {
        let root = tmp("stale");
        let a = root.join("a");
        let b = root.join("b");
        let mut g = GridThumbs::default();
        g.show_dir(&a);
        let stamp = Stamp { mtime: 1, len: 1 };
        let path = a.join("p.png");
        let (generation, _) = g
            .start(vec![Want {
                path: path.clone(),
                stamp,
            }])
            .unwrap();
        g.show_dir(&b);
        assert_ne!(g.generation(), generation);
        let done = GridDone {
            generation,
            made: vec![(
                Want {
                    path: path.clone(),
                    stamp,
                },
                Some(Px::new(2, 2)),
            )],
        };
        assert!(!g.land(done, |_| Some(stamp)));
        assert!(g.image(&path, stamp).is_none());
        // The new folder can start its own batch right away.
        assert!(!g.is_running());
        assert!(g
            .start(vec![Want {
                path: b.join("q.png"),
                stamp
            }])
            .is_some());
    }

    #[test]
    fn a_changed_file_drops_its_old_thumbnail_and_a_late_result_for_it() {
        let path = PathBuf::from("/pics/p.png");
        let old = Stamp { mtime: 1, len: 10 };
        let new = Stamp { mtime: 2, len: 12 };
        let mut g = GridThumbs::default();
        g.show_dir(Path::new("/pics"));
        let (generation, _) = g
            .start(vec![Want {
                path: path.clone(),
                stamp: old,
            }])
            .unwrap();
        // The file is overwritten while its thumbnail is being made.
        let done = GridDone {
            generation,
            made: vec![(
                Want {
                    path: path.clone(),
                    stamp: old,
                },
                Some(Px::new(2, 2)),
            )],
        };
        assert!(g.land(done, |_| Some(new)));
        assert!(g.image(&path, old).is_none() && g.image(&path, new).is_none());
        assert!(g.missing(&path, new));
        // The new stamp's thumbnail lands and shows; the old one doesn't.
        let (generation, _) = g
            .start(vec![Want {
                path: path.clone(),
                stamp: new,
            }])
            .unwrap();
        let done = GridDone {
            generation,
            made: vec![(
                Want {
                    path: path.clone(),
                    stamp: new,
                },
                Some(Px::new(3, 2)),
            )],
        };
        assert!(g.land(done, |_| Some(new)));
        assert!(g.image(&path, new).is_some());
        assert!(g.image(&path, old).is_none());
        assert!(!g.missing(&path, new));
    }

    #[test]
    fn only_one_batch_runs_at_a_time_and_a_batch_is_bounded() {
        let mut g = GridThumbs::default();
        g.show_dir(Path::new("/pics"));
        let wants: Vec<Want> = (0..BATCH * 3)
            .map(|i| Want {
                path: PathBuf::from(format!("/pics/{i}.png")),
                stamp: Stamp { mtime: 1, len: 1 },
            })
            .collect();
        let (generation, batch) = g.start(wants.clone()).unwrap();
        assert_eq!(batch.len(), BATCH);
        assert!(g.start(wants).is_none(), "one batch at a time");
        let stamp = Stamp { mtime: 1, len: 1 };
        let done = GridDone {
            generation,
            made: batch
                .into_iter()
                .map(|w| (w, Some(Px::new(1, 1))))
                .collect(),
        };
        assert!(g.land(done, |_| Some(stamp)));
        assert!(!g.is_running());
    }

    #[test]
    fn nearby_lines_cover_the_view_and_a_screen_either_side() {
        // 10 lines of 100px, 300px in view, scrolled down 400px.
        assert_eq!(nearby_lines(-400.0, 300.0, 100.0, 10, 4), 0..10);
        assert_eq!(nearby_lines(-2000.0, 300.0, 100.0, 100, 4), 16..28);
        let r = nearby_lines(0.0, 0.0, 100.0, 100, 4);
        assert_eq!(r.start, 0);
        assert!(r.end >= 2 && r.end < 100);
    }
}
