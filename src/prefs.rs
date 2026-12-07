//! The view settings robin remembers between launches. They are global,
//! not per folder: the last view mode, tile size and whether hidden
//! files show, plus the trash confirm's "Don't ask again". Density is
//! not among them: the app is always comfortable, and a `density` line
//! left by an older build is ignored.

use std::path::{Path, PathBuf};

/// The settings file is a few short lines; anything bigger is not ours.
pub const MAX_PREFS_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewPrefs {
    pub grid: bool,
    /// 0, 1 or 2: small, medium, large tiles.
    pub tile_step: usize,
    pub show_hidden: bool,
    /// The Move-to-trash confirm has been answered once, so its "Don't
    /// ask again" box starts ticked (DESIGN §4 Delete).
    pub trash_asked: bool,
    /// "Don't ask again" was ticked: Del trashes without the confirm.
    pub skip_trash_confirm: bool,
}

impl ViewPrefs {
    /// The defaults a fresh install starts with.
    pub fn fresh() -> Self {
        Self {
            tile_step: 1,
            ..Self::default()
        }
    }

    /// `$XDG_CONFIG_HOME/robin/view`, or `~/.config/robin/view`.
    pub fn path(config_dir: Option<PathBuf>) -> Option<PathBuf> {
        config_dir.map(|d| d.join("robin").join("view"))
    }

    /// Read `key = value` lines; anything missing or unreadable keeps
    /// its default, so a damaged file never stops the app opening.
    pub fn parse(text: &str) -> Self {
        let mut p = Self::fresh();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            match key {
                "view" => p.grid = value == "grid",
                "tile" => {
                    p.tile_step = match value {
                        "small" => 0,
                        "large" => 2,
                        _ => 1,
                    }
                }
                "hidden" => p.show_hidden = value == "shown",
                "trash-confirm" => {
                    p.trash_asked = value != "new";
                    p.skip_trash_confirm = value == "skip";
                }
                _ => {}
            }
        }
        p
    }

    pub fn render(&self) -> String {
        format!(
            "view = {}\ntile = {}\nhidden = {}\ntrash-confirm = {}\n",
            if self.grid { "grid" } else { "list" },
            ["small", "medium", "large"][self.tile_step.min(2)],
            if self.show_hidden { "shown" } else { "hidden" },
            match (self.trash_asked, self.skip_trash_confirm) {
                (_, true) => "skip",
                (true, false) => "ask",
                (false, false) => "new",
            },
        )
    }

    /// Read the file, or the defaults if it is missing, unreadable or
    /// bigger than [`MAX_PREFS_BYTES`] (a few short lines, never more).
    /// No symlinks, and anything but a regular file is ignored.
    pub fn load(path: &Path) -> Self {
        match read_capped(path, MAX_PREFS_BYTES, false) {
            Some(bytes) => Self::parse(&String::from_utf8_lossy(&bytes)),
            None => Self::fresh(),
        }
    }

    /// Write through `fsops::replace_file`, so a crash leaves the old
    /// settings or the new ones and a symlinked temp is never followed.
    pub fn save(&self, path: &Path) -> crate::Result<()> {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(crate::Error::Message(format!(
                "no folder for {}",
                path.display()
            )));
        };
        std::fs::create_dir_all(dir).map_err(|e| crate::Error::io(dir, e))?;
        let fd = crate::safety::DirFd::open(dir)?;
        crate::fsops::replace_file(&fd, name, self.render().as_bytes())
    }
}

/// Open `path` for a small read: O_NONBLOCK so a FIFO can't wait for a
/// writer, then anything but a regular file is refused. With `follow`
/// false a symlink is refused too.
fn open_regular(path: &Path, follow: bool) -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let flags = if follow {
        libc::O_NONBLOCK
    } else {
        libc::O_NOFOLLOW | libc::O_NONBLOCK
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

/// The whole file, or `None` if it is missing, not a regular file or
/// longer than `cap` bytes.
pub fn read_capped(path: &Path, cap: usize, follow: bool) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = open_regular(path, follow)?;
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= cap).then_some(bytes)
}

