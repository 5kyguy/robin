//! The context menus and the shortcut overlay (DESIGN §7), as data the
//! window draws. Kept apart from the window so the lists are tested.

use slint::{ModelRc, SharedString, VecModel};

use crate::{KeyRow, KeySection, MenuItem};

fn item(glyph: &str, label: &str, shortcut: &str) -> MenuItem {
    MenuItem {
        glyph: glyph.into(),
        label: label.into(),
        shortcut: shortcut.into(),
        danger: false,
        sub: false,
        sep: false,
        ..MenuItem::default()
    }
}

fn sub(glyph: &str, label: &str, shortcut: &str) -> MenuItem {
    MenuItem {
        sub: true,
        ..item(glyph, label, shortcut)
    }
}

fn danger(glyph: &str, label: &str, shortcut: &str) -> MenuItem {
    MenuItem {
        danger: true,
        ..item(glyph, label, shortcut)
    }
}

fn sep() -> MenuItem {
    MenuItem {
        sep: true,
        ..item("", "", "")
    }
}

/// What a file-menu line does when picked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAct {
    Open,
    OpenWith,
    /// Hand an image to the desktop's wallpaper setter.
    Wallpaper,
    /// Hand an image to the desktop's annotate tool.
    Annotate,
    /// Hand the item to the desktop's share sheet.
    Share,
    Cut,
    Copy,
    Paste,
    Rename,
    /// Move to Trash, or Delete permanently where there is no trash.
    Remove,
    CopyPath,
    Properties,
}

/// What the file menu needs to know about the selection and the folder
/// to grey out what can't be done there, and say why.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileCtx {
    /// Selected items (the right-clicked one is always among them).
    pub count: usize,
    /// The right-clicked item is a folder.
    pub dir: bool,
    /// The right-clicked item is an image: it can be the wallpaper or be
    /// annotated.
    pub image: bool,
    /// Something is cut or copied.
    pub can_paste: bool,
    /// No trash here (a phone, a drive without one, the Trash itself):
    /// the remove line is "Delete permanently".
    pub no_trash: bool,
    /// The open folder is the Trash.
    pub in_trash: bool,
    /// Why nothing can be added here (a phone's top folder, a scripted
    /// no-write folder).
    pub write: Option<String>,
    /// Why what is here can't be deleted (a phone's storages).
    pub remove: Option<String>,
    /// Why what is here can't be renamed.
    pub rename: Option<String>,
    /// Why nothing here can change: a read-only drive, or a folder the
    /// user has no write permission on.
    pub read_only: Option<String>,
}

/// A greyed-out line keeps its place in the menu; this is the reason
/// its tooltip gives.
const ONE_TO_RENAME: &str = "Select one item to rename";
const ONE_TO_OPEN_WITH: &str = "Select one item to open with another app";
const ONE_TO_HAND_OFF: &str = "Select one item to hand it to the desktop";
const FOLDERS_OPEN_HERE: &str = "Folders open in Robin";
const NOTHING_TO_PASTE: &str = "Nothing to paste: cut or copy something first";
const RESTORE_FIRST: &str = "Restore it from the Trash first";

