//! Installed apps for Open with… (DESIGN §4): the `.desktop` files in the
//! XDG data folders, the shared-mime-info tables that say what a file is
//! and which types it counts as, and Robin's own per-type default apps.
//!
//! Everything reads from an [`AppDirs`], never from the process
//! environment directly, so tests and renders point it at a temp folder
//! and nothing real is read or written. Nothing here runs a shell: an
//! app's `Exec` line becomes an argv (see [`exec_argv`]).
//!
//! Robin's default apps live in `$XDG_CONFIG_HOME/robin/default-apps`,
//! one `type = app.desktop` line each. The desktop's `mimeapps.list` is
//! only ever read (to show which app is the system default), never
//! written: that file belongs to the desktop, not to Robin.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// A `.desktop` or `mimeapps.list` bigger than this is not one.
const MAX_TEXT_BYTES: usize = 256 * 1024;
/// Robin's own file is a few short lines.
pub const MAX_DEFAULTS_BYTES: usize = 64 * 1024;
/// How deep below `applications/` a `.desktop` file is looked for.
const MAX_DEPTH: usize = 4;
/// Side of the decoded icons, twice the 20px they are drawn at.
const ICON_PX: u32 = 40;

/// Where apps, mime tables and settings come from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppDirs {
    /// `$XDG_DATA_HOME`, searched before the system folders.
    pub data_home: Option<PathBuf>,
    /// `$XDG_DATA_DIRS`, most important first.
    pub data_dirs: Vec<PathBuf>,
    /// `$XDG_CONFIG_HOME`: Robin's settings, and the desktop's
    /// `mimeapps.list` (read only).
    pub config_home: Option<PathBuf>,
    /// `$XDG_CONFIG_DIRS`.
    pub config_dirs: Vec<PathBuf>,
    /// Locale names to prefer for `Name[xx_YY]`, most specific first.
    pub locales: Vec<String>,
    /// The terminal that wraps `Terminal=true` apps, from the shared
    /// lookup in [`crate::terminal`]: `$TERMINAL` (which may include
    /// arguments) if it is set and installed, else `xdg-terminal-exec`.
    /// `None` means the row reads [`NO_TERMINAL`].
    pub terminal: Option<Vec<OsString>>,
}

impl AppDirs {
    /// The running desktop's folders.
    pub fn from_system() -> Self {
        Self::from_vars(|k| std::env::var_os(k))
    }

    /// `from_system` with the variables passed in.
    pub fn from_vars(get: impl Fn(&str) -> Option<OsString>) -> Self {
        let abs = |v: Option<OsString>| v.map(PathBuf::from).filter(|p| p.is_absolute());
        let list = |v: Option<OsString>, fallback: &[&str]| -> Vec<PathBuf> {
            match v.filter(|v| !v.is_empty()) {
                Some(v) => std::env::split_paths(&v)
                    .filter(|p| p.is_absolute())
                    .collect(),
                None => fallback.iter().map(PathBuf::from).collect(),
            }
        };
        let home = abs(get("HOME")).filter(|h| h != Path::new("/"));
        let under = |rel: &str| home.as_ref().map(|h| h.join(rel));
        let lang = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .filter_map(|k| get(k))
            .map(|v| v.to_string_lossy().into_owned())
            .find(|v| !v.is_empty());
        let mut names: Vec<String> = get("LANGUAGE")
            .map(|v| {
                v.to_string_lossy()
                    .split(':')
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        names.extend(lang);
        Self {
            data_home: abs(get("XDG_DATA_HOME")).or_else(|| under(".local/share")),
            data_dirs: list(get("XDG_DATA_DIRS"), &["/usr/local/share", "/usr/share"]),
            config_home: abs(get("XDG_CONFIG_HOME")).or_else(|| under(".config")),
            config_dirs: list(get("XDG_CONFIG_DIRS"), &["/etc/xdg"]),
            locales: locale_candidates(&names),
            terminal: crate::terminal::find_with(get("TERMINAL"), get("PATH").as_deref()),
        }
    }

    /// A seeded home: its own `.local/share` and `.config`, no system
    /// folders, so a fixture never sees the host's apps.
    pub fn under(home: &Path) -> Self {
        Self {
            data_home: Some(home.join(".local/share")),
            config_home: Some(home.join(".config")),
            ..Self::default()
        }
    }

    /// Every data folder, the user's first.
    fn data(&self) -> impl Iterator<Item = &PathBuf> {
        self.data_home.iter().chain(self.data_dirs.iter())
    }

    /// Robin's own default-apps file.
    pub fn defaults_path(&self) -> Option<PathBuf> {
        self.config_home
            .as_ref()
            .map(|c| c.join("robin").join("default-apps"))
    }

    /// Every launchable, visible app, by name. A user's `.desktop` file
    /// hides a system one with the same id, and a user's `Hidden=true`
    /// copy removes the app altogether.
    pub fn apps(&self) -> Vec<App> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for dir in self.data() {
            let root = dir.join("applications");
            let mut files = Vec::new();
            collect_desktop(&root, "", 0, &mut files);
            files.sort();
            for (id, path) in files {
                if !seen.insert(id.clone()) {
                    continue;
                }
                let Some(text) = read_text(&path, MAX_TEXT_BYTES) else {
                    continue;
                };
                if let Some(e) = parse_desktop(&text, &id, &path, &self.locales) {
                    if !e.hidden && tryexec_ok(e.try_exec.as_deref()) {
                        out.push(e.app);
                    }
                }
            }
        }
        out.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    /// One app by desktop-file id, hidden from menus or not: what a
    /// saved default points at. `None` if it is gone, `Hidden`, or its
    /// `TryExec` program is missing.
    pub fn find(&self, id: &str) -> Option<App> {
        if id.is_empty() || id.contains("..") || !id.ends_with(".desktop") {
            return None;
        }
        // `kde-foo.desktop` may be `kde/foo.desktop`: try each split.
        let mut names = vec![id.to_string()];
        for (i, _) in id.match_indices('-') {
            let mut s = id.to_string();
            s.replace_range(i..=i, "/");
            names.push(s);
        }
        for dir in self.data() {
            for name in &names {
                let path = dir.join("applications").join(name);
                let Some(text) = read_text(&path, MAX_TEXT_BYTES) else {
                    continue;
                };
                if let Some(e) = parse_desktop(&text, id, &path, &self.locales) {
                    // A user's Hidden copy removes the app.
                    return (!e.hidden_flag && tryexec_ok(e.try_exec.as_deref())).then_some(e.app);
                }
            }
        }
        None
    }

    /// The `mimeapps.list` files that pick system defaults, in the
    /// spec's order. Read only.
    fn mimeapps_lists(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        out.extend(self.config_home.iter().map(|c| c.join("mimeapps.list")));
        out.extend(self.config_dirs.iter().map(|c| c.join("mimeapps.list")));
        out.extend(
            self.data()
                .map(|d| d.join("applications").join("mimeapps.list")),
        );
        out
    }

    /// The desktop's choice of app for `mime` or one of its aliases:
    /// the first installed one in the first `mimeapps.list` that names
    /// one. Never written.
    pub fn system_default(&self, mimes: &[String]) -> Option<App> {
        for list in self.mimeapps_lists() {
            let Some(text) = read_text(&list, MAX_TEXT_BYTES) else {
                continue;
            };
            let mut in_defaults = false;
            for line in text.lines() {
                let line = line.trim();
                if line.starts_with('[') {
                    in_defaults = line == "[Default Applications]";
                    continue;
                }
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                if !in_defaults || !mimes.iter().any(|m| m == key.trim()) {
                    continue;
                }
                for id in value.split(';').map(str::trim).filter(|v| !v.is_empty()) {
                    if let Some(app) = self.find(id) {
                        return Some(app);
                    }
                }
            }
        }
        None
    }

    /// Robin's saved default for `mime`, if that app is still there,
    /// else the desktop's.
    pub fn default_app(&self, robin: &DefaultApps, mimes: &[String]) -> Option<App> {
        mimes
            .iter()
            .find_map(|m| robin.get(m))
            .and_then(|id| self.find(id))
            .or_else(|| self.system_default(mimes))
    }
}

/// `en_US.UTF-8@euro` → `en_US`, `en`, most specific first.
fn locale_candidates(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let base = name.split(['.', '@']).next().unwrap_or("");
        if base.is_empty() || base == "C" || base == "POSIX" {
            continue;
        }
        let mut push = |s: &str| {
            if !s.is_empty() && !out.iter().any(|o| o == s) {
                out.push(s.to_string());
            }
        };
        push(base);
        if let Some((lang, _)) = base.split_once('_') {
            push(lang);
        }
    }
    out
}

fn collect_desktop(dir: &Path, prefix: &str, depth: usize, out: &mut Vec<(String, PathBuf)>) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        // `metadata` follows links: distro folders are full of them.
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_desktop(&path, &format!("{prefix}{name}-"), depth + 1, out);
        } else if meta.is_file() && name.ends_with(".desktop") {
            out.push((format!("{prefix}{name}"), path));
        }
    }
}

/// Read at most `cap` bytes of a regular file as text; `None` for
/// anything else or anything bigger.
fn read_text(path: &Path, cap: usize) -> Option<String> {
    crate::prefs::read_capped(path, cap, true).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// A missing `TryExec` program means the app is not installed.
fn tryexec_ok(try_exec: Option<&str>) -> bool {
    let Some(prog) = try_exec.filter(|p| !p.is_empty()) else {
        return true;
    };
    command_exists(OsStr::new(prog), std::env::var_os("PATH").as_deref())
}

/// Why a terminal app (or "Open terminal here") can't run.
pub const NO_TERMINAL: &str = "No terminal found";

/// `prog` is an absolute path, or a name looked up in `path` (`PATH`).
fn command_exists(prog: &OsStr, path: Option<&OsStr>) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let ok = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let p = Path::new(prog);
    if p.is_absolute() || prog.to_string_lossy().contains('/') {
        return ok(p);
    }
    path.is_some_and(|path| std::env::split_paths(path).any(|d| ok(&d.join(prog))))
}

