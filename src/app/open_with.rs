//! The Open with… chooser's window side (DESIGN §4): building the list
//! off the UI thread, the search field, the pick, and the launch.

use std::cell::Cell;
use std::path::PathBuf;

use slint::{ModelRc, SharedPixelBuffer, VecModel};

use super::{redraw, run_device, show_toast, spawn_argv, AppWindow, Shared, State};
use crate::apps::{Chooser, Icon, Line};
use crate::focus::tab_step;
use crate::AppRow;

/// Heights of the list's lines, mirrored by `ow-lines` in app.slint.
const APP_H: f32 = 36.0;
const HEAD_H: f32 = 28.0;

/// Tab order (DESIGN §4): search, list, Always use, [Cancel], [Open].
pub const OW_SEARCH: i32 = 0;
pub const OW_LIST: i32 = 1;
pub const OW_ALWAYS: i32 = 2;
pub const OW_CANCEL: i32 = 3;
pub const OW_OPEN: i32 = 4;

/// Gap between the Always use checkbox and [Cancel] when they share a row.
pub const ALWAYS_GAP: f32 = 16.0;
/// The 14px box plus the 8px before the label text.
pub const ALWAYS_BOX: f32 = 22.0;

/// Whether the checkbox sits on its own row above the buttons: when
/// the label, a 16px gap, and the buttons don't fit in `footer`.
pub fn always_on_own_row(footer: f32, label: f32, buttons: f32) -> bool {
    footer < label + ALWAYS_BOX + ALWAYS_GAP + buttons
}

/// The open dialog.
pub(super) struct OpenWith {
    chooser: Chooser,
    /// Each choice's icon as the window draws it, made once.
    images: Vec<Option<slint::Image>>,
    query: String,
    lines: Vec<Line>,
    /// The picked choice (an index into `chooser.choices`).
    picked: Option<usize>,
    always: bool,
    /// Bumped when the list changed, so a redraw rebuilds it only then.
    rev: u64,
    shown: Cell<u64>,
    /// Bumped to scroll `reveal_y` into view.
    reveal: i32,
    reveal_y: f32,
    opened: Cell<bool>,
    /// The stop with the keyboard, in reading order.
    focus: i32,
}

impl OpenWith {
    fn new(chooser: Chooser) -> Self {
        let images = chooser.choices.iter().map(|c| image_of(&c.icon)).collect();
        let lines = chooser.lines("");
        Self {
            chooser,
            images,
            query: String::new(),
            lines,
            picked: None,
            always: false,
            rev: 1,
            shown: Cell::new(0),
            reveal: 0,
            reveal_y: 0.0,
            opened: Cell::new(false),
            focus: OW_SEARCH,
        }
    }

    /// [Open] can run: a picked app that isn't greyed out.
    fn can_open(&self) -> bool {
        self.picked
            .is_some_and(|i| self.chooser.choices.get(i).is_some_and(|c| c.off.is_none()))
    }

    /// The stops Tab can reach. [Open] is skipped while it is disabled.
    fn stops(&self) -> Vec<i32> {
        if self.can_open() {
            vec![OW_SEARCH, OW_LIST, OW_ALWAYS, OW_CANCEL, OW_OPEN]
        } else {
            vec![OW_SEARCH, OW_LIST, OW_ALWAYS, OW_CANCEL]
        }
    }

    fn tab(&mut self, forward: bool) {
        self.focus = tab_step(&self.stops(), self.focus, forward);
    }