/// Up to the first `n` bytes of a regular file (links followed).
pub fn read_head(path: &Path, n: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = open_regular(path, true)?;
    let mut bytes = Vec::new();
    file.take(n as u64).read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_trash_confirm_choice_round_trips() {
        let fresh = ViewPrefs::fresh();
        assert!(!fresh.trash_asked && !fresh.skip_trash_confirm);
        assert_eq!(ViewPrefs::parse(&fresh.render()), fresh);
        let asked = ViewPrefs {
            trash_asked: true,
            ..fresh
        };
        assert!(asked.render().contains("trash-confirm = ask"));
        assert_eq!(ViewPrefs::parse(&asked.render()), asked);
        let skip = ViewPrefs {
            trash_asked: true,
            skip_trash_confirm: true,
            ..fresh
        };
        assert_eq!(ViewPrefs::parse(&skip.render()), skip);
        // An older file without the line still asks.
        let old = ViewPrefs::parse("view = grid\n");
        assert!(!old.skip_trash_confirm && !old.trash_asked);
    }

    #[test]
    fn load_ignores_symlinks_fifos_and_folders() {
        let dir = std::env::temp_dir().join(format!("robin-prefs-odd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut grid = ViewPrefs::fresh();
        grid.grid = true;
        let real = dir.join("real");
        grid.save(&real).unwrap();
        assert_eq!(ViewPrefs::load(&real), grid, "a regular file loads");
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(ViewPrefs::load(&link), ViewPrefs::fresh(), "symlink");
        let fifo = dir.join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // Would block forever without O_NONBLOCK: nobody writes the FIFO.
        assert_eq!(ViewPrefs::load(&fifo), ViewPrefs::fresh(), "fifo");
        assert_eq!(ViewPrefs::load(&dir), ViewPrefs::fresh(), "folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_round_trip_and_damage_falls_back_to_defaults() {
        let p = ViewPrefs {
            grid: true,
            tile_step: 2,
            show_hidden: true,
            trash_asked: true,
            skip_trash_confirm: true,
        };
        assert_eq!(ViewPrefs::parse(&p.render()), p);
        assert_eq!(ViewPrefs::parse("garbage\nview = ?"), ViewPrefs::fresh());
    }

    #[test]
    fn an_old_density_line_is_ignored_and_never_written() {
        let old = "view = grid\ntile = small\ndensity = compact\nhidden = shown\n";
        let p = ViewPrefs::parse(old);
        assert_eq!(
            p,
            ViewPrefs {
                grid: true,
                tile_step: 0,
                show_hidden: true,
                ..ViewPrefs::fresh()
            },
            "the rest of the file still loads"
        );
        assert!(!p.render().contains("density"), "{}", p.render());
    }

    #[test]
    fn an_oversized_file_loads_the_defaults() {
        let dir = std::env::temp_dir().join(format!("robin-prefs-big-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("view");
        let mut text = "view = grid\n".to_string();
        text.push_str(&"#".repeat(MAX_PREFS_BYTES));
        std::fs::write(&path, text).unwrap();
        assert_eq!(ViewPrefs::load(&path), ViewPrefs::fresh());
        std::fs::write(&path, "view = grid\n").unwrap();
        assert!(ViewPrefs::load(&path).grid);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saving_creates_the_folder_and_loading_reads_it_back() {
        let dir = std::env::temp_dir().join(format!("robin-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = ViewPrefs::path(Some(dir.clone())).unwrap();
        assert_eq!(ViewPrefs::load(&path), ViewPrefs::fresh());
        let p = ViewPrefs {
            grid: true,
            ..ViewPrefs::fresh()
        };
        p.save(&path).unwrap();
        assert_eq!(ViewPrefs::load(&path), p);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
