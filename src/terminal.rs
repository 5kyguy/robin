//! Finding the terminal "Open terminal here" starts, and the one Open
//! with wraps around a `Terminal=true` app.
//!
//! One lookup for every caller: `$TERMINAL` first, then
//! `xdg-terminal-exec`. The answer is an argv, never a shell line, and
//! `None` means there is no terminal to start ("No terminal found").

use std::ffi::OsString;
use std::path::Path;

/// The terminal that would start now, from the real environment.
pub fn find() -> Option<Vec<OsString>> {
    find_with(
        std::env::var_os("TERMINAL"),
        std::env::var_os("PATH").as_deref(),
    )
}

/// [`find`] with the environment passed in. `$TERMINAL` may carry
/// arguments (`kitty --single-instance`); it is split on whitespace and
/// its first word has to be an executable, on `path` or given in full.
pub fn find_with(
    terminal: Option<OsString>,
    path: Option<&std::ffi::OsStr>,
) -> Option<Vec<OsString>> {
    if let Some(words) = terminal.as_deref().and_then(std::ffi::OsStr::to_str) {
        let argv: Vec<OsString> = words.split_whitespace().map(OsString::from).collect();
        if argv.first().is_some_and(|p| executable(p.as_ref(), path)) {
            return Some(argv);
        }
    }
    let exec = OsString::from("xdg-terminal-exec");
    executable(exec.as_ref(), path).then(|| vec![exec])
}

/// Whether `program` names an executable file: a path as given, or a
/// bare name found in one of the `path` folders.
fn executable(program: &Path, path: Option<&std::ffi::OsStr>) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let runs = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.components().count() > 1 {
        return runs(program);
    }
    path.is_some_and(|path| {
        std::env::split_paths(path)
            .filter(|d| !d.as_os_str().is_empty())
            .any(|d| runs(&d.join(program)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn bin(dir: &Path, name: &str, mode: u32) {
        let p = dir.join(name);
        std::fs::write(&p, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("robin-terminal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn terminal_wins_over_xdg_terminal_exec() {
        let d = tmp("order");
        bin(&d, "kitty", 0o755);
        bin(&d, "xdg-terminal-exec", 0o755);
        let got = find_with(Some("kitty --single-instance".into()), Some(d.as_os_str()));
        assert_eq!(got.unwrap(), ["kitty", "--single-instance"]);
        let got = find_with(None, Some(d.as_os_str()));
        assert_eq!(got.unwrap(), ["xdg-terminal-exec"]);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_terminal_that_isnt_installed_falls_through_to_the_helper() {
        let d = tmp("fall");
        bin(&d, "xdg-terminal-exec", 0o755);
        let got = find_with(Some("nonesuch".into()), Some(d.as_os_str()));
        assert_eq!(got.unwrap(), ["xdg-terminal-exec"]);
        // Present but not executable doesn't count.
        bin(&d, "foot", 0o644);
        let got = find_with(Some("foot".into()), Some(d.as_os_str()));
        assert_eq!(got.unwrap(), ["xdg-terminal-exec"]);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn nothing_found_is_none_and_an_absolute_terminal_is_taken_as_given() {
        let d = tmp("none");
        assert_eq!(find_with(None, Some(d.as_os_str())), None);
        assert_eq!(find_with(Some("".into()), Some(d.as_os_str())), None);
        bin(&d, "mine", 0o755);
        let full = d.join("mine");
        let got = find_with(Some(full.clone().into_os_string()), None);
        assert_eq!(got.unwrap(), [full.into_os_string()]);
        std::fs::remove_dir_all(d).unwrap();
    }
}
