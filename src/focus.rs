//! The one focus model every menu and dialog uses (DESIGN §0 `focus_ring`,
//! §4 dialogs, §7 menus).
//!
//! Nothing here knows about Slint or about a particular menu. A menu hands
//! over its lines as a tree of [`Node`]s and gets back what a key did
//! ([`Step`]); a dialog hands over its Tab order and gets the next stop
//! ([`tab_step`]). Keeping the rules in one place is what makes arrows,
//! type-ahead, wrapping and Esc behave the same in the item menu, the
//! DEVICES menu, the background menu that is built on this one, and every
//! dialog.

use std::ffi::OsString;
use std::time::{Duration, Instant};

use crate::app::keys;

/// Type-ahead forgets what was typed after this long without a key.
pub const TYPE_AHEAD: Duration = Duration::from_millis(700);

/// One line of a menu as the focus model sees it: what a typed letter
/// matches, and whether focus can rest there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub label: String,
    /// A greyed-out line is skipped: it can't take focus.
    pub enabled: bool,
    /// A separator is skipped too.
    pub sep: bool,
}

/// A line and, for a submenu, its own lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub slot: Slot,
    pub kids: Vec<Node>,
}

impl Node {
    pub fn line(label: &str, enabled: bool) -> Self {
        Node {
            slot: Slot {
                label: label.to_string(),
                enabled,
                sep: false,
            },
            kids: Vec::new(),
        }
    }

    pub fn sub(label: &str, kids: Vec<Node>) -> Self {
        Node {
            kids,
            ..Node::line(label, true)
        }
    }

    pub fn sep() -> Self {
        Node {
            slot: Slot {
                label: String::new(),
                enabled: false,
                sep: true,
            },
            kids: Vec::new(),
        }
    }

    fn focusable(&self) -> bool {
        self.slot.enabled && !self.slot.sep
    }
}

/// A key as a menu reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKey {
    Up,
    Down,
    Home,
    End,
    Left,
    Right,
    Enter,
    Space,
    Esc,
    /// Inert in a menu, but handled, so it can't move focus behind it.
    Tab,
    Char(char),
}

impl MenuKey {
    /// The key for what the window delivered, or `None` for a key a menu
    /// has no use for (modified letters, function keys).
    pub fn parse(text: &str, ctrl: bool, alt: bool) -> Option<MenuKey> {
        if ctrl || alt {
            return None;
        }
        Some(match text {
            keys::UP => MenuKey::Up,
            keys::DOWN => MenuKey::Down,
            keys::HOME => MenuKey::Home,
            keys::END => MenuKey::End,
            keys::LEFT => MenuKey::Left,
            keys::RIGHT => MenuKey::Right,
            keys::RETURN => MenuKey::Enter,
            " " => MenuKey::Space,
            keys::ESCAPE => MenuKey::Esc,
            keys::TAB | keys::BACKTAB => MenuKey::Tab,
            _ => {
                let mut chars = text.chars();
                let c = chars.next()?;
                if chars.next().is_some()
                    || c.is_control()
                    || ('\u{f700}'..='\u{f8ff}').contains(&c)
                {
                    return None;
                }
                MenuKey::Char(c)
            }
        })
    }
}

/// What a key or a pointer did to the open menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing moved (the key was handled all the same).
    Idle,
    /// Focus moved, or a submenu opened or closed: redraw the highlight.
    Moved,
    /// A line was activated: the line chosen at each level, top first.
    Pick(Vec<usize>),
    /// The top-level menu closed.
    Close,
}

/// Where focus sat before a menu opened, so it can go back there when the
/// menu closes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opener {
    /// A row in the file list, by name.
    Row(OsString),
    /// A sidebar row.
    Sidebar(usize),
    /// The window itself: nothing more specific had focus.
    Window,
}

/// Focus inside one open menu and its submenus. `levels[0]` is the top
/// menu's focused line, `levels[1]` the one in the submenu opened from it,
/// and so on; `None` is an open level with nothing focused yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuNav {
    levels: Vec<Option<usize>>,
    typed: String,
    typed_at: Option<Instant>,
    /// Focus came from the pointer, so it leaves with the pointer.
    by_pointer: bool,
}