/// The file menu (DESIGN §7), top to bottom: Open · Open with… · the
/// desktop handoffs (Set as wallpaper and Annotate for an image, Share) ·
/// ─ · Cut · Copy · Paste · Rename · ─ · Move to Trash (or Delete
/// permanently) · ─ · Copy path · Properties. Each line comes with what
/// it does; lines the location can't do are greyed with a reason.
pub fn file_menu_for(ctx: &FileCtx, compact: bool) -> Vec<(MenuItem, Option<FileAct>)> {
    let many = ctx.count > 1;
    let blocked = |why: Option<&String>| why.cloned();
    let open_with = if many {
        Some(ONE_TO_OPEN_WITH.to_string())
    } else if ctx.dir {
        Some(FOLDERS_OPEN_HERE.to_string())
    } else {
        None
    };
    let cut = if ctx.in_trash {
        Some(RESTORE_FIRST.to_string())
    } else {
        blocked(ctx.read_only.as_ref().or(ctx.remove.as_ref()))
    };
    let paste = if ctx.in_trash {
        Some("Nothing can be pasted into the Trash".to_string())
    } else if let Some(why) = ctx.read_only.as_ref().or(ctx.write.as_ref()) {
        Some(why.clone())
    } else if !ctx.can_paste {
        Some(NOTHING_TO_PASTE.to_string())
    } else {
        None
    };
    let rename = if many {
        Some(ONE_TO_RENAME.to_string())
    } else if ctx.in_trash {
        Some(RESTORE_FIRST.to_string())
    } else {
        blocked(ctx.rename.as_ref().or(ctx.read_only.as_ref()))
    };
    let remove = blocked(ctx.remove.as_ref().or(ctx.read_only.as_ref()));
    let remove_item = if ctx.no_trash || ctx.in_trash {
        danger("󰀦", "Delete permanently", "Del")
    } else {
        item("󰩺", "Move to Trash", "Del")
    };
    let hand_off = if many {
        Some(ONE_TO_HAND_OFF.to_string())
    } else if ctx.in_trash {
        Some(RESTORE_FIRST.to_string())
    } else {
        None
    };
    let mut lines: Vec<(MenuItem, Option<FileAct>, Option<String>)> = vec![
        (item("󰏌", "Open", "Enter"), Some(FileAct::Open), None),
        (
            item("󰘔", "Open with…", ""),
            Some(FileAct::OpenWith),
            open_with,
        ),
    ];
    if ctx.image {
        lines.push((
            item("󰸉", "Set as wallpaper", ""),
            Some(FileAct::Wallpaper),
            hand_off.clone(),
        ));
        lines.push((
            item("󰏫", "Annotate", ""),
            Some(FileAct::Annotate),
            hand_off.clone(),
        ));
    }
    lines.push((item("󰒃", "Share", ""), Some(FileAct::Share), hand_off));
    lines.extend([
        (sep(), None, None),
        (item("󰆐", "Cut", "Ctrl+X"), Some(FileAct::Cut), cut),
        (item("󰆏", "Copy", "Ctrl+C"), Some(FileAct::Copy), None),
        (item("󰆒", "Paste", "Ctrl+V"), Some(FileAct::Paste), paste),
        (item("󰏫", "Rename", "F2"), Some(FileAct::Rename), rename),
        (sep(), None, None),
        (remove_item, Some(FileAct::Remove), remove),
        (sep(), None, None),
        (item("󰌷", "Copy path", ""), Some(FileAct::CopyPath), None),
        (item("󰋽", "Properties", ""), Some(FileAct::Properties), None),
    ]);
    let line_h = if compact { 24.0 } else { 28.0 };
    let mut top = 0.0;
    lines
        .into_iter()
        .map(|(mut it, act, why)| {
            it.top = top;
            top += if it.sep { 9.0 } else { line_h };
            if let Some(why) = why {
                it.off = true;
                it.tip = why.into();
            }
            (it, act)
        })
        .collect()
}

/// Each line's top inside the menu's padding, for the tooltip and for
/// keeping the focused line in view. Menus that don't come from
/// [`file_menu_for`] get theirs here.
pub fn stack(items: &mut [MenuItem], compact: bool) {
    let line_h = if compact { 24.0 } else { 28.0 };
    let mut top = 0.0;
    for it in items {
        it.top = top;
        top += if it.sep { 9.0 } else { line_h };
    }
}

/// The lines as the focus model reads them: `subs[i]` is line `i`'s
/// submenu, empty for a plain line. Greyed lines and separators take no
/// focus.
pub fn nodes(items: &[MenuItem], subs: &[Vec<MenuItem>]) -> Vec<crate::focus::Node> {
    use crate::focus::Node;
    items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let kids = subs.get(i).map(Vec::as_slice).unwrap_or_default();
            if it.sep {
                Node::sep()
            } else if kids.is_empty() {
                Node::line(it.label.as_str(), !it.off)
            } else {
                let mut node = Node::sub(it.label.as_str(), nodes(kids, &[]));
                node.slot.enabled = !it.off;
                node
            }
        })
        .collect()
}

/// The file menu for one file in a folder that can do everything: the
/// `menu-file` mock frame.
pub fn file_menu() -> Vec<MenuItem> {
    let ctx = FileCtx {
        count: 1,
        can_paste: true,
        ..FileCtx::default()
    };
    file_menu_for(&ctx, false)
        .into_iter()
        .map(|l| l.0)
        .collect()
}

/// What a line of the background menu (empty space in a folder) does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BgAct {
    NewFolder,
    NewEmpty,
    NewMarkdown,
    /// A file in `~/Templates`, by name.
    NewTemplate(std::ffi::OsString),
    SelectAll,
    Paste,
    /// List (`false`) or Grid (`true`).
    View(bool),
    SortKey(crate::model::SortKey),
    SortDir(crate::model::SortDir),
    FoldersFirst,
    ShowHidden,
    OpenTerminal,
    CopyPath,
    Properties,
    About,
}

