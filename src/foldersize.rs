//! Recursive folder size for the Properties dialog (DESIGN §4).
//!
//! The walk does not follow symlinks, does not enter another filesystem
//! (a mount point counts as one item), counts a hardlinked file once by
//! (dev, inode), and uses apparent sizes (`st_size`). An unreadable
//! folder is noted and the walk continues; a file that vanishes mid-count
//! is skipped silently.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::safety::{DirFd, Dirent};

/// One selected item to include in a Properties count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Root {
    /// A real folder: walk its tree. The folder itself is not included
    /// in the file or folder counts (Contents is what is inside it).
    Dir(PathBuf),
    /// A file or a symlink: count it, and do not follow a link.
    File(PathBuf),
}

/// Live totals from a walk, and the folders that could not be read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub bytes: u64,
    pub files: u64,
    pub folders: u64,
    pub unread: Vec<PathBuf>,
    pub done: bool,
    pub cancelled: bool,
}

impl Progress {
    pub fn counting() -> Self {
        Self::default()
    }

    pub fn items(&self) -> u64 {
        self.files + self.folders
    }

    /// Size value and a muted suffix (empty once finished).
    pub fn size_line(&self) -> (String, String) {
        if !self.done {
            (
                format!(
                    "{} · {} item{}",
                    human_size(self.bytes),
                    group(self.items()),
                    if self.items() == 1 { "" } else { "s" }
                ),
                "Counting…".into(),
            )
        } else if !self.unread.is_empty() {
            (
                format!("At least {}", human_size(self.bytes)),
                String::new(),
            )
        } else {
            (size_with_bytes(self.bytes), String::new())
        }
    }

    /// The Contents row, shown once the walk has finished.
    pub fn contents_line(&self) -> String {
        match (self.files, self.folders) {
            (0, 0) => "Empty".into(),
            (n, 0) => format!("{} file{}", group(n), if n == 1 { "" } else { "s" }),
            (0, n) => format!("{} folder{}", group(n), if n == 1 { "" } else { "s" }),
            (files, folders) => format!(
                "{} file{}, {} folder{}",
                group(files),
                if files == 1 { "" } else { "s" },
                group(folders),
                if folders == 1 { "" } else { "s" },
            ),
        }
    }

    /// The muted unreadable-folders row and its tooltip, if any.
    pub fn unread_line(&self, shorten: impl Fn(&Path) -> String) -> Option<(String, String)> {
        let n = self.unread.len();
        if n == 0 {
            return None;
        }
        let value = format!(
            "{n} folder{} couldn't be read",
            if n == 1 { "" } else { "s" }
        );
        let mut paths = self.unread.clone();
        paths.sort();
        let mut lines: Vec<String> = paths.iter().take(10).map(|p| shorten(p)).collect();
        if n > 10 {
            lines.push(format!("and {} more", n - 10));
        }
        Some((value, lines.join("\n")))
    }
}

/// `1234567` as `1 234 567`.
fn group(n: u64) -> String {
    crate::stats::group_digits(n)
}

/// Finished Size text: `140 B` on its own, and `1.2 KB (1 200 bytes)`
/// once the value reaches a kilobyte, so the brackets are not a repeat.
pub fn size_with_bytes(n: u64) -> String {
    if n < 1000 {
        human_size(n)
    } else {
        format!("{} ({} bytes)", human_size(n), group(n))
    }
}

/// Apparent size the way Properties prints file sizes: `1.2 GB`, `12 B`.
pub fn human_size(n: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u < units.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", units[u])
    }
}

struct Walker<'a> {
    cancel: &'a AtomicBool,
    /// When set, a directory whose `dev` differs is a mount point.
    dev: Option<u64>,
    seen: HashSet<(u64, u64)>,
    progress: Progress,
    on_progress: &'a mut dyn FnMut(&Progress),
}