/// The argv prefix that opens `app` in `terminal`. `xdg-terminal-exec`
/// takes the command as its arguments; any other `$TERMINAL` is invoked
/// with `-e`, after any arguments `$TERMINAL` already carried.
pub fn terminal_argv(terminal: &[OsString], app: &[OsString]) -> Vec<OsString> {
    let mut out = terminal.to_vec();
    if terminal.first().is_none_or(|p| p != "xdg-terminal-exec") {
        out.push("-e".into());
    }
    out.extend_from_slice(app);
    out
}

/// One installed app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    /// The desktop-file id: `org.gimp.GIMP.desktop`.
    pub id: String,
    pub name: String,
    pub generic: String,
    pub keywords: Vec<String>,
    pub exec: String,
    pub icon: String,
    pub mime: Vec<String>,
    pub terminal: bool,
    pub path: PathBuf,
}

/// A parsed `.desktop` file and what to do with it.
#[derive(Debug)]
pub struct Entry {
    pub app: App,
    /// `NoDisplay` or `Hidden`: not for a menu.
    pub hidden: bool,
    /// `Hidden=true`: deleted, not just unlisted.
    pub hidden_flag: bool,
    pub try_exec: Option<String>,
}

/// The `[Desktop Entry]` group of a `.desktop` file. `None` unless it is
/// an application with a name and an `Exec` line.
pub fn parse_desktop(text: &str, id: &str, path: &Path, locales: &[String]) -> Option<Entry> {
    let mut keys: HashMap<String, String> = HashMap::new();
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            // Only the main group counts; its actions come later.
            if in_entry {
                break;
            }
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            keys.entry(k.trim().to_string())
                .or_insert_with(|| v.trim().to_string());
        }
    }
    if keys.get("Type").map(String::as_str) != Some("Application") {
        return None;
    }
    let localized = |key: &str| -> Option<String> {
        locales
            .iter()
            .find_map(|l| keys.get(&format!("{key}[{l}]")))
            .or_else(|| keys.get(key))
            .map(|v| unescape(v))
    };
    let flag = |key: &str| keys.get(key).is_some_and(|v| v == "true");
    let list =
        |key: &str| -> Vec<String> { localized(key).map(|v| split_list(&v)).unwrap_or_default() };
    let name = localized("Name").filter(|n| !n.is_empty())?;
    let exec = keys
        .get("Exec")
        .filter(|e| !e.trim().is_empty())
        .map(|e| unescape(e))?;
    let hidden_flag = flag("Hidden");
    Some(Entry {
        app: App {
            id: id.to_string(),
            name,
            generic: localized("GenericName").unwrap_or_default(),
            keywords: list("Keywords"),
            exec,
            icon: keys.get("Icon").map(|v| unescape(v)).unwrap_or_default(),
            mime: keys
                .get("MimeType")
                .map(|v| split_list(v))
                .unwrap_or_default(),
            terminal: flag("Terminal"),
            path: path.to_path_buf(),
        },
        hidden: hidden_flag || flag("NoDisplay"),
        hidden_flag,
        try_exec: keys.get("TryExec").map(|v| unescape(v)),
    })
}