/// What the background menu needs to know about the open folder to tick
/// the current choices and grey out what can't be done there.
#[derive(Clone, Debug, PartialEq)]
pub struct BgCtx {
    /// Something is cut or copied.
    pub can_paste: bool,
    /// The open folder is the Trash.
    pub in_trash: bool,
    /// Why nothing can be added here (a read-only drive, a folder with no
    /// write permission, a phone's top folder).
    pub write: Option<String>,
    pub grid: bool,
    pub sort: (crate::model::SortKey, crate::model::SortDir),
    pub folders_first: bool,
    pub show_hidden: bool,
    /// `$TERMINAL` or `xdg-terminal-exec` is there to start.
    pub terminal: bool,
    /// The files in `~/Templates`, by name.
    pub templates: Vec<std::ffi::OsString>,
}

impl Default for BgCtx {
    fn default() -> Self {
        BgCtx {
            can_paste: true,
            in_trash: false,
            write: None,
            grid: false,
            sort: (crate::model::SortKey::Name, crate::model::SortDir::Asc),
            folders_first: true,
            show_hidden: false,
            terminal: true,
            templates: Vec::new(),
        }
    }
}

/// One line of a menu with submenus: how it draws, what it does, and the
/// lines of the submenu it opens.
#[derive(Clone, Debug, PartialEq)]
pub struct BgNode {
    pub item: MenuItem,
    pub act: Option<BgAct>,
    pub kids: Vec<BgNode>,
}

impl BgNode {
    fn leaf(item: MenuItem, act: BgAct) -> Self {
        BgNode {
            item,
            act: Some(act),
            kids: Vec::new(),
        }
    }

    fn parent(item: MenuItem, kids: Vec<BgNode>) -> Self {
        BgNode {
            item,
            act: None,
            kids,
        }
    }

    fn rule() -> Self {
        BgNode {
            item: sep(),
            act: None,
            kids: Vec::new(),
        }
    }

    /// Greyed, with the reason as its tooltip.
    fn off(mut self, why: Option<&str>) -> Self {
        if let Some(why) = why {
            self.item.off = true;
            self.item.tip = why.into();
        }
        self
    }
}

pub const NO_TERMINAL: &str = "No terminal found";
const TRASH_NO_ADD: &str = "Can't add items to the Trash";
const TRASH_UNAVAILABLE: &str = "Not available in the Trash";
const NO_TEMPLATES: &str = "No templates in ~/Templates";
/// The check mark in a line's glyph slot: the current choice (nf-md-check,
/// U+F012C).
pub const TICK: &str = "\u{f012c}";