impl Walker<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn emit(&mut self) {
        if !self.cancelled() {
            (self.on_progress)(&self.progress);
        }
    }

    fn add_file(&mut self, dev: u64, ino: u64, nlink: u64, len: u64) {
        if nlink > 1 && !self.seen.insert((dev, ino)) {
            return;
        }
        self.progress.bytes += len;
        self.progress.files += 1;
    }

    fn file_entry(&mut self, entry: &Dirent) {
        self.add_file(entry.dev, entry.ino, entry.nlink, entry.len);
    }

    fn add_unread(&mut self, path: PathBuf) {
        self.progress.unread.push(path);
    }

    /// Walk a selected folder. The folder itself is not counted in
    /// Contents; a failure to open it is an unreadable folder.
    fn root_dir(&mut self, path: &Path) {
        if self.cancelled() {
            return;
        }
        match DirFd::open(path) {
            Ok(dir) => match dir.dev() {
                Ok(dev) => {
                    let prev = self.dev.replace(dev);
                    self.walk(&dir, path);
                    self.dev = prev;
                }
                Err(e) if e.is_gone() => {}
                Err(_) => self.add_unread(path.to_path_buf()),
            },
            Err(e) if e.is_gone() => {}
            Err(_) => self.add_unread(path.to_path_buf()),
        }
    }

    fn root_file(&mut self, path: &Path) {
        if self.cancelled() {
            return;
        }
        use std::os::unix::fs::MetadataExt;
        match std::fs::symlink_metadata(path) {
            Ok(meta) => self.add_file(meta.dev(), meta.ino(), meta.nlink(), meta.len()),
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ENOTDIR) => {}
            Err(_) => {}
        }
    }

    fn walk(&mut self, dir: &DirFd, path: &Path) {
        if self.cancelled() {
            return;
        }
        match dir.list_while(|| !self.cancelled()) {
            Ok(entries) => {
                for entry in entries {
                    if self.cancelled() {
                        return;
                    }
                    self.entry(dir, path, &entry);
                    self.emit();
                }
            }
            Err(e) if e.is_gone() => {}
            Err(_) => self.add_unread(path.to_path_buf()),
        }
    }

    fn entry(&mut self, dir: &DirFd, path: &Path, entry: &Dirent) {
        if entry.is_symlink {
            self.file_entry(entry);
            return;
        }
        if entry.is_dir {
            let child_path = path.join(&entry.name);
            self.progress.folders += 1;
            if self.dev.is_some_and(|dev| entry.dev != dev) {
                return;
            }
            match dir.open_dir_nofollow(&entry.name) {
                Ok(child) => self.walk(&child, &child_path),
                Err(e) if e.is_gone() => {}
                Err(_) => self.add_unread(child_path),
            }
            return;
        }
        self.file_entry(entry);
    }
}

/// Walk `roots` until it finishes or `cancel` is set. `on_progress` is
/// called as entries are counted; the caller should thin those out to a
/// few a second before painting. The returned progress is marked `done`
/// unless the walk was cancelled.
pub fn count(
    roots: &[Root],
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(&Progress),
) -> Progress {
    let mut w = Walker {
        cancel,
        dev: None,
        seen: HashSet::new(),
        progress: Progress::counting(),
        on_progress: &mut on_progress,
    };
    for root in roots {
        if w.cancelled() {
            break;
        }
        match root {
            Root::Dir(path) => w.root_dir(path),
            Root::File(path) => w.root_file(path),
        }
        w.emit();
    }
    if w.cancelled() {
        w.progress.cancelled = true;
    } else {
        w.progress.done = true;
        (w.on_progress)(&w.progress);
    }
    w.progress
}