/// `\s \n \t \r \\` in a string value.
fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(o) => {
                out.push('\\');
                out.push(o);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// `a;b;c;` → a, b, c. `\;` stays inside an item.
fn split_list(v: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = v.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&';') => {
                cur.push(';');
                chars.next();
            }
            ';' => {
                let item = std::mem::take(&mut cur);
                if !item.trim().is_empty() {
                    out.push(item.trim().to_string());
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// Why an app can't be launched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecError(pub String);

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The argv that opens `files` with `app`: its `Exec` line, split into
/// words by the Desktop Entry quoting rules and with the field codes
/// filled in. No shell is involved, so a file name is always one
/// argument whatever it contains.
///
/// - `%f` the first file's path, `%F` every path, one argument each.
/// - `%u` the first file as a `file://` URL, `%U` every URL.
/// - `%i` is `--icon NAME` (nothing without an icon), `%c` the app's
///   name, `%k` the path of its `.desktop` file, `%%` a percent sign.
/// - The deprecated `%d %D %n %N %v %m`, and any code not in the spec,
///   expand to nothing.
/// - `%F` and `%U` only fill in a whole argument; inside a longer one
///   they stand for the first file, like `%f` and `%u`.
///
/// An `Exec` without a file code gets no file: that is what the spec
/// says, and such an app can't take one. `Terminal=true` apps run in
/// `terminal` (`$TERMINAL` or `xdg-terminal-exec`); without one this
/// is [`NO_TERMINAL`].
pub fn exec_argv(
    app: &App,
    files: &[PathBuf],
    terminal: Option<&[OsString]>,
) -> Result<Vec<OsString>, ExecError> {
    let words = split_exec(&app.exec)?;
    // A field code is never the program: `Exec=%f` would run the file.
    if words
        .first()
        .is_none_or(|w| w.is_empty() || (w.starts_with('%') && !w.starts_with("%%")))
    {
        return Err(ExecError(format!("{} has no program to run", app.name)));
    }
    let mut out: Vec<OsString> = Vec::new();
    if app.terminal {
        let Some(term) = terminal.filter(|t| !t.is_empty()) else {
            return Err(ExecError(NO_TERMINAL.to_string()));
        };
        out.extend(term.iter().cloned());
        if term.first().is_none_or(|p| p != "xdg-terminal-exec") {
            out.push("-e".into());
        }
    }
    let first = files.first();
    for word in &words {
        match word.as_str() {
            "%F" => out.extend(files.iter().map(|f| f.as_os_str().to_os_string())),
            "%U" => out.extend(files.iter().map(|f| file_url(f).into())),
            "%i" => {
                if !app.icon.is_empty() {
                    out.push("--icon".into());
                    out.push(app.icon.clone().into());
                }
            }
            w => {
                let (arg, only_code) = expand_word(w, app, first);
                if arg.is_empty() && only_code {
                    continue;
                }
                out.push(arg);
            }
        }
    }
    let program = out.get(usize::from(app.terminal));
    if program.is_none_or(|p| p.is_empty()) {
        return Err(ExecError(format!("{} has no program to run", app.name)));
    }
    Ok(out)
}

/// One word with `%x` codes expanded, and whether the word was a lone
/// code (which vanishes when it expands to nothing).
fn expand_word(word: &str, app: &App, first: Option<&PathBuf>) -> (OsString, bool) {
    use std::os::unix::ffi::OsStrExt;
    let mut out: Vec<u8> = Vec::new();
    let mut codes = 0;
    let mut literal = false;
    let bytes = word.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' || i + 1 >= bytes.len() {
            literal = true;
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let code = bytes[i + 1];
        i += 2;
        match code {
            b'%' => {
                literal = true;
                out.push(b'%');
            }
            b'f' | b'F' => {
                codes += 1;
                if let Some(f) = first {
                    out.extend_from_slice(f.as_os_str().as_bytes());
                }
            }
            b'u' | b'U' => {
                codes += 1;
                if let Some(f) = first {
                    out.extend_from_slice(file_url(f).as_bytes());
                }
            }
            b'i' => {
                codes += 1;
                out.extend_from_slice(app.icon.as_bytes());
            }
            b'c' => {
                codes += 1;
                out.extend_from_slice(app.name.as_bytes());
            }
            b'k' => {
                codes += 1;
                out.extend_from_slice(app.path.as_os_str().as_bytes());
            }
            // Deprecated, or not in the spec: nothing.
            _ => codes += 1,
        }
    }
    (
        OsStr::from_bytes(&out).to_os_string(),
        codes == 1 && !literal,
    )
}

/// `/tmp/a b.jpg` → `file:///tmp/a%20b.jpg`.
pub fn file_url(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The `Exec` string cut into words. Spaces separate words; a double
/// quote groups, and inside one a backslash escapes `"` `` ` `` `$` and
/// itself.
fn split_exec(exec: &str) -> Result<Vec<String>, ExecError> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut quoted = false;
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            // Backslash escapes apply in quoted and unquoted words,
            // after the desktop file's string escapes have been undone.
            '\\' => {
                started = true;
                match chars.next() {
                    Some(n @ ('"' | '`' | '$' | '\\')) => cur.push(n),
                    Some(n) => {
                        cur.push('\\');
                        cur.push(n);
                    }
                    None => cur.push('\\'),
                }
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    words.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }
    if quoted {
        return Err(ExecError("its Exec line has an unclosed quote".into()));
    }
    if started {
        words.push(cur);
    }
    Ok(words)
}

// ---------------------------------------------------------------- mime

/// What shared-mime-info knows: globs, aliases, subclasses and the
/// human names, read from `<data>/mime` in every data folder.
#[derive(Debug, Default)]
pub struct Mime {
    dirs: Vec<PathBuf>,
    locales: Vec<String>,
    /// (weight, glob, case-sensitive, type), in file order.
    globs: Vec<(u32, String, bool, String)>,
    aliases: HashMap<String, String>,
    /// type → its direct parents.
    parents: HashMap<String, Vec<String>>,
}

impl Mime {
    pub fn load(dirs: &AppDirs) -> Self {
        let mut m = Mime {
            dirs: dirs.data().map(|d| d.join("mime")).collect(),
            locales: dirs.locales.clone(),
            ..Mime::default()
        };
        for dir in m.dirs.clone() {
            if let Some(t) = read_text(&dir.join("globs2"), 4 * 1024 * 1024) {
                for line in t.lines() {
                    if line.starts_with('#') {
                        continue;
                    }
                    let mut p = line.splitn(4, ':');
                    let (Some(w), Some(ty), Some(glob)) = (p.next(), p.next(), p.next()) else {
                        continue;
                    };
                    let Ok(w) = w.parse::<u32>() else { continue };
                    let cs = p.next().is_some_and(|f| f.split(',').any(|f| f == "cs"));
                    m.globs.push((w, glob.to_string(), cs, ty.to_string()));
                }
            }
            for (file, into_aliases) in [("aliases", true), ("subclasses", false)] {
                let Some(t) = read_text(&dir.join(file), 4 * 1024 * 1024) else {
                    continue;
                };
                for line in t.lines() {
                    let mut p = line.split_whitespace();
                    let (Some(a), Some(b)) = (p.next(), p.next()) else {
                        continue;
                    };
                    if into_aliases {
                        m.aliases.entry(a.to_string()).or_insert(b.to_string());
                    } else {
                        let v = m.parents.entry(a.to_string()).or_default();
                        if !v.iter().any(|x| x == b) {
                            v.push(b.to_string());
                        }
                    }
                }
            }
        }
        m
    }

    /// The type of the file at `path`: its name against the globs
    /// (case-sensitive globs first, then any case; the heaviest weight
    /// and then the longest glob wins), else `text/plain` for what looks
    /// like text, else `application/octet-stream`. There is no magic
    /// sniffing, so a name-less JPEG is an octet-stream.
    pub fn detect(&self, path: &Path) -> String {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(t) = self.by_name(&name) {
            return t;
        }
        if looks_like_text(path) {
            "text/plain".into()
        } else {
            "application/octet-stream".into()
        }
    }

    fn by_name(&self, name: &str) -> Option<String> {
        let lower = name.to_lowercase();
        let n: Vec<char> = name.chars().collect();
        let l: Vec<char> = lower.chars().collect();
        let mut best: Option<(u32, usize, &str)> = None;
        for (w, glob, cs, ty) in &self.globs {
            let g: Vec<char> = if *cs {
                glob.chars().collect()
            } else {
                glob.to_lowercase().chars().collect()
            };
            if !glob_match(&g, if *cs { &n } else { &l }) {
                continue;
            }
            let key = (*w, glob.len());
            if best.is_none_or(|(bw, bl, _)| key > (bw, bl)) {
                best = Some((key.0, key.1, ty));
            }
        }
        best.map(|(_, _, t)| self.canonical(t))
    }

    /// `image/x-png` → `image/png`.
    pub fn canonical(&self, mime: &str) -> String {
        self.aliases
            .get(mime)
            .cloned()
            .unwrap_or_else(|| mime.to_string())
    }

    /// The aliases that name `mime`, so a saved default or a
    /// `MimeType` line written with an old name still matches.
    pub fn names(&self, mime: &str) -> Vec<String> {
        let mut out = vec![mime.to_string()];
        let mut aliases: Vec<&String> = self
            .aliases
            .iter()
            .filter(|(_, v)| v.as_str() == mime)
            .map(|(k, _)| k)
            .collect();
        aliases.sort();
        out.extend(aliases.into_iter().cloned());
        out
    }

    /// Every type `mime` counts as, nearest first, not itself.
    pub fn ancestors(&self, mime: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut queue = std::collections::VecDeque::from([mime.to_string()]);
        while let Some(t) = queue.pop_front() {
            let mut next: Vec<String> = self.parents.get(&t).cloned().unwrap_or_default();
            // Implicit parents, which the tables leave out.
            if t.starts_with("text/") && t != "text/plain" {
                next.push("text/plain".into());
            }
            for (suffix, parent) in [
                ("+xml", "application/xml"),
                ("+zip", "application/zip"),
                ("+json", "application/json"),
            ] {
                if t.ends_with(suffix) {
                    next.push(parent.into());
                }
            }
            for p in next {
                let p = self.canonical(&p);
                if p != mime && !out.contains(&p) {
                    out.push(p.clone());
                    queue.push_back(p);
                }
            }
        }
        out
    }

    /// "JPEG image": the type's own comment in the user's language,
    /// else the one without a language, else the type itself.
    pub fn comment(&self, mime: &str) -> String {
        for dir in &self.dirs {
            let Some(xml) = read_text(&dir.join(format!("{mime}.xml")), MAX_TEXT_BYTES) else {
                continue;
            };
            if let Some(c) = pick_comment(&xml, &self.locales) {
                return c;
            }
        }
        mime.to_string()
    }
}

/// The `<comment>` for the first wanted language, else the plain one.
fn pick_comment(xml: &str, locales: &[String]) -> Option<String> {
    let mut found: Vec<(Option<String>, String)> = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find("<comment") {
        rest = &rest[at + "<comment".len()..];
        let Some(gt) = rest.find('>') else { break };
        let attrs = &rest[..gt];
        // `<comment/>` and `<comments>` aren't it.
        if attrs.ends_with('/') || !(attrs.is_empty() || attrs.starts_with(char::is_whitespace)) {
            continue;
        }
        let lang = attrs.find("xml:lang=\"").map(|i| {
            let v = &attrs[i + "xml:lang=\"".len()..];
            v.split('"').next().unwrap_or("").to_string()
        });
        let body = &rest[gt + 1..];
        let Some(end) = body.find("</comment>") else {
            break;
        };
        found.push((lang, xml_text(&body[..end])));
        rest = &body[end..];
    }
    locales
        .iter()
        .find_map(|l| {
            found
                .iter()
                .find(|(g, _)| g.as_deref() == Some(l.as_str()))
                .map(|(_, t)| t.clone())
        })
        .or_else(|| {
            found
                .iter()
                .find(|(g, _)| g.is_none())
                .map(|(_, t)| t.clone())
        })
        .filter(|t| !t.is_empty())
}

fn xml_text(s: &str) -> String {
    s.trim()
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// `*`, `?` and `[...]` against `text`.
fn glob_match(pat: &[char], text: &[char]) -> bool {
    match pat.first() {
        None => text.is_empty(),
        Some('*') => (0..=text.len()).any(|i| glob_match(&pat[1..], &text[i..])),
        Some('?') => !text.is_empty() && glob_match(&pat[1..], &text[1..]),
        Some('[') => {
            let Some(close) = pat.iter().skip(2).position(|c| *c == ']').map(|i| i + 2) else {
                return text.first() == Some(&'[') && glob_match(&pat[1..], &text[1..]);
            };
            let Some(&c) = text.first() else { return false };
            let set = &pat[1..close];
            let (negate, set) = match set.first() {
                Some('!' | '^') => (true, &set[1..]),
                _ => (false, set),
            };
            let mut hit = false;
            let mut i = 0;
            while i < set.len() {
                if i + 2 < set.len() && set[i + 1] == '-' {
                    hit |= set[i] <= c && c <= set[i + 2];
                    i += 3;
                } else {
                    hit |= set[i] == c;
                    i += 1;
                }
            }
            hit != negate && glob_match(&pat[close + 1..], &text[1..])
        }
        Some(&p) => text.first() == Some(&p) && glob_match(&pat[1..], &text[1..]),
    }
}

/// The first 512 bytes: UTF-8 (a cut last character is fine), no NUL.
fn looks_like_text(path: &Path) -> bool {
    let Some(bytes) = crate::prefs::read_head(path, 512) else {
        return false;
    };
    if bytes.is_empty() || bytes.contains(&0) {
        return false;
    }
    match std::str::from_utf8(&bytes) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    }
}

// ------------------------------------------------------ Robin's defaults

/// Robin's own default app for each type: `image/jpeg = gimp.desktop`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefaultApps {
    map: BTreeMap<String, String>,
}

impl DefaultApps {
    pub fn parse(text: &str) -> Self {
        let mut map = BTreeMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            if let Some((mime, id)) = line.split_once('=') {
                let (mime, id) = (mime.trim(), id.trim());
                if mime.contains('/') && id.ends_with(".desktop") {
                    map.insert(mime.to_string(), id.to_string());
                }
            }
        }
        Self { map }
    }

    pub fn render(&self) -> String {
        let mut out = String::from("# Robin's default apps. One `type = app.desktop` per line.\n");
        for (mime, id) in &self.map {
            out.push_str(&format!("{mime} = {id}\n"));
        }
        out
    }

    pub fn get(&self, mime: &str) -> Option<&str> {
        self.map.get(mime).map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn set(&mut self, mime: &str, id: &str) {
        self.map.insert(mime.to_string(), id.to_string());
    }

    /// The saved defaults, or none if the file is missing, not a plain
    /// file, or too big.
    pub fn load(path: &Path) -> Self {
        crate::prefs::read_capped(path, MAX_DEFAULTS_BYTES, false)
            .map(|b| Self::parse(&String::from_utf8_lossy(&b)))
            .unwrap_or_default()
    }

    /// Write through `fsops::replace_file`, like the view settings.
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

/// Make `id` Robin's default for `mime`, keeping the other lines.
pub fn save_default(dirs: &AppDirs, mime: &str, id: &str) -> crate::Result<()> {
    let Some(path) = dirs.defaults_path() else {
        return Err(crate::Error::Message("no config folder".into()));
    };
    let mut all = DefaultApps::load(&path);
    all.set(mime, id);
    all.save(&path)
}

// --------------------------------------------------------------- icons

/// An app's icon, found in the icon themes.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Icon {
    #[default]
    None,
    /// Decoded to [`ICON_PX`] square, RGBA.
    Pixels { w: u32, h: u32, rgba: Vec<u8> },
    /// A vector icon's file, read here; the window draws it.
    Svg(Vec<u8>),
}

const PNG_SIZES: [&str; 9] = [
    "48x48", "64x64", "32x32", "128x128", "256x256", "24x24", "22x22", "16x16", "512x512",
];

/// The file for icon `name`: itself when it is a path; else the
/// nearest PNG in a theme (hicolor first), else a scalable SVG, else a
/// loose file in `pixmaps`.
pub fn find_icon(dirs: &AppDirs, name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let is_file = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file());
    if name.starts_with('/') {
        return is_file(Path::new(name)).then(|| PathBuf::from(name));
    }
    let mut themes: Vec<PathBuf> = Vec::new();
    for dir in dirs.data() {
        let icons = dir.join("icons");
        let hicolor = icons.join("hicolor");
        if hicolor.is_dir() && !themes.contains(&hicolor) {
            themes.push(hicolor);
        }
    }
    for dir in dirs.data() {
        let mut others: Vec<PathBuf> = std::fs::read_dir(dir.join("icons"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && !themes.contains(p))
            .collect();
        others.sort();
        themes.extend(others);
    }
    for theme in &themes {
        for size in PNG_SIZES {
            let p = theme.join(size).join("apps").join(format!("{name}.png"));
            if is_file(&p) {
                return Some(p);
            }
        }
    }
    for theme in &themes {
        for sub in ["scalable/apps", "symbolic/apps"] {
            let p = theme.join(sub).join(format!("{name}.svg"));
            if is_file(&p) {
                return Some(p);
            }
        }
    }
    for dir in dirs.data() {
        for ext in ["png", "svg"] {
            let p = dir.join("pixmaps").join(format!("{name}.{ext}"));
            if is_file(&p) {
                return Some(p);
            }
        }
    }
    None
}

/// The icon for `name`, PNGs decoded and shrunk here (on the worker),
/// vectors left for the window.
pub fn load_icon(dirs: &AppDirs, name: &str) -> Icon {
    let Some(path) = find_icon(dirs, name) else {
        return Icon::None;
    };
    if path.extension().is_some_and(|e| e == "svg") {
        return crate::prefs::read_capped(&path, 1024 * 1024, true).map_or(Icon::None, Icon::Svg);
    }
    match crate::prefs::read_capped(&path, 4 * 1024 * 1024, true)
        .and_then(|b| image::load_from_memory_with_format(&b, image::ImageFormat::Png).ok())
    {
        Some(img) => {
            let small = img
                .resize(ICON_PX, ICON_PX, image::imageops::FilterType::Triangle)
                .to_rgba8();
            Icon::Pixels {
                w: small.width(),
                h: small.height(),
                rgba: small.into_raw(),
            }
        }
        None => Icon::None,
    }
}

// ------------------------------------------------------------- chooser

/// One app in the chooser.
#[derive(Clone, Debug)]
pub struct Choice {
    pub app: App,
    /// The current default for the file's type.
    pub is_default: bool,
    pub icon: Icon,
    /// Why this row can't be opened, e.g. [`NO_TERMINAL`].
    pub off: Option<String>,
}

/// What the Open with dialog lists for one file, built off the UI thread.
#[derive(Clone, Debug)]
pub struct Chooser {
    pub file: PathBuf,
    pub file_name: String,
    pub mime: String,
    /// "JPEG image", for "Always use for …".
    pub comment: String,
    /// Recommended apps first (the default leading), then the rest.
    pub choices: Vec<Choice>,
    pub recommended: usize,
    /// The terminal that wraps `Terminal=true` apps, if any.
    pub terminal: Option<Vec<OsString>>,
}

/// A line of the list: a section header or an app (index into
/// [`Chooser::choices`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Line {
    Header(&'static str),
    App(usize),
}

impl Chooser {
    pub fn build(dirs: &AppDirs, file: &Path) -> Self {
        let mime_db = Mime::load(dirs);
        let mime = mime_db.detect(file);
        let comment = mime_db.comment(&mime);
        let names = mime_db.names(&mime);
        let kinds: Vec<String> = names
            .iter()
            .cloned()
            .chain(mime_db.ancestors(&mime))
            .collect();
        let robin = dirs
            .defaults_path()
            .map(|p| DefaultApps::load(&p))
            .unwrap_or_default();
        let default_id = dirs.default_app(&robin, &names).map(|a| a.id);
        let mut apps = dirs.apps();
        // A default that menus hide, or that doesn't list the type, still
        // leads the list.
        if let Some(id) = &default_id {
            if !apps.iter().any(|a| &a.id == id) {
                apps.extend(dirs.find(id));
            }
        }
        let mut rec = Vec::new();
        let mut other = Vec::new();
        for app in apps {
            let is_default = default_id.as_ref() == Some(&app.id);
            let wanted = is_default
                || app
                    .mime
                    .iter()
                    .any(|m| kinds.iter().any(|k| *k == mime_db.canonical(m)));
            let icon = load_icon(dirs, &app.icon);
            let off = (app.terminal && dirs.terminal.is_none()).then(|| NO_TERMINAL.to_string());
            let choice = Choice {
                app,
                is_default,
                icon,
                off,
            };
            if wanted {
                rec.push(choice);
            } else {
                other.push(choice);
            }
        }
        // The default first; the rest keep their by-name order.
        rec.sort_by_key(|c| !c.is_default);
        let recommended = rec.len();
        rec.extend(other);
        Chooser {
            file: file.to_path_buf(),
            file_name: file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            mime,
            comment,
            choices: rec,
            recommended,
            terminal: dirs.terminal.clone(),
        }
    }

    /// The lines for `query`: apps matching every word in their name,
    /// generic name or keywords, under their section; a section with no
    /// match has no header.
    pub fn lines(&self, query: &str) -> Vec<Line> {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let hit = |c: &Choice| {
            words.iter().all(|w| {
                c.app.name.to_lowercase().contains(w)
                    || c.app.generic.to_lowercase().contains(w)
                    || c.app.keywords.iter().any(|k| k.to_lowercase().contains(w))
            })
        };
        let mut out = Vec::new();
        for (title, range) in [
            ("RECOMMENDED", 0..self.recommended),
            ("OTHER APPS", self.recommended..self.choices.len()),
        ] {
            let at: Vec<usize> = range.filter(|&i| hit(&self.choices[i])).collect();
            if !at.is_empty() {
                out.push(Line::Header(title));
                out.extend(at.into_iter().map(Line::App));
            }
        }
        out
    }

    /// "Always use for every JPEG image".
    pub fn always_label(&self) -> String {
        format!("Always use for every {}", self.comment)
    }

    /// The argv that opens the file with choice `i`.
    pub fn argv(&self, i: usize) -> Result<Vec<OsString>, ExecError> {
        let c = self
            .choices
            .get(i)
            .ok_or_else(|| ExecError("that app is gone".into()))?;
        if let Some(why) = &c.off {
            return Err(ExecError(why.clone()));
        }
        exec_argv(
            &c.app,
            std::slice::from_ref(&self.file),
            self.terminal.as_deref(),
        )
    }
}

/// The argv for opening `file` with Robin's saved default for its type,
/// if one is saved and the app is still installed. Cheap when nothing
/// is saved: one small file read, no scan of the apps. A missing
/// terminal for a terminal app is `None`, same as nothing saved.
pub fn saved_default_argv(dirs: &AppDirs, file: &Path) -> Option<Vec<OsString>> {
    let robin = DefaultApps::load(&dirs.defaults_path()?);
    if robin.is_empty() {
        return None;
    }
    let mime_db = Mime::load(dirs);
    let mime = mime_db.detect(file);
    let id = mime_db.names(&mime).iter().find_map(|m| robin.get(m))?;
    let app = dirs.find(id)?;
    exec_argv(&app, &[file.to_path_buf()], dirs.terminal.as_deref()).ok()
}

/// How a double-click or the viewer's open-with button starts a file
/// Robin doesn't view: Robin's saved default, else the desktop's, else
/// `xdg-open` (`None`). A terminal app with no terminal is an error,
/// not a silent fallback.
pub fn preferred_argv(
    dirs: &AppDirs,
    file: &Path,
) -> Result<Option<Vec<OsString>>, (String, String)> {
    let robin = dirs
        .defaults_path()
        .map(|p| DefaultApps::load(&p))
        .unwrap_or_default();
    let mime_db = Mime::load(dirs);
    let mime = mime_db.detect(file);
    let names = mime_db.names(&mime);
    let Some(app) = dirs.default_app(&robin, &names) else {
        return Ok(None);
    };
    match exec_argv(&app, &[file.to_path_buf()], dirs.terminal.as_deref()) {
        Ok(argv) => Ok(Some(argv)),
        Err(e) => Err((app.name, e.0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A private tree under the system temp dir, removed on drop. Every
    /// test points `AppDirs` at one, so nothing real is read or written.
    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("robin-apps-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Tmp(dir)
        }

        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            p
        }

        /// `AppDirs` with a user folder, one system folder and a config
        /// folder, all in here.
        fn dirs(&self) -> AppDirs {
            AppDirs {
                data_home: Some(self.0.join("home/share")),
                data_dirs: vec![self.0.join("sys/share")],
                config_home: Some(self.0.join("home/config")),
                config_dirs: vec![self.0.join("sys/etc")],
                locales: Vec::new(),
                terminal: None,
            }
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn desktop(name: &str, extra: &str) -> String {
        format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec={} %F\n{extra}",
            name.to_lowercase()
        )
    }

    fn app(exec: &str) -> App {
        App {
            id: "org.gimp.GIMP.desktop".into(),
            name: "GIMP".into(),
            generic: "Image Editor".into(),
            keywords: vec![],
            exec: exec.into(),
            icon: "gimp".into(),
            mime: vec![],
            terminal: false,
            path: PathBuf::from("/usr/share/applications/org.gimp.GIMP.desktop"),
        }
    }

    fn strs(v: Vec<OsString>) -> Vec<String> {
        v.into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    }

    fn files(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    // ----------------------------------------------------- Exec

    #[test]
    fn exec_file_codes_fill_in_paths_and_urls() {
        let f = files(&["/p/a b.jpg", "/p/c.jpg"]);
        let a = |exec: &str| strs(exec_argv(&app(exec), &f, None).unwrap());
        assert_eq!(a("gimp %f"), ["gimp", "/p/a b.jpg"], "%f is the first file");
        assert_eq!(
            a("gimp %F"),
            ["gimp", "/p/a b.jpg", "/p/c.jpg"],
            "%F is one argument per file"
        );
        assert_eq!(a("gimp %u"), ["gimp", "file:///p/a%20b.jpg"]);
        assert_eq!(
            a("gimp %U"),
            ["gimp", "file:///p/a%20b.jpg", "file:///p/c.jpg"]
        );
        assert_eq!(a("viewer --open=%f"), ["viewer", "--open=/p/a b.jpg"]);
        assert_eq!(
            a("viewer --open=%F"),
            ["viewer", "--open=/p/a b.jpg"],
            "inside a longer word %F is the first file"
        );
        assert_eq!(
            a("x %U %F"),
            [
                "x",
                "file:///p/a%20b.jpg",
                "file:///p/c.jpg",
                "/p/a b.jpg",
                "/p/c.jpg"
            ]
        );
    }

    #[test]
    fn exec_info_codes_icon_name_and_desktop_path() {
        let f = files(&["/p/a.jpg"]);
        let a = |exec: &str, app: &App| {
            let with = App {
                exec: exec.into(),
                ..app.clone()
            };
            strs(exec_argv(&with, &f, None).unwrap())
        };
        let gimp = app("x");
        assert_eq!(
            a("gimp %i %f", &gimp),
            ["gimp", "--icon", "gimp", "/p/a.jpg"]
        );
        assert_eq!(a("gimp --name=%c", &gimp), ["gimp", "--name=GIMP"]);
        assert_eq!(
            a("gimp --entry=%k", &gimp),
            [
                "gimp",
                "--entry=/usr/share/applications/org.gimp.GIMP.desktop"
            ]
        );
        let none = App {
            icon: String::new(),
            ..gimp
        };
        assert_eq!(
            a("gimp %i %f", &none),
            ["gimp", "/p/a.jpg"],
            "no icon, no --icon"
        );
    }

    #[test]
    fn exec_percent_escapes_and_deprecated_codes() {
        let f = files(&["/p/a.jpg"]);
        let a = |exec: &str| strs(exec_argv(&app(exec), &f, None).unwrap());
        assert_eq!(a("tool 100%% %f"), ["tool", "100%", "/p/a.jpg"]);
        assert_eq!(a("tool --pct=%%"), ["tool", "--pct=%"]);
        for code in ["%d", "%D", "%n", "%N", "%v", "%m"] {
            assert_eq!(
                a(&format!("tool {code} %f")),
                ["tool", "/p/a.jpg"],
                "{code} is deprecated and expands to nothing"
            );
        }
        assert_eq!(a("tool %z %f"), ["tool", "/p/a.jpg"], "unknown codes too");
        assert_eq!(a("tool"), ["tool"], "no file code, no file");
    }

    #[test]
    fn exec_without_files_drops_the_file_codes() {
        let a = |exec: &str| strs(exec_argv(&app(exec), &[], None).unwrap());
        assert_eq!(a("gimp %f"), ["gimp"]);
        assert_eq!(a("gimp %F %U --new"), ["gimp", "--new"]);
    }

    #[test]
    fn exec_quoting_follows_the_desktop_entry_rules_and_never_a_shell() {
        let f = files(&["/p/$(touch pwned) `x`; rm -rf *.jpg"]);
        let a = |exec: &str| strs(exec_argv(&app(exec), &f, None).unwrap());
        // The name is one argument whatever is in it.
        assert_eq!(
            a("gimp %f"),
            ["gimp", "/p/$(touch pwned) `x`; rm -rf *.jpg"]
        );
        // Quotes group words; \" and \\ escape inside them.
        assert_eq!(
            a(r#""/opt/My App/run" --title "say \"hi\" \\ there" %f"#),
            [
                "/opt/My App/run",
                "--title",
                r#"say "hi" \ there"#,
                "/p/$(touch pwned) `x`; rm -rf *.jpg"
            ]
        );
        assert_eq!(a("  a   b  "), ["a", "b"]);
        assert_eq!(a(r#"a "" b"#), ["a", "", "b"], "an empty quoted word stays");
        // The metacharacters of an Exec line are plain text.
        assert_eq!(a("a | b && c > d"), ["a", "|", "b", "&&", "c", ">", "d"]);
        assert!(exec_argv(&app(r#"a "unclosed"#), &f, None).is_err());
        assert!(exec_argv(&app("   "), &f, None).is_err());
        assert!(
            exec_argv(&app("%f"), &f, None).is_err(),
            "no program to run"
        );
    }

    #[test]
    fn terminal_apps_run_through_the_terminal_helper() {
        let vim = App {
            terminal: true,
            ..app("vim %F")
        };
        assert_eq!(
            strs(
                exec_argv(
                    &vim,
                    &files(&["/p/a.txt"]),
                    Some(&[OsString::from("xdg-terminal-exec")][..])
                )
                .unwrap()
            ),
            ["xdg-terminal-exec", "vim", "/p/a.txt"]
        );
        assert_eq!(
            strs(
                exec_argv(
                    &vim,
                    &files(&["/p/a.txt"]),
                    Some(&[OsString::from("kitty")][..])
                )
                .unwrap()
            ),
            ["kitty", "-e", "vim", "/p/a.txt"],
            "$TERMINAL is invoked with -e"
        );
        assert_eq!(
            strs(
                exec_argv(
                    &vim,
                    &files(&["/p/a.txt"]),
                    Some(&[OsString::from("kitty"), OsString::from("--single-instance")][..]),
                )
                .unwrap()
            ),
            ["kitty", "--single-instance", "-e", "vim", "/p/a.txt"],
            "a $TERMINAL with arguments keeps them and still gets -e"
        );
        assert_eq!(
            exec_argv(&vim, &files(&["/p/a.txt"]), None).unwrap_err().0,
            NO_TERMINAL
        );
    }

    #[test]
    fn file_urls_escape_all_but_unreserved_bytes() {
        assert_eq!(
            file_url(Path::new("/a/b c/é#?%.png")),
            "file:///a/b%20c/%C3%A9%23%3F%25.png"
        );
        assert_eq!(file_url(Path::new("/a-b_c.d~e")), "file:///a-b_c.d~e");
    }

    // ------------------------------------------------ .desktop

    #[test]
    fn a_desktop_file_gives_its_main_group_with_localized_names() {
        let text = "[Desktop Entry]\nType=Application\nName=Image Viewer\nName[de]=Bildbetrachter\n\
                    Name[de_AT]=Bildanzeiger\nGenericName=Viewer\nKeywords=photo;picture;\nKeywords[de]=foto;bild;\n\
                    Exec=viewer %U\nIcon=viewer\nMimeType=image/png;image/jpeg;\nTryExec=viewer\n\
                    [Desktop Action new]\nName=New window\nExec=viewer --new\n";
        let p = Path::new("/x/viewer.desktop");
        let plain = parse_desktop(text, "viewer.desktop", p, &[]).unwrap();
        assert_eq!(plain.app.name, "Image Viewer");
        assert_eq!(plain.app.generic, "Viewer");
        assert_eq!(plain.app.keywords, ["photo", "picture"]);
        assert_eq!(plain.app.mime, ["image/png", "image/jpeg"]);
        assert_eq!(plain.app.exec, "viewer %U", "the action's Exec is not used");
        assert_eq!(plain.try_exec.as_deref(), Some("viewer"));
        assert!(!plain.hidden);
        let de = parse_desktop(
            text,
            "viewer.desktop",
            p,
            &locale_candidates(&["de_AT.UTF-8".into()]),
        )
        .unwrap();
        assert_eq!(de.app.name, "Bildanzeiger", "the most specific locale wins");
        assert_eq!(de.app.keywords, ["foto", "bild"]);
        let at = parse_desktop(text, "viewer.desktop", p, &["fr".into()]).unwrap();
        assert_eq!(at.app.name, "Image Viewer", "no French: the plain name");
    }

    #[test]
    fn only_applications_with_a_name_and_exec_count() {
        let p = Path::new("/x/a.desktop");
        let parse = |t: &str| parse_desktop(t, "a.desktop", p, &[]);
        assert!(parse("[Desktop Entry]\nType=Link\nName=A\nURL=x\n").is_none());
        assert!(parse("[Desktop Entry]\nType=Application\nExec=a\n").is_none());
        assert!(parse("[Desktop Entry]\nType=Application\nName=A\n").is_none());
        assert!(parse("[Other]\nType=Application\nName=A\nExec=a\n").is_none());
        let hidden =
            parse("[Desktop Entry]\nType=Application\nName=A\nExec=a\nNoDisplay=true\n").unwrap();
        assert!(hidden.hidden && !hidden.hidden_flag);
        let gone =
            parse("[Desktop Entry]\nType=Application\nName=A\nExec=a\nHidden=true\n").unwrap();
        assert!(gone.hidden && gone.hidden_flag);
    }

    #[test]
    fn listing_skips_hidden_no_display_and_missing_try_exec() {
        let t = Tmp::new("list");
        let exe = t.write("bin/present", "#!/bin/sh\n");
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let share = "sys/share/applications";
        t.write(&format!("{share}/ok.desktop"), &desktop("Ok", ""));
        t.write(
            &format!("{share}/nodisplay.desktop"),
            &desktop("Nodisplay", "NoDisplay=true\n"),
        );
        t.write(
            &format!("{share}/hidden.desktop"),
            &desktop("Hidden", "Hidden=true\n"),
        );
        t.write(
            &format!("{share}/missing.desktop"),
            &desktop("Missing", "TryExec=/nonexistent/robin-test-program\n"),
        );
        t.write(
            &format!("{share}/here.desktop"),
            &desktop("Here", &format!("TryExec={}\n", exe.display())),
        );
        t.write(
            &format!("{share}/notexec.desktop"),
            &desktop(
                "Notexec",
                &format!(
                    "TryExec={}\n",
                    t.0.join("sys/share/applications/ok.desktop").display()
                ),
            ),
        );
        t.write(&format!("{share}/readme.txt"), "not an app");
        t.write(&format!("{share}/sub/deep.desktop"), &desktop("Deep", ""));
        let names: Vec<String> = t.dirs().apps().into_iter().map(|a| a.id).collect();
        assert_eq!(names, ["sub-deep.desktop", "here.desktop", "ok.desktop"]);
    }

    #[test]
    fn a_user_desktop_file_overrides_or_removes_the_system_one() {
        let t = Tmp::new("override");
        t.write("sys/share/applications/a.desktop", &desktop("System A", ""));
        t.write("sys/share/applications/b.desktop", &desktop("System B", ""));
        t.write("sys/share/applications/c.desktop", &desktop("System C", ""));
        t.write("home/share/applications/a.desktop", &desktop("User A", ""));
        t.write(
            "home/share/applications/b.desktop",
            &desktop("User B", "Hidden=true\n"),
        );
        let got: Vec<String> = t.dirs().apps().into_iter().map(|a| a.name).collect();
        assert_eq!(got, ["System C", "User A"], "b is removed, a is the user's");
    }

    #[test]
    fn symlinked_desktop_files_are_followed() {
        let t = Tmp::new("link");
        let real = t.write("store/real.desktop", &desktop("Linked", ""));
        let dir = t.0.join("sys/share/applications");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&real, dir.join("linked.desktop")).unwrap();
        let got: Vec<String> = t.dirs().apps().into_iter().map(|a| a.name).collect();
        assert_eq!(got, ["Linked"]);
    }

    #[test]
    fn find_takes_hidden_menu_entries_but_not_deleted_or_missing_ones() {
        let t = Tmp::new("find");
        t.write(
            "sys/share/applications/quiet.desktop",
            &desktop("Quiet", "NoDisplay=true\n"),
        );
        t.write(
            "sys/share/applications/kde/dolphin.desktop",
            &desktop("Dolphin", ""),
        );
        t.write("sys/share/applications/gone.desktop", &desktop("Gone", ""));
        t.write(
            "home/share/applications/gone.desktop",
            &desktop("Gone", "Hidden=true\n"),
        );
        let d = t.dirs();
        assert_eq!(d.find("quiet.desktop").unwrap().name, "Quiet");
        assert_eq!(d.find("kde-dolphin.desktop").unwrap().name, "Dolphin");
        assert!(
            d.find("gone.desktop").is_none(),
            "the user's Hidden copy wins"
        );
        assert!(d.find("nope.desktop").is_none());
        assert!(d.find("../../etc/passwd").is_none());
        assert!(d.find("quiet").is_none());
    }

    // ------------------------------------------------------ dirs

    #[test]
    fn dirs_follow_the_xdg_variables_and_ignore_relative_ones() {
        let vars = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let d = AppDirs::from_vars(vars(&[("HOME", "/home/sky")]));
        assert_eq!(d.data_home, Some(PathBuf::from("/home/sky/.local/share")));
        assert_eq!(
            d.data_dirs,
            [
                PathBuf::from("/usr/local/share"),
                PathBuf::from("/usr/share")
            ]
        );
        assert_eq!(d.config_home, Some(PathBuf::from("/home/sky/.config")));
        assert_eq!(d.config_dirs, [PathBuf::from("/etc/xdg")]);
        assert_eq!(
            d.defaults_path(),
            Some(PathBuf::from("/home/sky/.config/robin/default-apps"))
        );
        let d = AppDirs::from_vars(vars(&[
            ("HOME", "/home/sky"),
            ("XDG_DATA_HOME", "/d/home"),
            ("XDG_DATA_DIRS", "/d/one:rel/two:/d/three"),
            ("XDG_CONFIG_HOME", "relative"),
            ("LANG", "de_AT.UTF-8"),
            ("LANGUAGE", "fr:en"),
        ]));
        assert_eq!(d.data_home, Some(PathBuf::from("/d/home")));
        assert_eq!(
            d.data_dirs,
            [PathBuf::from("/d/one"), PathBuf::from("/d/three")]
        );
        assert_eq!(
            d.config_home,
            Some(PathBuf::from("/home/sky/.config")),
            "relative is ignored"
        );
        assert_eq!(d.locales, ["fr", "en", "de_AT", "de"]);
        let none = AppDirs::from_vars(vars(&[]));
        assert_eq!(none.data_home, None);
        assert_eq!(none.defaults_path(), None);
    }

    #[test]
    fn a_seeded_home_sees_only_itself() {
        let d = AppDirs::under(Path::new("/tmp/h"));
        assert_eq!(d.data_home, Some(PathBuf::from("/tmp/h/.local/share")));
        assert!(d.data_dirs.is_empty() && d.config_dirs.is_empty());
        assert_eq!(
            d.defaults_path(),
            Some(PathBuf::from("/tmp/h/.config/robin/default-apps"))
        );
        assert!(AppDirs::default().apps().is_empty());
    }

    // ------------------------------------------------------ mime

    const GLOBS: &str = "# comment\n\
        50:image/jpeg:*.jpg\n50:image/jpeg:*.jpeg\n50:image/png:*.png\n\
        50:text/plain:*.txt\n50:text/markdown:*.md\n\
        50:application/x-compressed-tar:*.tar.gz\n50:application/gzip:*.gz\n\
        50:text/x-makefile:Makefile\n\
        50:image/x-xcf:*.xcf:cs\n\
        10:application/x-weak:*.weak\n60:application/x-strong:*.weak\n";

    fn mime_tree(t: &Tmp) -> AppDirs {
        t.write("sys/share/mime/globs2", GLOBS);
        t.write("sys/share/mime/aliases", "image/x-png image/png\n");
        t.write(
            "sys/share/mime/subclasses",
            "text/markdown text/plain\nimage/svg+xml application/xml\n",
        );
        t.write(
            "sys/share/mime/image/jpeg.xml",
            "<mime-type type=\"image/jpeg\">\n<comment>JPEG image</comment>\n\
             <comment xml:lang=\"de\">JPEG-Bild</comment>\n<comments>no</comments></mime-type>",
        );
        t.dirs()
    }

    #[test]
    fn a_name_is_typed_by_the_heaviest_then_longest_glob() {
        let t = Tmp::new("globs");
        let m = Mime::load(&mime_tree(&t));
        let ty = |n: &str| m.detect(Path::new(&format!("/nowhere/{n}")));
        assert_eq!(ty("IMG_0412.jpg"), "image/jpeg");
        assert_eq!(
            ty("IMG_0412.JPG"),
            "image/jpeg",
            "any case when not case-sensitive"
        );
        assert_eq!(
            ty("backup.tar.gz"),
            "application/x-compressed-tar",
            "the longer glob"
        );
        assert_eq!(ty("file.gz"), "application/gzip");
        assert_eq!(ty("Makefile"), "text/x-makefile");
        assert_eq!(
            ty("makefile"),
            "text/x-makefile",
            "the glob isn't marked cs"
        );
        assert_eq!(ty("shot.xcf"), "image/x-xcf");
        assert_eq!(
            ty("shot.XCF"),
            "application/octet-stream",
            "cs globs match case exactly"
        );
        assert_eq!(ty("x.weak"), "application/x-strong", "weight 60 beats 10");
        assert_eq!(
            ty("noext"),
            "application/octet-stream",
            "nothing there to read"
        );
    }

    #[test]
    fn globs_support_stars_marks_and_sets() {
        let g = |p: &str, t: &str| {
            glob_match(
                &p.chars().collect::<Vec<_>>(),
                &t.chars().collect::<Vec<_>>(),
            )
        };
        assert!(g("*.jpg", "a.jpg") && !g("*.jpg", "a.jpgx"));
        assert!(g("a?c", "abc") && !g("a?c", "ac"));
        assert!(g("[a-c]x", "bx") && !g("[a-c]x", "dx"));
        assert!(g("[!a]x", "bx") && !g("[!a]x", "ax"));
        assert!(g("*", "") && g("a*b*c", "axxbyyc"));
    }

    #[test]
    fn unknown_names_are_text_or_octet_stream_by_their_first_bytes() {
        let t = Tmp::new("sniff");
        let m = Mime::load(&mime_tree(&t));
        let text = t.write("notes", "hello\nworld é\n");
        let bin = t.write("blob", "ab\0cd");
        let empty = t.write("empty", "");
        assert_eq!(m.detect(&text), "text/plain");
        assert_eq!(m.detect(&bin), "application/octet-stream");
        assert_eq!(m.detect(&empty), "application/octet-stream");
        assert_eq!(m.detect(&t.0.join("missing")), "application/octet-stream");
        // A multi-byte character cut by the 512-byte window is still text.
        let cut = t.write("cut", &format!("{}é", "a".repeat(511)));
        assert_eq!(m.detect(&cut), "text/plain");
        // A FIFO is not read (it would block): not text.
        let fifo = t.0.join("pipe");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert_eq!(m.detect(&fifo), "application/octet-stream");
    }

    #[test]
    fn aliases_parents_and_comments_come_from_the_tables() {
        let t = Tmp::new("tables");
        let dirs = mime_tree(&t);
        let m = Mime::load(&dirs);
        assert_eq!(m.canonical("image/x-png"), "image/png");
        assert_eq!(m.names("image/png"), ["image/png", "image/x-png"]);
        assert_eq!(m.ancestors("text/markdown"), ["text/plain"]);
        assert_eq!(
            m.ancestors("text/x-makefile"),
            ["text/plain"],
            "text/* is plain text"
        );
        assert_eq!(m.ancestors("image/svg+xml"), ["application/xml"]);
        assert!(m.ancestors("image/png").is_empty());
        assert_eq!(m.comment("image/jpeg"), "JPEG image");
        assert_eq!(m.comment("image/png"), "image/png", "no comment: the type");
        let de = Mime::load(&AppDirs {
            locales: vec!["de".into()],
            ..dirs
        });
        assert_eq!(de.comment("image/jpeg"), "JPEG-Bild");
        assert_eq!(
            pick_comment("<comment>A &amp; B</comment>", &[]).unwrap(),
            "A & B"
        );
    }

    // ----------------------------------------------- defaults

    #[test]
    fn robins_defaults_round_trip_and_keep_other_lines_on_save() {
        let t = Tmp::new("defaults");
        let d = t.dirs();
        let path = d.defaults_path().unwrap();
        assert!(DefaultApps::load(&path).is_empty(), "missing file: none");
        save_default(&d, "image/jpeg", "gimp.desktop").unwrap();
        save_default(&d, "application/pdf", "zathura.desktop").unwrap();
        save_default(&d, "image/jpeg", "viewer.desktop").unwrap();
        let got = DefaultApps::load(&path);
        assert_eq!(got.get("image/jpeg"), Some("viewer.desktop"));
        assert_eq!(got.get("application/pdf"), Some("zathura.desktop"));
        assert_eq!(DefaultApps::parse(&got.render()), got);
        assert!(path.starts_with(t.0.join("home/config/robin")));
        // Junk lines are ignored, not fatal.
        let junk = DefaultApps::parse("# c\nnot a line\nbad = x\nimage/png = a.desktop\n= \n");
        assert_eq!(junk.get("image/png"), Some("a.desktop"));
        assert!(junk.get("bad").is_none());
    }

    #[test]
    fn robins_defaults_file_is_read_as_a_small_regular_file_only() {
        let t = Tmp::new("defaults-odd");
        let d = t.dirs();
        let path = d.defaults_path().unwrap();
        let real = t.write("elsewhere", "image/png = a.desktop\n");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();
        assert!(DefaultApps::load(&path).is_empty(), "a symlink is refused");
        std::fs::remove_file(&path).unwrap();
        std::fs::write(
            &path,
            format!("image/png = a.desktop\n{}", "#".repeat(MAX_DEFAULTS_BYTES)),
        )
        .unwrap();
        assert!(DefaultApps::load(&path).is_empty(), "too big");
        std::fs::write(&path, "image/png = a.desktop\n").unwrap();
        assert_eq!(DefaultApps::load(&path).get("image/png"), Some("a.desktop"));
    }

    const MIMEAPPS: &str = "[Added Associations]\nimage/jpeg=added.desktop;\n\
        [Default Applications]\nimage/jpeg=missing.desktop;sys.desktop;\nimage/png=sys.desktop;\n";

    #[test]
    fn the_system_default_is_read_from_mimeapps_and_never_written() {
        let t = Tmp::new("sysdefault");
        t.write("sys/share/applications/sys.desktop", &desktop("Sys", ""));
        let list = t.write("home/config/mimeapps.list", MIMEAPPS);
        let before = std::fs::read(&list).unwrap();
        let d = t.dirs();
        let jpeg = vec!["image/jpeg".to_string()];
        assert_eq!(
            d.system_default(&jpeg).unwrap().id,
            "sys.desktop",
            "the first line that is installed"
        );
        assert!(d.system_default(&["text/plain".to_string()]).is_none());
        let robin = DefaultApps::default();
        assert_eq!(d.default_app(&robin, &jpeg).unwrap().id, "sys.desktop");
        // Saving Robin's default leaves the desktop's file byte for byte.
        save_default(&d, "image/jpeg", "sys.desktop").unwrap();
        assert_eq!(std::fs::read(&list).unwrap(), before);
        // The lower-priority lists count only when higher ones say nothing.
        std::fs::remove_file(&list).unwrap();
        t.write(
            "sys/etc/mimeapps.list",
            "[Default Applications]\nimage/jpeg=sys.desktop;\n",
        );
        assert_eq!(d.system_default(&jpeg).unwrap().id, "sys.desktop");
    }

    // -------------------------------------------------- chooser

    fn chooser_tree(t: &Tmp) -> AppDirs {
        let dirs = mime_tree(t);
        let apps = "sys/share/applications";
        t.write(
            &format!("{apps}/viewer.desktop"),
            &desktop(
                "Image Viewer",
                "GenericName=Viewer\nMimeType=image/png;image/jpeg;\nKeywords=photo;\n",
            ),
        );
        t.write(
            &format!("{apps}/gimp.desktop"),
            &desktop(
                "GIMP",
                "GenericName=Image Editor\nMimeType=image/*;image/jpeg;\nKeywords=paint;retouch;\n",
            ),
        );
        t.write(
            &format!("{apps}/oldname.desktop"),
            &desktop("Old Png App", "MimeType=image/x-png;\n"),
        );
        t.write(
            &format!("{apps}/editor.desktop"),
            &desktop("Text Editor", "GenericName=Editor\nMimeType=text/plain;\n"),
        );
        t.write(
            &format!("{apps}/mark.desktop"),
            &desktop("Marker", "MimeType=text/markdown;\n"),
        );
        t.write(
            &format!("{apps}/files.desktop"),
            &desktop("Files", "MimeType=inode/directory;\n"),
        );
        t.write(
            &format!("{apps}/zeta.desktop"),
            &desktop("Zeta Player", "GenericName=Media\nMimeType=video/mp4;\n"),
        );
        dirs
    }

    fn names(c: &Chooser, lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| match l {
                Line::Header(h) => format!("# {h}"),
                Line::App(i) => c.choices[*i].app.name.clone(),
            })
            .collect()
    }

    #[test]
    fn the_chooser_splits_recommended_from_the_rest_by_type_and_parent_type() {
        let t = Tmp::new("chooser");
        let dirs = chooser_tree(&t);
        let c = Chooser::build(&dirs, &t.write("pics/IMG_0412.jpg", "x"));
        assert_eq!(c.mime, "image/jpeg");
        assert_eq!(c.comment, "JPEG image");
        assert_eq!(c.always_label(), "Always use for every JPEG image");
        assert_eq!(c.file_name, "IMG_0412.jpg");
        assert_eq!(
            names(&c, &c.lines("")),
            [
                "# RECOMMENDED",
                "GIMP",
                "Image Viewer",
                "# OTHER APPS",
                "Files",
                "Marker",
                "Old Png App",
                "Text Editor",
                "Zeta Player"
            ]
        );
        // A markdown file also counts as plain text.
        let md = Chooser::build(&dirs, &t.write("pics/notes.md", "# hi"));
        assert_eq!(
            names(&md, &md.lines(""))[..3],
            ["# RECOMMENDED", "Marker", "Text Editor"],
            "its own type, then a parent type, by name"
        );
        // A legacy alias in MimeType still matches the canonical type.
        let png = Chooser::build(&dirs, &t.write("pics/a.png", "x"));
        assert!(names(&png, &png.lines("")).contains(&"Old Png App".to_string()));
        assert_eq!(png.recommended, 2, "Image Viewer and Old Png App");
    }

    #[test]
    fn the_current_default_leads_with_its_tag() {
        let t = Tmp::new("default-first");
        let dirs = chooser_tree(&t);
        let photo = t.write("pics/a.jpg", "x");
        let plain = Chooser::build(&dirs, &photo);
        assert!(
            plain.choices.iter().all(|c| !c.is_default),
            "no default saved"
        );
        t.write(
            "home/config/mimeapps.list",
            "[Default Applications]\nimage/jpeg=viewer.desktop;\n",
        );
        let sys = Chooser::build(&dirs, &photo);
        assert_eq!(
            names(&sys, &sys.lines(""))[1],
            "Image Viewer",
            "the system default leads"
        );
        assert!(sys.choices[0].is_default && !sys.choices[1].is_default);
        // Robin's own default overrides the system's.
        save_default(&dirs, "image/jpeg", "gimp.desktop").unwrap();
        let robin = Chooser::build(&dirs, &photo);
        assert_eq!(names(&robin, &robin.lines(""))[1], "GIMP");
        let tagged: Vec<&str> = robin
            .choices
            .iter()
            .filter(|c| c.is_default)
            .map(|c| c.app.name.as_str())
            .collect();
        assert_eq!(tagged, ["GIMP"], "one default");
        // A default that doesn't list the type still leads RECOMMENDED.
        save_default(&dirs, "image/jpeg", "zeta.desktop").unwrap();
        let odd = Chooser::build(&dirs, &photo);
        assert_eq!(
            names(&odd, &odd.lines(""))[..3],
            ["# RECOMMENDED", "Zeta Player", "GIMP"]
        );
        // A default that is gone falls back to the system's.
        save_default(&dirs, "image/jpeg", "uninstalled.desktop").unwrap();
        let gone = Chooser::build(&dirs, &photo);
        assert_eq!(names(&gone, &gone.lines(""))[1], "Image Viewer");
    }

    #[test]
    fn search_matches_name_generic_name_and_keywords_and_hides_empty_sections() {
        let t = Tmp::new("search");
        let dirs = chooser_tree(&t);
        let c = Chooser::build(&dirs, &t.write("a.jpg", "x"));
        let q = |s: &str| names(&c, &c.lines(s));
        assert_eq!(
            q("gim"),
            ["# RECOMMENDED", "GIMP"],
            "the empty section has no header"
        );
        assert_eq!(
            q("EDITOR"),
            ["# RECOMMENDED", "GIMP", "# OTHER APPS", "Text Editor"],
            "generic name, any case"
        );
        assert_eq!(q("retouch"), ["# RECOMMENDED", "GIMP"], "keywords");
        assert_eq!(
            q("image edit"),
            ["# RECOMMENDED", "GIMP"],
            "every word must match"
        );
        assert_eq!(q("zeta"), ["# OTHER APPS", "Zeta Player"]);
        assert!(q("gimpp").is_empty(), "nothing matches: no headers either");
        assert_eq!(q("   ").len(), 9, "blank is everything");
    }

    #[test]
    fn a_pick_launches_with_the_file_as_one_argument() {
        let t = Tmp::new("pick");
        let dirs = chooser_tree(&t);
        let c = Chooser::build(&dirs, &t.write("my pics/a b.jpg", "x"));
        let gimp = c.choices.iter().position(|a| a.app.name == "GIMP").unwrap();
        let argv = strs(c.argv(gimp).unwrap());
        assert_eq!(argv[0], "gimp");
        assert!(argv[1].ends_with("my pics/a b.jpg"), "{argv:?}");
        assert_eq!(argv.len(), 2);
        assert!(c.argv(99).is_err());
    }

    #[test]
    fn a_saved_default_opens_the_file_and_beats_the_system_default() {
        let t = Tmp::new("saved");
        let dirs = chooser_tree(&t);
        let photo = t.write("pics/a.jpg", "x");
        assert!(
            saved_default_argv(&dirs, &photo).is_none(),
            "nothing saved: xdg-open"
        );
        t.write(
            "home/config/mimeapps.list",
            "[Default Applications]\nimage/jpeg=viewer.desktop;\n",
        );
        assert!(
            saved_default_argv(&dirs, &photo).is_none(),
            "the system default is xdg-open's job"
        );
        save_default(&dirs, "image/jpeg", "gimp.desktop").unwrap();
        let argv = strs(saved_default_argv(&dirs, &photo).unwrap());
        assert_eq!(argv[0], "gimp", "Robin's default overrides the system's");
        assert!(argv[1].ends_with("pics/a.jpg"));
        assert!(
            saved_default_argv(&dirs, &t.write("pics/b.png", "x")).is_none(),
            "another type keeps xdg-open"
        );
        save_default(&dirs, "image/jpeg", "uninstalled.desktop").unwrap();
        assert!(
            saved_default_argv(&dirs, &photo).is_none(),
            "an uninstalled app falls back"
        );
        let nothing = AppDirs::default();
        assert!(saved_default_argv(&nothing, &photo).is_none());
    }

    // ---------------------------------------------------- icons

    fn png(path: &Path, px: u32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        image::RgbaImage::from_pixel(px, px, image::Rgba([200, 30, 30, 255]))
            .save(path)
            .unwrap();
    }

    #[test]
    fn icons_prefer_hicolor_png_then_svg_then_pixmaps() {
        let t = Tmp::new("icons");
        let d = t.dirs();
        let hi = t.0.join("sys/share/icons/hicolor");
        let other = t.0.join("sys/share/icons/Adwaita");
        png(&hi.join("48x48/apps/both.png"), 48);
        png(&hi.join("16x16/apps/both.png"), 16);
        t.write("sys/share/icons/hicolor/scalable/apps/both.svg", "<svg/>");
        t.write("sys/share/icons/hicolor/scalable/apps/vector.svg", "<svg/>");
        png(&other.join("32x32/apps/themed.png"), 32);
        png(&t.0.join("sys/share/pixmaps/loose.png"), 64);
        let found = |n: &str| {
            find_icon(&d, n).map(|p| p.strip_prefix(&t.0).unwrap().to_string_lossy().into_owned())
        };
        assert_eq!(
            found("both").unwrap(),
            "sys/share/icons/hicolor/48x48/apps/both.png"
        );
        assert_eq!(
            found("vector").unwrap(),
            "sys/share/icons/hicolor/scalable/apps/vector.svg"
        );
        assert_eq!(
            found("themed").unwrap(),
            "sys/share/icons/Adwaita/32x32/apps/themed.png"
        );
        assert_eq!(found("loose").unwrap(), "sys/share/pixmaps/loose.png");
        assert!(found("nope").is_none() && found("").is_none());
        let abs = t.0.join("sys/share/pixmaps/loose.png");
        assert_eq!(find_icon(&d, abs.to_str().unwrap()), Some(abs));
        assert!(find_icon(&d, "/nonexistent/x.png").is_none());
    }

    #[test]
    fn icons_decode_to_a_small_square_and_vectors_wait_for_the_window() {
        let t = Tmp::new("icon-load");
        let d = t.dirs();
        png(
            &t.0.join("sys/share/icons/hicolor/128x128/apps/big.png"),
            128,
        );
        t.write("sys/share/icons/hicolor/scalable/apps/vec.svg", "<svg/>");
        t.write("sys/share/icons/hicolor/48x48/apps/bad.png", "not a png");
        match load_icon(&d, "big") {
            Icon::Pixels { w, h, rgba } => {
                assert_eq!((w, h), (ICON_PX, ICON_PX));
                assert_eq!(rgba.len(), (w * h * 4) as usize);
                assert_eq!(&rgba[..4], &[200, 30, 30, 255]);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(load_icon(&d, "vec"), Icon::Svg(_)));
        assert_eq!(load_icon(&d, "bad"), Icon::None, "a broken png is no icon");
        assert_eq!(load_icon(&d, "nope"), Icon::None);
    }

    #[test]
    fn exec_unescapes_string_escapes_before_splitting_words() {
        // Wine writes four backslashes so that, after the desktop file's
        // string escapes are undone, the argv has single backslashes.
        let text = concat!(
            "[Desktop Entry]\nType=Application\nName=Notepad\n",
            r#"Exec=env WINEPREFIX="/home/sky/.wine" wine C:\\\\windows\\\\command\\\\start.exe /Unix "/home/sky/.wine/dosdevices/c:/Program Files/App/app.exe" %f"#,
            "\n",
        );
        let e = parse_desktop(
            text,
            "notepad.desktop",
            Path::new("/x/notepad.desktop"),
            &[],
        )
        .unwrap();
        let argv = strs(exec_argv(&e.app, &files(&["/tmp/note.docx"]), None).unwrap());
        assert_eq!(
            argv,
            [
                "env",
                "WINEPREFIX=/home/sky/.wine",
                "wine",
                r"C:\windows\command\start.exe",
                "/Unix",
                "/home/sky/.wine/dosdevices/c:/Program Files/App/app.exe",
                "/tmp/note.docx",
            ]
        );
        let e = parse_desktop(
            "[Desktop Entry]\nType=Application\nName=T\nExec=tool path\\\\with\\\\slashes %f\n",
            "t.desktop",
            Path::new("/x/t.desktop"),
            &[],
        )
        .unwrap();
        assert_eq!(
            strs(exec_argv(&e.app, &files(&["/a"]), None).unwrap())[1],
            r"path\with\slashes"
        );
    }

    fn bin(t: &Tmp, name: &str) -> PathBuf {
        let p = t.write(&format!("bin/{name}"), "#!/bin/sh\n");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn find_terminal_prefers_terminal_then_xdg_terminal_exec() {
        let t = Tmp::new("term");
        bin(&t, "kitty");
        bin(&t, "xdg-terminal-exec");
        let path = t.0.join("bin");
        let find = |term: Option<&str>, path: &Path| {
            crate::terminal::find_with(term.map(OsString::from), Some(path.as_os_str()))
        };
        assert_eq!(
            find(Some("kitty"), &path).unwrap(),
            ["kitty"],
            "$TERMINAL wins when it is installed"
        );
        assert_eq!(
            find(None, &path).unwrap(),
            ["xdg-terminal-exec"],
            "else xdg-terminal-exec"
        );
        assert_eq!(
            find(Some("missing-term"), &path).unwrap(),
            ["xdg-terminal-exec"],
            "a missing $TERMINAL falls through"
        );
        assert_eq!(
            find(Some("kitty --single-instance"), &path).unwrap(),
            ["kitty", "--single-instance"],
            "arguments in $TERMINAL are kept"
        );
        assert!(find(None, &t.0.join("empty")).is_none());
        let kitty = path.join("kitty");
        let abs = kitty.as_os_str().to_os_string();
        assert_eq!(
            crate::terminal::find_with(Some(abs.clone()), None).unwrap(),
            [abs]
        );
        let kitty = [OsString::from("kitty")];
        assert_eq!(
            terminal_argv(&kitty, &["vim".into(), "a".into()]),
            ["kitty", "-e", "vim", "a"]
        );
        let xdg = [OsString::from("xdg-terminal-exec")];
        assert_eq!(
            terminal_argv(&xdg, &["vim".into()]),
            ["xdg-terminal-exec", "vim"]
        );
        let with_args = [OsString::from("kitty"), OsString::from("--single-instance")];
        assert_eq!(
            terminal_argv(&with_args, &["vim".into()]),
            ["kitty", "--single-instance", "-e", "vim"]
        );
    }

    #[test]
    fn a_terminal_app_is_listed_but_disabled_without_a_terminal() {
        let t = Tmp::new("term-app");
        let mut dirs = chooser_tree(&t);
        t.write(
            "sys/share/applications/vim.desktop",
            &desktop("Vim", "Terminal=true\nMimeType=text/plain;\n"),
        );
        let txt = t.write("notes.txt", "hi");
        let none = Chooser::build(&dirs, &txt);
        let at = none
            .choices
            .iter()
            .position(|c| c.app.name == "Vim")
            .expect("terminal apps stay in the list");
        assert_eq!(none.choices[at].off.as_deref(), Some(NO_TERMINAL));
        assert!(none.argv(at).is_err());
        dirs.terminal = Some(vec!["xdg-terminal-exec".into()]);
        let ok = Chooser::build(&dirs, &txt);
        let at = ok.choices.iter().position(|c| c.app.name == "Vim").unwrap();
        assert!(ok.choices[at].off.is_none());
        assert_eq!(
            strs(ok.argv(at).unwrap())[..2],
            ["xdg-terminal-exec", "vim"]
        );
    }

    #[test]
    fn a_saved_default_for_a_terminal_app_errors_without_a_terminal() {
        let t = Tmp::new("term-default");
        let mut dirs = chooser_tree(&t);
        t.write(
            "sys/share/applications/vim.desktop",
            &desktop("Vim", "Terminal=true\nMimeType=text/plain;\n"),
        );
        let txt = t.write("notes.txt", "hi");
        save_default(&dirs, "text/plain", "vim.desktop").unwrap();
        let err = preferred_argv(&dirs, &txt).unwrap_err();
        assert_eq!(err, ("Vim".into(), NO_TERMINAL.into()));
        assert!(
            saved_default_argv(&dirs, &txt).is_none(),
            "the cheap path doesn't launch it"
        );
        dirs.terminal = Some(vec!["kitty".into()]);
        let argv = strs(preferred_argv(&dirs, &txt).unwrap().unwrap());
        assert_eq!(argv[..3], ["kitty", "-e", "vim"]);
    }

    #[test]
    fn preferred_argv_uses_robin_then_the_system_default() {
        let t = Tmp::new("preferred");
        let dirs = chooser_tree(&t);
        let photo = t.write("pics/a.jpg", "x");
        assert!(
            preferred_argv(&dirs, &photo).unwrap().is_none(),
            "nothing at all: xdg-open"
        );
        t.write(
            "home/config/mimeapps.list",
            "[Default Applications]\nimage/jpeg=viewer.desktop;\n",
        );
        assert_eq!(
            strs(preferred_argv(&dirs, &photo).unwrap().unwrap())[0],
            "image",
            "the system default, not xdg-open"
        );
        save_default(&dirs, "image/jpeg", "gimp.desktop").unwrap();
        assert_eq!(
            strs(preferred_argv(&dirs, &photo).unwrap().unwrap())[0],
            "gimp",
            "Robin's default wins"
        );
    }
}