impl MenuNav {
    /// A menu opened from the keyboard (the Menu key, Shift+F10): its first
    /// enabled line is focused.
    pub fn opened_by_key(root: &[Node]) -> Self {
        MenuNav {
            levels: vec![first(root)],
            ..MenuNav::default()
        }
    }

    /// A menu opened by the pointer: nothing is focused until the first
    /// arrow key or the pointer moves over a line.
    pub fn opened_by_pointer() -> Self {
        MenuNav {
            levels: vec![None],
            by_pointer: true,
            ..MenuNav::default()
        }
    }

    /// How many menus are open: 1 for a menu alone, 2 with a submenu.
    pub fn depth(&self) -> usize {
        self.levels.len().max(1)
    }

    /// The focused line at `level`, if any.
    pub fn at(&self, level: usize) -> Option<usize> {
        self.levels.get(level).copied().flatten()
    }

    /// The line a submenu is open from, if one is open.
    pub fn open_sub(&self) -> Option<usize> {
        if self.levels.len() > 1 {
            self.levels[0]
        } else {
            None
        }
    }

    /// The lines of the menu at `level`, following the open path.
    fn lines<'a>(&self, root: &'a [Node], level: usize) -> &'a [Node] {
        let mut lines = root;
        for line in self.levels.iter().take(level) {
            match line.and_then(|i| lines.get(i)) {
                Some(node) => lines = &node.kids,
                None => return &[],
            }
        }
        lines
    }

    fn top(&self) -> usize {
        self.levels.len().saturating_sub(1)
    }

    /// A key while the menu is open.
    pub fn key(&mut self, key: MenuKey, root: &[Node], now: Instant) -> Step {
        let typing = self
            .typed_at
            .is_some_and(|t| now.duration_since(t) <= TYPE_AHEAD)
            && !self.typed.is_empty();
        // Space is part of a word while one is being typed, and activates
        // otherwise.
        let key = if key == MenuKey::Space && typing {
            MenuKey::Char(' ')
        } else {
            key
        };
        if !matches!(key, MenuKey::Char(_)) {
            self.typed.clear();
            self.typed_at = None;
        }
        self.by_pointer = false;
        if self.levels.is_empty() {
            self.levels.push(None);
        }
        let level = self.top();
        let lines = self.lines(root, level);
        let cur = self.levels[level];
        match key {
            MenuKey::Down => self.move_to(level, next_from(lines, cur)),
            MenuKey::Up => self.move_to(level, prev_from(lines, cur)),
            MenuKey::Home => self.move_to(level, first(lines)),
            MenuKey::End => self.move_to(level, last(lines)),
            MenuKey::Right => self.open_focused(root),
            MenuKey::Left => {
                if self.levels.len() > 1 {
                    self.levels.pop();
                    Step::Moved
                } else {
                    Step::Idle
                }
            }
            MenuKey::Enter | MenuKey::Space => {
                let Some(i) = cur else {
                    return Step::Idle;
                };
                match lines.get(i) {
                    Some(node) if node.focusable() && !node.kids.is_empty() => {
                        self.open_focused(root)
                    }
                    Some(node) if node.focusable() => Step::Pick(self.path()),
                    _ => Step::Idle,
                }
            }
            MenuKey::Esc => {
                if self.levels.len() > 1 {
                    self.levels.pop();
                    Step::Moved
                } else {
                    Step::Close
                }
            }
            MenuKey::Tab => Step::Idle,
            MenuKey::Char(c) => self.type_ahead(c, lines, level, now),
        }
    }

    fn move_to(&mut self, level: usize, to: Option<usize>) -> Step {
        match to {
            Some(i) if self.levels[level] != Some(i) => {
                self.levels[level] = Some(i);
                Step::Moved
            }
            _ => Step::Idle,
        }
    }

    /// `→`, or Enter on a submenu line: open it on its first enabled line.
    fn open_focused(&mut self, root: &[Node]) -> Step {
        let level = self.top();
        let lines = self.lines(root, level);
        let Some(node) = self.levels[level].and_then(|i| lines.get(i)) else {
            return Step::Idle;
        };
        if !node.focusable() || node.kids.is_empty() {
            return Step::Idle;
        }
        self.levels.push(first(&node.kids));
        Step::Moved
    }

    /// The chosen line at each open level, top first.
    fn path(&self) -> Vec<usize> {
        self.levels.iter().flatten().copied().collect()
    }

    fn type_ahead(&mut self, c: char, lines: &[Node], level: usize, now: Instant) -> Step {
        if self
            .typed_at
            .is_none_or(|t| now.duration_since(t) > TYPE_AHEAD)
        {
            self.typed.clear();
        }
        self.typed_at = Some(now);
        self.typed.extend(c.to_lowercase());
        let head = self.typed.chars().next().unwrap_or(' ');
        // The same letter again steps through the lines it starts; a
        // longer word narrows to the first line that starts with it.
        let cycling = self.typed.chars().all(|t| t == head);
        let (needle, from) = if cycling {
            (head.to_string(), self.levels[level].map_or(0, |i| i + 1))
        } else {
            (self.typed.clone(), self.levels[level].unwrap_or(0))
        };
        let n = lines.len();
        let found = (0..n).map(|k| (from + k) % n.max(1)).find(|&i| {
            lines[i].focusable() && lines[i].slot.label.to_lowercase().starts_with(&needle)
        });
        match found {
            Some(i) => {
                let moved = self.levels[level] != Some(i);
                self.levels[level] = Some(i);
                if moved {
                    Step::Moved
                } else {
                    Step::Idle
                }
            }
            None => Step::Idle,
        }
    }

    /// The pointer is over line `line` of the menu at `level`. Focus and
    /// hover share one highlight, so this is the same as arrowing there.
    pub fn hover(&mut self, level: usize, line: usize, root: &[Node]) -> Step {
        if level >= self.levels.len() {
            return Step::Idle;
        }
        let focusable = self
            .lines(root, level)
            .get(line)
            .is_some_and(Node::focusable);
        if !focusable || self.levels[level] == Some(line) {
            return Step::Idle;
        }
        // Moving off the line a submenu is open from closes it.
        self.levels.truncate(level + 1);
        self.levels[level] = Some(line);
        self.by_pointer = true;
        self.typed.clear();
        Step::Moved
    }

    /// The pointer left line `line` of the menu at `level`. Focus the
    /// pointer gave leaves with it, unless the pointer only crossed into
    /// the submenu that line opened. Focus from the keyboard stays.
    pub fn leave(&mut self, level: usize, line: usize) -> Step {
        if self.by_pointer
            && self.levels.len() == level + 1
            && self.levels.get(level) == Some(&Some(line))
        {
            self.levels[level] = None;
            return Step::Moved;
        }
        Step::Idle
    }

    /// A click on line `line` of the menu at `level`: a plain line is
    /// picked, a submenu line opens.
    pub fn click(&mut self, level: usize, line: usize, root: &[Node]) -> Step {
        if level >= self.levels.len() {
            return Step::Idle;
        }
        let lines = self.lines(root, level);
        let Some(node) = lines.get(line).filter(|n| n.focusable()) else {
            return Step::Idle;
        };
        let has_kids = !node.kids.is_empty();
        self.levels.truncate(level + 1);
        self.levels[level] = Some(line);
        if has_kids {
            self.levels.push(None);
            return Step::Moved;
        }
        Step::Pick(self.path())
    }
}