    /// Listed app lines that can be picked, for arrows and type-to-open.
    fn enabled_lines(&self) -> Vec<usize> {
        self.lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| match l {
                Line::App(c)
                    if self
                        .chooser
                        .choices
                        .get(*c)
                        .is_some_and(|a| a.off.is_none()) =>
                {
                    Some(i)
                }
                _ => None,
            })
            .collect()
    }

    fn first_enabled(&self) -> Option<usize> {
        self.enabled_lines()
            .first()
            .and_then(|&line| match self.lines[line] {
                Line::App(i) => Some(i),
                _ => None,
            })
    }

    /// The picked choice's line, if it is listed.
    fn picked_line(&self) -> Option<usize> {
        let p = self.picked?;
        self.lines.iter().position(|l| *l == Line::App(p))
    }

    fn y_of(&self, line: usize) -> f32 {
        self.lines[..line]
            .iter()
            .map(|l| match l {
                Line::Header(_) => HEAD_H,
                Line::App(_) => APP_H,
            })
            .sum()
    }

    /// The search field changed: re-filter, keep the pick only if it is
    /// still listed, and scroll back to the top.
    fn set_query(&mut self, text: &str) {
        self.query = text.to_string();
        self.lines = self.chooser.lines(text);
        if !text.trim().is_empty() {
            self.picked = self.first_enabled();
        } else if self.picked.is_some_and(|i| {
            self.picked_line().is_none()
                || self.chooser.choices.get(i).is_some_and(|c| c.off.is_some())
        }) {
            self.picked = None;
        }
        self.rev += 1;
        self.reveal_y = 0.0;
        self.reveal += 1;
    }

    /// Up (-1) or Down (+1): the previous or next listed app, wrapping.
    /// With nothing picked, Down takes the first and Up the last.
    fn step_by(&mut self, delta: i32) {
        let apps = self.enabled_lines();
        if apps.is_empty() {
            return;
        }
        let at = self
            .picked_line()
            .and_then(|l| apps.iter().position(|a| *a == l));
        let next = match at {
            None if delta > 0 => 0,
            None => apps.len() - 1,
            Some(p) => (p as i32 + delta).rem_euclid(apps.len() as i32) as usize,
        };
        let line = apps[next];
        if let Line::App(i) = self.lines[line] {
            self.picked = Some(i);
        }
        self.rev += 1;
        self.reveal_y = self.y_of(line);
        self.reveal += 1;
    }

    /// ←/→ between the two buttons. Leaves other stops alone.
    fn move_button(&mut self, delta: i32) {
        let buttons: Vec<i32> = if self.can_open() {
            vec![OW_CANCEL, OW_OPEN]
        } else {
            vec![OW_CANCEL]
        };
        let Some(at) = buttons.iter().position(|&b| b == self.focus) else {
            return;
        };
        let next = (at as i32 + delta).rem_euclid(buttons.len() as i32) as usize;
        self.focus = buttons[next];
    }

    fn empty_text(&self) -> String {
        if !self.lines.is_empty() {
            String::new()
        } else if self.query.trim().is_empty() {
            "No apps found".into()
        } else {
            format!("No apps match \"{}\"", self.query.trim())
        }
    }

    /// The rows the window shows.
    pub(super) fn rows(&self) -> Vec<AppRow> {
        self.lines
            .iter()
            .map(|l| match *l {
                Line::Header(t) => AppRow {
                    header: true,
                    name: t.into(),
                    ..AppRow::default()
                },
                Line::App(i) => {
                    let c = &self.chooser.choices[i];
                    let image = self.images.get(i).cloned().flatten();
                    AppRow {
                        header: false,
                        name: c.app.name.as_str().into(),
                        generic: c.app.generic.as_str().into(),
                        tag: if c.off.is_some() {
                            c.off.clone().unwrap().into()
                        } else if c.is_default {
                            "Default".into()
                        } else {
                            "".into()
                        },
                        has_icon: image.is_some(),
                        icon: image.unwrap_or_default(),
                        picked: self.picked == Some(i),
                        off: c.off.is_some(),
                    }
                }
            })
            .collect()
    }

    pub(super) fn title(&self) -> String {
        format!("Open \"{}\" with", self.chooser.file_name)
    }
}

fn image_of(icon: &Icon) -> Option<slint::Image> {
    match icon {
        Icon::None => None,
        Icon::Pixels { w, h, rgba } => Some(slint::Image::from_rgba8(
            SharedPixelBuffer::clone_from_slice(rgba, *w, *h),
        )),
        Icon::Svg(bytes) => slint::Image::load_from_svg_data(bytes).ok(),
    }
}