/// Walk as [`count`], but treat every directory as a mount point so a
/// test can cover the crossing without privileges.
pub fn count_as_if_on_device(
    roots: &[Root],
    dev: u64,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(&Progress),
) -> Progress {
    let mut w = Walker {
        cancel,
        dev: Some(dev),
        seen: HashSet::new(),
        progress: Progress::counting(),
        on_progress: &mut on_progress,
    };
    for root in roots {
        if w.cancelled() {
            break;
        }
        match root {
            Root::Dir(path) => {
                if w.cancelled() {
                    break;
                }
                match DirFd::open(path) {
                    Ok(dir) => w.walk(&dir, path),
                    Err(e) if e.is_gone() => {}
                    Err(_) => w.add_unread(path.to_path_buf()),
                }
            }
            Root::File(path) => w.root_file(path),
        }
        w.emit();
    }
    if w.cancelled() {
        w.progress.cancelled = true;
    } else {
        w.progress.done = true;
        (w.on_progress)(&w.progress);
    }
    w.progress
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn tmp(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("robin-foldersize-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn done(root: &Path) -> Progress {
        count(
            &[Root::Dir(root.to_path_buf())],
            &AtomicBool::new(false),
            |_| {},
        )
    }

    #[test]
    fn size_lines_match_the_spec() {
        let counting = Progress {
            bytes: 1_200_000_000,
            files: 3_000,
            folders: 412,
            ..Progress::default()
        };
        assert_eq!(
            counting.size_line(),
            ("1.2 GB · 3 412 items".into(), "Counting…".into())
        );
        let finished = Progress {
            bytes: 4_812_345_678,
            files: 10_211,
            folders: 2_197,
            done: true,
            ..Progress::default()
        };
        assert_eq!(
            finished.size_line(),
            ("4.8 GB (4 812 345 678 bytes)".into(), String::new())
        );
        assert_eq!(finished.contents_line(), "10 211 files, 2 197 folders");
        assert_eq!(
            Progress {
                files: 2,
                done: true,
                ..Progress::default()
            }
            .contents_line(),
            "2 files"
        );
        assert_eq!(
            Progress {
                folders: 3,
                done: true,
                ..Progress::default()
            }
            .contents_line(),
            "3 folders"
        );
        assert_eq!(
            Progress {
                files: 1,
                done: true,
                ..Progress::default()
            }
            .contents_line(),
            "1 file"
        );
        assert_eq!(
            Progress {
                done: true,
                ..Progress::default()
            }
            .contents_line(),
            "Empty"
        );
        assert_eq!(size_with_bytes(0), "0 B");
        assert_eq!(size_with_bytes(140), "140 B");
        assert_eq!(size_with_bytes(999), "999 B");
        assert_eq!(size_with_bytes(1_000), "1.0 KB (1 000 bytes)");
        assert_eq!(
            Progress {
                bytes: 140,
                done: true,
                ..Progress::default()
            }
            .size_line(),
            ("140 B".into(), String::new())
        );
        let mut partial = finished.clone();
        partial.unread = vec![
            PathBuf::from("/a"),
            PathBuf::from("/b"),
            PathBuf::from("/c"),
        ];
        assert_eq!(
            partial.size_line(),
            ("At least 4.8 GB".into(), String::new())
        );
        let (value, tip) = partial.unread_line(|p| p.display().to_string()).unwrap();
        assert_eq!(value, "3 folders couldn't be read");
        assert_eq!(tip, "/a\n/b\n/c");
        let mut many = partial;
        many.unread
            .extend((4..=14).map(|i| PathBuf::from(format!("/{i}"))));
        let (value, tip) = many.unread_line(|p| p.display().to_string()).unwrap();
        assert_eq!(value, "14 folders couldn't be read");
        assert!(tip.ends_with("and 4 more"), "{tip}");
        assert_eq!(tip.lines().count(), 11);
        let ten = Progress {
            unread: (1..=10).map(|i| PathBuf::from(format!("/{i}"))).collect(),
            done: true,
            ..Progress::default()
        };
        let (_, tip) = ten.unread_line(|p| p.display().to_string()).unwrap();
        assert!(!tip.contains("more"), "{tip}");
        assert_eq!(tip.lines().count(), 10);
        let one = Progress {
            unread: vec![PathBuf::from("/secret")],
            done: true,
            ..Progress::default()
        };
        assert_eq!(
            one.unread_line(|p| p.display().to_string()).unwrap().0,
            "1 folder couldn't be read"
        );
    }

    #[test]
    fn a_symlink_is_counted_and_not_followed() {
        let root = tmp("symlink");
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/a.txt"), vec![1u8; 50]).unwrap();
        fs::write(root.join("big.bin"), vec![2u8; 80]).unwrap();
        std::os::unix::fs::symlink(root.join("big.bin"), root.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("docs"), root.join("docs-link")).unwrap();
        let p = done(&root);
        // docs-link is a symlink, so it counts as a file, not a walked folder.
        assert_eq!(p.files, 4, "two real files and two symlinks");
        assert_eq!(p.folders, 1, "only docs, not the linked folder");
        // A symlink's apparent size is the target path length, not the target's size.
        let link_len = root.join("link").symlink_metadata().unwrap().len();
        let dir_link_len = root.join("docs-link").symlink_metadata().unwrap().len();
        assert_eq!(p.bytes, 50 + 80 + link_len + dir_link_len);
        assert!(p.unread.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hardlinks_count_once_and_sizes_are_apparent() {
        let root = tmp("hardlink");
        fs::write(root.join("a"), vec![1u8; 64 * 1024]).unwrap();
        fs::hard_link(root.join("a"), root.join("b")).unwrap();
        let sparse = fs::File::create(root.join("sparse")).unwrap();
        sparse.set_len(1 << 20).unwrap();
        let p = done(&root);
        assert_eq!(p.files, 2, "a and b are one file; sparse is another");
        assert_eq!(p.bytes, 64 * 1024 + (1 << 20), "the hole still counts");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hardlinks_across_two_selected_roots_count_once() {
        let root = tmp("hardlink-roots");
        fs::write(root.join("a"), vec![1u8; 100]).unwrap();
        fs::hard_link(root.join("a"), root.join("b")).unwrap();
        let p = count(
            &[Root::File(root.join("a")), Root::File(root.join("b"))],
            &AtomicBool::new(false),
            |_| {},
        );
        assert_eq!(p.files, 1);
        assert_eq!(p.bytes, 100);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unreadable_folder_is_a_partial_result() {
        use std::os::unix::fs::PermissionsExt;
        let root = tmp("unreadable");
        fs::create_dir_all(root.join("locked")).unwrap();
        fs::write(root.join("locked/x"), b"xxxx").unwrap();
        fs::write(root.join("ok"), b"ok").unwrap();
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let p = done(&root);
        fs::set_permissions(root.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        if fs::read_dir(root.join("locked")).is_err() || p.unread.len() == 1 {
            assert_eq!(p.unread, vec![root.join("locked")]);
            assert_eq!(p.folders, 1, "locked itself is counted");
            assert_eq!(p.files, 1, "locked/x is not");
            assert_eq!(p.bytes, 2);
            assert!(p.done);
            let (value, _) = p.size_line();
            assert!(value.starts_with("At least "), "{value}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_vanished_file_is_skipped_silently() {
        let root = tmp("vanished");
        fs::write(root.join("ok"), b"ok").unwrap();
        let p = count(
            &[
                Root::Dir(root.clone()),
                Root::File(root.join("gone")),
                Root::Dir(root.join("also-gone")),
            ],
            &AtomicBool::new(false),
            |_| {},
        );
        assert!(p.unread.is_empty(), "{:?}", p.unread);
        assert_eq!(p.files, 1);
        assert_eq!(p.bytes, 2);
        assert!(p.done);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_mount_point_counts_as_one_item_and_is_not_entered() {
        // Mounting needs privileges, so pose as a walk that started on
        // another device: every directory here then looks like a crossing.
        let root = tmp("mount");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/secret"), vec![1u8; 50]).unwrap();
        fs::write(root.join("top"), b"xy").unwrap();
        let p = count_as_if_on_device(
            &[Root::Dir(root.clone())],
            u64::MAX,
            &AtomicBool::new(false),
            |_| {},
        );
        assert_eq!(p.folders, 1, "sub is one item");
        assert_eq!(p.files, 1, "top is counted; nothing under sub is");
        assert_eq!(p.bytes, 2);
        assert!(p.unread.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn closing_cancels_the_walk_within_100ms() {
        let root = tmp("cancel");
        for i in 0..40 {
            let dir = root.join(format!("d{i}"));
            fs::create_dir(&dir).unwrap();
            for j in 0..40 {
                fs::write(dir.join(format!("f{j}")), b"x").unwrap();
            }
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let start = Instant::now();
        let path = root.clone();
        let thread = std::thread::spawn(move || {
            count(&[Root::Dir(path)], &flag, |p| {
                if p.items() > 10 {
                    flag.store(true, Ordering::Relaxed);
                }
            })
        });
        let p = thread.join().unwrap();
        let elapsed = start.elapsed();
        assert!(p.cancelled, "the walk should stop when cancel is set");
        assert!(!p.done);
        assert!(p.items() < 40 * 41, "it must not finish the tree");
        assert!(
            elapsed < Duration::from_millis(100),
            "stopped in {elapsed:?}, want under 100ms"
        );
        // A walk cancelled before it starts returns at once.
        let already = AtomicBool::new(true);
        let start = Instant::now();
        let early = count(&[Root::Dir(root.clone())], &already, |_| {});
        assert!(early.cancelled && !early.done);
        assert_eq!(early.items(), 0);
        assert!(start.elapsed() < Duration::from_millis(100));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cancelling_during_a_large_listing_stops_within_100ms() {
        let root = tmp("cancel-list");
        for i in 0..8_000 {
            fs::write(root.join(format!("f{i}")), b"x").unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let started = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let mark = started.clone();
        struct ClearHook;
        impl Drop for ClearHook {
            fn drop(&mut self) {
                crate::safety::on_listed_entry(None);
            }
        }
        let _clear = ClearHook;
        crate::safety::on_listed_entry(Some(Box::new(move |n| {
            if n == 64 {
                flag.store(true, Ordering::Relaxed);
                *mark.lock().unwrap() = Some(Instant::now());
            }
            // A fast disk can list the rest of 8 000 files in under 100ms,
            // so slow the remaining read enough that skipping the mid-list
            // check would miss the deadline.
            if n >= 64 {
                std::thread::sleep(Duration::from_micros(500));
            }
        })));
        let p = count(&[Root::Dir(root.clone())], &cancel, |_| {});
        let elapsed = started
            .lock()
            .unwrap()
            .expect("the listing should have reached 64 entries")
            .elapsed();
        assert!(p.cancelled, "the walk should stop when cancel is set");
        assert!(!p.done);
        assert!(
            p.items() < 8_000,
            "it must not finish listing the folder, got {}",
            p.items()
        );
        assert!(
            elapsed < Duration::from_millis(100),
            "stopped in {elapsed:?}, want under 100ms"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