/// The background menu (DESIGN §7), in the item menu's style: New folder ·
/// New file › (Empty file, Markdown file, From template ›) · ─ · Paste · Select
/// all · ─ · View › · Sort by › · Show hidden · ─ · Open terminal here ·
/// Copy path · Properties · ─ · About. The current choices carry a check mark; lines
/// the folder can't do are greyed with a reason. Every level's lines have
/// their `top` set.
pub fn background_menu_for(ctx: &BgCtx, compact: bool) -> Vec<BgNode> {
    let tick = |on: bool| if on { TICK } else { "" };
    let add: Option<&str> = if ctx.in_trash {
        Some(TRASH_NO_ADD)
    } else {
        ctx.write.as_deref()
    };
    let paste = add.or(if ctx.can_paste {
        None
    } else {
        Some(NOTHING_TO_PASTE)
    });
    let templates: Vec<BgNode> = ctx
        .templates
        .iter()
        .map(|name| {
            BgNode::leaf(
                item("󰈙", &name.to_string_lossy(), ""),
                BgAct::NewTemplate(name.clone()),
            )
        })
        .collect();
    let from_template =
        BgNode::parent(sub("󰈙", "From template", ""), templates).off(if ctx.templates.is_empty() {
            Some(NO_TEMPLATES)
        } else {
            None
        });
    let new_file = BgNode::parent(
        sub("󰝒", "New file", ""),
        vec![
            BgNode::leaf(item("󰈔", "Empty file", ""), BgAct::NewEmpty),
            BgNode::leaf(item("󰍔", "Markdown file", ""), BgAct::NewMarkdown),
            from_template,
        ],
    )
    .off(add);
    use crate::model::{SortDir, SortKey};
    let (key, dir) = ctx.sort;
    let sort_key =
        |label: &str, k: SortKey| BgNode::leaf(item(tick(key == k), label, ""), BgAct::SortKey(k));
    let mut nodes = vec![
        BgNode::leaf(item("󰉗", "New folder", "Ctrl+Shift+N"), BgAct::NewFolder).off(add),
        new_file,
        BgNode::rule(),
        BgNode::leaf(item("󰆒", "Paste", "Ctrl+V"), BgAct::Paste).off(paste),
        BgNode::leaf(item("󰒆", "Select all", "Ctrl+A"), BgAct::SelectAll),
        BgNode::rule(),
        BgNode::parent(
            sub("󰕰", "View", ""),
            vec![
                BgNode::leaf(item(tick(!ctx.grid), "List", ""), BgAct::View(false)),
                BgNode::leaf(item(tick(ctx.grid), "Grid", ""), BgAct::View(true)),
            ],
        ),
        BgNode::parent(
            sub("󰒺", "Sort by", ""),
            vec![
                sort_key("Name", SortKey::Name),
                sort_key("Size", SortKey::Size),
                sort_key("Type", SortKey::Type),
                sort_key("Modified", SortKey::Date),
                BgNode::rule(),
                BgNode::leaf(
                    item(tick(dir == SortDir::Asc), "Ascending", ""),
                    BgAct::SortDir(SortDir::Asc),
                ),
                BgNode::leaf(
                    item(tick(dir == SortDir::Desc), "Descending", ""),
                    BgAct::SortDir(SortDir::Desc),
                ),
                BgNode::rule(),
                BgNode::leaf(
                    item(tick(ctx.folders_first), "Folders first", ""),
                    BgAct::FoldersFirst,
                ),
            ],
        ),
        BgNode::leaf(
            item(tick(ctx.show_hidden), "Show hidden", "Ctrl+H"),
            BgAct::ShowHidden,
        ),
        BgNode::rule(),
        BgNode::leaf(item("󰆍", "Open terminal here", ""), BgAct::OpenTerminal).off(
            if ctx.in_trash {
                Some(TRASH_UNAVAILABLE)
            } else if ctx.terminal {
                None
            } else {
                Some(NO_TERMINAL)
            },
        ),
        BgNode::leaf(item("󰌷", "Copy path", ""), BgAct::CopyPath).off(if ctx.in_trash {
            Some(TRASH_UNAVAILABLE)
        } else {
            None
        }),
        BgNode::leaf(item("󰋽", "Properties", ""), BgAct::Properties),
        BgNode::rule(),
        BgNode::leaf(item("󰋼", "About", ""), BgAct::About),
    ];
    stack_nodes(&mut nodes, compact);
    nodes
}

/// Set `top` on every level of `nodes`.
fn stack_nodes(nodes: &mut [BgNode], compact: bool) {
    let line_h = if compact { 24.0 } else { 28.0 };
    let mut top = 0.0;
    for n in nodes.iter_mut() {
        n.item.top = top;
        top += if n.item.sep { 9.0 } else { line_h };
        stack_nodes(&mut n.kids, compact);
    }
}

/// The lines of one level, as the window draws them.
pub fn bg_items(nodes: &[BgNode]) -> Vec<MenuItem> {
    nodes.iter().map(|n| n.item.clone()).collect()
}

/// The lines as the focus model reads them. A greyed submenu line takes no
/// focus and can't be opened.
pub fn bg_focus(nodes: &[BgNode]) -> Vec<crate::focus::Node> {
    use crate::focus::Node;
    nodes
        .iter()
        .map(|n| {
            if n.item.sep {
                Node::sep()
            } else if n.kids.is_empty() {
                Node::line(n.item.label.as_str(), !n.item.off)
            } else {
                let mut node = Node::sub(n.item.label.as_str(), bg_focus(&n.kids));
                node.slot.enabled = !n.item.off;
                node
            }
        })
        .collect()
}

/// The line at `path` (the chosen line at each level, top first).
pub fn bg_find<'a>(nodes: &'a [BgNode], path: &[usize]) -> Option<&'a BgNode> {
    let (first, rest) = path.split_first()?;
    let node = nodes.get(*first)?;
    if rest.is_empty() {
        Some(node)
    } else {
        bg_find(&node.kids, rest)
    }
}

/// The lines of the menu opened along `path` (an empty path is the top
/// menu): what a submenu at that depth shows.
pub fn bg_level<'a>(nodes: &'a [BgNode], path: &[usize]) -> &'a [BgNode] {
    match path.split_first() {
        None => nodes,
        Some((i, rest)) => nodes.get(*i).map_or(&[], |n| bg_level(&n.kids, rest)),
    }
}