/// Put the dialog's state in the window. The search field keeps what is
/// typed, so its text is set only when the dialog first shows.
pub(super) fn sync(ui: &AppWindow, ow: &OpenWith, kbd: bool) {
    if !ow.opened.replace(true) {
        ui.set_ow_query(ow.query.as_str().into());
    }
    if ow.shown.replace(ow.rev) != ow.rev {
        ui.set_ow_title(ow.title().into());
        ui.set_ow_rows(ModelRc::new(VecModel::from(ow.rows())));
        ui.set_ow_empty(ow.empty_text().into());
        ui.set_ow_always_label(ow.chooser.always_label().into());
        ui.set_ow_reveal_y(ow.reveal_y);
        ui.set_ow_reveal(ow.reveal);
    }
    ui.set_ow_can_open(ow.can_open());
    ui.set_ow_always(ow.always);
    // The ring shows after keyboard use only; -1 draws none. `ow-stop`
    // still names the current stop so Tab can move TextInput focus.
    ui.set_ow_focus(if kbd { ow.focus } else { -1 });
    ui.set_ow_stop(ow.focus);
}

/// Open with… on `path`: read the apps and the file's type on a worker,
/// then show the dialog. Does nothing while another dialog is up.
pub(super) fn begin(ui: &AppWindow, st: &Shared, path: PathBuf) {
    {
        let s = st.borrow();
        if s.open_with.is_some() || s.ctl.dialog.is_some() {
            return;
        }
    }
    let dirs = st.borrow().ctl.env.apps.clone();
    run_device(
        ui,
        st,
        move || Chooser::build(&dirs, &path),
        |ui, st, chooser| {
            {
                let mut s = st.borrow_mut();
                if s.open_with.is_some() {
                    return;
                }
                s.open_with = Some(OpenWith::new(chooser));
            }
            redraw(ui, &st.borrow());
        },
    );
}

fn with_open(st: &Shared, f: impl FnOnce(&mut OpenWith)) -> bool {
    match st.borrow_mut().open_with.as_mut() {
        Some(ow) => {
            f(ow);
            true
        }
        None => false,
    }
}

/// A key in the search field.
pub(super) fn search(ui: &AppWindow, st: &Shared, text: &str) {
    if with_open(st, |ow| ow.set_query(text)) {
        redraw(ui, &st.borrow());
    }
}

/// A click on line `line` (a header does nothing).
pub(super) fn pick(ui: &AppWindow, st: &Shared, line: usize) {
    let hit = with_open(st, |ow| {
        if let Some(Line::App(i)) = ow.lines.get(line).copied() {
            if ow.chooser.choices.get(i).is_some_and(|c| c.off.is_none()) {
                ow.picked = Some(i);
                ow.focus = OW_LIST;
                ow.rev += 1;
            }
        }
    });
    if hit {
        redraw(ui, &st.borrow());
    }
}

/// Up (-1) or Down (+1): the previous or next app, wrapping, and
/// scrolled into view. With nothing picked, Down takes the first and Up
/// the last.
pub(super) fn step(ui: &AppWindow, st: &Shared, delta: i32) {
    if with_open(st, |ow| ow.step_by(delta)) {
        redraw(ui, &st.borrow());
    }
}

pub(super) fn toggle_always(ui: &AppWindow, st: &Shared) {
    if with_open(st, |ow| {
        ow.always = !ow.always;
        ow.focus = OW_ALWAYS;
    }) {
        redraw(ui, &st.borrow());
    }
}

/// Tab (`forward`) or Shift+Tab: the next stop in reading order.
pub(super) fn step_focus(ui: &AppWindow, st: &Shared, forward: bool) {
    {
        let mut s = st.borrow_mut();
        s.ctl.kbd = true;
        if let Some(ow) = s.open_with.as_mut() {
            ow.tab(forward);
        }
    }
    redraw(ui, &st.borrow());
}

/// ←/→, only between [Cancel] and [Open]. Anywhere else this is ignored.
pub(super) fn button_dir(ui: &AppWindow, st: &Shared, delta: i32) {
    {
        let mut s = st.borrow_mut();
        s.ctl.kbd = true;
        let Some(ow) = s.open_with.as_mut() else {
            return;
        };
        ow.move_button(delta);
    }
    redraw(ui, &st.borrow());
}