fn first(lines: &[Node]) -> Option<usize> {
    lines.iter().position(Node::focusable)
}

fn last(lines: &[Node]) -> Option<usize> {
    lines.iter().rposition(Node::focusable)
}

/// The next focusable line after `cur`, wrapping; the first when nothing
/// is focused.
fn next_from(lines: &[Node], cur: Option<usize>) -> Option<usize> {
    let Some(cur) = cur else {
        return first(lines);
    };
    let n = lines.len();
    (1..=n)
        .map(|k| (cur + k) % n)
        .find(|&i| lines[i].focusable())
}

/// The previous focusable line before `cur`, wrapping; the last when
/// nothing is focused.
fn prev_from(lines: &[Node], cur: Option<usize>) -> Option<usize> {
    let Some(cur) = cur else {
        return last(lines);
    };
    let n = lines.len();
    (1..=n)
        .map(|k| (cur + n - k % n) % n)
        .find(|&i| lines[i].focusable())
}

/// Tab (`forward`) or Shift+Tab through a dialog's stops, in reading
/// order, wrapping at both ends. A stop not in `order` (or an empty
/// `order`) starts from its first or last.
pub fn tab_step(order: &[i32], current: i32, forward: bool) -> i32 {
    let Some(at) = order.iter().position(|&s| s == current) else {
        return order
            .first()
            .zip(order.last())
            .map_or(current, |(f, l)| if forward { *f } else { *l });
    };
    let n = order.len();
    order[if forward {
        (at + 1) % n
    } else {
        (at + n - 1) % n
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Open · Open with… · ─ · Cut · Copy · Paste (off) · Rename · ─ · Delete
    fn file() -> Vec<Node> {
        vec![
            Node::line("Open", true),
            Node::line("Open with…", true),
            Node::sep(),
            Node::line("Cut", true),
            Node::line("Copy", true),
            Node::line("Paste", false),
            Node::line("Rename", true),
            Node::sep(),
            Node::line("Move to Trash", true),
        ]
    }

    /// New file › (Empty file, Text) · Sort by › (Name, Size) · Paste
    fn background() -> Vec<Node> {
        vec![
            Node::sub(
                "New file",
                vec![Node::line("Empty file", true), Node::line("Text", true)],
            ),
            Node::sub(
                "Sort by",
                vec![
                    Node::line("Name", true),
                    Node::sep(),
                    Node::line("Size", false),
                    Node::line("Modified", true),
                ],
            ),
            Node::line("Paste", true),
        ]
    }

    fn t0() -> Instant {
        Instant::now()
    }

    fn press(nav: &mut MenuNav, key: MenuKey, root: &[Node]) -> Step {
        nav.key(key, root, t0())
    }

    #[test]
    fn a_pointer_menu_has_no_focus_until_the_first_arrow() {
        let root = file();
        let mut nav = MenuNav::opened_by_pointer();
        assert_eq!(nav.at(0), None);
        assert_eq!(press(&mut nav, MenuKey::Down, &root), Step::Moved);
        assert_eq!(nav.at(0), Some(0));
        let mut up = MenuNav::opened_by_pointer();
        press(&mut up, MenuKey::Up, &root);
        assert_eq!(up.at(0), Some(8), "Up from nothing is the last line");
    }

    #[test]
    fn a_keyboard_menu_starts_on_its_first_enabled_line() {
        let mut root = file();
        root[0] = Node::line("Open", false);
        assert_eq!(MenuNav::opened_by_key(&root).at(0), Some(1));
    }

    #[test]
    fn arrows_wrap_and_skip_separators_and_disabled_lines() {
        let root = file();
        let mut nav = MenuNav::opened_by_key(&root);
        let mut seen = vec![nav.at(0).unwrap()];
        for _ in 0..7 {
            press(&mut nav, MenuKey::Down, &root);
            seen.push(nav.at(0).unwrap());
        }
        // 2 and 7 are separators, 5 is greyed out; the end wraps to 0.
        assert_eq!(seen, [0, 1, 3, 4, 6, 8, 0, 1]);
        // From 1: up to 0, then the wrap to the last line, then back
        // over the separator at 7 and the greyed 5.
        for want in [0, 8, 6, 4, 3, 1, 0] {
            press(&mut nav, MenuKey::Up, &root);
            assert_eq!(nav.at(0), Some(want), "Up lands on {want}");
        }
    }

    #[test]
    fn home_and_end_go_to_the_first_and_last_enabled_lines() {
        let root = file();
        let mut nav = MenuNav::opened_by_key(&root);
        press(&mut nav, MenuKey::End, &root);
        assert_eq!(nav.at(0), Some(8));
        press(&mut nav, MenuKey::Home, &root);
        assert_eq!(nav.at(0), Some(0));
        assert_eq!(press(&mut nav, MenuKey::Home, &root), Step::Idle);
    }

    #[test]
    fn enter_and_space_activate_the_focused_line_only() {
        let root = file();
        let mut nav = MenuNav::opened_by_key(&root);
        press(&mut nav, MenuKey::End, &root);
        assert_eq!(press(&mut nav, MenuKey::Enter, &root), Step::Pick(vec![8]));
        assert_eq!(press(&mut nav, MenuKey::Space, &root), Step::Pick(vec![8]));
        let mut none = MenuNav::opened_by_pointer();
        assert_eq!(press(&mut none, MenuKey::Enter, &root), Step::Idle);
    }

    #[test]
    fn right_opens_a_submenu_on_its_first_enabled_line_and_left_closes_it() {
        let root = background();
        let mut nav = MenuNav::opened_by_key(&root);
        assert_eq!(press(&mut nav, MenuKey::Left, &root), Step::Idle);
        press(&mut nav, MenuKey::Down, &root);
        assert_eq!(press(&mut nav, MenuKey::Right, &root), Step::Moved);
        assert_eq!((nav.depth(), nav.at(0), nav.at(1)), (2, Some(1), Some(0)));
        assert_eq!(nav.open_sub(), Some(1));
        // Arrows work inside it: Name, then wrapping past the greyed Size
        // to Modified, then round to Name.
        press(&mut nav, MenuKey::Down, &root);
        assert_eq!(nav.at(1), Some(3));
        press(&mut nav, MenuKey::Down, &root);
        assert_eq!(nav.at(1), Some(0));
        assert_eq!(press(&mut nav, MenuKey::Left, &root), Step::Moved);
        assert_eq!((nav.depth(), nav.at(0)), (1, Some(1)));
        assert_eq!(press(&mut nav, MenuKey::Left, &root), Step::Idle);
    }

    #[test]
    fn right_on_a_plain_line_does_nothing() {
        let root = background();
        let mut nav = MenuNav::opened_by_key(&root);
        press(&mut nav, MenuKey::End, &root);
        assert_eq!(press(&mut nav, MenuKey::Right, &root), Step::Idle);
        assert_eq!(nav.depth(), 1);
    }

    #[test]
    fn enter_on_a_submenu_line_opens_it_and_a_sub_line_picks_its_path() {
        let root = background();
        let mut nav = MenuNav::opened_by_key(&root);
        press(&mut nav, MenuKey::Down, &root);
        assert_eq!(press(&mut nav, MenuKey::Enter, &root), Step::Moved);
        assert_eq!(
            press(&mut nav, MenuKey::Enter, &root),
            Step::Pick(vec![1, 0])
        );
    }

    #[test]
    fn esc_closes_one_level_at_a_time() {
        let root = background();
        let mut nav = MenuNav::opened_by_key(&root);
        press(&mut nav, MenuKey::Right, &root);
        assert_eq!(nav.depth(), 2);
        assert_eq!(press(&mut nav, MenuKey::Esc, &root), Step::Moved);
        assert_eq!(nav.depth(), 1);
        assert_eq!(press(&mut nav, MenuKey::Esc, &root), Step::Close);
    }

    #[test]
    fn tab_does_nothing_in_a_menu() {
        let root = file();
        let mut nav = MenuNav::opened_by_key(&root);
        press(&mut nav, MenuKey::Down, &root);
        let before = nav.clone();
        assert_eq!(press(&mut nav, MenuKey::Tab, &root), Step::Idle);
        assert_eq!(nav, before);
    }

    #[test]
    fn type_ahead_jumps_to_the_next_enabled_line_starting_with_it() {
        let root = file();
        let mut nav = MenuNav::opened_by_key(&root);
        let now = t0();
        // "r" is Rename; "p" would be Paste, which is greyed out.
        nav.key(MenuKey::Char('r'), &root, now);
        assert_eq!(nav.at(0), Some(6));
        let mut nav = MenuNav::opened_by_key(&root);
        assert_eq!(nav.key(MenuKey::Char('p'), &root, now), Step::Idle);
        assert_eq!(nav.at(0), Some(0), "no match leaves focus alone");
        // Case doesn't matter.
        nav.key(MenuKey::Char('M'), &root, now + Duration::from_millis(900));
        assert_eq!(nav.at(0), Some(8));
    }

    #[test]
    fn the_same_letter_again_cycles_through_its_matches() {
        let root = file();
        let mut nav = MenuNav::opened_by_key(&root);
        let now = t0();
        let mut at = Vec::new();
        for k in 0..4 {
            nav.key(
                MenuKey::Char('o'),
                &root,
                now + Duration::from_millis(100 * k),
            );
            at.push(nav.at(0).unwrap());
        }
        // Open and Open with… are the only lines starting with o.
        assert_eq!(at, [1, 0, 1, 0]);
    }

    #[test]
    fn more_letters_narrow_to_a_line_that_starts_with_all_of_them() {
        let root = file();
        let mut nav = MenuNav::opened_by_key(&root);
        let now = t0();
        nav.key(MenuKey::Char('o'), &root, now);
        nav.key(MenuKey::Char('p'), &root, now + Duration::from_millis(100));
        nav.key(MenuKey::Char('e'), &root, now + Duration::from_millis(200));
        nav.key(MenuKey::Char('n'), &root, now + Duration::from_millis(300));
        nav.key(MenuKey::Char(' '), &root, now + Duration::from_millis(400));
        assert_eq!(
            nav.at(0),
            Some(1),
            "'open ' starts only Open with…, and Space joined the word"
        );
    }

    #[test]
    fn type_ahead_forgets_what_was_typed_after_a_pause() {
        let root = file();
        let mut nav = MenuNav::opened_by_key(&root);
        let now = t0();
        nav.key(MenuKey::Char('c'), &root, now);
        assert_eq!(nav.at(0), Some(3), "Cut");
        // Inside the window "co" is a word: Copy.
        nav.key(MenuKey::Char('o'), &root, now + Duration::from_millis(699));
        assert_eq!(nav.at(0), Some(4), "Copy");
        // After a pause the 'o' starts afresh: the next line starting with
        // o, not "coo".
        nav.key(
            MenuKey::Char('o'),
            &root,
            now + Duration::from_millis(699 + 701),
        );
        assert_eq!(nav.at(0), Some(0), "Open");
        // And a pause is measured from the last key, not the first.
        let mut nav = MenuNav::opened_by_key(&root);
        for (k, c) in ['c', 'o', 'p'].into_iter().enumerate() {
            nav.key(
                MenuKey::Char(c),
                &root,
                now + Duration::from_millis(600 * k as u64),
            );
        }
        assert_eq!(nav.at(0), Some(4), "'cop' within 700ms of each other: Copy");
    }

    #[test]
    fn space_activates_unless_a_word_is_being_typed() {
        let root = file();
        let mut nav = MenuNav::opened_by_key(&root);
        let now = t0();
        nav.key(MenuKey::Char('m'), &root, now);
        // Mid-word, a space is part of "move ".
        assert_eq!(
            nav.key(MenuKey::Space, &root, now + Duration::from_millis(50)),
            Step::Idle
        );
        // After the pause it activates the focused line.
        assert_eq!(
            nav.key(MenuKey::Space, &root, now + Duration::from_millis(900)),
            Step::Pick(vec![8])
        );
    }

    #[test]
    fn an_arrow_ends_the_word() {
        let root = file();
        let mut nav = MenuNav::opened_by_key(&root);
        let now = t0();
        nav.key(MenuKey::Char('c'), &root, now);
        nav.key(MenuKey::Down, &root, now + Duration::from_millis(10));
        nav.key(MenuKey::Char('o'), &root, now + Duration::from_millis(20));
        assert_eq!(nav.at(0), Some(0), "'o' alone, not 'co'");
    }

    #[test]
    fn hover_and_focus_share_one_highlight() {
        let root = file();
        let mut nav = MenuNav::opened_by_key(&root);
        assert_eq!(nav.hover(0, 4, &root), Step::Moved);
        assert_eq!(nav.at(0), Some(4), "moving the mouse moves the focus");
        press(&mut nav, MenuKey::Down, &root);
        assert_eq!(nav.at(0), Some(6), "and arrows go on from there");
        // A greyed line takes no highlight.
        assert_eq!(nav.hover(0, 5, &root), Step::Idle);
        assert_eq!(nav.at(0), Some(6));
    }

    #[test]
    fn pointer_focus_leaves_with_the_pointer_but_key_focus_stays() {
        let root = file();
        let mut nav = MenuNav::opened_by_pointer();
        nav.hover(0, 3, &root);
        assert_eq!(nav.leave(0, 3), Step::Moved);
        assert_eq!(nav.at(0), None);
        let mut nav = MenuNav::opened_by_key(&root);
        assert_eq!(nav.leave(0, 0), Step::Idle);
        assert_eq!(nav.at(0), Some(0));
    }

    #[test]
    fn a_click_picks_or_opens_a_submenu() {
        let root = background();
        let mut nav = MenuNav::opened_by_pointer();
        assert_eq!(nav.click(0, 1, &root), Step::Moved);
        assert_eq!((nav.depth(), nav.at(0), nav.at(1)), (2, Some(1), None));
        assert_eq!(nav.click(1, 3, &root), Step::Pick(vec![1, 3]));
        assert_eq!(nav.click(1, 2, &root), Step::Idle, "greyed");
        let mut nav = MenuNav::opened_by_pointer();
        assert_eq!(nav.click(0, 2, &root), Step::Pick(vec![2]));
    }

    #[test]
    fn leaving_a_line_for_its_open_submenu_keeps_it_open() {
        let root = background();
        let mut nav = MenuNav::opened_by_pointer();
        nav.click(0, 1, &root);
        assert_eq!(nav.leave(0, 1), Step::Idle);
        assert_eq!(nav.open_sub(), Some(1));
        // Landing on another top line closes it.
        assert_eq!(nav.hover(0, 2, &root), Step::Moved);
        assert_eq!(nav.depth(), 1);
    }

    #[test]
    fn keys_parse_the_way_the_window_delivers_them() {
        let p = |t: &str| MenuKey::parse(t, false, false);
        assert_eq!(p(keys::DOWN), Some(MenuKey::Down));
        assert_eq!(p(keys::BACKTAB), Some(MenuKey::Tab));
        assert_eq!(p(" "), Some(MenuKey::Space));
        assert_eq!(p("é"), Some(MenuKey::Char('é')));
        assert_eq!(p("ab"), None);
        assert_eq!(p("\u{F70D}"), None, "F10 is no menu key");
        assert_eq!(MenuKey::parse("c", true, false), None, "Ctrl+C");
        assert_eq!(MenuKey::parse("c", false, true), None, "Alt+C");
    }

    #[test]
    fn tab_steps_through_the_stops_and_wraps_both_ways() {
        let order = [4, 0, 1, 2, 3];
        assert_eq!(tab_step(&order, 4, true), 0);
        assert_eq!(tab_step(&order, 3, true), 4, "wraps forward");
        assert_eq!(tab_step(&order, 4, false), 3, "wraps back");
        assert_eq!(tab_step(&order, 1, false), 0);
        assert_eq!(tab_step(&order, 9, true), 4, "an unknown stop starts over");
        assert_eq!(tab_step(&order, 9, false), 3);
        assert_eq!(tab_step(&[0], 0, true), 0, "one stop stays put");
        assert_eq!(tab_step(&[], 5, true), 5);
    }
}
