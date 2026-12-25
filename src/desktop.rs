//! Desktop contracts Robin follows on R2-D2: text size, reduced motion,
//! and the open folder Super+Enter reads.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// `$XDG_STATE_HOME/r2-d2/display/text-size`, else under `~/.local/state`.
pub fn text_size_path() -> PathBuf {
    state_dir().join("r2-d2/display/text-size")
}

/// The desktop text size in px (9–20), or 12 when the knob is unset.
pub fn text_size() -> u8 {
    let Ok(text) = fs::read_to_string(text_size_path()) else {
        return 12;
    };
    text.trim()
        .parse::<u8>()
        .ok()
        .filter(|n| (9..=20).contains(n))
        .unwrap_or(12)
}

/// Body text is 12px at the desktop default, scaled with the knob.
pub fn text_scale() -> f32 {
    f32::from(text_size()) / 12.0
}

/// DESIGN follows `gtk-enable-animations=false`. A missing gsettings
/// key leaves motion on.
pub fn reduce_motion() -> bool {
    let out = Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "enable-animations"])
        .output();
    match out {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim() == "false",
        _ => false,
    }
}

/// `$XDG_RUNTIME_DIR/robin.cwd`, the folder Super+Enter opens a terminal in
/// while Robin is focused.
/// None without a runtime directory: nothing is published to a shared
/// `/tmp`.
pub fn cwd_path() -> Option<PathBuf> {
    crate::instance::runtime_dir().map(|base| base.join("robin.cwd"))
}

/// Publish the open folder for `r2-d2-cmd-terminal-cwd`. A failed write
/// is ignored: the chord falls back to `$HOME`.
pub fn publish_cwd(dir: &Path) {
    let Some(path) = cwd_path() else {
        return;
    };
    let tmp = path.with_extension("cwd.tmp");
    if fs::write(&tmp, dir.as_os_str().as_encoded_bytes()).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
}

fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from(".local/state"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_size_defaults_to_twelve_when_the_file_is_missing() {
        let root = std::env::temp_dir().join(format!("robin-text-size-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let had = std::env::var_os("XDG_STATE_HOME");
        std::env::set_var("XDG_STATE_HOME", &root);
        assert_eq!(text_size(), 12);
        fs::create_dir_all(root.join("r2-d2/display")).unwrap();
        fs::write(root.join("r2-d2/display/text-size"), "16\n").unwrap();
        assert_eq!(text_size(), 16);
        assert!((text_scale() - 16.0 / 12.0).abs() < f32::EPSILON);
        fs::write(root.join("r2-d2/display/text-size"), "99\n").unwrap();
        assert_eq!(text_size(), 12);
        match had {
            Some(value) => std::env::set_var("XDG_STATE_HOME", value),
            None => std::env::remove_var("XDG_STATE_HOME"),
        }
        let _ = fs::remove_dir_all(&root);
    }
}