/// Enter (`enter`) or Space off the search field. Space toggles the
/// checkbox or presses a focused button; Enter presses the focused
/// button, and anywhere else presses [Open] if it can.
pub(super) fn key_activate(ui: &AppWindow, st: &Shared, enter: bool) {
    let focus = {
        let mut s = st.borrow_mut();
        s.ctl.kbd = true;
        s.open_with.as_ref().map_or(OW_SEARCH, |ow| ow.focus)
    };
    match (focus, enter) {
        (OW_ALWAYS, false) => toggle_always(ui, st),
        (OW_CANCEL, _) => cancel(ui, st),
        (OW_OPEN, _) => confirm(ui, st),
        (_, true) => confirm(ui, st),
        _ => redraw(ui, &st.borrow()),
    }
}

/// A click went to a stop: the ring goes, and that stop has the cursor.
pub(super) fn pointer(ui: &AppWindow, st: &Shared, stop: i32) {
    {
        let mut s = st.borrow_mut();
        s.ctl.pointer_used();
        if let Some(ow) = s.open_with.as_mut() {
            ow.focus = stop;
        }
    }
    redraw(ui, &st.borrow());
}

/// Esc, [Cancel] or a click outside: close, and give the keys back.
pub(super) fn cancel(ui: &AppWindow, st: &Shared) {
    if st.borrow_mut().open_with.take().is_some() {
        ui.invoke_focus_keys();
        redraw(ui, &st.borrow());
    }
}

/// A double-click on `line`: pick it and open.
pub(super) fn activate(ui: &AppWindow, st: &Shared, line: usize) {
    pick(ui, st, line);
    confirm(ui, st);
}

/// [Open] or Enter: start the picked app with the file. With nothing
/// picked there is nothing to open. A failed start gives a `danger`
/// toast; with "Always use" ticked and the app started, Robin's own
/// default for the file's type becomes this app.
pub(super) fn confirm(ui: &AppWindow, st: &Shared) {
    let Some((argv, file, app, remember, dirs)) = ({
        let s = st.borrow();
        s.open_with.as_ref().and_then(|ow| {
            if !ow.can_open() {
                return None;
            }
            let i = ow.picked?;
            let c = &ow.chooser.choices[i];
            Some((
                ow.chooser.argv(i),
                ow.chooser.file_name.clone(),
                c.app.name.clone(),
                ow.always
                    .then(|| (ow.chooser.mime.clone(), c.app.id.clone())),
                s.ctl.env.apps.clone(),
            ))
        })
    }) else {
        return;
    };
    st.borrow_mut().open_with = None;
    ui.invoke_focus_keys();
    redraw(ui, &st.borrow());
    let started = argv
        .map_err(|e| e.to_string())
        .and_then(|argv| spawn_argv(argv).map_err(|e| reason(&e)));
    match started {
        Err(why) => show_toast(
            ui,
            st,
            "danger",
            failed_text(&file, &app, &why),
            Vec::new(),
            false,
            "",
        ),
        Ok(()) => {
            if let Some((mime, id)) = remember {
                if let Err(e) = crate::apps::save_default(&dirs, &mime, &id) {
                    show_toast(
                        ui,
                        st,
                        "warning",
                        format!("Couldn't remember {app} as the default: {e}"),
                        Vec::new(),
                        false,
                        "",
                    );
                }
            }
        }
    }
}

/// "Couldn't open IMG_0412.jpg with GIMP: No such file or directory".
pub(super) fn failed_text(file: &str, app: &str, why: &str) -> String {
    format!("Couldn't open {file} with {app}: {why}")
}

/// An I/O error without Rust's " (os error 2)" tail.
pub(super) fn reason(e: &std::io::Error) -> String {
    let t = e.to_string();
    match t.rfind(" (os error ") {
        Some(i) => t[..i].to_string(),
        None => t,
    }
}