/// One overlay column: a header and (keys, what they do) lines.
pub type Section = (&'static str, Vec<(Vec<&'static str>, &'static str)>);

/// The overlay's three columns, NAVIGATE / FILES / VIEW. Opened from the
/// viewer they hold the viewer's keys (DESIGN §5 keyboard map).
pub fn shortcut_sections(viewer: bool) -> Vec<Section> {
    if viewer {
        vec![
            (
                "NAVIGATE",
                vec![
                    (vec!["←", "→"], "previous / next"),
                    (vec!["h", "l"], "previous / next"),
                    (vec!["Home", "End"], "first / last"),
                    (vec!["Space"], "play, or next image"),
                    (vec!["Enter"], "fullscreen"),
                    (vec!["F11"], "fullscreen"),
                    (vec!["Esc", "q"], "back to the browser"),
                ],
            ),
            (
                "FILES",
                vec![
                    (vec!["Del"], "move to trash"),
                    (vec!["Shift", "Del"], "delete permanently"),
                    (vec!["Ctrl", "C"], "copy image"),
                ],
            ),
            (
                "VIEW",
                vec![
                    (vec!["+", "−"], "zoom in / out"),
                    (vec!["0"], "fit"),
                    (vec!["1"], "100%"),
                    (vec!["r", "R"], "rotate cw / ccw"),
                    (vec!["f"], "filmstrip"),
                    (vec!["i"], "info"),
                    (vec!["s"], "slideshow"),
                    (vec![",", "."], "frame step"),
                    (vec!["j", "k"], "seek ∓5s"),
                    (vec!["m"], "mute"),
                    (vec!["?"], "this list"),
                ],
            ),
        ]
    } else {
        vec![
            (
                "NAVIGATE",
                vec![
                    (vec!["↑", "↓"], "move"),
                    (vec!["Home", "End"], "first / last"),
                    (vec!["Enter"], "open"),
                    (vec!["Backspace"], "parent folder"),
                    (vec!["Ctrl", "L"], "edit path"),
                    (vec!["Ctrl", "F"], "search"),
                    (vec!["Alt", "←", "→"], "back / forward"),
                    (vec!["M4", "M5"], "mouse back / forward"),
                    (vec!["/"], "search"),
                    (vec!["Ctrl", "B"], "collapse sidebar"),
                    (vec!["Esc"], "cancel"),
                ],
            ),
            (
                "FILES",
                vec![
                    (vec!["Ctrl", "X"], "cut"),
                    (vec!["Ctrl", "C"], "copy"),
                    (vec!["Ctrl", "V"], "paste"),
                    (vec!["F2"], "rename"),
                    (vec!["Ctrl", "Shift", "N"], "new folder"),
                    (vec!["Ctrl", "Alt", "N"], "new file"),
                    (vec!["Del"], "move to trash"),
                    (vec!["Shift", "Del"], "delete permanently"),
                ],
            ),
            (
                "VIEW",
                vec![
                    (vec!["Ctrl", "1"], "list"),
                    (vec!["Ctrl", "2"], "grid"),
                    (vec!["Ctrl", "="], "larger tiles"),
                    (vec!["Ctrl", "-"], "smaller tiles"),
                    (vec!["Ctrl", "H"], "hidden files"),
                    (vec!["Ctrl", "I"], "statistics"),
                    (vec!["?"], "this list"),
                ],
            ),
        ]
    }
}

/// The lines whose keys or description contain `filter` (any case); a
/// column left empty keeps its header so the layout doesn't jump.
pub fn filter_sections(sections: Vec<Section>, filter: &str) -> Vec<Section> {
    let needle = filter.trim().to_lowercase();
    if needle.is_empty() {
        return sections;
    }
    sections
        .into_iter()
        .map(|(title, rows)| {
            let rows = rows
                .into_iter()
                .filter(|(keys, label)| {
                    label.to_lowercase().contains(&needle)
                        || keys.iter().any(|k| k.to_lowercase() == needle)
                })
                .collect();
            (title, rows)
        })
        .collect()
}

/// The overlay's columns as the window's model.
pub fn key_sections(viewer: bool, filter: &str) -> Vec<KeySection> {
    filter_sections(shortcut_sections(viewer), filter)
        .into_iter()
        .map(|(title, rows)| KeySection {
            title: title.into(),
            rows: ModelRc::new(VecModel::from(
                rows.into_iter()
                    .map(|(keys, label)| KeyRow {
                        keys: ModelRc::new(VecModel::from(
                            keys.into_iter().map(SharedString::from).collect::<Vec<_>>(),
                        )),
                        label: label.into(),
                    })
                    .collect::<Vec<_>>(),
            )),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(items: &[MenuItem]) -> Vec<String> {
        items
            .iter()
            .map(|i| {
                if i.sep {
                    "─".to_string()
                } else {
                    format!("{}{}", i.label, if i.sub { " ›" } else { "" })
                }
            })
            .collect()
    }

    #[test]
    fn the_file_menu_follows_the_spec() {
        let menu = file_menu();
        assert_eq!(
            labels(&menu).join(" · "),
            "Open · Open with… · Share · ─ · Cut · Copy · Paste · Rename · ─ · \
             Move to Trash · ─ · Copy path · Properties"
        );
        assert!(menu.iter().all(|i| !i.off), "a plain file can do it all");
        let rename = menu.iter().find(|i| i.label == "Rename").unwrap();
        assert_eq!(rename.shortcut, "F2");
        // Lines are 28 tall, separators 9: Rename sits under three lines,
        // a separator and three more.
        assert_eq!(rename.top, 28.0 * 6.0 + 9.0);
    }

    #[test]
    fn an_image_adds_the_wallpaper_and_annotate_handoffs() {
        let menu = ctx(|c| c.image = true);
        let labels: Vec<_> = menu.iter().map(|l| l.0.label.to_string()).collect();
        assert_eq!(
            labels[..5],
            [
                "Open",
                "Open with…",
                "Set as wallpaper",
                "Annotate",
                "Share"
            ]
        );
        let many = ctx(|c| {
            c.image = true;
            c.count = 2;
        });
        for act in [FileAct::Wallpaper, FileAct::Annotate, FileAct::Share] {
            let l = line(&many, act);
            assert!(l.off);
            assert_eq!(l.tip, ONE_TO_HAND_OFF);
        }
    }

    fn ctx(f: impl FnOnce(&mut FileCtx)) -> Vec<(MenuItem, Option<FileAct>)> {
        let mut c = FileCtx {
            count: 1,
            can_paste: true,
            ..FileCtx::default()
        };
        f(&mut c);
        file_menu_for(&c, false)
    }

    fn line(menu: &[(MenuItem, Option<FileAct>)], act: FileAct) -> MenuItem {
        menu.iter().find(|l| l.1 == Some(act)).unwrap().0.clone()
    }

    #[test]
    fn without_a_trash_the_remove_line_deletes_permanently_in_danger() {
        let menu = ctx(|c| c.no_trash = true);
        let remove = line(&menu, FileAct::Remove);
        assert_eq!(remove.label, "Delete permanently");
        assert!(remove.danger && !remove.off);
        assert_eq!(menu.iter().filter(|l| l.0.danger).count(), 1);
    }

    #[test]
    fn a_phone_folder_that_refuses_renames_greys_rename_with_its_reason() {
        let why = "Pixel 8 doesn't allow renaming in Android/data";
        let menu = ctx(|c| {
            c.no_trash = true;
            c.rename = Some(why.into());
        });
        let rename = line(&menu, FileAct::Rename);
        assert!(rename.off);
        assert_eq!(rename.tip, why);
        assert!(!line(&menu, FileAct::Cut).off && !line(&menu, FileAct::Remove).off);
    }

    #[test]
    fn a_read_only_drive_greys_every_change_but_not_copy() {
        let menu = ctx(|c| c.read_only = Some("SANDISK is read-only".into()));
        for act in [
            FileAct::Cut,
            FileAct::Paste,
            FileAct::Rename,
            FileAct::Remove,
        ] {
            let l = line(&menu, act);
            assert!(l.off, "{act:?}");
            assert_eq!(l.tip, "SANDISK is read-only");
        }
        for act in [
            FileAct::Open,
            FileAct::OpenWith,
            FileAct::Copy,
            FileAct::CopyPath,
            FileAct::Properties,
        ] {
            assert!(!line(&menu, act).off, "{act:?}");
        }
    }

    #[test]
    fn several_items_grey_rename_open_with_and_share_only() {
        let menu = ctx(|c| c.count = 3);
        assert_eq!(line(&menu, FileAct::Rename).tip, ONE_TO_RENAME);
        assert_eq!(line(&menu, FileAct::OpenWith).tip, ONE_TO_OPEN_WITH);
        assert_eq!(line(&menu, FileAct::Share).tip, ONE_TO_HAND_OFF);
        let off: Vec<_> = menu.iter().filter(|l| l.0.off).map(|l| l.1).collect();
        assert_eq!(
            off,
            [
                Some(FileAct::OpenWith),
                Some(FileAct::Share),
                Some(FileAct::Rename)
            ]
        );
    }

    #[test]
    fn paste_needs_something_cut_or_copied_and_folders_have_no_open_with() {
        let menu = ctx(|c| {
            c.can_paste = false;
            c.dir = true;
        });
        assert_eq!(line(&menu, FileAct::Paste).tip, NOTHING_TO_PASTE);
        assert_eq!(line(&menu, FileAct::OpenWith).tip, FOLDERS_OPEN_HERE);
        let top = ctx(|c| c.write = Some("Files can only go inside a storage on Pixel 8".into()));
        assert!(line(&top, FileAct::Paste).off);
    }

    #[test]
    fn the_trash_offers_delete_permanently_and_no_rename() {
        let menu = ctx(|c| c.in_trash = true);
        assert_eq!(line(&menu, FileAct::Remove).label, "Delete permanently");
        assert_eq!(line(&menu, FileAct::Rename).tip, RESTORE_FIRST);
        assert!(line(&menu, FileAct::Paste).off && line(&menu, FileAct::Cut).off);
    }

    fn bg(ctx: &BgCtx) -> Vec<BgNode> {
        background_menu_for(ctx, false)
    }

    fn names(nodes: &[BgNode]) -> Vec<String> {
        labels(&bg_items(nodes))
    }

    fn at<'a>(nodes: &'a [BgNode], label: &str) -> &'a BgNode {
        nodes
            .iter()
            .find(|n| n.item.label == label)
            .unwrap_or_else(|| panic!("no line {label}"))
    }

    #[test]
    fn the_background_menu_follows_the_spec() {
        let m = bg(&BgCtx {
            templates: vec!["Letter.odt".into()],
            ..BgCtx::default()
        });
        assert_eq!(
            names(&m).join(" · "),
            "New folder · New file › · ─ · Paste · Select all · ─ · View › · Sort by › · \
             Show hidden · ─ · Open terminal here · Copy path · Properties · ─ · About"
        );
        assert_eq!(at(&m, "New folder").item.shortcut, "Ctrl+Shift+N");
        assert_eq!(at(&m, "Paste").item.shortcut, "Ctrl+V");
        assert_eq!(at(&m, "Select all").item.shortcut, "Ctrl+A");
        assert_eq!(at(&m, "Show hidden").item.shortcut, "Ctrl+H");
        let new_file = at(&m, "New file");
        assert_eq!(
            names(&new_file.kids).join(" · "),
            "Empty file · Markdown file · From template ›"
        );
        assert_eq!(
            names(&at(&new_file.kids, "From template").kids),
            ["Letter.odt"]
        );
        assert_eq!(names(&at(&m, "View").kids), ["List", "Grid"]);
        assert_eq!(
            names(&at(&m, "Sort by").kids).join(" · "),
            "Name · Size · Type · Modified · ─ · Ascending · Descending · ─ · Folders first"
        );
    }

    #[test]
    fn the_current_choices_carry_the_check_glyph_in_the_glyph_slot() {
        use crate::model::{SortDir, SortKey};
        assert_eq!(TICK, "\u{f012c}");
        let ticked = |nodes: &[BgNode]| -> Vec<String> {
            nodes
                .iter()
                .filter(|n| n.item.glyph == TICK)
                .map(|n| n.item.label.to_string())
                .collect()
        };
        let m = bg(&BgCtx::default());
        assert_eq!(ticked(&at(&m, "View").kids), ["List"]);
        assert_eq!(
            ticked(&at(&m, "Sort by").kids),
            ["Name", "Ascending", "Folders first"]
        );
        assert!(ticked(&m).is_empty(), "Show hidden is off");
        let m = bg(&BgCtx {
            grid: true,
            sort: (SortKey::Date, SortDir::Desc),
            folders_first: false,
            show_hidden: true,
            ..BgCtx::default()
        });
        assert_eq!(ticked(&at(&m, "View").kids), ["Grid"]);
        assert_eq!(ticked(&at(&m, "Sort by").kids), ["Modified", "Descending"]);
        assert_eq!(ticked(&m), ["Show hidden"]);
    }

    #[test]
    fn paste_is_greyed_with_nothing_to_paste_and_its_reason_is_the_item_menus() {
        let m = bg(&BgCtx {
            can_paste: false,
            ..BgCtx::default()
        });
        let paste = at(&m, "Paste");
        assert!(paste.item.off);
        assert_eq!(paste.item.tip, NOTHING_TO_PASTE);
        let m = bg(&BgCtx::default());
        assert!(!at(&m, "Paste").item.off);
    }

    #[test]
    fn a_read_only_folder_greys_new_and_paste_with_its_reason() {
        let m = bg(&BgCtx {
            write: Some("SANDISK is read-only".into()),
            ..BgCtx::default()
        });
        for label in ["New folder", "New file", "Paste"] {
            let n = at(&m, label);
            assert!(n.item.off, "{label}");
            assert_eq!(n.item.tip, "SANDISK is read-only");
        }
        assert!(!at(&m, "Select all").item.off);
        assert!(!at(&m, "Properties").item.off);
        // The greyed submenu line can't take focus or open.
        let nodes = bg_focus(&m);
        assert!(!nodes[1].slot.enabled);
    }

    #[test]
    fn in_the_trash_new_and_paste_say_nothing_can_be_added() {
        let m = bg(&BgCtx {
            in_trash: true,
            write: Some("ignored".into()),
            ..BgCtx::default()
        });
        for label in ["New folder", "New file", "Paste"] {
            assert_eq!(at(&m, label).item.tip, "Can't add items to the Trash");
        }
    }

    #[test]
    fn in_the_trash_open_terminal_and_copy_path_are_not_available() {
        let m = bg(&BgCtx {
            in_trash: true,
            terminal: true,
            ..BgCtx::default()
        });
        for label in ["Open terminal here", "Copy path"] {
            let n = at(&m, label);
            assert!(n.item.off, "{label}");
            assert_eq!(n.item.tip, "Not available in the Trash");
        }
        assert_eq!(
            at(&m, "New folder").item.tip,
            "Can't add items to the Trash",
            "New still uses the add-items reason"
        );
        assert!(!at(&m, "Properties").item.off);
        assert!(!at(&m, "Select all").item.off);
    }

    #[test]
    fn no_terminal_greys_open_terminal_and_no_templates_greys_the_template_line() {
        let m = bg(&BgCtx {
            terminal: false,
            ..BgCtx::default()
        });
        let t = at(&m, "Open terminal here");
        assert!(t.item.off);
        assert_eq!(t.item.tip, "No terminal found");
        let new_file = at(&m, "New file");
        let from = at(&new_file.kids, "From template");
        assert!(from.item.off);
        assert_eq!(from.item.tip, "No templates in ~/Templates");
        assert!(!new_file.item.off);
    }

    #[test]
    fn every_level_is_stacked_for_the_tooltip_and_scrolling() {
        let m = bg(&BgCtx::default());
        let tops: Vec<f32> = m.iter().map(|n| n.item.top).collect();
        // 28 per line, 9 per separator.
        assert_eq!(&tops[..4], &[0.0, 28.0, 56.0, 65.0]);
        let sort = &at(&m, "Sort by").kids;
        assert_eq!(sort[4].item.top, 4.0 * 28.0);
        assert_eq!(sort[5].item.top, 4.0 * 28.0 + 9.0);
    }

    #[test]
    fn the_overlay_has_three_columns_and_the_viewer_its_own_keys() {
        let browser = shortcut_sections(false);
        let viewer = shortcut_sections(true);
        let titles = |s: &[Section]| s.iter().map(|c| c.0).collect::<Vec<_>>();
        assert_eq!(titles(&browser), ["NAVIGATE", "FILES", "VIEW"]);
        assert_eq!(titles(&viewer), ["NAVIGATE", "FILES", "VIEW"]);
        assert_ne!(browser, viewer, "the viewer frame is not the browser's");
        let has = |s: &[Section], label| s.iter().any(|c| c.1.iter().any(|r| r.1 == label));
        assert!(has(&viewer, "slideshow") && !has(&browser, "slideshow"));
        assert!(has(&browser, "new folder") && !has(&viewer, "new folder"));
    }

    #[test]
    fn the_filter_keeps_matching_lines_and_every_header() {
        let found = filter_sections(shortcut_sections(false), "TRASH");
        assert_eq!(found.len(), 3);
        let lines: Vec<&str> = found.iter().flat_map(|c| c.1.iter().map(|r| r.1)).collect();
        assert_eq!(lines, ["move to trash"]);
        let by_key = filter_sections(shortcut_sections(false), "f2");
        assert_eq!(by_key[1].1.len(), 1);
        assert_eq!(filter_sections(shortcut_sections(true), " ").len(), 3);
        assert_eq!(key_sections(false, "")[0].title, "NAVIGATE");
    }
}