/// What the open dialog shows, for renders and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    pub title: String,
    /// Headers as `# RECOMMENDED`, apps by name.
    pub lines: Vec<String>,
    pub picked: Option<String>,
    /// The app tagged "Default".
    pub default: Option<String>,
    pub always: bool,
    pub always_label: String,
    pub empty: String,
}

pub(super) fn probe(s: &State) -> Option<Probe> {
    let ow = s.open_with.as_ref()?;
    let name = |i: usize| ow.chooser.choices[i].app.name.clone();
    Some(Probe {
        title: ow.title(),
        lines: ow
            .lines
            .iter()
            .map(|l| match l {
                Line::Header(h) => format!("# {h}"),
                Line::App(i) => name(*i),
            })
            .collect(),
        picked: ow.picked.map(name),
        default: ow
            .chooser
            .choices
            .iter()
            .find(|c| c.is_default)
            .map(|c| c.app.name.clone()),
        always: ow.always,
        always_label: ow.chooser.always_label(),
        empty: ow.empty_text(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::AppDirs;

    /// A throwaway data folder with a few apps for a JPEG, and a system
    /// default of "Viewer". Removed on drop.
    struct Tree(PathBuf);

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open_with(tag: &str) -> (OpenWith, Tree) {
        let root = std::env::temp_dir().join(format!("robin-ow-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let apps = root.join("share/applications");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::create_dir_all(root.join("share/mime")).unwrap();
        std::fs::write(root.join("share/mime/globs2"), "50:image/jpeg:*.jpg\n").unwrap();
        for (id, name, mime) in [
            ("viewer", "Viewer", "image/jpeg;"),
            ("gimp", "GIMP", "image/jpeg;"),
            ("editor", "Text Editor", "text/plain;"),
            ("zeta", "Zeta", ""),
        ] {
            std::fs::write(
                apps.join(format!("{id}.desktop")),
                format!("[Desktop Entry]\nType=Application\nName={name}\nExec={id} %f\nMimeType={mime}\n"),
            )
            .unwrap();
        }
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::write(
            root.join("config/mimeapps.list"),
            "[Default Applications]\nimage/jpeg=viewer.desktop;\n",
        )
        .unwrap();
        let dirs = AppDirs {
            data_home: Some(root.join("share")),
            config_home: Some(root.join("config")),
            ..AppDirs::default()
        };
        let chooser = Chooser::build(&dirs, &root.join("IMG_0412.jpg"));
        (OpenWith::new(chooser), Tree(root))
    }

    fn name(ow: &OpenWith) -> Option<String> {
        ow.picked.map(|i| ow.chooser.choices[i].app.name.clone())
    }

    #[test]
    fn the_dialog_starts_with_nothing_picked_and_the_default_tagged_first() {
        let (ow, _t) = open_with("start");
        assert_eq!(ow.title(), "Open \"IMG_0412.jpg\" with");
        assert!(
            ow.picked.is_none(),
            "Open stays disabled until a row is picked"
        );
        let rows = ow.rows();
        let shown: Vec<(bool, String, String)> = rows
            .iter()
            .map(|r| (r.header, r.name.to_string(), r.tag.to_string()))
            .collect();
        assert_eq!(
            shown,
            [
                (true, "RECOMMENDED".into(), "".into()),
                (false, "Viewer".into(), "Default".into()),
                (false, "GIMP".into(), "".into()),
                (true, "OTHER APPS".into(), "".into()),
                (false, "Text Editor".into(), "".into()),
                (false, "Zeta".into(), "".into()),
            ]
        );
        assert!(
            rows.iter().all(|r| !r.picked && !r.has_icon),
            "no icons seeded: the glyph"
        );
        assert_eq!(ow.empty_text(), "");
    }

    #[test]
    fn up_and_down_wrap_over_apps_and_skip_headers() {
        let (mut ow, _t) = open_with("step");
        ow.step_by(1);
        assert_eq!(name(&ow).as_deref(), Some("Viewer"), "Down takes the first");
        assert_eq!(ow.reveal_y, HEAD_H, "scrolled to just under its header");
        ow.step_by(1);
        assert_eq!(name(&ow).as_deref(), Some("GIMP"));
        ow.step_by(1);
        assert_eq!(
            name(&ow).as_deref(),
            Some("Text Editor"),
            "over the OTHER APPS header"
        );
        assert_eq!(ow.reveal_y, HEAD_H + 2.0 * APP_H + HEAD_H);
        ow.step_by(1);
        ow.step_by(1);
        assert_eq!(name(&ow).as_deref(), Some("Viewer"), "wraps past the end");
        ow.step_by(-1);
        assert_eq!(
            name(&ow).as_deref(),
            Some("Zeta"),
            "and back past the start"
        );
        let (mut up, _t2) = open_with("step-up");
        up.step_by(-1);
        assert_eq!(name(&up).as_deref(), Some("Zeta"), "Up takes the last");
        assert!(ow.rows().iter().filter(|r| r.picked).count() == 1);
    }

    #[test]
    fn typing_filters_keeps_a_listed_pick_and_drops_a_hidden_one() {
        let (mut ow, _t) = open_with("query");
        ow.step_by(1);
        ow.step_by(1);
        assert_eq!(name(&ow).as_deref(), Some("GIMP"));
        ow.set_query("gim");
        assert_eq!(name(&ow).as_deref(), Some("GIMP"), "still listed");
        assert_eq!(ow.rows().len(), 2, "one header, one app");
        assert_eq!(ow.reveal_y, 0.0, "back at the top");
        ow.set_query("zeta");
        assert_eq!(
            name(&ow).as_deref(),
            Some("Zeta"),
            "a non-empty search highlights the top match"
        );
        ow.set_query("gimpp");
        assert!(ow.rows().is_empty());
        assert!(ow.picked.is_none(), "no match: nothing is picked");
        assert_eq!(ow.empty_text(), "No apps match \"gimpp\"");
        ow.step_by(1);
        assert!(ow.picked.is_none(), "nothing to step to");
        ow.set_query("");
        assert!(
            ow.picked.is_none(),
            "clearing the search keeps nothing picked"
        );
        assert_eq!(ow.rows().len(), 6);
    }

    #[test]
    fn a_failed_start_is_a_danger_toast_with_the_apps_reason() {
        // Spawning a program that isn't there fails with the OS's reason,
        // which the toast shows without Rust's "(os error N)" tail.
        let err = std::process::Command::new("/nonexistent/robin-open-with-test")
            .spawn()
            .unwrap_err();
        assert_eq!(
            failed_text("IMG_0412.jpg", "GIMP", &reason(&err)),
            "Couldn't open IMG_0412.jpg with GIMP: No such file or directory"
        );
        assert_eq!(reason(&std::io::Error::other("plain")), "plain");
    }

    #[test]
    fn typing_highlights_the_top_match_and_enter_opens_it() {
        let (mut ow, _t) = open_with("enter-match");
        assert!(ow.picked.is_none());
        assert!(!ow.can_open(), "Enter does nothing with nothing picked");
        ow.set_query("gim");
        assert_eq!(name(&ow).as_deref(), Some("GIMP"));
        assert!(ow.can_open(), "Enter would open the top match");
        ow.set_query("");
        assert_eq!(
            name(&ow).as_deref(),
            Some("GIMP"),
            "clearing the search keeps a still-listed pick"
        );
    }

    #[test]
    fn tab_walks_the_stops_in_reading_order_and_wraps() {
        let (mut ow, _t) = open_with("tab");
        assert_eq!(ow.focus, OW_SEARCH);
        assert_eq!(
            ow.stops(),
            [OW_SEARCH, OW_LIST, OW_ALWAYS, OW_CANCEL],
            "[Open] is skipped until a row is picked"
        );
        let mut seen = vec![ow.focus];
        for _ in 0..4 {
            ow.tab(true);
            seen.push(ow.focus);
        }
        assert_eq!(
            seen,
            [OW_SEARCH, OW_LIST, OW_ALWAYS, OW_CANCEL, OW_SEARCH],
            "Tab wraps"
        );
        ow.tab(false);
        assert_eq!(ow.focus, OW_CANCEL, "Shift+Tab reverses");
        ow.step_by(1);
        assert!(ow.can_open());
        assert_eq!(
            ow.stops(),
            [OW_SEARCH, OW_LIST, OW_ALWAYS, OW_CANCEL, OW_OPEN]
        );
        ow.focus = OW_CANCEL;
        ow.tab(true);
        assert_eq!(ow.focus, OW_OPEN);
        ow.tab(true);
        assert_eq!(ow.focus, OW_SEARCH, "wraps past [Open]");
        ow.tab(false);
        assert_eq!(ow.focus, OW_OPEN);
    }

    #[test]
    fn space_toggles_the_checkbox_and_arrows_move_only_the_buttons() {
        let (mut ow, _t) = open_with("keys");
        ow.focus = OW_SEARCH;
        ow.move_button(1);
        assert_eq!(ow.focus, OW_SEARCH, "arrows in the field stay put");
        ow.focus = OW_LIST;
        ow.move_button(1);
        assert_eq!(ow.focus, OW_LIST, "arrows on the list stay put");
        ow.focus = OW_ALWAYS;
        ow.move_button(1);
        assert_eq!(ow.focus, OW_ALWAYS, "arrows never jump to a button");
        ow.focus = OW_CANCEL;
        ow.move_button(1);
        assert_eq!(ow.focus, OW_CANCEL, "[Open] is off, so Cancel stays");
        ow.step_by(1);
        ow.focus = OW_CANCEL;
        ow.move_button(1);
        assert_eq!(ow.focus, OW_OPEN);
        ow.move_button(1);
        assert_eq!(ow.focus, OW_CANCEL, "the button row wraps");
        ow.move_button(-1);
        assert_eq!(ow.focus, OW_OPEN);
    }

    #[test]
    fn arrows_skip_a_disabled_app() {
        let (_ow, t) = open_with("skip-off");
        let apps = t.0.join("share/applications");
        std::fs::write(
            apps.join("vim.desktop"),
            "[Desktop Entry]\nType=Application\nName=Vim\nExec=vim %F\nTerminal=true\nMimeType=image/jpeg;\n",
        )
        .unwrap();
        let dirs = AppDirs {
            data_home: Some(t.0.join("share")),
            config_home: Some(t.0.join("config")),
            ..Default::default()
        };
        let mut ow = OpenWith::new(Chooser::build(&dirs, &t.0.join("IMG_0412.jpg")));
        let names: Vec<_> = ow
            .rows()
            .iter()
            .filter(|r| !r.header)
            .map(|r| (r.name.to_string(), r.off))
            .collect();
        assert!(
            names.iter().any(|(n, off)| n == "Vim" && *off),
            "Vim is listed and disabled: {names:?}"
        );
        ow.step_by(1);
        assert_ne!(name(&ow).as_deref(), Some("Vim"));
        let start = name(&ow).unwrap();
        let mut seen = vec![start.clone()];
        loop {
            ow.step_by(1);
            let n = name(&ow).unwrap();
            if n == start {
                break;
            }
            seen.push(n);
        }
        assert!(!seen.iter().any(|n| n == "Vim"), "{seen:?}");
    }

    #[test]
    fn the_always_checkbox_moves_to_its_own_row_when_a_16px_gap_wont_fit() {
        // [Cancel] and [Open] are each at least 88, with 8px between them.
        let buttons = 88.0 + 8.0 + 88.0;
        let label = 223.0;
        // A 480-wide dialog's footer is 440; 480-window is 448 − 40 = 408.
        assert!(
            always_on_own_row(440.0, label, buttons),
            "a 480-wide dialog can't keep 16px to [Cancel]"
        );
        assert!(always_on_own_row(408.0, label, buttons));
        // Wide enough: label + 22 + 16 + 184 = 445.
        assert!(!always_on_own_row(445.0, label, buttons));
        assert!(always_on_own_row(444.0, label, buttons));
        // A short label still shares the row in a 480-wide dialog.
        assert!(!always_on_own_row(440.0, 100.0, buttons));
    }
}
