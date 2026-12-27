//! The interactive window: listing, keyboard, drag and drop, and file jobs.
//!
//! [`Controller`] holds everything that decides what a key or a drop does,
//! so it is tested without a window. [`run`] binds it to Slint and runs jobs
//! on a worker thread that reports back through the event loop.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::fsops::{
    self, Cancel, Conflict, ConflictChoice, ConflictKind, ConflictPrompt, KeptEntry, TrashChoice,
};
use crate::model::{Listing, Nav, SortDir, SortKey};
use crate::ops::{self, Clipboard, Env, Job, JobKind, Mods, Op, Outcome, Progress, Trashed};
use crate::safety::DirFd;
use crate::toast::{Toast, ToastStack};
use crate::{AppWindow, Columns, Error, GridLine, Mark, MarkRun, Result, Row, Type};

/// What the trash/delete dialog is asking about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dialog {
    Trash(Vec<OsString>),
    /// The drive has no trash: Delete permanently is the only way.
    TrashNo(Vec<OsString>),
    Delete(Vec<OsString>),
    /// Empty Trash: everything in the Trash view, deleted for good.
    EmptyTrash(Vec<OsString>),
    /// Clear thumbnail cache: Robin's own thumbnails under this cache root.
    ClearThumbs(PathBuf),
    /// A move left `names` where they were. Button 1 is Copy instead when
    /// any of them can be copied; it copies `copy`, the ones that can.
    Refused {
        job: Job,
        names: Vec<OsString>,
        copy: Vec<OsString>,
        can_copy: bool,
    },
    /// A paste, drop or move found the name taken. Buttons: 0 Cancel,
    /// 1 Skip, 2 Keep both, 3 Replace, 4 the apply-to-all toggle.
    Conflict {
        ask: ConflictAsk,
        apply_all: bool,
    },
    /// The file menu's Properties: one [Close] button.
    Properties(Props),
}

/// The Properties dialog's contents: a title with its glyph, then
/// key/value lines (Kind, Size, Location, Modified, Permissions).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Props {
    pub title: String,
    pub glyph: String,
    pub facts: Vec<PropFact>,
}

/// One Properties row. `suffix` is muted text after the value
/// ("Counting…"); `muted` paints the value itself muted; `tip` is a
/// hover tooltip.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct PropFact {
    pub key: String,
    pub value: String,
    pub suffix: String,
    pub muted: bool,
    pub tip: String,
}

impl PropFact {
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
            ..Self::default()
        }
    }

    fn with_suffix(mut self, suffix: impl Into<String>) -> Self {
        self.suffix = suffix.into();
        self
    }

    fn muted_note(value: impl Into<String>, tip: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            muted: true,
            tip: tip.into(),
            ..Self::default()
        }
    }
}

/// A Fact row for the viewer and Properties (DESIGN §4 and §5).
pub fn fact_row(key: &str, value: &str) -> crate::Fact {
    crate::Fact {
        key: key.into(),
        value: value.into(),
        suffix: slint::SharedString::new(),
        dim: false,
        tip: slint::SharedString::new(),
    }
}

fn prop_to_fact(f: &PropFact) -> crate::Fact {
    crate::Fact {
        key: f.key.as_str().into(),
        value: f.value.as_str().into(),
        suffix: f.suffix.as_str().into(),
        dim: f.muted,
        tip: f.tip.as_str().into(),
    }
}

/// One name clash the job thread is waiting on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictAsk {
    pub prompt: ConflictPrompt,
    /// The destination folder's name for the title.
    pub dest: String,
}

impl Dialog {
    pub fn overlay(&self) -> &'static str {
        match self {
            Dialog::Trash(_) => "trash",
            Dialog::TrashNo(_) => "trash-no",
            Dialog::Delete(_) | Dialog::EmptyTrash(_) | Dialog::ClearThumbs(_) => "delete",
            Dialog::Refused { .. } => "move-refused",
            Dialog::Conflict { .. } => "conflict-live",
            Dialog::Properties(_) => "properties",
        }
    }

    /// The stops Tab walks, in reading order (DESIGN §4): a checkbox above
    /// the buttons comes first, then the buttons left to right. Stops that
    /// aren't there (a Replace that can't replace) are left out.
    pub fn tab_order(&self) -> Vec<i32> {
        match self {
            Dialog::Trash(_) => vec![2, 0, 1],
            Dialog::Conflict { ask, .. } => {
                let mut order = vec![4, 0, 1, 2];
                if ask.prompt.can_replace() {
                    order.push(3);
                }
                order
            }
            Dialog::Refused {
                can_copy: false, ..
            } => vec![0],
            Dialog::Properties(p) => {
                if p.facts.iter().any(|f| !f.tip.is_empty()) {
                    vec![1, 0]
                } else {
                    vec![0]
                }
            }
            _ => vec![0, 1],
        }
    }

    /// Whether stop `at` is a checkbox. Enter doesn't press one: it
    /// presses the default button.
    fn is_checkbox(&self, at: i32) -> bool {
        matches!(
            (self, at),
            (Dialog::Trash(_), 2) | (Dialog::Conflict { .. }, 4)
        )
    }

    /// The unreadable-folders row: Tab can land here so its tooltip opens,
    /// but it isn't a button.
    fn is_tip_row(&self, at: i32) -> bool {
        matches!((self, at), (Dialog::Properties(_), 1))
    }

    /// The button Enter presses when the dialog opens. Delete starts on
    /// Cancel so a held Enter can't destroy anything.
    fn default_focus(&self) -> i32 {
        match self {
            Dialog::Delete(_)
            | Dialog::EmptyTrash(_)
            | Dialog::ClearThumbs(_)
            | Dialog::TrashNo(_)
            | Dialog::Properties(_) => 0,
            Dialog::Trash(_) => 1,
            Dialog::Refused { can_copy, .. } => i32::from(*can_copy),
            Dialog::Conflict { .. } => 1,
        }
    }
}

/// What the New file menu makes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewFile {
    /// An empty "New file".
    Empty,
    /// An empty "New file.md".
    Markdown,
    /// A copy of this file in `~/Templates`.
    Template(OsString),
}

/// What the window should do after the controller handled an input.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    None,
    /// Repaint rows and overlays.
    Redraw,
    Run(Job),
    Open(Dialog),
    Navigate(PathBuf),
    /// The toolbar's back or forward button: a step through the folder
    /// history.
    Travel(Step),
    CancelJob,
    /// Reply to the job thread's conflict question; `None` cancels the job.
    Answer(Option<ConflictChoice>),
    /// Start a program detached, e.g. xdg-open from the viewer's
    /// open-with.
    Launch(Vec<OsString>),
    /// The file menu's Open with…: pick an installed app for this file.
    ChooseApp(PathBuf),
    /// Tell the playing video or audio file to do something.
    Player(crate::player::Cmd),
    /// Enter or leave fullscreen (Enter, F11, the transport's button).
    Fullscreen,
    /// Delete Robin's thumbnails under this cache root, then rescan stats.
    ClearThumbs(PathBuf),
    /// Not done, and why: a `warning` toast (a phone's top folder takes no
    /// files, its storages can't be deleted).
    Refuse(String),
    /// A failed launch, or a saved default that can't run: a `danger` toast.
    Danger(String),
    /// A rename left the item under this hidden name: a danger toast
    /// that stays, naming it, then a reread.
    Stranded(OsString),
    /// Reread the open folder off the UI thread.
    Reread,
    /// Make a "New folder" in this folder on a worker: on a phone even
    /// the name probe is a round trip over USB.
    MakeFolder(PathBuf),
    /// Make a new file in this folder on a worker.
    MakeFile(PathBuf, NewFile),
    /// Start a terminal in this folder.
    OpenTerminal(Vec<OsString>, PathBuf),
    /// Rename `from` to `to` in `dir` on a worker (a phone answers over
    /// USB); the inline field waits for the answer.
    Rename {
        dir: PathBuf,
        from: OsString,
        to: OsString,
    },
    /// Only the inline rename field changed: its text, error or state.
    RenameUi,
    /// Put these paths on the clipboard, one per line.
    CopyPaths(Vec<PathBuf>),
    /// Only the open menu's focus moved: repaint its highlight, not the
    /// window.
    MenuFocus,
    /// A line of the DEVICES menu was picked, by keyboard.
    DevicePick(usize),
    /// Show the About dialog.
    About,
}

/// The file right-click menu while it is open.
#[derive(Clone, Debug, PartialEq)]
pub struct FileMenu {
    /// Where it was opened, in window coordinates.
    pub at: (f32, f32),
    /// The right-clicked item.
    pub target: OsString,
    pub items: Vec<crate::MenuItem>,
    pub acts: Vec<Option<crate::menus::FileAct>>,
    /// Each line's submenu, empty for a plain line. The item menu has
    /// none; the background menu will.
    pub subs: Vec<Vec<crate::MenuItem>>,
    /// The lines as the focus model reads them.
    pub nodes: Vec<crate::focus::Node>,
    /// Which line has focus, here and in a submenu.
    pub nav: crate::focus::MenuNav,
    /// Where focus goes back to when the menu closes.
    pub opener: crate::focus::Opener,
    /// The background menu's lines with their submenus; empty for the item
    /// menu. When set, `items` are its top level.
    pub bg: Vec<crate::menus::BgNode>,
}

/// The DEVICES row menu while it is open.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceMenu {
    /// The sidebar row it was opened on.
    pub row: usize,
    pub nodes: Vec<crate::focus::Node>,
    pub nav: crate::focus::MenuNav,
    pub opener: crate::focus::Opener,
}

/// Where the list or grid sits in the window, for opening a menu under a
/// row from the keyboard. Read from the window before each key.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pane {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// The scroll offset: 0 at the top, negative below it.
    pub scroll: f32,
}

/// The inline rename field (DESIGN §4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameEdit {
    /// The item's name when editing began.
    pub name: OsString,
    pub dir: bool,
    /// What is typed.
    pub text: String,
    /// Shown in `danger` under the field.
    pub error: Option<String>,
    /// Sent to the worker; waiting for its answer.
    pub busy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drag {
    pub names: Vec<OsString>,
    pub target: Option<usize>,
    pub op: Option<Op>,
    /// A folder under the pointer that is one of the dragged items or
    /// inside one: shown muted, never dropped on.
    pub refused: Option<usize>,
}

/// One read of a folder: its entries and, once the second pass finishes,
/// each subfolder's item count.
/// Built off the UI thread for live refresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub entries: Vec<crate::model::Entry>,
    pub counts: std::collections::HashMap<OsString, usize>,
    /// False until the second pass has filled `counts`. A pending map
    /// must not replace numbers already shown, so a reread doesn't flash
    /// blank (or "0") before the new counts arrive. Once ready, a missing
    /// key is a folder left uncounted (another device, or unreadable).
    pub counts_ready: bool,
}

impl Snapshot {
    /// Entries only, so a large folder can list before its counts arrive.
    pub fn read_entries(dir: &Path) -> Result<Self> {
        let fd = DirFd::open(dir)?;
        let entries: Vec<crate::model::Entry> = fd
            .list()?
            .into_iter()
            .map(crate::model::Entry::from_dirent)
            .collect();
        Ok(Self {
            entries,
            counts: std::collections::HashMap::new(),
            counts_ready: false,
        })
    }

    /// Entries and subfolder counts in one go, for tests and a synchronous
    /// refresh that should look finished.
    pub fn read(dir: &Path) -> Result<Self> {
        let fd = DirFd::open(dir)?;
        let entries: Vec<crate::model::Entry> = fd
            .list()?
            .into_iter()
            .map(crate::model::Entry::from_dirent)
            .collect();
        let counts = subfolder_counts(&fd, &entries, |a, b| device(a) == device(b));
        Ok(Self {
            entries,
            counts,
            counts_ready: true,
        })
    }
}

fn device(fd: &DirFd) -> Option<u64> {
    rustix::fs::fstat(fd.as_fd()).ok().map(|st| st.st_dev)
}

/// Item counts for the subfolders in `entries`. Each is opened without
/// following links, and one on another device than `parent` (a mount
/// point, which may be slow or asleep) is left uncounted, so blank.
fn subfolder_counts(
    parent: &DirFd,
    entries: &[crate::model::Entry],
    same_device: impl Fn(&DirFd, &DirFd) -> bool,
) -> std::collections::HashMap<OsString, usize> {
    entries
        .iter()
        .filter(|e| e.is_dir)
        .filter_map(|e| {
            let child = parent.open_dir_nofollow(&e.name).ok()?;
            if !same_device(parent, &child) {
                return None;
            }
            Some((e.name.clone(), child.list().ok()?.len()))
        })
        .collect()
}

/// Second pass over a listing already shown: reopen `dir` and count its
/// subfolders. `None` if the folder went away before the pass ran.
fn count_subfolders(
    dir: &Path,
    entries: &[crate::model::Entry],
) -> Option<std::collections::HashMap<OsString, usize>> {
    let fd = DirFd::open(dir).ok()?;
    Some(subfolder_counts(&fd, entries, |a, b| {
        device(a) == device(b)
    }))
}

pub struct Controller {
    /// The type-to-filter field is open (Ctrl+F or `/`).
    pub searching: bool,
    pub dir: PathBuf,
    pub listing: Listing,
    pub clip: Clipboard,
    pub env: Env,
    pub dialog: Option<Dialog>,
    pub focus: i32,
    pub armed: bool,
    pub drag: Option<Drag>,
    /// Mounts and free space; the system's, or a fixture's in renders.
    pub mounts: std::sync::Arc<dyn crate::mounts::MountSource>,
    pressed: Option<usize>,
    /// A Ctrl-press on an already selected item: it is toggled off on
    /// release, and only if no drag started, so Ctrl-drag can carry it.
    ctrl_untoggle: Option<OsString>,
    pub job_running: bool,
    /// A fixed (now, UTC offset) for tests and renders; the system clock
    /// and zone otherwise.
    pub clock: Option<(i64, i64)>,
    /// Item counts of the folders in the open folder, taken on each reread.
    pub counts: std::collections::HashMap<OsString, usize>,
    /// False until the first read of the open folder lands.
    pub loaded: bool,
    /// Bumped by every read request; a result from an older one is dropped.
    read_gen: u64,
    /// The read in flight, if any, and whether it is a navigation.
    in_flight: Option<ReadKind>,
    /// The navigation in flight: its target, when it started, and whether
    /// it has been slow enough to show as pending.
    nav: Option<PendingNav>,
    /// Set when the first read of the open folder failed: the empty state
    /// shows why instead of claiming the folder is empty.
    /// `Some(denied)`; denied is true for EACCES/EPERM.
    pub unreadable: Option<bool>,
    /// A navigation failed; reread the folder still open.
    refresh_due: bool,
    /// The Trash view's trashinfo, by stored name; empty elsewhere.
    pub trash: TrashInfo,
    /// Tiles instead of rows.
    pub grid: bool,
    /// Grid tile size: 0 small, 1 medium, 2 large.
    pub tile_step: usize,
    /// Compact density: shorter rows, bars and tiles. Only the render
    /// harness sets it (`--density compact`); the app is always
    /// comfortable and offers no way to switch.
    pub compact: bool,
    /// Tiles per grid line, refit to the content width on every redraw.
    pub columns: std::cell::Cell<usize>,
    /// The list's middle-cut name budget the rows were last built for.
    pub name_budget: std::cell::Cell<usize>,
    /// The media viewer, while it is open over the browser.
    pub viewer: Option<crate::viewer::Viewer>,
    /// The playing file's transport as last read back from the player;
    /// `None` when nothing plays.
    pub transport: Option<crate::player::Transport>,
    /// The open image's pixel size and the viewer's canvas size, from the
    /// last redraw; zoom steps are taken against them.
    pub view_geom: std::cell::Cell<((f32, f32), (f32, f32))>,
    /// The Move-to-trash confirm was answered before, so its "Don't ask
    /// again" box starts ticked.
    pub trash_asked: bool,
    /// "Don't ask again" was ticked: Del trashes without asking.
    pub skip_trash_confirm: bool,
    /// The open trash confirm's "Don't ask again" box.
    pub dont_ask: bool,
    /// Folders left behind by navigation, most recent last: the back
    /// button's stack.
    back: Vec<PathBuf>,
    /// Folders stepped back out of, most recent last: the forward
    /// button's stack. A new navigation clears it.
    forward: Vec<PathBuf>,
    /// The drive the open folder is on went away: the pane shows "was
    /// removed" or "is not mounted" until something else is opened.
    pub gone: Option<Gone>,
    /// The DEVICES row whose right-click menu is open.
    pub device_menu: Option<DeviceMenu>,
    /// The device backend's last listing: which folders are on a phone,
    /// and what can't be done there.
    pub devices: Vec<crate::devices::Drive>,
    /// The backend, for a scripted slow phone's [`DeviceBackend::pace`].
    ///
    /// [`DeviceBackend::pace`]: crate::devices::DeviceBackend::pace
    pub pacer: Option<Arc<dyn crate::devices::DeviceBackend>>,
    /// A folder just made off the UI thread: selected when the reread
    /// that lists it lands.
    pub select_on_land: Option<std::ffi::OsString>,
    /// The file right-click menu, while open.
    pub file_menu: Option<FileMenu>,
    /// The terminal "Open terminal here" would start. `None` asks the
    /// environment each time; tests and renders pin an answer.
    pub terminal_probe: Option<Option<Vec<OsString>>>,
    /// The last key came from the keyboard, so dialogs draw their focus
    /// ring (`focus_ring` shows after keyboard use, never on a click).
    pub kbd: bool,
    /// Where the list or grid is, for a menu opened under a row.
    pub pane: std::cell::Cell<Pane>,
    /// The inline rename field, while editing.
    pub rename: Option<RenameEdit>,
    /// An item to scroll into view on the next redraw (a renamed one).
    pub reveal: RefCell<Option<OsString>>,
    /// The folder-size walk started by Properties, if any.
    folder_size: Option<FolderSizeState>,
    /// The open Properties dialog is for the open folder, not the
    /// selection.
    props_dir: bool,
}

/// A Properties folder-size walk: the cancel flag closing the dialog
/// trips, and the latest totals for the Size row.
struct FolderSizeState {
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    gen: u64,
    progress: crate::foldersize::Progress,
    roots: Vec<crate::foldersize::Root>,
}

/// The open folder's drive, gone from under it (DESIGN §3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gone {
    /// "SANDISK".
    pub name: String,
    /// Where it was mounted.
    pub mount: PathBuf,
    /// Pulled out ("was removed"), or still plugged in but unmounted by
    /// something else ("is not mounted", with [Mount]).
    pub removed: bool,
    /// The backend's id while it is still plugged in, so [Mount] can
    /// mount it again.
    pub drive: Option<String>,
    /// A phone that wouldn't open (locked, or access not allowed): the
    /// pane waits with [Retry] instead.
    pub waiting: bool,
    /// What it was, for the state's glyph: a phone isn't a USB stick.
    pub kind: crate::devices::Kind,
}

/// Grid tile widths (S/M/L) per density, from the spec's density table.
const TILES: [[f32; 3]; 2] = [[112.0, 152.0, 208.0], [96.0, 128.0, 176.0]];
/// The most tiles a grid line holds; `GridLine` has six slots.
pub const MAX_COLUMNS: usize = 6;

/// How many tiles fit a content area `width` wide: 16 padding each
/// side and an 8 gap between tiles.
/// `18240` as `18 240`, as the sidebar and status bar print numbers.
fn group(n: usize) -> String {
    crate::stats::group_digits(n as u64)
}

pub fn fit_columns(width: f32, tile: f32) -> usize {
    let n = ((width - 32.0 + 8.0) / (tile + 8.0)).floor();
    (n.max(1.0) as usize).min(MAX_COLUMNS)
}

/// The list drops its Type column under this content width
/// (`Columns.no-type` in app.slint).
/// One cut, at the narrowest wide-column list that leaves Name 220px
/// beside Type. Below it the columns only shrink and Name only grows
/// as Type goes, so Type never flickers back on the way down.
pub const TYPE_MIN_LIST: f32 = 668.0;
/// Name never gets narrower than this while Type shows.
pub const NAME_MIN_W: f32 = 220.0;

/// How many characters the list's Name column holds at `width`,
/// mirroring `Columns` in app.slint (monospace, ~7.3px a glyph at 12px).
/// How many tiles a drag from the tile in column `col` moved, as an
/// index offset: `dx` is clamped to the line so a drag past the grid's
/// right or left edge can't wrap onto the next or previous line.
pub fn tile_offset(col: usize, dx: i32, dy: i32, columns: usize) -> i32 {
    let (col, columns) = (col as i32, columns.max(1) as i32);
    let dx = dx.clamp(-col, (columns - 1 - col).max(0));
    dy * columns + dx
}

pub fn name_chars(width: f32) -> usize {
    ((name_w(width) / 7.3).floor().max(6.0)) as usize
}

/// The Name column's width in a list `width` px wide, and whether
/// Type is dropped: mirrors `Columns` in app.slint.
pub fn columns(width: f32) -> (f32, bool) {
    let (size, modified) = if width < 480.0 {
        (64.0, 92.0)
    } else if width < 640.0 {
        (72.0, 104.0)
    } else {
        (88.0, 140.0)
    };
    let without = width - 12.0 - modified - 16.0 - size - 16.0 - 40.0;
    let with = without - 120.0 - 16.0;
    let no_type = width < TYPE_MIN_LIST;
    (if no_type { without } else { with }, no_type)
}

fn name_w(width: f32) -> f32 {
    columns(width).0
}

/// Printable text, as typed into a search: not a key name
/// like Escape or an arrow, which arrive as control or private-use chars.
fn is_typed(text: &str) -> bool {
    // An IME commit or a dead key can arrive as several chars at once.
    !text.is_empty()
        && text
            .chars()
            .all(|c| !c.is_control() && !('\u{f700}'..='\u{f8ff}').contains(&c))
}

/// "812 GB free of 1.8 TB" as "812 GB free", for narrow windows.
pub fn short_free(space: &str) -> String {
    space.split(" of ").next().unwrap_or_default().to_string()
}

/// Cut `name` in the middle so its ending stays visible:
/// `dune-sunset-0412.jpg` at 17 becomes `dune-sun…0412.jpg`.
pub fn elide_middle(name: &str, max: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    // Cut between graphemes, never inside one (é as e + accent, flags,
    // emoji families), and count wide CJK glyphs as two cells.
    if name.width() <= max || max < 3 {
        return name.to_string();
    }
    let parts: Vec<&str> = name.graphemes(true).collect();
    let tail_budget = (max - 1) / 2;
    let head_budget = max - 1 - tail_budget;
    let take = |iter: &mut dyn Iterator<Item = &&str>, budget: usize| {
        let mut used = 0;
        let mut n = 0;
        for g in iter {
            let w = g.width();
            if used + w > budget {
                break;
            }
            used += w;
            n += 1;
        }
        n
    };
    let head = take(&mut parts.iter(), head_budget);
    let tail = take(&mut parts.iter().rev(), tail_budget).min(parts.len() - head);
    let mut out: String = parts[..head].concat();
    out.push('…');
    out.push_str(&parts[parts.len() - tail..].concat());
    out
}

/// How long a navigation read may take before the breadcrumb jumps to the
/// target and the toolbar shows a progress bar.
pub const NAV_PENDING_AFTER: Duration = Duration::from_millis(150);

#[derive(Debug)]
struct PendingNav {
    gen: u64,
    target: PathBuf,
    started: std::time::Instant,
    shown: bool,
    /// Set when this navigation is a step back or forward through the
    /// history rather than a new place.
    step: Option<Step>,
}

/// A step through the folder history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Back,
    Forward,
}

/// Why a folder is read: a navigation keeps the old folder on screen and
/// never falls back; a refresh rereads the open folder and, when it is
/// gone, walks up to the nearest ancestor that still exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadKind {
    Navigate,
    Refresh,
}

/// A read to run off the UI thread.
#[derive(Debug)]
pub struct ReadTicket {
    gen: u64,
    kind: ReadKind,
    dir: PathBuf,
    /// Set when `dir` is the home trash's files/: its trash folder, whose
    /// info/ is read alongside.
    trash: Option<PathBuf>,
    /// On a phone or camera: list only, never count subfolders (each
    /// count would be another listing over USB).
    slow: bool,
    pace: Option<Pace>,
}

/// The backend a slow read waits on first (only the fake waits).
pub struct Pace(Arc<dyn crate::devices::DeviceBackend>);

impl std::fmt::Debug for Pace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pace")
    }
}

/// A finished read: the folder actually read (an ancestor after a
/// fallback) and its snapshot, or the error.
#[derive(Debug)]
pub struct ReadResult {
    gen: u64,
    kind: ReadKind,
    result: Result<(PathBuf, Snapshot)>,
    trash: Option<TrashInfo>,
}

/// Where each item in the trash came from, by stored name.
pub type TrashInfo = std::collections::HashMap<OsString, crate::trash::Info>;

impl ReadTicket {
    /// The request's generation number.
    pub fn gen(&self) -> u64 {
        self.gen
    }

    /// Do the blocking read, including subfolder counts. Only
    /// ENOENT/ENOTDIR on a refresh walk up. Tests and the scripted
    /// harness use this so a finished read looks complete.
    pub fn perform(self) -> ReadResult {
        let (mut read, follow) = self.perform_listing();
        if let Some((_, dir, entries)) = follow {
            if let Ok((_, snap)) = &mut read.result {
                if let Some(counts) = count_subfolders(&dir, &entries) {
                    snap.counts = counts;
                    snap.counts_ready = true;
                }
            }
        }
        read
    }

    /// List the folder (walking up on a gone refresh) without counting
    /// subfolders. The optional follow-up is the generation, the folder
    /// actually listed, and its entries, so a second pass can fill counts.
    pub fn perform_listing(self) -> (ReadResult, Option<(u64, PathBuf, Vec<crate::model::Entry>)>) {
        if let Some(p) = &self.pace {
            p.0.pace(&self.dir);
        }
        let mut result = match Snapshot::read_entries(&self.dir) {
            Ok(snap) => Ok((self.dir, snap)),
            Err(e) if e.is_gone() && self.kind == ReadKind::Refresh => {
                let mut dir = self.dir;
                let mut found = None;
                while dir.pop() {
                    if let Ok(snap) = Snapshot::read_entries(&dir) {
                        found = Some((dir, snap));
                        break;
                    }
                }
                found.ok_or(e)
            }
            Err(e) => Err(e),
        };
        // A phone's folders stay uncounted: blank, never "0".
        if self.slow {
            if let Ok((_, snap)) = &mut result {
                snap.counts_ready = true;
            }
        }
        let follow = result
            .as_ref()
            .ok()
            .filter(|_| !self.slow)
            .map(|(dir, snap)| (self.gen, dir.clone(), snap.entries.clone()));
        let trash = self
            .trash
            .as_deref()
            .map(|t| crate::trash::read_all(t, None));
        (
            ReadResult {
                gen: self.gen,
                kind: self.kind,
                result,
                trash,
            },
            follow,
        )
    }
}

/// What landing a read did to the controller.
#[derive(Debug)]
pub enum Landed {
    /// A newer request superseded it; nothing changed.
    Stale,
    /// Same entries and counts as shown.
    Unchanged,
    /// Applied; `moved` when the open folder changed.
    Shown { moved: bool },
    /// The read failed; the open folder and listing are kept.
    Failed(Error),
}

pub mod open_with;

pub mod keys {
    pub const DELETE: &str = "\u{7f}";
    pub const RETURN: &str = "\n";
    pub const BACKSPACE: &str = "\u{8}";
    pub const ESCAPE: &str = "\u{1b}";
    pub const TAB: &str = "\t";
    pub const BACKTAB: &str = "\u{19}";
    pub const UP: &str = "\u{F700}";
    pub const DOWN: &str = "\u{F701}";
    pub const LEFT: &str = "\u{F702}";
    pub const RIGHT: &str = "\u{F703}";
    pub const HOME: &str = "\u{F729}";
    pub const END: &str = "\u{F72B}";
    pub const F2: &str = "\u{F705}";
    pub const F11: &str = "\u{F70E}";
    pub const F10: &str = "\u{F70D}";
    /// The Menu key, between the right Alt and Ctrl on a full keyboard.
    pub const MENU: &str = "\u{F735}";
}

/// What a viewer step means for the window.
fn step_action(step: crate::viewer::Step) -> Action {
    match step {
        crate::viewer::Step::Ignored => Action::None,
        _ => Action::Redraw,
    }
}

/// `name` is still in `dir` (not deleted since the listing was read).
fn present(dir: &Path, name: &OsString) -> bool {
    std::fs::symlink_metadata(dir.join(name)).is_ok()
}

/// The Menu key, or Shift+F10: open the context menu from the keyboard.
fn opens_menu(text: &str, ctrl: bool, shift: bool, alt: bool) -> bool {
    !ctrl && !alt && (text == keys::MENU || (shift && text == keys::F10))
}

/// Ctrl+letter arrives either as the letter or as its control character.
fn ctrl_letter(text: &str, letter: char) -> bool {
    let ctl = char::from(letter.to_ascii_lowercase() as u8 - b'a' + 1);
    text.eq_ignore_ascii_case(&letter.to_string()) || text == ctl.to_string()
}

impl Controller {
    /// Open the viewer on `name` if it is media, browsing the folder's
    /// media in view order.
    pub fn open_viewer(&mut self, name: &OsString) -> Action {
        let names: Vec<OsString> = self
            .listing
            .view()
            .iter()
            .filter(|e| !e.is_dir)
            .map(|e| e.name.clone())
            .collect();
        match crate::viewer::Viewer::open(&names, name) {
            Some(v) => {
                self.viewer = Some(v);
                Action::Redraw
            }
            None => Action::None,
        }
    }

    /// Jump to the filmstrip's `tile`th tile.
    pub fn viewer_go(&mut self, tile: usize) -> Action {
        match self.viewer.as_mut() {
            Some(v) => {
                let index = v.strip_window(STRIP_TILES).start + tile;
                v.go(index);
                Action::Redraw
            }
            None => Action::None,
        }
    }

    /// The video or audio file the viewer is on, which should be
    /// playing in Robin; `None` on a still or with the viewer closed.
    pub fn playing(&self) -> Option<PathBuf> {
        let v = self.viewer.as_ref()?;
        crate::viewer::playable(Path::new(v.current())).then(|| self.dir.join(v.current()))
    }

    /// A transport button: sent on to the player while something plays.
    pub fn viewer_play(&self, cmd: crate::player::Cmd) -> Action {
        match self.playing() {
            Some(_) => Action::Player(cmd),
            None => Action::None,
        }
    }

    /// A viewer key on a playing file, or None for the usual viewer keys
    /// (arrows and h/l still step through the folder).
    fn play_key(&self, text: &str, shift: bool) -> Option<Action> {
        use crate::player::Cmd;
        self.playing()?;
        let cmd = match text {
            " " if !shift => Cmd::Toggle,
            "j" => Cmd::SeekBy(-5.0),
            "k" => Cmd::SeekBy(5.0),
            "," => Cmd::Frame(-1),
            "." => Cmd::Frame(1),
            "m" => Cmd::Mute,
            // Zoom and turn are for stills.
            "+" | "=" | "-" | "0" | "1" | "r" | "R" => return Some(Action::None),
            _ => return None,
        };
        Some(Action::Player(cmd))
    }

    /// Hand the open item to Robin's saved default, else the desktop's
    /// (xdg-open): the top bar's open-with, and the way out for files
    /// Robin can't show or play.
    pub fn viewer_external(&self) -> Action {
        match self.viewer.as_ref() {
            Some(v) => self.open_preferred(&self.dir.join(v.current())),
            None => Action::None,
        }
    }

    /// The error view's [Open with…]: the Open with… chooser for the open
    /// item, as the file menu's Open with… opens it. The top bar's `󰏌`
    /// keeps handing the file to the saved or desktop default app.
    pub fn viewer_choose_app(&self) -> Action {
        match self.viewer.as_ref() {
            Some(v) => Action::ChooseApp(self.dir.join(v.current())),
            None => Action::None,
        }
    }

    /// A drag on the picture moved (`dx`, `dy`) screen pixels.
    pub fn viewer_pan(&mut self, dx: f32, dy: f32) -> Action {
        let (image, view) = self.view_geom.get();
        match self.viewer.as_mut() {
            Some(v) if v.zoomed(image, view) => {
                v.pan_by((dx, dy), image, view);
                Action::Redraw
            }
            _ => Action::None,
        }
    }

    /// The window is now `window` big: keep the pan inside the new
    /// limits, so growing the window never leaves a gap at an edge.
    pub fn viewer_resized(&mut self, window: (f32, f32)) -> Action {
        let (image, _) = self.view_geom.get();
        let Some(v) = self.viewer.as_mut() else {
            return Action::None;
        };
        let view = (
            (window.0 - info_dock(v.info, window.0)).max(1.0),
            window.1.max(1.0),
        );
        self.view_geom.set((image, view));
        let before = v.pan;
        v.pan_by((0.0, 0.0), image, view);
        if v.pan == before {
            Action::None
        } else {
            Action::Redraw
        }
    }

    /// The mouse moved over the viewer: bring the chrome back, or during
    /// a slideshow the control pill.
    pub fn viewer_wake(&mut self) -> Action {
        if let Some(v) = self.viewer.as_mut().filter(|v| v.show.is_some()) {
            return if v.show_controls() {
                Action::Redraw
            } else {
                Action::None
            };
        }
        match self.viewer.as_mut() {
            Some(v) if v.chrome_hidden => {
                v.chrome_hidden = false;
                Action::Redraw
            }
            _ => Action::None,
        }
    }

    /// The chrome's idle timer ran out: hide it again if still zoomed,
    /// or while a video plays. Audio keeps it up, even with cover art.
    pub fn viewer_idle(&mut self) -> Action {
        let (image, view) = self.view_geom.get();
        let playing_video =
            self.playing().as_ref().is_some_and(|path| {
                crate::viewer::media(path) == Some(crate::viewer::Media::Video)
            }) && self
                .transport
                .as_ref()
                .is_some_and(|t| !t.paused && !t.failed && t.video != (0, 0));
        match self.viewer.as_mut() {
            Some(v) if !v.chrome_hidden && (playing_video || v.zoomed(image, view)) => {
                v.chrome_hidden = true;
                Action::Redraw
            }
            _ => Action::None,
        }
    }

    /// A slideshow control: the pill's buttons, the interval popover, and
    /// [Restart] on the end toast.
    pub fn viewer_show(&mut self, cmd: &str) -> Action {
        let dir = self.dir.clone();
        match self.viewer.as_mut() {
            Some(v) => step_action(v.show_command(cmd, &|n| present(&dir, n))),
            None => Action::None,
        }
    }

    /// The slide's time ran out.
    pub fn show_tick(&mut self) -> crate::slideshow::Tick {
        let dir = self.dir.clone();
        match self.viewer.as_mut() {
            Some(v) => v.tick(&|n| present(&dir, n)),
            None => crate::slideshow::Tick::Idle,
        }
    }

    /// The pill's or the "Paused" chip's time ran out.
    pub fn show_idle(&mut self, chip: bool) -> Action {
        let changed = self.viewer.as_mut().is_some_and(|v| {
            if chip {
                v.hide_chip()
            } else {
                v.hide_controls()
            }
        });
        if changed {
            Action::Redraw
        } else {
            Action::None
        }
    }

    /// The eye on LOCATION: show or hide the coordinates. Once revealed,
    /// the setting carries across photos until the viewer closes.
    pub fn toggle_location(&mut self) -> Action {
        match self.viewer.as_mut() {
            Some(v) => {
                v.location_shown = !v.location_shown;
                Action::Redraw
            }
            _ => Action::None,
        }
    }

    /// Close the viewer; the browser's selection lands on the last item
    /// viewed, so Esc after browsing ten photos leaves you on the tenth.
    pub fn close_viewer(&mut self) {
        if let Some(v) = self.viewer.take() {
            self.listing.select_only(v.current().clone());
        }
    }

    /// The item, selection and clipboard summary. Blank when the folder
    /// can't be read: "0 items" would claim it is empty.
    /// The status bar's left side: `Reading…` until the first read lands,
    /// `Reading… 18 240 items` while rows are still being built, then the
    /// usual count and selection.
    pub fn status_line(&self, filling: bool) -> String {
        if !self.loaded {
            return "Reading…".into();
        }
        if filling && self.unreadable.is_none() {
            return format!("Reading… {}", ops::count(self.listing.view().len()));
        }
        self.status_left()
    }

    pub fn status_left(&self) -> String {
        if self.unreadable.is_some() {
            return String::new();
        }
        let n = self.listing.view().len();
        let sel = self.listing.selection().len();
        let searching = !self.listing.query().is_empty();
        let mut left = if searching {
            format!(
                "{} of {}",
                group(n),
                ops::count(self.listing.searchable_count())
            )
        } else {
            ops::count(n)
        };
        let hidden = self.listing.hidden_count();
        if !searching && !self.listing.show_hidden() && hidden > 0 {
            left = format!("{left} · {} hidden", group(hidden));
        }
        if sel > 0 {
            left = format!("{left} · {} selected", group(sel));
        }
        if let Some(clip) = self.clip.clip() {
            let verb = if clip.mode == ops::ClipMode::Cut {
                "cut"
            } else {
                "copied"
            };
            left = format!("{left} · {} {verb}", ops::count(clip.names.len()));
        }
        left
    }

    pub fn new(dir: PathBuf, env: Env) -> Self {
        Self {
            dir,
            listing: Listing::default(),
            clip: Clipboard::default(),
            env,
            dialog: None,
            focus: 0,
            armed: false,
            drag: None,
            mounts: std::sync::Arc::new(crate::mounts::SystemMounts),
            pressed: None,
            ctrl_untoggle: None,
            job_running: false,
            clock: None,
            counts: Default::default(),
            loaded: true,
            read_gen: 0,
            in_flight: None,
            nav: None,
            unreadable: None,
            refresh_due: false,
            trash: TrashInfo::new(),
            grid: false,
            searching: false,
            tile_step: 1,
            compact: false,
            columns: std::cell::Cell::new(1),
            name_budget: std::cell::Cell::new(0),
            viewer: None,
            transport: None,
            view_geom: std::cell::Cell::new(((0.0, 0.0), (0.0, 0.0))),
            trash_asked: false,
            skip_trash_confirm: false,
            dont_ask: false,
            back: Vec::new(),
            forward: Vec::new(),
            gone: None,
            device_menu: None,
            devices: Vec::new(),
            pacer: None,
            select_on_land: None,
            file_menu: None,
            terminal_probe: None,
            kbd: false,
            pane: std::cell::Cell::new(Pane::default()),
            rename: None,
            reveal: RefCell::new(None),
            folder_size: None,
            props_dir: false,
        }
    }

    /// Forget the reread in flight; its result will be dropped.
    pub fn drop_refresh(&mut self) {
        if self.in_flight == Some(ReadKind::Refresh) {
            self.in_flight = None;
            self.read_gen += 1;
        }
    }

    /// The open folder's drive went away. Its listing is kept but not
    /// shown, a reread that would walk up out of it is dropped, and the
    /// viewer closes: the pane says what happened instead.
    pub fn device_gone(&mut self, gone: Gone) {
        self.drop_refresh();
        self.viewer = None;
        self.searching = false;
        // Nothing on the drive can be selected, cut or dragged any more.
        let (key, order) = self.listing.sort();
        let hidden = self.listing.show_hidden();
        self.listing = Listing::default();
        self.listing.set_sort(key, order);
        self.listing.set_show_hidden(hidden);
        self.counts.clear();
        self.gone = Some(gone);
    }

    /// Ask to open `dir`. The current folder stays until the read lands.
    pub fn begin_navigate(&mut self, dir: PathBuf) -> ReadTicket {
        self.begin_navigate_at(dir, std::time::Instant::now())
    }

    /// `begin_navigate` at a given time. A navigation that supersedes one
    /// already shown as pending retargets the breadcrumb right away.
    pub fn begin_navigate_at(&mut self, dir: PathBuf, now: std::time::Instant) -> ReadTicket {
        self.begin_nav(dir, None, now)
    }

    fn begin_nav(
        &mut self,
        dir: PathBuf,
        step: Option<Step>,
        now: std::time::Instant,
    ) -> ReadTicket {
        let shown = self.nav.as_ref().is_some_and(|n| n.shown);
        let ticket = self.ticket(dir.clone(), ReadKind::Navigate);
        self.nav = Some(PendingNav {
            gen: ticket.gen,
            target: dir,
            started: now,
            shown,
            step,
        });
        ticket
    }

    /// Step back or forward through the folder history; `None` when
    /// there is nowhere to go. The stacks only change once the read
    /// lands, so a step that fails or is superseded loses nothing.
    pub fn begin_travel(&mut self, step: Step, now: std::time::Instant) -> Option<ReadTicket> {
        let target = self.history(step).last()?.clone();
        Some(self.begin_nav(target, Some(step), now))
    }

    fn history(&self, step: Step) -> &Vec<PathBuf> {
        match step {
            Step::Back => &self.back,
            Step::Forward => &self.forward,
        }
    }

    /// Whether the back button has somewhere to go.
    pub fn can_back(&self) -> bool {
        !self.back.is_empty()
    }

    /// Whether the forward button has somewhere to go.
    pub fn can_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    /// Whether the up button has somewhere to go: anywhere but `/`.
    pub fn can_up(&self) -> bool {
        self.dir.parent().is_some()
    }

    /// The toolbar's up button: the parent folder, as Backspace does.
    pub fn go_up(&self) -> Action {
        match self.dir.parent() {
            Some(p) => Action::Navigate(p.to_path_buf()),
            None => Action::None,
        }
    }

    /// Record a move from `old` to the open folder in the history.
    /// `step` is the navigation's own step; a refresh that walked up out
    /// of a vanished folder is no navigation and records nothing.
    fn record_move(&mut self, old: PathBuf, kind: ReadKind, step: Option<Step>) {
        if kind == ReadKind::Navigate {
            match step {
                None => {
                    self.back.push(old);
                    self.forward.clear();
                }
                Some(Step::Back) => {
                    if self.back.last() == Some(&self.dir) {
                        self.back.pop();
                    }
                    self.forward.push(old);
                }
                Some(Step::Forward) => {
                    if self.forward.last() == Some(&self.dir) {
                        self.forward.pop();
                    }
                    self.back.push(old);
                }
            }
        }
        // Never offer a step to the folder already open, nor two steps
        // to the same folder in a row.
        for stack in [&mut self.back, &mut self.forward] {
            while stack.last() == Some(&self.dir) {
                stack.pop();
            }
            stack.dedup();
        }
    }

    /// Mark navigation `gen` as pending once it has taken
    /// `NAV_PENDING_AFTER`, if it is still the one in flight; true when
    /// that changed what is shown.
    pub fn tick_nav(&mut self, gen: u64, now: std::time::Instant) -> bool {
        match &mut self.nav {
            Some(n)
                if n.gen == gen
                    && self.read_gen == gen
                    && !n.shown
                    && now.duration_since(n.started) >= NAV_PENDING_AFTER =>
            {
                n.shown = true;
                true
            }
            _ => false,
        }
    }

    /// Whether a navigation's read is still in flight, slow or not.
    pub fn nav_in_flight(&self) -> bool {
        self.nav.is_some()
    }

    /// The folder a navigation in flight is opening, if any.
    pub fn nav_target(&self) -> Option<&Path> {
        self.nav.as_ref().map(|n| n.target.as_path())
    }

    /// Whether a slow navigation is showing its progress bar.
    pub fn nav_pending(&self) -> bool {
        self.nav.as_ref().is_some_and(|n| n.shown)
    }

    /// The folder the breadcrumb names: a slow navigation's target, or the
    /// open folder.
    pub fn crumb_dir(&self) -> &Path {
        match &self.nav {
            Some(n) if n.shown => &n.target,
            _ => &self.dir,
        }
    }

    /// Ask to reread the open folder; `None` while a navigation is in
    /// flight, since its result will replace this folder anyway.
    pub fn begin_refresh(&mut self) -> Option<ReadTicket> {
        // A gone drive keeps its state until something else is opened;
        // a reread would only walk up to the folder it was mounted in.
        if self.in_flight == Some(ReadKind::Navigate) || self.gone.is_some() {
            return None;
        }
        Some(self.ticket(self.dir.clone(), ReadKind::Refresh))
    }

    /// Whether a failed navigation asked for the open folder to be
    /// reread; clears the request.
    pub fn take_refresh_due(&mut self) -> bool {
        std::mem::take(&mut self.refresh_due)
    }

    /// Whether a failed read of `kind` should toast: a reread of a folder
    /// already showing the denied state says it there instead.
    pub fn toasts_failure(&self, kind: ReadKind) -> bool {
        !(kind == ReadKind::Refresh && self.unreadable.is_some())
    }

    /// Whether no read is in flight.
    pub fn idle(&self) -> bool {
        self.in_flight.is_none()
    }

    fn ticket(&mut self, dir: PathBuf, kind: ReadKind) -> ReadTicket {
        self.read_gen += 1;
        self.in_flight = Some(kind);
        let trash = (dir == self.trash_files()).then(|| self.env.home_trash.clone());
        let slow = self.limits_at(&dir).slow;
        ReadTicket {
            gen: self.read_gen,
            kind,
            dir,
            trash,
            slow,
            pace: self.pacer.clone().filter(|_| slow).map(Pace),
        }
    }

    /// What can't be done in `dir`: a phone's or camera's limits, or none.
    pub fn limits_at(&self, dir: &Path) -> crate::devices::Limits {
        crate::devices::limits(&self.devices, dir)
    }

    /// The open folder's limits.
    pub fn limits(&self) -> crate::devices::Limits {
        self.limits_at(&self.dir)
    }

    /// The home trash's files/, the folder the Trash view shows.
    pub fn trash_files(&self) -> PathBuf {
        self.env.home_trash.join("files")
    }

    /// Whether the open folder is the Trash.
    pub fn in_trash(&self) -> bool {
        self.dir == self.trash_files()
    }

    /// Restore the selected trash items to where they came from. Items
    /// with no trashinfo have nowhere to go and stay put.
    pub fn restore_selected(&self) -> Action {
        if !self.in_trash() {
            return Action::None;
        }
        let items: Vec<ops::Trashed> = self
            .names()
            .into_iter()
            .filter_map(|n| {
                let info = self.trash.get(&n)?;
                Some(ops::Trashed {
                    trash: self.env.home_trash.clone(),
                    stored: n,
                    original: info.original.clone(),
                })
            })
            .collect();
        if items.is_empty() {
            return Action::None;
        }
        Action::Run(Job::restore(items))
    }

    /// The banner over the trash list when the selection holds items with
    /// no trashinfo: Restore skips them, so say how to keep them.
    pub fn trash_note(&self) -> String {
        if !self.in_trash() {
            return String::new();
        }
        let lost = self
            .names()
            .iter()
            .filter(|n| !self.trash.contains_key(*n))
            .count();
        match lost {
            0 => String::new(),
            1 => "1 item has no saved location and can't be restored. Drag it out to keep it."
                .into(),
            n => format!(
                "{n} items have no saved location and can't be restored. Drag them out to keep them."
            ),
        }
    }

    /// Empty Trash: ask first, naming how many items go.
    pub fn empty_trash(&self) -> Action {
        let names: Vec<OsString> = self
            .listing
            .entries()
            .iter()
            .map(|e| e.name.clone())
            .collect();
        if !self.in_trash() || names.is_empty() {
            return Action::None;
        }
        Action::Open(Dialog::EmptyTrash(names))
    }

    /// Apply a finished read unless a newer request superseded it.
    pub fn land(&mut self, read: ReadResult) -> Landed {
        if read.gen != self.read_gen {
            return Landed::Stale;
        }
        self.in_flight = None;
        let step = self
            .nav
            .take()
            .filter(|_| read.kind == ReadKind::Navigate)
            .and_then(|n| n.step);
        if read.result.is_ok() {
            self.trash = read.trash.unwrap_or_default();
            self.gone = None;
        }
        let was_loaded = std::mem::replace(&mut self.loaded, true);
        let was_unreadable = self.unreadable.take().is_some();
        if let Err(e) = &read.result {
            if !was_loaded || was_unreadable {
                self.unreadable = Some(e.is_denied());
            }
            if read.kind == ReadKind::Navigate {
                self.refresh_due = true;
            }
            // A history step into a folder that is gone drops that entry,
            // so the button doesn't keep offering it; the next one back
            // (or forward) is still there.
            if let Some(step) = step.filter(|_| e.is_gone()) {
                match step {
                    Step::Back => self.back.pop(),
                    Step::Forward => self.forward.pop(),
                };
            }
        }
        match read.result {
            Ok((dir, snap)) if dir != self.dir => {
                let (key, order) = self.listing.sort();
                let hidden = self.listing.show_hidden();
                let old = std::mem::replace(&mut self.dir, dir);
                self.record_move(old, read.kind, step);
                // A new folder starts unfiltered.
                self.searching = false;
                self.listing = Listing::default();
                self.listing.set_sort(key, order);
                self.listing.set_show_hidden(hidden);
                // Counts from the previous folder must not carry over,
                // even when a child has the same name.
                self.counts.clear();
                self.apply_snapshot(snap);
                // The viewer browses one folder; leaving it closes it.
                self.viewer = None;
                self.rename = None;
                self.file_menu = None;
                Landed::Shown { moved: true }
            }
            Ok((_, snap)) => {
                if was_loaded
                    && !was_unreadable
                    && snap.entries == self.listing.entries()
                    && (!snap.counts_ready || snap.counts == self.counts)
                {
                    return Landed::Unchanged;
                }
                self.apply_snapshot(snap);
                self.prune_viewer();
                if let Some(name) = self.select_on_land.take() {
                    if self.listing.entries().iter().any(|e| e.name == name) {
                        self.listing.select_only(name.clone());
                        *self.reveal.borrow_mut() = Some(name);
                    }
                }
                // The item being renamed went away under the field.
                if self.rename.as_ref().is_some_and(|r| {
                    !r.busy && !self.listing.entries().iter().any(|e| e.name == r.name)
                }) {
                    self.rename = None;
                }
                Landed::Shown { moved: false }
            }
            Err(e) => Landed::Failed(e),
        }
    }

    /// Reread after an outside change, synchronously, through the same
    /// path as the worker: only a gone folder falls back to an ancestor.
    pub fn refresh(&mut self) -> Result<()> {
        let ticket = self.ticket(self.dir.clone(), ReadKind::Refresh);
        match self.land(ticket.perform()) {
            Landed::Failed(e) => Err(e),
            _ => Ok(()),
        }
    }

    /// After a reread: drop viewer items that are gone, closing the
    /// viewer when none are left.
    fn prune_viewer(&mut self) {
        let Some(v) = self.viewer.as_mut() else {
            return;
        };
        let present: std::collections::HashSet<&OsString> =
            self.listing.entries().iter().map(|e| &e.name).collect();
        if !v.retain(|n| present.contains(n)) {
            self.viewer = None;
        }
    }

    pub fn apply_snapshot(&mut self, snap: Snapshot) {
        if !snap.counts_ready {
            // Keep numbers already shown for folders that are still
            // here, so a reread doesn't blank them before the second
            // pass. New folders stay blank, never "0".
            self.counts
                .retain(|name, _| snap.entries.iter().any(|e| e.is_dir && e.name == *name));
        }
        self.listing.set_entries(snap.entries);
        if snap.counts_ready {
            self.counts = snap.counts;
        }
    }

    /// Apply a finished count pass when it still matches the open
    /// folder and the request that listed it. True when the numbers
    /// changed and the window should redraw, keeping scroll.
    pub fn apply_counts(
        &mut self,
        gen: u64,
        dir: &Path,
        counts: std::collections::HashMap<OsString, usize>,
    ) -> bool {
        if gen != self.read_gen || dir != self.dir || self.counts == counts {
            return false;
        }
        self.counts = counts;
        true
    }

    pub fn reload(&mut self) -> Result<()> {
        let snap = Snapshot::read(&self.dir)?;
        self.trash = if self.in_trash() {
            crate::trash::read_all(&self.env.home_trash, None)
        } else {
            TrashInfo::new()
        };
        self.apply_snapshot(snap);
        Ok(())
    }

    /// What an operation acts on: the selection as far as the view
    /// shows it, never a name hidden by the filter or the dotfile toggle.
    fn names(&self) -> Vec<OsString> {
        self.listing.visible_selection()
    }

    fn row_name(&self, index: usize) -> Option<(OsString, bool)> {
        self.listing
            .view()
            .get(index)
            .map(|e| (e.name.clone(), e.is_dir))
    }

    pub fn open_dialog(&mut self, dialog: Dialog) {
        if !matches!(dialog, Dialog::Properties(_)) {
            self.cancel_folder_size();
        }
        self.focus = dialog.default_focus();
        // On by default once the confirm has been answered before.
        self.dont_ask = self.trash_asked;
        self.armed = !matches!(
            dialog,
            Dialog::Delete(_) | Dialog::EmptyTrash(_) | Dialog::ClearThumbs(_)
        );
        self.dialog = Some(dialog);
    }

    /// Del or Shift+Del on the selection.
    pub fn remove(&self, permanent: bool) -> Action {
        let names = self.names();
        if names.is_empty() {
            return Action::None;
        }
        let limits = self.limits();
        // A phone's storages: refused up front with the reason.
        if let Some(why) = limits.remove {
            return Action::Refuse(why);
        }
        // The trash has no trash: Del there deletes for good, and says so.
        if permanent || self.in_trash() {
            return Action::Open(Dialog::Delete(names));
        }
        // Nor does a phone: the no-trash confirm offers Delete permanently.
        if limits.no_trash {
            return Action::Open(Dialog::TrashNo(names));
        }
        match ops::trash_choice(&self.dir, &self.env) {
            TrashChoice::Ask => Action::Open(Dialog::TrashNo(names)),
            // "Don't ask again" was ticked: trash straight away; the
            // toast's Undo is the way back.
            _ if self.skip_trash_confirm => {
                Action::Run(Job::new(JobKind::Trash, &self.dir, names, &self.dir))
            }
            _ => Action::Open(Dialog::Trash(names)),
        }
    }

    /// A button under an empty or error state (DESIGN §3).
    pub fn state_action(&mut self, action: &str) -> Action {
        match action {
            "new-folder" => self.new_folder(),
            "admin" => self.open_as_admin(),
            "back" => match self.dir.parent() {
                Some(p) => Action::Navigate(p.to_path_buf()),
                None => Action::None,
            },
            "home" => match self.env.home.clone() {
                Some(home) => Action::Navigate(home),
                None => Action::None,
            },
            "search-hidden" => {
                if !self.listing.show_hidden() {
                    self.toggle_hidden();
                }
                Action::Redraw
            }
            "clear" => self.clear_search(),
            _ => Action::None,
        }
    }

    /// The empty folder's [New folder]: "New folder", or "New folder 2"
    /// and so on when that is taken, created and selected.
    pub fn new_folder(&mut self) -> Action {
        if self.nav_pending() || self.in_trash() {
            return Action::None;
        }
        let limits = self.limits();
        if let Some(why) = self.read_only_why(&limits).or(limits.write.clone()) {
            return Action::Refuse(why);
        }
        // On a phone, or any gvfs path, every probe and the mkdir are
        // round trips over USB: all of it goes to a worker.
        if limits.slow {
            return Action::MakeFolder(self.dir.clone());
        }
        let Ok(name) = make_folder(&self.dir) else {
            return Action::None;
        };
        let _ = self.refresh();
        self.listing.select_only(name.into());
        Action::Redraw
    }

    /// [Open as admin…]: a second Robin on this folder through pkexec,
    /// which asks for the password itself. Nothing runs until clicked.
    pub fn open_as_admin(&self) -> Action {
        let robin = std::env::current_exe()
            .map(PathBuf::into_os_string)
            .unwrap_or_else(|_| "robin".into());
        Action::Launch(vec!["pkexec".into(), robin, self.dir.clone().into()])
    }

    /// Ctrl+H. Hidden items that disappear leave the selection, so a
    /// later Del can't act on something no longer shown.
    pub fn toggle_hidden(&mut self) {
        let show = !self.listing.show_hidden();
        self.listing.set_show_hidden(show);
        if !show {
            self.listing.drop_unseen();
        }
    }

    /// The view settings worth remembering.
    pub fn prefs(&self) -> crate::prefs::ViewPrefs {
        crate::prefs::ViewPrefs {
            grid: self.grid,
            tile_step: self.tile_step,
            show_hidden: self.listing.show_hidden(),
            trash_asked: self.trash_asked,
            skip_trash_confirm: self.skip_trash_confirm,
        }
    }

    pub fn apply_prefs(&mut self, p: crate::prefs::ViewPrefs) {
        self.grid = p.grid;
        self.tile_step = p.tile_step.min(2);
        self.listing.set_show_hidden(p.show_hidden);
        self.trash_asked = p.trash_asked;
        self.skip_trash_confirm = p.skip_trash_confirm;
    }

    pub fn set_grid(&mut self, grid: bool) -> Action {
        if self.grid == grid {
            return Action::None;
        }
        self.grid = grid;
        Action::Redraw
    }

    /// Ctrl+= and Ctrl+- move between S, M and L, stopping at either end.
    pub fn step_tile(&mut self, by: i32) -> Action {
        let next = (self.tile_step as i32 + by).clamp(0, 2) as usize;
        if next == self.tile_step {
            return Action::None;
        }
        self.tile_step = next;
        Action::Redraw
    }

    pub fn tile(&self) -> f32 {
        TILES[usize::from(self.compact)][self.tile_step]
    }

    /// Fit the grid to a content area `width` wide. True when the
    /// column count changed and the lines must be rebuilt.
    pub fn fit(&self, width: f32) -> bool {
        let columns = fit_columns(width, self.tile());
        self.columns.replace(columns) != columns
    }

    /// Fit the list to a content area `width` wide. True only when the
    /// middle-cut name budget changed, so a resize rebuilds the rows
    /// only when some label would read differently.
    pub fn refit_list(&self, width: f32) -> bool {
        let budget = name_chars(width);
        self.name_budget.replace(budget) != budget
    }

    /// The grid as lines of up to `columns` tiles.
    pub fn grid_lines(&self, rows: &[Row]) -> Vec<GridLine> {
        let columns = self.columns.get().max(1);
        rows.chunks(columns)
            .enumerate()
            .map(|(i, chunk)| {
                let mut line = crate::shots::empty_line();
                line.n = chunk.len() as i32;
                line.first = (i * columns) as i32;
                for (k, row) in chunk.iter().enumerate() {
                    crate::shots::set_cell(
                        &mut line,
                        k,
                        &row.glyph,
                        &row.name,
                        row.role,
                        &row.badge,
                        row.selected || row.drop,
                        false,
                    );
                    let faded = row.hidden || row.cut;
                    match k {
                        0 => line.f0 = faded,
                        1 => line.f1 = faded,
                        2 => line.f2 = faded,
                        3 => line.f3 = faded,
                        4 => line.f4 = faded,
                        _ => line.f5 = faded,
                    }
                }
                line
            })
            .collect()
    }

    pub fn key(&mut self, text: &str, ctrl: bool, shift: bool) -> Action {
        self.key_mods(text, ctrl, shift, false)
    }

    /// A key with its modifiers, Alt included: Alt+Left and Alt+Right
    /// step back and forward through the folder history.
    pub fn key_mods(&mut self, text: &str, ctrl: bool, shift: bool, alt: bool) -> Action {
        self.key_at(text, ctrl, shift, alt, Instant::now())
    }

    /// [`Controller::key_mods`] at a given time, which only the menus'
    /// type-ahead reads.
    pub fn key_at(
        &mut self,
        text: &str,
        ctrl: bool,
        shift: bool,
        alt: bool,
        now: Instant,
    ) -> Action {
        self.kbd = true;
        if self.menu_open() {
            return self.menu_key(text, ctrl, shift, alt, now);
        }
        if self.rename.is_some() {
            // The field has the keys; these arrive only if it lost focus.
            return match text {
                keys::ESCAPE => self.rename_cancel(),
                keys::RETURN => self.rename_commit(),
                _ => Action::None,
            };
        }
        if self.dialog.is_some() {
            return self.dialog_key(text, shift);
        }
        if self.viewer.is_some() {
            if ctrl {
                // Ctrl+R, Ctrl+Q and friends are the app's, not the viewer's.
                return Action::None;
            }
            if text == keys::RETURN || text == keys::F11 {
                return Action::Fullscreen;
            }
            // The slideshow takes its keys first; zoom, turn, I and F
            // pause it and carry on below.
            let dir = self.dir.clone();
            let exists = |n: &OsString| present(&dir, n);
            if let Some(v) = self.viewer.as_mut() {
                if let Some(step) = v.show_key(text, &exists) {
                    return step_action(step);
                }
                if v.show.is_none() && (text == "s" || text == "S") {
                    return step_action(v.start_show(&exists));
                }
            }
            if let Some(action) = self.play_key(text, shift) {
                return action;
            }
            let Some(v) = self.viewer.as_mut() else {
                return Action::None;
            };
            // Shift+Space steps back, as Space steps on.
            let text = if shift && text == " " { "h" } else { text };
            let (image, view) = self.view_geom.get();
            return match v.key(text, image, view) {
                crate::viewer::Step::Ignored => Action::None,
                crate::viewer::Step::Close => {
                    self.close_viewer();
                    Action::Redraw
                }
                _ => Action::Redraw,
            };
        }
        if alt && !ctrl && !shift {
            return match text {
                keys::LEFT => self.side_button(false),
                keys::RIGHT => self.side_button(true),
                _ => Action::None,
            };
        }
        if text == keys::F2 && !ctrl && !alt {
            return self.begin_rename();
        }
        if opens_menu(text, ctrl, shift, alt) {
            return self.open_menu_by_key();
        }
        if let Some(action) = self.search_key(text, ctrl) {
            return action;
        }
        if ctrl {
            if ctrl_letter(text, 'x') {
                self.clip.cut(&self.dir, self.names());
                return Action::Redraw;
            }
            if ctrl_letter(text, 'c') {
                self.clip.copy(&self.dir, self.names());
                return Action::Redraw;
            }
            if ctrl_letter(text, 'v') {
                if self.nav_pending() {
                    return Action::None; // the destination is changing
                }
                return self.clip.paste(&self.dir).map_or(Action::None, Action::Run);
            }
            if ctrl_letter(text, 'h') {
                self.toggle_hidden();
                return Action::Redraw;
            }
            if ctrl_letter(text, 'a') {
                self.listing.select_all();
                return Action::Redraw;
            }
            if shift && ctrl_letter(text, 'n') {
                return self.new_folder();
            }
            match text {
                // Tile size only means something in the grid.
                "=" | "+" if self.grid => return self.step_tile(1),
                "-" | "_" if self.grid => return self.step_tile(-1),
                "1" => return self.set_grid(false),
                "2" => return self.set_grid(true),
                _ => {}
            }
        }
        let columns = if self.grid { self.columns.get() } else { 1 };
        let nav = match text {
            keys::UP => Some(Nav::Up),
            keys::DOWN => Some(Nav::Down),
            keys::LEFT if self.grid => Some(Nav::Left),
            keys::RIGHT if self.grid => Some(Nav::Right),
            keys::HOME => Some(Nav::Home),
            keys::END => Some(Nav::End),
            _ => None,
        };
        if let Some(nav) = nav {
            self.listing.move_cursor(nav, shift, columns);
            return Action::Redraw;
        }
        match text {
            keys::DELETE => self.remove(shift),
            keys::ESCAPE if self.clip.clip().is_some() => {
                self.clip.clear();
                Action::Redraw
            }
            keys::ESCAPE if self.job_running => Action::CancelJob,
            keys::RETURN => match self.listing.cursor().cloned() {
                Some(name) if self.dir.join(&name).is_dir() => {
                    Action::Navigate(self.dir.join(name))
                }
                Some(name) => self.open_item(&name),
                None => Action::None,
            },
            keys::BACKSPACE => self.go_up(),
            _ => Action::None,
        }
    }

    /// Search keys, or None to fall through to the normal ones. Arrows,
    /// Return and Ctrl shortcuts keep working while searching.
    fn search_key(&mut self, text: &str, ctrl: bool) -> Option<Action> {
        let opens = (ctrl && ctrl_letter(text, 'f')) || (!ctrl && text == "/");
        if !self.searching {
            if opens {
                self.searching = true;
                return Some(Action::Redraw);
            }
            return None;
        }
        if ctrl {
            return ctrl_letter(text, 'f').then_some(Action::None);
        }
        match text {
            keys::ESCAPE => {
                self.close_search();
            }
            keys::BACKSPACE => {
                use unicode_segmentation::UnicodeSegmentation;
                // Remove what the user sees as one character (é, a flag).
                let q = self.listing.query();
                let Some((at, _)) = q.grapheme_indices(true).next_back() else {
                    return Some(self.close_search());
                };
                let q = q[..at].to_string();
                self.listing.set_query(&q);
            }
            // No name holds a slash, so "/" is the open key, never text.
            "/" => return Some(Action::None),
            _ if is_typed(text) => {
                let q = format!("{}{text}", self.listing.query());
                self.listing.set_query(&q);
            }
            _ => return None,
        }
        Some(Action::Redraw)
    }

    /// The empty-search state's title and note, when a query is set:
    /// what was searched for, how much, where, and whether hidden files
    /// were left out.
    pub fn no_match_text(&self) -> Option<(String, String)> {
        let query = self.listing.query();
        if query.is_empty() {
            return None;
        }
        let hidden = !self.listing.show_hidden() && self.listing.hidden_count() > 0;
        Some((
            format!("Nothing matches \"{query}\""),
            format!(
                "Searched {} in {}{}",
                ops::count(self.listing.searchable_count()),
                self.short_dir(),
                if hidden {
                    " (hidden files excluded)"
                } else {
                    ""
                }
            ),
        ))
    }

    fn close_search(&mut self) -> Action {
        self.searching = false;
        self.listing.set_query("");
        Action::Redraw
    }

    /// The folder's own name, for the search field's scope label.
    /// The bar's focused label: the viewed file, else the open folder.
    pub fn window_title(&self) -> String {
        if let Some(v) = &self.viewer {
            return v.current().to_string_lossy().into_owned();
        }
        if self.env.home.as_deref() == Some(self.dir.as_path()) {
            return "Home".into();
        }
        self.dir_name()
    }

    pub fn dir_name(&self) -> String {
        self.dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.dir.display().to_string())
    }

    /// Opens the search, as the toolbar button does.
    pub fn open_search(&mut self) -> Action {
        self.searching = true;
        Action::Redraw
    }

    /// The field's clear button: empty the query, keep the field open.
    pub fn clear_search(&mut self) -> Action {
        self.listing.set_query("");
        Action::Redraw
    }

    /// "~/Pictures" for a folder under home, the full path otherwise.
    pub fn short_dir(&self) -> String {
        match self
            .env
            .home
            .as_deref()
            .and_then(|h| self.dir.strip_prefix(h).ok())
        {
            Some(rest) if rest.as_os_str().is_empty() => "~".into(),
            Some(rest) => format!("~/{}", rest.display()),
            None => self.dir.display().to_string(),
        }
    }

    /// A key in a dialog. Tab and Shift+Tab walk the stops in reading
    /// order and wrap ([`Dialog::tab_order`]); Space presses the stop with
    /// the ring; Enter presses it too, unless it is a checkbox, when it
    /// presses the default button; Esc is [Cancel].
    fn dialog_key(&mut self, text: &str, shift: bool) -> Action {
        let order = self
            .dialog
            .as_ref()
            .map_or_else(|| vec![0], Dialog::tab_order);
        let step = |this: &mut Self, forward: bool| {
            this.focus = crate::focus::tab_step(&order, this.focus, forward);
            Action::Redraw
        };
        // ←/→ walk the button row only: never onto a checkbox, and not at
        // all while one has focus.
        let arrow = |this: &mut Self, forward: bool| {
            let at_checkbox = this
                .dialog
                .as_ref()
                .is_some_and(|d| d.is_checkbox(this.focus));
            if at_checkbox {
                return Action::None;
            }
            let row: Vec<i32> = order
                .iter()
                .copied()
                .filter(|&s| !this.dialog.as_ref().is_some_and(|d| d.is_checkbox(s)))
                .collect();
            this.focus = crate::focus::tab_step(&row, this.focus, forward);
            Action::Redraw
        };
        match text {
            keys::TAB if !shift => step(self, true),
            keys::TAB | keys::BACKTAB => step(self, false),
            keys::RIGHT => arrow(self, true),
            keys::LEFT => arrow(self, false),
            keys::RETURN => {
                let at = match &self.dialog {
                    Some(d) if d.is_checkbox(self.focus) || d.is_tip_row(self.focus) => {
                        d.default_focus()
                    }
                    _ => self.focus,
                };
                self.button(at)
            }
            " " if matches!(&self.dialog, Some(d) if d.is_tip_row(self.focus)) => Action::Redraw,
            " " => self.button(self.focus),
            keys::ESCAPE => self.button(0),
            _ if matches!(self.dialog, Some(Dialog::Conflict { .. })) => {
                match text.to_ascii_lowercase().as_str() {
                    "s" => self.button(1),
                    "k" => self.button(2),
                    "r" => self.button(3),
                    "a" => self.button(4),
                    _ => Action::None,
                }
            }
            _ => Action::None,
        }
    }

    /// Close the open dialog and stop a Properties folder-size walk.
    fn close_dialog(&mut self) {
        self.cancel_folder_size();
        self.dialog = None;
    }

    /// The pointer was used: dialogs draw no focus ring until a key
    /// comes next.
    pub fn pointer_used(&mut self) {
        self.kbd = false;
    }

    /// A dialog button: 0 is always Cancel/Close, 1 confirms.
    pub fn button(&mut self, index: i32) -> Action {
        let Some(dialog) = self.dialog.clone() else {
            return Action::None;
        };
        if let Dialog::Conflict { ask, apply_all } = dialog {
            let action = match index {
                0 => None,
                1 => Some(Conflict::Skip),
                2 => Some(Conflict::Rename),
                3 if !ask.prompt.can_replace() => return Action::None,
                3 => Some(Conflict::Replace),
                4 => {
                    self.focus = 4;
                    self.dialog = Some(Dialog::Conflict {
                        ask,
                        apply_all: !apply_all,
                    });
                    return Action::Redraw;
                }
                _ => return Action::None,
            };
            self.close_dialog();
            return Action::Answer(action.map(|action| ConflictChoice { action, apply_all }));
        }
        if index == 0 {
            self.close_dialog();
            return Action::Redraw;
        }
        if index == 2 && matches!(dialog, Dialog::Trash(_)) {
            self.focus = 2;
            self.dont_ask = !self.dont_ask;
            return Action::Redraw;
        }
        if !self.armed {
            return Action::None;
        }
        self.close_dialog();
        match dialog {
            Dialog::Trash(names) => {
                self.trash_asked = true;
                self.skip_trash_confirm = self.dont_ask;
                Action::Run(Job::new(JobKind::Trash, &self.dir, names, &self.dir))
            }
            Dialog::TrashNo(names) | Dialog::Delete(names) => {
                Action::Run(Job::new(JobKind::Delete, &self.dir, names, &self.dir))
            }
            Dialog::EmptyTrash(names) => {
                let mut job = Job::new(JobKind::Delete, &self.dir, names, &self.dir);
                job.empty_trash = true;
                Action::Run(job)
            }
            Dialog::ClearThumbs(cache) => Action::ClearThumbs(cache),
            Dialog::Refused {
                job,
                copy,
                can_copy,
                ..
            } if can_copy => Action::Run(Job::new(JobKind::Copy, &job.src, copy, &job.dest)),
            Dialog::Refused { .. } | Dialog::Conflict { .. } | Dialog::Properties(_) => {
                Action::Redraw
            }
        }
    }

    /// Pointer on row `index`: `kind` 0 down, 1 move, 2 up. `dy` is how many
    /// items the pointer is from the pressed one (rows in the list, row
    /// offset times columns plus tiles across in the grid).
    pub fn pointer(&mut self, index: usize, kind: i32, dy: i32, far: bool, mods: Mods) -> Action {
        match kind {
            0 => {
                self.pressed = Some(index);
                self.ctrl_untoggle = None;
                // Modifier clicks act on press, as in Thunar and Nautilus,
                // so the selection is right before any drag starts.
                if let Some((name, _)) = self.row_name(index) {
                    if mods.ctrl && self.listing.selection().contains(&name) {
                        self.ctrl_untoggle = Some(name);
                    } else if mods.ctrl {
                        self.listing.toggle(name);
                    } else if mods.shift {
                        self.listing.select_range_to(name);
                    } else if !self.listing.selection().contains(&name) {
                        self.listing.select_only(name);
                    }
                }
                Action::Redraw
            }
            1 => {
                let Some(start) = self.pressed else {
                    return Action::None;
                };
                if self.drag.is_none() && !far {
                    return Action::None;
                }
                let names = match &self.drag {
                    Some(d) => d.names.clone(),
                    None => self.names(),
                };
                let at = start as i64 + i64::from(dy);
                let folder = usize::try_from(at).ok().and_then(|t| {
                    let (name, is_dir) = self.row_name(t)?;
                    is_dir.then_some((t, name))
                });
                let mut refused = None;
                let blocked = self.nav_pending();
                let op = folder.as_ref().filter(|_| !blocked).and_then(|(t, name)| {
                    if names.contains(name) {
                        refused = Some(*t);
                        return None;
                    }
                    let dest = self.dir.join(name);
                    let op = ops::drop_op(mods, ops::same_filesystem(&self.dir, &dest))?;
                    match ops::drop_check(op, &self.dir, &names, &dest) {
                        ops::DropCheck::Ok => Some(op),
                        ops::DropCheck::IntoItself => {
                            refused = Some(*t);
                            None
                        }
                        ops::DropCheck::Nothing => None,
                    }
                });
                let next = Drag {
                    names,
                    target: op.and(folder.map(|f| f.0)),
                    op,
                    refused,
                };
                let changed = self.drag.as_ref() != Some(&next);
                self.drag = Some(next);
                if changed {
                    Action::Redraw
                } else {
                    Action::None
                }
            }
            _ => {
                self.pressed = None;
                let untoggle = self.ctrl_untoggle.take();
                let Some(drag) = self.drag.take() else {
                    if let Some(name) = untoggle {
                        self.listing.toggle(name);
                    } else if !far && !mods.ctrl && !mods.shift {
                        if let Some((name, _)) = self.row_name(index) {
                            self.listing.select_only(name);
                        }
                    }
                    return Action::Redraw;
                };
                match (drag.target, drag.op) {
                    (Some(t), Some(op)) if !self.nav_pending() => {
                        let dest = self
                            .dir
                            .join(self.row_name(t).map(|r| r.0).unwrap_or_default());
                        Action::Run(Job::transfer(op, &self.dir, drag.names, &dest))
                    }
                    _ => Action::Redraw,
                }
            }
        }
    }

    pub fn drag_label(&self) -> Option<(String, &'static str)> {
        let drag = self.drag.as_ref()?;
        if self.nav_pending() {
            return Some(("Wait for the folder to open".into(), "󰜺"));
        }
        if drag.refused.is_some() {
            return Some(("Can't drop into itself".into(), "󰜺"));
        }
        let (Some(t), Some(op)) = (drag.target, drag.op) else {
            return Some(("Drop on a folder".into(), "󰆏"));
        };
        let to = self.row_name(t)?.0.to_string_lossy().into_owned();
        let n = ops::count(drag.names.len());
        Some(match op {
            Op::Copy => (format!("Copy {n} to {to}"), "󰆏"),
            Op::Move => (format!("Move {n} to {to}"), "󰪹"),
        })
    }

    /// A finished job: the refused moves come back as a dialog.
    pub fn finish(&mut self, job: &Job, outcome: &Outcome) -> Option<Dialog> {
        // A cut lives until its move fully succeeds; a refused, failed,
        // cancelled or partial move keeps it so the user can try again.
        if job.kind == JobKind::Move
            && !outcome.cancelled
            && outcome.failed.is_empty()
            && outcome.refused.is_empty()
            && outcome.self_merges.is_empty()
            && outcome.done == job.names.len()
        {
            self.clip.cut_moved(job);
        }
        // A copy pasted in place: select it, not the original.
        if job.kind == JobKind::Copy && job.dest == self.dir {
            if let Some(name) = outcome.duplicates.last() {
                self.select_on_land = Some(name.clone());
            }
        }
        if outcome.refused.is_empty() {
            return None;
        }
        let view = refusal_view(&outcome.refused);
        Some(Dialog::Refused {
            job: job.clone(),
            names: outcome.refused.iter().map(|r| r.0.clone()).collect(),
            copy: outcome
                .refused
                .iter()
                .filter(|(n, k)| fsops::refusal(&n.to_string_lossy(), k).can_copy_instead)
                .map(|r| r.0.clone())
                .collect(),
            can_copy: view.can_copy,
        })
    }

    /// A column header click: 0 Name, 1 Size, 2 Type, 3 Modified.
    pub fn sort_by(&mut self, column: i32) -> Action {
        let key = match column {
            0 => SortKey::Name,
            1 => SortKey::Size,
            2 => SortKey::Type,
            3 => SortKey::Date,
            _ => return Action::None,
        };
        self.listing.toggle_sort(key);
        Action::Redraw
    }

    /// (column, descending) for the header arrow.
    pub fn sort_header(&self) -> (i32, bool) {
        let (key, dir) = self.listing.sort();
        let column = match key {
            SortKey::Name => 0,
            SortKey::Size => 1,
            SortKey::Type => 2,
            SortKey::Date => 3,
        };
        (column, dir == SortDir::Desc)
    }

    pub fn rows(&self) -> Vec<Row> {
        let view = self.listing.view();
        self.rows_range(&view, 0, view.len())
    }

    /// Build `view[start..end]` as rows, so the window can fill a large
    /// listing in chunks without stalling the UI thread.
    pub fn rows_range(&self, view: &[&crate::model::Entry], start: usize, end: usize) -> Vec<Row> {
        let end = end.min(view.len());
        let start = start.min(end);
        let now = self
            .clock
            .map_or_else(|| secs(std::time::SystemTime::now()), |c| c.0);
        let offset = |t| {
            self.clock
                .map_or_else(|| crate::model::local_offset(t), |c| c.1)
        };
        let target = self.drag.as_ref().and_then(|d| d.target);
        let refused = self.drag.as_ref().and_then(|d| d.refused);
        let in_trash = self.in_trash();
        let home = self.env.home.as_deref();
        let rows: Vec<Row> = view[start..end]
            .iter()
            .enumerate()
            .map(|(off, e)| {
                let i = start + off;
                Row {
                    glyph: file_icon(e.is_dir, &e.extension()).0.into(),
                    name: e.name.to_string_lossy().as_ref().into(),
                    size: size_line(e.is_dir, e.len, self.counts.get(&e.name).copied()).into(),
                    kind: if e.is_dir {
                        "Folder".into()
                    } else {
                        kind_name(&e.extension())
                    }
                    .into(),
                    modified: crate::model::format_modified(secs(e.mtime), now, offset).into(),
                    selected: self.listing.selection().contains(&e.name),
                    hovered: false,
                    hidden: e.is_hidden(),
                    role: file_icon(e.is_dir, &e.extension()).1,
                    badge: if e.is_dir {
                        SharedString::new()
                    } else {
                        crate::raw::still_badge(Path::new(&e.name))
                            .unwrap_or_default()
                            .into()
                    },
                    cut: self.clip.is_cut(&self.dir, &e.name),
                    drop: target == Some(i),
                    drop_refused: refused == Some(i),
                }
            })
            .collect();
        if !in_trash {
            return rows;
        }
        // Trash columns: Name, Original location, Deleted.
        rows.into_iter()
            .zip(view[start..end].iter())
            .map(|(mut row, e)| {
                let info = self.trash.get(&e.name);
                row.size = SharedString::new();
                row.kind = info
                    .map(|i| crate::trash::location_text(&i.original, home))
                    .unwrap_or_else(|| "Unknown".into())
                    .into();
                row.modified = info
                    .map(|i| crate::trash::deleted_text(&i.deleted))
                    .unwrap_or_default()
                    .into();
                row
            })
            .collect()
    }
}

/// The file menu, inline rename, Properties, and the mouse's side
/// buttons.
impl Controller {
    /// The mouse's back (`forward` false) or forward side button, and
    /// Alt+Left / Alt+Right: the toolbar's history buttons. Nothing
    /// while a dialog, menu, rename or the viewer is up.
    pub fn side_button(&mut self, forward: bool) -> Action {
        if self.dialog.is_some()
            || self.viewer.is_some()
            || self.file_menu.is_some()
            || self.device_menu.is_some()
            || self.rename.is_some()
        {
            return Action::None;
        }
        let can = if forward {
            self.can_forward()
        } else {
            self.can_back()
        };
        if !can {
            return Action::None;
        }
        Action::Travel(if forward { Step::Forward } else { Step::Back })
    }

    /// Why nothing in the open folder can change, if so: a read-only
    /// drive, or a local folder without write permission.
    fn read_only_why(&self, limits: &crate::devices::Limits) -> Option<String> {
        if let Some(why) = &limits.read_only {
            return Some(why.clone());
        }
        if limits.slow || self.in_trash() {
            return None;
        }
        rustix::fs::access(&self.dir, rustix::fs::Access::WRITE_OK)
            .err()
            .map(|_| format!("You don't have permission to change {}", self.dir_name()))
    }

    /// What the file menu greys out for the selection here, and why.
    pub fn file_ctx(&self) -> crate::menus::FileCtx {
        let names = self.names();
        let limits = self.limits();
        let in_trash = self.in_trash();
        let dir = self
            .file_menu
            .as_ref()
            .map(|m| m.target.clone())
            .or_else(|| names.first().cloned())
            .is_some_and(|n| self.entry(&n).is_some_and(|e| e.is_dir));
        let no_trash = !in_trash
            && (limits.no_trash || ops::trash_choice(&self.dir, &self.env) == TrashChoice::Ask);
        let image = self
            .file_menu
            .as_ref()
            .map(|m| m.target.clone())
            .or_else(|| names.first().cloned())
            .is_some_and(|n| {
                matches!(
                    crate::viewer::media(Path::new(&n)),
                    Some(crate::viewer::Media::Image)
                )
            });
        crate::menus::FileCtx {
            count: names.len(),
            dir,
            image,
            can_paste: self.clip.clip().is_some(),
            no_trash,
            in_trash,
            read_only: self.read_only_why(&limits),
            write: limits.write,
            remove: limits.remove,
            rename: limits.rename,
        }
    }

    fn entry(&self, name: &OsString) -> Option<&crate::model::Entry> {
        self.listing.entries().iter().find(|e| &e.name == name)
    }

    /// A right-click on view row `index` at (`x`, `y`): an item not
    /// already selected is selected alone first, then the menu opens.
    /// Nothing is focused in it until the first arrow key.
    pub fn open_file_menu(&mut self, index: usize, x: f32, y: f32) -> Action {
        self.open_file_menu_with(index, (x, y), false)
    }

    fn open_file_menu_with(&mut self, index: usize, at: (f32, f32), by_key: bool) -> Action {
        if self.dialog.is_some()
            || self.viewer.is_some()
            || self.rename.as_ref().is_some_and(|r| r.busy)
        {
            return Action::None;
        }
        if self.rename.is_some() {
            self.rename = None;
        }
        self.device_menu = None;
        let Some((name, _)) = self.row_name(index) else {
            return Action::None;
        };
        if !self.listing.selection().contains(&name) {
            self.listing.select_only(name.clone());
        }
        self.file_menu = Some(FileMenu {
            at,
            target: name.clone(),
            items: Vec::new(),
            acts: Vec::new(),
            subs: Vec::new(),
            nodes: Vec::new(),
            nav: crate::focus::MenuNav::default(),
            opener: crate::focus::Opener::Row(name),
            bg: Vec::new(),
        });
        let lines = crate::menus::file_menu_for(&self.file_ctx(), self.compact);
        if let Some(m) = self.file_menu.as_mut() {
            (m.items, m.acts) = lines.into_iter().unzip();
            m.subs = vec![Vec::new(); m.items.len()];
            m.nodes = crate::menus::nodes(&m.items, &m.subs);
            m.nav = if by_key {
                crate::focus::MenuNav::opened_by_key(&m.nodes)
            } else {
                crate::focus::MenuNav::opened_by_pointer()
            };
        }
        Action::Redraw
    }

    /// Open the menu a pointer-less user can't right-click: the Menu key
    /// or Shift+F10. The item menu opens under the cursor row's name with
    /// its first enabled line focused. With nothing selected the
    /// background menu opens, 8px in from the list's top-left corner.
    fn open_menu_by_key(&mut self) -> Action {
        if self.nav_pending() {
            return Action::None;
        }
        let selected = self.listing.selection();
        let target = self
            .listing
            .cursor()
            .filter(|c| selected.contains(*c))
            .or_else(|| selected.iter().next())
            .cloned();
        let Some(index) =
            target.and_then(|name| self.listing.view().iter().position(|e| e.name == name))
        else {
            let pane = self.pane.get();
            return self.open_background_menu_with((pane.x + 8.0, pane.y + 8.0), true);
        };
        let at = self.row_anchor(index);
        self.open_file_menu_with(index, at, true)
    }

    /// A right-click on empty space at (`x`, `y`): the selection clears and
    /// the background menu opens. Nothing is focused in it until the
    /// first arrow key.
    pub fn open_background_menu(&mut self, x: f32, y: f32) -> Action {
        self.open_background_menu_with((x, y), false)
    }

    fn open_background_menu_with(&mut self, at: (f32, f32), by_key: bool) -> Action {
        if self.dialog.is_some()
            || self.viewer.is_some()
            || self.nav_pending()
            || self.rename.as_ref().is_some_and(|r| r.busy)
        {
            return Action::None;
        }
        self.rename = None;
        self.device_menu = None;
        self.listing.clear_selection();
        let bg = crate::menus::background_menu_for(&self.bg_ctx(), self.compact);
        let items = crate::menus::bg_items(&bg);
        let nodes = crate::menus::bg_focus(&bg);
        self.file_menu = Some(FileMenu {
            at,
            target: OsString::new(),
            acts: vec![None; items.len()],
            subs: vec![Vec::new(); items.len()],
            nav: if by_key {
                crate::focus::MenuNav::opened_by_key(&nodes)
            } else {
                crate::focus::MenuNav::opened_by_pointer()
            },
            nodes,
            items,
            opener: crate::focus::Opener::Window,
            bg,
        });
        Action::Redraw
    }

    /// The terminal "Open terminal here" would start, if there is one.
    pub fn terminal(&self) -> Option<Vec<OsString>> {
        match &self.terminal_probe {
            Some(pinned) => pinned.clone(),
            None => crate::terminal::find(),
        }
    }

    /// The files in `~/Templates`, by name: plain files, not hidden.
    fn templates(&self) -> Vec<OsString> {
        let Some(dir) = self.env.home.as_ref().map(|h| h.join("Templates")) else {
            return Vec::new();
        };
        let mut names: Vec<OsString> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                !e.file_name().to_string_lossy().starts_with('.')
                    && e.file_type().is_ok_and(|t| t.is_file())
            })
            .map(|e| e.file_name())
            .collect();
        names.sort();
        names.truncate(30);
        names
    }

    /// What the background menu ticks and greys out here.
    pub fn bg_ctx(&self) -> crate::menus::BgCtx {
        let limits = self.limits();
        crate::menus::BgCtx {
            can_paste: self.clip.clip().is_some(),
            in_trash: self.in_trash(),
            write: self.read_only_why(&limits).or_else(|| limits.write.clone()),
            grid: self.grid,
            sort: self.listing.sort(),
            folders_first: self.listing.folders_first(),
            show_hidden: self.listing.show_hidden(),
            terminal: self.terminal().is_some(),
            templates: self.templates(),
        }
    }

    /// A line of the background menu was chosen: `path` is the line at
    /// each level, top first. A greyed line does nothing and the menu
    /// stays open, so its tooltip can be read.
    fn bg_pick(&mut self, path: Vec<usize>) -> Action {
        use crate::menus::BgAct;
        let Some(menu) = self.file_menu.as_ref() else {
            return Action::None;
        };
        let Some(node) = crate::menus::bg_find(&menu.bg, &path) else {
            return Action::None;
        };
        let (Some(act), false) = (node.act.clone(), node.item.off) else {
            return Action::MenuFocus;
        };
        if let Some(m) = self.file_menu.take() {
            self.return_focus(&m.opener);
        }
        match act {
            BgAct::NewFolder => self.new_folder(),
            BgAct::NewEmpty => self.new_file(NewFile::Empty),
            BgAct::NewMarkdown => self.new_file(NewFile::Markdown),
            BgAct::NewTemplate(name) => self.new_file(NewFile::Template(name)),
            BgAct::SelectAll => {
                self.listing.select_all();
                Action::Redraw
            }
            BgAct::Paste => match self.clip.paste(&self.dir) {
                Some(job) if !self.nav_pending() => Action::Run(job),
                _ => Action::Redraw,
            },
            BgAct::View(grid) => match self.set_grid(grid) {
                Action::None => Action::Redraw,
                a => a,
            },
            BgAct::SortKey(key) => {
                let (_, dir) = self.listing.sort();
                self.listing.set_sort(key, dir);
                Action::Redraw
            }
            BgAct::SortDir(dir) => {
                let (key, _) = self.listing.sort();
                self.listing.set_sort(key, dir);
                Action::Redraw
            }
            BgAct::FoldersFirst => {
                let on = !self.listing.folders_first();
                self.listing.set_folders_first(on);
                Action::Redraw
            }
            BgAct::ShowHidden => {
                self.toggle_hidden();
                Action::Redraw
            }
            BgAct::OpenTerminal => match self.terminal() {
                Some(argv) => Action::OpenTerminal(argv, self.dir.clone()),
                None => Action::Refuse(crate::menus::NO_TERMINAL.into()),
            },
            BgAct::CopyPath => Action::CopyPaths(vec![self.dir.clone()]),
            BgAct::Properties => {
                self.begin_dir_folder_size();
                Action::Open(Dialog::Properties(self.folder_properties()))
            }
            BgAct::About => Action::About,
        }
    }

    /// A new file in the open folder: "New file", "New file.md" or a copy
    /// of a template, under a free name, created and selected.
    pub fn new_file(&mut self, kind: NewFile) -> Action {
        if self.nav_pending() || self.in_trash() {
            return Action::None;
        }
        let limits = self.limits();
        if let Some(why) = self.read_only_why(&limits).or(limits.write.clone()) {
            return Action::Refuse(why);
        }
        let templates = self.env.home.as_ref().map(|h| h.join("Templates"));
        if limits.slow {
            return Action::MakeFile(self.dir.clone(), kind);
        }
        match make_file(&self.dir, &kind, templates.as_deref()) {
            Ok(name) => {
                let _ = self.refresh();
                self.listing.select_only(name.into());
                Action::Redraw
            }
            Err(e) => Action::Refuse(make_file_failed_text(&self.dir, &e)),
        }
    }

    /// Properties of the open folder itself: Kind, Size (what it holds
    /// directly), Location, Modified, Permissions.
    pub fn folder_properties(&self) -> Props {
        let home = self.env.home.as_deref();
        let offset = |t| {
            self.clock
                .map_or_else(|| crate::model::local_offset(t), |c| c.1)
        };
        let meta = std::fs::metadata(&self.dir).ok();
        let (modified, mode) = meta.as_ref().map_or_else(
            || ("—".to_string(), "—".to_string()),
            |m| {
                use std::os::unix::fs::PermissionsExt;
                (
                    m.modified().map_or_else(
                        |_| "—".into(),
                        |t| crate::model::format_date(secs(t), offset),
                    ),
                    mode_text(m.permissions().mode()),
                )
            },
        );
        let parent = self
            .dir
            .parent()
            .map_or_else(|| "/".to_string(), |p| tilde(p, home));
        let mut facts = vec![PropFact::new("Kind", "Folder")];
        self.push_count_facts(&mut facts);
        facts.extend([
            PropFact::new("Location", parent),
            PropFact::new("Modified", modified),
            PropFact::new("Permissions", mode),
        ]);
        Props {
            title: self.dir_name(),
            glyph: file_icon(true, "").0.into(),
            facts,
        }
    }

    /// Where a menu opened from the keyboard goes for view row `index`:
    /// under the row's name in the list, under the tile's name in the
    /// grid, kept inside the pane.
    pub fn row_anchor(&self, index: usize) -> (f32, f32) {
        let pane = self.pane.get();
        let (x, y) = if self.grid {
            let tile = self.tile();
            let columns = self.columns.get().max(1);
            let line = tile + 60.0;
            let pad = ((pane.width - columns as f32 * tile - (columns as f32 - 1.0) * 8.0) / 2.0)
                .max(16.0);
            (
                pane.x + pad + (index % columns) as f32 * (tile + 8.0),
                pane.y + 8.0 + ((index / columns) + 1) as f32 * line + pane.scroll - 8.0,
            )
        } else {
            let row = if self.compact { 24.0 } else { 30.0 };
            (
                pane.x + 40.0,
                pane.y + (index + 1) as f32 * row + pane.scroll,
            )
        };
        (
            x.clamp(pane.x, (pane.x + pane.width).max(pane.x)),
            y.clamp(pane.y, (pane.y + pane.height).max(pane.y)),
        )
    }

    /// A context menu is open (the item menu or the DEVICES menu).
    pub fn menu_open(&self) -> bool {
        self.file_menu.is_some() || self.device_menu.is_some()
    }

    /// Run `f` on the open menu's focus and lines.
    fn with_menu<R>(
        &mut self,
        f: impl FnOnce(&mut crate::focus::MenuNav, &[crate::focus::Node]) -> R,
    ) -> Option<R> {
        if let Some(m) = self.file_menu.as_mut() {
            return Some(f(&mut m.nav, &m.nodes));
        }
        if let Some(m) = self.device_menu.as_mut() {
            return Some(f(&mut m.nav, &m.nodes));
        }
        None
    }

    /// The open menu's focus: the focused line at each level.
    pub fn menu_focus(&self) -> Option<&crate::focus::MenuNav> {
        self.file_menu
            .as_ref()
            .map(|m| &m.nav)
            .or_else(|| self.device_menu.as_ref().map(|m| &m.nav))
    }

    /// A key while a context menu is open. Every key is the menu's: the
    /// list behind it doesn't move, and Tab is handled (and does nothing).
    fn menu_key(&mut self, text: &str, ctrl: bool, shift: bool, alt: bool, now: Instant) -> Action {
        // The key that opens the menu closes it again.
        if opens_menu(text, ctrl, shift, alt) {
            return self.close_menu();
        }
        let Some(key) = crate::focus::MenuKey::parse(text, ctrl, alt) else {
            return Action::None;
        };
        let step = self
            .with_menu(|nav, nodes| nav.key(key, nodes, now))
            .unwrap_or(crate::focus::Step::Idle);
        self.menu_step(step)
    }

    /// What a step in the focus model means for the open menu.
    fn menu_step(&mut self, step: crate::focus::Step) -> Action {
        use crate::focus::Step;
        match step {
            Step::Idle | Step::Moved => Action::MenuFocus,
            Step::Close => self.close_menu(),
            Step::Pick(path) => {
                let line = path.first().copied().unwrap_or(0);
                if self.file_menu.as_ref().is_some_and(|m| !m.bg.is_empty()) {
                    return self.bg_pick(path);
                }
                if path.len() > 1 {
                    // Only the background menu has submenus; the item
                    // menu and the DEVICES menu have none.
                    return Action::MenuFocus;
                }
                if self.file_menu.is_some() {
                    return match self.file_menu_pick(line) {
                        Action::None => Action::MenuFocus,
                        a => a,
                    };
                }
                if let Some(m) = self.device_menu.take() {
                    self.return_focus(&m.opener);
                    return Action::DevicePick(line);
                }
                Action::None
            }
        }
    }

    /// The pointer is over (`over`) or has left line `line` of the open
    /// menu's `level`: hover moves the one highlight.
    pub fn menu_hover(&mut self, level: usize, line: usize, over: bool) -> Action {
        let step = self
            .with_menu(|nav, nodes| {
                if over {
                    nav.hover(level, line, nodes)
                } else {
                    nav.leave(level, line)
                }
            })
            .unwrap_or(crate::focus::Step::Idle);
        match step {
            crate::focus::Step::Moved => Action::MenuFocus,
            _ => Action::None,
        }
    }

    /// A click on `line` of the open menu's `level`: a plain line is
    /// picked, a submenu line opens its submenu.
    pub fn menu_click(&mut self, level: usize, line: usize) -> Action {
        let step = self
            .with_menu(|nav, nodes| nav.click(level, line, nodes))
            .unwrap_or(crate::focus::Step::Idle);
        self.menu_step(step)
    }

    /// Close whichever context menu is open and put focus back where it
    /// was before the menu opened.
    pub fn close_menu(&mut self) -> Action {
        let opener = match (self.file_menu.take(), self.device_menu.take()) {
            (Some(m), _) => m.opener,
            (None, Some(m)) => m.opener,
            (None, None) => return Action::None,
        };
        self.return_focus(&opener);
        Action::Redraw
    }

    /// Give focus back to what opened a menu. The list's cursor can't
    /// have moved while the menu was up, so this only has work to do if
    /// the opener's row is still there and the cursor isn't on it.
    pub fn return_focus(&mut self, opener: &crate::focus::Opener) {
        if let crate::focus::Opener::Row(name) = opener {
            if self.listing.cursor() != Some(name) {
                self.listing.set_cursor(name);
            }
        }
    }

    pub fn close_file_menu(&mut self) -> Action {
        if self.file_menu.is_none() {
            return Action::None;
        }
        self.close_menu()
    }

    /// A click on file-menu line `line`. A greyed line does nothing and
    /// the menu stays open, so its tooltip can be read.
    pub fn file_menu_pick(&mut self, line: usize) -> Action {
        use crate::menus::FileAct;
        let Some(menu) = self.file_menu.as_ref() else {
            return Action::None;
        };
        // A line with a submenu opens it instead.
        if menu.nodes.get(line).is_some_and(|n| !n.kids.is_empty()) {
            return self.menu_click(0, line);
        }
        if !menu.bg.is_empty() {
            return self.bg_pick(vec![line]);
        }
        let (Some(Some(act)), Some(item)) = (menu.acts.get(line), menu.items.get(line)) else {
            return Action::None;
        };
        if item.off {
            return Action::None;
        }
        let (act, target) = (*act, menu.target.clone());
        if let Some(m) = self.file_menu.take() {
            self.return_focus(&m.opener);
        }
        match act {
            FileAct::Open => self.open_item(&target),
            FileAct::OpenWith => Action::ChooseApp(self.dir.join(&target)),
            FileAct::Wallpaper => Action::Launch(crate::delegate::argv(
                crate::delegate::Handoff::Wallpaper,
                &self.dir.join(&target),
            )),
            FileAct::Annotate => Action::Launch(crate::delegate::argv(
                crate::delegate::Handoff::Annotate,
                &self.dir.join(&target),
            )),
            FileAct::Share => Action::Launch(crate::delegate::argv(
                crate::delegate::Handoff::Share,
                &self.dir.join(&target),
            )),
            FileAct::Cut => {
                self.clip.cut(&self.dir, self.names());
                Action::Redraw
            }
            FileAct::Copy => {
                self.clip.copy(&self.dir, self.names());
                Action::Redraw
            }
            FileAct::Paste => match self.clip.paste(&self.dir) {
                Some(job) if !self.nav_pending() => Action::Run(job),
                _ => Action::Redraw,
            },
            FileAct::Rename => self.begin_rename(),
            FileAct::Remove => match self.remove(false) {
                Action::None => Action::Redraw,
                a => a,
            },
            FileAct::CopyPath => {
                Action::CopyPaths(self.names().iter().map(|n| self.dir.join(n)).collect())
            }
            FileAct::Properties => {
                self.begin_folder_size();
                Action::Open(Dialog::Properties(self.properties()))
            }
        }
    }

    /// Open one item: a folder in Robin, media in the viewer, anything
    /// else in the desktop's default app (as Open with… does).
    pub fn open_item(&mut self, name: &OsString) -> Action {
        let path = self.dir.join(name);
        if self.entry(name).is_some_and(|e| e.is_dir) {
            return Action::Navigate(path);
        }
        match self.open_viewer(name) {
            Action::None => self.open_preferred(&path),
            a => a,
        }
    }

    /// How a double-click or the viewer's open-with button starts a
    /// file Robin doesn't view: Robin's saved default, else the
    /// desktop's, else `xdg-open`. A terminal app with no terminal is
    /// a danger toast, not a silent fallback.
    fn open_preferred(&self, path: &Path) -> Action {
        match crate::apps::preferred_argv(&self.env.apps, path) {
            Ok(Some(argv)) => Action::Launch(argv),
            Ok(None) => Action::Launch(open_argv(path)),
            Err((app, why)) => Action::Danger(open_with::failed_text(
                &path.file_name().unwrap_or_default().to_string_lossy(),
                &app,
                &why,
            )),
        }
    }

    /// Why the selection can't be renamed here, if it can't.
    fn rename_refusal(&self, names: &[OsString]) -> Option<String> {
        if names.len() > 1 {
            return Some("Select one item to rename".into());
        }
        if self.in_trash() {
            return Some("Restore it from the Trash first".into());
        }
        let limits = self.limits();
        limits
            .rename
            .clone()
            .or_else(|| self.read_only_why(&limits))
    }

    /// F2 or the menu's Rename: the name cell becomes a field with the
    /// name selected, extension excluded. From the keyboard a refusal
    /// is a toast; in the menu the line is greyed instead.
    pub fn begin_rename(&mut self) -> Action {
        if self.nav_pending() || self.dialog.is_some() || self.viewer.is_some() {
            return Action::None;
        }
        let names = self.names();
        let Some(name) = names.first().cloned() else {
            return Action::None;
        };
        if let Some(why) = self.rename_refusal(&names) {
            return Action::Refuse(why);
        }
        let dir = self.entry(&name).is_some_and(|e| e.is_dir);
        self.rename = Some(RenameEdit {
            text: name.to_string_lossy().into_owned(),
            name: name.clone(),
            dir,
            error: None,
            busy: false,
        });
        *self.reveal.borrow_mut() = Some(name);
        Action::Redraw
    }

    /// Byte length of the part of the name pre-selected in the field.
    pub fn rename_stem(&self) -> usize {
        self.rename
            .as_ref()
            .map_or(0, |r| crate::rename::stem_len(&r.text, r.dir))
    }

    fn rename_problem(&self, r: &RenameEdit) -> Option<String> {
        crate::rename::check(&r.text, &r.name, |n| {
            self.listing
                .entries()
                .iter()
                .find(|e| e.name == n)
                .map(|e| e.is_dir)
        })
        .err()
        .map(|p| p.text())
    }

    /// The field's text changed: checked as it is typed, so a clash or a
    /// bad character shows before Enter.
    pub fn rename_edited(&mut self, text: &str) -> Action {
        let Some(mut r) = self.rename.clone() else {
            return Action::None;
        };
        if r.busy {
            return Action::None;
        }
        r.text = text.into();
        r.error = self.rename_problem(&r);
        self.rename = Some(r);
        Action::RenameUi
    }

    /// Enter: rename, unless the name is invalid or taken (then the
    /// field stays with the reason under it) or unchanged (then the
    /// field just closes).
    pub fn rename_commit(&mut self) -> Action {
        let Some(mut r) = self.rename.clone() else {
            return Action::None;
        };
        if r.busy {
            return Action::None;
        }
        if r.text.as_str() == r.name.to_string_lossy() {
            self.rename = None;
            return Action::Redraw;
        }
        r.error = self.rename_problem(&r);
        if r.error.is_some() {
            self.rename = Some(r);
            return Action::RenameUi;
        }
        r.busy = true;
        let action = Action::Rename {
            dir: self.dir.clone(),
            from: r.name.clone(),
            to: r.text.clone().into(),
        };
        self.rename = Some(r);
        action
    }

    /// Esc: the field closes and the name stays.
    pub fn rename_cancel(&mut self) -> Action {
        match &self.rename {
            Some(r) if !r.busy => {
                self.rename = None;
                Action::Redraw
            }
            _ => Action::None,
        }
    }

    /// A click elsewhere took the focus: a valid, changed name is saved,
    /// anything else is dropped as Esc would.
    pub fn rename_blur(&mut self) -> Action {
        let Some(r) = self.rename.clone() else {
            return Action::None;
        };
        if r.busy {
            return Action::None;
        }
        if self.rename_problem(&r).is_none() && r.text.as_str() != r.name.to_string_lossy() {
            return self.rename_commit();
        }
        self.rename_cancel()
    }

    /// The worker's answer. Done: the item takes its new name in place,
    /// stays selected and in view, and a reread confirms it. Refused or
    /// taken: the field stays open with the reason under it.
    pub fn rename_landed(
        &mut self,
        dir: &Path,
        from: &OsString,
        to: &OsString,
        got: std::result::Result<crate::rename::How, crate::rename::Failure>,
    ) -> Action {
        let ours = self.dir == dir && self.rename.as_ref().is_some_and(|r| &r.name == from);
        match got {
            Ok(_) => {
                if !ours {
                    return Action::Reread;
                }
                self.rename = None;
                let mut entries = self.listing.entries().to_vec();
                if let Some(e) = entries.iter_mut().find(|e| &e.name == from) {
                    e.name = to.clone();
                }
                self.listing.set_entries(entries);
                if let Some(n) = self.counts.remove(from) {
                    self.counts.insert(to.clone(), n);
                }
                self.listing.select_only(to.clone());
                self.select_on_land = Some(to.clone());
                *self.reveal.borrow_mut() = Some(to.clone());
                Action::Reread
            }
            // The item now only exists under the hidden name: the edit's
            // row is gone, so say where it is in a toast that stays.
            Err(crate::rename::Failure::Stranded { hidden }) => {
                if ours {
                    self.rename = None;
                }
                Action::Stranded(hidden)
            }
            Err(f) => {
                if !ours {
                    return Action::None;
                }
                let text = self.rename_failure_text(to, &f);
                if let Some(r) = self.rename.as_mut() {
                    r.busy = false;
                    r.error = Some(text);
                }
                Action::RenameUi
            }
        }
    }

    /// The inline reason a rename didn't happen.
    pub fn rename_failure_text(&self, to: &OsString, f: &crate::rename::Failure) -> String {
        use crate::rename::Failure;
        let name = to.to_string_lossy();
        match f {
            Failure::Taken { dir } => crate::rename::taken_text(&name, *dir),
            Failure::Invalid => "That name can't be used".into(),
            Failure::Gone => "It is no longer here".into(),
            Failure::Refused(_) => match crate::devices::device_of(&self.devices, &self.dir) {
                Some(d) if d.media() => format!("{} doesn't allow renaming here", d.name()),
                Some(d) if d.read_only => format!("{} is read-only", d.name()),
                _ if crate::devices::gvfs_media_root(&self.dir).is_some() => {
                    "The phone doesn't allow renaming here".into()
                }
                _ => "You don't have permission to rename it".into(),
            },
            Failure::Io(e) => format!("Couldn't rename: {}", std::io::Error::from(*e)),
            Failure::Stranded { hidden } => stranded_text(hidden),
        }
    }

    /// The Properties dialog for the selection.
    pub fn properties(&self) -> Props {
        if self.props_dir {
            return self.folder_properties();
        }
        let names = self.names();
        let home = self.env.home.as_deref();
        let offset = |t| {
            self.clock
                .map_or_else(|| crate::model::local_offset(t), |c| c.1)
        };
        let entries: Vec<&crate::model::Entry> =
            names.iter().filter_map(|n| self.entry(n)).collect();
        let location = PropFact::new("Location", tilde(&self.dir, home));
        if let [e] = entries.as_slice() {
            let ext = e.extension();
            let kind = if e.is_symlink {
                "Link".to_string()
            } else if e.is_dir {
                "Folder".to_string()
            } else {
                kind_name(&ext)
            };
            let mut facts = vec![PropFact::new("Kind", kind)];
            self.push_size_facts(&mut facts, entries.as_slice());
            facts.extend([
                location,
                PropFact::new("Modified", crate::model::format_date(secs(e.mtime), offset)),
                PropFact::new("Permissions", mode_text(e.mode)),
            ]);
            return Props {
                title: e.name.to_string_lossy().into_owned(),
                glyph: file_icon(e.is_dir, &ext).0.into(),
                facts,
            };
        }
        let folders = entries.iter().filter(|e| e.is_dir && !e.is_symlink).count();
        let files = entries.len() - folders;
        let plural = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
        let kind = match (files, folders) {
            (_, 0) => plural(files, "file"),
            (0, _) => plural(folders, "folder"),
            _ => format!("{}, {}", plural(files, "file"), plural(folders, "folder")),
        };
        let newest = entries.iter().map(|e| secs(e.mtime)).max().unwrap_or(0);
        let modes: std::collections::BTreeSet<String> =
            entries.iter().map(|e| mode_text(e.mode)).collect();
        let mut facts = vec![PropFact::new("Kind", kind)];
        self.push_size_facts(&mut facts, entries.as_slice());
        facts.extend([
            location,
            PropFact::new(
                "Modified",
                format!("newest {}", crate::model::format_date(newest, offset)),
            ),
            PropFact::new(
                "Permissions",
                if modes.len() == 1 {
                    modes.into_iter().next().unwrap_or_default()
                } else {
                    "Mixed".into()
                },
            ),
        ]);
        Props {
            title: ops::count(entries.len()),
            glyph: if folders == entries.len() {
                "󰉋".into()
            } else {
                "󰈔".into()
            },
            facts,
        }
    }

    /// True when the selection includes a real folder that needs a walk.
    fn needs_folder_size(entries: &[&crate::model::Entry]) -> bool {
        entries.iter().any(|e| e.is_dir && !e.is_symlink)
    }

    fn size_roots(&self, entries: &[&crate::model::Entry]) -> Vec<crate::foldersize::Root> {
        entries
            .iter()
            .map(|e| {
                let path = self.dir.join(&e.name);
                if e.is_dir && !e.is_symlink {
                    crate::foldersize::Root::Dir(path)
                } else {
                    crate::foldersize::Root::File(path)
                }
            })
            .collect()
    }

    /// Start a folder-size walk for the current selection, or clear one
    /// when there is no folder to count. Nothing is cached: each open
    /// starts again.
    pub fn begin_folder_size(&mut self) {
        let (needs, roots) = {
            let entries: Vec<&crate::model::Entry> =
                self.names().iter().filter_map(|n| self.entry(n)).collect();
            (Self::needs_folder_size(&entries), self.size_roots(&entries))
        };
        if !needs {
            self.cancel_folder_size();
            return;
        }
        let gen = self
            .folder_size
            .as_ref()
            .map(|s| s.gen)
            .unwrap_or(0)
            .wrapping_add(1);
        self.cancel_folder_size();
        self.folder_size = Some(FolderSizeState {
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            gen,
            progress: crate::foldersize::Progress::counting(),
            roots,
        });
    }

    /// Run the current walk on this thread, for tests and a last-ditch
    /// check of the finished Size and Contents rows.
    #[cfg(test)]
    pub fn run_folder_size_now(&mut self) {
        let Some(s) = &self.folder_size else {
            return;
        };
        let (gen, cancel, roots) = (s.gen, s.cancel.clone(), s.roots.clone());
        let progress = crate::foldersize::count(&roots, &cancel, |_| {});
        let _ = self.apply_folder_size(gen, progress);
    }

    /// Start a folder-size walk for the open folder itself (the
    /// background menu's Properties), not the selection.
    pub fn begin_dir_folder_size(&mut self) {
        let gen = self
            .folder_size
            .as_ref()
            .map(|s| s.gen)
            .unwrap_or(0)
            .wrapping_add(1);
        self.cancel_folder_size();
        self.props_dir = true;
        self.folder_size = Some(FolderSizeState {
            cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            gen,
            progress: crate::foldersize::Progress::counting(),
            roots: vec![crate::foldersize::Root::Dir(self.dir.clone())],
        });
    }

    fn cancel_folder_size(&mut self) {
        if let Some(s) = &self.folder_size {
            s.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.folder_size = None;
        self.props_dir = false;
    }

    /// Apply a progress update from the worker. False when the dialog
    /// has closed or a newer walk has started.
    fn apply_folder_size(&mut self, gen: u64, progress: crate::foldersize::Progress) -> bool {
        let Some(s) = self.folder_size.as_mut() else {
            return false;
        };
        if s.gen != gen || !matches!(self.dialog, Some(Dialog::Properties(_))) {
            return false;
        }
        s.progress = progress;
        let props = self.properties();
        self.dialog = Some(Dialog::Properties(props));
        true
    }

    fn push_size_facts(&self, facts: &mut Vec<PropFact>, entries: &[&crate::model::Entry]) {
        if !Self::needs_folder_size(entries) {
            let bytes: u64 = entries.iter().map(|e| e.len).sum();
            let value = crate::foldersize::size_with_bytes(bytes);
            facts.push(PropFact::new("Size", value));
            return;
        }
        self.push_count_facts(facts);
    }

    /// The Size row, and once it is done the Contents and unreadable
    /// rows, from the running or finished folder-size walk.
    fn push_count_facts(&self, facts: &mut Vec<PropFact>) {
        let progress = self
            .folder_size
            .as_ref()
            .map(|s| s.progress.clone())
            .unwrap_or_else(crate::foldersize::Progress::counting);
        let (value, suffix) = progress.size_line();
        facts.push(PropFact::new("Size", value).with_suffix(suffix));
        if progress.done {
            facts.push(PropFact::new("Contents", progress.contents_line()));
            if let Some((value, tip)) = progress.unread_line(|p| tilde(p, self.env.home.as_deref()))
            {
                facts.push(PropFact::muted_note(value, tip));
            }
        }
    }
}

/// The list or grid scroll offset (`viewport-y`, 0 or negative) that
/// shows an item whose top is `top` and height `h` in a view `view_h`
/// tall, moving as little as possible.
pub fn scroll_to_show(scroll: f32, view_h: f32, top: f32, h: f32) -> f32 {
    let shown_top = -scroll;
    if top < shown_top {
        -top
    } else if top + h > shown_top + view_h && view_h > 0.0 {
        -(top + h - view_h)
    } else {
        scroll
    }
}

/// The move-refused dialog's contents for every refused item. One item
/// reads as before; several get a "Can't move N items" title with each
/// item's reason as a heading over its blocking paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusalView {
    pub title: String,
    /// (path, note, heading) rows.
    pub lines: Vec<(String, String, bool)>,
    pub can_copy: bool,
    /// Set when only some items can be copied: says which stay behind.
    pub body: String,
    pub dismiss: &'static str,
    pub notes: usize,
    pub items: usize,
}

pub fn refusal_view(refused: &[(OsString, Vec<KeptEntry>)]) -> RefusalView {
    let parts: Vec<fsops::Refusal> = refused
        .iter()
        .map(|(n, k)| fsops::refusal(&n.to_string_lossy(), k))
        .collect();
    let can_copy = parts.iter().any(|r| r.can_copy_instead);
    let stuck: Vec<String> = refused
        .iter()
        .zip(&parts)
        .filter(|(_, r)| !r.can_copy_instead)
        .map(|((n, _), _)| n.to_string_lossy().into_owned())
        .collect();
    let body = if can_copy && !stuck.is_empty() {
        let n = parts.len() - stuck.len();
        format!(
            "Robin can copy the other {} there instead. {} can't be read, so {} not be copied either.",
            ops::count(n),
            stuck.join(", "),
            if stuck.len() == 1 { "it will" } else { "they will" },
        )
    } else {
        String::new()
    };
    let rows = |r: &fsops::Refusal| {
        r.lines
            .iter()
            .map(|l| (l.path.clone(), l.note.clone().unwrap_or_default(), false))
            .collect::<Vec<_>>()
    };
    if let [one] = parts.as_slice() {
        return RefusalView {
            title: one.title.clone(),
            lines: rows(one),
            can_copy,
            body,
            dismiss: one.dismiss_label,
            notes: one.note_count(),
            items: 1,
        };
    }
    let mut lines = Vec::new();
    let mut notes = 0;
    for r in &parts {
        let head = r.title.strip_prefix("Can't move ").unwrap_or(&r.title);
        lines.push((head.to_string(), String::new(), true));
        lines.extend(rows(r));
        notes += r.note_count();
    }
    RefusalView {
        title: format!("Can't move {}", ops::count(parts.len())),
        lines,
        can_copy,
        body,
        dismiss: if can_copy { "Cancel" } else { "Close" },
        notes,
        items: parts.len(),
    }
}

fn secs(t: std::time::SystemTime) -> i64 {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

fn human(n: u64) -> String {
    crate::foldersize::human_size(n)
}

/// The names line under a confirm title: up to five, then "and N more".
pub fn names_text(names: &[OsString]) -> String {
    let mut lines: Vec<String> = names
        .iter()
        .take(5)
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    if names.len() > 5 {
        lines.push(format!("and {} more", names.len() - 5));
    }
    lines.join("\n")
}

fn noun(names: &[OsString]) -> String {
    match names {
        [one] => format!("“{}”", one.to_string_lossy()),
        _ => ops::count(names.len()),
    }
}

// ---- window binding -------------------------------------------------------

struct State {
    ctl: Controller,
    queue: VecDeque<Job>,
    cancel: Option<Arc<Cancel>>,
    undo: Vec<Trashed>,
    /// Where the waiting job thread's conflict answer goes.
    reply: Option<mpsc::Sender<Option<ConflictChoice>>>,
    /// The toast showing now, and any sticky toasts parked under it.
    toasts: ToastStack,
    arm_timer: slint::Timer,
    /// Hides the viewer's chrome again after the mouse stops, when zoomed.
    chrome_timer: slint::Timer,
    /// The slideshow's timers and what they were armed for.
    show: ShowClock,
    /// Keeps the screen awake while a slideshow plays (src/awake.rs).
    awake: RefCell<crate::awake::Keeper>,
    /// Live refresh: the watch on `ctl.dir`, its debounce and poll timer.
    watch: Option<crate::watch::Watch>,
    /// Set while the open folder can't be watched.
    fallback: Option<crate::watch::Fallback>,
    debounce: crate::model::Debounce,
    watch_timer: slint::Timer,
    /// The theme now on the window; compared against the document on
    /// every reload so an unchanged theme never restarts the crossfade.
    theme: crate::theme::Theme,
    /// Live theme follow: the watch on R2-D2's state directory, where
    /// `theme.json` lands when a live config sync selects a theme.
    theme_watch: Option<crate::watch::Watch>,
    /// Next slow reread of the theme document when it can't be watched.
    theme_poll: std::time::Instant,
    /// The last reread error shown, so it isn't repeated every tick.
    read_error: Option<String>,
    /// Paths another app dropped on the window, each with the folder that
    /// was open when it arrived.
    /// `None` while a navigation is in flight: resolved when it lands.
    dropped: Rc<RefCell<Vec<DroppedPath>>>,
    /// The open folder as the drop handler sees it; `None` while a
    /// navigation is in flight.
    drop_dest: Rc<RefCell<Option<PathBuf>>>,
    /// A drop held by a dialog or an in-flight navigation, and the toast
    /// generation of the 2s "waiting" notice if that is what is showing.
    drop_wait: Option<DropWait>,
    drop_wait_toast_gen: u64,
    /// The sidebar rows and status-right, as the last side job read them.
    side: crate::sidebar::SideData,
    side_gate: crate::sidebar::SideGate,
    /// Statistics: the latest report, and the newest scan's number so an
    /// older scan landing late is dropped.
    stats: Option<crate::stats::Report>,
    stats_gen: u64,
    stats_at: i64,
    /// The scan in flight, if any: a second open reuses it instead of
    /// starting another walk.
    stats_scan: Option<crate::stats::ScanCtl>,
    stats_tick: Option<slint::Timer>,
    /// statvfs with a timeout, shared by every side job.
    probe: Arc<crate::sidebar::SpaceProbe>,
    /// Where view settings are remembered, and what was last written.
    prefs_path: Option<PathBuf>,
    prefs_saved: std::cell::Cell<crate::prefs::ViewPrefs>,
    /// Decoded viewer images and filmstrip thumbnails, by path.
    pics: RefCell<Pics>,
    /// The browser grid's thumbnails from the thumbnail cache.
    grid_thumbs: RefCell<crate::gridthumbs::GridThumbs>,
    /// The video or audio file playing in the viewer.
    play: RefCell<Option<Playback>>,
    /// Where partly played files were left, in Robin's cache.
    positions: RefCell<crate::player::Positions>,
    /// Rows already built for the current listing, filled in chunks so a
    /// 100k-entry folder doesn't stall the UI thread, flash an empty pane,
    /// or drop the scroll position and selection.
    rows_fill: RefCell<RowsFill>,
    files_model: RefCell<Option<Rc<VecModel<Row>>>>,
    labels_model: RefCell<Option<Rc<VecModel<SharedString>>>>,
    marks_model: RefCell<Option<Rc<VecModel<Mark>>>>,
    grid_model: RefCell<Option<Rc<VecModel<GridLine>>>>,
    row_fill_queued: std::cell::Cell<bool>,
    /// Held for the process lifetime so a second launch can forward.
    lock: Option<crate::instance::Lock>,
    /// A file to select or open once the folder has listed.
    pending: Option<Pending>,
    /// The About dialog is open.
    about: bool,
    text_scale: f32,
    reduce_motion: bool,
    desktop_poll: std::time::Instant,
    /// The job on the job thread, so eject can tell whether it writes to
    /// (or reads from) the drive.
    running: Option<Job>,
    dev: Devices,
    /// The Open with… dialog, while it is open.
    open_with: Option<open_with::OpenWith>,
    /// The item whose name the rename field was last filled with, so
    /// a redraw doesn't overwrite what is being typed.
    rename_shown: RefCell<Option<OsString>>,
}

/// Removable drives as the window knows them (DESIGN §2 DEVICES).
#[derive(Default)]
struct Devices {
    /// UDisks2, a fake, or none (mountinfo only: no hotplug, no eject).
    backend: Option<Arc<dyn crate::devices::DeviceBackend>>,
    /// The last listing; `None` until the first one lands, so drives
    /// already plugged in at startup don't toast.
    drives: Option<Vec<crate::devices::Drive>>,
    /// Ejected drives that stay listed (a card reader can't power off):
    /// their rows stay hidden until they are pulled out.
    hidden: std::collections::HashSet<String>,
    /// Ids with a mount or eject on a worker, so a second click waits.
    busy: std::collections::HashSet<String>,
    /// The filesystems of the drive being ejected: their mounts going
    /// away is not a removal.
    ejecting: Vec<String>,
    /// [Wait] on a busy eject: eject once Robin's own copy is done.
    eject_after: Option<String>,
    /// The running job's drive was pulled out: its toast says so.
    yanked: Option<String>,
    /// What the toast's buttons do while a device toast shows.
    toast: Option<DeviceToast>,
    /// What each line of the open device menu does.
    menu: Vec<MenuAct>,
    /// The Unlock dialog, while it is open.
    unlock: Option<Unlocking>,
}

/// The Unlock dialog (DESIGN §4): which encrypted partition, what shows
/// under the field, and whether an unlock is on a worker. Never the
/// passphrase: it stays in the field until [Unlock] hands it to the
/// worker as a [`crate::devices::Passphrase`], which is zeroed after the
/// one call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Unlocking {
    pub id: String,
    pub name: String,
    /// "Wrong passphrase. Try again." or another reason, in `danger`.
    pub error: String,
    /// Unlocking: [Unlock] reads "Unlocking…", and neither Esc, [Cancel]
    /// nor the scrim closes the dialog until UDisks2 answers.
    pub busy: bool,
    /// Bumped to select the whole field again after a failure.
    pub select: i32,
    /// The eye: the field draws what was typed instead of dots. Only how
    /// the field draws; the text itself never leaves it.
    pub shown: bool,
    /// LUKS, TrueCrypt or BitLocker: only LUKS says for sure that a
    /// refused key was the wrong passphrase.
    pub crypto: crate::devices::Crypto,
    /// The stop with the keyboard: [`UNLOCK_FIELD`], the eye, [Cancel] or
    /// [Unlock]. Tab walks them in that order.
    pub focus: i32,
}

/// The Unlock dialog's stops, in reading order.
pub const UNLOCK_FIELD: i32 = 0;
pub const UNLOCK_EYE: i32 = 1;
pub const UNLOCK_CANCEL: i32 = 2;
pub const UNLOCK_SUBMIT: i32 = 3;

impl Unlocking {
    /// The stops Tab can reach. While UDisks2 has the passphrase the two
    /// buttons do nothing, so Tab skips them.
    pub fn stops(&self) -> Vec<i32> {
        if self.busy {
            vec![UNLOCK_FIELD, UNLOCK_EYE]
        } else {
            vec![UNLOCK_FIELD, UNLOCK_EYE, UNLOCK_CANCEL, UNLOCK_SUBMIT]
        }
    }

    /// ←/→: from one button to the other. Nothing on the field (its
    /// cursor moves) or the eye, and nothing while a call is out.
    fn arrow(&mut self, forward: bool) {
        if matches!(self.focus, UNLOCK_CANCEL | UNLOCK_SUBMIT) && !self.busy {
            self.focus =
                crate::focus::tab_step(&[UNLOCK_CANCEL, UNLOCK_SUBMIT], self.focus, forward);
        }
    }
}

/// The buttons on a device toast, by drive id.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DeviceToast {
    /// "SANDISK connected" [Open].
    Open(String),
    /// "Copying 3 items to SANDISK" [Wait] [Cancel copy].
    BusyOwn(String),
    /// "SANDISK is in use by vlc" [Retry] [Force].
    BusyOther(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MenuAct {
    Open(usize),
    Eject(usize),
    None,
}

type Shared = Rc<RefCell<State>>;

thread_local! {
    static STATE: RefCell<Option<(Shared, slint::Weak<AppWindow>)>> = const { RefCell::new(None) };
    /// Set by the render harness: reads wait in `PENDING_READS` until the
    /// script lands them, instead of running on a worker thread.
    static SCRIPTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PENDING_READS: RefCell<VecDeque<ReadTicket>> = const { RefCell::new(VecDeque::new()) };
    static PENDING_DECODES: RefCell<VecDeque<DecodeJob>> = const { RefCell::new(VecDeque::new()) };
    static LAUNCHED: RefCell<Vec<Vec<OsString>>> = const { RefCell::new(Vec::new()) };
    static PENDING_STATS: RefCell<VecDeque<(u64, crate::stats::StatsJob)>> = const { RefCell::new(VecDeque::new()) };
    static PENDING_SIDE: RefCell<VecDeque<(u64, crate::sidebar::SideJob)>> = const { RefCell::new(VecDeque::new()) };
    static PENDING_GRID: RefCell<VecDeque<crate::gridthumbs::GridJob>> = const { RefCell::new(VecDeque::new()) };
    /// When set, a Properties count is applied as still running, so a
    /// render can show the "Counting…" row.
    static FOLDER_SIZE_HOLD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Keep the next Properties folder-size walk in its counting state.
pub fn hold_folder_size(hold: bool) {
    FOLDER_SIZE_HOLD.with(|c| c.set(hold));
}

/// `build` for the render harness: the same window and callbacks, with
/// folder reads held for [`land_reads`] so a script decides when each
/// one arrives.
pub fn build_scripted(launch: Launch) -> Result<AppWindow> {
    SCRIPTED.with(|s| s.set(true));
    build(launch)
}

/// Perform and land every held read in the order it was started,
/// including rereads they queue.
pub fn land_reads() {
    loop {
        if let Some(ticket) = PENDING_READS.with(|p| p.borrow_mut().pop_front()) {
            let read = ticket.perform();
            with_state(|ui, st| landed(&ui, st, read));
        } else if let Some(job) = PENDING_DECODES.with(|p| p.borrow_mut().pop_front()) {
            let done = guard_decode(job);
            with_state(|ui, st| decode_landed(&ui, st, done));
        } else if let Some((gen, job)) = PENDING_STATS.with(|p| p.borrow_mut().pop_front()) {
            let report = job.perform();
            with_state(|ui, st| stats_landed(&ui, st, gen, report));
        } else if let Some((gen, job)) = PENDING_SIDE.with(|p| p.borrow_mut().pop_front()) {
            let data = job.perform();
            with_state(|ui, st| side_landed(&ui, st, gen, data));
        } else if let Some(job) = PENDING_GRID.with(|p| p.borrow_mut().pop_front()) {
            let done = crate::gridthumbs::guard(job);
            with_state(|ui, st| grid_landed(&ui, st, done));
        } else {
            break;
        }
    }
}

/// Reread the sidebar and the open folder's free space on a worker:
/// item counts and statvfs can block on a slow or dead mount.
/// One job runs at a time; a request meanwhile reruns it once it lands.
fn start_side(s: &mut State) {
    let Some(gen) = s.side_gate.start() else {
        return;
    };
    let job = crate::sidebar::SideJob {
        env: s.ctl.env.clone(),
        mounts: s.ctl.mounts.clone(),
        dir: s.ctl.dir.clone(),
        probe: s.probe.clone(),
        drives: visible_drives(&s.dev),
    };
    if SCRIPTED.with(|s| s.get()) {
        PENDING_SIDE.with(|p| p.borrow_mut().push_back((gen, job)));
        return;
    }
    std::thread::spawn(move || {
        // Freed on any path that doesn't land: a panic in perform, or a
        // failed post. If the post itself fails the loop is gone and this
        // one fails too, which is fine: there is no window left to free.
        let guard = crate::sidebar::SideGuard::new(move || {
            let _ = slint::invoke_from_event_loop(move || {
                with_state(|ui, st| side_abandoned(&ui, st, gen));
            });
        });
        let data = job.perform();
        if slint::invoke_from_event_loop(move || {
            with_state(|ui, st| side_landed(&ui, st, gen, data));
        })
        .is_ok()
        {
            guard.disarm();
        }
    });
}

/// Where the cache lives: `$XDG_CACHE_HOME` when absolute, else
/// `~/.cache`. Renders and tests always use the fixture's `~/.cache`.
fn cache_home(home: &Path) -> PathBuf {
    if !SCRIPTED.with(|s| s.get()) {
        if let Some(dir) = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from) {
            if dir.is_absolute() {
                return dir;
            }
        }
    }
    home.join(".cache")
}

/// Ask before clearing Robin's thumbnails from the cache root in use.
fn ask_clear_thumbs(ui: &AppWindow, st: &Shared) {
    let Some(home) = st.borrow().ctl.env.home.clone() else {
        return;
    };
    apply(ui, st, Action::Open(Dialog::ClearThumbs(cache_home(&home))));
}

/// Delete Robin's own thumbnails off the UI thread, then say how many
/// went and rescan so the cache card shows the new size.
fn clear_thumbs(ui: &AppWindow, st: &Shared, cache: PathBuf) {
    let home = st.borrow().ctl.env.home.clone();
    redraw(ui, &st.borrow());
    let work = move || crate::thumbs::clear_robins(&cache, home.as_deref());
    let finish = |ui: &AppWindow, st: &Shared, (n, bytes): (usize, u64)| {
        let text = match n {
            0 => "No Robin thumbnails to clear".to_string(),
            1 => format!("Cleared 1 thumbnail ({})", human(bytes)),
            n => format!("Cleared {n} thumbnails ({})", human(bytes)),
        };
        show_toast(ui, st, "", text, Vec::new(), false, "");
        if ui.get_stats_mode() != "" {
            open_stats(ui, st);
        }
    };
    if SCRIPTED.with(|s| s.get()) {
        finish(ui, st, work());
        return;
    }
    std::thread::spawn(move || {
        let gone = work();
        let _ = slint::invoke_from_event_loop(move || {
            with_state(|ui, st| finish(&ui, st, gone));
        });
    });
}

/// Open the Statistics view and (re)scan on a worker: a home walk can
/// take seconds. The last report shows meanwhile, dimmed. A scan already
/// running is reused, never doubled.
fn open_stats(ui: &AppWindow, st: &Shared) {
    ui.set_stats_mode("overview".into());
    let job = {
        let mut s = st.borrow_mut();
        if let Some(r) = &s.stats {
            show_stats(
                ui,
                r,
                &scanned_line(&s.ctl, s.stats_at, true),
                s.ctl.listing.show_hidden(),
                &ejectable_mounts(&s),
            );
        }
        ui.set_stat_has_results(s.stats.is_some());
        if s.stats_scan.is_some() {
            ui.set_stat_scanning(true);
            return;
        }
        let Some(home) = s.ctl.env.home.clone() else {
            ui.set_stat_scanning(false);
            ui.set_stat_scanned("No home folder to scan".into());
            return;
        };
        s.stats_gen += 1;
        let ctl = crate::stats::ScanCtl::default();
        s.stats_scan = Some(ctl.clone());
        ui.set_stat_scanning(true);
        ui.set_stat_scan_count("0".into());
        if !SCRIPTED.with(|c| c.get()) {
            let timer = slint::Timer::default();
            let weak = ui.as_weak();
            let files = ctl.files.clone();
            timer.start(
                slint::TimerMode::Repeated,
                std::time::Duration::from_millis(200),
                move || {
                    if let Some(ui) = weak.upgrade() {
                        let n = files.load(std::sync::atomic::Ordering::Relaxed);
                        ui.set_stat_scan_count(crate::stats::group_digits(n).into());
                    }
                },
            );
            s.stats_tick = Some(timer);
        }
        (
            s.stats_gen,
            crate::stats::StatsJob {
                cache: cache_home(&home),
                home,
                trash: s.ctl.env.home_trash.clone(),
                mounts: s.ctl.mounts.clone(),
                ctl,
            },
        )
    };
    if SCRIPTED.with(|s| s.get()) {
        PENDING_STATS.with(|p| p.borrow_mut().push_back(job));
        return;
    }
    std::thread::spawn(move || {
        let (gen, job) = job;
        let report = job.perform();
        let _ = slint::invoke_from_event_loop(move || {
            with_state(|ui, st| stats_landed(&ui, st, gen, report));
        });
    });
}

/// Stop the running scan. Its report lands marked cancelled and is
/// dropped; the last full one stays.
fn cancel_stats(st: &Shared) {
    if let Some(ctl) = &st.borrow().stats_scan {
        ctl.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn stats_landed(ui: &AppWindow, st: &Shared, gen: u64, report: crate::stats::Report) {
    let mut s = st.borrow_mut();
    if gen != s.stats_gen {
        return;
    }
    s.stats_scan = None;
    s.stats_tick = None;
    ui.set_stat_scanning(false);
    if report.home.cancelled {
        ui.set_stat_has_results(s.stats.is_some());
        match &s.stats {
            Some(r) => show_stats(
                ui,
                r,
                &scanned_line(&s.ctl, s.stats_at, false),
                s.ctl.listing.show_hidden(),
                &ejectable_mounts(&s),
            ),
            None => ui.set_stat_scanned("Scan cancelled · Rescan".into()),
        }
        return;
    }
    s.stats_at = ctl_now(&s.ctl);
    ui.set_stat_has_results(true);
    if ui.get_stats_mode() != "" {
        show_stats(
            ui,
            &report,
            &scanned_line(&s.ctl, s.stats_at, false),
            s.ctl.listing.show_hidden(),
            &ejectable_mounts(&s),
        );
    }
    s.stats = Some(report);
}

/// The muted line under the treemap title and its tooltip, or empty when
/// nothing was left out.
pub fn skipped_line(scan: &crate::stats::Scan) -> (String, String) {
    let plural = |n: usize, one: &str, many: &str| {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {many}")
        }
    };
    let mut parts = Vec::new();
    let mut tip = Vec::new();
    if !scan.skipped.is_empty() {
        parts.push(plural(scan.skipped.len(), "folder", "folders") + " skipped (no access)");
        tip.push("Skipped (no access):".to_string());
        tip.extend(scan.skipped.iter().map(|p| format!("  {}", p.display())));
    }
    if !scan.other_drives.is_empty() {
        parts.push(plural(scan.other_drives.len(), "other drive", "other drives") + " not counted");
        tip.push("Other drives, not counted:".to_string());
        tip.extend(
            scan.other_drives
                .iter()
                .map(|p| format!("  {}", p.display())),
        );
    }
    (parts.join(" · "), tip.join("\n"))
}

/// Fill the Statistics view from a report. `stale` marks a rescan running.
pub fn show_stats(
    ui: &AppWindow,
    r: &crate::stats::Report,
    scanned: &str,
    hidden: bool,
    ejectable: &[PathBuf],
) {
    use crate::stats::UsageLevel;
    let (skipped, tip) = skipped_line(&r.home);
    ui.set_stat_skipped(skipped.into());
    ui.set_stat_skipped_tip(tip.into());
    let disks: Vec<crate::StatDisk> = r
        .disks
        .iter()
        .map(|d| {
            let ratio = d.used_ratio();
            crate::StatDisk {
                name: d.name.clone().into(),
                mount: d.mount.clone().into(),
                amount: ratio,
                level: match crate::stats::usage_level(ratio) {
                    UsageLevel::Accent => 0,
                    UsageLevel::Warning => 1,
                    UsageLevel::Danger => 2,
                },
                pct: format!("{:.0}%", ratio * 100.0).into(),
                free: format!("{} free of {}", human(d.free), human(d.total)).into(),
                eject: ejectable.iter().any(|m| m.as_path() == Path::new(&d.mount)),
            }
        })
        .collect();
    ui.set_stat_disks(ModelRc::new(VecModel::from(disks)));
    let total: u64 = r.home.kinds.iter().map(|k| k.1).sum();
    let mut start = 0.0;
    let types: Vec<crate::StatType> = crate::stats::KINDS
        .iter()
        .zip(r.home.kinds.iter())
        .enumerate()
        .map(|(i, (kind, (files, bytes)))| {
            let share = if total == 0 {
                0.0
            } else {
                *bytes as f32 / total as f32
            };
            let t = crate::StatType {
                name: kind.name().into(),
                count: crate::stats::group_digits(*files).into(),
                size: human(*bytes).into(),
                start,
                share,
                alpha: [1.0, 0.8, 0.6, 0.45, 0.32, 0.2, 0.1][i],
            };
            start += share;
            t
        })
        .collect();
    ui.set_stat_types(ModelRc::new(VecModel::from(types)));
    let weights = crate::stats::treemap_weights(&r.home.top, 9, hidden);
    ui.set_map_cells(ModelRc::new(VecModel::from(map_cells(
        &weights, 623.0, 300.0,
    ))));
    ui.set_stat_tree_title(
        format!(
            "LARGEST FOLDERS   ·   {} in home",
            human(r.home.total_bytes)
        )
        .into(),
    );
    ui.set_stat_cache_total(human(r.cache_bytes).into());
    ui.set_stat_cache_detail(
        if r.cache_parts.is_empty() {
            "Nothing cached".to_string()
        } else {
            r.cache_parts
                .iter()
                .map(|(n, b)| {
                    // Short labels so the line fits; it wraps if not.
                    let n = if n == "thumbnails" {
                        "thumbs"
                    } else {
                        n.as_str()
                    };
                    format!("{} {n}", human(*b))
                })
                .collect::<Vec<_>>()
                .join("  ·  ")
        }
        .into(),
    );
    ui.set_stat_trash_size(human(r.trash_bytes).into());
    ui.set_stat_trash_count(crate::ops::count(r.trash_items as usize).into());
    ui.set_stat_scanned(scanned.into());
}

/// "Scanned 16:10  ·  Rescan", or "Rescanning…" while a rescan runs.
fn scanned_line(ctl: &Controller, at: i64, stale: bool) -> String {
    let offset = |t| {
        ctl.clock
            .map_or_else(|| crate::model::local_offset(t), |c| c.1)
    };
    let when = crate::model::format_clock_or_date(at, ctl_now(ctl), offset);
    let tail = if stale { "Rescanning…" } else { "Rescan" };
    format!("Scanned {when}  ·  {tail}")
}

fn ctl_now(ctl: &Controller) -> i64 {
    ctl.clock
        .map_or_else(|| secs(std::time::SystemTime::now()), |c| c.0)
}

/// Treemap cells for (name, bytes) weights in a `w` by `h` box: the
/// largest is full accent and each lower rank, or deeper row, is darker.
/// Full accent marks the biggest of several: other tiles stay below it,
/// and a lone tile is a surface tint with an accent outline.
pub fn map_cells(weights: &[(String, u64)], w: f32, h: f32) -> Vec<crate::MapCell> {
    let rank_of: std::collections::HashMap<&str, usize> = weights
        .iter()
        .enumerate()
        .map(|(i, (n, _))| (n.as_str(), i))
        .collect();
    let bytes: std::collections::HashMap<&str, u64> =
        weights.iter().map(|(n, b)| (n.as_str(), *b)).collect();
    // 1px off each shared edge is a 2px surface gutter.
    const GUTTER: f32 = 1.0;
    const LONE_TINT: f32 = 0.12;
    let lone = weights.len() == 1;
    crate::stats::squarify(weights, w, h)
        .into_iter()
        .map(|rect| {
            let rank = rank_of.get(rect.name.as_str()).copied().unwrap_or(0) as f32;
            let top = rank == 0.0 && rect.depth == 0;
            let shade = if lone {
                LONE_TINT
            } else if top {
                1.0
            } else {
                (0.8 - rank * 0.07 - rect.depth as f32 * 0.12).clamp(0.18, 0.8)
            };
            crate::MapCell {
                x: rect.x + GUTTER,
                y: rect.y + GUTTER,
                w: (rect.w - 2.0 * GUTTER).max(0.0),
                h: (rect.h - 2.0 * GUTTER).max(0.0),
                detail: human(bytes.get(rect.name.as_str()).copied().unwrap_or(0)).into(),
                name: rect.name.into(),
                shade,
                outline: lone,
            }
        })
        .collect()
}

fn side_abandoned(_ui: &AppWindow, st: &Shared, gen: u64) {
    let rerun = {
        let mut s = st.borrow_mut();
        s.side_gate.abandon(gen) == crate::sidebar::SideLanding::Rerun
    };
    if rerun {
        start_side(&mut st.borrow_mut());
    }
}

/// The breadcrumb, rooted at a device's label when the folder is on one.
fn draw_crumbs(ui: &AppWindow, s: &State) -> Vec<String> {
    let user = std::env::var("USER").ok();
    let home = s.ctl.env.home.as_deref();
    if s.ctl.crumb_dir() == s.ctl.trash_files() {
        ui.set_crumbs("Trash".into());
        return vec!["Trash".into()];
    }
    let mut crumbs = crumbs_for(s.ctl.crumb_dir(), home, &s.side.devices, user.as_deref());
    // A removed drive has left the side job, but the crumb still names it.
    if let Some(g) = &s.ctl.gone {
        if s.ctl.crumb_dir().starts_with(&g.mount) {
            let devices = [(g.mount.clone(), g.name.clone())];
            crumbs = crate::model::breadcrumbs_on(s.ctl.crumb_dir(), home, &devices);
        }
    }
    let crumbs: Vec<String> = crumbs.iter().map(|c| c.label.clone()).collect();
    ui.set_crumbs(crumbs.join("  ›  ").into());
    crumbs
}

/// The breadcrumb parts. Removable devices come from the side job, but a
/// desktop automount is known from its path alone, so its crumb starts at
/// the device name from the first frame instead of `/ › run › media`.
fn crumbs_for(
    dir: &Path,
    home: Option<&Path>,
    side: &[crate::sidebar::SideEntry],
    user: Option<&str>,
) -> Vec<crate::model::Crumb> {
    let mut devices: Vec<(PathBuf, String)> = side
        .iter()
        .filter(|d| d.removable && !home.is_some_and(|h| h.starts_with(&d.path)))
        .map(|d| (d.path.clone(), d.name.clone()))
        .collect();
    if let Some(auto) = crate::mounts::automount_of(dir, user) {
        if !devices.iter().any(|(p, _)| *p == auto.0) {
            devices.push(auto);
        }
    }
    crate::model::breadcrumbs_on(dir, home, &devices)
}

/// The permission-denied body: who owns the folder and its mode, as
/// `Owned by root (drwx------)`. Blank when the folder can't be stat'ed.
pub fn denied_note(dir: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(dir) {
        Ok(m) => format!("Owned by {} ({})", user_name(m.uid()), mode_text(m.mode())),
        Err(_) => String::new(),
    }
}

/// A uid's login name, or the number when it has none.
fn user_name(uid: u32) -> String {
    let mut buf = vec![0 as libc::c_char; 4096];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: getpwuid_r writes only into pwd and buf, both ours and
    // sized as passed; out is null or points at pwd.
    let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut out) };
    if rc != 0 || out.is_null() || pwd.pw_name.is_null() {
        return uid.to_string();
    }
    // SAFETY: on success pw_name is a NUL-terminated string inside buf.
    unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
        .to_string_lossy()
        .into_owned()
}

/// `ls -l` style mode: `drwx------`, with setuid, setgid and sticky.
pub fn mode_text(mode: u32) -> String {
    let kind = match mode & 0o170_000 {
        0o040_000 => 'd',
        0o120_000 => 'l',
        _ => '-',
    };
    let bit = |m: u32, c: char| if mode & m != 0 { c } else { '-' };
    let special = |x: u32, s: u32, on: char, off: char| match (mode & x != 0, mode & s != 0) {
        (true, true) => on,
        (false, true) => off,
        (true, false) => 'x',
        (false, false) => '-',
    };
    [
        kind,
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        special(0o100, 0o4000, 's', 'S'),
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        special(0o010, 0o2000, 's', 'S'),
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        special(0o001, 0o1000, 't', 'T'),
    ]
    .iter()
    .collect()
}

/// A folder's name for a message, rebuilt from its crumbs: the root as
/// shown (`/`, `~`, a device), then the rest joined with `/`.
fn crumb_name(crumbs: &[String]) -> String {
    let Some((root, rest)) = crumbs.split_first() else {
        return String::new();
    };
    if rest.is_empty() {
        return root.clone();
    }
    let sep = if root.ends_with('/') { "" } else { "/" };
    format!("{root}{sep}{}", rest.join("/"))
}

fn side_landed(ui: &AppWindow, st: &Shared, gen: u64, data: crate::sidebar::SideData) {
    use crate::sidebar::SideLanding;
    let mut s = st.borrow_mut();
    match s.side_gate.land(gen) {
        SideLanding::Apply => {}
        SideLanding::Drop => return,
        SideLanding::Rerun => {
            start_side(&mut s);
            return;
        }
    }
    s.side = data;
    draw_side(ui, &s);
    draw_crumbs(ui, &s);
    draw_pane_state(ui, &s);
}

/// The sidebar sections and status-right from the last side job, with
/// the open folder's row lit.
fn draw_side(ui: &AppWindow, s: &State) {
    let side = &s.side;
    // A drive that went away under the open folder lights its own row
    // while it is still plugged in, and nothing once it is gone, rather
    // than whatever holds the dead mount point (System).
    let lit = match &s.ctl.gone {
        Some(g) => side
            .devices
            .iter()
            .position(|e| e.drive.is_some() && e.drive == g.drive)
            .map(|i| (1, i)),
        None => crate::sidebar::picked(side, &s.ctl.dir),
    };
    let rows = |section: usize, entries: &[crate::sidebar::SideEntry]| {
        let places: Vec<crate::Place> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| crate::Place {
                glyph: e.glyph.into(),
                name: e.name.clone().into(),
                count: e.count.clone().into(),
                selected: lit == Some((section, i)),
                usage: e.usage.unwrap_or(-1.0),
                level: e.usage.map(crate::sidebar::level).unwrap_or(0),
                section: section as i32,
                dim: !e.mounted || e.waiting,
                eject: e.drive.is_some(),
                pill: if e.read_only && e.mounted {
                    "Read-only".into()
                } else {
                    SharedString::new()
                },
            })
            .collect();
        ModelRc::new(Rc::new(VecModel::from(places)))
    };
    ui.set_pinned_places(rows(0, &side.pinned));
    ui.set_device_places(rows(1, &side.devices));
    ui.set_trash_places(rows(2, &side.trash));
    ui.set_status_right(side.space.clone().into());
    ui.set_status_free_short(short_free(&side.space).into());
}

// ---- Removable drives (DESIGN §2 DEVICES, §3) ------------------------------

/// The drives the sidebar shows: the last listing less ejected ones.
fn visible_drives(dev: &Devices) -> Vec<crate::devices::Drive> {
    dev.drives
        .iter()
        .flatten()
        .filter(|d| !dev.hidden.contains(&d.id))
        .cloned()
        .collect()
}

fn drive_by_id<'a>(dev: &'a Devices, id: &str) -> Option<&'a crate::devices::Drive> {
    dev.drives.iter().flatten().find(|d| d.id == id)
}

/// A drive's name as its row shows it: the folder it is mounted on (what
/// the breadcrumb says too), or its label while unmounted.
fn drive_name(d: &crate::devices::Drive) -> String {
    // A phone's folder is gvfs's "mtp:host=…": name it as itself.
    if d.media() {
        return d.name();
    }
    d.mounted()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| d.name())
}

/// Mounts the "Eject" button can act on, for the statistics DISKS card.
fn ejectable_mounts(s: &State) -> Vec<PathBuf> {
    s.side
        .devices
        .iter()
        .filter(|r| r.drive.is_some() && r.mounted)
        .map(|r| r.path.clone())
        .collect()
}

/// Whether `job` reads from or writes to the filesystem mounted at `mount`.
fn job_touches(job: &Job, mount: &Path) -> bool {
    job.src.starts_with(mount)
        || (matches!(
            job.kind,
            ops::JobKind::Copy | ops::JobKind::Move | ops::JobKind::Restore
        ) && job.dest.starts_with(mount))
}

/// What the busy toast says when Robin's own job holds the drive:
/// "Copying 3 items to SANDISK". `None` when `job` doesn't touch it.
pub fn blocker_label(job: &Job, name: &str, on: impl Fn(&Path) -> bool) -> Option<String> {
    use ops::JobKind;
    let n = ops::count(job.names.len());
    let to = on(&job.dest);
    let from = on(&job.src);
    Some(match job.kind {
        JobKind::Copy if to => format!("Copying {n} to {name}"),
        JobKind::Move if to => format!("Moving {n} to {name}"),
        JobKind::Copy if from => format!("Copying {n} from {name}"),
        JobKind::Move if from => format!("Moving {n} from {name}"),
        JobKind::Trash if from => format!("Moving {n} on {name} to trash"),
        JobKind::Delete if from => format!("Deleting {n} on {name}"),
        JobKind::Restore if to => format!("Restoring {n} to {name}"),
        _ => return None,
    })
}

/// Every filesystem on the same physical drive as `d`, itself included:
/// eject and power-off act on the whole drive.
fn drive_parts(dev: &Devices, d: &crate::devices::Drive) -> Vec<crate::devices::Drive> {
    let parts: Vec<_> = dev
        .drives
        .as_deref()
        .map(|all| {
            crate::devices::partitions(all, d)
                .into_iter()
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if parts.is_empty() {
        vec![d.clone()]
    } else {
        parts
    }
}

/// Robin's running or queued job on any filesystem of `drive`'s physical
/// drive, as the busy toast names it: by the partition it touches.
fn own_blocker(s: &State, drive: &crate::devices::Drive) -> Option<String> {
    let jobs: Vec<&Job> = s.running.iter().chain(s.queue.iter()).collect();
    parts_blocker(&drive_parts(&s.dev, drive), &jobs)
}

/// The first of `jobs` on any of `parts`, named by the partition it
/// touches: "Copying 3 items to PART-B".
pub fn parts_blocker(parts: &[crate::devices::Drive], jobs: &[&Job]) -> Option<String> {
    parts.iter().find_map(|part| {
        let name = drive_name(part);
        jobs.iter()
            .find_map(|j| blocker_label(j, &name, |p| part.holds(p)))
    })
}

/// Run a device call off the UI thread and land its result there; in
/// renders, right away.
fn run_device<T: Send + 'static>(
    ui: &AppWindow,
    st: &Shared,
    work: impl FnOnce() -> T + Send + 'static,
    land: impl FnOnce(&AppWindow, &Shared, T) + Send + 'static,
) {
    if SCRIPTED.with(|s| s.get()) {
        let got = work();
        land(ui, st, got);
        return;
    }
    std::thread::spawn(move || {
        let got = work();
        let _ = slint::invoke_from_event_loop(move || {
            with_state(|ui, st| land(&ui, st, got));
        });
    });
}

/// Read the drive list at startup and again after every hotplug signal,
/// on a worker: D-Bus calls can stall.
fn start_devices(ui: &AppWindow, st: &Shared) {
    let Some(backend) = st.borrow().dev.backend.clone() else {
        return;
    };
    if SCRIPTED.with(|s| s.get()) {
        drives_landed(ui, st, backend.drives());
        return;
    }
    std::thread::spawn(move || {
        let rx = backend.watch();
        loop {
            let got = backend.drives();
            if slint::invoke_from_event_loop(move || {
                with_state(|ui, st| drives_landed(&ui, st, got));
            })
            .is_err()
            {
                break;
            }
            let Some(rx) = &rx else { break };
            if rx.recv().is_err() {
                break;
            }
            // A stick brings a burst of signals: read once they settle.
            std::thread::sleep(Duration::from_millis(150));
            while rx.try_recv().is_ok() {}
        }
    });
}

/// Renders: reread the fake's drives and land them now, as a hotplug
/// signal would.
pub fn devices_poll() {
    with_state(|ui, st| relist(&ui, st));
}

/// Renders: open `dir` as a click on its row or crumb would.
pub fn go(dir: PathBuf) {
    with_state(|ui, st| apply(&ui, st, Action::Navigate(dir)));
}

/// Renders: a press of a state button, e.g. a waiting phone's [Retry].
pub fn press_state(which: &str) {
    with_state(|ui, _| ui.invoke_state_action(which.into()));
}

/// How a render answers a name clash: the destination's name and the
/// prompt in, the choice out (or `Err(Cancelled)`).
pub type ScriptedAsk = Box<dyn FnMut(&str, &ConflictPrompt) -> Result<ConflictChoice>>;

thread_local! {
    static SCRIPTED_ASK: RefCell<Option<ScriptedAsk>> = const { RefCell::new(None) };
}

/// Renders: answer the next jobs' name clashes with `answer`.
pub fn script_conflicts(answer: ScriptedAsk) {
    SCRIPTED_ASK.with(|a| *a.borrow_mut() = Some(answer));
}

/// Renders: put up the conflict dialog for `ask`, as the job thread would.
pub fn show_conflict(ask: ConflictAsk) {
    with_state(|ui, st| {
        apply(
            &ui,
            st,
            Action::Open(Dialog::Conflict {
                ask,
                apply_all: false,
            }),
        )
    });
}

/// Renders: queue a job as a paste or drop would.
pub fn run_job(job: Job) {
    with_state(|ui, st| apply(&ui, st, Action::Run(job)));
}

/// Renders: show `job` as running on the job thread without running it,
/// so a frame can catch what happens meanwhile.
pub fn hold_job(job: Job) {
    with_state(|ui, st| {
        ui.set_job_on(true);
        ui.set_job_glyph(job.glyph().into());
        ui.set_job_label(job.label().into());
        ui.set_job_detail(format!("1 of {}", ops::count(job.names.len())).into());
        ui.set_job_amount(1.0 / job.names.len().max(1) as f32);
        let mut s = st.borrow_mut();
        s.ctl.job_running = true;
        s.cancel = Some(Arc::new(Cancel::new()));
        s.running = Some(job);
    });
}

/// After a mount or eject in a render, where no watcher thread runs.
fn relist(ui: &AppWindow, st: &Shared) {
    if !SCRIPTED.with(|s| s.get()) {
        return;
    }
    let Some(b) = st.borrow().dev.backend.clone() else {
        return;
    };
    drives_landed(ui, st, b.drives());
}

/// A fresh drive list: redraw DEVICES, toast an arrival, and catch a
/// drive pulled out (or unmounted elsewhere) from under the open folder
/// or a running copy.
fn drives_landed(
    ui: &AppWindow,
    st: &Shared,
    got: std::result::Result<Vec<crate::devices::Drive>, crate::devices::DeviceError>,
) {
    // UDisks2 stopped answering: keep what the sidebar has.
    let Ok(mut now) = got else { return };
    let (arrived, lost) = {
        let mut s = st.borrow_mut();
        let prev = s.dev.drives.take();
        let locking = mid_eject(
            prev.as_deref().unwrap_or_default(),
            &mut now,
            &s.dev.ejecting,
        );
        // The partition the Unlock dialog asks about was pulled out, or
        // unlocked by something else: the dialog has nothing to do.
        let stale = s
            .dev
            .unlock
            .as_ref()
            .is_some_and(|u| !u.busy && !now.iter().any(|d| d.id == u.id && d.locked));
        if stale {
            s.dev.unlock = None;
        }
        // An ejected reader shows again once it's pulled out and back, or
        // something else mounts it.
        s.dev.hidden.retain(|id| {
            locking.contains(id) || now.iter().any(|d| d.id == *id && d.mounted().is_none())
        });
        let arrived: Vec<_> = crate::devices::arrivals(prev.as_deref(), &now)
            .into_iter()
            .cloned()
            .collect();
        let lost = prev
            .as_deref()
            .map(|p| crate::devices::lost_mounts(p, &now))
            .unwrap_or_default();
        s.ctl.devices = now.clone();
        s.dev.drives = Some(now);
        start_side(&mut s);
        (arrived, lost)
    };
    // Every partition pulled while another folder is open shares one
    // toast: "SANDISK and BACKUP were removed without being ejected".
    let unseen: Vec<String> = lost
        .into_iter()
        .filter_map(|l| mount_lost(ui, st, l))
        .collect();
    if !unseen.is_empty() {
        show_toast(
            ui,
            st,
            "warning",
            removed_text(&unseen),
            Vec::new(),
            false,
            "",
        );
    }
    if let Some(d) = arrived.last() {
        device_toast(
            ui,
            st,
            "info",
            connected_text(d),
            ("Open", ""),
            DeviceToast::Open(d.id.clone()),
            4,
        );
    }
}

/// A listing that lands mid-eject. A filesystem locked away leaves the
/// list before the drive powers off: its row is kept, unmounted, until
/// the eject lands, so the drive's rows still go together. Returns the
/// encrypted partitions under the ejecting filesystems, which stay
/// hidden though they aren't listed until they lock.
pub fn mid_eject(
    prev: &[crate::devices::Drive],
    now: &mut Vec<crate::devices::Drive>,
    ejecting: &[String],
) -> Vec<String> {
    let mut locking = Vec::new();
    for id in ejecting {
        let Some(p) = prev.iter().find(|d| d.id == *id) else {
            continue;
        };
        if !p.crypto.is_empty() {
            locking.push(p.crypto.clone());
        }
        if !now.iter().any(|d| d.id == *id) {
            let mut p = p.clone();
            p.mount_points.clear();
            now.push(p);
        }
    }
    locking
}

/// The toast for drives pulled out without eject while another folder
/// is open: "SANDISK was removed…", "SANDISK and BACKUP were removed…".
pub fn removed_text(names: &[String]) -> String {
    let verb = if names.len() > 1 { "were" } else { "was" };
    format!("{} {verb} removed without being ejected", name_list(names))
}

/// "SANDISK", "SANDISK and BACKUP", "A, B and C".
fn name_list(names: &[String]) -> String {
    match names {
        [] => "The drive".to_string(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// "SANDISK connected · 29.8 GB".
pub fn connected_text(d: &crate::devices::Drive) -> String {
    // gvfs doesn't say how big a phone is.
    if d.size == 0 {
        return format!("{} connected", d.name());
    }
    format!(
        "{} connected · {}",
        d.name(),
        crate::devices::size_text(d.size)
    )
}

/// A mount went away without Robin ejecting it. Returns its name when it
/// was pulled out while another folder was open, for the shared toast.
fn mount_lost(ui: &AppWindow, st: &Shared, l: crate::devices::Lost) -> Option<String> {
    let name = if l.drive.media() {
        l.drive.name()
    } else {
        l.mount
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| l.drive.name())
    };
    let (open_on, job_on) = {
        let s = st.borrow();
        if s.dev.ejecting.contains(&l.drive.id) {
            return None;
        }
        (
            s.ctl.dir.starts_with(&l.mount),
            s.running.as_ref().is_some_and(|j| job_touches(j, &l.mount)),
        )
    };
    if job_on && !l.still_plugged {
        // Pulled out mid-copy: stop the job and anything queued for the
        // drive; its toast says what happened.
        let mut s = st.borrow_mut();
        s.dev.yanked = Some(name.clone());
        s.queue.retain(|j| !job_touches(j, &l.mount));
        if let Some(c) = &s.cancel {
            c.cancel();
        }
        drop(s);
        ui.set_job_detail(format!("{name} was removed · stopping…").into());
    }
    if open_on {
        show_gone(
            ui,
            st,
            Gone {
                name,
                mount: l.mount.clone(),
                removed: !l.still_plugged,
                drive: l.still_plugged.then(|| l.drive.id.clone()),
                waiting: false,
                kind: l.drive.kind,
            },
        );
        return None;
    }
    // Pulled out while another folder is open: the row just goes, so the
    // caller's toast says why.
    (!job_on && !l.still_plugged).then_some(name)
}

/// Put the pane in the drive's gone state.
fn show_gone(ui: &AppWindow, st: &Shared, gone: Gone) {
    // The pane itself says the drive was removed, so no toast repeats it.
    st.borrow_mut().ctl.device_gone(gone);
    redraw(ui, &st.borrow());
}

/// A reread walking up out of the open folder because its drive's mount
/// is gone (the kernel saw it before UDisks2 said so): the drive's gone
/// state, or `None` when only the folder went away.
fn gone_under(s: &State) -> Option<Gone> {
    let dir = &s.ctl.dir;
    let row = s
        .side
        .devices
        .iter()
        .filter(|r| r.removable && r.mounted && !r.path.as_os_str().is_empty())
        .filter(|r| dir.starts_with(&r.path))
        .max_by_key(|r| r.path.components().count())?;
    // A phone's folder isn't a mount of its own: gvfs drops it when the
    // phone goes, before the device list says so.
    let (in_table, listed) = if row.kind.slow() {
        (row.path.exists(), false)
    } else {
        (
            s.ctl
                .mounts
                .volumes()
                .map(|v| v.iter().any(|v| Path::new(&v.mount_point) == row.path))
                .unwrap_or(true),
            s.dev
                .drives
                .iter()
                .flatten()
                .any(|d| d.mount_points.contains(&row.path)),
        )
    };
    if in_table || listed {
        return None;
    }
    let plugged = row.drive.as_deref().and_then(|id| drive_by_id(&s.dev, id));
    Some(Gone {
        name: row.name.clone(),
        mount: row.path.clone(),
        removed: plugged.is_none(),
        drive: plugged.map(|d| d.id.clone()),
        waiting: false,
        kind: row.kind,
    })
}

/// Whether the open folder is on the drive being ejected.
fn on_ejecting(s: &State) -> bool {
    s.dev
        .ejecting
        .iter()
        .filter_map(|id| drive_by_id(&s.dev, id))
        .any(|d| d.holds(&s.ctl.dir))
}

/// A toast with up to two buttons that act on a drive.
fn device_toast(
    ui: &AppWindow,
    st: &Shared,
    tone: &str,
    text: String,
    (first, second): (&str, &str),
    kind: DeviceToast,
    secs: u64,
) {
    let toast = Toast {
        tone: tone.into(),
        text,
        action: first.into(),
        action2: second.into(),
        action2_danger: second == "Force",
        ..Toast::default()
    };
    {
        let mut s = st.borrow_mut();
        s.toasts.push(toast);
        s.dev.toast = Some(kind);
    }
    bind_toasts(ui, st);
    hide_toast_after(ui, st, secs);
}

/// Mount a drive if it isn't, then open `open` (a folder on it), or the
/// drive itself.
fn open_drive(ui: &AppWindow, st: &Shared, id: &str, open: Option<PathBuf>) {
    let (backend, drive) = {
        let s = st.borrow();
        (s.dev.backend.clone(), drive_by_id(&s.dev, id).cloned())
    };
    let Some(drive) = drive else { return };
    if drive.locked {
        open_unlock(ui, st, &drive);
        return;
    }
    if let Some(m) = drive.mounted() {
        let target = open
            .filter(|o| o.starts_with(m))
            .unwrap_or_else(|| m.to_path_buf());
        apply(ui, st, Action::Navigate(target));
        return;
    }
    let Some(backend) = backend else { return };
    if !st.borrow_mut().dev.busy.insert(id.to_string()) {
        return;
    }
    let id = id.to_string();
    let name = drive.name();
    let call = id.clone();
    run_device(
        ui,
        st,
        move || backend.mount(&call),
        move |ui, st, got| mount_landed(ui, st, &id, &name, open, got),
    );
}

fn mount_landed(
    ui: &AppWindow,
    st: &Shared,
    id: &str,
    name: &str,
    open: Option<PathBuf>,
    got: std::result::Result<PathBuf, crate::devices::DeviceError>,
) {
    st.borrow_mut().dev.busy.remove(id);
    match got {
        Ok(at) => {
            {
                let mut s = st.borrow_mut();
                if let Some(d) = s.dev.drives.iter_mut().flatten().find(|d| d.id == id) {
                    d.mount_points = vec![at.clone()];
                }
                s.ctl.devices = s.dev.drives.clone().unwrap_or_default();
                s.dev.hidden.remove(id);
                start_side(&mut s);
            }
            relist(ui, st);
            let target = open.filter(|o| o.starts_with(&at)).unwrap_or(at);
            apply(ui, st, Action::Navigate(target));
        }
        // A locked phone: the pane waits for it, with [Retry].
        Err(crate::devices::DeviceError::Locked) => {
            relist(ui, st);
            phone_waits(ui, st, id, name);
        }
        Err(e) => {
            relist(ui, st);
            show_toast(
                ui,
                st,
                "danger",
                format!("Couldn't mount {name}: {e}"),
                Vec::new(),
                false,
                "",
            );
        }
    }
}

/// A click on a locked partition: ask for its passphrase.
fn open_unlock(ui: &AppWindow, st: &Shared, d: &crate::devices::Drive) {
    {
        let mut s = st.borrow_mut();
        if s.dev.busy.contains(&d.id) {
            return;
        }
        s.dev.unlock = Some(Unlocking {
            id: d.id.clone(),
            name: drive_name(d),
            crypto: crate::devices::Crypto::of(&d.fs_type),
            ..Unlocking::default()
        });
    }
    redraw(ui, &st.borrow());
}

/// [Unlock] or Enter in the passphrase field. The typed text becomes a
/// [`crate::devices::Passphrase`] that moves to the worker, is used for
/// the one `Encrypted.Unlock` call and is zeroed right after; the
/// cleartext filesystem is then mounted and opened as a click on an
/// unmounted row would.
fn unlock_submit(ui: &AppWindow, st: &Shared, typed: &str) {
    let (backend, id, name) = {
        let mut s = st.borrow_mut();
        let backend = s.dev.backend.clone();
        let Some(u) = s.dev.unlock.as_mut() else {
            return;
        };
        if u.busy {
            return;
        }
        if typed.is_empty() {
            u.error = "Enter the passphrase".into();
            u.select += 1;
            drop(s);
            redraw(ui, &st.borrow());
            return;
        }
        let Some(backend) = backend else { return };
        u.busy = true;
        u.error.clear();
        let (id, name) = (u.id.clone(), u.name.clone());
        s.dev.busy.insert(id.clone());
        (backend, id, name)
    };
    let pass = crate::devices::Passphrase::new(typed);
    redraw(ui, &st.borrow());
    let call = id.clone();
    run_device(
        ui,
        st,
        move || {
            let got = backend.unlock(&call, &pass);
            drop(pass);
            got.map(|clear| {
                let mounted = backend.mount(&clear);
                (clear, mounted)
            })
        },
        move |ui, st, got| unlock_landed(ui, st, &id, &name, got),
    );
}

type Unlocked = (
    String,
    std::result::Result<PathBuf, crate::devices::DeviceError>,
);

fn unlock_landed(
    ui: &AppWindow,
    st: &Shared,
    id: &str,
    name: &str,
    got: std::result::Result<Unlocked, crate::devices::DeviceError>,
) {
    st.borrow_mut().dev.busy.remove(id);
    match got {
        Ok((clear, mounted)) => {
            {
                let mut s = st.borrow_mut();
                s.dev.unlock = None;
                // Until the next listing lands, the locked row stands for
                // the filesystem it opened to, so the mount has a row.
                if let Some(all) = s.dev.drives.as_mut() {
                    if !all.iter().any(|d| d.id == clear) {
                        if let Some(d) = all.iter_mut().find(|d| d.id == id) {
                            d.id = clear.clone();
                            d.crypto = id.to_string();
                            d.locked = false;
                        }
                    }
                }
                s.ctl.devices = s.dev.drives.clone().unwrap_or_default();
                start_side(&mut s);
            }
            ui.invoke_focus_keys();
            relist(ui, st);
            mount_landed(ui, st, &clear, name, None, mounted);
        }
        Err(e) => {
            {
                let mut s = st.borrow_mut();
                if let Some(u) = s.dev.unlock.as_mut().filter(|u| u.id == id) {
                    u.busy = false;
                    u.error = crate::devices::unlock_error_text(name, &e, u.crypto);
                    u.select += 1;
                }
            }
            redraw(ui, &st.borrow());
        }
    }
}

/// [Cancel], Esc or a click on the scrim: close the dialog, unless an
/// unlock is already with UDisks2 (it can't be called back, and polkit
/// may be asking).
fn unlock_cancel(ui: &AppWindow, st: &Shared) {
    {
        let mut s = st.borrow_mut();
        if s.dev.unlock.as_ref().is_none_or(|u| u.busy) {
            return;
        }
        s.dev.unlock = None;
    }
    ui.invoke_focus_keys();
    redraw(ui, &st.borrow());
}

/// Tab (`forward`) or Shift+Tab in the Unlock dialog: the next stop in
/// the one focus order every dialog shares.
fn unlock_step(ui: &AppWindow, st: &Shared, forward: bool) {
    {
        let mut s = st.borrow_mut();
        s.ctl.kbd = true;
        let Some(u) = s.dev.unlock.as_mut() else {
            return;
        };
        u.focus = crate::focus::tab_step(&u.stops(), u.focus, forward);
    }
    redraw(ui, &st.borrow());
}

/// ←/→ with the keyboard on a button: the other button of the row. On
/// the field they move its cursor and on the eye they do nothing.
fn unlock_arrow(ui: &AppWindow, st: &Shared, forward: bool) {
    {
        let mut s = st.borrow_mut();
        s.ctl.kbd = true;
        let Some(u) = s.dev.unlock.as_mut() else {
            return;
        };
        u.arrow(forward);
    }
    redraw(ui, &st.borrow());
}

/// Enter (`enter`) or Space with the keyboard off the field. Space
/// presses the stop that has it; Enter presses it too, except on the eye,
/// where it presses the default, [Unlock]. `typed` is what the field holds.
fn unlock_activate(ui: &AppWindow, st: &Shared, enter: bool, typed: &str) {
    let focus = {
        let mut s = st.borrow_mut();
        s.ctl.kbd = true;
        s.dev.unlock.as_ref().map_or(UNLOCK_FIELD, |u| u.focus)
    };
    match focus {
        UNLOCK_EYE if !enter => unlock_toggle(ui, st),
        UNLOCK_CANCEL => unlock_cancel(ui, st),
        _ => unlock_submit(ui, st, typed),
    }
}

/// A click went to the field, the eye or a button: the keyboard is the
/// field's again, and the ring goes.
fn unlock_pointer(ui: &AppWindow, st: &Shared) {
    {
        let mut s = st.borrow_mut();
        s.ctl.pointer_used();
        if let Some(u) = s.dev.unlock.as_mut() {
            u.focus = UNLOCK_FIELD;
        }
    }
    redraw(ui, &st.borrow());
}

/// The eye in the passphrase field: show what was typed, or mask it again.
fn unlock_toggle(ui: &AppWindow, st: &Shared) {
    if let Some(u) = st.borrow_mut().dev.unlock.as_mut() {
        u.shown = !u.shown;
    }
    redraw(ui, &st.borrow());
}

/// Renders: the dialog mid-unlock, as if UDisks2 hadn't answered yet.
pub fn hold_unlock() {
    with_state(|ui, st| {
        if let Some(u) = st.borrow_mut().dev.unlock.as_mut() {
            u.busy = true;
            u.error.clear();
        }
        redraw(&ui, &st.borrow());
    });
}

/// Renders: pin the terminal "Open terminal here" finds (`None` for
/// "No terminal found"), so a frame doesn't depend on the machine.
pub fn pin_terminal(found: Option<Vec<OsString>>) {
    with_state(|_, st| st.borrow_mut().ctl.terminal_probe = Some(found));
}

/// Renders: [Unlock] pressed with `typed` in the field.
pub fn press_unlock(typed: &str) {
    with_state(|ui, st| unlock_submit(&ui, st, typed));
}

/// Renders and tests: the open Unlock dialog's state.
pub fn unlocking() -> Option<Unlocking> {
    let mut out = None;
    with_state(|_, st| out = st.borrow().dev.unlock.clone());
    out
}

/// Eject: unmount, then power the drive off. Refused with a busy toast
/// while Robin's own job reads or writes it; `force` (the busy toast's
/// [Force], only offered when another program holds it) unmounts anyway.
fn eject_drive(ui: &AppWindow, st: &Shared, id: &str, force: bool) {
    let (backend, drive, parts, blocker) = {
        let s = st.borrow();
        let Some(d) = drive_by_id(&s.dev, id).cloned() else {
            return;
        };
        let blocker = own_blocker(&s, &d);
        let parts = drive_parts(&s.dev, &d);
        (s.dev.backend.clone(), d, parts, blocker)
    };
    if let Some(label) = blocker {
        device_toast(
            ui,
            st,
            "warning",
            label,
            ("Wait", "Cancel copy"),
            DeviceToast::BusyOwn(id.to_string()),
            8,
        );
        return;
    }
    let Some(backend) = backend else { return };
    {
        let mut s = st.borrow_mut();
        if parts.iter().any(|p| s.dev.busy.contains(&p.id)) {
            return;
        }
        s.dev.busy.extend(parts.iter().map(|p| p.id.clone()));
        s.dev.ejecting = parts.iter().map(|p| p.id.clone()).collect();
        // Once locked, an encrypted partition is listed again as itself:
        // keep that row hidden until the eject lands, so the drive's rows
        // still go together.
        s.dev.hidden.extend(crypto_ids(&parts));
        if s.dev.eject_after.as_deref() == Some(id) {
            s.dev.eject_after = None;
        }
        // Robin's own hold: a video or song playing off the drive.
        if s.ctl.viewer.is_some() && parts.iter().any(|p| p.holds(&s.ctl.dir)) {
            s.ctl.close_viewer();
        }
    }
    redraw(ui, &st.borrow());
    let id = id.to_string();
    let name = drive_name(&drive);
    run_device(
        ui,
        st,
        move || {
            let got = crate::devices::eject(backend.as_ref(), &parts, force);
            // A busy unmount: who holds that filesystem.
            let holder = match &got {
                Err(crate::devices::EjectError::Unmount {
                    part,
                    error: crate::devices::DeviceError::Busy,
                }) => part.mounted().and_then(|m| backend.holder(m)),
                _ => None,
            };
            (got, holder, parts)
        },
        move |ui, st, (got, holder, parts)| eject_landed(ui, st, &id, &name, &parts, got, holder),
    );
}

/// "SANDISK can be unplugged", naming every partition on the drive:
/// "SANDISK and BACKUP", "A, B and C".
pub fn unplug_text(names: &[String]) -> String {
    format!("{} can be unplugged", name_list(names))
}

/// "SANDISK is in use by vlc", or by "another program" when the holder
/// can't be seen.
pub fn in_use_text(name: &str, holder: Option<&str>) -> String {
    format!(
        "{name} is in use by {}",
        holder.unwrap_or("another program")
    )
}

/// The encrypted partitions under `parts`' unlocked filesystems.
fn crypto_ids(parts: &[crate::devices::Drive]) -> Vec<String> {
    parts
        .iter()
        .filter(|p| !p.crypto.is_empty())
        .map(|p| p.crypto.clone())
        .collect()
}

fn eject_landed(
    ui: &AppWindow,
    st: &Shared,
    id: &str,
    name: &str,
    parts: &[crate::devices::Drive],
    got: std::result::Result<crate::devices::Ejected, crate::devices::EjectError>,
    holder: Option<String>,
) {
    use crate::devices::{DeviceError, EjectError, Ejected};
    let ids: Vec<&str> = parts.iter().map(|p| p.id.as_str()).collect();
    let home = {
        let mut s = st.borrow_mut();
        for i in &ids {
            s.dev.busy.remove(*i);
        }
        s.dev.ejecting.clear();
        // Only a reader that stays plugged in keeps its locked rows
        // hidden; a stopped eject shows them as they are.
        if !matches!(got, Ok(Ejected::Unmounted)) {
            let crypto = crypto_ids(parts);
            s.dev.hidden.retain(|h| !crypto.contains(h));
            start_side(&mut s);
        }
        // A refused power-off still unmounted everything first.
        let off = matches!(got, Ok(_) | Err(EjectError::PowerOff(_)));
        let home = off && parts.iter().any(|p| p.holds(&s.ctl.dir));
        if let Err(EjectError::PowerOff(_)) = &got {
            for d in s.dev.drives.iter_mut().flatten() {
                if ids.contains(&d.id.as_str()) {
                    d.mount_points.clear();
                }
            }
            start_side(&mut s);
        }
        if let Ok(how) = &got {
            // The next listing must not read our own unmount as a removal.
            match how {
                Ejected::PoweredOff => {
                    let crypto = crypto_ids(parts);
                    if let Some(all) = s.dev.drives.as_mut() {
                        all.retain(|d| !ids.contains(&d.id.as_str()) && !crypto.contains(&d.id));
                    }
                }
                Ejected::Unmounted => {
                    for d in s.dev.drives.iter_mut().flatten() {
                        if ids.contains(&d.id.as_str()) {
                            d.mount_points.clear();
                        }
                    }
                    s.dev.hidden.extend(ids.iter().map(|i| i.to_string()));
                }
            }
            start_side(&mut s);
        }
        s.ctl.devices = s.dev.drives.clone().unwrap_or_default();
        home.then(|| s.ctl.env.home.clone()).flatten()
    };
    relist(ui, st);
    if let (Some(h), Err(_)) = (&home, &got) {
        apply(ui, st, Action::Navigate(h.clone()));
    }
    match got {
        Ok(_) => {
            if let Some(h) = home {
                apply(ui, st, Action::Navigate(h));
            }
            show_toast(
                ui,
                st,
                "",
                unplug_text(&parts.iter().map(drive_name).collect::<Vec<_>>()),
                Vec::new(),
                false,
                "",
            );
        }
        // A program holds one of its filesystems: name that one and
        // offer a forced unmount, which is what gets past it.
        Err(EjectError::Unmount {
            part,
            error: DeviceError::Busy,
        }) => device_toast(
            ui,
            st,
            "warning",
            in_use_text(&drive_name(&part), holder.as_deref()),
            ("Retry", "Force"),
            DeviceToast::BusyOther(id.to_string()),
            8,
        ),
        Err(EjectError::Unmount { part, error }) => show_toast(
            ui,
            st,
            "danger",
            format!("Couldn't unmount {}: {error}", drive_name(&part)),
            Vec::new(),
            false,
            "",
        ),
        // Unmounted, but the encrypted partition stayed open: not safe.
        // UDisks2's reason ("Failed to deactivate device") says nothing
        // more to act on than this does.
        Err(EjectError::Lock { part, .. }) => show_toast(
            ui,
            st,
            "danger",
            format!(
                "Couldn't lock {}. Close anything using it and try again.",
                drive_name(&part)
            ),
            Vec::new(),
            false,
            "",
        ),
        // Everything is unmounted, so it is safe to pull even though the
        // drive stayed on; Force wouldn't change that.
        Err(EjectError::PowerOff(e)) => show_toast(
            ui,
            st,
            "warning",
            format!("{name} is unmounted but couldn't power off: {e}"),
            Vec::new(),
            false,
            "",
        ),
    }
}

/// [Wait] or [Cancel copy] armed an eject: run it once nothing of
/// Robin's holds the drive any more.
fn eject_when_free(ui: &AppWindow, st: &Shared) {
    let ready = {
        let s = st.borrow();
        s.dev
            .eject_after
            .clone()
            .filter(|id| drive_by_id(&s.dev, id).is_some_and(|d| own_blocker(&s, d).is_none()))
    };
    if let Some(id) = ready {
        eject_drive(ui, st, &id, false);
    }
}

/// A device toast's first (`second` false) or second button.
fn device_toast_button(ui: &AppWindow, st: &Shared, second: bool) -> bool {
    let Some(kind) = st.borrow_mut().dev.toast.take() else {
        return false;
    };
    hide_front_toast(ui, st, false);
    match (kind, second) {
        (DeviceToast::Open(id), _) => open_drive(ui, st, &id, None),
        (DeviceToast::BusyOwn(id), false) => {
            let name = drive_by_id(&st.borrow().dev, &id)
                .map(drive_name)
                .unwrap_or_default();
            st.borrow_mut().dev.eject_after = Some(id);
            show_toast(
                ui,
                st,
                "",
                format!("{name} will eject when the copy finishes"),
                Vec::new(),
                false,
                "",
            );
        }
        (DeviceToast::BusyOwn(id), true) => {
            st.borrow_mut().dev.eject_after = Some(id);
            apply(ui, st, Action::CancelJob);
        }
        (DeviceToast::BusyOther(id), false) => eject_drive(ui, st, &id, false),
        (DeviceToast::BusyOther(id), true) => eject_drive(ui, st, &id, true),
    }
    true
}

/// The right-click menu on a DEVICES row: Open (mounting first), Eject.
fn open_device_menu(ui: &AppWindow, st: &Shared, index: usize, x: f32, y: f32) {
    let Some(row) = st.borrow().side.devices.get(index).cloned() else {
        return;
    };
    let item = |glyph: &str, label: &str| crate::MenuItem {
        glyph: glyph.into(),
        label: label.into(),
        shortcut: SharedString::new(),
        ..crate::MenuItem::default()
    };
    let sep = crate::MenuItem {
        sep: true,
        ..item("", "")
    };
    let locked = row
        .drive
        .as_deref()
        .and_then(|id| drive_by_id(&st.borrow().dev, id).map(|d| d.locked))
        .unwrap_or(false);
    let mut items = vec![if locked {
        item(crate::devices::LOCK_GLYPH, "Unlock…")
    } else {
        item("󰉋", "Open")
    }];
    let mut acts = vec![MenuAct::Open(index)];
    if row.drive.is_some() {
        items.extend([sep, item("󰇪", "Eject")]);
        acts.extend([MenuAct::None, MenuAct::Eject(index)]);
    }
    crate::menus::stack(&mut items, false);
    let nodes = crate::menus::nodes(&items, &[]);
    ui.set_device_menu_items(ModelRc::new(Rc::new(VecModel::from(items))));
    ui.set_menu_at_x(x);
    ui.set_menu_at_y(y);
    {
        let mut s = st.borrow_mut();
        s.dev.menu = acts;
        s.ctl.file_menu = None;
        s.ctl.device_menu = Some(DeviceMenu {
            row: index,
            nodes,
            nav: crate::focus::MenuNav::opened_by_pointer(),
            opener: crate::focus::Opener::Sidebar(index),
        });
    }
    redraw(ui, &st.borrow());
}

/// A line of the DEVICES menu, picked by pointer or keyboard; the menu
/// is already closed.
fn device_menu_pick(ui: &AppWindow, st: &Shared, line: usize) {
    let act = st.borrow().dev.menu.get(line).cloned();
    redraw(ui, &st.borrow());
    match act {
        Some(MenuAct::Open(i)) => open_device_row(ui, st, i),
        Some(MenuAct::Eject(i)) => eject_device_row(ui, st, i),
        _ => {}
    }
}

/// A click on a DEVICES row: open it, mounting an unmounted drive first.
fn open_device_row(ui: &AppWindow, st: &Shared, index: usize) {
    let Some(row) = st.borrow().side.devices.get(index).cloned() else {
        return;
    };
    match (&row.drive, row.mounted) {
        (Some(id), false) => open_drive(ui, st, id, None),
        _ => apply(ui, st, Action::Navigate(row.path)),
    }
}

fn eject_device_row(ui: &AppWindow, st: &Shared, index: usize) {
    let id = st
        .borrow()
        .side
        .devices
        .get(index)
        .and_then(|r| r.drive.clone());
    if let Some(id) = id {
        eject_drive(ui, st, &id, false);
    }
}

/// What a phone refuses of `job`, with why: anything written into its top
/// folder, and its storages deleted or moved.
pub fn job_refusal(ctl: &Controller, job: &Job) -> Option<String> {
    use ops::JobKind;
    let writes = matches!(job.kind, JobKind::Copy | JobKind::Move | JobKind::Restore);
    let removes = matches!(job.kind, JobKind::Move | JobKind::Trash | JobKind::Delete);
    if writes && job.src != job.dest {
        if let Some(why) = ctl.limits_at(&job.dest).write {
            return Some(why);
        }
    }
    if removes {
        if let Some(why) = ctl.limits_at(&job.src).remove {
            return Some(why);
        }
    }
    None
}

/// Put the pane in a phone's waiting state: "PIXEL 8" / "Unlock your
/// phone and allow file access" [Retry].
fn phone_waits(ui: &AppWindow, st: &Shared, id: &str, name: &str) {
    let (mount, kind) = drive_by_id(&st.borrow().dev, id)
        .map(|d| {
            (
                d.mounted().map(Path::to_path_buf).unwrap_or_default(),
                d.kind,
            )
        })
        .unwrap_or((PathBuf::new(), crate::devices::Kind::Phone));
    show_gone(
        ui,
        st,
        Gone {
            name: name.to_string(),
            mount,
            removed: false,
            drive: Some(id.to_string()),
            waiting: true,
            kind,
        },
    );
}

/// [Retry] on a waiting phone: ask the backend to look again (remounting
/// if it still shows nothing) on a worker, then open its top folder. A
/// phone that still lists nothing stays waiting and says so in a toast,
/// since the pane alone wouldn't change.
fn retry_phone(ui: &AppWindow, st: &Shared) {
    let (backend, id) = {
        let s = st.borrow();
        let from_gone = s
            .ctl
            .gone
            .as_ref()
            .filter(|g| g.waiting)
            .and_then(|g| g.drive.clone());
        let from_dir = s
            .side
            .devices
            .iter()
            .find(|e| e.kind.slow() && e.mounted && e.path == s.ctl.dir)
            .and_then(|e| e.drive.clone());
        (s.dev.backend.clone(), from_gone.or(from_dir))
    };
    let (Some(backend), Some(id)) = (backend, id) else {
        return;
    };
    if !st.borrow_mut().dev.busy.insert(id.clone()) {
        return;
    }
    let name = drive_by_id(&st.borrow().dev, &id)
        .map(drive_name)
        .unwrap_or_default();
    let call = id.clone();
    run_device(
        ui,
        st,
        move || {
            let got = backend.retry(&call);
            // Read its top folder here, off the UI thread: empty is
            // still waiting.
            let empty = got
                .as_ref()
                .is_ok_and(|at| std::fs::read_dir(at).map_or(true, |mut r| r.next().is_none()));
            (got, empty)
        },
        move |ui, st, (got, empty)| retry_landed(ui, st, &id, &name, got, empty),
    );
}

fn retry_landed(
    ui: &AppWindow,
    st: &Shared,
    id: &str,
    name: &str,
    got: std::result::Result<PathBuf, crate::devices::DeviceError>,
    empty: bool,
) {
    st.borrow_mut().dev.busy.remove(id);
    let kind = drive_by_id(&st.borrow().dev, id).map_or(crate::devices::Kind::Phone, |d| d.kind);
    relist(ui, st);
    match got {
        Ok(at) => {
            {
                let mut s = st.borrow_mut();
                if let Some(d) = s.dev.drives.iter_mut().flatten().find(|d| d.id == id) {
                    d.mount_points = vec![at.clone()];
                    d.waiting = empty;
                }
                s.ctl.devices = s.dev.drives.clone().unwrap_or_default();
                start_side(&mut s);
            }
            apply(ui, st, Action::Navigate(at));
            if empty {
                show_toast(
                    ui,
                    st,
                    "info",
                    still_waiting_text(name, kind),
                    Vec::new(),
                    false,
                    "",
                );
            }
        }
        Err(crate::devices::DeviceError::Locked) => {
            phone_waits(ui, st, id, name);
            show_toast(
                ui,
                st,
                "info",
                still_waiting_text(name, kind),
                Vec::new(),
                false,
                "",
            );
        }
        Err(e) => show_toast(
            ui,
            st,
            "danger",
            format!("Couldn't open {name}: {e}"),
            Vec::new(),
            false,
            "",
        ),
    }
}

/// The toast after a [Retry] that found the phone still locked, or the
/// camera still off or not in PTP mode.
pub fn still_waiting_text(name: &str, kind: crate::devices::Kind) -> String {
    match kind {
        crate::devices::Kind::Camera => format!("{name} still isn't ready"),
        _ => format!("{name} still hasn't allowed file access"),
    }
}

/// A move within the drive writes nothing new, however the two paths
/// reach it: it renames, so it needs no free space and meets no FAT32
/// size limit.
pub fn renames_in_place(job: &Job, mount: &Path) -> bool {
    job.kind == ops::JobKind::Move
        && (job.src.starts_with(mount) || ops::same_filesystem(&job.src, &job.dest))
}

/// What a copy onto a drive is checked against before it starts: the
/// drive's name, mount and whether it is FAT32.
fn copy_check(s: &State, job: &Job) -> Option<(String, PathBuf, bool)> {
    if !matches!(job.kind, ops::JobKind::Copy | ops::JobKind::Move) {
        return None;
    }
    let row = s
        .side
        .devices
        .iter()
        .filter(|r| r.removable && r.mounted && !r.path.as_os_str().is_empty())
        .filter(|r| job.dest.starts_with(&r.path))
        .max_by_key(|r| r.path.components().count())?;
    if renames_in_place(job, &row.path) {
        return None;
    }
    Some((
        row.name.clone(),
        row.path.clone(),
        crate::devices::is_fat(&row.fs_type),
    ))
}

/// The toast for a copy the check refused: (tone, text, details).
pub fn preflight_toast(
    name: &str,
    p: &crate::devices::Preflight,
) -> (&'static str, String, Vec<String>) {
    use crate::devices::{size_text, Preflight};
    match p {
        Preflight::NoSpace { need, free } => (
            "danger",
            format!(
                "Not enough space on {name}: {} needed, {} free",
                size_text(*need),
                size_text(*free)
            ),
            // The check adds up every byte, so a copy that would replace
            // files already there can be refused when it would fit.
            vec![format!(
                "Files replacing ones on {name} count in full. Nothing was copied."
            )],
        ),
        Preflight::TooBig(files) => {
            let text = match files.as_slice() {
                [(one, _)] => format!(
                    "{} is too big for {name}",
                    Path::new(one)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| one.clone())
                ),
                _ => format!("{} files are too big for {name}", files.len()),
            };
            // Pinned first, then every file over the limit ("+N more"
            // expands to the rest).
            let mut details = vec![format!(
                "{name} is FAT32: files must be under 4 GB. Nothing was copied."
            )];
            details.extend(
                files
                    .iter()
                    .map(|(f, n)| format!("{f} — {}", size_text(*n))),
            );
            ("warning", text, details)
        }
    }
}

/// A copy the check refused before it wrote anything.
fn preflight_refused(ui: &AppWindow, st: &Shared, name: &str, p: crate::devices::Preflight) {
    ui.set_job_on(false);
    {
        let mut s = st.borrow_mut();
        s.ctl.job_running = false;
        s.cancel = None;
        s.running = None;
    }
    let (tone, text, details) = preflight_toast(name, &p);
    // The FAT32 reason pins above its file list; a lone line is the list.
    let pinned = details.len() > 1;
    show_toast(ui, st, tone, text, details, pinned, "");
    pump(ui, st);
    eject_when_free(ui, st);
}

/// Start a navigation to `target` at `t0` and hold its read, then move the
/// clock past `NAV_PENDING_AFTER` so the pending state shows. `phase`
/// freezes the progress bar's sweep for a still frame.
pub fn navigate_pending(target: PathBuf, t0: std::time::Instant, phase: f32) {
    with_state(|ui, st| {
        let ticket = st.borrow_mut().ctl.begin_navigate_at(target, t0);
        sync_drop_dest(&st.borrow());
        let gen = ticket.gen();
        start_read(Some(ticket));
        st.borrow_mut().ctl.tick_nav(gen, t0 + NAV_PENDING_AFTER);
        redraw(&ui, &st.borrow());
        ui.set_nav_phase(phase);
    });
}

/// What a window starts with: the folder, where trash and home are, the
/// look, and an optional frozen clock for renders.
pub struct Launch {
    pub dir: PathBuf,
    pub env: Env,
    pub theme: crate::theme::Theme,
    pub compact: bool,
    pub clock: Option<(i64, i64)>,
    pub mounts: std::sync::Arc<dyn crate::mounts::MountSource>,
    /// Where the view settings are remembered; None never reads or
    /// writes them (renders, tests).
    pub prefs: Option<PathBuf>,
    /// Removable drives: UDisks2, a fake in renders, or none.
    pub devices: Option<Arc<dyn crate::devices::DeviceBackend>>,
    /// A file to select or open once the startup folder has listed.
    pub pending: Option<Pending>,
}

/// What a launch or `--select` should do once the folder has listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pending {
    Select(OsString),
    Open(OsString),
}

impl Launch {
    /// The interactive app: the system's home and trash, the desktop's
    /// theme (White when R2-D2's state directory has none), comfortable.
    pub fn system(dir: PathBuf) -> Self {
        let env = Env::from_system();
        Self {
            prefs: crate::prefs::ViewPrefs::path(env.config_dir()),
            dir,
            env,
            theme: crate::theme::load_user_or_default(),
            compact: false,
            clock: None,
            mounts: std::sync::Arc::new(crate::mounts::SystemMounts),
            devices: crate::devices::from_env(),
            pending: None,
        }
    }
}

pub fn run(dir: PathBuf) -> Result<i32> {
    run_with(Launch::system(dir))
}

pub fn run_with(launch: Launch) -> Result<i32> {
    // set_xdg_app_id answers NoPlatform until a backend exists, and the
    // winit backend bakes the id into the window at creation: taskbars,
    // window rules, and the desktop entry's StartupWMClass match on it.
    // The render harnesses select their backend first and set it there.
    // Without a runtime directory there is no socket: this window is
    // on its own, and nothing is forwarded.
    let sock = crate::instance::runtime_socket();
    let lock = match sock.as_deref().map(crate::instance::Lock::acquire) {
        None => None,
        Some(Ok(lock)) => Some(lock),
        Some(Err(_)) => {
            let request = match &launch.pending {
                Some(Pending::Select(name)) => {
                    crate::instance::Request::Select(launch.dir.join(name))
                }
                Some(Pending::Open(name)) => crate::instance::Request::Open(launch.dir.join(name)),
                None => crate::instance::Request::Open(launch.dir.clone()),
            };
            if crate::instance::forward(&request) {
                return Ok(0);
            }
            return Err(Error::Message("robin is already running".into()));
        }
    };
    let _ = slint::BackendSelector::new().select();
    slint::set_xdg_app_id("dev.skyguy.robin").map_err(|e| Error::Message(e.to_string()))?;
    let ui = build(launch)?;
    with_state(|_, st| st.borrow_mut().lock = lock);
    ui.show().map_err(|e| Error::Message(e.to_string()))?;
    slint::run_event_loop().map_err(|e| Error::Message(e.to_string()))?;
    // Remember where a playing file was left.
    with_state(|_, st| stop_playback(&st.borrow()));
    Ok(0)
}

pub fn apply_theme(ui: &AppWindow, theme: &crate::theme::Theme) {
    ui.set_bg_in(theme.bg.to_slint());
    ui.set_surface_in(theme.surface.to_slint());
    ui.set_text_in(theme.text.to_slint());
    ui.set_muted_in(theme.muted.to_slint());
    ui.set_accent_in(theme.accent.to_slint());
    ui.set_on_accent_in(theme.on_accent.to_slint());
    ui.set_line_in(theme.line.to_slint());
    ui.set_danger_in(theme.danger.to_slint());
    ui.set_on_danger_in(theme.on_danger.to_slint());
    ui.set_warning_in(theme.warning.to_slint());
    ui.set_on_warning_in(theme.on_warning.to_slint());
    // The mirrors are lazy: read each once so the change lands now. While
    // `harness` is set (startup, render frames) the 0ms duration makes
    // this a jump to the target; live, it starts the 120ms crossfade.
    let _ = (
        ui.get_bg(),
        ui.get_surface(),
        ui.get_text(),
        ui.get_muted(),
        ui.get_accent(),
        ui.get_on_accent(),
        ui.get_line(),
        ui.get_danger(),
        ui.get_on_danger(),
        ui.get_warning(),
        ui.get_on_warning(),
    );
}

/// Make the window and wire every callback, with the startup read
/// already requested, but don't show it or run the event loop: `run`
/// does that interactively and the render harness drives it by script.
pub fn build(launch: Launch) -> Result<AppWindow> {
    let ui = AppWindow::new().map_err(|e| Error::Message(e.to_string()))?;
    apply_theme(&ui, &launch.theme);
    ui.set_about_version(format!("v{}", env!("CARGO_PKG_VERSION")).into());
    ui.set_harness(false);
    ui.set_compact(launch.compact);
    // Renders stay at the default text size with motion on, whatever the
    // desktop says.
    let (scale, reduce) = if SCRIPTED.with(|s| s.get()) {
        (1.0, false)
    } else {
        (
            crate::desktop::text_scale(),
            crate::desktop::reduce_motion(),
        )
    };
    ui.global::<Type>().set_scale(scale);
    ui.set_reduce_motion(reduce);
    let cache_dir = launch.env.cache_dir();
    let mut ctl = Controller::new(launch.dir, launch.env);
    ctl.compact = launch.compact;
    let saved = launch.prefs.as_deref().map(crate::prefs::ViewPrefs::load);
    if let Some(p) = saved {
        ctl.apply_prefs(p);
    }
    ctl.clock = launch.clock;
    ctl.mounts = launch.mounts;
    ctl.loaded = false;
    let startup = ctl.begin_refresh();
    let state: Shared = Rc::new(RefCell::new(State {
        ctl,
        queue: VecDeque::new(),
        cancel: None,
        undo: Vec::new(),
        reply: None,
        toasts: ToastStack::default(),
        arm_timer: slint::Timer::default(),
        chrome_timer: slint::Timer::default(),
        show: ShowClock::default(),
        awake: RefCell::new(if SCRIPTED.with(|s| s.get()) {
            crate::awake::Keeper::inert()
        } else {
            crate::awake::Keeper::default()
        }),
        watch: None,
        fallback: None,
        debounce: debounce(),
        watch_timer: slint::Timer::default(),
        theme: launch.theme.clone(),
        // Watching fails when the state directory doesn't exist yet (no
        // R2-D2); the slow poll in `poll_theme` still picks the document
        // up if one appears.
        theme_watch: crate::theme::state_theme_path()
            .parent()
            .filter(|dir| dir.is_dir())
            .and_then(|dir| crate::watch::Watch::new(dir).ok()),
        theme_poll: std::time::Instant::now() + crate::watch::SLOW_POLL,
        read_error: None,
        dropped: Rc::default(),
        drop_dest: Rc::default(),
        drop_wait: None,
        drop_wait_toast_gen: 0,
        side: Default::default(),
        side_gate: Default::default(),
        stats: None,
        stats_gen: 0,
        stats_at: 0,
        stats_scan: None,
        stats_tick: None,
        probe: crate::sidebar::SpaceProbe::new(std::time::Duration::from_millis(400)),
        prefs_saved: std::cell::Cell::new(saved.unwrap_or_else(crate::prefs::ViewPrefs::fresh)),
        prefs_path: launch.prefs,
        pics: RefCell::default(),
        grid_thumbs: RefCell::default(),
        play: RefCell::default(),
        positions: RefCell::new(crate::player::Positions::load(
            crate::player::Positions::path(cache_dir.clone()),
        )),
        rows_fill: RefCell::default(),
        files_model: RefCell::new(None),
        labels_model: RefCell::new(None),
        marks_model: RefCell::new(None),
        grid_model: RefCell::new(None),
        row_fill_queued: std::cell::Cell::new(false),
        lock: None,
        pending: launch.pending,
        about: false,
        text_scale: scale,
        reduce_motion: reduce,
        desktop_poll: std::time::Instant::now() + Duration::from_secs(2),
        running: None,
        dev: Devices {
            backend: launch.devices,
            ..Default::default()
        },
        open_with: None,
        rename_shown: RefCell::new(None),
    }));
    {
        let mut s = state.borrow_mut();
        s.ctl.pacer = s.dev.backend.clone();
    }
    STATE.with(|s| *s.borrow_mut() = Some((state.clone(), ui.as_weak())));
    redraw(&ui, &state.borrow());
    start_read(startup);
    start_side(&mut state.borrow_mut());
    start_devices(&ui, &state);
    {
        // Inbound drops from other apps. winit reports one DroppedFile per
        // path (X11 only in winit 0.30) and no pointer position, so they
        // land in the open folder.
        use slint::winit_030::{
            winit::event::{ElementState, MouseButton, WindowEvent},
            EventResult, WinitWindowAccessor,
        };
        // The mouse's side buttons (X11 buttons 8 and 9) step through
        // the folder history like the toolbar's back and forward.
        let (side_ui, side_st) = (ui.as_weak(), state.clone());
        let dropped = state.borrow().dropped.clone();
        let dest = state.borrow().drop_dest.clone();
        ui.window()
            .on_winit_window_event(move |_, event| match event {
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: button @ (MouseButton::Back | MouseButton::Forward),
                    ..
                } => {
                    let forward = *button == MouseButton::Forward;
                    if let (Some(ui), Ok(mut s)) = (side_ui.upgrade(), side_st.try_borrow_mut()) {
                        let action = s.ctl.side_button(forward);
                        drop(s);
                        apply(&ui, &side_st, action);
                    }
                    EventResult::PreventDefault
                }
                WindowEvent::DroppedFile(path) => {
                    // Freeze the destination now: a navigation before the
                    // batch is flushed must not redirect it. During one,
                    // leave it open until the read lands.
                    dropped
                        .borrow_mut()
                        .push((path.clone(), dest.borrow().clone()));
                    EventResult::PreventDefault
                }
                _ => EventResult::Propagate,
            });
    }
    let w = ui.as_weak();
    let st = state.clone();
    state.borrow().watch_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(100),
        move || {
            if let Some(ui) = w.upgrade() {
                poll_watch(&ui, &st);
                poll_theme(&ui, &st);
                poll_desktop(&ui, &st);
                poll_instance(&ui, &st);
            }
        },
    );

    let w = ui.as_weak();
    let st = state.clone();
    ui.on_set_grid(move |grid| {
        let action = st.borrow_mut().ctl.set_grid(grid);
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_search_open(move || {
        let action = st.borrow_mut().ctl.open_search();
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_state_action(move |which| {
        if which == "retry" {
            if let Some(ui) = w.upgrade() {
                retry_phone(&ui, &st);
            }
            return;
        }
        if which == "mount" {
            let gone = st.borrow().ctl.gone.clone();
            if let (Some(ui), Some(g)) = (w.upgrade(), gone) {
                if let Some(id) = g.drive {
                    let dir = st.borrow().ctl.dir.clone();
                    open_drive(&ui, &st, &id, Some(dir));
                }
            }
            return;
        }
        let action = st.borrow_mut().ctl.state_action(&which);
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_search_clear(move || {
        let action = st.borrow_mut().ctl.clear_search();
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_nav_back(move || {
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, Action::Travel(Step::Back));
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_nav_forward(move || {
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, Action::Travel(Step::Forward));
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_nav_up(move || {
        let action = st.borrow().ctl.go_up();
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_toggle_hidden(move || {
        st.borrow_mut().ctl.toggle_hidden();
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, Action::Redraw);
        }
    });
    // A resize can change how many tiles fit a grid line.
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_content_resized(move || {
        let Some(ui) = w.upgrade() else { return };
        if st.try_borrow().is_ok_and(|s| s.ctl.viewer.is_some()) {
            let size = ui.window().size().to_logical(ui.window().scale_factor());
            let action = st
                .borrow_mut()
                .ctl
                .viewer_resized((size.width, size.height));
            apply(&ui, &st, action);
        }
        let Ok(s) = st.try_borrow() else { return };
        // Grid columns and the list's middle-cut names both follow width;
        // rebuild only when one of them changed.
        let width = ui.get_content_w();
        ui.global::<Columns>().set_row_w(width);
        let changed = if s.ctl.grid {
            s.ctl.fit(width)
        } else {
            s.ctl.refit_list(width)
        };
        if changed {
            redraw(&ui, &s);
        }
        drop(s);
        // Height can change how many sticky toasts are drawn in full.
        bind_toasts(&ui, &st);
    });
    let w = ui.as_weak();
    let st = state.clone();
    let (w_vc, st_vc) = (ui.as_weak(), state.clone());
    let (w_gs, st_gs) = (ui.as_weak(), state.clone());
    ui.on_grid_scrolled(move || {
        let Some(ui) = w_gs.upgrade() else { return };
        let Ok(s) = st_gs.try_borrow() else { return };
        sync_grid_thumbs(&ui, &s);
    });
    let (w_vg, st_vg) = (ui.as_weak(), state.clone());
    let (w_vk, st_vk) = (ui.as_weak(), state.clone());
    ui.on_view_close(move || {
        st_vc.borrow_mut().ctl.close_viewer();
        if let Some(ui) = w_vc.upgrade() {
            apply(&ui, &st_vc, Action::Redraw);
        }
    });
    ui.on_view_go(move |tile| {
        let action = st_vg.borrow_mut().ctl.viewer_go(tile.max(0) as usize);
        if let Some(ui) = w_vg.upgrade() {
            apply(&ui, &st_vg, action);
        }
    });
    ui.on_view_key(move |text| {
        let action = st_vk.borrow_mut().ctl.key(&text, false, false);
        if let Some(ui) = w_vk.upgrade() {
            apply(&ui, &st_vk, action);
        }
    });
    let (w_ve, st_ve) = (ui.as_weak(), state.clone());
    let (w_vp, st_vp) = (ui.as_weak(), state.clone());
    let (w_vw, st_vw) = (ui.as_weak(), state.clone());
    ui.on_view_pan(move |dx, dy| {
        let action = st_vp.borrow_mut().ctl.viewer_pan(dx, dy);
        if let Some(ui) = w_vp.upgrade() {
            apply(&ui, &st_vp, action);
        }
    });
    ui.on_view_wake(move || {
        let action = st_vw.borrow_mut().ctl.viewer_wake();
        if let Some(ui) = w_vw.upgrade() {
            if action != Action::None {
                apply(&ui, &st_vw, action);
            }
            // Each move restarts the idle clock.
            arm_chrome_idle(&ui, &st_vw);
            let s = st_vw.borrow();
            if s.ctl.viewer.as_ref().is_some_and(|v| v.show.is_some()) {
                arm_show_pill(&s.show);
            }
        }
    });
    let (w_vs, st_vs) = (ui.as_weak(), state.clone());
    ui.on_view_show(move |cmd| {
        let action = st_vs.borrow_mut().ctl.viewer_show(&cmd);
        if let Some(ui) = w_vs.upgrade() {
            apply(&ui, &st_vs, action);
        }
    });
    let (w_vl, st_vl) = (ui.as_weak(), state.clone());
    ui.on_view_location_reveal(move || {
        let action = st_vl.borrow_mut().ctl.toggle_location();
        if let Some(ui) = w_vl.upgrade() {
            apply(&ui, &st_vl, action);
        }
    });
    let (w_vy, st_vy) = (ui.as_weak(), state.clone());
    ui.on_view_location_copy(move || {
        if let Some(ui) = w_vy.upgrade() {
            copy_location(&ui, &st_vy);
        }
    });
    let (w_vt, st_vt) = (ui.as_weak(), state.clone());
    ui.on_view_transport(move |what, value| {
        if let Some(ui) = w_vt.upgrade() {
            transport_control(&ui, &st_vt, &what, value);
        }
    });
    ui.on_view_external(move || {
        let action = st_ve.borrow().ctl.viewer_external();
        if let Some(ui) = w_ve.upgrade() {
            apply(&ui, &st_ve, action);
        }
    });
    let (w_vc, st_vc) = (ui.as_weak(), state.clone());
    ui.on_view_choose_app(move || {
        let action = st_vc.borrow().ctl.viewer_choose_app();
        if let Some(ui) = w_vc.upgrade() {
            apply(&ui, &st_vc, action);
        }
    });
    ui.on_key(move |text, ctrl, shift, alt| {
        if let Some(ui) = w.upgrade() {
            // Where the list is, for a menu opened under a row.
            st.borrow().ctl.pane.set(Pane {
                x: ui.get_pane_x(),
                y: ui.get_pane_y(),
                width: ui.get_content_w(),
                height: if st.borrow().ctl.grid {
                    ui.get_grid_view_h()
                } else {
                    ui.get_list_view_h()
                },
                scroll: if st.borrow().ctl.grid {
                    ui.get_grid_scroll()
                } else {
                    ui.get_list_scroll()
                },
            });
        }
        if st.borrow().about {
            if text == keys::ESCAPE || text == keys::RETURN {
                st.borrow_mut().about = false;
                if let Some(ui) = w.upgrade() {
                    apply(&ui, &st, Action::Redraw);
                }
            }
            return true;
        }
        let action = st.borrow_mut().ctl.key_mods(&text, ctrl, shift, alt);
        let handled = action != Action::None;
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
        handled
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_about_close(move || {
        st.borrow_mut().about = false;
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, Action::Redraw);
        }
    });
    ui.on_about_open(move |url| {
        let _ = std::process::Command::new("xdg-open")
            .arg(url.as_str())
            .spawn();
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_tile_pointer(move |first, col, kind, dx, dy, far, ctrl, shift| {
        if kind == 0 {
            if let Some(ui) = w.upgrade() {
                blur_rename(&ui, &st);
            }
        }
        let action = {
            let mut s = st.borrow_mut();
            let columns = s.ctl.columns.get();
            let offset = tile_offset(col.max(0) as usize, dx, dy, columns);
            let index = (first + col).max(0) as usize;
            s.ctl
                .pointer(index, kind, offset, far, Mods { ctrl, shift })
        };
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_row_pointer(move |index, kind, dy, far, ctrl, shift| {
        if kind == 0 {
            if let Some(ui) = w.upgrade() {
                blur_rename(&ui, &st);
            }
        }
        let action = {
            let mut s = st.borrow_mut();
            s.ctl.pointer_used();
            s.ctl
                .pointer(index.max(0) as usize, kind, dy, far, Mods { ctrl, shift })
        };
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let (w_so, st_so) = (ui.as_weak(), state.clone());
    ui.on_stats_open(move || {
        if let Some(ui) = w_so.upgrade() {
            open_stats(&ui, &st_so);
        }
    });
    let (w_sr, st_sr) = (ui.as_weak(), state.clone());
    {
        let st = state.clone();
        ui.on_stats_cancel(move || cancel_stats(&st));
    }
    ui.on_stats_rescan(move || {
        if let Some(ui) = w_sr.upgrade() {
            open_stats(&ui, &st_sr);
        }
    });
    let (w_ct, st_ct) = (ui.as_weak(), state.clone());
    ui.on_stats_clear_thumbs(move || {
        if let Some(ui) = w_ct.upgrade() {
            ask_clear_thumbs(&ui, &st_ct);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_place_open(move |section, index| {
        if section == 1 {
            if let Some(ui) = w.upgrade() {
                open_device_row(&ui, &st, index.max(0) as usize);
            }
            return;
        }
        let target = {
            let s = st.borrow();
            let rows = match section {
                0 => &s.side.pinned,
                1 => &s.side.devices,
                _ => &s.side.trash,
            };
            rows.get(index.max(0) as usize).map(|e| e.path.clone())
        };
        if let (Some(ui), Some(t)) = (w.upgrade(), target) {
            apply(&ui, &st, Action::Navigate(t));
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_row_open(move |index| {
        let row = st.borrow().ctl.row_name(index.max(0) as usize);
        let action = match row {
            Some((name, true)) => Action::Navigate(st.borrow().ctl.dir.join(name)),
            Some((name, false)) => st.borrow_mut().ctl.open_item(&name),
            None => Action::None,
        };
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_trash_restore(move || {
        let action = st.borrow().ctl.restore_selected();
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_trash_empty(move || {
        let action = st.borrow().ctl.empty_trash();
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_sort_by(move |column| {
        let action = st.borrow_mut().ctl.sort_by(column);
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_dialog_button(move |i| {
        let action = {
            let mut s = st.borrow_mut();
            s.ctl.pointer_used();
            s.ctl.button(i)
        };
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, action);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_job_cancel(move || {
        if let Some(ui) = w.upgrade() {
            apply(&ui, &st, Action::CancelJob);
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    ui.on_toast_expand(move || {
        let Some(ui) = w.upgrade() else { return };
        let mut s = st.borrow_mut();
        s.toasts.set_expanded(true);
        if let Some(t) = s.toasts.current() {
            set_toast_rows(&ui, &detail_rows(&t.details, t.pinned, true));
        }
    });
    let w = ui.as_weak();
    let st = state.clone();
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_toast_link2(move || {
        if let Some(ui) = w2.upgrade() {
            device_toast_button(&ui, &st2, true);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_place_eject(move |index| {
        if let Some(ui) = w2.upgrade() {
            eject_device_row(&ui, &st2, index.max(0) as usize);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_place_menu(move |index, x, y| {
        if let Some(ui) = w2.upgrade() {
            open_device_menu(&ui, &st2, index.max(0) as usize, x, y);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_ow_search(move |text| {
        if let Some(ui) = w2.upgrade() {
            open_with::search(&ui, &st2, text.as_str());
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_ow_pick(move |line| {
        if let Some(ui) = w2.upgrade() {
            open_with::pick(&ui, &st2, line.max(0) as usize);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_ow_activate(move |line| {
        if let Some(ui) = w2.upgrade() {
            open_with::activate(&ui, &st2, line.max(0) as usize);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_ow_move(move |delta| {
        if let Some(ui) = w2.upgrade() {
            open_with::step(&ui, &st2, delta);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_ow_confirm(move || {
        if let Some(ui) = w2.upgrade() {
            open_with::confirm(&ui, &st2);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_ow_cancel(move || {
        if let Some(ui) = w2.upgrade() {
            open_with::cancel(&ui, &st2);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_ow_step({
        let ui = ui.as_weak();
        let st = st.clone();
        move |forward| {
            if let Some(ui) = ui.upgrade() {
                open_with::step_focus(&ui, &st, forward);
            }
        }
    });
    ui.on_ow_key_activate({
        let ui = ui.as_weak();
        let st = st.clone();
        move |enter| {
            if let Some(ui) = ui.upgrade() {
                open_with::key_activate(&ui, &st, enter);
            }
        }
    });
    ui.on_ow_button_dir({
        let ui = ui.as_weak();
        let st = st.clone();
        move |delta| {
            if let Some(ui) = ui.upgrade() {
                open_with::button_dir(&ui, &st, delta);
            }
        }
    });
    ui.on_ow_pointer({
        let ui = ui.as_weak();
        let st = st.clone();
        move |stop| {
            if let Some(ui) = ui.upgrade() {
                open_with::pointer(&ui, &st, stop);
            }
        }
    });
    ui.on_ow_toggle_always(move || {
        if let Some(ui) = w2.upgrade() {
            open_with::toggle_always(&ui, &st2);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_unlock_submit(move |typed| {
        if let Some(ui) = w2.upgrade() {
            unlock_submit(&ui, &st2, typed.as_str());
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_unlock_cancel(move || {
        if let Some(ui) = w2.upgrade() {
            unlock_cancel(&ui, &st2);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_unlock_step(move |forward| {
        if let Some(ui) = w2.upgrade() {
            unlock_step(&ui, &st2, forward);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_unlock_arrow(move |forward| {
        if let Some(ui) = w2.upgrade() {
            unlock_arrow(&ui, &st2, forward);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_unlock_activate(move |enter, typed| {
        if let Some(ui) = w2.upgrade() {
            unlock_activate(&ui, &st2, enter, typed.as_str());
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_unlock_pointer(move || {
        if let Some(ui) = w2.upgrade() {
            unlock_pointer(&ui, &st2);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_pointer_used(move || {
        st2.borrow_mut().ctl.pointer_used();
        if let Some(ui) = w2.upgrade() {
            ui.set_dialog_focus(-1);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_unlock_toggle(move || {
        if let Some(ui) = w2.upgrade() {
            unlock_toggle(&ui, &st2);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_device_menu_pick(move |line| {
        let Some(ui) = w2.upgrade() else { return };
        {
            let mut s = st2.borrow_mut();
            s.ctl.pointer_used();
            if let Some(m) = s.ctl.device_menu.take() {
                s.ctl.return_focus(&m.opener);
            }
        }
        device_menu_pick(&ui, &st2, line.max(0) as usize);
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_menu_dismiss(move || {
        let action = st2.borrow_mut().ctl.close_menu();
        if let Some(ui) = w2.upgrade() {
            apply(&ui, &st2, action);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_menu_hovered(move |level, line, over| {
        let action =
            st2.borrow_mut()
                .ctl
                .menu_hover(level.max(0) as usize, line.max(0) as usize, over);
        if let Some(ui) = w2.upgrade() {
            apply(&ui, &st2, action);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_menu_sub_pick(move |line| {
        let action = st2.borrow_mut().ctl.menu_click(1, line.max(0) as usize);
        if let Some(ui) = w2.upgrade() {
            apply(&ui, &st2, action);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_menu_sub2_pick(move |line| {
        let action = st2.borrow_mut().ctl.menu_click(2, line.max(0) as usize);
        if let Some(ui) = w2.upgrade() {
            apply(&ui, &st2, action);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_bg_menu(move |x, y| {
        let Some(ui) = w2.upgrade() else { return };
        blur_rename(&ui, &st2);
        let action = st2.borrow_mut().ctl.open_background_menu(x, y);
        apply(&ui, &st2, action);
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    // The top bar's ⋯ opens the background menu under it.
    ui.on_overflow_menu(move || {
        let Some(ui) = w2.upgrade() else { return };
        blur_rename(&ui, &st2);
        let width = ui.window().size().width as f32 / ui.window().scale_factor();
        let action = st2
            .borrow_mut()
            .ctl
            .open_background_menu((width - 260.0).max(8.0), 48.0);
        apply(&ui, &st2, action);
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_row_menu(move |index, x, y| {
        let Some(ui) = w2.upgrade() else { return };
        blur_rename(&ui, &st2);
        let action = st2
            .borrow_mut()
            .ctl
            .open_file_menu(index.max(0) as usize, x, y);
        apply(&ui, &st2, action);
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_file_menu_pick(move |line| {
        let Some(ui) = w2.upgrade() else { return };
        let action = {
            let mut s = st2.borrow_mut();
            s.ctl.pointer_used();
            s.ctl.file_menu_pick(line.max(0) as usize)
        };
        if !matches!(action, Action::None | Action::MenuFocus) {
            redraw(&ui, &st2.borrow());
        }
        apply(&ui, &st2, action);
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_file_menu_dismiss(move || {
        let action = st2.borrow_mut().ctl.close_file_menu();
        if let Some(ui) = w2.upgrade() {
            apply(&ui, &st2, action);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_rename_edited(move |text| {
        let action = st2.borrow_mut().ctl.rename_edited(&text);
        if let Some(ui) = w2.upgrade() {
            apply(&ui, &st2, action);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_rename_commit(move || {
        // The field's own text, in case an edit hasn't been reported.
        let Some(ui) = w2.upgrade() else { return };
        let text = ui.get_rename_text();
        let action = {
            let mut s = st2.borrow_mut();
            s.ctl.rename_edited(&text);
            s.ctl.rename_commit()
        };
        apply(&ui, &st2, action);
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_rename_cancel(move || {
        let action = st2.borrow_mut().ctl.rename_cancel();
        if let Some(ui) = w2.upgrade() {
            apply(&ui, &st2, action);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_rename_blur(move || {
        if let Some(ui) = w2.upgrade() {
            blur_rename(&ui, &st2);
        }
    });
    let (w2, st2) = (ui.as_weak(), state.clone());
    ui.on_stats_eject(move |index| {
        let Some(ui) = w2.upgrade() else { return };
        let id = {
            let s = st2.borrow();
            let mount = ui
                .get_stat_disks()
                .row_data(index.max(0) as usize)
                .map(|d| PathBuf::from(d.mount.as_str()));
            mount.and_then(|m| {
                s.side
                    .devices
                    .iter()
                    .find(|r| r.path == m)
                    .and_then(|r| r.drive.clone())
            })
        };
        if let Some(id) = id {
            eject_drive(&ui, &st2, &id, false);
        }
    });
    let (w3, st3) = (ui.as_weak(), state.clone());
    ui.on_parked_toast_link(move |index| {
        let Some(ui) = w3.upgrade() else { return };
        let i = index.max(0) as usize;
        let height = window_height(&ui);
        let action = st3
            .borrow()
            .toasts
            .visible_parked(height)
            .get(i)
            .map(|t| t.action.clone())
            .unwrap_or_default();
        if action == TOAST_DISMISS {
            st3.borrow_mut().toasts.dismiss_visible(i, height);
            bind_toasts(&ui, &st3);
            return;
        }
        if action == DROP_WAIT_CANCEL {
            cancel_drop_wait(&ui, &st3);
        }
    });
    let (w_more, st_more) = (ui.as_weak(), state.clone());
    ui.on_parked_more_expand(move || {
        let Some(ui) = w_more.upgrade() else { return };
        st_more.borrow_mut().toasts.set_stack_expanded(true);
        bind_toasts(&ui, &st_more);
    });
    let (w_fewer, st_fewer) = (ui.as_weak(), state.clone());
    ui.on_parked_more_collapse(move || {
        let Some(ui) = w_fewer.upgrade() else { return };
        st_fewer.borrow_mut().toasts.set_stack_expanded(false);
        bind_toasts(&ui, &st_fewer);
    });
    ui.on_toast_link(move || {
        let Some(ui) = w.upgrade() else { return };
        if device_toast_button(&ui, &st, false) {
            return;
        }
        if ui.get_toast_action() == TOAST_DISMISS {
            st.borrow_mut().toasts.dismiss();
            bind_toasts(&ui, &st);
            return;
        }
        if ui.get_toast_details().row_count() > 0 || !ui.get_toast_pin().is_empty() {
            let open = {
                let mut s = st.borrow_mut();
                let open = !s.toasts.current().is_some_and(|t| t.open);
                s.toasts.set_open(open);
                open
            };
            ui.set_toast_open(open);
            return;
        }
        if ui.get_toast_action() == DROP_WAIT_CANCEL {
            cancel_drop_wait(&ui, &st);
            return;
        }
        let items = std::mem::take(&mut st.borrow_mut().undo);
        if items.is_empty() {
            return;
        }
        // Restoring renames on the job thread like any other job, so a
        // slow drive never stalls the window.
        hide_front_toast(&ui, &st, true);
        apply(&ui, &st, Action::Run(Job::restore(items)));
    });
    Ok(ui)
}

const WATCH_DEBOUNCE_MS: u64 = 200;
/// A folder that never goes quiet still refreshes this often.
const WATCH_MAX_WAIT_MS: u64 = 1500;

fn debounce() -> crate::model::Debounce {
    crate::model::Debounce::new(Duration::from_millis(WATCH_DEBOUNCE_MS))
        .max_wait(Duration::from_millis(WATCH_MAX_WAIT_MS))
}

/// Whether a finished refresh walked the open folder up to an ancestor.
/// Queued drops must be flushed against `open` before [`Controller::land`]
/// applies such a result, or an unresolved drop is grouped into the parent.
fn refresh_walks_up(read: &ReadResult, open: &Path) -> bool {
    read.kind == ReadKind::Refresh && matches!(&read.result, Ok((dir, _)) if dir.as_path() != open)
}

/// Drain queued external drops into copy jobs once nothing is holding
/// them back: no dialog is open and no navigation is in flight. Each path
/// keeps the destination frozen when it arrived; one still open (dropped
/// mid-navigation) goes to the folder that is open now.
fn flush_drops(ui: &AppWindow, st: &Shared) {
    if st.borrow().ctl.dialog.is_some() || st.borrow().ctl.nav_in_flight() {
        return; // keep them queued until the dialog closes or the folder lands
    }
    let dropped = std::mem::take(&mut *st.borrow().dropped.borrow_mut());
    if dropped.is_empty() {
        return;
    }
    let by_dest = group_drops(dropped, &st.borrow().ctl.dir);
    let (mut here, mut itself, mut jobs) = (0, 0, 0);
    for (dest, paths) in by_dest {
        let plan = ops::external_drop(&paths, &dest);
        here += plan.already_here;
        itself += plan.into_itself;
        jobs += plan.jobs.len();
        for job in plan.jobs {
            apply(ui, st, Action::Run(job)); // queued behind a running job
        }
    }
    if let Some((text, details)) = drop_notice(jobs, here, itself) {
        show_toast(ui, st, "", text, details, false, "");
    }
}

/// A path another app dropped, with its frozen destination if any.
pub type DroppedPath = (PathBuf, Option<PathBuf>);

/// Group dropped paths into one batch per destination. A path dropped
/// during a navigation has none yet and goes to `open`: the new folder if
/// the read landed, the old one if it failed.
pub fn group_drops(dropped: Vec<DroppedPath>, open: &Path) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let mut by_dest: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    for (path, dest) in dropped {
        let dest = dest.unwrap_or_else(|| open.to_path_buf());
        match by_dest.iter_mut().find(|(d, _)| *d == dest) {
            Some((_, paths)) => paths.push(path),
            None => by_dest.push((dest, vec![path])),
        }
    }
    by_dest
}

/// The notice after a drop that copied nothing, or that skipped a
/// folder dropped into itself.
pub fn drop_notice(jobs: usize, here: usize, itself: usize) -> Option<(String, Vec<String>)> {
    const SELF: &str = "Can't copy a folder into itself";
    if itself == 0 {
        return (jobs == 0 && here > 0).then(|| {
            (
                "Nothing to copy".into(),
                vec![format!("{} already in this folder", ops::count(here))],
            )
        });
    }
    if jobs == 0 && here == 0 {
        return Some((SELF.into(), Vec::new()));
    }
    if jobs == 0 {
        return Some((
            "Nothing to copy".into(),
            vec![
                format!("{} already in this folder", ops::count(here)),
                SELF.into(),
            ],
        ));
    }
    // Some items are copying; mention the self-drop on its own.
    Some((SELF.into(), Vec::new()))
}

/// The toast's leading glyph: warning, error, info, or a check for a
/// finished action.
pub fn toast_glyph(tone: &str) -> &'static str {
    match tone {
        "warning" => "󰀦",
        "danger" => "󰅙",
        "info" => "󰋽",
        _ => "󰄬",
    }
}

/// Whether a failed watch should toast that live refresh is unavailable.
/// A path that is already gone (the folder was just deleted, or is no
/// longer a directory) walks up to a parent on the next refresh; don't
/// claim it can't be watched.
pub fn watch_warns_on_failure(dir: &Path) -> bool {
    !watch_path_is_gone(dir)
}

/// The open folder is gone or is no longer a directory, matching
/// [`Error::is_gone`]: ENOENT, or ENOTDIR when an ancestor was replaced
/// by a file.
fn watch_path_is_gone(dir: &Path) -> bool {
    match std::fs::symlink_metadata(dir) {
        Err(e) => matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENOTDIR)),
        Ok(m) => !m.is_dir(),
    }
}

/// How long a drop may wait on a dialog or an in-flight navigation before
/// the user is told, and before the drop is cancelled.
pub const DROP_WAIT_TOAST: Duration = Duration::from_secs(2);
pub const DROP_WAIT_LIMIT: Duration = Duration::from_secs(15);

/// The action on the hung-drop toast. Clicking it drops the queue so a
/// later flush cannot complete the copy.
pub const DROP_WAIT_CANCEL: &str = "Cancel";

/// 2s notice: typographic ellipsis; `X` is the drop destination.
pub fn drop_wait_toast(name: &str) -> String {
    format!("Waiting to drop into {name}…")
}

/// 15s notice after the drop is cancelled because it never proceeded.
pub fn drop_wait_cancelled(name: &str) -> String {
    format!("Cancelled the drop into {name}")
}

/// The folder name used as `X` in hung-drop toasts: the first frozen
/// drop destination if any, otherwise the in-flight navigation's target
/// (an unresolved mid-navigation drop lands there if the read succeeds),
/// otherwise the open folder.
pub fn drop_wait_name(dropped: &[DroppedPath], open: &Path, nav_target: Option<&Path>) -> String {
    let dest = dropped
        .iter()
        .find_map(|(_, d)| d.as_deref())
        .or(nav_target)
        .unwrap_or(open);
    crate::ops::folder_name(dest)
}

/// A drop queue that cannot be flushed yet, and how long it has waited.
#[derive(Clone, Debug)]
pub struct DropWait {
    since: std::time::Instant,
    toasted: bool,
}

impl DropWait {
    pub fn start(now: std::time::Instant) -> Self {
        Self {
            since: now,
            toasted: false,
        }
    }

    pub fn tick(&mut self, now: std::time::Instant) -> DropWaitTick {
        let waited = now.saturating_duration_since(self.since);
        if waited >= DROP_WAIT_LIMIT {
            DropWaitTick::AutoCancel
        } else if waited >= DROP_WAIT_TOAST && !self.toasted {
            self.toasted = true;
            DropWaitTick::Toast
        } else {
            DropWaitTick::Hold
        }
    }
}

/// What to do for a drop still held at `now`, or once it is no longer held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropWaitTick {
    /// Still held, and the 2s toast is not due (or already showing).
    Hold,
    /// The wait ended because the drop flushed or the user cancelled it.
    Clear,
    /// Show "Waiting to drop into X…" with Cancel, and keep it up.
    Toast,
    /// 15s elapsed: drop the queue and tell the user.
    AutoCancel,
}

/// Advance a held-drop wait with a controllable clock. `held` is true
/// while the queue is non-empty and a dialog or navigation is blocking
/// [`flush_drops`].
pub fn tick_held_drop(
    wait: &mut Option<DropWait>,
    held: bool,
    now: std::time::Instant,
) -> DropWaitTick {
    if !held {
        return if wait.take().is_some() {
            DropWaitTick::Clear
        } else {
            DropWaitTick::Hold
        };
    }
    wait.get_or_insert_with(|| DropWait::start(now)).tick(now)
}

fn drops_held(st: &Shared) -> bool {
    let s = st.borrow();
    !s.dropped.borrow().is_empty() && (s.ctl.dialog.is_some() || s.ctl.nav_in_flight())
}

fn drop_wait_name_from(st: &Shared) -> String {
    let s = st.borrow();
    let dropped = s.dropped.borrow();
    drop_wait_name(&dropped, &s.ctl.dir, s.ctl.nav_target())
}

fn tick_drop_wait(ui: &AppWindow, st: &Shared, now: std::time::Instant) {
    let held = drops_held(st);
    let tick = {
        let mut s = st.borrow_mut();
        tick_held_drop(&mut s.drop_wait, held, now)
    };
    match tick {
        DropWaitTick::Hold => {}
        DropWaitTick::Clear => {
            st.borrow_mut().drop_wait_toast_gen = 0;
            st.borrow_mut().toasts.drop_matching(|t| t.drop_wait);
            bind_toasts(ui, st);
        }
        DropWaitTick::Toast => {
            let name = drop_wait_name_from(st);
            push_toast(
                ui,
                st,
                Toast {
                    tone: "info".into(),
                    text: drop_wait_toast(&name),
                    action: DROP_WAIT_CANCEL.into(),
                    sticky: true,
                    drop_wait: true,
                    ..Toast::default()
                },
            );
            let gen = st.borrow().toasts.gen();
            st.borrow_mut().drop_wait_toast_gen = gen;
        }
        DropWaitTick::AutoCancel => {
            let name = drop_wait_name_from(st);
            st.borrow().dropped.borrow_mut().clear();
            let mut s = st.borrow_mut();
            s.drop_wait = None;
            s.drop_wait_toast_gen = 0;
            s.toasts.drop_matching(|t| t.drop_wait);
            drop(s);
            show_toast(
                ui,
                st,
                "info",
                drop_wait_cancelled(&name),
                Vec::new(),
                false,
                "",
            );
        }
    }
}

/// Stop a hung drop so a later flush cannot complete it. The 2s toast
/// goes away; the 15s cancelled notice is not shown, because the user
/// already chose Cancel.
fn cancel_drop_wait(ui: &AppWindow, st: &Shared) {
    st.borrow().dropped.borrow_mut().clear();
    let mut s = st.borrow_mut();
    s.drop_wait = None;
    s.drop_wait_toast_gen = 0;
    s.toasts.drop_matching(|t| t.drop_wait);
    drop(s);
    bind_toasts(ui, st);
}

/// The one-time neutral notice for a folder without a live watch.
pub fn watch_fallback_notice(dir: &Path) -> (String, Vec<String>) {
    (
        "Live refresh is unavailable here".into(),
        vec![format!(
            "{} can't be watched; checking it every {} s instead.",
            dir.display(),
            crate::watch::SLOW_POLL.as_secs()
        )],
    )
}

/// Follow the open folder and reread it, off the UI thread, once outside
/// changes settle, keeping the selection (by name) and the scroll offset.
fn poll_watch(ui: &AppWindow, st: &Shared) {
    flush_drops(ui, st);
    let now = std::time::Instant::now();
    tick_drop_wait(ui, st, now);
    let warn = arm_watch(st, now);
    if let Some(dir) = warn {
        show_toast(
            ui,
            st,
            "info",
            watch_fallback_notice(&dir).0,
            watch_fallback_notice(&dir).1,
            false,
            "",
        );
    }
    let mut s = st.borrow_mut();
    let s = &mut *s;
    if let Some(w) = &s.watch {
        if w.pending() {
            s.debounce.push(now);
        }
    } else if let Some(f) = &mut s.fallback {
        if f.poll_due(now) {
            s.debounce.push(now);
        }
    }
    if s.ctl.idle() && s.debounce.ready(now) {
        start_read(s.ctl.begin_refresh());
    }
}

/// The theme to switch to when the document at `path` differs from
/// `current`; a missing, unreadable or foreign document keeps the look.
fn theme_update(current: &crate::theme::Theme, path: &Path) -> Option<crate::theme::Theme> {
    let next = crate::theme::Theme::load_path(path).ok()?;
    (next != *current).then_some(next)
}

/// Live follow of the desktop theme. The watch on the state directory
/// fires on any event (the document is replaced atomically, which the
/// directory watch sees); without one, the document is reread on the
/// same slow poll an unwatchable folder gets. A changed theme crossfades
/// in; an unchanged one is left alone so the fade never restarts.
fn poll_theme(ui: &AppWindow, st: &Shared) {
    let now = std::time::Instant::now();
    let mut s = st.borrow_mut();
    let due = match &s.theme_watch {
        Some(w) => w.pending(),
        None => {
            let due = now >= s.theme_poll;
            if due {
                s.theme_poll = now + crate::watch::SLOW_POLL;
            }
            due
        }
    };
    if due {
        let path = crate::theme::state_theme_path();
        if let Some(theme) = theme_update(&s.theme, &path) {
            s.theme = theme.clone();
            apply_theme(ui, &theme);
        }
    }
}

/// Run a read on a worker thread and land it on the UI thread as soon as
/// it finishes.
fn start_read(ticket: Option<ReadTicket>) {
    let Some(ticket) = ticket else { return };
    if SCRIPTED.with(|s| s.get()) {
        PENDING_READS.with(|p| p.borrow_mut().push_back(ticket));
        return;
    }
    std::thread::spawn(move || {
        let (read, follow) = ticket.perform_listing();
        let _ = slint::invoke_from_event_loop(move || {
            with_state(|ui, st| landed(&ui, st, read));
        });
        if let Some((gen, dir, entries)) = follow {
            if let Some(counts) = count_subfolders(&dir, &entries) {
                let _ = slint::invoke_from_event_loop(move || {
                    with_state(|ui, st| land_counts(&ui, st, gen, dir, counts));
                });
            }
        }
    });
}

/// Apply a finished count pass: keep the listing and scroll, fill in
/// folder sizes that were left blank (or kept from a previous reread).
fn land_counts(
    ui: &AppWindow,
    st: &Shared,
    gen: u64,
    dir: PathBuf,
    counts: std::collections::HashMap<OsString, usize>,
) {
    let mut s = st.borrow_mut();
    if !s.ctl.apply_counts(gen, &dir, counts) {
        return;
    }
    let (list_y, grid_y) = (ui.get_list_scroll(), ui.get_grid_scroll());
    redraw(ui, &s);
    ui.set_list_scroll(list_y);
    ui.set_grid_scroll(grid_y);
}

/// Walk selected folders off the UI thread (or immediately when
/// scripted). Closing Properties trips the cancel flag.
fn start_folder_size(ui: &AppWindow, st: &Shared) {
    let Some((gen, cancel, roots)) = st
        .borrow()
        .ctl
        .folder_size
        .as_ref()
        .map(|s| (s.gen, s.cancel.clone(), s.roots.clone()))
    else {
        return;
    };
    let hold = FOLDER_SIZE_HOLD.with(|c| c.get());
    if SCRIPTED.with(|s| s.get()) {
        let mut progress = crate::foldersize::count(&roots, &cancel, |_| {});
        if hold && progress.done {
            progress.done = false;
        }
        land_folder_size(ui, st, gen, progress);
        return;
    }
    std::thread::spawn(move || {
        let mut last = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(250))
            .unwrap_or_else(std::time::Instant::now);
        let progress = crate::foldersize::count(&roots, &cancel, |p| {
            if last.elapsed() < std::time::Duration::from_millis(250) {
                return;
            }
            last = std::time::Instant::now();
            let progress = p.clone();
            let _ = slint::invoke_from_event_loop(move || {
                with_state(|ui, st| land_folder_size(&ui, st, gen, progress));
            });
        });
        let _ = slint::invoke_from_event_loop(move || {
            with_state(|ui, st| land_folder_size(&ui, st, gen, progress));
        });
    });
}

fn land_folder_size(ui: &AppWindow, st: &Shared, gen: u64, progress: crate::foldersize::Progress) {
    if st.borrow_mut().ctl.apply_folder_size(gen, progress) {
        redraw(ui, &st.borrow());
    }
}

/// Show a finished read: a navigation or fallback starts at the top, a
/// reread keeps the scroll offset; errors keep the folder and toast.
fn landed(ui: &AppWindow, st: &Shared, read: ReadResult) {
    let kind = read.kind;
    // A refresh that walked up because the open folder is gone must flush
    // queued drops against that folder first. Otherwise a drop still open
    // from a mid-navigation wait resolves into the parent once ctl.dir
    // moves, and a frozen dest aimed at the vanished folder sits until a
    // later tick. Flushing now starts the copies at their intended target
    // (they fail cleanly if it is already gone) instead of misdirecting
    // them into the ancestor.
    if refresh_walks_up(&read, &st.borrow().ctl.dir) {
        // The drive under the open folder went away: say so rather than
        // dropping into the folder it was mounted in. While Robin ejects
        // it, hold the folder until the eject lands and goes Home.
        if on_ejecting(&st.borrow()) {
            st.borrow_mut().ctl.drop_refresh();
            return;
        }
        let gone = gone_under(&st.borrow());
        if let Some(g) = gone {
            show_gone(ui, st, g);
            return;
        }
        flush_drops(ui, st);
    }
    let mut s = st.borrow_mut();
    let landed = s.ctl.land(read);
    sync_drop_dest(&s);
    match landed {
        Landed::Stale | Landed::Unchanged => {}
        Landed::Shown { moved } => {
            s.read_error = None;
            // A waiting phone's top folder listed its storages: it has
            // allowed access, so its row stops being muted.
            let dir = s.ctl.dir.clone();
            let listed = !s.ctl.listing.entries().is_empty();
            for d in s.dev.drives.iter_mut().flatten() {
                if d.waiting && listed && d.mounted() == Some(dir.as_path()) {
                    d.waiting = false;
                }
            }
            start_side(&mut s);
            let pending_action = take_pending(&mut s);
            let (list_y, grid_y) = (ui.get_list_scroll(), ui.get_grid_scroll());
            redraw(ui, &s);
            if let Some(action) = pending_action {
                drop(s);
                apply(ui, st, action);
                return;
            }
            if moved {
                ui.set_list_scroll(0.0);
                ui.set_grid_scroll(0.0);
            } else {
                ui.set_list_scroll(list_y);
                ui.set_grid_scroll(grid_y);
            }
        }
        Landed::Failed(e) => {
            let text = e.to_string();
            redraw(ui, &s);
            if kind == ReadKind::Refresh {
                if s.read_error.as_deref() == Some(text.as_str()) {
                    return;
                }
                s.read_error = Some(text.clone());
            }
            if s.ctl.take_refresh_due() {
                start_read(s.ctl.begin_refresh());
            }
            if !s.ctl.toasts_failure(kind) {
                return;
            }
            drop(s);
            show_toast(ui, st, "danger", text, Vec::new(), false, "");
        }
    }
}

/// Keep a watch on the open folder: re-arm after navigation or when the
/// folder was replaced, back off when it can't be watched. Returns the
/// folder to warn about the first time its watch fails.
fn arm_watch(st: &Shared, now: std::time::Instant) -> Option<PathBuf> {
    let mut s = st.borrow_mut();
    let s = &mut *s;
    let dir = s.ctl.dir.clone();
    if s.watch
        .as_ref()
        .is_some_and(|w| w.dir() == dir && !w.stale())
    {
        return None;
    }
    if s.watch
        .as_ref()
        .is_some_and(|w| w.dir() == dir && w.stale())
    {
        // Deleted, renamed or replaced: reread whatever is there now.
        s.debounce.push(now);
    } else if s.fallback.as_ref().map(|f| f.dir()) != Some(dir.as_path()) {
        s.debounce = debounce();
        s.fallback = None;
        s.read_error = None;
    }
    s.watch = None;
    if s.fallback.as_ref().is_some_and(|f| !f.may_retry(now)) {
        return None;
    }
    match crate::watch::Watch::new(&dir) {
        Ok(w) => {
            s.watch = Some(w);
            s.fallback = None;
            None
        }
        Err(_) => {
            if watch_path_is_gone(&dir) {
                // Just deleted or replaced: the refresh walks up (or
                // rereads whatever is here now). Don't claim live refresh
                // is unavailable.
                s.debounce.push(now);
                return None;
            }
            let f = match &mut s.fallback {
                Some(f) => {
                    f.failed_again(now);
                    f
                }
                None => s.fallback.insert(crate::watch::Fallback::new(&dir, now)),
            };
            f.take_warning().then_some(dir)
        }
    }
}

/// Point inbound drops at the open folder, or at nothing yet while a
/// navigation is in flight.
fn sync_drop_dest(s: &State) {
    let want = (!s.ctl.nav_in_flight()).then(|| s.ctl.dir.clone());
    if *s.drop_dest.borrow() != want {
        *s.drop_dest.borrow_mut() = want;
    }
}

/// Write the view settings when one changed. A failed write only
/// means they aren't remembered next launch.
fn remember_prefs(s: &State) {
    let Some(path) = &s.prefs_path else { return };
    let now = s.ctl.prefs();
    if now != s.prefs_saved.get() {
        let _ = now.save(path);
        s.prefs_saved.set(now);
    }
}

/// Filmstrip tiles shown at once (DESIGN §5).
pub const STRIP_TILES: usize = 11;

/// The viewer's info panel docks beside the picture from this window
/// width up; narrower, it floats over the picture. Mirrors `info-docked`
/// in app.slint.
pub const INFO_DOCK_MIN: f32 = 720.0;

/// How much width the open info panel takes from the picture in a
/// window `width` wide: 300 plus its 16px inset either side when docked,
/// nothing when it floats.
pub fn info_dock(info: bool, width: f32) -> f32 {
    if info && width >= INFO_DOCK_MIN {
        332.0
    } else {
        0.0
    }
}

/// A decoded picture, or why there is none.
type Decoded = std::result::Result<Arc<image::RgbaImage>, crate::picture::Why>;

/// Pixels ready for Slint, made on a worker: Slint images can't cross
/// threads, but their buffers can.
type Px = slint::SharedPixelBuffer<slint::Rgba8Pixel>;

/// Longest side of the pixels handed to Slint for the open picture.
/// Bigger pictures are shrunk on the worker; zoom still uses their real
/// size, so past this they are drawn upscaled.
const SHOWN_SIDE: u32 = 4096;

/// Filmstrip tiles kept decoded; older ones are dropped past this.
const TILE_CACHE: usize = 64;
/// Longest side of a filmstrip tile's pixels.
const TILE_SIDE: u32 = 144;
/// A decode still running shows the spinner and "Loading…" only after
/// this long, so fast JPEGs never flicker.
const LOADING_AFTER_MS: u64 = 150;

/// A tile: its blurred stand-in and it as shown, or `None` when it has
/// no picture (videos without a cached frame).
type Tile = Option<(slint::Image, slint::Image)>;

#[derive(Default)]
struct Pics {
    /// Bumped whenever the viewer closes: work started before lands stale.
    gen: u64,
    /// A turned copy being made: (path, turns).
    turning: Option<(PathBuf, u8)>,
    /// The last picture decoded; kept on screen while the next loads.
    full: Option<(PathBuf, Decoded)>,
    /// It as shown, turned: (path, turns, image).
    shown: Option<(PathBuf, u8, slint::Image)>,
    /// The picture asked for, while it decodes.
    want: Option<PathBuf>,
    decodes: crate::picture::Decodes<PathBuf>,
    tiles: std::collections::HashMap<PathBuf, Tile>,
    /// Tile paths, oldest first, for evicting.
    tile_order: VecDeque<PathBuf>,
    /// Tiles being made now (one batch at a time).
    tiles_pending: std::collections::HashSet<PathBuf>,
    spinner: Option<slint::Timer>,
    /// What the current picture's EXIF says (CAMERA, LOCATION).
    photo: Option<(PathBuf, crate::photo::Photo)>,
    /// The slideshow's next still, decoded ahead so a slow decode never
    /// stretches the interval; and the one being decoded now.
    pre: Option<(PathBuf, Preloaded)>,
    pre_pending: Option<PathBuf>,
}

/// A still decoded ahead of the slideshow, ready to show.
type Preloaded = (
    std::result::Result<(Arc<image::RgbaImage>, Px), crate::picture::Why>,
    crate::photo::Photo,
);

impl Pics {
    /// Show a decoded still now: the current picture, its turn reset.
    fn adopt(&mut self, path: PathBuf, (pic, photo): Preloaded) {
        self.want = None;
        self.spinner = None;
        self.turning = None;
        self.shown = None;
        let pic = pic.map(|(img, px)| {
            self.shown = Some((path.clone(), 0, slint::Image::from_rgba8(px)));
            img
        });
        self.photo = Some((path.clone(), photo));
        self.full = Some((path, pic));
    }

    /// The viewer closed: drop every picture, and make whatever is still
    /// decoding land stale instead of starting what waited behind it.
    fn close(&mut self) {
        let mut decodes = std::mem::take(&mut self.decodes);
        decodes.cancel();
        *self = Pics {
            gen: self.gen + 1,
            decodes,
            ..Pics::default()
        };
    }
}

/// `img` turned `turns` quarter turns clockwise and shrunk to fit
/// `max`×`max`, as pixels for Slint. Runs on a worker.
fn prepare(img: &image::RgbaImage, turns: u8, max: u32) -> Px {
    let (w, h) = img.dimensions();
    let shrunk;
    let img = if w > max || h > max {
        shrunk = image::DynamicImage::ImageRgba8(img.clone())
            .resize(max, max, image::imageops::FilterType::Triangle)
            .into_rgba8();
        &shrunk
    } else {
        img
    };
    let turned = match turns % 4 {
        0 => None,
        1 => Some(image::imageops::rotate90(img)),
        2 => Some(image::imageops::rotate180(img)),
        _ => Some(image::imageops::rotate270(img)),
    };
    let img = turned.as_ref().unwrap_or(img);
    let (w, h) = img.dimensions();
    Px::clone_from_slice(img.as_raw(), w, h)
}

/// Work for a decode thread.
#[derive(Clone)]
enum DecodeJob {
    Full {
        gen: u64,
        ticket: u64,
        path: PathBuf,
    },
    /// The slideshow's next still, ahead of time.
    Pre { gen: u64, path: PathBuf },
    Turn {
        gen: u64,
        path: PathBuf,
        img: Arc<image::RgbaImage>,
        turns: u8,
    },
    Tiles {
        gen: u64,
        paths: Vec<PathBuf>,
        cache: Option<PathBuf>,
    },
}

#[cfg(test)]
impl DecodeJob {
    /// Tests name a file `panic-decode…` to make its decode panic.
    fn names_panic(&self) -> bool {
        let named = |p: &Path| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("panic-decode"))
        };
        match self {
            DecodeJob::Full { path, .. }
            | DecodeJob::Pre { path, .. }
            | DecodeJob::Turn { path, .. } => named(path),
            DecodeJob::Tiles { paths, .. } => paths.iter().any(|p| named(p)),
        }
    }
}

/// A finished [`DecodeJob`], sent back to the UI thread. Plain pixels:
/// Slint images are made on the UI thread.
enum DecodeDone {
    Full {
        gen: u64,
        ticket: u64,
        path: PathBuf,
        pic: std::result::Result<(Arc<image::RgbaImage>, Px), crate::picture::Why>,
        photo: crate::photo::Photo,
    },
    Pre {
        gen: u64,
        path: PathBuf,
        pre: Preloaded,
    },
    Turn {
        gen: u64,
        path: PathBuf,
        turns: u8,
        px: Px,
    },
    /// Per path: the tile and its blurred stand-in.
    Tiles(u64, Vec<(PathBuf, Option<(Px, Px)>)>),
}

impl DecodeJob {
    fn perform(self) -> DecodeDone {
        #[cfg(test)]
        if self.names_panic() {
            panic!("test: decoder panic");
        }
        match self {
            DecodeJob::Full { gen, ticket, path } => {
                let (pic, photo) = decode_full(&path);
                DecodeDone::Full {
                    gen,
                    ticket,
                    path,
                    pic,
                    photo,
                }
            }
            DecodeJob::Pre { gen, path } => DecodeDone::Pre {
                gen,
                pre: decode_full(&path),
                path,
            },
            DecodeJob::Turn {
                gen,
                path,
                img,
                turns,
            } => DecodeDone::Turn {
                gen,
                px: prepare(&img, turns, SHOWN_SIDE),
                path,
                turns,
            },
            DecodeJob::Tiles { gen, paths, cache } => DecodeDone::Tiles(
                gen,
                paths
                    .into_iter()
                    .map(|p| {
                        let t = crate::picture::tile(&p, TILE_SIDE, cache.as_deref()).ok();
                        let t = t.map(|t| {
                            let blurred = image::imageops::blur(&t, 4.0);
                            (prepare(&t, 0, TILE_SIDE), prepare(&blurred, 0, TILE_SIDE))
                        });
                        (p, t)
                    })
                    .collect(),
            ),
        }
    }
}

/// What `job` becomes if decoding it panics: no picture, and the same
/// ticket, generation and paths, so it lands like any other failure and
/// frees its slot.
fn panicked(job: DecodeJob) -> DecodeDone {
    let unreadable = || {
        (
            Err(crate::picture::Why::Unreadable),
            crate::photo::Photo::default(),
        )
    };
    match job {
        DecodeJob::Full { gen, ticket, path } => DecodeDone::Full {
            gen,
            ticket,
            path,
            pic: Err(crate::picture::Why::Unreadable),
            photo: crate::photo::Photo::default(),
        },
        DecodeJob::Pre { gen, path } => DecodeDone::Pre {
            gen,
            pre: unreadable(),
            path,
        },
        // Landed for another turn count, so it is dropped as stale and
        // the picture stays as it was.
        DecodeJob::Turn {
            gen, path, turns, ..
        } => DecodeDone::Turn {
            gen,
            px: Px::new(0, 0),
            path,
            turns: turns.wrapping_add(1),
        },
        DecodeJob::Tiles { gen, paths, .. } => {
            DecodeDone::Tiles(gen, paths.into_iter().map(|p| (p, None)).collect())
        }
    }
}

/// Run a decode job, turning a panic in a decoder into "unreadable".
/// Without this a panicking decode would kill its thread before it
/// reported back, and its [`crate::picture::MAX_IN_FLIGHT`] slot (or the
/// filmstrip's pending tiles) would stay taken for good.
fn guard_decode(job: DecodeJob) -> DecodeDone {
    let failed = job.clone();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.perform()))
        .unwrap_or_else(|_| panicked(failed))
}

/// Decode a still for the viewer with its EXIF, on a worker.
fn decode_full(path: &Path) -> Preloaded {
    match crate::picture::full(path) {
        Ok((img, photo)) => {
            let px = prepare(&img, 0, SHOWN_SIDE);
            (Ok((Arc::new(img), px)), photo)
        }
        Err(why) => (Err(why), crate::photo::Photo::default()),
    }
}

/// Run a decode on a worker thread (or hold it for the render harness).
fn start_decode(job: DecodeJob) {
    if SCRIPTED.with(|s| s.get()) {
        PENDING_DECODES.with(|p| p.borrow_mut().push_back(job));
        return;
    }
    std::thread::spawn(move || {
        let done = guard_decode(job);
        let _ = slint::invoke_from_event_loop(move || {
            with_state(|ui, st| decode_landed(&ui, st, done));
        });
    });
}

thread_local! {
    static SHOW_SKIP_QUEUED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// During a slideshow, a still whose decode failed (corrupt, or a HEIC
/// variant Robin can't decode) is skipped rather than shown as an error:
/// the show moves on to the next still, as its timer would. A slow
/// decode is not a failure, so it is waited for. Returns true when every
/// still failed and none played, so the show stopped on the error view.
fn skip_undecodable_slide(ui: &AppWindow, st: &Shared) -> bool {
    let mut seen = std::collections::HashSet::new();
    loop {
        let mut s = st.borrow_mut();
        let dir = s.ctl.dir.clone();
        let Some(v) = s.ctl.viewer.as_ref().filter(|v| v.show.is_some()) else {
            return false;
        };
        let path = dir.join(v.current());
        let (failed, decoded) = {
            let pics = s.pics.borrow();
            let failed = pics
                .full
                .as_ref()
                .is_some_and(|f| f.0 == path && f.1.is_err())
                || pics
                    .pre
                    .as_ref()
                    .is_some_and(|p| p.0 == path && p.1 .0.is_err());
            let decoded = pics
                .full
                .as_ref()
                .is_some_and(|f| f.0 == path && f.1.is_ok())
                || pics.shown.as_ref().is_some_and(|p| p.0 == path);
            (failed, decoded)
        };
        if !failed {
            if decoded {
                if let Some(v) = s.ctl.viewer.as_mut() {
                    v.show_decoded(true);
                }
            }
            return false;
        }
        let v = s.ctl.viewer.as_mut().expect("checked above");
        if v.show_decoded(false) {
            // Every still in the folder failed, and none played.
            return true;
        }
        if !seen.insert(v.index) {
            // Round again: every still left in the show is broken.
            return false;
        }
        match v.show_next() {
            // Every other still is gone or this is the last one.
            None => return false,
            Some(i) => {
                v.go(i);
            }
        }
        drop(s);
        let _ = ui;
    }
}

/// The muted toast after a show that couldn't play any photo.
const SHOW_NONE_PLAYED: &str = "Couldn't play any photos in this folder";

/// A decode finished: keep it if it is still wanted, start what waited.
fn decode_landed(ui: &AppWindow, st: &Shared, done: DecodeDone) {
    let s = st.borrow();
    {
        let mut pics = s.pics.borrow_mut();
        let current = pics.gen;
        match done {
            DecodeDone::Full {
                gen,
                ticket,
                path,
                pic,
                photo,
            } => {
                // Always counted off, so a close can't leave a slot taken.
                let (wanted, next) = pics.decodes.finish(ticket);
                if let Some((ticket, path)) = next {
                    start_decode(DecodeJob::Full {
                        gen: current,
                        ticket,
                        path,
                    });
                }
                // Started before a close: nothing waits for it now.
                if gen != current || !wanted || pics.want.as_ref() != Some(&path) {
                    return;
                }
                pics.adopt(path, (pic, photo));
            }
            DecodeDone::Pre { gen, path, pre } => {
                if gen != current || pics.pre_pending.as_ref() != Some(&path) {
                    return;
                }
                pics.pre_pending = None;
                pics.pre = Some((path, pre));
            }
            DecodeDone::Turn {
                gen,
                path,
                turns,
                px,
            } => {
                if gen != current || pics.turning.as_ref() != Some(&(path.clone(), turns)) {
                    return;
                }
                pics.turning = None;
                if pics.full.as_ref().map(|f| &f.0) == Some(&path) {
                    pics.shown = Some((path, turns, slint::Image::from_rgba8(px)));
                }
            }
            DecodeDone::Tiles(gen, done) => {
                if gen != current {
                    return;
                }
                for (path, pic) in done {
                    pics.tiles_pending.remove(&path);
                    let tile = pic.map(|(shown, blurred)| {
                        (
                            slint::Image::from_rgba8(blurred),
                            slint::Image::from_rgba8(shown),
                        )
                    });
                    if pics.tiles.insert(path.clone(), tile).is_none() {
                        pics.tile_order.push_back(path);
                    }
                }
                while pics.tiles.len() > TILE_CACHE {
                    let Some(old) = pics.tile_order.pop_front() else {
                        break;
                    };
                    pics.tiles.remove(&old);
                }
            }
        }
    }
    drop(s);
    let mut none_played = skip_undecodable_slide(ui, st);
    sync_viewer(ui, &st.borrow());
    // The next still may have been decoded ahead and failed too.
    none_played |= skip_undecodable_slide(ui, st);
    sync_viewer(ui, &st.borrow());
    if none_played {
        show_toast(ui, st, "", SHOW_NONE_PLAYED.into(), Vec::new(), false, "");
    }
}

/// Start a program detached from Robin: no shared stdio, and a thread
/// reaps it so it never lingers as a zombie. Renders and tests record
/// the argv instead of running anything.
fn launch(ui: &AppWindow, st: &Shared, argv: Vec<OsString>) {
    launch_in(ui, st, argv, None);
}

/// [`launch`] in `cwd`, which is what "Open terminal here" starts in.
fn launch_in(ui: &AppWindow, st: &Shared, argv: Vec<OsString>, cwd: Option<PathBuf>) {
    let name = argv.first().map(|p| p.to_string_lossy().into_owned());
    if let Err(e) = spawn_argv_in(argv, cwd) {
        let text = format!("Couldn't start {}: {e}", name.unwrap_or_default());
        show_toast(ui, st, "", text, Vec::new(), false, "");
    }
}

/// Start `argv` detached, no shell. Renders and tests record it instead.
fn spawn_argv(argv: Vec<OsString>) -> std::io::Result<()> {
    spawn_argv_in(argv, None)
}

fn spawn_argv_in(argv: Vec<OsString>, cwd: Option<PathBuf>) -> std::io::Result<()> {
    if SCRIPTED.with(|s| s.get()) {
        LAUNCHED.with(|l| l.borrow_mut().push(argv));
        return Ok(());
    }
    use std::process::{Command, Stdio};
    let Some((program, args)) = argv.split_first() else {
        return Err(std::io::Error::other("nothing to run"));
    };
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    let mut child = own_session(&mut cmd).spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Run `cmd` in a session of its own, so closing Robin's terminal (or
/// Robin) never sends the player a hangup.
fn own_session(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    }
}

/// Renders and tests: the open Open with… dialog, if any.
pub fn open_with_probe() -> Option<open_with::Probe> {
    let mut out = None;
    with_state(|_, st| out = open_with::probe(&st.borrow()));
    out
}

/// Renders: type `query` into the Open with… search field.
pub fn open_with_type(query: &str) {
    with_state(|ui, st| {
        ui.set_ow_query(query.into());
        open_with::search(&ui, st, query);
    });
}

/// Renders: Up (-1) or Down (1) in the Open with… dialog.
pub fn open_with_step(delta: i32) {
    with_state(|ui, st| open_with::step(&ui, st, delta));
}

/// Renders: tick "Always use for …".
pub fn open_with_always() {
    with_state(|ui, st| open_with::toggle_always(&ui, st));
}

/// Renders: [Open].
pub fn open_with_confirm() {
    with_state(|ui, st| open_with::confirm(&ui, st));
}

/// What the render harness was asked to launch, oldest first.
pub fn launched() -> Vec<Vec<OsString>> {
    LAUNCHED.with(|l| l.borrow().clone())
}

/// `path` with the home folder written as `~`.
pub fn tilde(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// The FILE section of the info panel.
/// The viewer's error state for a still that didn't decode: a headline
/// and a short reason, never the decoder's own message.
fn decode_failure(path: &Path, why: &crate::picture::Why) -> (String, String) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let title = match ext.as_str() {
        "heic" => "Can't preview this HEIC image",
        "heif" => "Can't preview this HEIF image",
        _ if crate::raw::is_raw(path) => "Can't preview this RAW file",
        _ => "Couldn't open this photo",
    };
    let reason = match why {
        crate::picture::Why::TooLarge(..) => why.line(),
        _ if matches!(ext.as_str(), "heic" | "heif") || crate::raw::is_raw(path) => {
            format!(
                "It may be damaged or use an unsupported {} format.",
                ext.to_ascii_uppercase()
            )
        }
        _ => "It may be damaged, or isn't a picture Robin can read".into(),
    };
    (title.into(), reason)
}

pub fn file_facts(
    name: &str,
    len: u64,
    dims: Option<(u32, u32)>,
    modified: String,
    preview: bool,
) -> Vec<(String, String)> {
    let ext = Path::new(name)
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let kind = crate::raw::type_name(Path::new(name)).unwrap_or_else(|| kind_name(&ext));
    let mut facts = vec![("Size".into(), human(len)), ("Type".into(), kind)];
    if let Some((w, h)) = dims {
        let suffix = if preview { " (preview)" } else { "" };
        facts.push(("Dimensions".into(), format!("{w} × {h}{suffix}")));
    }
    facts.push(("Modified".into(), modified));
    facts
}

/// The file playing in the viewer, and what was last shown of it.
struct Playback {
    path: PathBuf,
    mpv: std::result::Result<crate::mpv::Mpv, crate::mpv::Why>,
    /// Polls mpv about 60 times a second while the event loop runs.
    _timer: slint::Timer,
    frame: Option<slint::Image>,
    frame_size: (u32, u32),
    last: crate::player::Transport,
    /// Where this file was left last time, if anywhere.
    saved: Option<f64>,
    /// The resume question was settled (asked, or not worth asking).
    asked: bool,
    /// The "Resume at …?" prompt is up, offering this position.
    prompt: Option<f64>,
    prompt_timer: Option<slint::Timer>,
}

/// How often a playing file is polled for frames and transport state.
const PLAY_TICK: Duration = Duration::from_millis(16);
/// The resume prompt goes after this, like an action toast.
const RESUME_PROMPT: Duration = Duration::from_secs(8);

/// Stop whatever plays, remembering where it was left.
fn stop_playback(s: &State) {
    let Some(p) = s.play.borrow_mut().take() else {
        return;
    };
    if let Ok(m) = &p.mpv {
        let t = m.state();
        if !t.failed && t.dur > 0.0 {
            s.positions.borrow_mut().set(&p.path, t.pos, t.dur);
        }
    }
}

/// Start `path` playing if it isn't already, and show it: its latest
/// frame, the transport, or why it can't play. Returns the picture size.
fn sync_playback(ui: &AppWindow, s: &State, path: &Path) -> Option<(u32, u32)> {
    let same = s.play.borrow().as_ref().map(|p| p.path.as_path()) == Some(path);
    if !same {
        stop_playback(s);
        let scripted = SCRIPTED.with(|x| x.get());
        let mpv = crate::mpv::Mpv::open(path, scripted);
        let timer = slint::Timer::default();
        if mpv.is_ok() && !scripted {
            timer.start(slint::TimerMode::Repeated, PLAY_TICK, || {
                with_state(|ui, st| tick_playback(&ui, st));
            });
        }
        let saved = s.positions.borrow().get(path);
        *s.play.borrow_mut() = Some(Playback {
            path: path.to_path_buf(),
            mpv,
            _timer: timer,
            frame: None,
            frame_size: (0, 0),
            last: crate::player::Transport::default(),
            saved,
            asked: false,
            prompt: None,
            prompt_timer: None,
        });
    }
    let play = s.play.borrow();
    let p = play.as_ref()?;
    ui.set_view_spinner(false);
    ui.set_view_scale(0.0);
    ui.set_view_zoom(SharedString::new());
    let why = match &p.mpv {
        Err(why) => Some(*why),
        Ok(_) if p.last.failed => Some(crate::mpv::Why::Unplayable),
        Ok(_) => None,
    };
    let loaded = p.mpv.as_ref().is_ok_and(|m| m.loaded());
    let audio = loaded && !p.last.picture;
    ui.set_view_audio(crate::viewer::media(path) == Some(crate::viewer::Media::Audio) || audio);
    if let Some(why) = why {
        ui.set_view_loading(false);
        ui.set_view_placeholder(slint::Image::default());
        ui.set_view_image(slint::Image::default());
        ui.set_view_px_w(0.0);
        ui.set_view_px_h(0.0);
        ui.set_view_note(why.line().into());
        ui.set_view_resume(SharedString::new());
        s.ctl.view_geom.set(((0.0, 0.0), s.ctl.view_geom.get().1));
        return None;
    }
    ui.set_view_note(SharedString::new());
    // Until the first frame, the filmstrip's cached frame stands in.
    let waiting = p.frame.is_none() && !audio;
    let placeholder = if waiting {
        s.pics
            .borrow()
            .tiles
            .get(path)
            .and_then(|t| t.as_ref())
            .map(|(blurred, _)| blurred.clone())
            .unwrap_or_default()
    } else {
        slint::Image::default()
    };
    ui.set_view_loading(waiting);
    ui.set_view_placeholder(placeholder);
    show_playback(ui, p);
    (p.last.video != (0, 0)).then_some(p.last.video)
}

/// The frame and transport properties: cheap enough for every tick.
fn show_playback(ui: &AppWindow, p: &Playback) {
    let t = &p.last;
    match (&p.frame, t.video) {
        (Some(img), (w, h)) if w > 0 && h > 0 => {
            ui.set_view_image(img.clone());
            ui.set_view_px_w(w as f32);
            ui.set_view_px_h(h as f32);
        }
        _ => {
            ui.set_view_image(slint::Image::default());
            ui.set_view_px_w(0.0);
            ui.set_view_px_h(0.0);
        }
    }
    ui.set_view_paused(t.paused);
    ui.set_view_clock(t.clock().into());
    ui.set_view_progress(t.progress());
    ui.set_view_duration(t.dur as f32);
    ui.set_view_volume((t.volume / 100.0) as f32);
    ui.set_view_muted(t.muted);
    ui.set_view_speed(t.speed_label().into());
    ui.set_view_loop(t.looping);
    ui.set_view_subs(t.subs);
    ui.set_view_resume(match p.prompt {
        Some(at) => crate::player::resume_line(at, t.dur).into(),
        None => SharedString::new(),
    });
}

/// The viewer's canvas in device pixels: frames are rendered this big
/// at most.
fn play_view(ui: &AppWindow, info: bool) -> (u32, u32) {
    let size = ui.window().size();
    let scale = ui.window().scale_factor();
    let info = if info { (332.0 * scale) as u32 } else { 0 };
    (size.width.saturating_sub(info).max(2), size.height.max(2))
}

/// Read back from mpv: new frame, transport, the resume question.
fn tick_playback(ui: &AppWindow, st: &Shared) {
    let info = st.borrow().ctl.viewer.as_ref().is_some_and(|v| v.info);
    let view = play_view(ui, info);
    let (state, resync, started) = {
        let s = st.borrow();
        let mut play = s.play.borrow_mut();
        let Some(p) = play.as_mut() else { return };
        let Ok(m) = p.mpv.as_mut() else { return };
        let was_loaded = m.loaded();
        m.poll();
        let t = m.state();
        let mut resync = m.loaded() != was_loaded || t.failed != p.last.failed;
        if t.video != (0, 0) {
            let size = crate::mpv::render_size(t.video, view);
            let force = size != p.frame_size;
            if let Some(px) = m.frame(size.0, size.1, force) {
                let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    &px, size.0, size.1,
                );
                resync |= p.frame.is_none();
                p.frame = Some(slint::Image::from_rgba8(buf));
                p.frame_size = size;
            }
        }
        resync |= t.video != p.last.video || t.picture != p.last.picture;
        let started = p.last.paused && !t.paused || (!was_loaded && m.loaded() && !t.paused);
        if !p.asked && m.loaded() && t.dur > 0.0 {
            p.asked = true;
            p.prompt = p.saved.and_then(|at| crate::player::resume_at(at, t.dur));
            if p.prompt.is_some() && !SCRIPTED.with(|x| x.get()) {
                let timer = slint::Timer::default();
                timer.start(slint::TimerMode::SingleShot, RESUME_PROMPT, || {
                    with_state(|ui, st| close_resume(&ui, st));
                });
                p.prompt_timer = Some(timer);
            }
        }
        p.last = t.clone();
        if !resync {
            show_playback(ui, p);
        }
        (t, resync, started)
    };
    st.borrow_mut().ctl.transport = Some(state);
    if resync {
        sync_viewer(ui, &st.borrow());
    }
    // Playing: the chrome fades after the usual idle time.
    if started {
        arm_chrome_idle(ui, st);
    }
}

fn close_resume(ui: &AppWindow, st: &Shared) {
    let s = st.borrow();
    let mut play = s.play.borrow_mut();
    if let Some(p) = play.as_mut() {
        p.prompt = None;
        p.prompt_timer = None;
        ui.set_view_resume(SharedString::new());
    }
}

/// Send `cmd` to the playing file and show the result straight away.
fn play_cmd(ui: &AppWindow, st: &Shared, cmd: crate::player::Cmd) {
    {
        let s = st.borrow();
        let play = s.play.borrow();
        if let Some(Playback { mpv: Ok(m), .. }) = play.as_ref() {
            m.send(cmd);
        }
    }
    if matches!(cmd, crate::player::Cmd::Resume(_)) {
        close_resume(ui, st);
    }
    tick_playback(ui, st);
}

/// A transport control: ("toggle"|"seek"|…, value) from the UI.
fn transport_control(ui: &AppWindow, st: &Shared, what: &str, value: f32) {
    use crate::player::Cmd;
    let value = f64::from(value);
    let cmd = match what {
        "toggle" => Cmd::Toggle,
        "seek" => Cmd::SeekTo(value),
        "volume" => Cmd::Volume(value * 100.0),
        "mute" => Cmd::Mute,
        "speed" => Cmd::Speed,
        "loop" => Cmd::Loop,
        "subs" => Cmd::Subs,
        "full" => return apply(ui, st, Action::Fullscreen),
        "resume" => {
            let at = st.borrow().play.borrow().as_ref().and_then(|p| p.prompt);
            match at {
                Some(at) => Cmd::Resume(at),
                None => return,
            }
        }
        "resume-close" => return close_resume(ui, st),
        _ => return,
    };
    let action = st.borrow().ctl.viewer_play(cmd);
    apply(ui, st, action);
}

/// Hide the chrome after 2500ms without the pointer moving (DESIGN §5),
/// when the viewer is zoomed or a video plays.
fn arm_chrome_idle(ui: &AppWindow, st: &Shared) {
    let (w, st2) = (ui.as_weak(), st.clone());
    st.borrow().chrome_timer.start(
        slint::TimerMode::SingleShot,
        Duration::from_millis(2500),
        move || {
            let action = st2.borrow_mut().ctl.viewer_idle();
            if let Some(ui) = w.upgrade() {
                apply(&ui, &st2, action);
            }
        },
    );
}

/// Drive the player in a render script, where no event loop runs: poll
/// until `done` holds (or a few seconds pass).
pub fn land_playback(done: impl Fn(&crate::player::Transport) -> bool) {
    let t0 = std::time::Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        let mut ok = false;
        let mut live = false;
        with_state(|ui, st| {
            tick_playback(&ui, st);
            let s = st.borrow();
            let play = s.play.borrow();
            if let Some(p) = play.as_ref() {
                live = p.mpv.is_ok() && !p.last.failed;
                let loaded = p.mpv.as_ref().is_ok_and(|m| m.loaded());
                ok = loaded && done(&p.last) && (p.frame.is_some() || !p.last.picture);
            }
        });
        if ok || !live {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A transport control in a render script, as a click would send it.
pub fn script_transport(what: &str, value: f32) {
    with_state(|ui, st| transport_control(&ui, st, what, value));
}

fn sync_viewer(ui: &AppWindow, s: &State) {
    let ctl = &s.ctl;
    let Some(v) = ctl.viewer.as_ref() else {
        ui.set_view_on(false);
        sync_show(ui, s);
        stop_playback(s);
        let mut pics = s.pics.borrow_mut();
        if pics.full.is_some() || pics.want.is_some() || !pics.tiles.is_empty() {
            pics.close();
        }
        return;
    };
    let path = ctl.dir.join(v.current());
    let name = v.current().to_string_lossy().into_owned();
    ui.set_view_on(true);
    ui.set_view_name(name.clone().into());
    ui.set_view_counter(v.counter().into());
    ui.set_view_info(v.info);
    ui.set_view_strip(v.strip);
    ui.set_view_video(crate::viewer::media(&path) == Some(crate::viewer::Media::Video));
    ui.set_view_chrome(!v.chrome_hidden);
    ui.set_view_pan_x(v.pan.0);
    ui.set_view_pan_y(v.pan.1);
    let playable = crate::viewer::playable(&path);
    ui.set_view_playing(playable);
    let dims = if playable {
        sync_playback(ui, s, &path)
    } else {
        stop_playback(s);
        ui.set_view_audio(false);
        ui.set_view_resume(SharedString::new());
        sync_still(ui, s, &path)
    };
    sync_viewer_tail(ui, s, &name, dims);
    sync_show(ui, s);
}

/// The open still: decode it (off the UI thread), turn it, and show it
/// or why it can't be shown. Returns its pixel size once decoded.
fn sync_still(ui: &AppWindow, s: &State, path: &Path) -> Option<(u32, u32)> {
    let ctl = &s.ctl;
    let v = ctl.viewer.as_ref()?;
    let path = path.to_path_buf();
    let mut pics = s.pics.borrow_mut();
    let mut ready = pics.full.as_ref().map(|f| &f.0) == Some(&path);
    // The slideshow decoded this one ahead: show it straight away.
    if !ready && pics.pre.as_ref().is_some_and(|p| p.0 == path) {
        if let Some((p, pre)) = pics.pre.take() {
            pics.adopt(p, pre);
            ui.set_view_spinner(false);
            ready = true;
        }
    }
    if !ready && pics.want.as_ref() != Some(&path) {
        pics.want = Some(path.clone());
        if let Some((ticket, path)) = pics.decodes.request(path.clone()) {
            start_decode(DecodeJob::Full {
                gen: pics.gen,
                ticket,
                path,
            });
        }
        // A spinner only for a slow decode.
        let w = ui.as_weak();
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(LOADING_AFTER_MS),
            move || {
                if let Some(ui) = w.upgrade() {
                    ui.set_view_spinner(true);
                }
            },
        );
        pics.spinner = Some(timer);
    }
    if pics.want.is_none() {
        ui.set_view_spinner(false);
    }
    // Until the new picture lands, the last one stays on screen; on a
    // first open, a blurred tile (or a plain box) stands in.
    let loading_first = !ready && pics.full.is_none();
    let placeholder = if loading_first {
        pics.tiles
            .get(&path)
            .and_then(|t| t.as_ref())
            .map(|(blurred, _)| blurred.clone())
            .unwrap_or_default()
    } else {
        slint::Image::default()
    };
    ui.set_view_loading(loading_first);
    ui.set_view_placeholder(placeholder);
    let want_turns = if ready { v.turns } else { 0 };
    let pic = pics.full.as_ref().map(|f| f.1.clone());
    if let (Some((full_path, _)), Some(Ok(img))) = (pics.full.as_ref(), &pic) {
        let want = (full_path.clone(), want_turns);
        let have = pics.shown.as_ref().map(|s| (s.0.clone(), s.1));
        if have.as_ref() != Some(&want) && pics.turning.as_ref() != Some(&want) {
            // Turned off the UI thread; the old turn stays until it lands.
            pics.turning = Some(want.clone());
            start_decode(DecodeJob::Turn {
                gen: pics.gen,
                path: want.0,
                img: img.clone(),
                turns: want_turns,
            });
        }
    }
    // Sizes follow what is on screen, so a pending turn never stretches.
    let turns = pics.shown.as_ref().map_or(0, |s| s.1);
    // A picture still loading shows nothing for zoom and facts yet.
    let pic = match pic {
        Some(p) if ready || p.is_ok() => p,
        _ => Err(crate::picture::Why::Unreadable),
    };
    let quiet = !ready;
    let size = ui.window().size().to_logical(ui.window().scale_factor());
    let view_w = size.width - info_dock(v.info, size.width);
    let view = (view_w.max(1.0), size.height.max(1.0));
    match &pic {
        Ok(img) => {
            let (w, h) = img.dimensions();
            ctl.view_geom.set(((w as f32, h as f32), view));
            let (dw, dh) = if turns % 2 == 1 { (h, w) } else { (w, h) };
            ui.set_view_image(pics.shown.as_ref().map(|s| s.2.clone()).unwrap_or_default());
            ui.set_view_px_w(dw as f32);
            ui.set_view_px_h(dh as f32);
            // Fit is left to the UI, so it follows window resizes.
            ui.set_view_scale(match v.zoom {
                crate::viewer::Zoom::Fit => 0.0,
                crate::viewer::Zoom::Scale(z) => z,
            });
            ui.set_view_note(SharedString::new());
            ui.set_view_fail_title(SharedString::new());
            ui.set_view_fail_reason(SharedString::new());
            ui.set_view_zoom(match v.zoom {
                crate::viewer::Zoom::Fit => SharedString::new(),
                crate::viewer::Zoom::Scale(z) => crate::viewer::percent(z).into(),
            });
            Some((w, h))
        }
        Err(why) => {
            ctl.view_geom.set(((0.0, 0.0), view));
            ui.set_view_image(slint::Image::default());
            ui.set_view_px_w(0.0);
            ui.set_view_px_h(0.0);
            ui.set_view_note(SharedString::new());
            if quiet {
                ui.set_view_fail_title(SharedString::new());
                ui.set_view_fail_reason(SharedString::new());
            } else {
                let (title, reason) = decode_failure(&path, why);
                ui.set_view_fail_title(title.into());
                ui.set_view_fail_reason(reason.into());
            }
            ui.set_view_zoom(SharedString::new());
            None
        }
    }
}

/// The filmstrip and the info panel's facts, for stills and players alike.
fn sync_viewer_tail(ui: &AppWindow, s: &State, name: &str, dims: Option<(u32, u32)>) {
    let ctl = &s.ctl;
    let Some(v) = ctl.viewer.as_ref() else {
        return;
    };
    let mut pics = s.pics.borrow_mut();
    let window = v.strip_window(STRIP_TILES);
    ui.set_view_tile_at(v.index.saturating_sub(window.start) as i32);
    let mut tiles = Vec::new();
    let mut missing = Vec::new();
    for i in window {
        let p = ctl.dir.join(&v.items[i]);
        let shot = match pics.tiles.get(&p) {
            Some(t) => t.as_ref().map(|t| t.1.clone()).unwrap_or_default(),
            None => {
                if !pics.tiles_pending.contains(&p) {
                    missing.push(p.clone());
                }
                slint::Image::default()
            }
        };
        tiles.push(crate::ViewTile {
            shot,
            current: i == v.index,
            video: crate::viewer::media(&p) == Some(crate::viewer::Media::Video),
            audio: crate::viewer::media(&p) == Some(crate::viewer::Media::Audio),
            badge: crate::raw::still_badge(&p).unwrap_or_default().into(),
        });
    }
    // One batch of tiles at a time, so scrubbing can't pile them up. On a
    // phone every tile would pull a whole picture over USB: none are made.
    if pics.tiles_pending.is_empty() && !missing.is_empty() && !ctl.limits().slow {
        pics.tiles_pending.extend(missing.iter().cloned());
        start_decode(DecodeJob::Tiles {
            gen: pics.gen,
            paths: missing,
            cache: ctl.env.cache_dir(),
        });
    }
    ui.set_view_tiles(Rc::new(VecModel::from(tiles)).into());
    let entry = ctl
        .listing
        .entries()
        .iter()
        .find(|e| &e.name == v.current());
    let now = ctl
        .clock
        .map_or_else(|| secs(std::time::SystemTime::now()), |c| c.0);
    let modified = entry.map_or_else(String::new, |e| {
        let off = |t| {
            ctl.clock
                .map_or_else(|| crate::model::local_offset(t), |c| c.1)
        };
        crate::model::format_modified(secs(e.mtime), now, off)
    });
    let facts: Vec<crate::Fact> = file_facts(
        name,
        entry.map_or(0, |e| e.len),
        dims,
        modified,
        pics.photo
            .as_ref()
            .is_some_and(|(p, photo)| *p == ctl.dir.join(name) && photo.preview),
    )
    .into_iter()
    .map(|(key, value)| fact_row(&key, &value))
    .collect();
    ui.set_view_facts(Rc::new(VecModel::from(facts)).into());
    ui.set_view_dir(tilde(ctl.crumb_dir(), ctl.env.home.as_deref()).into());
    // CAMERA and LOCATION, once this picture's EXIF has been read.
    let path = ctl.dir.join(v.current());
    let photo = pics
        .photo
        .as_ref()
        .filter(|(p, _)| *p == path)
        .map(|(_, photo)| photo);
    let to_facts = |rows: &[(String, String)]| -> ModelRc<crate::Fact> {
        Rc::new(VecModel::from(
            rows.iter().map(|(k, v)| fact_row(k, v)).collect::<Vec<_>>(),
        ))
        .into()
    };
    ui.set_view_camera(to_facts(photo.map_or(&[][..], |p| &p.camera)));
    let location = photo.and_then(|p| p.location.as_ref());
    ui.set_view_has_location(location.is_some());
    ui.set_view_location_shown(v.location_shown);
    let rows = match location {
        Some(l) if v.location_shown => l.rows(),
        _ => Vec::new(),
    };
    ui.set_view_location(to_facts(&rows));
}

/// The slideshow's clocks (DESIGN §5). Each slide's timer starts once
/// the slide is painted, so a slow decode never cuts its time short.
#[derive(Default)]
struct ShowClock {
    slide: slint::Timer,
    /// The (epoch, path) the slide timer runs for, and since when.
    armed: RefCell<Option<(u64, PathBuf)>>,
    armed_at: std::cell::Cell<Option<std::time::Instant>>,
    /// How far the hairline had run when the show paused.
    frozen: std::cell::Cell<f32>,
    /// Counts arms, so the hairline restarts with each slide.
    arms: std::cell::Cell<i32>,
    pill: slint::Timer,
    chip: slint::Timer,
    chip_seen: std::cell::Cell<bool>,
    fade: slint::Timer,
    /// Closes the "End of slideshow" toast, like any action toast.
    end: slint::Timer,
    end_seen: std::cell::Cell<bool>,
    /// The slide on screen, to crossfade from when the next one lands.
    last: RefCell<Option<(PathBuf, slint::Image)>>,
}

/// Hide the slideshow's control pill after the pointer rests.
fn arm_show_pill(clock: &ShowClock) {
    clock.pill.start(
        slint::TimerMode::SingleShot,
        Duration::from_millis(crate::slideshow::CONTROLS_IDLE_MS),
        || {
            with_state(|ui, st| {
                let action = st.borrow_mut().ctl.show_idle(false);
                apply(&ui, st, action);
            })
        },
    );
}

/// A slide's time ran out: on to the next still, or the end toast.
fn show_timer_fired(ui: &AppWindow, st: &Shared) {
    st.borrow_mut().ctl.show_tick();
    *st.borrow().show.armed.borrow_mut() = None;
    apply(ui, st, Action::Redraw);
}

/// For the render harness: run the slide timer out now.
pub fn script_show_tick() {
    with_state(|ui, st| show_timer_fired(&ui, st));
}

/// The slideshow's share of the viewer: the pill, the hairline, the
/// crossfade, the slide timer and the preload of the next still.
fn sync_show(ui: &AppWindow, s: &State) {
    let clock = &s.show;
    // Every redraw of the viewer comes through here, so the screen is
    // kept awake exactly while a show is running and not paused.
    s.awake.borrow_mut().set(crate::awake::wanted(&s.ctl));
    // A still decoded ahead and adopted here can turn out broken; the
    // skip runs right after this redraw, once the state is free again.
    if let Some(v) = s.ctl.viewer.as_ref().filter(|v| v.show.is_some()) {
        let path = s.ctl.dir.join(v.current());
        let pics = s.pics.borrow();
        if pics
            .full
            .as_ref()
            .is_some_and(|f| f.0 == path && f.1.is_err())
            && !SHOW_SKIP_QUEUED.with(|q| q.replace(true))
        {
            let w = ui.as_weak();
            let _ = slint::invoke_from_event_loop(move || {
                SHOW_SKIP_QUEUED.with(|q| q.set(false));
                if let Some(ui) = w.upgrade() {
                    with_state(|ui2, st| {
                        let _ = ui2;
                        if skip_undecodable_slide(&ui, st) {
                            show_toast(&ui, st, "", SHOW_NONE_PLAYED.into(), Vec::new(), false, "");
                        }
                        redraw(&ui, &st.borrow());
                    });
                }
            });
        }
    }
    let ctl = &s.ctl;
    // "End of slideshow" [Restart]: an info toast over the viewer, which
    // goes after 8s like any toast with a button.
    let ended = ctl.viewer.as_ref().is_some_and(|v| v.show_ended);
    ui.set_view_show_ended(ended);
    if ended && !clock.end_seen.get() {
        clock
            .end
            .start(slint::TimerMode::SingleShot, Duration::from_secs(8), || {
                with_state(|ui, st| {
                    let action = st.borrow_mut().ctl.viewer_show("end-close");
                    apply(&ui, st, action);
                })
            });
    }
    if !ended {
        clock.end.stop();
    }
    clock.end_seen.set(ended);
    let Some((v, show)) = ctl
        .viewer
        .as_ref()
        .and_then(|v| v.show.as_ref().map(|show| (v, show)))
    else {
        clock.slide.stop();
        clock.pill.stop();
        clock.chip.stop();
        *clock.armed.borrow_mut() = None;
        clock.chip_seen.set(false);
        *clock.last.borrow_mut() = None;
        ui.set_view_show_on(false);
        ui.set_view_show_controls(false);
        ui.set_view_show_picker(false);
        ui.set_view_fade(true);
        ui.set_view_prev_image(slint::Image::default());
        return;
    };
    ui.set_view_show_on(true);
    ui.set_view_counter(v.show_counter().into());
    ui.set_view_chrome(false);
    ui.set_view_show_paused(show.paused);
    ui.set_view_show_controls(show.controls || show.picker);
    ui.set_view_show_picker(show.picker);
    ui.set_view_show_loop(show.looping);
    ui.set_view_show_interval(crate::slideshow::interval_label(show.interval).into());
    ui.set_view_show_ms((show.interval * 1000) as i32);
    if show.chip {
        ui.set_view_zoom("Paused".into());
    }
    if show.chip && !clock.chip_seen.get() {
        clock.chip.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(crate::slideshow::CHIP_MS),
            || {
                with_state(|ui, st| {
                    let action = st.borrow_mut().ctl.show_idle(true);
                    apply(&ui, st, action);
                })
            },
        );
    }
    clock.chip_seen.set(show.chip);
    if show.controls && !clock.pill.running() {
        arm_show_pill(clock);
    }
    let scripted = SCRIPTED.with(|x| x.get());
    let path = ctl.dir.join(v.current());
    let mut pics = s.pics.borrow_mut();
    let painted = pics.shown.as_ref().is_some_and(|p| p.0 == path)
        || pics
            .full
            .as_ref()
            .is_some_and(|f| f.0 == path && f.1.is_err());
    // Crossfade: the last slide lies over the new one and fades out.
    if let Some((p, _, img)) = pics.shown.as_ref().filter(|p| p.0 == path) {
        let mut last = clock.last.borrow_mut();
        if let Some((_, prev)) = last.take().filter(|l| l.0 != *p) {
            let size = prev.size();
            ui.set_view_prev_image(prev);
            ui.set_view_prev_w(size.width as f32);
            ui.set_view_prev_h(size.height as f32);
            ui.set_view_fade(false);
            if scripted {
                ui.set_view_fade(true);
            } else {
                // A frame later, so the fade starts from fully shown.
                clock.fade.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(16),
                    || with_state(|ui, _| ui.set_view_fade(true)),
                );
            }
        }
        *last = Some((p.clone(), img.clone()));
    }
    // The slide timer.
    let key = (show.epoch, path.clone());
    let interval = Duration::from_secs(u64::from(show.interval));
    let armed = clock.armed.borrow().clone();
    if show.paused {
        if armed.is_some() {
            let ran = clock
                .armed_at
                .get()
                .map_or(0.0, |t| t.elapsed().as_secs_f32() / interval.as_secs_f32());
            clock.frozen.set(ran.clamp(0.0, 1.0));
            clock.slide.stop();
            *clock.armed.borrow_mut() = None;
        }
    } else if armed.as_ref() != Some(&key) {
        clock.slide.stop();
        *clock.armed.borrow_mut() = None;
        if painted {
            clock
                .slide
                .start(slint::TimerMode::SingleShot, interval, || {
                    with_state(|ui, st| show_timer_fired(&ui, st))
                });
            *clock.armed.borrow_mut() = Some(key);
            clock.armed_at.set(Some(std::time::Instant::now()));
            clock.arms.set(clock.arms.get().wrapping_add(1));
            clock.frozen.set(0.0);
        }
    }
    ui.set_view_show_epoch(clock.arms.get());
    ui.set_view_show_armed(clock.armed.borrow().is_some());
    ui.set_view_show_frozen(clock.frozen.get());
    // Decode the next still while this one shows.
    if painted {
        if let Some(next) = v.show_next() {
            let next = ctl.dir.join(&v.items[next]);
            let have = pics.pre.as_ref().is_some_and(|p| p.0 == next);
            if next != path && !have && pics.pre_pending.as_ref() != Some(&next) {
                pics.pre_pending = Some(next.clone());
                start_decode(DecodeJob::Pre {
                    gen: pics.gen,
                    path: next,
                });
            }
        }
    }
}

/// How many rows to build on the UI thread before yielding. Scripted
/// renders and tests fill the whole list in one go so a screenshot is
/// complete and scroll tests stay deterministic.
const ROW_CHUNK: usize = 1024;

#[derive(Default)]
struct RowsFill {
    key: u64,
    dir: PathBuf,
    filled: usize,
    total: usize,
    rows: Vec<Row>,
    labels: Vec<SharedString>,
    marks: Vec<Mark>,
}

fn row_chunk_limit() -> usize {
    if SCRIPTED.with(|s| s.get()) {
        usize::MAX
    } else {
        ROW_CHUNK
    }
}

/// A fingerprint of everything [`Controller::rows`] and the name labels
/// depend on, so a toast or sidebar land can reuse a finished list.
fn rows_key(ctl: &Controller, budget: usize) -> u64 {
    let mut h = DefaultHasher::new();
    ctl.dir.hash(&mut h);
    ctl.grid.hash(&mut h);
    ctl.compact.hash(&mut h);
    ctl.tile_step.hash(&mut h);
    budget.hash(&mut h);
    {
        let (key, dir) = ctl.listing.sort();
        std::mem::discriminant(&key).hash(&mut h);
        std::mem::discriminant(&dir).hash(&mut h);
    }
    ctl.listing.show_hidden().hash(&mut h);
    ctl.listing.query().hash(&mut h);
    for e in ctl.listing.view() {
        e.name.hash(&mut h);
        e.is_dir.hash(&mut h);
        e.is_symlink.hash(&mut h);
        e.len.hash(&mut h);
        e.mtime.hash(&mut h);
        e.mode.hash(&mut h);
    }
    ctl.counts.len().hash(&mut h);
    let mut counts: Vec<_> = ctl.counts.iter().collect();
    counts.sort_by_key(|(name, _)| *name);
    for (name, n) in counts {
        name.hash(&mut h);
        n.hash(&mut h);
    }
    for name in ctl.listing.selection() {
        name.hash(&mut h);
    }
    ctl.clock.hash(&mut h);
    if let Some(d) = &ctl.drag {
        d.target.hash(&mut h);
        d.refused.hash(&mut h);
    }
    if let Some(clip) = ctl.clip.clip() {
        clip.dir.hash(&mut h);
        clip.names.hash(&mut h);
        std::mem::discriminant(&clip.mode).hash(&mut h);
    }
    ctl.in_trash().hash(&mut h);
    let mut trash: Vec<_> = ctl.trash.iter().collect();
    trash.sort_by_key(|(name, _)| *name);
    for (name, info) in trash {
        name.hash(&mut h);
        info.original.hash(&mut h);
        info.deleted.hash(&mut h);
    }
    h.finish()
}

fn row_label(name: &str, budget: usize) -> SharedString {
    let cut = elide_middle(name, budget);
    if cut == name {
        SharedString::new()
    } else {
        cut.into()
    }
}

fn row_mark(name: &str, label: &SharedString, query: &str) -> Mark {
    match crate::model::match_runs(name, query) {
        Some(runs) if label.is_empty() => {
            let runs: Vec<MarkRun> = runs
                .into_iter()
                .map(|(text, hit)| MarkRun {
                    text: text.into(),
                    hit,
                })
                .collect();
            Mark {
                runs: ModelRc::new(Rc::new(VecModel::from(runs))),
            }
        }
        _ => Mark::default(),
    }
}

/// Merge a rebuilt prefix into an already-shown list. The tail past
/// this chunk stays until `complete`, so a same-folder restart (counts
/// landing, a selection change, a sort) doesn't shrink a list longer
/// than one chunk or jump the scroll.
fn merge_shown<T: Clone>(
    dest: &mut Vec<T>,
    start: usize,
    part: Vec<T>,
    total: usize,
    complete: bool,
) {
    if dest.len() > start {
        let overwrite = (dest.len() - start).min(part.len());
        dest[start..start + overwrite].clone_from_slice(&part[..overwrite]);
        if overwrite < part.len() {
            dest.extend_from_slice(&part[overwrite..]);
        }
    } else {
        dest.extend(part);
    }
    if complete {
        dest.truncate(total);
    }
}

fn sync_model<T: Clone + 'static>(model: &VecModel<T>, data: &[T]) {
    let n = data.len();
    let m = model.row_count();
    let share = n.min(m);
    for (i, item) in data.iter().take(share).enumerate() {
        model.set_row_data(i, item.clone());
    }
    for item in data.iter().skip(share) {
        model.push(item.clone());
    }
    for i in (n..m).rev() {
        model.remove(i);
    }
}

fn bind_model<T: Clone + 'static>(
    slot: &RefCell<Option<Rc<VecModel<T>>>>,
    data: &[T],
    replace: bool,
    set: impl FnOnce(ModelRc<T>),
) {
    let mut slot = slot.borrow_mut();
    if let Some(model) = slot.as_ref() {
        if replace {
            model.set_vec(data.to_vec());
        } else {
            sync_model(model, data);
        }
    } else {
        let model = Rc::new(VecModel::from(data.to_vec()));
        set(ModelRc::from(model.clone()));
        *slot = Some(model);
    }
}

fn clear_model<T: Clone + 'static>(
    slot: &RefCell<Option<Rc<VecModel<T>>>>,
    set: impl FnOnce(ModelRc<T>),
) {
    if let Some(model) = slot.borrow().as_ref() {
        if model.row_count() > 0 {
            model.set_vec(Vec::new());
        }
    } else {
        set(ModelRc::default());
    }
}

/// Keep filling the list on a later event-loop turn, preserving scroll.
fn schedule_row_fill(s: &State) {
    if s.row_fill_queued.get() {
        return;
    }
    s.row_fill_queued.set(true);
    let _ = slint::invoke_from_event_loop(|| {
        with_state(|ui, st| {
            st.borrow().row_fill_queued.set(false);
            let (list_y, grid_y) = (ui.get_list_scroll(), ui.get_grid_scroll());
            redraw(&ui, &st.borrow());
            ui.set_list_scroll(list_y);
            ui.set_grid_scroll(grid_y);
        });
    });
}

/// Run a grid thumbnail batch on a worker thread (or hold it for the
/// render harness, which lands it with the other held work).
fn start_grid_thumbs(job: crate::gridthumbs::GridJob) {
    if SCRIPTED.with(|s| s.get()) {
        PENDING_GRID.with(|p| p.borrow_mut().push_back(job));
        return;
    }
    std::thread::spawn(move || {
        let done = crate::gridthumbs::guard(job);
        let _ = slint::invoke_from_event_loop(move || {
            with_state(|ui, st| grid_landed(&ui, st, done));
        });
    });
}

/// The stamp the listing gives the file at path, if it is still listed
/// in the open folder.
fn listed_stamp(ctl: &Controller, path: &Path) -> Option<crate::gridthumbs::Stamp> {
    if path.parent() != Some(ctl.dir.as_path()) {
        return None;
    }
    let name = path.file_name()?;
    ctl.listing
        .entries()
        .iter()
        .find(|e| e.name == name)
        .map(crate::gridthumbs::Stamp::of)
}

/// Put the decoded grid thumbnails on the grid's lines, and ask the
/// worker for the ones missing near the view. Tiles stay on their
/// placeholder icon until their thumbnail lands: no spinner.
fn sync_grid_thumbs(ui: &AppWindow, s: &State) {
    use crate::gridthumbs::{Stamp, Want};
    let ctl = &s.ctl;
    if !ctl.grid || ctl.viewer.is_some() {
        return;
    }
    let mut thumbs = s.grid_thumbs.borrow_mut();
    thumbs.show_dir(&ctl.dir);
    let view = ctl.listing.view();
    let columns = ctl.columns.get().max(1);
    let lines = view.len().div_ceil(columns);
    let line_h = ctl.tile() + 60.0;
    let near = crate::gridthumbs::nearby_lines(
        ui.get_grid_scroll(),
        ui.get_grid_view_h(),
        line_h,
        lines,
        columns,
    );
    // A phone's files would each come over USB: none are made there,
    // as for the filmstrip.
    let slow = ctl.limits().slow;
    let first = near.start * columns;
    let last = (near.end * columns).min(view.len());
    let mut wants = Vec::new();
    let mut shown: Vec<(usize, usize, slint::Image)> = Vec::new();
    for (i, e) in view.iter().enumerate() {
        if !crate::gridthumbs::thumbnailable(e) {
            continue;
        }
        let path = ctl.dir.join(&e.name);
        let stamp = Stamp::of(e);
        if let Some(img) = thumbs.image(&path, stamp) {
            thumbs.touch(&path);
            shown.push((i / columns, i % columns, img));
        } else if !slow && i >= first && i < last && thumbs.missing(&path, stamp) {
            wants.push(Want { path, stamp });
        }
    }
    if let Some(model) = s.grid_model.borrow().as_ref() {
        use slint::Model;
        let mut by_line: std::collections::HashMap<usize, Vec<(usize, slint::Image)>> =
            std::collections::HashMap::new();
        for (line, slot, img) in shown {
            by_line.entry(line).or_default().push((slot, img));
        }
        for line_index in 0..model.row_count() {
            let Some(mut line) = model.row_data(line_index) else {
                continue;
            };
            let before = [
                line.t0.clone(),
                line.t1.clone(),
                line.t2.clone(),
                line.t3.clone(),
                line.t4.clone(),
                line.t5.clone(),
            ];
            let mut after: [slint::Image; 6] = Default::default();
            if let Some(slots) = by_line.get(&line_index) {
                for (slot, img) in slots {
                    if *slot < 6 {
                        after[*slot] = img.clone();
                    }
                }
            }
            if before == after {
                continue;
            }
            [line.t0, line.t1, line.t2, line.t3, line.t4, line.t5] = after;
            model.set_row_data(line_index, line);
        }
    }
    if let Some((generation, wants)) = thumbs.start(wants) {
        start_grid_thumbs(crate::gridthumbs::GridJob {
            generation,
            wants,
            cache: ctl.env.cache_dir(),
            size: crate::thumbs::ThumbSize::for_dpr(ui.window().scale_factor()),
        });
    }
}

/// A grid thumbnail batch came back: keep what is still current, draw
/// it, and start the next batch for whatever is still missing nearby.
fn grid_landed(ui: &AppWindow, st: &Shared, done: crate::gridthumbs::GridDone) {
    let s = st.borrow();
    let landed = {
        let ctl = &s.ctl;
        s.grid_thumbs
            .borrow_mut()
            .land(done, |path| listed_stamp(ctl, path))
    };
    if landed {
        sync_grid_thumbs(ui, &s);
    }
}

/// Build the next chunk of rows into `s.rows_fill` and push them to the
/// window's models without clearing a list that is already on screen.
/// True while rows are still being built (more chunks queued).
fn fill_rows(ui: &AppWindow, s: &State, budget: usize) -> bool {
    let ctl = &s.ctl;
    let key = rows_key(ctl, budget);
    let view = ctl.listing.view();
    let total = view.len();
    let mut fill = s.rows_fill.borrow_mut();
    let same = fill.key == key && fill.dir == ctl.dir;
    if same && fill.filled == fill.total && fill.total == total {
        return false;
    }
    let replace = fill.dir != ctl.dir || s.files_model.borrow().is_none();
    let start = if same { fill.filled } else { 0 };
    let end = (start.saturating_add(row_chunk_limit())).min(total);
    let chunk = ctl.rows_range(&view, start, end);
    let query = ctl.listing.query();
    let (labels, marks): (Vec<SharedString>, Vec<Mark>) = if ctl.grid {
        (Vec::new(), Vec::new())
    } else {
        chunk
            .iter()
            .map(|r| {
                let label = row_label(&r.name, budget);
                let mark = row_mark(&r.name, &label, query);
                (label, mark)
            })
            .unzip()
    };
    if replace && start == 0 {
        fill.rows.clear();
        fill.labels.clear();
        fill.marks.clear();
    }
    let complete = end == total;
    // On a same-folder rebuild, keep already-shown rows past this
    // chunk until the pass is complete, so the list doesn't shrink
    // and jump whatever was scrolled below the first chunk.
    merge_shown(&mut fill.rows, start, chunk, total, complete);
    if !ctl.grid {
        merge_shown(&mut fill.labels, start, labels, total, complete);
        merge_shown(&mut fill.marks, start, marks, total, complete);
    } else {
        fill.labels.clear();
        fill.marks.clear();
    }
    fill.key = key;
    fill.dir = ctl.dir.clone();
    fill.filled = end;
    fill.total = total;
    if ctl.grid {
        let lines = ctl.grid_lines(&fill.rows);
        bind_model(&s.grid_model, &lines, replace && start == 0, |m| {
            ui.set_grid_rows(m)
        });
        clear_model(&s.files_model, |m| ui.set_files(m));
        clear_model(&s.labels_model, |m| ui.set_labels(m));
        clear_model(&s.marks_model, |m| ui.set_marks(m));
    } else {
        bind_model(&s.files_model, &fill.rows, replace && start == 0, |m| {
            ui.set_files(m)
        });
        bind_model(&s.labels_model, &fill.labels, replace && start == 0, |m| {
            ui.set_labels(m)
        });
        bind_model(&s.marks_model, &fill.marks, replace && start == 0, |m| {
            ui.set_marks(m)
        });
        clear_model(&s.grid_model, |m| ui.set_grid_rows(m));
    }
    drop(fill);
    if end < total {
        schedule_row_fill(s);
    }
    end < total
}

/// What the file pane draws. Until the first read lands it is `loading`,
/// which draws placeholder rows: never a listing or a selection.
/// The pane's state. Nothing can be dropped or created on a read-only
/// drive, so its empty state says why instead of offering either; the
/// side job that knows a drive is read-only can land after the listing,
/// so it redraws this too.
fn draw_pane_state(ui: &AppWindow, s: &State) {
    let state = pane_state(&s.ctl);
    let glyph = crate::devices::device_of(&s.ctl.devices, &s.ctl.dir)
        .map(|d| d.kind)
        .or_else(|| s.ctl.gone.as_ref().map(|g| g.kind))
        .filter(|k| *k != crate::devices::Kind::Drive)
        .map_or("", |k| k.glyph());
    ui.set_state_glyph(glyph.into());
    let waiting = |name: &str, kind: crate::devices::Kind| {
        ui.set_state_title(name.into());
        ui.set_state_note(waiting_note(kind, name).into());
        ui.set_state("phone-waiting".into());
    };
    if state == "phone-waiting" {
        if let Some(g) = &s.ctl.gone {
            waiting(&g.name, g.kind);
        }
        return;
    }
    if state != "empty" {
        ui.set_state(state.into());
        return;
    }
    // A phone's top folder lists its storages; empty, it hasn't allowed
    // access yet.
    if let Some((name, kind)) = waiting_media(s) {
        waiting(&name, kind);
        return;
    }
    if let Some(name) = read_only_drive(s) {
        ui.set_state_title(format!("{name} is read-only").into());
        ui.set_state_note("Files can be opened but not changed".into());
        ui.set_state("read-only".into());
        return;
    }
    // A folder a phone takes nothing in: the read-only look, with why.
    if let Some(why) = s.ctl.limits().write {
        ui.set_state_title("Nothing can be added here".into());
        ui.set_state_note(why.into());
        ui.set_state("read-only".into());
        return;
    }
    ui.set_state(state.into());
}

/// Make "New folder" (or "New folder 2", …) in `dir` and return its
/// name. Blocking: on a phone it runs on a worker.
pub fn make_folder(dir: &Path) -> Result<String> {
    let name = (1..1000)
        .map(|n| {
            if n == 1 {
                "New folder".to_string()
            } else {
                format!("New folder {n}")
            }
        })
        .find(|n| dir.join(n).symlink_metadata().is_err())
        .ok_or_else(|| Error::Message("too many folders named New folder".into()))?;
    let fd = DirFd::open(dir)?;
    rustix::fs::mkdirat(fd.as_fd(), name.as_str(), rustix::fs::Mode::from(0o777))
        .map_err(|e| Error::io(dir.join(&name), std::io::Error::from(e)))?;
    Ok(name)
}

/// The danger toast for a New folder that failed on a worker.
pub fn make_folder_failed_text(dir: &Path, e: &Error) -> String {
    let at = dir.file_name().map_or_else(
        || dir.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    format!("Couldn't create a folder in {at}: {e}")
}

/// Make a new file in `dir` under a free name and return it: "New file",
/// "New file 2" and so on; "New file.md" for Markdown; a template's own
/// name with " 2" before its extension when that is taken. If the create
/// loses a race (EEXIST), the next free name is tried rather than failing.
/// A template is copied from `templates`, without following a link.
pub fn make_file(dir: &Path, kind: &NewFile, templates: Option<&Path>) -> Result<String> {
    let (stem, ext) = match kind {
        NewFile::Empty => ("New file".to_string(), String::new()),
        NewFile::Markdown => ("New file".to_string(), ".md".to_string()),
        NewFile::Template(name) => {
            let p = Path::new(name);
            let ext = p
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy()))
                .unwrap_or_default();
            let stem = p.file_stem().map_or_else(
                || name.to_string_lossy().into_owned(),
                |s| s.to_string_lossy().into_owned(),
            );
            (stem, ext)
        }
    };
    let source = match kind {
        NewFile::Template(name) => {
            let folder = templates.ok_or_else(|| Error::Message("no Templates folder".into()))?;
            let (file, _) = DirFd::open(folder)?.open_file_nofollow(name)?;
            Some(file)
        }
        _ => None,
    };
    let fd = DirFd::open(dir)?;
    // CREATE|EXCL, and if that name appears between the check and the
    // create, try the next free one instead of failing the toast.
    for n in 1..1000 {
        let name = if n == 1 {
            format!("{stem}{ext}")
        } else {
            format!("{stem} {n}{ext}")
        };
        match rustix::fs::openat(
            fd.as_fd(),
            name.as_str(),
            rustix::fs::OFlags::WRONLY
                | rustix::fs::OFlags::CREATE
                | rustix::fs::OFlags::EXCL
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::from(0o666),
        ) {
            Ok(made) => {
                if let Some(mut from) = source {
                    let mut to = std::fs::File::from(made);
                    if let Err(e) = std::io::copy(&mut from, &mut to) {
                        drop(to);
                        let _ = rustix::fs::unlinkat(
                            fd.as_fd(),
                            name.as_str(),
                            rustix::fs::AtFlags::empty(),
                        );
                        return Err(Error::io(dir.join(&name), e));
                    }
                }
                return Ok(name);
            }
            Err(e) if e == rustix::io::Errno::EXIST => continue,
            Err(e) => return Err(Error::io(dir.join(&name), std::io::Error::from(e))),
        }
    }
    Err(Error::Message(format!("too many files named {stem}")))
}

/// The danger toast for a New file that failed.
pub fn make_file_failed_text(dir: &Path, e: &Error) -> String {
    let at = dir.file_name().map_or_else(
        || dir.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    format!("Couldn't create a file in {at}: {e}")
}

/// New file off the UI thread: create it on a worker, then a reread that
/// selects it, or a toast saying why not.
fn make_file_async(ui: &AppWindow, st: &Shared, dir: PathBuf, kind: NewFile) {
    let at = dir.clone();
    let templates = st
        .borrow()
        .ctl
        .env
        .home
        .as_ref()
        .map(|h| h.join("Templates"));
    run_device(
        ui,
        st,
        move || make_file(&at, &kind, templates.as_deref()),
        move |ui, st, made| match made {
            Ok(name) => {
                let ticket = {
                    let mut s = st.borrow_mut();
                    if s.ctl.dir != dir {
                        return;
                    }
                    s.ctl.select_on_land = Some(name.into());
                    s.ctl.begin_refresh()
                };
                start_read(ticket);
                let _ = ui;
            }
            Err(e) => show_toast(
                ui,
                st,
                "danger",
                make_file_failed_text(&dir, &e),
                Vec::new(),
                false,
                "",
            ),
        },
    );
}

/// New folder off the UI thread: mkdir on a worker, then a reread that
/// selects it, or a toast saying why not.
fn make_folder_async(ui: &AppWindow, st: &Shared, dir: PathBuf) {
    let at = dir.clone();
    run_device(
        ui,
        st,
        move || make_folder(&at),
        move |ui, st, made| match made {
            Ok(name) => {
                let ticket = {
                    let mut s = st.borrow_mut();
                    if s.ctl.dir != dir {
                        return;
                    }
                    s.ctl.select_on_land = Some(name.into());
                    s.ctl.begin_refresh()
                };
                start_read(ticket);
                let _ = ui;
            }
            Err(e) => show_toast(
                ui,
                st,
                "danger",
                make_folder_failed_text(&dir, &e),
                Vec::new(),
                false,
                "",
            ),
        },
    );
}

/// The no-trash confirm's note. It names the volume and says deleted
/// files can't be recovered.
pub fn trash_no_note(ctl: &Controller) -> String {
    match crate::devices::device_of(&ctl.devices, &ctl.dir) {
        Some(d) => format!("Files deleted on {} can't be recovered", d.name()),
        _ if crate::devices::gvfs_media_root(&ctl.dir).is_some() => {
            "Files deleted on this phone can't be recovered".into()
        }
        _ => TRASH_NO_NOTE.into(),
    }
}

/// The no-trash confirm's note when the volume isn't in the device list.
pub const TRASH_NO_NOTE: &str = "Files deleted on this drive can't be recovered";

/// The no-trash confirm's title: a phone's, a camera's, or a drive's.
pub fn trash_no_title(ctl: &Controller) -> &'static str {
    match crate::devices::device_of(&ctl.devices, &ctl.dir).map(|d| d.kind) {
        Some(crate::devices::Kind::Phone) => "This phone has no trash",
        Some(crate::devices::Kind::Camera) => "This camera has no trash",
        _ if crate::devices::gvfs_media_root(&ctl.dir).is_some() => "This phone has no trash",
        _ => "This drive has no trash",
    }
}

/// The note under a phone that waits for access (DESIGN §3).
pub const PHONE_WAITING: &str = "Unlock your phone and allow file access";

/// The waiting state's note: a phone waits for Allow, a camera to be
/// switched on in PTP mode.
pub fn waiting_note(kind: crate::devices::Kind, name: &str) -> String {
    match kind {
        crate::devices::Kind::Camera => format!("Turn on {name} and set its USB mode to PTP"),
        _ => PHONE_WAITING.into(),
    }
}

/// The phone whose (empty) top folder is open.
fn waiting_media(s: &State) -> Option<(String, crate::devices::Kind)> {
    s.side
        .devices
        .iter()
        .find(|e| e.kind.slow() && e.mounted && e.path == s.ctl.dir)
        .map(|e| (e.name.clone(), e.kind))
}

/// The name of the read-only drive the open folder is on, if it is.
fn read_only_drive(s: &State) -> Option<String> {
    s.side
        .devices
        .iter()
        .filter(|e| e.read_only && e.mounted && !e.path.as_os_str().is_empty())
        .filter(|e| s.ctl.dir.starts_with(&e.path))
        .max_by_key(|e| e.path.components().count())
        .map(|e| e.name.clone())
}

fn pane_state(ctl: &Controller) -> &'static str {
    let n = ctl.listing.view().len();
    if let Some(g) = &ctl.gone {
        if g.waiting {
            "phone-waiting"
        } else if g.removed {
            "ejected"
        } else {
            "unmounted"
        }
    } else if !ctl.loaded {
        "loading"
    } else if ctl.unreadable.is_some() {
        "denied"
    } else if n == 0 && !ctl.listing.query().is_empty() {
        "nosearch"
    } else if n == 0 && ctl.in_trash() {
        "trash-empty"
    } else if n == 0 {
        "empty"
    } else {
        "files"
    }
}

fn redraw(ui: &AppWindow, s: &State) {
    sync_viewer(ui, s);
    let ctl = &s.ctl;
    sync_drop_dest(s);
    remember_prefs(s);
    ui.set_grid(ctl.grid);
    // Live thumbnails come from the thumbnail cache, never the bundled
    // sample pictures the mock frames draw by file name.
    ui.set_mock_thumbs(false);
    ui.set_compact(ctl.compact);
    ui.set_hidden_on(ctl.listing.show_hidden());
    ui.set_can_back(ctl.can_back());
    ui.set_can_forward(ctl.can_forward());
    ui.set_can_up(ctl.can_up());
    ui.set_tile(ctl.tile());
    let content_w = ui.get_content_w();
    ctl.fit(content_w);
    ui.set_grid_columns(ctl.columns.get() as i32);
    ui.global::<Columns>().set_row_w(content_w);
    // Before the first layout the width is 0; show full names then.
    let budget = if content_w > 0.0 {
        ctl.refit_list(content_w);
        name_chars(content_w)
    } else {
        usize::MAX
    };
    // Fill the visible model in chunks, keeping whatever is already on
    // screen so scroll and selection don't reset and the pane never
    // flashes empty while a large folder streams in.
    let filling = fill_rows(ui, s, budget);
    sync_grid_thumbs(ui, s);
    let (column, desc) = ctl.sort_header();
    ui.set_sort_column(column);
    ui.set_sort_desc(desc);
    let crumbs = draw_crumbs(ui, s);
    ui.set_path_text(ctl.crumb_dir().display().to_string().into());
    ui.set_nav_busy(ctl.nav_pending());
    draw_side(ui, s);
    if let Some(denied) = ctl.unreadable {
        let name = crumb_name(&crumbs);
        ui.set_state_title(
            if denied {
                format!("No permission to open {name}")
            } else {
                format!("Can't open {name}")
            }
            .into(),
        );
        ui.set_state_note(
            if denied {
                denied_note(&ctl.dir)
            } else {
                String::new()
            }
            .into(),
        );
    }
    if let Some(g) = &ctl.gone {
        ui.set_state_title(
            if g.removed {
                format!("{} was removed", g.name)
            } else {
                format!("{} is not mounted", g.name)
            }
            .into(),
        );
        ui.set_state_note(SharedString::new());
    }
    // Rows still streaming in: the bar under the toolbar runs and the
    // status bar says so instead of showing a count that is still growing.
    ui.set_reading(!ctl.loaded || filling);
    ui.set_status_left(ctl.status_line(filling).into());
    ui.set_trash_view(ctl.in_trash());
    ui.set_trash_can_restore(matches!(ctl.restore_selected(), Action::Run(_)));
    ui.set_trash_note(ctl.trash_note().into());
    let n = ctl.listing.view().len();
    ui.set_search_query(ctl.listing.query().into());
    ui.set_search_scope(format!("in {}", ctl.dir_name()).into());
    ui.set_search_count(if ctl.listing.query().is_empty() {
        SharedString::new()
    } else {
        n.to_string().into()
    });
    if n == 0 {
        if let Some((title, note)) = ctl.no_match_text() {
            ui.set_state_title(title.into());
            ui.set_state_note(note.into());
        }
    }
    draw_pane_state(ui, s);
    match ctl.drag_label() {
        Some((label, glyph)) => {
            ui.set_drag_label(label.into());
            ui.set_drag_glyph(glyph.into());
        }
        None => ui.set_drag_label(SharedString::new()),
    }
    // The ring shows after keyboard use only; -1 draws none.
    ui.set_dialog_focus(if ctl.kbd { ctl.focus } else { -1 });
    ui.set_danger_armed(ctl.armed);
    ui.set_trash_dont_ask(ctl.dont_ask);
    // [Search hidden files] only when hidden files were left out.
    ui.set_search_hidden_offer(!ctl.listing.show_hidden() && ctl.listing.hidden_count() > 0);
    match &ctl.dialog {
        Some(d) => {
            ui.set_overlay(d.overlay().into());
            match d {
                Dialog::EmptyTrash(names) => {
                    ui.set_confirm_noun(format!("{} in Trash", ops::count(names.len())).into());
                    ui.set_confirm_names(names_text(names).into());
                    ui.set_confirm_names_count(names.len().min(6) as i32);
                }
                Dialog::Trash(names) | Dialog::TrashNo(names) | Dialog::Delete(names) => {
                    ui.set_trash_no_title(trash_no_title(ctl).into());
                    ui.set_trash_no_note(trash_no_note(ctl).into());
                    ui.set_confirm_noun(noun(names).into());
                    ui.set_confirm_names(names_text(names).into());
                    ui.set_confirm_names_count(names.len().min(6) as i32);
                }
                Dialog::ClearThumbs(cache) => {
                    let home = ctl.env.home.as_deref();
                    ui.set_confirm_noun("Robin's thumbnails".into());
                    ui.set_confirm_names(
                        format!(
                            "{}\nOther apps' thumbnails stay",
                            tilde(&cache.join("thumbnails"), home)
                        )
                        .into(),
                    );
                    ui.set_confirm_names_count(2);
                }
                Dialog::Refused { .. } => {}
                Dialog::Conflict { ask, apply_all } => conflict_props(ui, ask, *apply_all),
                Dialog::Properties(p) => {
                    ui.set_props_title(p.title.as_str().into());
                    ui.set_props_glyph(p.glyph.as_str().into());
                    let facts: Vec<crate::Fact> = p.facts.iter().map(prop_to_fact).collect();
                    ui.set_props_facts(ModelRc::new(Rc::new(VecModel::from(facts))));
                    ui.set_props_focus_tip(
                        p.facts
                            .iter()
                            .position(|f| !f.tip.is_empty())
                            .map(|i| i as i32)
                            .unwrap_or(-1),
                    );
                }
            }
        }
        None if s.open_with.is_some() => {
            if let Some(ow) = &s.open_with {
                open_with::sync(ui, ow, ctl.kbd);
            }
            ui.set_overlay("open-with-live".into());
        }
        None if s.dev.unlock.is_some() => {
            if let Some(u) = &s.dev.unlock {
                ui.set_unlock_name(u.name.as_str().into());
                ui.set_unlock_error(u.error.as_str().into());
                ui.set_unlock_busy(u.busy);
                ui.set_unlock_select(u.select);
                ui.set_unlock_shown(u.shown);
                ui.set_unlock_focus(u.focus);
            }
            ui.set_overlay("unlock-live".into());
        }
        None if ctl.file_menu.is_some() => {
            if let Some(m) = &ctl.file_menu {
                ui.set_file_menu_items(ModelRc::new(Rc::new(VecModel::from(m.items.clone()))));
                ui.set_menu_at_x(m.at.0);
                ui.set_menu_at_y(m.at.1);
            }
            sync_menu_focus(ui, ctl);
            ui.set_overlay("menu-file".into());
        }
        None if ctl.device_menu.is_some() => {
            sync_menu_focus(ui, ctl);
            ui.set_overlay("menu-device".into());
        }
        None if ctl.searching => ui.set_overlay("search".into()),
        None if s.about => ui.set_overlay("about".into()),
        None => ui.set_overlay(SharedString::new()),
    }
    sync_rename(ui, s);
    reveal(ui, s);
    ui.set_window_title(ctl.window_title().into());
    if s.lock.is_some() {
        crate::desktop::publish_cwd(&ctl.dir);
    }
}

/// The open menu's highlight: which line has focus, and the submenu
/// beside it when one is open. Hover and arrow keys land here, so a move
/// repaints the lines' highlight and nothing else; the lines themselves
/// are only replaced when a submenu opens.
fn sync_menu_focus(ui: &AppWindow, ctl: &Controller) {
    let Some(nav) = ctl.menu_focus() else {
        return;
    };
    ui.set_menu_focus(nav.at(0).map_or(-1, |i| i as i32));
    let menu = ctl.file_menu.as_ref();
    // The submenu beside the focused line, and the one beside that.
    match (nav.open_sub(), menu) {
        (Some(line), Some(m)) => {
            if ui.get_menu_sub_line() != line as i32 {
                let mut sub = if m.bg.is_empty() {
                    m.subs.get(line).cloned().unwrap_or_default()
                } else {
                    crate::menus::bg_items(crate::menus::bg_level(&m.bg, &[line]))
                };
                crate::menus::stack(&mut sub, ctl.compact);
                ui.set_menu_sub_items(ModelRc::new(Rc::new(VecModel::from(sub))));
                ui.set_menu_sub_line(line as i32);
            }
            ui.set_menu_sub_focus(nav.at(1).map_or(-1, |i| i as i32));
        }
        _ => {
            ui.set_menu_sub_line(-1);
            ui.set_menu_sub_focus(-1);
        }
    }
    match (nav.depth() >= 3, nav.at(0), nav.at(1), menu) {
        (true, Some(l0), Some(l1), Some(m)) if !m.bg.is_empty() => {
            if ui.get_menu_sub2_line() != l1 as i32 {
                let sub = crate::menus::bg_items(crate::menus::bg_level(&m.bg, &[l0, l1]));
                ui.set_menu_sub2_items(ModelRc::new(Rc::new(VecModel::from(sub))));
                ui.set_menu_sub2_line(l1 as i32);
            }
            ui.set_menu_sub2_focus(nav.at(2).map_or(-1, |i| i as i32));
        }
        _ => {
            ui.set_menu_sub2_line(-1);
            ui.set_menu_sub2_focus(-1);
        }
    }
}

/// The inline rename field's row, text, pre-selection, reason and
/// state. The text is set only when a new edit starts, so a redraw
/// never fights the typing.
fn sync_rename(ui: &AppWindow, s: &State) {
    let ctl = &s.ctl;
    let Some(r) = &ctl.rename else {
        ui.set_rename_at(-1);
        if s.rename_shown.borrow_mut().take().is_some() {
            ui.invoke_focus_keys();
        }
        return;
    };
    let at = ctl
        .listing
        .view()
        .iter()
        .position(|e| e.name == r.name)
        .map_or(-1, |i| i as i32);
    if s.rename_shown.borrow().as_ref() != Some(&r.name) {
        ui.set_rename_text(r.text.as_str().into());
        ui.set_rename_stem(ctl.rename_stem() as i32);
        *s.rename_shown.borrow_mut() = Some(r.name.clone());
    }
    ui.set_rename_error(r.error.clone().unwrap_or_default().into());
    ui.set_rename_busy(r.busy);
    ui.set_rename_at(at);
}

/// Scroll the list or grid just enough to show `ctl.reveal` (an item
/// being renamed, or just renamed).
fn reveal(ui: &AppWindow, s: &State) {
    let Some(name) = s.ctl.reveal.borrow_mut().take() else {
        return;
    };
    let ctl = &s.ctl;
    let Some(i) = ctl.listing.view().iter().position(|e| e.name == name) else {
        return;
    };
    if ctl.grid {
        let columns = ctl.columns.get().max(1);
        let line_h = ctl.tile() + 60.0;
        let top = (i / columns) as f32 * line_h;
        let to = scroll_to_show(ui.get_grid_scroll(), ui.get_grid_view_h(), top, line_h);
        ui.set_grid_scroll(to);
    } else {
        let row_h = if ctl.compact { 24.0 } else { 30.0 };
        let to = scroll_to_show(
            ui.get_list_scroll(),
            ui.get_list_view_h(),
            i as f32 * row_h,
            row_h,
        );
        ui.set_list_scroll(to);
    }
}

thread_local! {
    /// Set by the render harness: renames fail as a phone folder that
    /// refuses them would (EOPNOTSUPP), without touching the file.
    static REFUSE_RENAMES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set by the render harness: renames end half way, as a case-only
    /// rename whose way back failed, without touching the file.
    static STRAND_RENAMES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// For the render harness: make renames end stranded under a hidden name.
pub fn strand_renames(on: bool) {
    STRAND_RENAMES.with(|r| r.set(on));
}

/// For the render harness: make renames refuse, as some MTP folders do.
pub fn refuse_renames(on: bool) {
    REFUSE_RENAMES.with(|r| r.set(on));
}

/// Rename on a worker: a phone answers each call over USB, so the field
/// waits (dimmed) instead of the window freezing.
fn rename_async(ui: &AppWindow, st: &Shared, dir: PathBuf, from: OsString, to: OsString) {
    redraw(ui, &st.borrow());
    let (d, f, t) = (dir.clone(), from.clone(), to.clone());
    let refuse = REFUSE_RENAMES.with(|r| r.get());
    let strand = STRAND_RENAMES.with(|r| r.get());
    run_device(
        ui,
        st,
        move || {
            if strand {
                let mut hidden = OsString::from(".robin-rename-4127-0-");
                hidden.push(&f);
                return Err(crate::rename::Failure::Stranded { hidden });
            }
            if refuse {
                return Err(crate::rename::Failure::Refused(
                    rustix::io::Errno::OPNOTSUPP,
                ));
            }
            crate::rename::rename(&d, &f, &t)
        },
        move |ui, st, got| {
            let action = st.borrow_mut().ctl.rename_landed(&dir, &from, &to, got);
            redraw(ui, &st.borrow());
            apply(ui, st, action);
        },
    );
}

/// A click away from the rename field: save a valid new name, drop
/// anything else.
fn blur_rename(ui: &AppWindow, st: &Shared) {
    let action = match st.try_borrow_mut() {
        Ok(mut s) if s.ctl.rename.is_some() => s.ctl.rename_blur(),
        _ => return,
    };
    apply(ui, st, action);
}

/// The toast headline when a half-done case-only rename left the item
/// under a hidden name; the name itself is the toast's pinned line.
pub const STRANDED_HEAD: &str = "Couldn't finish renaming. It's now this hidden file:";

/// The toast's action that only closes it.
pub const TOAST_DISMISS: &str = "Dismiss";

/// What the stranded-rename toast shows. It is sticky: no timer hides
/// it, and a newer toast sits on top of it rather than replacing it.
/// Only [Dismiss] removes it.
pub struct StrandedToast {
    pub tone: &'static str,
    pub text: String,
    pub details: Vec<String>,
    pub action: &'static str,
}

pub fn stranded_toast(hidden: &std::ffi::OsStr) -> StrandedToast {
    StrandedToast {
        tone: "danger",
        text: STRANDED_HEAD.into(),
        details: vec![hidden.to_string_lossy().into_owned()],
        action: TOAST_DISMISS,
    }
}

/// The same in one line, for the inline field.
pub fn stranded_text(hidden: &std::ffi::OsStr) -> String {
    format!("{STRANDED_HEAD} {}", hidden.to_string_lossy())
}

thread_local! {
    /// The clipboard helpers scripted renders and tests pretend are
    /// installed, and the session they pretend to run in.
    static CLIP_FAKE: RefCell<(Vec<&'static str>, crate::clipboard::Session)> =
        RefCell::new((vec!["wl-copy"], crate::clipboard::Session { wayland: true, x11: false }));
}

/// For the render harness and tests: which clipboard helpers exist.
pub fn fake_clipboard(installed: &[&'static str], session: crate::clipboard::Session) {
    CLIP_FAKE.with(|c| *c.borrow_mut() = (installed.to_vec(), session));
}

/// Copy path: hand the paths, one per line, to a clipboard helper on a
/// worker, and only say they were copied once a helper took them.
fn copy_paths(ui: &AppWindow, st: &Shared, paths: Vec<PathBuf>) {
    use crate::clipboard;
    let n = paths.len();
    let text = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    let land = move |ui: &AppWindow, st: &Shared, out: clipboard::Outcome| {
        let (tone, text) = clipboard::paths_toast(&out, n);
        show_toast(ui, st, tone, text, Vec::new(), false, "");
    };
    copy_text(ui, st, text, land);
}

/// [Copy] under a revealed LOCATION: the coordinates as text.
fn copy_location(ui: &AppWindow, st: &Shared) {
    let text = {
        let s = st.borrow();
        let Some(v) = s.ctl.viewer.as_ref().filter(|v| v.location_shown) else {
            return;
        };
        let path = s.ctl.dir.join(v.current());
        let pics = s.pics.borrow();
        let Some(loc) = pics
            .photo
            .as_ref()
            .filter(|(p, _)| *p == path)
            .and_then(|(_, photo)| photo.location.clone())
        else {
            return;
        };
        loc.coords()
    };
    let land = |ui: &AppWindow, st: &Shared, out: crate::clipboard::Outcome| {
        let (tone, text) = crate::clipboard::location_toast(&out);
        show_toast(ui, st, tone, text, Vec::new(), false, "");
    };
    copy_text(ui, st, text, land);
}

/// Hand `text` to a clipboard helper on a worker; `land` says how it went.
fn copy_text(
    ui: &AppWindow,
    st: &Shared,
    text: String,
    land: impl FnOnce(&AppWindow, &Shared, crate::clipboard::Outcome) + Send + 'static,
) {
    use crate::clipboard;
    if SCRIPTED.with(|s| s.get()) {
        let (installed, session) = CLIP_FAKE.with(|c| c.borrow().clone());
        let fake = clipboard::Fake {
            installed,
            ..clipboard::Fake::default()
        };
        let out = clipboard::copy_with(&fake, session, text.as_bytes());
        for (argv, _) in fake.calls.into_inner() {
            LAUNCHED.with(|l| {
                l.borrow_mut()
                    .push(argv.into_iter().map(Into::into).collect())
            });
        }
        land(ui, st, out);
        return;
    }
    run_device(ui, st, move || clipboard::copy(text.as_bytes()), land);
}

/// Start a navigation read: drop targets follow it, and a slow one shows
/// as pending after `NAV_PENDING_AFTER`.
fn start_nav(ui: &AppWindow, st: &Shared, ticket: ReadTicket) {
    ui.set_stats_mode("".into());
    sync_drop_dest(&st.borrow());
    let gen = ticket.gen();
    let retargeted = st.borrow().ctl.nav_pending();
    if retargeted {
        redraw(ui, &st.borrow());
    }
    start_read(Some(ticket));
    let st = st.clone();
    let ui = ui.as_weak();
    slint::Timer::single_shot(NAV_PENDING_AFTER, move || {
        let Some(ui) = ui.upgrade() else { return };
        let mut s = st.borrow_mut();
        if s.ctl.tick_nav(gen, std::time::Instant::now()) {
            redraw(&ui, &s);
        }
    });
}

fn apply(ui: &AppWindow, st: &Shared, action: Action) {
    match action {
        Action::None => {}
        Action::Redraw => redraw(ui, &st.borrow()),
        Action::MenuFocus => sync_menu_focus(ui, &st.borrow().ctl),
        Action::DevicePick(line) => device_menu_pick(ui, st, line),
        Action::Open(d) => {
            // Every danger dialog arms after a beat, not just Delete:
            // Empty Trash used to stay disarmed for good.
            let delete = matches!(
                d,
                Dialog::Delete(_) | Dialog::EmptyTrash(_) | Dialog::ClearThumbs(_)
            );
            st.borrow_mut().ctl.open_dialog(d);
            redraw(ui, &st.borrow());
            start_folder_size(ui, st);
            if delete {
                let w = ui.as_weak();
                let st2 = st.clone();
                st.borrow().arm_timer.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(600),
                    move || {
                        st2.borrow_mut().ctl.armed = true;
                        if let Some(ui) = w.upgrade() {
                            ui.set_danger_armed(true);
                        }
                    },
                );
            }
        }
        Action::Navigate(dir) => {
            let ticket = st.borrow_mut().ctl.begin_navigate(dir);
            start_nav(ui, st, ticket);
        }
        Action::Travel(step) => {
            let ticket = st
                .borrow_mut()
                .ctl
                .begin_travel(step, std::time::Instant::now());
            if let Some(ticket) = ticket {
                start_nav(ui, st, ticket);
            }
        }
        Action::Launch(argv) => launch(ui, st, argv),
        Action::ChooseApp(path) => open_with::begin(ui, st, path),
        Action::Player(cmd) => play_cmd(ui, st, cmd),
        Action::Fullscreen => {
            let full = !ui.window().is_fullscreen();
            ui.window().set_fullscreen(full);
            ui.set_view_full(full);
        }
        Action::ClearThumbs(cache) => clear_thumbs(ui, st, cache),
        Action::Refuse(why) => show_toast(ui, st, "warning", why, Vec::new(), false, ""),
        Action::Danger(why) => show_toast(ui, st, "danger", why, Vec::new(), false, ""),
        Action::Stranded(hidden) => {
            redraw(ui, &st.borrow());
            // The hidden name is long: it gets the toast's pinned line,
            // which wraps, instead of being cut off in the headline.
            // It stays (no timer) until [Dismiss], even if a newer toast
            // sits on top of it: it is the only place the hidden name
            // is shown.
            let t = stranded_toast(&hidden);
            push_toast(
                ui,
                st,
                Toast {
                    tone: t.tone.into(),
                    text: t.text,
                    details: t.details,
                    pinned: true,
                    action: t.action.into(),
                    open: true,
                    sticky: true,
                    ..Toast::default()
                },
            );
            let ticket = st.borrow_mut().ctl.begin_refresh();
            start_read(ticket);
        }
        Action::Reread => {
            let ticket = st.borrow_mut().ctl.begin_refresh();
            start_read(ticket);
        }
        Action::MakeFolder(dir) => make_folder_async(ui, st, dir),
        Action::MakeFile(dir, kind) => make_file_async(ui, st, dir, kind),
        Action::OpenTerminal(argv, dir) => launch_in(ui, st, argv, Some(dir)),
        Action::Rename { dir, from, to } => rename_async(ui, st, dir, from, to),
        Action::RenameUi => sync_rename(ui, &st.borrow()),
        Action::CopyPaths(paths) => copy_paths(ui, st, paths),
        Action::About => {
            st.borrow_mut().about = true;
            redraw(ui, &st.borrow());
        }
        Action::Answer(choice) => {
            if let Some(tx) = st.borrow_mut().reply.take() {
                let _ = tx.send(choice);
            }
            redraw(ui, &st.borrow());
        }
        Action::CancelJob => {
            if let Some(c) = &st.borrow().cancel {
                c.cancel();
            }
            let pending = {
                let mut s = st.borrow_mut();
                if matches!(s.ctl.dialog, Some(Dialog::Conflict { .. })) {
                    s.ctl.close_dialog();
                }
                s.reply.take()
            };
            if let Some(tx) = pending {
                let _ = tx.send(None);
                redraw(ui, &st.borrow());
            }
            st.borrow_mut().queue.clear();
            ui.set_job_detail("Cancelling after this item…".into());
        }
        Action::Run(job) => {
            // What a phone can't do is refused before it starts, not
            // part-way through.
            let refused = job_refusal(&st.borrow().ctl, &job);
            if let Some(why) = refused {
                show_toast(ui, st, "warning", why, Vec::new(), false, "");
                return;
            }
            st.borrow_mut().queue.push_back(job);
            redraw(ui, &st.borrow());
            pump(ui, st);
        }
    }
}

/// Start the next queued job if none is running.
fn pump(ui: &AppWindow, st: &Shared) {
    let (job, env, cancel) = {
        let mut s = st.borrow_mut();
        if s.ctl.job_running {
            return;
        }
        let Some(mut job) = s.queue.pop_front() else {
            return;
        };
        // On a phone, copies skip metadata and moves copy then delete.
        job.src_media = s.ctl.limits_at(&job.src).slow;
        job.dest_media = s.ctl.limits_at(&job.dest).slow;
        s.ctl.job_running = true;
        s.running = Some(job.clone());
        let cancel = Arc::new(Cancel::new());
        s.cancel = Some(cancel.clone());
        (job, s.ctl.env.clone(), cancel)
    };
    let check = copy_check(&st.borrow(), &job)
        .map(|(name, mount, fat)| (name, mount, fat, st.borrow().ctl.mounts.clone()));
    // Free space and FAT32's file limit, read before a byte is written.
    let preflight = move |job: &Job| {
        let (name, mount, fat, mounts) = check?;
        // A phone's top folder spans its storages and reports no size:
        // ask the storage the copy goes to. No size reads as unknown.
        let at = if job.dest_media { &job.dest } else { &mount };
        let free = mounts
            .space(at)
            .ok()
            .filter(|s| s.total > 0)
            .map_or(u64::MAX, |s| s.free);
        crate::devices::preflight(&job.src, &job.names, free, fat).map(|p| (name, p))
    };
    ui.set_job_on(true);
    ui.set_job_glyph(job.glyph().into());
    ui.set_job_label(job.label().into());
    ui.set_job_detail(format!("0 of {}", ops::count(job.names.len())).into());
    ui.set_job_amount(0.0);
    // Renders have no event loop to post back to: run the job here.
    if SCRIPTED.with(|s| s.get()) {
        if let Some((name, p)) = preflight(&job) {
            preflight_refused(ui, st, &name, p);
            return;
        }
        // A render may script the answers to name clashes; without a
        // script every clash keeps both.
        let mut script = SCRIPTED_ASK.with(|a| a.borrow_mut().take());
        let dest_name = job.dest.file_name().map_or_else(
            || job.dest.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let outcome = match script.as_mut() {
            Some(answer) => {
                let mut ask = |p: &ConflictPrompt| answer(&dest_name, p);
                ops::run_asking(&job, &env, &cancel, &mut |_| {}, &mut ask)
            }
            None => ops::run(&job, &env, &cancel, &mut |_| {}),
        };
        if let Some(answer) = script {
            SCRIPTED_ASK.with(|a| *a.borrow_mut() = Some(answer));
        }
        done(ui, st, job, outcome);
        return;
    }
    let dest = job.dest.file_name().map_or_else(
        || job.dest.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    std::thread::spawn(move || {
        if let Some((name, p)) = preflight(&job) {
            let _ = slint::invoke_from_event_loop(move || {
                with_state(|ui, st| preflight_refused(&ui, st, &name, p));
            });
            return;
        }
        let mut ask = |prompt: &ConflictPrompt| -> Result<ConflictChoice> {
            let (tx, rx) = mpsc::channel();
            let ask = ConflictAsk {
                prompt: prompt.clone(),
                dest: dest.clone(),
            };
            let _ = slint::invoke_from_event_loop(move || {
                with_state(|ui, st| ask_conflict(&ui, st, ask, tx));
            });
            // The window answers on the event loop; this thread waits so
            // the transfer resumes exactly where it stopped.
            match rx.recv() {
                Ok(Some(choice)) => Ok(choice),
                _ => Err(Error::Cancelled),
            }
        };
        let outcome = ops::run_asking(
            &job,
            &env,
            &cancel,
            &mut |p: &Progress| {
                let (detail, amount) = (p.detail(), p.amount());
                let _ = slint::invoke_from_event_loop(move || {
                    with_state(|ui, _| {
                        if !ui.get_job_detail().starts_with("Cancelling") {
                            ui.set_job_detail(detail.into());
                        }
                        ui.set_job_amount(amount);
                    });
                });
            },
            &mut ask,
        );
        let _ = slint::invoke_from_event_loop(move || {
            with_state(|ui, st| done(&ui, st, job, outcome));
        });
    });
}

/// Show the job thread's conflict question. Another dialog open means the
/// user is mid-answer elsewhere, so the question waits for it to close.
fn ask_conflict(
    ui: &AppWindow,
    st: &Shared,
    ask: ConflictAsk,
    tx: mpsc::Sender<Option<ConflictChoice>>,
) {
    if st.borrow().ctl.dialog.is_some() {
        let w = ui.as_weak();
        let st = st.clone();
        slint::Timer::single_shot(Duration::from_millis(200), move || {
            if let Some(ui) = w.upgrade() {
                ask_conflict(&ui, &st, ask, tx);
            }
        });
        return;
    }
    st.borrow_mut().reply = Some(tx);
    apply(
        ui,
        st,
        Action::Open(Dialog::Conflict {
            ask,
            apply_all: false,
        }),
    );
}

pub fn conflict_props(ui: &AppWindow, ask: &ConflictAsk, apply_all: bool) {
    let p = &ask.prompt;
    let folders = p.kind == ConflictKind::FolderFolder;
    let (existing_dir, incoming_dir) = match p.kind {
        ConflictKind::FileFile => (false, false),
        ConflictKind::FolderFolder => (true, true),
        ConflictKind::FileFolder => (false, true),
        ConflictKind::FolderFile => (true, false),
    };
    ui.set_conflict_title(conflict_title(&ask.dest, p).into());
    ui.set_conflict_name(p.name.as_str().into());
    let kind_of = |dir: bool| -> SharedString {
        if dir {
            "Folder".into()
        } else {
            Path::new(&p.name)
                .extension()
                .map(|e| format!("{} file", e.to_string_lossy().to_uppercase()))
                .unwrap_or_else(|| "File".into())
                .into()
        }
    };
    ui.set_conflict_kind(kind_of(existing_dir));
    ui.set_conflict_incoming_kind(kind_of(incoming_dir));
    ui.set_conflict_rel(p.rel.clone().unwrap_or_default().into());
    ui.set_conflict_counts(counts_line(p).into());
    ui.set_conflict_replace_enabled(p.can_replace());
    ui.set_conflict_existing_size(
        size_line(existing_dir, p.existing_size, p.existing_items).into(),
    );
    ui.set_conflict_incoming_size(
        size_line(incoming_dir, p.incoming_size, p.incoming_items).into(),
    );
    ui.set_conflict_existing_folder(existing_dir);
    ui.set_conflict_incoming_folder(incoming_dir);
    // Replacing a folder with a folder merges into it; the button says so.
    ui.set_conflict_replace_label(if folders { "Merge" } else { "Replace" }.into());
    ui.set_conflict_existing_date(fsops::short_date(p.existing_mtime).into());
    ui.set_conflict_incoming_date(fsops::short_date(p.incoming_mtime).into());
    let (existing, incoming) = side_badges(p);
    let at = |v: &[&'static str], i: usize| SharedString::from(v.get(i).copied().unwrap_or(""));
    ui.set_conflict_existing_badge(at(&existing, 0));
    ui.set_conflict_existing_badge2(at(&existing, 1));
    ui.set_conflict_incoming_badge(at(&incoming, 0));
    ui.set_conflict_incoming_badge2(at(&incoming, 1));
    let both = keep_both_name(&p.name, incoming_dir);
    ui.set_conflict_hint(format!("Keep both saves it as {both}").into());
    ui.set_conflict_note(
        if p.can_replace() {
            cancel_note(folders)
        } else {
            ""
        }
        .into(),
    );
    // Replace is the primary button, amber when what it overwrites is
    // newer than what replaces it. Merge stays accent: it overwrites
    // nothing by itself.
    ui.set_conflict_replace_warn(!folders && p.existing_mtime > p.incoming_mtime);
    ui.set_conflict_apply_label(apply_label(p.kind, p.of_kind).into());
    ui.set_conflict_apply(apply_all);
}

/// A conflict side's size line: a file's size, or a folder's item count
/// as the list view shows it.
/// Thunar-style type names for the Type column; unknown extensions read
/// as "XYZ file" and files without one as "File".
/// The glyph and colour role for a row. Roles: 0 ink, 1 accent (cyan),
/// 2 danger (red), 3 warning (amber), 4 muted, as in `ui/app.slint`.
pub fn file_icon(is_dir: bool, ext: &str) -> (&'static str, i32) {
    if is_dir {
        return ("󰉋", 1);
    }
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "svg" | "tif" | "tiff"
        | "raw" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "raf" | "rw2" | "orf" => ("󰈟", 0),
        "mp4" | "m4v" | "mkv" | "webm" | "mov" | "avi" => ("󰕧", 1),
        "mp3" | "flac" | "ogg" | "opus" | "wav" | "m4a" => ("󰎆", 1),
        "pdf" => ("󰈦", 2),
        "zip" | "tar" | "gz" | "zst" | "xz" | "bz2" | "7z" | "rar" => ("󰗄", 3),
        "toml" | "json" | "yaml" | "yml" => ("\u{e6b2}", 1),
        "ini" | "conf" | "cfg" => ("\u{f0493}", 0), // 󰒓 settings
        "md" | "txt" => ("\u{f0354}", 0),
        _ => ("󰈔", 4),
    }
}

pub fn kind_name(ext: &str) -> String {
    let ext = ext.to_ascii_lowercase();
    let known = match ext.as_str() {
        "jpg" | "jpeg" => "JPEG image",
        "png" => "PNG image",
        "gif" => "GIF image",
        "webp" => "WebP image",
        "heic" => "HEIC image",
        "heif" => "HEIF image",
        "svg" => "SVG image",
        "tif" | "tiff" => "TIFF image",
        "raw" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "raf" | "rw2" | "orf" => "Raw image",
        "mp4" | "m4v" => "MPEG-4 video",
        "mkv" => "Matroska video",
        "webm" => "WebM video",
        "mov" => "QuickTime video",
        "mp3" => "MP3 audio",
        "flac" => "FLAC audio",
        "ogg" | "opus" => "Ogg audio",
        "wav" => "WAV audio",
        "md" => "Markdown",
        "txt" => "Plain text",
        "toml" => "TOML",
        "json" => "JSON",
        "pdf" => "PDF document",
        "zip" | "tar" | "gz" | "xz" | "zst" | "7z" => "Archive",
        "rs" => "Rust source",
        "sh" => "Shell script",
        "" => "File",
        _ => return format!("{} file", ext.to_uppercase()),
    };
    known.to_string()
}

pub fn size_line(dir: bool, size: u64, items: Option<usize>) -> String {
    match (dir, items) {
        (false, _) => human(size),
        (true, Some(i)) => crate::ops::count(i),
        (true, None) => String::new(),
    }
}

/// Neither a Replace nor the overwrites inside a Merge are taken back by
/// Cancel; the dialog says so where the choice is made.
pub fn cancel_note(folders: bool) -> &'static str {
    if folders {
        "Replaced files aren't restored on cancel."
    } else {
        "A replaced file isn't restored on cancel."
    }
}

/// The dialog's title: a folder is named as one, since the clash may be
/// deep inside a merge and the path line says where.
pub fn conflict_title(dest: &str, p: &ConflictPrompt) -> String {
    // Inside a merge the clash is in the folder holding it, not the
    // folder the job pastes into.
    let holder = p
        .rel
        .as_deref()
        .and_then(|rel| Path::new(rel).parent()?.file_name()?.to_str())
        .unwrap_or(dest);
    let existing_folder = matches!(
        p.kind,
        ConflictKind::FolderFolder | ConflictKind::FolderFile
    );
    if existing_folder {
        format!("{holder} already has a folder “{}”", p.name)
    } else {
        format!("{holder} already has “{}”", p.name)
    }
}

/// The muted line under a folder clash's cards: what merging adds and
/// asks about, counted before the dialog opened.
pub fn counts_line(p: &ConflictPrompt) -> String {
    if p.mixed() {
        return "A file and a folder can't replace each other".into();
    }
    if p.kind != ConflictKind::FolderFolder {
        return String::new();
    }
    if p.same_item {
        return format!("Can't merge {} into itself", p.name);
    }
    let Some(m) = p.merge else {
        return "Merge adds the items that aren't already there".into();
    };
    let items = ops::count(m.adds);
    match (m.adds, m.clashes) {
        (0, 0) => "Merge adds nothing: everything is already there".into(),
        (_, 0) => format!("Merge adds {items} and nothing clashes"),
        (0, c) => format!(
            "Merge adds nothing new and asks about {c} that clash{}",
            if c == 1 { "es" } else { "" }
        ),
        (_, c) => format!(
            "Merge adds {items} and asks about {c} that clash{}",
            if c == 1 { "es" } else { "" }
        ),
    }
}

/// The apply-to-all toggle names the kind of clash it covers, and how
/// many the job expects of that kind, since an answer only carries over
/// to clashes of that kind.
pub fn apply_label(kind: ConflictKind, of_kind: Option<usize>) -> String {
    let what = match kind {
        ConflictKind::FileFile => "file conflicts",
        ConflictKind::FolderFolder => "folder conflicts",
        ConflictKind::FileFolder | ConflictKind::FolderFile => "file-and-folder conflicts",
    };
    match of_kind {
        Some(n) if n > 1 => format!("Apply to all {n} {what}"),
        _ => format!("Apply to all {what}"),
    }
}

/// ("Larger", "Newer") badges for the (existing, incoming) side.
pub fn conflict_badges(
    p: &ConflictPrompt,
) -> ((&'static str, &'static str), (&'static str, &'static str)) {
    let sized = p.kind == ConflictKind::FileFile;
    let larger = match p.existing_size.cmp(&p.incoming_size) {
        _ if !sized => ("", ""),
        std::cmp::Ordering::Greater => ("Larger", ""),
        std::cmp::Ordering::Less => ("", "Larger"),
        std::cmp::Ordering::Equal => ("", ""),
    };
    let newer = match p.existing_mtime.cmp(&p.incoming_mtime) {
        std::cmp::Ordering::Greater => ("Newer", ""),
        std::cmp::Ordering::Less => ("", "Newer"),
        std::cmp::Ordering::Equal => ("", ""),
    };
    (larger, newer)
}

/// Every badge each side earns, in reading order: a file both newer and
/// larger shows "Newer" and "Larger" side by side.
pub fn side_badges(p: &ConflictPrompt) -> (Vec<&'static str>, Vec<&'static str>) {
    let (larger, newer) = conflict_badges(p);
    let keep = |v: [&'static str; 2]| v.into_iter().filter(|b| !b.is_empty()).collect();
    (keep([newer.0, larger.0]), keep([newer.1, larger.1]))
}

/// The first name Keep both tries: "photo (2).jpg", or "v1.2 (2)" for a
/// folder. The same function names the real copy.
pub fn keep_both_name(name: &str, is_dir: bool) -> String {
    fsops::keep_both_name(name, is_dir, 2)
}

fn with_state(f: impl FnOnce(AppWindow, &Shared)) {
    STATE.with(|s| {
        if let Some((st, w)) = s.borrow().as_ref() {
            if let Some(ui) = w.upgrade() {
                f(ui, st);
            }
        }
    });
}

fn done(ui: &AppWindow, st: &Shared, job: Job, outcome: Outcome) {
    ui.set_job_on(false);
    let yanked = st.borrow_mut().dev.yanked.take();
    let dialog = {
        let mut s = st.borrow_mut();
        s.ctl.job_running = false;
        s.cancel = None;
        s.running = None;
        let ticket = s.ctl.begin_refresh();
        start_read(ticket);
        s.ctl.finish(&job, &outcome)
    };
    redraw(ui, &st.borrow());
    let mut toast = outcome.toast(job.kind);
    let was_yanked = yanked.is_some();
    if let Some(name) = yanked {
        // Pulled out mid-job: say so instead of "…, 5 failed, then cancelled".
        toast.tone = "danger";
        toast.text = yanked_text(&name, &job, outcome.done);
        toast.undo = false;
    }
    if outcome.done > 0
        || !toast.details.is_empty()
        || outcome.cancelled
        || was_yanked
        || !outcome.self_merges.is_empty()
    {
        if toast.undo {
            st.borrow_mut().undo = outcome.trashed.clone();
        }
        show_toast(
            ui,
            st,
            toast.tone,
            toast.text,
            toast.details,
            toast.pinned,
            if toast.undo { "Undo" } else { "" },
        );
    }
    if let Some(d) = dialog {
        if matches!(d, Dialog::Refused { .. }) {
            set_refusal(ui, &refusal_view(&outcome.refused));
        }
        apply(ui, st, Action::Open(d));
    }
    pump(ui, st);
    eject_when_free(ui, st);
}

/// "SANDISK was removed: copied 3 of 8 items".
pub fn yanked_text(name: &str, job: &Job, done: usize) -> String {
    let verb = match job.kind {
        ops::JobKind::Copy => "copied",
        ops::JobKind::Move => "moved",
        _ => "finished",
    };
    format!(
        "{name} was removed: {verb} {done} of {}",
        ops::count(job.names.len())
    )
}

pub fn set_refusal(ui: &AppWindow, r: &RefusalView) {
    ui.set_refusal_title(r.title.as_str().into());
    ui.set_refusal_can_copy(r.can_copy);
    ui.set_refusal_body(r.body.as_str().into());
    ui.set_refusal_dismiss(r.dismiss.into());
    ui.set_refusal_notes(r.notes as i32);
    ui.set_refusal_lines_items(r.items as i32);
    ui.set_refusal_lines(ModelRc::new(Rc::new(VecModel::from(
        r.lines
            .iter()
            .map(|(path, note, head)| crate::RefusalLine {
                path: path.as_str().into(),
                note: note.as_str().into(),
                head: *head,
            })
            .collect::<Vec<_>>(),
    ))));
}

fn show_toast(
    ui: &AppWindow,
    st: &Shared,
    tone: &str,
    text: String,
    details: Vec<String>,
    pinned: bool,
    action: &str,
) {
    push_toast(
        ui,
        st,
        Toast {
            tone: tone.into(),
            text,
            details,
            pinned,
            action: action.into(),
            ..Toast::default()
        },
    );
    let secs = {
        let s = st.borrow();
        let empty = s
            .toasts
            .current()
            .is_none_or(|t| t.action.is_empty() && t.details.is_empty());
        if empty {
            4
        } else {
            8
        }
    };
    hide_toast_after(ui, st, secs);
}

/// Hide the toast showing now after `secs`, unless another replaced it,
/// its details were opened, or it is sticky. A parked sticky toast
/// comes back when this one closes.
fn hide_toast_after(ui: &AppWindow, st: &Shared, secs: u64) {
    let gen = st.borrow().toasts.gen();
    let w = ui.as_weak();
    let st = st.clone();
    slint::Timer::single_shot(Duration::from_secs(secs), move || {
        let Some(ui) = w.upgrade() else { return };
        let changed = {
            let mut s = st.borrow_mut();
            if s.toasts.expire_if(gen) {
                s.undo.clear();
                s.dev.toast = None;
                true
            } else {
                false
            }
        };
        if changed {
            bind_toasts(&ui, &st);
        }
    });
}

/// Push a toast onto the stack and bind it. A sticky toast currently
/// showing is parked underneath; a timed one is replaced.
fn push_toast(ui: &AppWindow, st: &Shared, toast: Toast) {
    {
        let mut s = st.borrow_mut();
        s.toasts.push(toast);
        s.dev.toast = None;
    }
    bind_toasts(ui, st);
}

/// Close the current toast and restore a parked sticky one, if any.
fn hide_front_toast(ui: &AppWindow, st: &Shared, clear_undo: bool) {
    {
        let mut s = st.borrow_mut();
        s.toasts.expire();
        s.dev.toast = None;
        if clear_undo {
            s.undo.clear();
        }
    }
    bind_toasts(ui, st);
}

/// For the render harness: the current toast's timer has fired.
pub fn expire_toast() {
    with_state(|ui, st| hide_front_toast(&ui, st, true));
}

/// For render scenes of a many-sticky stack: park these hidden-file
/// toasts (oldest first), then a timed toast on top, and optionally
/// expand the "+N more" line.
pub fn seed_parked_stickies(pins: &[&str], timed: &str, expanded: bool) {
    with_state(|ui, st| {
        {
            let mut s = st.borrow_mut();
            s.toasts = crate::toast::ToastStack::default();
            for pin in pins {
                s.toasts
                    .push(crate::toast::sticky(STRANDED_HEAD, pin, TOAST_DISMISS));
            }
            if !timed.is_empty() {
                s.toasts.push(crate::toast::timed(timed));
            }
            s.toasts.set_stack_expanded(expanded);
        }
        bind_toasts(&ui, st);
    });
}

/// For render scenes: replace the toast stack with these toasts (oldest
/// first, last one current) and optionally expand the list.
pub fn seed_toast_stack(toasts: Vec<crate::toast::Toast>, expanded: bool) {
    with_state(|ui, st| {
        {
            let mut s = st.borrow_mut();
            s.toasts = crate::toast::ToastStack::default();
            for toast in toasts {
                s.toasts.push(toast);
            }
            s.toasts.set_stack_expanded(expanded);
        }
        bind_toasts(&ui, st);
    });
}

/// Bind the current toast and any sticky toast parked under it.
fn bind_toasts(ui: &AppWindow, st: &Shared) {
    let s = st.borrow();
    match s.toasts.current() {
        Some(t) => {
            ui.set_toast_action2(t.action2.as_str().into());
            ui.set_toast_action2_danger(t.action2_danger);
            ui.set_toast_tone(t.tone.as_str().into());
            ui.set_toast_glyph(toast_glyph(&t.tone).into());
            ui.set_toast_text(t.text.as_str().into());
            set_toast_rows(ui, &detail_rows(&t.details, t.pinned, t.expanded));
            ui.set_toast_action(t.action.as_str().into());
            ui.set_toast_open(t.open);
            ui.set_toast_on(true);
        }
        None => {
            ui.set_toast_on(false);
            ui.set_toast_open(false);
            ui.set_toast_action("".into());
            ui.set_toast_action2("".into());
            ui.set_toast_action2_danger(false);
            set_toast_rows(ui, &detail_rows(&[], false, false));
        }
    }
    // Newest parked toast first, so it sits just under the current one;
    // the oldest of those shown is at the bottom.
    let height = window_height(ui);
    ui.set_parked_toasts(ModelRc::new(Rc::new(VecModel::from(
        s.toasts
            .visible_parked(height)
            .iter()
            .rev()
            .map(parked_card)
            .collect::<Vec<_>>(),
    ))));
    ui.set_parked_more(s.toasts.collapsed_count(height) as i32);
    ui.set_parked_footer(s.toasts.footer(height).into());
}

/// Logical window height, for how many sticky toasts are drawn in full.
fn window_height(ui: &AppWindow) -> i32 {
    ui.window()
        .size()
        .to_logical(ui.window().scale_factor())
        .height
        .round() as i32
}

/// Bind one parked sticky toast, as the window draws it.
pub fn parked_card(t: &Toast) -> crate::ParkedToast {
    let rows = detail_rows(&t.details, t.pinned, t.expanded);
    crate::ParkedToast {
        text: t.text.as_str().into(),
        tone: t.tone.as_str().into(),
        glyph: toast_glyph(&t.tone).into(),
        action: t.action.as_str().into(),
        pin: rows.pin.as_str().into(),
        has_details: rows.has_details(),
        open: t.open,
    }
}

/// Details shown before "+N more"; the pinned line doesn't count.
pub const DETAILS_SHOWN: usize = 7;

/// What the toast's Details list shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DetailRows {
    /// Stays at the top, outside the scrolling list.
    pub pin: String,
    pub rows: Vec<String>,
    /// Lines behind "+N more"; 0 once expanded or when all fit.
    pub more: usize,
    pub expanded: bool,
}

/// Collapsed, the list shows the pinned line, the first seven items and
/// "+N more"; expanded, every item, scrolling past 240px.
pub fn detail_rows(details: &[String], pinned: bool, expanded: bool) -> DetailRows {
    let (pin, items) = match details.split_first() {
        Some((first, rest)) if pinned => (first.clone(), rest),
        _ => (String::new(), details),
    };
    // "+1 more" would take the same room as the line itself.
    let cut = !expanded && items.len() > DETAILS_SHOWN + 1;
    let shown = if cut { DETAILS_SHOWN } else { items.len() };
    DetailRows {
        pin,
        rows: items[..shown].to_vec(),
        more: items.len() - shown,
        expanded: expanded && items.len() > DETAILS_SHOWN + 1,
    }
}

impl DetailRows {
    /// Whether anything sits under the headline, so the divider shows.
    pub fn has_details(&self) -> bool {
        !self.pin.is_empty() || !self.rows.is_empty() || self.more > 0
    }
}

pub fn set_toast_rows(ui: &AppWindow, d: &DetailRows) {
    ui.set_toast_has_details(d.has_details());
    ui.set_toast_pin(d.pin.as_str().into());
    ui.set_toast_more(d.more as i32);
    ui.set_toast_expanded(d.expanded);
    ui.set_toast_details(ModelRc::new(Rc::new(VecModel::from(
        d.rows
            .iter()
            .map(|r| SharedString::from(r.as_str()))
            .collect::<Vec<_>>(),
    ))));
}

/// argv for a file Robin does not show itself and has no saved or
/// desktop default for: PDFs to Zathura, archives to File Roller,
/// anything else to `xdg-open`.
fn open_argv(path: &Path) -> Vec<OsString> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let kind = match ext.as_str() {
        "pdf" => crate::delegate::Handoff::Pdf,
        "zip" | "tar" | "gz" | "zst" | "xz" | "bz2" | "7z" | "rar" | "tgz" => {
            crate::delegate::Handoff::Archive
        }
        _ => crate::delegate::Handoff::Default,
    };
    crate::delegate::argv(kind, path)
}

/// Select (or open) the file a launch or a forwarded request named, once
/// its folder has listed.
fn take_pending(s: &mut State) -> Option<Action> {
    if !s.ctl.loaded {
        return None;
    }
    let pending = s.pending.clone()?;
    let name = match &pending {
        Pending::Select(name) | Pending::Open(name) => name.clone(),
    };
    let present = s.ctl.listing.entries().iter().any(|e| e.name == name);
    s.pending = None;
    if !present {
        return None;
    }
    s.ctl.listing.select_only(name.clone());
    match pending {
        Pending::Select(_) => None,
        Pending::Open(_) => Some(s.ctl.open_item(&name)),
    }
}

fn raise_window(ui: &AppWindow) {
    let _ = ui.show();
    ui.window().set_minimized(false);
}

/// Follow the desktop's text-size knob and reduced-motion setting,
/// re-read every 2s.
fn poll_desktop(ui: &AppWindow, st: &Shared) {
    let now = std::time::Instant::now();
    if SCRIPTED.with(|s| s.get()) || now < st.borrow().desktop_poll {
        return;
    }
    let scale = crate::desktop::text_scale();
    let reduce = crate::desktop::reduce_motion();
    let mut s = st.borrow_mut();
    s.desktop_poll = now + Duration::from_secs(2);
    let changed = (s.text_scale - scale).abs() > f32::EPSILON || s.reduce_motion != reduce;
    s.text_scale = scale;
    s.reduce_motion = reduce;
    drop(s);
    if changed {
        ui.global::<Type>().set_scale(scale);
        ui.set_reduce_motion(reduce);
        redraw(ui, &st.borrow());
    }
}

/// Requests a second launch forwarded to this window.
fn poll_instance(ui: &AppWindow, st: &Shared) {
    loop {
        let request = {
            let s = st.borrow();
            let Some(lock) = s.lock.as_ref() else {
                return;
            };
            match lock.poll() {
                Ok(Some(request)) => request,
                _ => return,
            }
        };
        handle_request(ui, st, request);
    }
}

fn handle_request(ui: &AppWindow, st: &Shared, request: crate::instance::Request) {
    raise_window(ui);
    match request {
        crate::instance::Request::Raise => {}
        crate::instance::Request::Open(path) => follow_path(ui, st, &path, false),
        crate::instance::Request::Select(path) => follow_path(ui, st, &path, true),
    }
}

fn follow_path(ui: &AppWindow, st: &Shared, path: &Path, select: bool) {
    let (dir, pending) = start_at(Some(path), select);
    let same = st.borrow().ctl.dir == dir;
    {
        let mut s = st.borrow_mut();
        s.pending = pending;
        s.about = false;
    }
    if same {
        if st.borrow().ctl.loaded {
            let action = take_pending(&mut st.borrow_mut());
            match action {
                Some(action) => apply(ui, st, action),
                None => redraw(ui, &st.borrow()),
            }
        }
        return;
    }
    apply(ui, st, Action::Navigate(dir));
}

pub fn start_dir(arg: Option<&Path>) -> PathBuf {
    start_at(arg, false).0
}

/// Folder to open, and a file to select or open once it has listed.
/// `robin photo.jpg` (a MIME launch) opens the parent and the viewer.
pub fn start_at(arg: Option<&Path>, select: bool) -> (PathBuf, Option<Pending>) {
    let home = || {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/".into())
    };
    let Some(path) = arg else {
        return (home(), None);
    };
    if path.is_file() {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let name = path.file_name().unwrap_or(path.as_os_str()).to_os_string();
        let pending = if select {
            Pending::Select(name)
        } else {
            Pending::Open(name)
        };
        return (dir, Some(pending));
    }
    (path.to_path_buf(), None)
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_automount_crumb_starts_at_the_device_before_the_side_job() {
        let dir = Path::new("/run/media/sky/CARD/DCIM");
        let labels = |side: &[crate::sidebar::SideEntry]| -> Vec<String> {
            super::crumbs_for(dir, Some(Path::new("/home/sky")), side, Some("sky"))
                .into_iter()
                .map(|c| c.label)
                .collect()
        };
        assert_eq!(labels(&[]), ["CARD", "DCIM"], "first frame, no devices yet");
        let named = crate::sidebar::SideEntry {
            glyph: "",
            name: "Camera card".into(),
            path: "/run/media/sky/CARD".into(),
            count: String::new(),
            usage: None,
            removable: true,
            mounted: true,
            read_only: false,
            drive: None,
            fs_type: String::new(),
            kind: crate::devices::Kind::Drive,
            waiting: false,
        };
        assert_eq!(
            labels(&[named]),
            ["Camera card", "DCIM"],
            "the side job's label wins"
        );
    }

    #[test]
    fn a_crumb_name_is_built_from_its_parts() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(super::crumb_name(&v(&["/", "srv", "x"])), "/srv/x");
        assert_eq!(super::crumb_name(&v(&["~", "Documents"])), "~/Documents");
        assert_eq!(super::crumb_name(&v(&["CARD", "a//b"])), "CARD/a//b");
        assert_eq!(super::crumb_name(&v(&["/"])), "/");
    }

    use super::*;
    use std::fs;

    /// A v3 `skyguy-visual` document with a red dark palette, as
    /// `r2-d2-theme-state activate` writes it.
    fn red_theme_json() -> String {
        r##"{"colors":{"dark":{"accent":"#FF2A4A","bg":"#16080C","surface":"#261018",
        "text":"#FFE8EC","muted":"#E09AA6","line":"#8A3040","on_accent":"#2A0008",
        "danger":"#FF2A4A","on_danger":"#2A0008","warning":"#FFB000","on_warning":"#2A2100",
        "deep":"#C01030","spark":"#00E5FF","on_spark":"#042028"},"light":{}},
        "contract":"skyguy-visual","version":3,"source":"#FF2A4A"}"##
            .chars()
            .filter(|c| *c != '\n')
            .collect()
    }

    #[test]
    fn a_changed_theme_document_is_picked_up_once() {
        let root = std::env::temp_dir().join(format!("robin-theme-doc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("theme.json");
        fs::write(&path, red_theme_json()).unwrap();

        let cyan = crate::theme::Theme::cyan();
        let next = theme_update(&cyan, &path).expect("the red document differs from cyan");
        assert_eq!(next.accent, crate::theme::Rgba::rgb(0xff, 0x2a, 0x4a));
        assert_eq!(next.bg, crate::theme::Rgba::rgb(0x16, 0x08, 0x0c));
        assert_eq!(
            theme_update(&next, &path),
            None,
            "an unchanged document does not restart the crossfade"
        );

        fs::write(&path, r#"{"contract":"other"}"#).unwrap();
        assert_eq!(
            theme_update(&next, &path),
            None,
            "a foreign document is ignored"
        );

        fs::remove_file(&path).unwrap();
        assert_eq!(
            theme_update(&next, &path),
            None,
            "a missing document is ignored"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_cyan_document_is_not_a_reload_of_cyan() {
        let root = std::env::temp_dir().join(format!("robin-theme-same-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("theme.json");
        fs::write(
            &path,
            r##"{"colors":{"dark":{"accent":"#00E5FF","bg":"#061216","surface":"#0E1E26",
            "text":"#E7FBFF","muted":"#7EC8D4","line":"#1E6A78","on_accent":"#042028",
            "danger":"#FF2A4A","on_danger":"#FFF5F6","warning":"#FFB000","on_warning":"#1A1200",
            "deep":"#031014","spark":"#7AF7FF"},"light":{}},
            "contract":"skyguy-visual","version":3,"source":"#00E5FF"}"##
                .chars()
                .filter(|c| *c != '\n')
                .collect::<String>(),
        )
        .unwrap();
        assert_eq!(
            theme_update(&crate::theme::Theme::cyan(), &path),
            None,
            "the document spells the reference cyan theme; nothing to apply"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    /// The startup chain: the desktop's document, through
    /// `Launch::system`, to the theme a window would open in. `build`
    /// itself isn't driven here: winit allows one event loop per process,
    /// and `tests/real_render.rs` already exercises the window through the
    /// real binary. `XDG_STATE_HOME` is process-global, so this test owns
    /// it briefly.
    #[test]
    fn the_window_opens_in_the_desktops_theme() {
        let root = std::env::temp_dir().join(format!("robin-theme-live-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("Pictures");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(root.join("r2-d2")).unwrap();
        fs::write(root.join("r2-d2/theme.json"), red_theme_json()).unwrap();
        let had = std::env::var_os("XDG_STATE_HOME");
        std::env::set_var("XDG_STATE_HOME", &root);
        let launch = Launch::system(dir);
        match had {
            Some(value) => std::env::set_var("XDG_STATE_HOME", value),
            None => std::env::remove_var("XDG_STATE_HOME"),
        }
        assert_eq!(launch.theme.bg, crate::theme::Rgba::rgb(0x16, 0x08, 0x0c));
        assert_eq!(
            launch.theme.accent,
            crate::theme::Rgba::rgb(0xff, 0x2a, 0x4a)
        );
        fs::remove_dir_all(&root).unwrap();
    }

    fn setup(label: &str) -> Controller {
        let root = std::env::temp_dir().join(format!("robin-app-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("Pictures");
        fs::create_dir_all(dir.join("raw-exports")).unwrap();
        fs::write(dir.join("a.jpg"), b"a").unwrap();
        fs::write(dir.join("b.jpg"), b"b").unwrap();
        let env = Env {
            home: Some(root.clone()),
            home_trash: root.join("trash"),
            config_home: None,
            cache_home: None,
            apps: Default::default(),
        };
        let mut c = Controller::new(dir, env);
        c.reload().unwrap();
        c
    }

    /// Navigate to `dir` and land the read.
    fn go(c: &mut Controller, dir: PathBuf) -> Landed {
        let ticket = c.begin_navigate(dir);
        c.land(ticket.perform())
    }

    /// Step back or forward and land the read.
    fn travel(c: &mut Controller, step: Step) -> Landed {
        let ticket = c
            .begin_travel(step, std::time::Instant::now())
            .expect("somewhere to go");
        c.land(ticket.perform())
    }

    #[test]
    fn back_and_forward_walk_the_folder_history() {
        let mut c = setup("hist-walk");
        let pics = c.dir.clone();
        let raw = pics.join("raw-exports");
        assert!(
            !c.can_back() && !c.can_forward(),
            "a fresh window has no history"
        );
        assert!(c
            .begin_travel(Step::Back, std::time::Instant::now())
            .is_none());

        assert!(matches!(
            go(&mut c, raw.clone()),
            Landed::Shown { moved: true }
        ));
        assert!(c.can_back() && !c.can_forward());

        assert!(matches!(
            travel(&mut c, Step::Back),
            Landed::Shown { moved: true }
        ));
        assert_eq!(c.dir, pics);
        assert!(!c.can_back() && c.can_forward());

        assert!(matches!(
            travel(&mut c, Step::Forward),
            Landed::Shown { moved: true }
        ));
        assert_eq!(c.dir, raw);
        assert!(c.can_back() && !c.can_forward());
    }

    #[test]
    fn a_new_navigation_after_back_clears_forward() {
        let mut c = setup("hist-branch");
        let pics = c.dir.clone();
        fs::create_dir(pics.join("other")).unwrap();
        go(&mut c, pics.join("raw-exports"));
        travel(&mut c, Step::Back);
        assert!(c.can_forward());
        go(&mut c, pics.join("other"));
        assert!(!c.can_forward(), "forward is gone once the path branches");
        travel(&mut c, Step::Back);
        assert_eq!(c.dir, pics);
        assert!(!c.can_back());
    }

    #[test]
    fn up_and_backspace_go_to_the_parent_and_count_as_navigation() {
        let mut c = setup("hist-up");
        let pics = c.dir.clone();
        let raw = pics.join("raw-exports");
        go(&mut c, raw.clone());
        assert_eq!(c.go_up(), Action::Navigate(pics.clone()));
        // Backspace stays "parent", not history-back.
        travel(&mut c, Step::Back);
        go(&mut c, raw.clone());
        assert_eq!(
            c.key(keys::BACKSPACE, false, false),
            Action::Navigate(pics.clone())
        );
        let Action::Navigate(up) = c.go_up() else {
            panic!("no parent")
        };
        go(&mut c, up);
        assert_eq!(c.dir, pics);
        // Back from the parent returns to the child it came up from.
        travel(&mut c, Step::Back);
        assert_eq!(c.dir, raw);

        assert!(c.can_up(), "up is lit below /");
        let mut root = Controller::new(PathBuf::from("/"), c.env.clone());
        assert!(!root.can_up(), "up dims at /");
        assert_eq!(root.go_up(), Action::None, "nothing above /");
        assert_eq!(
            root.key(keys::BACKSPACE, false, false),
            Action::None,
            "Backspace at / does nothing either"
        );
    }

    #[test]
    fn stepping_back_into_a_vanished_folder_drops_only_that_entry() {
        let mut c = setup("hist-gone");
        let pics = c.dir.clone();
        let raw = pics.join("raw-exports");
        let deep = raw.join("deep");
        fs::create_dir(&deep).unwrap();
        go(&mut c, raw.clone());
        go(&mut c, deep.clone());
        go(&mut c, pics.clone());
        // back: [Pictures, raw-exports, deep]
        fs::remove_dir(&deep).unwrap();
        assert!(matches!(travel(&mut c, Step::Back), Landed::Failed(_)));
        assert_eq!(c.dir, pics, "a failed step stays put");
        assert!(!c.can_forward(), "nothing was stepped out of");
        assert!(matches!(
            travel(&mut c, Step::Back),
            Landed::Shown { moved: true }
        ));
        assert_eq!(c.dir, raw, "the entry before the vanished one is kept");
    }

    #[test]
    fn walking_up_from_a_vanished_folder_records_no_history() {
        let mut c = setup("hist-walkup");
        let pics = c.dir.clone();
        let raw = pics.join("raw-exports");
        go(&mut c, raw.clone());
        fs::remove_dir(&raw).unwrap();
        let ticket = c.begin_refresh().expect("idle");
        assert!(matches!(
            c.land(ticket.perform()),
            Landed::Shown { moved: true }
        ));
        assert_eq!(c.dir, pics);
        // The only entry was Pictures, now open: back has nowhere to go,
        // and the vanished folder is not offered as forward.
        assert!(!c.can_back() && !c.can_forward());
    }

    #[test]
    fn reopening_the_open_folder_or_searching_adds_no_history() {
        let mut c = setup("hist-same");
        let pics = c.dir.clone();
        go(&mut c, pics.clone());
        assert!(!c.can_back(), "the open folder is not a new place");
        c.open_search();
        c.listing.set_query("a");
        assert!(
            !c.can_back(),
            "a search filters the folder; it isn't a place"
        );
        go(&mut c, pics.join("raw-exports"));
        assert!(!c.searching, "a new folder starts unfiltered");
        travel(&mut c, Step::Back);
        assert_eq!(c.dir, pics);
        assert!(!c.searching && c.listing.query().is_empty());
    }

    #[test]
    fn a_superseded_step_leaves_the_history_alone() {
        let mut c = setup("hist-super");
        let pics = c.dir.clone();
        let raw = pics.join("raw-exports");
        fs::create_dir(raw.join("deep")).unwrap();
        go(&mut c, raw.clone());
        let step = c
            .begin_travel(Step::Back, std::time::Instant::now())
            .unwrap();
        let next = c.begin_navigate(raw.join("deep"));
        assert!(matches!(c.land(step.perform()), Landed::Stale));
        assert!(matches!(
            c.land(next.perform()),
            Landed::Shown { moved: true }
        ));
        assert!(!c.can_forward());
        travel(&mut c, Step::Back);
        assert_eq!(c.dir, raw);
        travel(&mut c, Step::Back);
        assert_eq!(c.dir, pics);
    }

    #[test]
    fn grid_columns_fit_the_width_within_one_to_six() {
        assert_eq!(fit_columns(100.0, 152.0), 1);
        assert_eq!(fit_columns(32.0 + 152.0 * 3.0 + 16.0, 152.0), 3);
        assert_eq!(fit_columns(5000.0, 96.0), MAX_COLUMNS);
    }

    #[test]
    fn tile_size_steps_stop_at_either_end_and_follow_density() {
        let mut c = setup("tiles");
        assert_eq!(c.tile(), 152.0);
        assert_eq!(c.step_tile(1), Action::Redraw);
        assert_eq!(c.step_tile(1), Action::None);
        assert_eq!(c.tile(), 208.0);
        c.compact = true;
        assert_eq!(c.tile(), 176.0);
        c.step_tile(-5);
        assert_eq!(c.tile(), 96.0);
    }

    #[test]
    fn grid_lines_chunk_by_the_fitted_columns() {
        let mut c = setup("lines");
        assert_eq!(c.set_grid(true), Action::Redraw);
        assert_eq!(c.set_grid(true), Action::None);
        assert!(c.fit(32.0 + 152.0 * 2.0 + 8.0));
        let lines = c.grid_lines(&c.rows());
        assert_eq!(lines.len(), 2);
        assert_eq!((lines[0].n, lines[0].first), (2, 0));
        assert_eq!((lines[1].n, lines[1].first), (1, 2));
        assert!(!c.fit(32.0 + 152.0 * 2.0 + 8.0), "same width, no rebuild");
    }

    #[test]
    fn shift_down_in_the_grid_selects_the_whole_range() {
        let mut c = setup("shift-range");
        for n in ["c.jpg", "d.jpg", "e.jpg"] {
            fs::write(c.dir.join(n), b"x").unwrap();
        }
        c.reload().unwrap();
        c.set_grid(true);
        c.columns.set(3);
        c.key(keys::HOME, false, false);
        c.key(keys::RIGHT, false, false);
        c.key(keys::DOWN, false, true);
        // raw-exports a b / c d e: a..d is a, b, c, d.
        let picked: Vec<_> = c.names();
        assert_eq!(
            picked,
            ["a.jpg", "b.jpg", "c.jpg", "d.jpg"].map(OsString::from)
        );
        c.key(keys::UP, false, true);
        assert_eq!(c.names(), vec![OsString::from("a.jpg")]);
    }

    #[test]
    fn dragging_a_tile_onto_a_folder_targets_it() {
        let mut c = setup("tile-drag");
        c.set_grid(true);
        c.columns.set(3);
        let none = Mods {
            ctrl: false,
            shift: false,
        };
        c.pointer(1, 0, 0, false, none);
        // One tile to the left of a.jpg is raw-exports.
        assert_eq!(c.pointer(1, 1, -1, true, none), Action::Redraw);
        assert_eq!(c.drag.as_ref().and_then(|d| d.target), Some(0));
    }

    #[test]
    fn grid_arrows_move_by_the_column_count() {
        let mut c = setup("grid-arrows");
        for n in ["c.jpg", "d.jpg", "e.jpg"] {
            fs::write(c.dir.join(n), b"x").unwrap();
        }
        c.reload().unwrap();
        c.set_grid(true);
        c.columns.set(3);
        c.key(keys::HOME, false, false);
        c.key(keys::DOWN, false, false);
        assert_eq!(c.listing.cursor(), Some(&OsString::from("c.jpg")));
        c.key(keys::RIGHT, false, false);
        assert_eq!(c.listing.cursor(), Some(&OsString::from("d.jpg")));
        c.key(keys::UP, false, false);
        assert_eq!(c.listing.cursor(), Some(&OsString::from("a.jpg")));
        // The list moves one row at a time and ignores left/right.
        c.set_grid(false);
        c.key(keys::DOWN, false, false);
        assert_eq!(c.listing.cursor(), Some(&OsString::from("b.jpg")));
        assert_eq!(c.key(keys::RIGHT, false, false), Action::None);
    }

    #[test]
    fn ctrl_1_ctrl_2_and_ctrl_plus_minus_drive_the_view() {
        let mut c = setup("ctrl-keys");
        c.key("2", true, false);
        assert!(c.grid);
        let start = c.tile_step;
        assert_eq!(c.key("=", true, false), Action::Redraw);
        assert_eq!(c.tile_step, (start + 1).min(2));
        c.key("-", true, false);
        c.key("-", true, false);
        assert_eq!(c.tile_step, start.saturating_sub(1));
        c.key("1", true, false);
        assert!(!c.grid);
    }

    #[test]
    fn a_resize_refits_the_columns() {
        let c = setup("refit");
        let tile = c.tile();
        assert!(c.fit(tile * 3.0 + 60.0));
        let wide = c.columns.get();
        assert!(!c.fit(tile * 3.0 + 60.0), "same width keeps the lines");
        assert!(c.fit(tile * 6.0 + 120.0));
        assert!(c.columns.get() > wide);
        assert!(c.fit(tile + 40.0));
        assert_eq!(c.columns.get(), 1);
    }

    #[test]
    fn narrow_free_space_drops_the_drive_size() {
        assert_eq!(short_free("812 GB free of 1.8 TB"), "812 GB free");
        assert_eq!(short_free(""), "");
    }

    #[test]
    fn narrow_lists_give_names_the_type_columns_width() {
        // Just under the cut Type is gone and Name gets its 136px.
        let (above, below) = (columns(668.0), columns(667.0));
        assert!(!above.1 && below.1);
        assert!(below.0 > above.0);
    }

    #[test]
    fn type_hides_before_name_drops_below_220px() {
        for w in 300..1400 {
            let (name, no_type) = columns(w as f32);
            if !no_type {
                assert!(name >= NAME_MIN_W, "{w}px keeps Type with a {name}px Name");
                assert!(w as f32 >= TYPE_MIN_LIST);
            }
        }
        // Sweeping narrower, Type goes once and never comes back.
        let mut gone = false;
        for w in (200..1600).rev() {
            let no_type = columns(w as f32).1;
            assert!(!gone || no_type, "Type came back at {w}px");
            gone = no_type;
        }
        // 913px window with the full sidebar: Type shows.
        assert!(!columns(913.0 - 232.0).1);
        assert!(columns(500.0).1);
    }

    #[test]
    fn a_search_narrows_what_operations_act_on() {
        let mut c = setup("search-ops");
        c.listing.move_cursor(Nav::Home, false, 1);
        c.listing.move_cursor(Nav::Down, true, 1);
        c.listing.move_cursor(Nav::Down, true, 1);
        assert_eq!(c.names().len(), 3);
        c.listing.set_query("a.jpg");
        assert_eq!(c.names(), vec![OsString::from("a.jpg")]);
        assert_eq!(c.listing.selection().len(), 1);
    }

    #[test]
    fn hiding_dotfiles_drops_them_from_the_selection() {
        let mut c = setup("hidden");
        fs::write(c.dir.join(".secret"), b"s").unwrap();
        c.reload().unwrap();
        c.toggle_hidden();
        select(&mut c, ".secret");
        c.toggle_hidden();
        assert!(c.rows().iter().all(|r| r.name != ".secret"));
        assert!(c.listing.selection().is_empty());
    }

    fn typed(c: &mut Controller, text: &str) {
        for ch in text.chars() {
            c.key(&ch.to_string(), false, false);
        }
    }

    #[test]
    fn slash_opens_search_and_typing_filters() {
        let mut c = setup("search-type");
        assert_eq!(c.key("/", false, false), Action::Redraw);
        assert!(c.searching);
        typed(&mut c, "b.j");
        assert_eq!(c.listing.query(), "b.j");
        let names: Vec<String> = c.rows().iter().map(|r| r.name.to_string()).collect();
        assert_eq!(names, ["b.jpg"]);
        // Arrows still move through the matches.
        c.key(keys::DOWN, false, false);
        assert_eq!(c.listing.cursor(), Some(&OsString::from("b.jpg")));
    }

    #[test]
    fn backspace_pops_then_closes_and_escape_clears() {
        let mut c = setup("search-keys");
        c.key("f", true, false);
        assert!(c.searching);
        typed(&mut c, "ab");
        c.key(keys::BACKSPACE, false, false);
        assert_eq!(c.listing.query(), "a");
        c.key(keys::BACKSPACE, false, false);
        assert_eq!(c.listing.query(), "");
        assert!(c.searching, "an empty field stays open");
        c.key(keys::BACKSPACE, false, false);
        assert!(!c.searching);
        c.key("/", false, false);
        typed(&mut c, "zz");
        c.key(keys::ESCAPE, false, false);
        assert!(!c.searching);
        assert_eq!(c.listing.query(), "");
        assert_eq!(c.rows().len(), 3);
    }

    #[test]
    fn typing_drops_selected_names_the_search_hides() {
        let mut c = setup("search-drop");
        select(&mut c, "a.jpg");
        c.key("/", false, false);
        typed(&mut c, "b.jpg");
        assert!(c.listing.selection().is_empty());
        assert!(c.names().is_empty());
    }

    #[test]
    fn the_status_bar_counts_matches_of_searchable_items() {
        let mut c = setup("search-status");
        c.key("/", false, false);
        typed(&mut c, "b.j");
        let total = c.listing.searchable_count();
        assert_eq!(c.status_left(), format!("1 of {}", ops::count(total)));
        c.listing.set_show_hidden(true);
        assert_eq!(
            c.listing.searchable_count(),
            total + c.listing.hidden_count()
        );
    }

    #[test]
    fn the_clear_button_keeps_the_field_open() {
        let mut c = setup("search-clear");
        c.open_search();
        typed(&mut c, "dune");
        c.clear_search();
        assert!(c.searching);
        assert_eq!(c.listing.query(), "");
        assert_eq!(c.dir_name(), "Pictures");
    }

    #[test]
    fn navigating_clears_the_search() {
        let mut c = setup("search-nav");
        c.key("/", false, false);
        typed(&mut c, "raw");
        let ticket = c.begin_navigate(c.dir.join("raw-exports"));
        c.land(ticket.perform());
        assert!(!c.searching);
        assert_eq!(c.listing.query(), "");
    }

    #[test]
    fn a_search_with_no_matches_says_where_it_looked() {
        let mut c = setup("search-nomatch");
        fs::write(c.dir.join(".secret.jpg"), b"s").unwrap();
        c.reload().unwrap();
        assert_eq!(c.no_match_text(), None);
        c.key("/", false, false);
        typed(&mut c, "zz");
        assert!(c.rows().is_empty());
        let (title, note) = c.no_match_text().unwrap();
        assert_eq!(title, "Nothing matches \"zz\"");
        assert!(note.contains("~/Pictures"), "{note}");
        assert!(note.ends_with(" (hidden files excluded)"), "{note}");
        c.toggle_hidden();
        assert!(!c.no_match_text().unwrap().1.contains("hidden"));
    }

    #[test]
    fn search_reaches_hidden_files_only_when_they_show() {
        let mut c = setup("search-hidden");
        fs::write(c.dir.join(".b-notes"), b"s").unwrap();
        c.reload().unwrap();
        c.key("/", false, false);
        typed(&mut c, "b");
        let names = |c: &Controller| -> Vec<String> {
            c.rows().iter().map(|r| r.name.to_string()).collect()
        };
        assert_eq!(names(&c), ["b.jpg"]);
        c.toggle_hidden();
        assert_eq!(names(&c), [".b-notes", "b.jpg"]);
        assert_eq!(c.listing.query(), "b", "showing hidden keeps the query");
    }

    #[test]
    fn search_filters_the_grid_too() {
        let mut c = setup("search-grid");
        c.grid = true;
        c.columns.set(4);
        c.key("/", false, false);
        typed(&mut c, "a.j");
        let rows = c.rows();
        let lines = c.grid_lines(&rows);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].n, 1);
        assert_eq!(rows[0].name, "a.jpg");
    }

    #[test]
    fn slash_and_ime_text_while_searching() {
        let mut c = setup("search-ime");
        c.key("/", false, false);
        // "/" can't be in a name; a second one is swallowed, not typed.
        assert_eq!(c.key("/", false, false), Action::None);
        assert_eq!(c.listing.query(), "");
        // An IME or dead key commits several characters in one event.
        assert_eq!(c.key("写真", false, false), Action::Redraw);
        assert_eq!(c.key("e\u{301}", false, false), Action::Redraw);
        assert_eq!(c.listing.query(), "写真e\u{301}");
        // Backspace takes back the accented letter whole.
        c.key(keys::BACKSPACE, false, false);
        assert_eq!(c.listing.query(), "写真");
    }

    #[test]
    fn only_printable_keys_count_as_typing() {
        let c = setup("search-where");
        assert_eq!(c.short_dir(), "~/Pictures");
        assert!(!is_typed(keys::UP));
        assert!(!is_typed(keys::ESCAPE));
        assert!(is_typed("k"));
    }

    #[test]
    fn shown_hidden_files_stay_shown_after_navigating() {
        let mut c = setup("hidden-nav");
        c.toggle_hidden();
        let sub = c.dir.join("raw-exports");
        fs::write(sub.join(".x"), b"x").unwrap();
        let ticket = c.begin_navigate(sub);
        c.land(ticket.perform());
        assert!(c.listing.show_hidden());
        assert!(c.rows().iter().any(|r| r.name == ".x"));
    }

    #[test]
    fn long_names_lose_their_middle_not_their_ending() {
        assert_eq!(
            elide_middle("dune-sunset-0412.jpg", 17),
            "dune-sun…0412.jpg"
        );
        assert_eq!(elide_middle("short.jpg", 17), "short.jpg");
    }

    #[test]
    fn eliding_keeps_graphemes_whole_and_counts_wide_glyphs_twice() {
        use unicode_width::UnicodeWidthStr;
        // e + combining acute is one grapheme; it is never split.
        let name = "e\u{301}".repeat(20) + ".txt";
        let cut = elide_middle(&name, 11);
        assert!(!cut.contains("…\u{301}"));
        assert!(cut.width() <= 11);
        // Ten CJK glyphs are 20 cells wide.
        let cjk = "写真写真写真写真写真.jpg";
        let cut = elide_middle(cjk, 12);
        assert!(cut.width() <= 12, "{cut}");
        assert!(cut.ends_with(".jpg"));
        assert_eq!(elide_middle("写真.jpg", 12), "写真.jpg");
        assert!(name_chars(567.0) > name_chars(500.0));
    }

    #[test]
    fn tile_drags_stay_on_their_line_sideways() {
        // Column 1 of 4: dx may reach columns 0..=3, no further.
        assert_eq!(tile_offset(1, 9, 0, 4), 2);
        assert_eq!(tile_offset(1, -9, 0, 4), -1);
        assert_eq!(tile_offset(1, 1, 2, 4), 9);
        assert_eq!(tile_offset(0, 3, 0, 1), 0);
    }

    #[test]
    fn list_resizes_rebuild_only_when_the_name_budget_moves() {
        let c = setup("refit");
        assert!(c.refit_list(800.0));
        assert!(!c.refit_list(800.0));
        let same = (800..900)
            .find(|w| name_chars(*w as f32) != name_chars(800.0))
            .unwrap();
        assert!(!c.refit_list(same as f32 - 1.0));
        assert!(c.refit_list(same as f32));
    }

    #[test]
    fn modifier_clicks_act_on_press() {
        let mut c = setup("mod-press");
        let at = |c: &Controller, n: &str| c.rows().iter().position(|r| r.name == n).unwrap();
        let (a, b) = (at(&c, "a.jpg"), at(&c, "b.jpg"));
        c.pointer(a, 0, 0, false, Mods::default());
        c.pointer(a, 2, 0, false, Mods::default());
        let ctrl = Mods {
            ctrl: true,
            shift: false,
        };
        c.pointer(b, 0, 0, false, ctrl);
        assert_eq!(
            c.listing.selection().len(),
            2,
            "ctrl press adds before release"
        );
        c.pointer(b, 2, 0, false, ctrl);
        assert_eq!(c.listing.selection().len(), 2, "release keeps it");
        c.pointer(b, 0, 0, false, ctrl);
        assert_eq!(c.listing.selection().len(), 2, "off waits for release");
        c.pointer(b, 2, 0, false, ctrl);
        assert_eq!(c.listing.selection().len(), 1, "ctrl release toggles off");
        let first = at(&c, "raw-exports");
        let shift = Mods {
            ctrl: false,
            shift: true,
        };
        c.pointer(first, 0, 0, false, shift);
        assert_eq!(
            c.listing.selection().len(),
            3,
            "shift press selects the range"
        );
    }

    #[test]
    fn ctrl_plus_does_nothing_in_the_list() {
        let mut c = setup("tile-list");
        assert_eq!(c.key("=", true, false), Action::None);
        c.set_grid(true);
        assert_eq!(c.key("=", true, false), Action::Redraw);
    }

    #[test]
    fn remembered_settings_restore_the_whole_view() {
        let mut c = setup("prefs-restore");
        let p = crate::prefs::ViewPrefs {
            grid: true,
            tile_step: 2,
            show_hidden: true,
            trash_asked: true,
            skip_trash_confirm: true,
        };
        c.apply_prefs(p);
        assert_eq!(c.prefs(), p);
        c.set_grid(false);
        assert!(!c.prefs().grid);
    }

    #[test]
    fn remembered_settings_never_make_the_app_compact() {
        let mut c = setup("prefs-comfortable");
        let old = "view = list\ntile = medium\ndensity = compact\n";
        c.apply_prefs(crate::prefs::ViewPrefs::parse(old));
        assert!(!c.compact, "a density line from an older build is ignored");
        assert_eq!(c.tile(), 152.0, "comfortable medium tiles");
    }

    fn select(c: &mut Controller, name: &str) {
        c.listing.select_only(name.into());
    }

    #[test]
    fn ctrl_x_dims_rows_and_ctrl_v_moves_once() {
        let mut c = setup("cut");
        select(&mut c, "a.jpg");
        assert_eq!(c.key("x", true, false), Action::Redraw);
        let rows = c.rows();
        assert!(rows.iter().find(|r| r.name == "a.jpg").unwrap().cut);
        assert!(!rows.iter().find(|r| r.name == "b.jpg").unwrap().cut);
        c.dir = c.dir.join("raw-exports");
        let Action::Run(job) = c.key("\u{16}", true, false) else {
            panic!("paste should run a job")
        };
        assert_eq!(job.kind, JobKind::Move);
        assert!(c.clip.clip().is_some(), "paste start keeps the cut");
        c.finish(
            &job,
            &Outcome {
                done: 1,
                ..Outcome::default()
            },
        );
        assert!(c.clip.clip().is_none(), "a successful move uses the cut up");
        assert_eq!(c.key("v", true, false), Action::None);
    }

    #[test]
    fn a_cut_survives_refused_failed_and_same_folder_pastes() {
        let mut c = setup("cut-kept");
        select(&mut c, "a.jpg");
        c.key("x", true, false);
        // Same folder: nothing runs, the cut stays.
        assert_eq!(c.key("v", true, false), Action::None);
        assert!(c.clip.clip().is_some());
        c.dir = c.dir.join("raw-exports");
        let Action::Run(job) = c.key("v", true, false) else {
            panic!("paste should run a job")
        };
        let failed = Outcome {
            failed: vec!["a.jpg: disk full".into()],
            ..Outcome::default()
        };
        c.finish(&job, &failed);
        assert!(c.clip.clip().is_some(), "a failed move keeps the cut");
        let refused = Outcome {
            refused: vec![("a.jpg".into(), Vec::new())],
            ..Outcome::default()
        };
        c.finish(&job, &refused);
        assert!(c.clip.clip().is_some(), "a refused move keeps the cut");
        let cancelled = Outcome {
            cancelled: true,
            ..Outcome::default()
        };
        c.finish(&job, &cancelled);
        assert!(c.clip.clip().is_some(), "a cancelled move keeps the cut");
    }

    #[test]
    fn ctrl_c_pastes_again_and_esc_clears_a_cut() {
        let mut c = setup("copy");
        select(&mut c, "b.jpg");
        c.key("c", true, false);
        c.dir = c.dir.join("raw-exports");
        assert!(matches!(
            c.key("v", true, false),
            Action::Run(Job {
                kind: JobKind::Copy,
                ..
            })
        ));
        assert!(matches!(c.key("v", true, false), Action::Run(_)));
        c.key("x", true, false);
        c.key(keys::ESCAPE, false, false);
        assert!(c.clip.clip().is_none());
    }

    #[test]
    fn drag_onto_a_folder_follows_modifiers() {
        let mut c = setup("dnd");
        // Rows: raw-exports, a.jpg, b.jpg (folders first).
        let none = Mods::default();
        c.pointer(1, 0, 0, false, none);
        assert_eq!(
            c.pointer(1, 1, 0, false, none),
            Action::None,
            "below threshold"
        );
        c.pointer(1, 1, -1, true, none);
        assert!(c.rows()[0].drop);
        assert_eq!(c.drag_label().unwrap().0, "Move 1 item to raw-exports");
        let ctrl = Mods {
            ctrl: true,
            shift: false,
        };
        c.pointer(1, 1, -1, true, ctrl);
        assert_eq!(c.drag_label().unwrap().0, "Copy 1 item to raw-exports");
        let Action::Run(job) = c.pointer(1, 2, -1, true, ctrl) else {
            panic!("drop should run")
        };
        assert_eq!(job.kind, JobKind::Copy);
        assert!(job.dest.ends_with("raw-exports"));
        assert!(c.drag.is_none());
    }

    #[test]
    fn ctrl_on_a_selected_item_unselects_on_release_unless_it_dragged() {
        let ctrl = Mods {
            ctrl: true,
            shift: false,
        };
        let mut c = setup("ctrl-untoggle");
        let sel = |c: &Controller| c.listing.selection().iter().cloned().collect::<Vec<_>>();
        c.pointer(1, 0, 0, false, ctrl);
        c.pointer(1, 2, 0, false, ctrl);
        c.pointer(2, 0, 0, false, ctrl);
        c.pointer(2, 2, 0, false, ctrl);
        assert_eq!(sel(&c), [OsString::from("a.jpg"), "b.jpg".into()]);
        // Ctrl-drag the selected a.jpg onto raw-exports: both go, and a.jpg
        // stays selected.
        c.pointer(1, 0, 0, false, ctrl);
        assert_eq!(sel(&c).len(), 2, "not dropped on press");
        c.pointer(1, 1, -1, true, ctrl);
        let Action::Run(job) = c.pointer(1, 2, -1, true, ctrl) else {
            panic!("the drag runs")
        };
        assert_eq!(job.kind, JobKind::Copy);
        assert_eq!(job.names.len(), 2, "the Ctrl-pressed item went too");
        assert_eq!(sel(&c).len(), 2);
        // A plain Ctrl-click on it still unselects, on release.
        c.pointer(1, 0, 0, false, ctrl);
        assert_eq!(sel(&c).len(), 2);
        c.pointer(1, 2, 0, false, ctrl);
        assert_eq!(sel(&c), [OsString::from("b.jpg")]);
    }

    #[test]
    fn dropping_on_a_file_does_nothing() {
        let mut c = setup("dnd-file");
        c.pointer(1, 0, 0, false, Mods::default());
        c.pointer(1, 1, 1, true, Mods::default());
        assert!(c.rows().iter().all(|r| !r.drop));
        assert_eq!(c.pointer(1, 2, 1, true, Mods::default()), Action::Redraw);
    }

    #[test]
    fn return_on_a_photo_opens_the_viewer_and_esc_lands_on_the_last_one() {
        let mut c = setup("viewer-open");
        fs::write(c.dir.join("notes.txt"), b"n").unwrap();
        c.reload().unwrap();
        select(&mut c, "notes.txt");
        let want = Action::Launch(vec!["xdg-open".into(), c.dir.join("notes.txt").into()]);
        assert_eq!(c.key(keys::RETURN, false, false), want, "not media");
        assert!(c.viewer.is_none());
        select(&mut c, "a.jpg");
        assert_eq!(c.key(keys::RETURN, false, false), Action::Redraw);
        let v = c.viewer.as_ref().unwrap();
        assert_eq!(v.items, vec![OsString::from("a.jpg"), "b.jpg".into()]);
        assert_eq!(c.key("l", false, false), Action::Redraw);
        assert_eq!(
            c.key(keys::DELETE, false, false),
            Action::None,
            "browser keys sleep"
        );
        assert_eq!(c.key("q", false, false), Action::Redraw);
        assert!(c.viewer.is_none());
        assert_eq!(c.listing.cursor(), Some(&OsString::from("b.jpg")));
        assert!(c.listing.selection().contains(&OsString::from("b.jpg")));
    }

    #[test]
    fn s_runs_a_slideshow_and_esc_leaves_it_before_the_viewer() {
        let mut c = setup("show-keys");
        fs::write(c.dir.join("c.mp4"), b"v").unwrap();
        fs::write(c.dir.join("d.jpg"), b"d").unwrap();
        c.reload().unwrap();
        select(&mut c, "a.jpg");
        c.key(keys::RETURN, false, false);
        assert_eq!(c.key("s", false, false), Action::Redraw);
        let v = c.viewer.as_ref().unwrap();
        assert!(v.show.is_some());
        assert_eq!(v.show_counter(), "1 / 3", "the clip isn't counted");
        // The pointer brings the pill up; its idle time puts it away.
        assert_eq!(c.viewer_wake(), Action::Redraw);
        assert_eq!(c.viewer_wake(), Action::None);
        assert_eq!(c.show_idle(false), Action::Redraw);
        assert_eq!(c.viewer_show("picker"), Action::Redraw);
        assert_eq!(c.viewer_show("15"), Action::Redraw);
        assert_eq!(
            c.viewer.as_ref().unwrap().show.as_ref().unwrap().interval,
            15
        );
        // b.jpg is deleted before its turn: the timer skips it.
        fs::remove_file(c.dir.join("b.jpg")).unwrap();
        assert_eq!(c.show_tick(), crate::slideshow::Tick::Next);
        assert_eq!(c.viewer.as_ref().unwrap().current(), "d.jpg");
        assert_eq!(c.show_tick(), crate::slideshow::Tick::Ended);
        assert!(c.viewer.as_ref().unwrap().show_ended);
        assert_eq!(c.viewer_show("restart"), Action::Redraw);
        assert_eq!(c.viewer.as_ref().unwrap().current(), "a.jpg");
        // Esc once: out of the show, still in the viewer. Twice: browser.
        assert_eq!(c.key(keys::ESCAPE, false, false), Action::Redraw);
        assert!(c.viewer.as_ref().is_some_and(|v| v.show.is_none()));
        assert_eq!(c.key(keys::ESCAPE, false, false), Action::Redraw);
        assert!(c.viewer.is_none());
        assert_eq!(c.listing.cursor(), Some(&OsString::from("a.jpg")));
    }

    #[test]
    fn navigating_away_ends_the_slideshow_with_the_viewer() {
        let mut c = setup("show-nav");
        select(&mut c, "a.jpg");
        c.key(keys::RETURN, false, false);
        c.key("s", false, false);
        assert!(c.viewer.as_ref().unwrap().show.is_some());
        let next = c.ticket(c.dir.join("raw-exports"), ReadKind::Navigate);
        c.land(next.perform());
        assert!(
            c.viewer.is_none(),
            "a new folder closes the viewer and its show"
        );
        assert_eq!(c.show_tick(), crate::slideshow::Tick::Idle);
    }

    #[test]
    fn location_stays_hidden_until_the_eye_is_clicked_and_hides_again() {
        let mut c = setup("show-loc");
        select(&mut c, "a.jpg");
        c.key(keys::RETURN, false, false);
        assert!(!c.viewer.as_ref().unwrap().location_shown);
        assert_eq!(c.toggle_location(), Action::Redraw);
        assert!(c.viewer.as_ref().unwrap().location_shown);
        c.key("l", false, false);
        assert!(
            c.viewer.as_ref().unwrap().location_shown,
            "carries across photos"
        );
        assert_eq!(
            c.toggle_location(),
            Action::Redraw,
            "the eye hides it again"
        );
        assert!(!c.viewer.as_ref().unwrap().location_shown);
        c.key("l", false, false);
        assert!(
            !c.viewer.as_ref().unwrap().location_shown,
            "hidden stays hidden on the next photo"
        );
        assert_eq!(c.toggle_location(), Action::Redraw);
        c.close_viewer();
        select(&mut c, "a.jpg");
        c.key(keys::RETURN, false, false);
        assert!(
            !c.viewer.as_ref().unwrap().location_shown,
            "hidden again when the viewer reopens"
        );
    }

    #[test]
    fn filmstrip_tiles_jump_to_their_item() {
        let mut c = setup("viewer-strip");
        select(&mut c, "a.jpg");
        c.key(keys::RETURN, false, false);
        assert_eq!(c.viewer_go(1), Action::Redraw);
        assert_eq!(c.viewer.as_ref().unwrap().current(), "b.jpg");
        assert_eq!(c.viewer_go(9), Action::Redraw, "past the end clamps");
        assert_eq!(c.viewer.as_ref().unwrap().current(), "b.jpg");
    }

    #[test]
    fn the_info_panel_lists_the_file_facts() {
        let f = file_facts("a.jpg", 4_600, Some((320, 180)), "15:30".into(), false);
        let f: Vec<(&str, &str)> = f.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            f,
            [
                ("Size", "4.6 KB"),
                ("Type", "JPEG image"),
                ("Dimensions", "320 × 180"),
                ("Modified", "15:30")
            ]
        );
        assert_eq!(file_facts("x.mp4", 0, None, String::new(), false).len(), 3);
        let home = Path::new("/home/sky");
        assert_eq!(
            tilde(Path::new("/home/sky/Pictures"), Some(home)),
            "~/Pictures"
        );
        assert_eq!(tilde(home, Some(home)), "~");
        assert_eq!(tilde(Path::new("/media/x"), Some(home)), "/media/x");
    }

    #[test]
    fn decode_reads_real_stills_and_explains_the_rest() {
        use crate::picture::{full, tile, Why};
        let dir = std::env::temp_dir().join(format!("robin-decode-{}", std::process::id()));
        crate::thumbs::write_fixture_stills(&dir).unwrap();
        let (img, _) = full(&dir.join("dune-sunset-0412.jpg")).unwrap();
        assert_eq!(img.dimensions(), (320, 180));
        let small = tile(&dir.join("speeder-frame.png"), 144, None).unwrap();
        assert_eq!(small.dimensions(), (144, 81));
        fs::write(dir.join("x.heic"), b"ftypheic").unwrap();
        assert_eq!(full(&dir.join("x.heic")).unwrap_err(), Why::Unreadable);
        fs::write(dir.join("x.mp4"), b"v").unwrap();
        assert_eq!(full(&dir.join("x.mp4")).unwrap_err(), Why::Video);
        assert_eq!(Why::Video.line(), "A video, not a still");
        assert_eq!(Why::Unreadable.line(), "Can't read this file");
        let _ = fs::remove_dir_all(&dir);

        // A real HEIC decodes, turned upright by its container.
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata");
        let (img, photo) = full(&fx.join("libheif_grid.heic")).unwrap();
        assert_eq!(img.dimensions(), (136, 200));
        assert_eq!(photo.orientation, 6, "EXIF is read from HEIC");
        let t = tile(&fx.join("libheif_grid.heic"), 100, None).unwrap();
        assert_eq!(t.dimensions(), (68, 100));
    }

    #[test]
    fn raw_photos_open_in_the_viewer_with_raw_chips_and_preview_facts() {
        let mut c = setup("viewer-raw");
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata");
        for name in [
            "tatooine-dawn.dng",
            "tatooine-dusk.DNG",
            "shot.CR2",
            "shot.nef",
        ] {
            fs::copy(fx.join("preview.dng"), c.dir.join(name)).unwrap();
        }
        c.reload().unwrap();
        let rows = c.rows();
        for name in [
            "tatooine-dawn.dng",
            "tatooine-dusk.DNG",
            "shot.CR2",
            "shot.nef",
        ] {
            let row = rows.iter().find(|r| r.name == name).expect(name);
            assert_eq!(row.badge, "RAW", "{name}");
        }
        assert_eq!(
            rows.iter().find(|r| r.name == "a.jpg").unwrap().badge,
            "",
            "JPEGs have no chip"
        );
        // A double-click opens the row as Return does: Robin's viewer.
        select(&mut c, "tatooine-dawn.dng");
        assert_eq!(c.key(keys::RETURN, false, false), Action::Redraw);
        let v = c.viewer.as_ref().expect("the DNG opens in the viewer");
        assert_eq!(v.current(), "tatooine-dawn.dng");
        for name in ["tatooine-dusk.DNG", "shot.CR2", "shot.nef"] {
            assert!(v.items.iter().any(|n| n == name), "{name} is browsable");
        }
        let (img, photo) = crate::picture::full(&c.dir.join("tatooine-dawn.dng")).unwrap();
        assert!(photo.preview);
        let f = file_facts(
            "tatooine-dawn.dng",
            8_658,
            Some(img.dimensions()),
            "15:30".into(),
            photo.preview,
        );
        let f: Vec<(&str, &str)> = f.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            f,
            [
                ("Size", "8.7 KB"),
                ("Type", "RAW image (DNG)"),
                ("Dimensions", "320 \u{d7} 240 (preview)"),
                ("Modified", "15:30")
            ]
        );
        assert!(f.iter().all(|(k, _)| *k != "Sensor"), "no Sensor row");
        for (name, want) in [
            ("a.cr2", "RAW image (CR2)"),
            ("a.NEF", "RAW image (NEF)"),
            ("a.cr3", "RAW image (CR3)"),
            ("a.arw", "RAW image (ARW)"),
            ("a.raf", "RAW image (RAF)"),
            ("a.rw2", "RAW image (RW2)"),
            ("a.orf", "RAW image (ORF)"),
        ] {
            let f = file_facts(name, 1, Some((10, 5)), String::new(), true);
            assert_eq!(f[1].1, want);
            assert_eq!(f[2].1, "10 \u{d7} 5 (preview)");
        }
        // A full-size rendering stored in the file isn't marked preview.
        let f = file_facts("a.dng", 1, Some((10, 5)), String::new(), false);
        assert_eq!(f[2].1, "10 \u{d7} 5");
        let dir = c.dir.clone();
        let _ = fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_broken_raw_explains_itself_and_a_panicking_raw_decode_frees_its_slot() {
        use crate::picture::{full, Why};
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata");
        let broken = fx.join("broken.dng");
        assert_eq!(full(&broken).unwrap_err(), Why::Unreadable);
        assert_eq!(
            decode_failure(&broken, &Why::Unreadable),
            (
                "Can't preview this RAW file".to_string(),
                "It may be damaged or use an unsupported DNG format.".to_string()
            )
        );
        assert_eq!(
            decode_failure(Path::new("/p/x.CR3"), &Why::Unreadable).1,
            "It may be damaged or use an unsupported CR3 format."
        );
        assert_eq!(
            decode_failure(Path::new("/p/x.orf"), &Why::TooLarge(20000, 15000)).1,
            "Too large to preview (20000\u{d7}15000)"
        );

        use crate::picture::Decodes;
        let quiet = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let panic_path = PathBuf::from("/pics/panic-decode.dng");
        let mut d: Decodes<PathBuf> = Decodes::default();
        let a = d.request(panic_path.clone()).unwrap();
        let b = d.request(PathBuf::from("/pics/b.nef")).unwrap();
        assert!(d.request(PathBuf::from("/pics/c.arw")).is_none());
        match guard_decode(DecodeJob::Full {
            gen: 1,
            ticket: a.0,
            path: panic_path.clone(),
        }) {
            DecodeDone::Full { ticket, pic, .. } => {
                assert_eq!(ticket, a.0);
                assert_eq!(pic.unwrap_err(), Why::Unreadable);
            }
            _ => panic!("a Full job lands as Full"),
        }
        let (_, next) = d.finish(a.0);
        assert_eq!(
            next.map(|n| n.1),
            Some(PathBuf::from("/pics/c.arw")),
            "slot freed"
        );
        let _ = b;
        std::panic::set_hook(quiet);
    }

    #[test]
    fn a_panicking_decode_lands_as_unreadable_and_frees_its_slot() {
        use crate::picture::Decodes;
        let quiet = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let panic_path = PathBuf::from("/pics/panic-decode.heic");
        let mut d: Decodes<PathBuf> = Decodes::default();
        let a = d.request(panic_path.clone()).unwrap();
        let b = d.request(PathBuf::from("/pics/b.jpg")).unwrap();
        assert!(
            d.request(PathBuf::from("/pics/c.jpg")).is_none(),
            "both slots taken"
        );
        assert_eq!(d.running(), 2);

        let done = guard_decode(DecodeJob::Full {
            gen: 1,
            ticket: a.0,
            path: panic_path.clone(),
        });
        match done {
            DecodeDone::Full { ticket, pic, .. } => {
                assert_eq!(ticket, a.0, "same ticket, so it is counted off");
                assert_eq!(pic.unwrap_err(), crate::picture::Why::Unreadable);
            }
            _ => panic!("a Full job lands as Full"),
        }
        let (_, next) = d.finish(a.0);
        assert_eq!(
            next.map(|n| n.1),
            Some(PathBuf::from("/pics/c.jpg")),
            "slot freed"
        );

        match guard_decode(DecodeJob::Pre {
            gen: 1,
            path: panic_path.clone(),
        }) {
            DecodeDone::Pre { pre, .. } => {
                assert_eq!(pre.0.unwrap_err(), crate::picture::Why::Unreadable)
            }
            _ => panic!("a Pre job lands as Pre"),
        }
        match guard_decode(DecodeJob::Tiles {
            gen: 1,
            paths: vec![panic_path.clone(), PathBuf::from("/pics/b.jpg")],
            cache: None,
        }) {
            DecodeDone::Tiles(_, tiles) => {
                assert_eq!(tiles.len(), 2, "every pending tile is answered");
                assert!(tiles.iter().all(|(_, t)| t.is_none()));
            }
            _ => panic!("a Tiles job lands as Tiles"),
        }
        let _ = b;
        // A decode that doesn't panic is untouched.
        let ok = guard_decode(DecodeJob::Tiles {
            gen: 1,
            paths: vec![],
            cache: None,
        });
        assert!(matches!(ok, DecodeDone::Tiles(_, t) if t.is_empty()));
        std::panic::set_hook(quiet);
    }

    #[test]
    fn drags_pan_only_past_fit_and_the_chrome_hides_until_the_mouse_moves() {
        let mut c = setup("viewer-pan");
        select(&mut c, "a.jpg");
        c.key(keys::RETURN, false, false);
        c.view_geom.set(((1000.0, 800.0), (500.0, 400.0)));
        assert_eq!(c.viewer_pan(30.0, 0.0), Action::None, "at fit");
        assert!(!c.viewer.as_ref().unwrap().chrome_hidden);
        for _ in 0..4 {
            c.key("+", false, false);
        }
        assert!(c.viewer.as_ref().unwrap().chrome_hidden, "zoomed hides it");
        assert_eq!(c.viewer_pan(30.0, -10.0), Action::Redraw);
        assert_eq!(c.viewer.as_ref().unwrap().pan, (30.0, -10.0));
        assert_eq!(c.viewer_wake(), Action::Redraw);
        assert!(!c.viewer.as_ref().unwrap().chrome_hidden);
        assert_eq!(c.viewer_wake(), Action::None, "already shown");
        assert_eq!(c.viewer_idle(), Action::Redraw);
        assert!(c.viewer.as_ref().unwrap().chrome_hidden);
        c.key("0", false, false);
        c.viewer_wake();
        assert_eq!(c.viewer_idle(), Action::None, "at fit it stays");
    }

    #[test]
    fn a_file_deleted_while_open_leaves_the_viewer() {
        let mut c = setup("viewer-deleted");
        select(&mut c, "a.jpg");
        c.key(keys::RETURN, false, false);
        fs::remove_file(c.dir.join("a.jpg")).unwrap();
        c.refresh().unwrap();
        let v = c.viewer.as_ref().unwrap();
        assert_eq!(v.items, vec![OsString::from("b.jpg")], "not cached");
        assert_eq!(v.current(), "b.jpg");
        fs::remove_file(c.dir.join("b.jpg")).unwrap();
        c.refresh().unwrap();
        assert!(c.viewer.is_none(), "nothing left to show");
    }

    #[test]
    fn viewer_keys_leave_ctrl_to_the_app_and_shift_space_goes_back() {
        let mut c = setup("viewer-keys");
        select(&mut c, "a.jpg");
        c.key(keys::RETURN, false, false);
        c.key(" ", false, false);
        assert_eq!(c.viewer.as_ref().unwrap().current(), "b.jpg");
        c.key(" ", false, true);
        assert_eq!(c.viewer.as_ref().unwrap().current(), "a.jpg");
        assert_eq!(
            c.key("r", true, false),
            Action::None,
            "Ctrl+R falls through"
        );
        assert_eq!(
            c.key("q", true, false),
            Action::None,
            "Ctrl+Q falls through"
        );
        assert_eq!(c.viewer.as_ref().unwrap().turns, 0);
        assert!(c.viewer.is_some());
    }

    #[test]
    fn navigating_away_closes_the_viewer() {
        let mut c = setup("viewer-nav");
        fs::create_dir(c.dir.join("sub")).unwrap();
        select(&mut c, "a.jpg");
        c.key(keys::RETURN, false, false);
        let t = c.ticket(c.dir.join("sub"), ReadKind::Navigate);
        c.land(t.perform());
        assert!(c.viewer.is_none());
    }

    #[test]
    fn opening_a_video_plays_it_in_the_viewer_with_the_default_player_secondary() {
        use crate::player::Cmd;
        let mut c = setup("viewer-video");
        fs::write(c.dir.join("clip.mp4"), b"v").unwrap();
        c.reload().unwrap();
        // A double-click opens the row as Return does.
        assert_eq!(c.open_viewer(&"clip.mp4".into()), Action::Redraw);
        assert_eq!(c.playing(), Some(c.dir.join("clip.mp4")), "plays in Robin");
        c.close_viewer();
        assert_eq!(c.playing(), None, "closing stops it");
        select(&mut c, "clip.mp4");
        assert_eq!(c.key(keys::RETURN, false, false), Action::Redraw);
        assert_eq!(c.playing(), Some(c.dir.join("clip.mp4")));
        // Return is fullscreen now, never a hand-off to another app.
        assert_eq!(c.key(keys::RETURN, false, false), Action::Fullscreen);
        assert_eq!(c.key(keys::F11, false, false), Action::Fullscreen);
        // The transport's keys (DESIGN §5).
        assert_eq!(c.key(" ", false, false), Action::Player(Cmd::Toggle));
        assert_eq!(c.key("j", false, false), Action::Player(Cmd::SeekBy(-5.0)));
        assert_eq!(c.key("k", false, false), Action::Player(Cmd::SeekBy(5.0)));
        assert_eq!(c.key(",", false, false), Action::Player(Cmd::Frame(-1)));
        assert_eq!(c.key(".", false, false), Action::Player(Cmd::Frame(1)));
        assert_eq!(c.key("m", false, false), Action::Player(Cmd::Mute));
        assert_eq!(c.key("+", false, false), Action::None, "no zoom on video");
        assert_eq!(c.viewer.as_ref().unwrap().zoom, crate::viewer::Zoom::Fit);
        assert_eq!(c.viewer_play(Cmd::Speed), Action::Player(Cmd::Speed));
        // [Open in default player] stays as the secondary open-with.
        let want = Action::Launch(vec!["xdg-open".into(), c.dir.join("clip.mp4").into()]);
        assert_eq!(c.viewer_external(), want);
        assert_eq!(c.key(keys::ESCAPE, false, false), Action::Redraw);
        assert_eq!(c.viewer_play(Cmd::Toggle), Action::None, "nothing plays");
    }

    #[test]
    fn audio_plays_in_the_viewer_and_stills_keep_their_keys() {
        use crate::player::Cmd;
        let mut c = setup("viewer-audio");
        fs::write(c.dir.join("song.flac"), b"a").unwrap();
        c.reload().unwrap();
        select(&mut c, "song.flac");
        c.key(keys::RETURN, false, false);
        assert_eq!(c.playing(), Some(c.dir.join("song.flac")));
        assert_eq!(c.key(" ", false, false), Action::Player(Cmd::Toggle));
        // Stepping onto a still stops playback; Space steps on again.
        let v = c.viewer.as_ref().unwrap();
        let still = v.items.iter().position(|n| n == "a.jpg").unwrap();
        c.viewer.as_mut().unwrap().go(still);
        assert_eq!(c.playing(), None);
        assert_eq!(c.key(" ", false, false), Action::Redraw);
    }

    #[test]
    fn the_chrome_fades_while_a_video_plays_but_not_when_paused_or_audio() {
        let mut c = setup("viewer-idle-video");
        fs::write(c.dir.join("clip.mp4"), b"v").unwrap();
        fs::write(c.dir.join("song.flac"), b"a").unwrap();
        c.reload().unwrap();
        c.open_viewer(&"clip.mp4".into());
        let playing = crate::player::Transport {
            video: (640, 360),
            picture: true,
            dur: 10.0,
            ..Default::default()
        };
        c.transport = Some(crate::player::Transport {
            paused: true,
            ..playing.clone()
        });
        assert_eq!(c.viewer_idle(), Action::None, "paused: chrome stays");
        c.transport = Some(playing.clone());
        assert_eq!(c.viewer_idle(), Action::Redraw);
        assert!(c.viewer.as_ref().unwrap().chrome_hidden);
        assert_eq!(c.viewer_wake(), Action::Redraw);
        c.close_viewer();
        c.open_viewer(&"song.flac".into());
        c.transport = Some(crate::player::Transport {
            video: (0, 0),
            picture: false,
            ..playing
        });
        assert_eq!(c.viewer_idle(), Action::None, "nothing to look at");
    }

    #[test]
    fn audio_with_cover_art_keeps_the_chrome_up() {
        let mut c = setup("viewer-idle-audio-cover");
        fs::write(c.dir.join("song.flac"), b"a").unwrap();
        c.reload().unwrap();
        c.open_viewer(&"song.flac".into());
        // Cover art reports a picture size, the same way a video does.
        c.transport = Some(crate::player::Transport {
            video: (640, 360),
            picture: true,
            dur: 10.0,
            ..Default::default()
        });
        assert_eq!(c.viewer_idle(), Action::None, "cover art is not a video");
        assert!(!c.viewer.as_ref().unwrap().chrome_hidden);
    }

    #[test]
    fn dont_ask_again_starts_ticked_after_the_first_answer_and_then_skips_the_confirm() {
        let mut c = setup("dont-ask");
        select(&mut c, "a.jpg");
        let Action::Open(d) = c.key(keys::DELETE, false, false) else {
            panic!("asks the first time")
        };
        c.open_dialog(d);
        assert!(!c.dont_ask, "off before the first use");
        assert!(matches!(c.key(keys::RETURN, false, false), Action::Run(_)));
        assert!(c.trash_asked && !c.skip_trash_confirm);
        // Second time: the box starts ticked; Tab reaches it and Space
        // unticks it, so this answer keeps asking.
        let Action::Open(d) = c.key(keys::DELETE, false, false) else {
            panic!("still asks")
        };
        c.open_dialog(d);
        assert!(c.dont_ask, "on by default after the first use");
        c.key(keys::TAB, false, false);
        assert_eq!(c.focus, 2, "the box is the third stop");
        c.key(" ", false, false);
        assert!(!c.dont_ask);
        assert_eq!(c.button(2), Action::Redraw, "a click ticks it again");
        assert!(c.dont_ask);
        assert!(matches!(c.button(1), Action::Run(_)));
        assert!(c.skip_trash_confirm);
        assert!(c.prefs().skip_trash_confirm, "remembered");
        // Now Del trashes straight away; Shift+Del still asks.
        assert!(matches!(
            c.key(keys::DELETE, false, false),
            Action::Run(Job {
                kind: JobKind::Trash,
                ..
            })
        ));
        assert!(matches!(
            c.key(keys::DELETE, false, true),
            Action::Open(Dialog::Delete(_))
        ));
        // Cancel never records an answer.
        let mut fresh = setup("dont-ask-cancel");
        select(&mut fresh, "a.jpg");
        let Action::Open(d) = fresh.key(keys::DELETE, false, false) else {
            panic!()
        };
        fresh.open_dialog(d);
        fresh.button(2);
        fresh.button(0);
        assert!(!fresh.trash_asked && !fresh.skip_trash_confirm);
    }

    #[test]
    fn state_buttons_act_on_the_folder() {
        let mut c = setup("state-actions");
        let dir = c.dir.clone();
        assert_eq!(
            c.state_action("back"),
            Action::Navigate(dir.parent().unwrap().to_path_buf())
        );
        assert_eq!(
            c.state_action("home"),
            Action::Navigate(c.env.home.clone().unwrap())
        );
        // Open as admin only builds the command; nothing runs here.
        let Action::Launch(argv) = c.state_action("admin") else {
            panic!("admin launches")
        };
        assert_eq!(argv[0], "pkexec");
        assert_eq!(argv.last().unwrap(), dir.as_os_str());
        assert_eq!(c.state_action("mount"), Action::None);
        // New folder: made, listed and selected; a second one is numbered.
        assert_eq!(c.state_action("new-folder"), Action::Redraw);
        assert!(dir.join("New folder").is_dir());
        assert_eq!(c.state_action("new-folder"), Action::Redraw);
        assert!(dir.join("New folder 2").is_dir());
        let picked: Vec<OsString> = c.listing.selection().iter().cloned().collect();
        assert_eq!(picked, [OsString::from("New folder 2")]);
        // No-results: search hidden files keeps the query; Clear empties it.
        fs::write(dir.join(".kotlin-notes"), b"k").unwrap();
        c.reload().unwrap();
        c.open_search();
        c.listing.set_query("kotlin");
        assert!(c.listing.view().is_empty());
        c.state_action("search-hidden");
        assert!(c.listing.show_hidden());
        assert_eq!(c.listing.query(), "kotlin");
        assert_eq!(c.listing.view().len(), 1);
        c.state_action("clear");
        assert_eq!(c.listing.query(), "");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn an_unread_folder_draws_placeholders_even_with_rows_and_a_selection() {
        let mut c = setup("placeholders");
        let first = c.listing.view()[0].name.clone();
        c.listing.select_only(first);
        assert_eq!(super::pane_state(&c), "files");
        c.loaded = false;
        assert_eq!(super::pane_state(&c), "loading");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn the_status_bar_says_reading_while_rows_stream_in() {
        let mut c = setup("reading");
        assert_eq!(c.status_line(false), "3 items");
        assert_eq!(c.status_line(true), "Reading… 3 items");
        c.loaded = false;
        assert_eq!(c.status_line(false), "Reading…");
        c.loaded = true;
        let many: Vec<crate::model::Entry> = (0..18_240)
            .map(|i| crate::model::Entry {
                name: format!("f{i}").into(),
                is_dir: false,
                is_symlink: false,
                len: 1,
                mtime: std::time::UNIX_EPOCH,
                mode: 0o100644,
            })
            .collect();
        c.listing.set_entries(many);
        assert_eq!(c.status_line(true), "Reading… 18 240 items");
        assert_eq!(c.status_line(false), "18 240 items");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_denied_folder_names_its_owner_and_mode() {
        assert_eq!(mode_text(0o040700), "drwx------");
        assert_eq!(mode_text(0o041777), "drwxrwxrwt");
        assert_eq!(mode_text(0o100644), "-rw-r--r--");
        assert_eq!(mode_text(0o106755), "-rwsr-sr-x");
        assert_eq!(mode_text(0o040000), "d---------");
        let c = setup("denied-note");
        let locked = c.dir.join("raw-exports");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        let note = denied_note(&locked);
        assert!(note.starts_with("Owned by "), "{note}");
        assert!(note.ends_with("(drwx------)"), "{note}");
        assert_eq!(user_name(0), "root");
        assert_eq!(denied_note(&c.dir.join("missing")), "");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn del_confirms_from_the_keyboard() {
        let mut c = setup("del");
        select(&mut c, "a.jpg");
        let Action::Open(d) = c.key(keys::DELETE, false, false) else {
            panic!()
        };
        assert_eq!(d, Dialog::Trash(vec!["a.jpg".into()]));
        c.open_dialog(d);
        assert_eq!(c.focus, 1, "Trash is the default");
        assert!(matches!(
            c.key(keys::RETURN, false, false),
            Action::Run(Job {
                kind: JobKind::Trash,
                ..
            })
        ));
        assert!(c.dialog.is_none());
    }

    #[test]
    fn shift_del_needs_tab_and_the_arm_delay() {
        let mut c = setup("shiftdel");
        select(&mut c, "a.jpg");
        let Action::Open(d) = c.key(keys::DELETE, false, true) else {
            panic!()
        };
        c.open_dialog(d);
        assert_eq!(c.focus, 0, "Cancel is the default");
        c.key(keys::TAB, false, false);
        assert_eq!(c.focus, 1);
        assert_eq!(
            c.key(keys::RETURN, false, false),
            Action::None,
            "not armed yet"
        );
        c.armed = true;
        assert!(matches!(
            c.key(keys::RETURN, false, false),
            Action::Run(Job {
                kind: JobKind::Delete,
                ..
            })
        ));
    }

    #[test]
    fn escape_cancels_a_dialog() {
        let mut c = setup("esc");
        select(&mut c, "a.jpg");
        c.open_dialog(Dialog::Trash(vec!["a.jpg".into()]));
        assert_eq!(c.key(keys::ESCAPE, false, false), Action::Redraw);
        assert!(c.dialog.is_none());
    }

    /// Trash a.jpg from Pictures and open the Trash view.
    fn in_trash_view(label: &str) -> Controller {
        let mut c = setup(label);
        let job = Job::new(JobKind::Trash, &c.dir, vec!["a.jpg".into()], &c.dir);
        ops::run(&job, &c.env, &Cancel::new(), &mut |_| {});
        c.dir = c.trash_files();
        c.reload().unwrap();
        c
    }

    #[test]
    fn the_trash_view_shows_where_items_came_from_and_when() {
        let c = in_trash_view("trash-view");
        assert!(c.in_trash());
        let rows = c.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "a.jpg");
        assert_eq!(rows[0].kind, "~/Pictures");
        assert_eq!(rows[0].size, "");
        assert_eq!(
            rows[0].modified.len(),
            "2026-10-29 10:00".len(),
            "{}",
            rows[0].modified
        );
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn restore_puts_the_selection_back_and_del_in_the_trash_is_permanent() {
        let mut c = in_trash_view("trash-restore");
        assert_eq!(c.restore_selected(), Action::None, "nothing selected");
        c.listing.select_only("a.jpg".into());
        let Action::Run(job) = c.restore_selected() else {
            panic!("no restore job");
        };
        assert_eq!(job.kind, JobKind::Restore);
        assert_eq!(
            job.restore[0].original,
            c.env.home.clone().unwrap().join("Pictures/a.jpg")
        );
        assert!(matches!(c.remove(false), Action::Open(Dialog::Delete(_))));
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn items_without_trashinfo_say_unknown_and_restore_skips_them() {
        let mut c = in_trash_view("trash-noinfo");
        fs::write(c.trash_files().join("stray.txt"), "s").unwrap();
        fs::write(c.trash_files().join("stray2.txt"), "s").unwrap();
        c.reload().unwrap();
        let rows = c.rows();
        let stray = rows.iter().find(|r| r.name == "stray.txt").unwrap();
        assert_eq!(
            (stray.kind.as_str(), stray.modified.as_str()),
            ("Unknown", "")
        );
        assert!(!stray.cut, "not greyed");
        c.listing.select_only("a.jpg".into());
        assert_eq!(c.trash_note(), "");
        c.listing.select_only("stray.txt".into());
        assert_eq!(
            c.trash_note(),
            "1 item has no saved location and can't be restored. Drag it out to keep it."
        );
        assert_eq!(c.restore_selected(), Action::None);
        c.listing.move_cursor(crate::model::Nav::Home, false, 1);
        c.listing.move_cursor(crate::model::Nav::Down, true, 1);
        c.listing.move_cursor(crate::model::Nav::Down, true, 1);
        assert!(c.trash_note().starts_with("2 items have no saved location"));
        let Action::Run(job) = c.restore_selected() else {
            panic!("restore should still run for the rest");
        };
        let names: Vec<_> = job.restore.iter().map(|t| t.stored.clone()).collect();
        assert_eq!(names, vec![OsString::from("a.jpg")]);
        assert!(matches!(c.remove(false), Action::Open(Dialog::Delete(_))));
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn the_skipped_line_counts_both_kinds_and_lists_paths_in_the_tip() {
        let mut scan = crate::stats::Scan::default();
        assert_eq!(skipped_line(&scan), (String::new(), String::new()));
        scan.skipped = vec!["/h/a".into(), "/h/b".into(), "/h/c".into()];
        scan.other_drives = vec!["/h/mnt".into(), "/h/ssd".into()];
        let (line, tip) = skipped_line(&scan);
        assert_eq!(
            line,
            "3 folders skipped (no access) · 2 other drives not counted"
        );
        assert!(tip.contains("/h/b") && tip.contains("/h/ssd"));
        scan.skipped.truncate(1);
        scan.other_drives.clear();
        assert_eq!(skipped_line(&scan).0, "1 folder skipped (no access)");
    }

    #[test]
    fn clear_thumbnail_cache_asks_first_and_hands_over_the_cache_root() {
        let mut c = in_trash_view("thumbs-clear");
        let cache = c.env.home.clone().unwrap().join(".cache");
        let d = Dialog::ClearThumbs(cache.clone());
        assert_eq!(d.overlay(), "delete", "the red confirm dialog");
        c.open_dialog(d);
        assert_eq!(c.focus, 0, "Cancel is the default");
        assert_eq!(c.button(1), Action::None, "not armed yet");
        assert_eq!(c.button(0), Action::Redraw, "Cancel deletes nothing");
        assert!(c.dialog.is_none());
        c.open_dialog(Dialog::ClearThumbs(cache.clone()));
        c.armed = true;
        assert_eq!(c.button(1), Action::ClearThumbs(cache));
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn empty_trash_asks_then_deletes_everything_and_its_info() {
        let mut c = in_trash_view("trash-empty");
        let Action::Open(d) = c.empty_trash() else {
            panic!("no dialog");
        };
        assert_eq!(d, Dialog::EmptyTrash(vec!["a.jpg".into()]));
        c.open_dialog(d);
        assert_eq!(c.focus, 0, "Cancel is the default");
        assert_eq!(c.button(1), Action::None, "not armed yet");
        c.armed = true;
        let Action::Run(job) = c.button(1) else {
            panic!("no job");
        };
        assert_eq!(
            (job.kind, job.src.clone()),
            (JobKind::Delete, c.trash_files())
        );
        assert!(
            job.empty_trash,
            "Empty Trash tidies info and directorysizes"
        );
        ops::run(&job, &c.env, &Cancel::new(), &mut |_| {});
        c.reload().unwrap();
        assert!(c.listing.entries().is_empty());
        assert!(!c.env.home_trash.join("info/a.jpg.trashinfo").exists());
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn empty_trash_does_nothing_outside_the_trash_or_when_empty() {
        let c = setup("trash-outside");
        assert_eq!(c.empty_trash(), Action::None);
        assert_eq!(c.restore_selected(), Action::None);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn trash_then_undo_puts_the_file_back() {
        let mut c = setup("undo");
        let job = Job::new(JobKind::Trash, &c.dir, vec!["a.jpg".into()], &c.dir);
        let out = ops::run(&job, &c.env, &Cancel::new(), &mut |_| {});
        assert!(out.toast(JobKind::Trash).undo);
        assert!(!c.dir.join("a.jpg").exists());
        let back = ops::run(
            &Job::restore(out.trashed.clone()),
            &c.env,
            &Cancel::new(),
            &mut |_| {},
        );
        assert_eq!((back.done, back.failed.len()), (1, 0));
        assert_eq!(fs::read(c.dir.join("a.jpg")).unwrap(), b"a");
        c.reload().unwrap();
    }

    #[test]
    fn cancel_before_start_runs_nothing() {
        let c = setup("cancel");
        let job = Job::new(
            JobKind::Delete,
            &c.dir,
            vec!["a.jpg".into(), "b.jpg".into()],
            &c.dir,
        );
        let cancel = Cancel::new();
        cancel.cancel();
        let out = ops::run(&job, &c.env, &cancel, &mut |_| {});
        assert!(out.cancelled);
        assert!(c.dir.join("a.jpg").exists() && c.dir.join("b.jpg").exists());
    }

    #[test]
    fn copy_instead_from_a_refusal() {
        let mut c = setup("refused");
        let job = Job::new(
            JobKind::Move,
            &c.dir,
            vec!["a.jpg".into()],
            &c.dir.join("raw-exports"),
        );
        c.open_dialog(Dialog::Refused {
            job,
            names: vec!["a.jpg".into()],
            copy: vec!["a.jpg".into()],
            can_copy: true,
        });
        assert_eq!(c.focus, 1);
        assert!(matches!(
            c.button(1),
            Action::Run(Job {
                kind: JobKind::Copy,
                ..
            })
        ));
        c.open_dialog(Dialog::Refused {
            job: Job::new(JobKind::Move, &c.dir, vec![], &c.dir),
            names: vec!["a.jpg".into()],
            copy: vec![],
            can_copy: false,
        });
        assert_eq!(c.focus, 0);
        c.key(keys::TAB, false, false);
        assert_eq!(c.focus, 0, "Close is the only button");
    }

    #[test]
    fn names_list_is_capped() {
        let many: Vec<OsString> = (0..7).map(|i| format!("f{i}").into()).collect();
        assert_eq!(names_text(&many), "f0\nf1\nf2\nf3\nf4\nand 2 more");
        assert_eq!(
            names_text(&many[..5]),
            "f0\nf1\nf2\nf3\nf4",
            "five fit without a tail"
        );
        assert_eq!(names_text(&many[..6]).lines().count(), 6);
        assert_eq!(noun(&many[..1]), "“f0”");
    }

    #[test]
    fn folder_sides_show_item_counts_and_the_hint_names_replace() {
        assert_eq!(size_line(true, 4096, Some(48)), "48 items");
        assert_eq!(size_line(true, 4096, Some(1)), "1 item");
        assert_eq!(size_line(true, 4096, None), "");
        assert_eq!(size_line(false, 6_200_000, None), human(6_200_000));
        assert_eq!(
            cancel_note(true),
            "Replaced files aren't restored on cancel."
        );
        assert_eq!(
            cancel_note(false),
            "A replaced file isn't restored on cancel."
        );
    }

    fn lines(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("l{i}")).collect()
    }

    #[test]
    fn details_pin_the_error_and_cut_after_seven() {
        let mut d = vec!["disk full".to_string()];
        d.extend(lines(18));
        let c = detail_rows(&d, true, false);
        assert_eq!(c.pin, "disk full");
        assert_eq!(c.rows, lines(7));
        assert_eq!(c.more, 11);
        assert!(!c.expanded);
        // Eight items fit without "+1 more"; unpinned, the first is an item.
        assert_eq!(detail_rows(&lines(8), false, false).more, 0);
        assert_eq!(detail_rows(&lines(9), false, false).more, 2);
        assert_eq!(detail_rows(&lines(9), false, false).pin, "");
    }

    #[test]
    fn more_expands_the_list_in_place() {
        let mut d = vec!["disk full".to_string()];
        d.extend(lines(18));
        let e = detail_rows(&d, true, true);
        assert_eq!(e.pin, "disk full");
        assert_eq!(e.rows, lines(18));
        assert_eq!(e.more, 0);
        assert!(e.expanded, "scrolls past 240px");
    }

    fn prompt() -> ConflictPrompt {
        ConflictPrompt {
            name: "dune.jpg".into(),
            kind: ConflictKind::FileFile,
            existing_size: 6_200_000,
            existing_mtime: 100,
            incoming_size: 4_100_000,
            incoming_mtime: 200,
            ..Default::default()
        }
    }

    fn conflict(c: &mut Controller) {
        c.open_dialog(Dialog::Conflict {
            ask: ConflictAsk {
                prompt: prompt(),
                dest: "SANDISK".into(),
            },
            apply_all: false,
        });
    }

    #[test]
    fn conflict_dialog_is_keyboard_operable() {
        let mut c = setup("conflict-keys");
        conflict(&mut c);
        assert_eq!(c.focus, 1, "Skip is the default");
        assert_eq!(
            c.key(keys::RETURN, false, false),
            Action::Answer(Some(ConflictChoice {
                action: Conflict::Skip,
                apply_all: false
            }))
        );
        conflict(&mut c);
        c.key(keys::TAB, false, false);
        c.key(keys::TAB, false, false);
        c.key(keys::TAB, false, false);
        assert_eq!(c.focus, 4);
        c.key(" ", false, false);
        assert!(matches!(
            c.dialog,
            Some(Dialog::Conflict {
                apply_all: true,
                ..
            })
        ));
        // ← does nothing on the checkbox; Shift+Tab wraps back to [Replace].
        assert_eq!(c.key(keys::LEFT, false, false), Action::None);
        c.key_at(keys::TAB, false, true, false, Instant::now());
        assert_eq!(
            c.key(keys::RETURN, false, false),
            Action::Answer(Some(ConflictChoice {
                action: Conflict::Replace,
                apply_all: true
            }))
        );
        conflict(&mut c);
        assert_eq!(
            c.key("k", false, false),
            Action::Answer(Some(ConflictChoice {
                action: Conflict::Rename,
                apply_all: false
            }))
        );
        conflict(&mut c);
        assert_eq!(c.key(keys::ESCAPE, false, false), Action::Answer(None));
        assert!(c.dialog.is_none());
    }

    #[test]
    fn conflict_badges_and_names() {
        assert_eq!(conflict_badges(&prompt()), (("Larger", ""), ("", "Newer")));
        assert_eq!(side_badges(&prompt()), (vec!["Larger"], vec!["Newer"]));
        let both = ConflictPrompt {
            incoming_size: 9_000_000,
            ..prompt()
        };
        assert_eq!(side_badges(&both), (vec![], vec!["Newer", "Larger"]));
        let same = ConflictPrompt {
            incoming_size: 6_200_000,
            incoming_mtime: 100,
            ..prompt()
        };
        assert_eq!(side_badges(&same), (vec![], vec![]));
        assert_eq!(keep_both_name("dune.jpg", false), "dune (2).jpg");
        assert_eq!(keep_both_name(".bashrc", false), ".bashrc (2)");
    }

    #[test]
    fn copy_instead_copies_what_it_can_and_names_the_rest() {
        let mut c = setup("refused-some");
        let job = Job::new(
            JobKind::Move,
            &c.dir,
            vec!["a.jpg".into(), "locked".into()],
            &c.dir.join("raw-exports"),
        );
        let kept = |p: &str, reason| {
            vec![KeptEntry {
                path: p.into(),
                reason,
            }]
        };
        let outcome = Outcome {
            refused: vec![
                (
                    "a.jpg".into(),
                    kept("a.jpg", fsops::KeepReason::ReadOnlyFolder),
                ),
                (
                    "locked".into(),
                    kept("locked", fsops::KeepReason::UnreadableFolder),
                ),
            ],
            ..Outcome::default()
        };
        let view = refusal_view(&outcome.refused);
        assert!(view.can_copy, "one copyable item keeps Copy instead");
        assert!(view.body.contains("locked"), "{}", view.body);
        assert!(!view.body.contains("a.jpg"), "{}", view.body);
        let d = c.finish(&job, &outcome).unwrap();
        c.open_dialog(d);
        let Action::Run(copy) = c.button(1) else {
            panic!("Copy instead is offered")
        };
        assert_eq!(copy.kind, JobKind::Copy);
        assert_eq!(copy.names, vec![OsString::from("a.jpg")]);
    }

    #[test]
    fn a_copy_pasted_in_place_selects_the_new_copy() {
        let mut c = setup("dup-select");
        for (name, copy) in [("raw-exports", "raw-exports (2)"), ("a.jpg", "a (2).jpg")] {
            select(&mut c, name);
            let dir = c.dir.clone();
            let job = Job::new(JobKind::Copy, &dir, vec![name.into()], &dir);
            let out = ops::run(&job, &c.env, &fsops::Cancel::new(), &mut |_| {});
            assert_eq!(out.duplicates, [OsString::from(copy)]);
            c.finish(&job, &out);
            c.refresh().unwrap();
            assert_eq!(c.names(), [copy], "the copy is selected, not {name}");
        }
        // A copy into another folder leaves the selection alone.
        let other = c.dir.join("raw-exports");
        select(&mut c, "b.jpg");
        let dir = c.dir.clone();
        let job = Job::new(JobKind::Copy, &dir, vec!["b.jpg".into()], &other);
        let out = ops::run(&job, &c.env, &fsops::Cancel::new(), &mut |_| {});
        assert!(out.duplicates.is_empty());
        c.finish(&job, &out);
        c.refresh().unwrap();
        assert_eq!(c.names(), ["b.jpg"]);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn toggle_names_the_kind_of_conflict() {
        assert_eq!(
            apply_label(ConflictKind::FileFile, Some(4)),
            "Apply to all 4 file conflicts"
        );
        assert_eq!(
            apply_label(ConflictKind::FolderFolder, Some(3)),
            "Apply to all 3 folder conflicts"
        );
        let folders = ConflictPrompt {
            kind: ConflictKind::FolderFolder,
            ..prompt()
        };
        assert_eq!(
            side_badges(&folders).1,
            vec!["Newer"],
            "no size badge on folders"
        );
    }

    #[test]
    fn every_refused_item_is_listed_and_copied() {
        let mut c = setup("refused-many");
        let job = Job::new(
            JobKind::Move,
            &c.dir,
            vec!["a.jpg".into(), "b.jpg".into()],
            &c.dir.join("raw-exports"),
        );
        let kept = |p: &str| {
            vec![KeptEntry {
                path: p.into(),
                reason: fsops::KeepReason::ReadOnlyFolder,
            }]
        };
        let outcome = Outcome {
            refused: vec![
                ("a.jpg".into(), kept("a.jpg")),
                ("b.jpg".into(), kept("b.jpg")),
            ],
            ..Outcome::default()
        };
        let view = refusal_view(&outcome.refused);
        assert_eq!(view.items, 2);
        assert!(view.title.contains("2 items"), "{}", view.title);
        assert_eq!(view.lines.iter().filter(|l| l.2).count(), 2);
        let d = c.finish(&job, &outcome).unwrap();
        let Dialog::Refused { names, .. } = &d else {
            panic!()
        };
        assert_eq!(names.len(), 2);
        c.open_dialog(d.clone());
        if let Dialog::Refused { can_copy: true, .. } = d {
            let Action::Run(copy) = c.button(1) else {
                panic!()
            };
            assert_eq!(copy.names.len(), 2);
        }
    }

    #[test]
    fn dragging_onto_itself_is_refused_and_labelled() {
        let mut c = setup("drag-self");
        let i = c
            .listing
            .view()
            .iter()
            .position(|e| e.name == "raw-exports")
            .unwrap();
        c.listing.select_only("raw-exports".into());
        c.pointer(i, 0, 0, false, Mods::default());
        c.pointer(i, 1, 0, true, Mods::default());
        let d = c.drag.clone().unwrap();
        assert_eq!((d.target, d.refused), (None, Some(i)));
        assert_eq!(c.drag_label().unwrap().0, "Can't drop into itself");
        let row = &c.rows()[i];
        assert!(row.drop_refused && !row.drop);
    }

    #[test]
    fn header_clicks_sort_and_reverse_with_folders_first() {
        let mut c = setup("sort-header");
        fs::write(c.dir.join("c.jpg"), b"ccccc").unwrap();
        c.reload().unwrap();
        let names = |c: &Controller| -> Vec<String> {
            c.rows().iter().map(|r| r.name.to_string()).collect()
        };
        assert_eq!(c.sort_header(), (0, false));
        assert_eq!(c.sort_by(1), Action::Redraw);
        assert_eq!(c.sort_header(), (1, false));
        assert_eq!(names(&c), ["raw-exports", "a.jpg", "b.jpg", "c.jpg"]);
        c.sort_by(1);
        assert_eq!(c.sort_header(), (1, true));
        assert_eq!(names(&c), ["raw-exports", "c.jpg", "b.jpg", "a.jpg"]);
        c.sort_by(0);
        assert_eq!(c.sort_header(), (0, false));
        c.sort_by(0);
        assert_eq!(names(&c), ["raw-exports", "c.jpg", "b.jpg", "a.jpg"]);
        assert_eq!(c.sort_by(9), Action::None);
    }

    #[test]
    fn modified_column_is_a_date_or_relative_within_a_day() {
        let mut c = setup("modified");
        let now = secs(std::time::SystemTime::now());
        let old = fs::File::options()
            .write(true)
            .open(c.dir.join("b.jpg"))
            .unwrap();
        old.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .unwrap();
        c.clock = Some((now, 0));
        c.reload().unwrap();
        let rows = c.rows();
        let get = |n: &str| {
            rows.iter()
                .find(|r| r.name == n)
                .unwrap()
                .modified
                .to_string()
        };
        assert_eq!(get("b.jpg"), "2023-11-14 22:13");
        assert_eq!(get("a.jpg"), "just now");
    }

    #[test]
    fn refresh_picks_up_outside_changes_and_keeps_the_selection() {
        let mut c = setup("refresh");
        c.listing.select_only("b.jpg".into());
        fs::write(c.dir.join("new.jpg"), b"n").unwrap();
        fs::remove_file(c.dir.join("a.jpg")).unwrap();
        c.refresh().unwrap();
        let names: Vec<String> = c.rows().iter().map(|r| r.name.to_string()).collect();
        assert_eq!(names, ["raw-exports", "b.jpg", "new.jpg"]);
        let selected: Vec<String> = c
            .rows()
            .iter()
            .filter(|r| r.selected)
            .map(|r| r.name.to_string())
            .collect();
        assert_eq!(selected, ["b.jpg"]);
        fs::remove_file(c.dir.join("b.jpg")).unwrap();
        c.refresh().unwrap();
        assert!(c.listing.selection().is_empty());
    }

    #[test]
    fn refresh_falls_back_to_the_parent_when_the_folder_goes_away() {
        let mut c = setup("refresh-gone");
        c.sort_by(1);
        let gone = c.dir.join("raw-exports");
        c.dir = gone.clone();
        c.reload().unwrap();
        fs::remove_dir(&gone).unwrap();
        c.refresh().unwrap();
        assert_eq!(c.dir, gone.parent().unwrap());
        assert_eq!(c.sort_header(), (1, false), "sort survives the fallback");
    }

    #[test]
    fn file_types_get_distinct_glyphs_and_colours() {
        let pdf = file_icon(false, "pdf");
        let zst = file_icon(false, "ZST");
        let mp4 = file_icon(false, "mp4");
        let flac = file_icon(false, "flac");
        let jpg = file_icon(false, "jpg");
        let other = file_icon(false, "xcf");
        assert_eq!(pdf.1, 2, "pdf is red");
        assert_eq!(zst.1, 3, "archives are amber");
        assert_eq!((mp4.1, flac.1), (1, 1), "video and audio are cyan");
        assert_eq!(other.1, 4, "unknown is muted");
        assert_eq!(file_icon(true, ""), ("󰉋", 1));
        let glyphs = [pdf.0, zst.0, mp4.0, flac.0, jpg.0, other.0];
        for (i, g) in glyphs.iter().enumerate() {
            assert!(!glyphs[i + 1..].contains(g), "{g} reused");
        }
        for ext in crate::raw::EXTENSIONS {
            for e in [ext.to_string(), ext.to_ascii_uppercase()] {
                assert_eq!(file_icon(false, &e), jpg, "{e} gets the image glyph");
                assert_eq!(kind_name(&e), "Raw image", "{e}");
            }
        }
        let mut c = setup("icons");
        fs::write(c.dir.join("m.pdf"), b"%").unwrap();
        c.reload().unwrap();
        let row = c.rows().into_iter().find(|r| r.name == "m.pdf").unwrap();
        assert_eq!((row.glyph.as_str(), row.role), pdf, "rows use the map");
    }

    #[test]
    fn counts_skip_other_devices_and_links() {
        let c = setup("count-dev");
        let dir = c.dir.clone();
        fs::create_dir(dir.join("mnt")).unwrap();
        fs::write(dir.join("mnt/x"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.join("raw-exports"), dir.join("link")).unwrap();
        let fd = DirFd::open(&dir).unwrap();
        let entries: Vec<_> = fd
            .list()
            .unwrap()
            .into_iter()
            .map(crate::model::Entry::from_dirent)
            .collect();
        let key = |n: &str| OsString::from(n);
        let all = subfolder_counts(&fd, &entries, |_, _| true);
        assert_eq!(all.get(&key("mnt")), Some(&1));
        assert!(!all.contains_key(&key("link")), "links aren't followed");
        // A dev-mismatch seam: pretend "mnt" is a mount point.
        let mnt_ino = rustix::fs::fstat(fd.open_dir_nofollow("mnt".as_ref()).unwrap().as_fd())
            .unwrap()
            .st_ino;
        let split = subfolder_counts(&fd, &entries, |_, child| {
            rustix::fs::fstat(child.as_fd()).unwrap().st_ino != mnt_ino
        });
        assert!(!split.contains_key(&key("mnt")), "other device stays blank");
        assert_eq!(split.get(&key("raw-exports")), Some(&0));
    }

    #[test]
    fn the_watch_notice_uses_the_info_glyph_not_the_check() {
        assert_eq!(toast_glyph("info"), "󰋽");
        assert_eq!(toast_glyph(""), "󰄬");
        let glyphs = ["", "info", "warning", "danger"].map(toast_glyph);
        for (i, g) in glyphs.iter().enumerate() {
            assert!(!glyphs[i + 1..].contains(g));
        }
    }

    #[test]
    fn a_drop_onto_its_own_folder_says_nothing_was_copied() {
        assert_eq!(drop_notice(2, 0, 0), None);
        assert_eq!(
            drop_notice(2, 1, 0),
            None,
            "partial already-here stays quiet"
        );
        assert_eq!(drop_notice(0, 3, 0).unwrap().0, "Nothing to copy");
        let self_only = drop_notice(0, 0, 1).unwrap();
        assert_eq!(self_only.0, "Can't copy a folder into itself");
        assert!(self_only.1.is_empty());
        let both = drop_notice(0, 2, 1).unwrap();
        assert_eq!(both.0, "Nothing to copy");
        assert_eq!(
            both.1,
            [
                "2 items already in this folder",
                "Can't copy a folder into itself"
            ]
        );
        assert_eq!(
            drop_notice(1, 0, 1).unwrap().0,
            "Can't copy a folder into itself",
            "a self-drop is mentioned even when other items copy"
        );
        assert_eq!(drop_notice(1, 2, 0), None);
    }

    #[test]
    fn a_hung_drop_toasts_at_two_seconds_and_auto_cancels_at_fifteen() {
        let t0 = std::time::Instant::now();
        let mut wait = None;
        assert_eq!(tick_held_drop(&mut wait, true, t0), DropWaitTick::Hold);
        assert_eq!(
            tick_held_drop(
                &mut wait,
                true,
                t0 + DROP_WAIT_TOAST - Duration::from_millis(1)
            ),
            DropWaitTick::Hold
        );
        assert_eq!(
            tick_held_drop(&mut wait, true, t0 + DROP_WAIT_TOAST),
            DropWaitTick::Toast
        );
        assert_eq!(
            tick_held_drop(&mut wait, true, t0 + DROP_WAIT_TOAST),
            DropWaitTick::Hold,
            "the 2s toast is shown once"
        );
        assert_eq!(
            tick_held_drop(
                &mut wait,
                true,
                t0 + DROP_WAIT_LIMIT - Duration::from_millis(1)
            ),
            DropWaitTick::Hold
        );
        assert_eq!(
            tick_held_drop(&mut wait, true, t0 + DROP_WAIT_LIMIT),
            DropWaitTick::AutoCancel
        );
    }

    #[test]
    fn a_hung_drop_auto_cancels_even_if_the_two_second_tick_was_missed() {
        let t0 = std::time::Instant::now();
        // The wait started at t0; the first observed tick is already at 15s.
        let mut wait = Some(DropWait::start(t0));
        assert_eq!(
            tick_held_drop(&mut wait, true, t0 + DROP_WAIT_LIMIT),
            DropWaitTick::AutoCancel
        );
    }

    #[test]
    fn cancelling_a_hung_drop_clears_the_queue_and_does_not_auto_cancel() {
        let t0 = std::time::Instant::now();
        let mut wait = Some(DropWait::start(t0));
        let mut dropped: Vec<DroppedPath> = vec![(PathBuf::from("/tmp/shot.png"), None)];
        assert_eq!(
            tick_held_drop(&mut wait, true, t0 + DROP_WAIT_TOAST),
            DropWaitTick::Toast
        );
        // The Cancel action: empty the queue and end the wait so a later
        // flush cannot complete the drop, and 15s does not speak for us.
        dropped.clear();
        assert_eq!(
            tick_held_drop(&mut wait, false, t0 + DROP_WAIT_TOAST),
            DropWaitTick::Clear
        );
        assert!(dropped.is_empty());
        assert!(wait.is_none());
        assert_eq!(
            tick_held_drop(&mut wait, false, t0 + DROP_WAIT_LIMIT),
            DropWaitTick::Hold,
            "a cancelled drop is not auto-cancelled later"
        );
    }

    #[test]
    fn a_hung_drop_that_proceeds_clears_the_wait_without_cancelling() {
        let t0 = std::time::Instant::now();
        let mut wait = None;
        tick_held_drop(&mut wait, true, t0 + DROP_WAIT_TOAST);
        assert_eq!(
            tick_held_drop(
                &mut wait,
                false,
                t0 + DROP_WAIT_TOAST + Duration::from_secs(1)
            ),
            DropWaitTick::Clear
        );
        assert!(wait.is_none());
        assert_eq!(
            tick_held_drop(&mut wait, false, t0 + DROP_WAIT_LIMIT),
            DropWaitTick::Hold
        );
    }

    #[test]
    fn hung_drop_copy_names_the_drop_destination() {
        assert_eq!(
            drop_wait_toast("raw-exports"),
            "Waiting to drop into raw-exports…"
        );
        assert!(drop_wait_toast("raw-exports").contains('…'));
        assert_eq!(
            drop_wait_cancelled("raw-exports"),
            "Cancelled the drop into raw-exports"
        );
        assert_eq!(DROP_WAIT_CANCEL, "Cancel");

        let open = PathBuf::from("/home/sky/Pictures");
        let nav = PathBuf::from("/home/sky/raw-exports");
        let mid_nav = vec![(PathBuf::from("/tmp/shot.png"), None)];
        assert_eq!(
            drop_wait_name(&mid_nav, &open, Some(&nav)),
            "raw-exports",
            "an unresolved dest names the folder the drop will land in"
        );
        let frozen = vec![(
            PathBuf::from("/tmp/shot.png"),
            Some(PathBuf::from("/home/sky/Downloads")),
        )];
        assert_eq!(
            drop_wait_name(&frozen, &open, Some(&nav)),
            "Downloads",
            "a frozen dest wins over the folder being opened"
        );
        assert_eq!(
            drop_wait_name(&frozen, &open, None),
            "Downloads",
            "a dialog-held drop names its frozen destination"
        );
        assert_eq!(
            drop_wait_name(&mid_nav, &open, None),
            "Pictures",
            "an unresolved drop with no navigation names the open folder"
        );
    }

    #[test]
    fn a_just_deleted_folder_does_not_warn_that_live_refresh_is_unavailable() {
        let dir = std::env::temp_dir().join(format!("robin-watch-gone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(
            watch_warns_on_failure(&dir),
            "a folder that is still here still warns"
        );
        fs::remove_dir(&dir).unwrap();
        assert!(
            !watch_warns_on_failure(&dir),
            "just deleted: walk up quietly"
        );
        fs::write(&dir, b"x").unwrap();
        assert!(
            !watch_warns_on_failure(&dir),
            "replaced by a file: also gone as a folder"
        );
        fs::remove_file(&dir).unwrap();
    }

    #[test]
    fn an_ancestor_replaced_by_a_file_does_not_warn_that_live_refresh_is_unavailable() {
        let root = std::env::temp_dir().join(format!("robin-watch-enotdir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let leaf = root.join("parent").join("leaf");
        fs::create_dir_all(&leaf).unwrap();
        assert!(
            watch_warns_on_failure(&leaf),
            "a folder that is still here still warns"
        );
        fs::remove_dir_all(root.join("parent")).unwrap();
        fs::write(root.join("parent"), b"x").unwrap();
        assert!(
            !watch_warns_on_failure(&leaf),
            "ENOTDIR from a file in the path: walk up quietly, like is_gone"
        );
        fs::remove_file(root.join("parent")).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn navigation_keeps_the_old_folder_until_its_read_lands() {
        let mut c = setup("nav-async");
        let old = c.dir.clone();
        let ticket = c.begin_navigate(old.join("raw-exports"));
        assert_eq!(c.dir, old, "no switch before the read lands");
        assert_eq!(c.listing.entries().len(), 3, "old listing still shown");
        assert!(c.begin_refresh().is_none(), "a reread can't cancel it");
        assert!(matches!(
            c.land(ticket.perform()),
            Landed::Shown { moved: true }
        ));
        assert_eq!(c.dir, old.join("raw-exports"));
        assert!(c.listing.entries().is_empty());
        assert!(c.idle());
    }

    #[test]
    fn a_slow_navigation_shows_its_target_after_150ms() {
        let mut c = setup("nav-slow");
        let old = c.dir.clone();
        let t0 = std::time::Instant::now();
        let ticket = c.begin_navigate_at(old.join("raw-exports"), t0);
        let g = ticket.gen;
        assert!(!c.tick_nav(g, t0 + Duration::from_millis(149)));
        assert_eq!(c.crumb_dir(), old, "a quick read never moves the crumb");
        assert!(!c.nav_pending());
        assert!(c.tick_nav(g, t0 + NAV_PENDING_AFTER));
        assert!(!c.tick_nav(g, t0 + Duration::from_millis(400)), "once");
        assert_eq!(c.crumb_dir(), old.join("raw-exports"));
        assert_eq!(c.dir, old, "listing not swapped yet");
        assert!(c.nav_pending());
        c.land(ticket.perform());
        assert!(!c.nav_pending(), "bar clears when the listing swaps in");
        assert_eq!(c.crumb_dir(), c.dir);
    }

    #[test]
    fn a_failed_slow_navigation_puts_the_crumb_back() {
        let mut c = setup("nav-slow-fail");
        let old = c.dir.clone();
        let t0 = std::time::Instant::now();
        let ticket = c.begin_navigate_at(old.join("missing"), t0);
        c.tick_nav(ticket.gen, t0 + NAV_PENDING_AFTER);
        assert_eq!(c.crumb_dir(), old.join("missing"));
        assert!(matches!(c.land(ticket.perform()), Landed::Failed(_)));
        assert_eq!(c.crumb_dir(), old);
        assert!(!c.nav_pending(), "bar clears on failure too");
    }

    #[test]
    fn a_superseding_navigation_retargets_the_crumb() {
        let mut c = setup("nav-retarget");
        let old = c.dir.clone();
        let t0 = std::time::Instant::now();
        let first = c.begin_navigate_at(old.join("raw-exports"), t0);
        c.tick_nav(first.gen, t0 + NAV_PENDING_AFTER);
        let up = old.parent().unwrap().to_path_buf();
        let second = c.begin_navigate_at(up.clone(), t0 + Duration::from_millis(200));
        assert_eq!(c.crumb_dir(), up, "retargeted at once");
        assert!(c.nav_pending());
        assert!(matches!(c.land(first.perform()), Landed::Stale));
        assert!(c.nav_pending(), "a stale result leaves the bar up");
        c.land(second.perform());
        assert!(!c.nav_pending());
        assert_eq!(c.dir, up);
    }

    #[test]
    fn a_superseded_navigations_timer_does_nothing() {
        let mut c = setup("nav-timer-stale");
        let old = c.dir.clone();
        let t0 = std::time::Instant::now();
        let first = c.begin_navigate_at(old.join("raw-exports"), t0);
        let second = c.begin_navigate_at(old.join("raw-exports"), t0 + Duration::from_millis(100));
        assert!(!c.tick_nav(first.gen, t0 + NAV_PENDING_AFTER), "old timer");
        assert!(!c.nav_pending());
        let g2 = second.gen;
        assert!(c.tick_nav(g2, t0 + Duration::from_millis(250)));
        c.land(second.perform());
        assert!(!c.tick_nav(g2, t0 + Duration::from_secs(1)), "landed");
        assert!(!c.nav_pending());
    }

    #[test]
    fn a_pending_navigation_blocks_paste_and_drops_onto_folders() {
        let mut c = setup("nav-block");
        let old = c.dir.clone();
        select(&mut c, "a.jpg");
        c.key("c", true, false);
        let t0 = std::time::Instant::now();
        let ticket = c.begin_navigate_at(old.parent().unwrap().to_path_buf(), t0);
        assert!(
            matches!(c.key("v", true, false), Action::Run(_)),
            "not yet pending"
        );
        c.tick_nav(ticket.gen, t0 + NAV_PENDING_AFTER);
        assert_eq!(c.key("v", true, false), Action::None);
        let rows = c.rows();
        let a = rows.iter().position(|r| r.name == "a.jpg").unwrap();
        let raw = rows.iter().position(|r| r.name == "raw-exports").unwrap();
        c.pointer(a, 0, 0, false, Mods::default());
        c.pointer(a, 1, raw as i32 - a as i32, true, Mods::default());
        assert!(!matches!(
            c.pointer(raw, 2, 0, true, Mods::default()),
            Action::Run(_)
        ));
        c.land(ticket.perform());
        assert!(matches!(c.key("v", true, false), Action::Run(_)));
    }

    #[test]
    fn a_drop_during_navigation_goes_where_the_read_lands() {
        for (target, lands_in) in [("raw-exports", "raw-exports"), ("missing", "")] {
            let mut c = setup(&format!("nav-drop-{target}"));
            let old = c.dir.clone();
            let src = old.parent().unwrap().to_path_buf();
            let paths: Vec<_> = ["x1", "x2", "x3"].map(|n| src.join(n)).into();
            for p in &paths {
                std::fs::write(p, b"x").unwrap();
            }
            let ticket = c.begin_navigate(old.join(target));
            assert!(c.nav_in_flight(), "even before the bar shows");
            let dropped: Vec<_> = paths.iter().map(|p| (p.clone(), None)).collect();
            c.land(ticket.perform());
            assert!(!c.nav_in_flight());
            let by_dest = group_drops(dropped, &c.dir);
            let want = if lands_in.is_empty() {
                old.clone()
            } else {
                old.join(lands_in)
            };
            assert_eq!(by_dest.len(), 1);
            assert_eq!(by_dest[0].0, want);
            let plan = ops::external_drop(&by_dest[0].1, &by_dest[0].0);
            let name = want.file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(plan.jobs[0].label(), format!("Copying 3 items to {name}"));
        }
    }

    #[test]
    fn a_drop_frozen_before_navigation_keeps_its_folder() {
        let by_dest = group_drops(
            vec![
                (PathBuf::from("/a/x"), Some(PathBuf::from("/old"))),
                (PathBuf::from("/a/y"), None),
            ],
            Path::new("/new"),
        );
        assert_eq!(by_dest[0].0, PathBuf::from("/old"));
        assert_eq!(by_dest[1].0, PathBuf::from("/new"));
    }

    #[test]
    fn drops_pending_when_a_folder_vanishes_keep_that_folder_not_the_parent() {
        let mut c = setup("drop-vanished");
        let parent = c.dir.clone();
        let gone = parent.join("raw-exports");
        let nav = c.begin_navigate(gone.clone());
        assert!(matches!(
            c.land(nav.perform()),
            Landed::Shown { moved: true }
        ));
        assert_eq!(&c.dir, &gone);

        let root = parent.parent().unwrap().to_path_buf();
        let paths: Vec<_> = ["dx", "dy"]
            .into_iter()
            .map(|n| {
                let p = root.join(n);
                fs::write(&p, b"x").unwrap();
                p
            })
            .collect();
        // One drop frozen to the open folder, one still open as during a
        // mid-navigation wait that has not flushed yet.
        let dropped = vec![
            (paths[0].clone(), Some(gone.clone())),
            (paths[1].clone(), None),
        ];

        fs::remove_dir(&gone).unwrap();
        let ticket = c.begin_refresh().expect("idle after nav");
        let read = ticket.perform();
        assert!(
            refresh_walks_up(&read, &c.dir),
            "the refresh walked up from the vanished folder"
        );

        // Resolve against the vanishing folder *before* land, matching
        // landed()'s flush-first order. Both drops must keep `gone`.
        let before = group_drops(dropped.clone(), &c.dir);
        assert_eq!(before.len(), 1, "{before:?}");
        assert_eq!(before[0].0, gone);
        assert_eq!(before[0].1.len(), 2);
        let plan = ops::external_drop(&before[0].1, &before[0].0);
        assert_eq!(plan.jobs.len(), 1);
        assert_eq!(plan.jobs[0].dest, gone, "intended target, not the parent");

        // Grouping after land would redirect the open drop into the parent.
        assert!(matches!(c.land(read), Landed::Shown { moved: true }));
        assert_eq!(&c.dir, &parent);
        let after = group_drops(dropped, &c.dir);
        let open_dest = after
            .iter()
            .find(|(_, ps)| ps.iter().any(|p| p == &paths[1]))
            .map(|(d, _)| d.clone());
        assert_eq!(
            open_dest,
            Some(parent.clone()),
            "post-walk-up grouping is what flush-first avoids"
        );
        // A successful navigation also moves dir, but must not flush-first:
        // mid-nav drops wait and take wherever that read lands.
        let elsewhere = parent.join("raw-exports");
        let nav_read = ReadResult {
            gen: 0,
            kind: ReadKind::Navigate,
            result: Ok((
                elsewhere.clone(),
                Snapshot {
                    entries: Vec::new(),
                    counts: Default::default(),
                    counts_ready: false,
                },
            )),
            trash: None,
        };
        assert!(!refresh_walks_up(&nav_read, &parent));
        assert!(refresh_walks_up(
            &ReadResult {
                gen: 0,
                kind: ReadKind::Refresh,
                result: Ok((
                    parent.clone(),
                    Snapshot {
                        entries: Vec::new(),
                        counts: Default::default(),
                        counts_ready: false,
                    },
                )),
                trash: None,
            },
            &elsewhere
        ));
    }

    #[test]
    fn row_drags_are_blocked_while_a_navigation_is_pending() {
        let mut c = setup("nav-drag");
        let t0 = std::time::Instant::now();
        let ticket = c.begin_navigate_at(c.dir.join("raw-exports"), t0);
        c.tick_nav(ticket.gen, t0 + NAV_PENDING_AFTER);
        let none = Mods::default();
        c.pointer(1, 0, 0, false, none);
        c.pointer(1, 1, 5, true, none); // past the rows: empty background
        assert_eq!(c.drag_label().unwrap().0, "Wait for the folder to open");
        c.pointer(1, 1, -1, true, none); // over raw-exports
        assert!(c.rows().iter().all(|r| !r.drop));
        assert_eq!(c.pointer(1, 2, 5, true, none), Action::Redraw, "no job");
        assert!(c.drag.is_none());
    }

    #[test]
    fn a_failed_navigation_queues_a_reread_of_the_old_folder() {
        let mut c = setup("nav-reread");
        let ticket = c.begin_navigate(c.dir.join("missing"));
        assert!(!c.take_refresh_due());
        c.land(ticket.perform());
        assert!(c.take_refresh_due());
        assert!(!c.take_refresh_due(), "once");
        let ticket = c.begin_refresh().expect("nothing in flight");
        assert_eq!(ticket.dir, c.dir);
    }

    #[test]
    fn an_unreadable_startup_folder_shows_why_not_empty() {
        use std::os::unix::fs::PermissionsExt;
        let mut c = setup("start-denied");
        let locked = c.dir.join("raw-exports");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&locked).is_ok() {
            return; // running as root
        }
        let mut s = Controller::new(locked.clone(), c.env.clone());
        s.loaded = false;
        let t = s.begin_refresh().unwrap();
        let Landed::Failed(e) = s.land(t.perform()) else {
            panic!("EACCES should fail")
        };
        assert!(e.is_denied());
        assert_eq!(s.unreadable, Some(true));
        assert_eq!(s.dir, locked, "no fallback on EACCES");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let t = s.begin_refresh().unwrap();
        assert!(matches!(s.land(t.perform()), Landed::Shown { .. }));
        assert_eq!(s.unreadable, None, "a later read clears it");
        c.dir = locked;
    }

    #[test]
    fn the_denied_startup_state_replaces_the_error_toast() {
        let mut c = setup("start-denied-toast");
        assert!(c.toasts_failure(ReadKind::Refresh));
        c.unreadable = Some(true);
        assert!(!c.toasts_failure(ReadKind::Refresh), "the state says it");
        assert_eq!(
            c.status_left(),
            "",
            "no item count for a folder it can't read"
        );
        assert!(
            c.toasts_failure(ReadKind::Navigate),
            "a failed navigation still toasts"
        );
    }

    #[test]
    fn a_toast_without_details_has_no_divider() {
        assert!(!detail_rows(&[], false, false).has_details());
        assert!(!detail_rows(&[], true, true).has_details());
        assert!(detail_rows(&["one".into()], false, false).has_details());
        assert!(detail_rows(&["pinned".into()], true, false).has_details());
    }

    #[test]
    fn a_superseded_read_is_dropped() {
        let mut c = setup("nav-stale");
        let old = c.dir.clone();
        let first = c.begin_navigate(old.join("raw-exports"));
        let second = c.begin_navigate(old.parent().unwrap().to_path_buf());
        assert!(matches!(c.land(first.perform()), Landed::Stale));
        assert_eq!(c.dir, old, "the stale folder never shows");
        assert!(!c.idle());
        assert!(matches!(
            c.land(second.perform()),
            Landed::Shown { moved: true }
        ));
        assert_eq!(&c.dir, old.parent().unwrap());
        // A reread overtaken by a navigation is dropped too.
        let reread = c.begin_refresh().unwrap();
        let nav = c.begin_navigate(old.clone());
        assert!(matches!(c.land(reread.perform()), Landed::Stale));
        assert!(matches!(
            c.land(nav.perform()),
            Landed::Shown { moved: true }
        ));
        assert_eq!(c.dir, old);
    }

    #[test]
    fn a_failed_navigation_stays_put_and_never_falls_back() {
        let mut c = setup("nav-fail");
        let old = c.dir.clone();
        let ticket = c.begin_navigate(old.join("missing").join("deeper"));
        let Landed::Failed(e) = c.land(ticket.perform()) else {
            panic!("navigating to a missing folder should fail")
        };
        assert!(e.is_gone());
        assert_eq!(c.dir, old);
        assert_eq!(c.listing.entries().len(), 3);
        assert!(c.idle());
    }

    #[test]
    fn a_worker_reread_walks_up_only_when_gone() {
        let mut c = setup("reread-gone");
        let sub = c.dir.join("raw-exports");
        let nav = c.begin_navigate(sub.clone());
        c.land(nav.perform());
        let ticket = c.begin_refresh().unwrap();
        fs::remove_dir(&sub).unwrap();
        assert!(matches!(
            c.land(ticket.perform()),
            Landed::Shown { moved: true }
        ));
        assert_eq!(&c.dir, sub.parent().unwrap(), "fell back on the worker");
        let ticket = c.begin_refresh().unwrap();
        assert!(matches!(c.land(ticket.perform()), Landed::Unchanged));
    }

    #[test]
    fn startup_shows_loading_until_the_first_read_lands() {
        let mut c = setup("startup");
        c.loaded = false;
        let ticket = c.begin_refresh().unwrap();
        assert!(!c.loaded);
        assert!(matches!(
            c.land(ticket.perform()),
            Landed::Shown { moved: false }
        ));
        assert!(c.loaded);
    }

    #[test]
    fn a_reread_error_other_than_gone_keeps_the_folder() {
        let mut c = setup("refresh-error");
        let dir = c.dir.clone();
        let denied = Error::io(&dir, std::io::Error::from_raw_os_error(libc::EACCES));
        assert!(!denied.is_gone());
        let read = ReadResult {
            gen: c.ticket(dir.clone(), ReadKind::Refresh).gen,
            kind: ReadKind::Refresh,
            result: Err(denied),
            trash: None,
        };
        assert!(matches!(c.land(read), Landed::Failed(_)));
        assert_eq!(c.dir, dir, "no jump to the parent on EACCES");
        assert!(!c.listing.entries().is_empty(), "old listing kept");
        let gone = Error::io(&dir, std::io::Error::from_raw_os_error(libc::ENOTDIR));
        assert!(gone.is_gone());
        assert!(Error::io(&dir, std::io::Error::from_raw_os_error(libc::ENOENT)).is_gone());
    }

    /// `cargo test --release -- --ignored --nocapture big_folder`
    #[test]
    #[ignore]
    fn big_folder_reread_timing() {
        let c = setup("big");
        for i in 0..100_000 {
            fs::write(c.dir.join(format!("f{i:06}.jpg")), b"").unwrap();
        }
        let mut c = c;
        let big = c.dir.clone();
        c.dir = big.parent().unwrap().to_path_buf();
        c.reload().unwrap();
        let ticket = c.begin_navigate(big);
        let t = std::time::Instant::now();
        let done = ticket.perform();
        let read = t.elapsed();
        let t = std::time::Instant::now();
        assert!(matches!(c.land(done), Landed::Shown { moved: true }));
        let apply = t.elapsed();
        let t = std::time::Instant::now();
        let rows = c.rows();
        let rows_t = t.elapsed();
        eprintln!(
            "100k: read+stat (worker) {read:?}, sort/apply (UI) {apply:?}, rows (UI) {rows_t:?}, {} rows",
            rows.len()
        );
        fs::remove_dir_all(c.dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn folders_show_item_counts_and_files_a_type_name() {
        let mut c = setup("counts");
        for n in ["1.raw", "2.raw", ".hidden"] {
            fs::write(c.dir.join("raw-exports").join(n), b"x").unwrap();
        }
        fs::write(c.dir.join("notes.md"), b"#").unwrap();
        fs::write(c.dir.join("blob.xyz"), b"?").unwrap();
        c.reload().unwrap();
        let rows = c.rows();
        let get = |n: &str| rows.iter().find(|r| r.name == n).unwrap().clone();
        assert_eq!(get("raw-exports").size, "3 items");
        assert_eq!(get("raw-exports").kind, "Folder");
        assert_eq!(get("a.jpg").kind, "JPEG image");
        assert_eq!(get("notes.md").kind, "Markdown");
        assert_eq!(get("blob.xyz").kind, "XYZ file");
        fs::write(c.dir.join("raw-exports/3.raw"), b"x").unwrap();
        c.refresh().unwrap();
        assert_eq!(c.rows()[0].size, "4 items", "counts are retaken on refresh");
    }

    #[test]
    fn a_listing_shows_entries_before_counts_without_flashing_zero() {
        let mut c = setup("lazy-counts");
        let inner = c.dir.join("raw-exports");
        fs::create_dir_all(inner.join("shots")).unwrap();
        let ticket = c.begin_navigate(inner);
        let (read, follow) = ticket.perform_listing();
        assert!(matches!(c.land(read), Landed::Shown { moved: true }));
        let rows = c.rows();
        let shots = rows.iter().find(|r| r.name == "shots").unwrap();
        assert_eq!(shots.size, "", "blank until the count pass, not 0");
        let (gen, dir, entries) = follow.expect("count pass");
        let counts = count_subfolders(&dir, &entries).expect("still there");
        assert!(c.apply_counts(gen, &dir, counts));
        assert_eq!(
            c.rows().iter().find(|r| r.name == "shots").unwrap().size,
            "0 items",
            "an empty folder is counted only once the pass lands"
        );
    }

    #[test]
    fn a_reread_keeps_folder_counts_until_the_second_pass() {
        let mut c = setup("lazy-counts-keep");
        for n in ["1.raw", "2.raw", "3.raw"] {
            fs::write(c.dir.join("raw-exports").join(n), b"x").unwrap();
        }
        c.reload().unwrap();
        assert_eq!(
            c.rows()
                .iter()
                .find(|r| r.name == "raw-exports")
                .unwrap()
                .size,
            "3 items"
        );
        let ticket = c.begin_refresh().unwrap();
        let (read, follow) = ticket.perform_listing();
        assert!(
            matches!(
                c.land(read),
                Landed::Unchanged | Landed::Shown { moved: false }
            ),
            "entries are already on screen"
        );
        assert_eq!(
            c.rows()
                .iter()
                .find(|r| r.name == "raw-exports")
                .unwrap()
                .size,
            "3 items",
            "pending counts must not blank a reread"
        );
        assert!(follow.is_some());
    }

    #[test]
    fn rows_can_be_built_in_chunks_without_dropping_selection() {
        let mut c = setup("row-chunks");
        for n in ["c.jpg", "d.jpg", "e.jpg", "f.jpg"] {
            fs::write(c.dir.join(n), b"x").unwrap();
        }
        c.reload().unwrap();
        c.listing.select_only("d.jpg".into());
        c.listing.toggle("f.jpg".into());
        let view = c.listing.view();
        let all = c.rows_range(&view, 0, view.len());
        assert_eq!(all, c.rows());
        let mut acc = Vec::new();
        let mut start = 0;
        while start < view.len() {
            let end = (start + 2).min(view.len());
            acc.extend(c.rows_range(&view, start, end));
            start = end;
        }
        assert_eq!(acc, all);
        let selected: Vec<_> = all
            .iter()
            .filter(|r| r.selected)
            .map(|r| r.name.to_string())
            .collect();
        assert_eq!(selected, ["d.jpg", "f.jpg"]);
    }

    #[test]
    fn a_same_folder_rebuild_keeps_rows_past_the_first_chunk() {
        let n = ROW_CHUNK + 200;
        let mut shown: Vec<u32> = (0..n as u32).collect();
        let first: Vec<u32> = (1_000..1_000 + ROW_CHUNK as u32).collect();
        merge_shown(&mut shown, 0, first, n, false);
        assert_eq!(
            shown.len(),
            n,
            "a same-folder restart must not drop the tail"
        );
        assert_eq!(shown[0], 1_000);
        assert_eq!(shown[ROW_CHUNK - 1], 1_000 + ROW_CHUNK as u32 - 1);
        assert_eq!(shown[ROW_CHUNK], ROW_CHUNK as u32, "old tail stays");
        assert_eq!(shown[n - 1], n as u32 - 1);
        let second: Vec<u32> = (2_000..2_000 + 200).collect();
        merge_shown(&mut shown, ROW_CHUNK, second, n, true);
        assert_eq!(shown.len(), n);
        assert_eq!(shown[ROW_CHUNK], 2_000);
        assert_eq!(shown[n - 1], 2_199);

        // A shorter listing must not shrink until the rebuild completes.
        let mut shown: Vec<u32> = (0..n as u32).collect();
        let shorter = ROW_CHUNK + 50;
        merge_shown(
            &mut shown,
            0,
            (0..ROW_CHUNK as u32).collect(),
            shorter,
            false,
        );
        assert_eq!(shown.len(), n, "don't shrink mid-rebuild");
        merge_shown(
            &mut shown,
            ROW_CHUNK,
            (ROW_CHUNK as u32..shorter as u32).collect(),
            shorter,
            true,
        );
        assert_eq!(shown.len(), shorter);
    }

    #[test]
    fn changing_tile_size_changes_the_rows_key() {
        let mut c = setup("tile-key");
        let before = rows_key(&c, 80);
        assert_eq!(c.step_tile(1), Action::Redraw);
        assert_ne!(
            rows_key(&c, 80),
            before,
            "S/M/L must invalidate a finished grid"
        );
        assert_eq!(c.step_tile(-1), Action::Redraw);
        assert_eq!(rows_key(&c, 80), before);
    }

    #[test]
    fn pictures_are_turned_and_shrunk_before_they_reach_the_ui() {
        let img = image::RgbaImage::from_pixel(400, 100, image::Rgba([9, 8, 7, 255]));
        let px = prepare(&img, 1, 4096);
        assert_eq!((px.width(), px.height()), (100, 400));
        let px = prepare(&img, 2, 200);
        assert_eq!((px.width(), px.height()), (200, 50));
        let px = prepare(&img, 3, 200);
        assert_eq!((px.width(), px.height()), (50, 200));
    }

    #[test]
    fn closing_the_viewer_strands_its_decodes_and_frees_their_slots() {
        let mut pics = Pics::default();
        let (old, _) = pics.decodes.request(PathBuf::from("/a.jpg")).unwrap();
        pics.decodes.request(PathBuf::from("/b.jpg")).unwrap();
        assert!(
            pics.decodes.request(PathBuf::from("/c.jpg")).is_none(),
            "c waits"
        );
        pics.want = Some("/c.jpg".into());
        let gen = pics.gen;
        pics.close();
        assert_ne!(pics.gen, gen, "tiles and turns from before land stale");
        assert!(pics.want.is_none());
        let (wanted, next) = pics.decodes.finish(old);
        assert!(!wanted && next.is_none(), "c was dropped with the viewer");
        // A reopen gets a fresh ticket the stale one can't match.
        let (new, _) = pics.decodes.request(PathBuf::from("/a.jpg")).unwrap();
        assert_ne!(new, old);
        assert!(pics.decodes.is_latest(new));
    }

    #[test]
    fn a_resize_pulls_the_pan_back_inside_the_picture() {
        let mut c = setup("viewer-resize");
        select(&mut c, "a.jpg");
        c.key(keys::RETURN, false, false);
        c.view_geom.set(((1000.0, 800.0), (500.0, 400.0)));
        let v = c.viewer.as_mut().unwrap();
        v.zoom = crate::viewer::Zoom::Scale(1.0);
        v.pan_by((-400.0, -400.0), (1000.0, 800.0), (500.0, 400.0));
        assert_eq!(v.pan, (-250.0, -200.0));
        assert_eq!(c.viewer_resized((900.0, 700.0)), Action::Redraw);
        assert_eq!(c.viewer.as_ref().unwrap().pan, (-50.0, -50.0));
        assert_eq!(
            c.viewer_resized((900.0, 700.0)),
            Action::None,
            "already inside"
        );
    }

    #[test]
    fn the_info_panel_takes_width_only_where_it_docks() {
        let mut c = setup("viewer-info-dock");
        select(&mut c, "a.jpg");
        c.key(keys::RETURN, false, false);
        c.view_geom.set(((1000.0, 800.0), (0.0, 0.0)));
        c.viewer.as_mut().unwrap().info = true;
        c.viewer_resized((1280.0, 800.0));
        assert_eq!(c.view_geom.get().1, (948.0, 800.0), "docked beside");
        c.viewer_resized((719.0, 500.0));
        assert_eq!(c.view_geom.get().1, (719.0, 500.0), "floats over");
        c.viewer.as_mut().unwrap().info = false;
        c.viewer_resized((1280.0, 800.0));
        assert_eq!(c.view_geom.get().1, (1280.0, 800.0), "closed");
    }

    #[test]
    fn launched_apps_lead_their_own_session() {
        let mut cmd = std::process::Command::new("sh");
        // $$ is the shell's pid; a session leader's sid equals it.
        cmd.args(["-c", "test \"$(ps -o sid= -p $$ | tr -d ' ')\" = \"$$\""]);
        let status = own_session(&mut cmd).status().unwrap();
        assert!(status.success());
    }

    #[test]
    fn a_listing_mid_eject_keeps_the_locked_drives_rows_together() {
        use crate::devices::{DeviceBackend, FakeDevices, FakeDrive, Passphrase};
        let root = std::env::temp_dir().join(format!("robin-mid-eject-{}", std::process::id()));
        let fake = FakeDevices::new();
        fake.plug(FakeDrive::encrypted(
            "sda1",
            "SANDISK",
            1 << 30,
            &root.join("SANDISK"),
            "pass",
        ));
        let mut backup = FakeDrive::stick("sda2", "BACKUP", 1 << 30, &root.join("BACKUP"));
        backup.drive.drive = "sda1-drive".into();
        fake.plug(backup);
        let clear = fake.unlock("sda1", &Passphrase::new("pass")).unwrap();
        fake.mount(&clear).unwrap();
        fake.mount("sda2").unwrap();
        let prev = fake.drives().unwrap();
        let ejecting = vec![clear.clone(), "sda2".to_string()];
        // Both unmounted and SANDISK locked; the power-off hasn't run.
        fake.unmount(&clear, false).unwrap();
        fake.unmount("sda2", false).unwrap();
        fake.lock("sda1").unwrap();
        let mut now = fake.drives().unwrap();
        let locking = mid_eject(&prev, &mut now, &ejecting);
        assert_eq!(locking, ["sda1"]);
        let shown: Vec<&str> = now
            .iter()
            .filter(|d| !locking.contains(&d.id))
            .map(|d| d.id.as_str())
            .collect();
        assert_eq!(shown.len(), 2, "{shown:?}");
        assert!(shown.contains(&"sda1-clear") && shown.contains(&"sda2"));
        assert!(now.iter().all(|d| d.mounted().is_none()));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn eject_blockers_name_our_own_job_on_the_drive() {
        use crate::ops::{Job, JobKind};
        let on = |p: &Path| p.starts_with("/run/media/sky/SANDISK");
        let names = |n: &[&str]| n.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        let to = Job::new(
            JobKind::Copy,
            Path::new("/home/sky/Pictures"),
            names(&["a.jpg", "b.jpg", "c.jpg"]),
            Path::new("/run/media/sky/SANDISK/photos"),
        );
        assert_eq!(
            blocker_label(&to, "SANDISK", on).as_deref(),
            Some("Copying 3 items to SANDISK")
        );
        let from = Job::new(
            JobKind::Move,
            Path::new("/run/media/sky/SANDISK"),
            names(&["a.jpg"]),
            Path::new("/home/sky"),
        );
        assert_eq!(
            blocker_label(&from, "SANDISK", on).as_deref(),
            Some("Moving 1 item from SANDISK")
        );
        let elsewhere = Job::new(
            JobKind::Copy,
            Path::new("/home/sky"),
            names(&["a.jpg"]),
            Path::new("/home/sky/Pictures"),
        );
        assert_eq!(blocker_label(&elsewhere, "SANDISK", on), None);
    }

    #[test]
    fn device_toasts_read_as_designed() {
        let d = crate::devices::FakeDrive::stick(
            "sda1",
            "SANDISK",
            29_800_000_000,
            Path::new("/run/media/sky/SANDISK"),
        )
        .drive;
        assert_eq!(connected_text(&d), "SANDISK connected · 29.8 GB");
        assert_eq!(
            in_use_text("SANDISK", Some("vlc")),
            "SANDISK is in use by vlc"
        );
        assert_eq!(
            in_use_text("SANDISK", None),
            "SANDISK is in use by another program"
        );
        let job = crate::ops::Job::new(
            crate::ops::JobKind::Copy,
            Path::new("/home/sky"),
            (0..8).map(|i| format!("{i}.jpg").into()).collect(),
            Path::new("/run/media/sky/SANDISK"),
        );
        assert_eq!(
            yanked_text("SANDISK", &job, 3),
            "SANDISK was removed: copied 3 of 8 items"
        );
    }

    #[test]
    fn copy_preflight_explains_space_and_fat32() {
        use crate::devices::Preflight;
        let (tone, text, detail) = preflight_toast(
            "SANDISK",
            &Preflight::NoSpace {
                need: 7_000_000_000,
                free: 6_000_000_000,
            },
        );
        assert_eq!(tone, "danger");
        assert_eq!(
            text,
            "Not enough space on SANDISK: 7.0 GB needed, 6.0 GB free"
        );
        assert!(
            detail.len() == 1 && detail[0].contains("count in full"),
            "{detail:?}"
        );
        let one = Preflight::TooBig(vec![("holo.img".into(), 5_000_000_000)]);
        let (tone, text, detail) = preflight_toast("SANDISK", &one);
        assert_eq!(tone, "warning");
        assert_eq!(text, "holo.img is too big for SANDISK");
        assert_eq!(
            detail,
            [
                "SANDISK is FAT32: files must be under 4 GB. Nothing was copied.",
                "holo.img — 5.0 GB"
            ]
        );
        let two = Preflight::TooBig(vec![("a".into(), 5 << 30), ("b".into(), 6 << 30)]);
        let (_, text, detail) = preflight_toast("SANDISK", &two);
        assert_eq!(text, "2 files are too big for SANDISK");
        assert_eq!(detail.len(), 3, "the FAT32 line, then every file");
    }

    #[test]
    fn a_gone_drive_holds_its_state_until_something_else_opens() {
        let mut c = setup("gone-drive");
        let pics = c.dir.clone();
        c.device_gone(Gone {
            name: "SANDISK".into(),
            mount: pics.clone(),
            removed: false,
            drive: Some("sda1".into()),
            waiting: false,
            kind: crate::devices::Kind::Drive,
        });
        assert_eq!(pane_state(&c), "unmounted");
        assert!(c.begin_refresh().is_none(), "no reread walks up from it");
        c.gone.as_mut().unwrap().removed = true;
        assert_eq!(pane_state(&c), "ejected");
        go(&mut c, pics.join("raw-exports"));
        assert!(c.gone.is_none());
        assert_ne!(pane_state(&c), "ejected");
    }

    #[test]
    fn a_copy_onto_partition_b_blocks_ejecting_partition_a() {
        use crate::devices::{partitions, DeviceBackend, FakeDevices, FakeDrive};
        let root = std::env::temp_dir().join(format!("robin-parts-{}", std::process::id()));
        let fake = FakeDevices::new();
        for (id, label) in [("sdc1", "PART-A"), ("sdc2", "PART-B")] {
            let mut p = FakeDrive::stick(id, label, 16 << 30, &root.join(label));
            p.drive.drive = "stick-drive".into();
            fake.plug(p);
            fake.mount(id).unwrap();
        }
        let all = fake.drives().unwrap();
        let a_row = all.iter().find(|d| d.id == "sdc1").unwrap();
        let parts: Vec<_> = partitions(&all, a_row).into_iter().cloned().collect();
        let copy = crate::ops::Job::new(
            crate::ops::JobKind::Copy,
            Path::new("/home/sky/Pictures"),
            ["a.jpg", "b.jpg", "c.jpg"]
                .map(std::ffi::OsString::from)
                .to_vec(),
            &root.join("PART-B/photos"),
        );
        assert_eq!(
            parts_blocker(&parts, &[&copy]).as_deref(),
            Some("Copying 3 items to PART-B"),
            "the busy toast names the partition being copied to"
        );
        assert_eq!(
            parts_blocker(std::slice::from_ref(a_row), &[&copy]),
            None,
            "A alone knows nothing of B's copy"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_unplug_toast_names_every_partition() {
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(unplug_text(&n(&["SANDISK"])), "SANDISK can be unplugged");
        assert_eq!(
            unplug_text(&n(&["SANDISK", "BACKUP"])),
            "SANDISK and BACKUP can be unplugged"
        );
        assert_eq!(
            unplug_text(&n(&["A", "B", "C"])),
            "A, B and C can be unplugged"
        );
    }

    #[test]
    fn one_removed_toast_names_every_partition() {
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            removed_text(&n(&["SANDISK"])),
            "SANDISK was removed without being ejected"
        );
        assert_eq!(
            removed_text(&n(&["SANDISK", "BACKUP"])),
            "SANDISK and BACKUP were removed without being ejected"
        );
        assert_eq!(
            removed_text(&n(&["A", "B", "C"])),
            "A, B and C were removed without being ejected"
        );
    }

    /// A controller with a mounted, allowed Pixel 8 whose internal
    /// storage holds `DCIM/a.jpg`, pacing its listings by `delay`.
    fn on_phone(label: &str, delay: Option<std::time::Duration>) -> (Controller, PathBuf) {
        let mut c = setup(label);
        let root = c.env.home.clone().unwrap();
        let fake = crate::devices::FakeDevices::new();
        let mut p = crate::devices::FakeDrive::phone(
            "pixel",
            "Pixel 8",
            &root.join("gvfs/mtp:host=Google_Pixel_8_X"),
        );
        p.list_delay = delay;
        fake.plug(p);
        let at = crate::devices::DeviceBackend::mount(fake.as_ref(), "pixel").unwrap();
        let dcim = at.join("Internal shared storage/DCIM");
        fs::create_dir_all(dcim.join("Camera")).unwrap();
        fs::write(dcim.join("a.jpg"), b"a").unwrap();
        c.devices = crate::devices::DeviceBackend::drives(fake.as_ref()).unwrap();
        c.pacer = Some(fake);
        (c, at)
    }

    #[test]
    fn a_phone_top_folder_refuses_deletes_and_new_folders_with_the_reason() {
        let (mut c, at) = on_phone("phone-top", None);
        go(&mut c, at.clone());
        c.listing.select_only("Internal shared storage".into());
        assert_eq!(
            c.remove(false),
            Action::Refuse("Pixel 8's storages can't be deleted".into())
        );
        assert_eq!(
            c.new_folder(),
            Action::Refuse("Files can only go inside a storage on Pixel 8".into())
        );
        let pics = c.env.home.clone().unwrap().join("Pictures");
        let copy = Job::new(JobKind::Copy, &pics, vec!["a.jpg".into()], &at);
        assert_eq!(
            job_refusal(&c, &copy).as_deref(),
            Some("Files can only go inside a storage on Pixel 8")
        );
        let inside = at.join("Internal shared storage/DCIM");
        let ok = Job::new(JobKind::Copy, &pics, vec!["a.jpg".into()], &inside);
        assert_eq!(job_refusal(&c, &ok), None, "inside a storage is fine");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn deleting_on_a_phone_says_it_has_no_trash() {
        let (mut c, at) = on_phone("phone-trash", None);
        go(&mut c, at.join("Internal shared storage/DCIM"));
        c.listing.select_only("a.jpg".into());
        assert!(
            matches!(c.remove(false), Action::Open(Dialog::TrashNo(_))),
            "never a trash on the phone"
        );
        assert_eq!(trash_no_title(&c), "This phone has no trash");
        assert_eq!(
            trash_no_note(&c),
            "Files deleted on Pixel 8 can't be recovered"
        );
        let pics = c.env.home.clone().unwrap().join("Pictures");
        go(&mut c, pics);
        assert_eq!(trash_no_title(&c), "This drive has no trash");
        assert_eq!(trash_no_note(&c), TRASH_NO_NOTE);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn deleting_on_a_drive_says_files_cant_be_recovered() {
        let mut c = setup("drive-trash");
        let root = c.env.home.clone().unwrap();
        let fake = crate::devices::FakeDevices::new();
        fake.plug(crate::devices::FakeDrive::stick(
            "sdb1",
            "SANDISK",
            29_800_000_000,
            &root.join("SANDISK"),
        ));
        let at = crate::devices::DeviceBackend::mount(fake.as_ref(), "sdb1").unwrap();
        fs::write(at.join("a.jpg"), b"a").unwrap();
        c.devices = crate::devices::DeviceBackend::drives(fake.as_ref()).unwrap();
        go(&mut c, at);
        c.listing.select_only("a.jpg".into());
        assert_eq!(trash_no_title(&c), "This drive has no trash");
        assert_eq!(
            trash_no_note(&c),
            "Files deleted on SANDISK can't be recovered"
        );
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_phone_folder_waits_off_the_ui_thread_and_is_never_counted() {
        let delay = std::time::Duration::from_millis(80);
        let (mut c, at) = on_phone("phone-slow", Some(delay));
        let dcim = at.join("Internal shared storage/DCIM");
        let t = std::time::Instant::now();
        let ticket = c.begin_navigate(dcim.clone());
        assert!(t.elapsed() < delay, "the UI thread only hands the read off");
        let t = std::time::Instant::now();
        let (read, follow) = ticket.perform_listing();
        assert!(t.elapsed() >= delay, "the worker waits on the phone");
        assert!(follow.is_none(), "no count pass over USB");
        c.land(read);
        assert_eq!(c.dir, dcim);
        assert!(c.counts.is_empty(), "Camera stays blank, never 0");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn new_folder_on_a_phone_is_made_off_the_ui_thread_then_selected() {
        let delay = std::time::Duration::from_millis(80);
        let (mut c, at) = on_phone("phone-mkdir", Some(delay));
        let dcim = at.join("Internal shared storage/DCIM");
        go(&mut c, dcim.clone());
        let t = std::time::Instant::now();
        let action = c.new_folder();
        assert!(t.elapsed() < delay, "no round trip on the UI thread");
        assert_eq!(action, Action::MakeFolder(dcim.clone()));
        assert!(
            !dcim.join("New folder").exists(),
            "nothing made on the UI thread"
        );
        // What the worker does, then the reread it starts.
        assert_eq!(make_folder(&dcim).unwrap(), "New folder");
        assert_eq!(make_folder(&dcim).unwrap(), "New folder 2");
        c.select_on_land = Some("New folder 2".into());
        let ticket = c.begin_refresh().expect("a reread");
        c.land(ticket.perform());
        assert_eq!(c.names(), [std::ffi::OsString::from("New folder 2")]);
        // A phone that went away: the toast says where and why.
        let gone = dcim.join("missing");
        let e = make_folder(&gone).unwrap_err();
        assert!(
            make_folder_failed_text(&gone, &e).starts_with("Couldn't create a folder in missing: "),
            "{e}"
        );
        // Off a phone it stays synchronous and selects at once.
        let pics = c.env.home.clone().unwrap().join("Pictures");
        go(&mut c, pics);
        assert_eq!(c.new_folder(), Action::Redraw);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }
    fn view_index(c: &Controller, name: &str) -> usize {
        c.listing
            .view()
            .iter()
            .position(|e| e.name == name)
            .unwrap()
    }

    fn menu_line(c: &Controller, act: crate::menus::FileAct) -> (usize, crate::MenuItem) {
        let m = c.file_menu.as_ref().unwrap();
        let i = m.acts.iter().position(|a| *a == Some(act)).unwrap();
        (i, m.items[i].clone())
    }

    #[test]
    fn a_right_click_selects_an_unselected_item_first() {
        let mut c = setup("menu-select");
        select(&mut c, "a.jpg");
        let b = view_index(&c, "b.jpg");
        assert_eq!(c.open_file_menu(b, 300.0, 200.0), Action::Redraw);
        assert_eq!(c.names(), ["b.jpg"]);
        let m = c.file_menu.as_ref().unwrap();
        assert_eq!((m.at, m.target.to_str()), ((300.0, 200.0), Some("b.jpg")));
        // On an item already in a multi-selection, the selection stays.
        c.close_file_menu();
        c.listing.select_only("a.jpg".into());
        c.listing.toggle("b.jpg".into());
        c.open_file_menu(b, 10.0, 10.0);
        assert_eq!(c.names().len(), 2);
        let (_, rename) = menu_line(&c, crate::menus::FileAct::Rename);
        assert!(rename.off);
        assert_eq!(rename.tip, "Select one item to rename");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_greyed_line_does_nothing_and_esc_closes_the_menu() {
        let mut c = setup("menu-grey");
        c.listing.select_only("a.jpg".into());
        c.listing.toggle("b.jpg".into());
        c.open_file_menu(view_index(&c, "a.jpg"), 0.0, 0.0);
        let (rename, _) = menu_line(&c, crate::menus::FileAct::Rename);
        assert_eq!(c.file_menu_pick(rename), Action::None);
        assert!(c.file_menu.is_some(), "stays open to read the tooltip");
        assert_eq!(c.key(keys::DELETE, false, false), Action::None, "keys wait");
        assert_eq!(c.key(keys::ESCAPE, false, false), Action::Redraw);
        assert!(c.file_menu.is_none());
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    /// A private data and config folder inside the test's home, with a
    /// PDF reader that lists its type, and a system default naming
    /// another app.
    fn seed_apps(c: &mut Controller) -> PathBuf {
        let root = c.env.home.clone().unwrap();
        let share = root.join("share");
        fs::create_dir_all(share.join("applications")).unwrap();
        fs::create_dir_all(share.join("mime")).unwrap();
        fs::create_dir_all(root.join("config")).unwrap();
        fs::write(share.join("mime/globs2"), "50:application/pdf:*.pdf\n").unwrap();
        for (id, name) in [("reader", "Reader"), ("other", "Other")] {
            fs::write(
                share.join(format!("applications/{id}.desktop")),
                format!("[Desktop Entry]\nType=Application\nName={name}\nExec={id} %F\nMimeType=application/pdf;\n"),
            )
            .unwrap();
        }
        let list = root.join("config/mimeapps.list");
        fs::write(
            &list,
            "[Default Applications]\napplication/pdf=other.desktop;\n",
        )
        .unwrap();
        c.env.apps = crate::apps::AppDirs {
            data_home: Some(share),
            config_home: Some(root.join("config")),
            ..Default::default()
        };
        fs::write(c.dir.join("doc.pdf"), b"%PDF").unwrap();
        c.reload().unwrap();
        list
    }

    #[test]
    fn opening_a_file_uses_robins_saved_default_over_the_system_one() {
        let mut c = setup("open-default");
        let list = seed_apps(&mut c);
        let before = fs::read(&list).unwrap();
        let pdf: OsString = "doc.pdf".into();
        let system = Action::Launch(vec!["other".into(), c.dir.join("doc.pdf").into()]);
        assert_eq!(
            c.open_item(&pdf),
            system,
            "nothing saved: the desktop's default, not xdg-open"
        );
        crate::apps::save_default(&c.env.apps, "application/pdf", "reader.desktop").unwrap();
        assert_eq!(
            c.open_item(&pdf),
            Action::Launch(vec!["reader".into(), c.dir.join("doc.pdf").into()]),
            "Robin's own setting wins over mimeapps.list"
        );
        assert_eq!(
            fs::read(&list).unwrap(),
            before,
            "the desktop's file is untouched"
        );
        // An app that has since been uninstalled falls back to the system default.
        crate::apps::save_default(&c.env.apps, "application/pdf", "gone.desktop").unwrap();
        assert_eq!(c.open_item(&pdf), system);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn the_viewers_open_button_uses_the_same_default_as_a_double_click() {
        let mut c = setup("viewer-open-default");
        let _list = seed_apps(&mut c);
        // PDF isn't something the viewer shows, so a still is used, with
        // a saved default for JPEG that the button must follow.
        let share = c.env.apps.data_home.clone().unwrap();
        std::fs::write(
            share.join("mime/globs2"),
            "50:application/pdf:*.pdf\n50:image/jpeg:*.jpg\n",
        )
        .unwrap();
        std::fs::write(
            share.join("applications/gimp.desktop"),
            "[Desktop Entry]\nType=Application\nName=GIMP\nExec=gimp %F\nMimeType=image/jpeg;\n",
        )
        .unwrap();
        c.open_viewer(&"a.jpg".into());
        assert_eq!(
            c.viewer_external(),
            Action::Launch(vec!["xdg-open".into(), c.dir.join("a.jpg").into()]),
            "nothing saved: the desktop's opener"
        );
        assert_eq!(
            c.viewer_choose_app(),
            Action::ChooseApp(c.dir.join("a.jpg")),
            "the error view's [Open with…] opens the Open with… chooser"
        );
        crate::apps::save_default(&c.env.apps, "image/jpeg", "gimp.desktop").unwrap();
        assert_eq!(
            c.viewer_external(),
            Action::Launch(vec!["gimp".into(), c.dir.join("a.jpg").into()]),
            "the viewer's button follows Robin's saved default"
        );
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_saved_terminal_default_is_a_danger_toast_without_a_terminal() {
        let mut c = setup("open-term-default");
        let _list = seed_apps(&mut c);
        let share = c.env.apps.data_home.clone().unwrap();
        fs::write(
            share.join("applications/vim.desktop"),
            "[Desktop Entry]\nType=Application\nName=Vim\nExec=vim %F\nTerminal=true\nMimeType=application/pdf;\n",
        )
        .unwrap();
        crate::apps::save_default(&c.env.apps, "application/pdf", "vim.desktop").unwrap();
        let pdf: OsString = "doc.pdf".into();
        assert_eq!(
            c.open_item(&pdf),
            Action::Danger(open_with::failed_text(
                "doc.pdf",
                "Vim",
                crate::apps::NO_TERMINAL
            )),
            "no silent fallback to xdg-open"
        );
        c.env.apps.terminal = Some(vec!["kitty".into()]);
        assert_eq!(
            c.open_item(&pdf),
            Action::Launch(vec![
                "kitty".into(),
                "-e".into(),
                "vim".into(),
                c.dir.join("doc.pdf").into()
            ])
        );
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_failed_launch_names_the_file_the_app_and_the_reason() {
        let err = spawn_argv(vec!["/nonexistent/robin-open-with-test".into()]).unwrap_err();
        let why = open_with::reason(&err);
        assert_eq!(why, "No such file or directory");
        assert_eq!(
            open_with::failed_text("IMG_0412.jpg", "GIMP", &why),
            "Couldn't open IMG_0412.jpg with GIMP: No such file or directory"
        );
        assert!(spawn_argv(Vec::new()).is_err());
    }

    #[test]
    fn menu_lines_do_what_their_shortcuts_do() {
        use crate::menus::FileAct;
        let mut c = setup("menu-acts");
        let a = view_index(&c, "a.jpg");
        c.open_file_menu(a, 0.0, 0.0);
        let (paste, item) = menu_line(&c, FileAct::Paste);
        assert!(item.off, "nothing to paste yet");
        let (copy, _) = menu_line(&c, FileAct::Copy);
        assert_eq!(c.file_menu_pick(copy), Action::Redraw);
        assert!(c.clip.clip().is_some());
        c.open_file_menu(a, 0.0, 0.0);
        assert!(!menu_line(&c, FileAct::Paste).1.off);
        assert!(matches!(c.file_menu_pick(paste), Action::Run(_)));
        c.open_file_menu(a, 0.0, 0.0);
        let (path, _) = menu_line(&c, FileAct::CopyPath);
        assert_eq!(
            c.file_menu_pick(path),
            Action::CopyPaths(vec![c.dir.join("a.jpg")])
        );
        c.open_file_menu(a, 0.0, 0.0);
        let (with, _) = menu_line(&c, FileAct::OpenWith);
        assert_eq!(
            c.file_menu_pick(with),
            Action::ChooseApp(c.dir.join("a.jpg")),
            "Open with… asks which app, instead of handing over to xdg-open"
        );
        c.open_file_menu(view_index(&c, "raw-exports"), 0.0, 0.0);
        assert!(
            menu_line(&c, FileAct::OpenWith).1.off,
            "folders open in Robin"
        );
        let (open, _) = menu_line(&c, FileAct::Open);
        assert_eq!(
            c.file_menu_pick(open),
            Action::Navigate(c.dir.join("raw-exports"))
        );
        c.open_file_menu(a, 0.0, 0.0);
        let (props, _) = menu_line(&c, FileAct::Properties);
        assert!(matches!(
            c.file_menu_pick(props),
            Action::Open(Dialog::Properties(_))
        ));
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    /// Run a committed rename the way the window does, on this thread.
    fn finish_rename(c: &mut Controller, action: Action) -> Action {
        let Action::Rename { dir, from, to } = action else {
            panic!("not a rename: {action:?}");
        };
        let got = crate::rename::rename(&dir, &from, &to);
        c.rename_landed(&dir, &from, &to, got)
    }

    #[test]
    fn f2_edits_the_name_in_place_with_the_extension_left_out() {
        let mut c = setup("rename-f2");
        select(&mut c, "a.jpg");
        assert_eq!(c.key(keys::F2, false, false), Action::Redraw);
        let r = c.rename.clone().unwrap();
        assert_eq!((r.text.as_str(), c.rename_stem()), ("a.jpg", 1));
        assert_eq!(c.rename_edited("c.jpg"), Action::RenameUi);
        assert_eq!(c.rename.as_ref().unwrap().error, None);
        let action = c.rename_commit();
        assert!(c.rename.as_ref().unwrap().busy);
        assert_eq!(c.rename_cancel(), Action::None, "Esc waits for the worker");
        assert_eq!(finish_rename(&mut c, action), Action::Reread);
        assert!(c.rename.is_none());
        assert!(c.dir.join("c.jpg").exists() && !c.dir.join("a.jpg").exists());
        assert_eq!(c.names(), ["c.jpg"], "kept selected under its new name");
        assert_eq!(
            c.reveal.borrow().as_deref(),
            Some(std::ffi::OsStr::new("c.jpg"))
        );
        // The reread lands and keeps it selected.
        c.refresh().unwrap();
        assert_eq!(c.names(), ["c.jpg"]);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn clashes_and_bad_names_show_under_the_field_and_change_nothing() {
        let mut c = setup("rename-bad");
        select(&mut c, "a.jpg");
        c.begin_rename();
        for (typed, why) in [
            ("b.jpg", "A file named b.jpg already exists"),
            ("raw-exports", "A folder named raw-exports already exists"),
            ("", "Enter a name"),
            (".", "\".\" and \"..\" can't be used as names"),
            ("..", "\".\" and \"..\" can't be used as names"),
            ("x/y", "Names can't contain \"/\""),
            ("x\0y", "Names can't contain a null character"),
        ] {
            c.rename_edited(typed);
            assert_eq!(
                c.rename.as_ref().unwrap().error.as_deref(),
                Some(why),
                "{typed:?}"
            );
            assert_eq!(c.rename_commit(), Action::RenameUi, "Enter keeps the field");
            assert!(!c.rename.as_ref().unwrap().busy);
        }
        // A click away with a bad name drops the edit, as Esc would.
        assert_eq!(c.rename_blur(), Action::Redraw);
        assert!(c.rename.is_none());
        let mut names: Vec<_> = fs::read_dir(&c.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["a.jpg", "b.jpg", "raw-exports"]);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn esc_cancels_and_a_click_away_saves_a_good_name() {
        let mut c = setup("rename-blur");
        select(&mut c, "a.jpg");
        c.begin_rename();
        c.rename_edited("zz.jpg");
        assert_eq!(c.key(keys::ESCAPE, false, false), Action::Redraw);
        assert!(c.rename.is_none() && c.dir.join("a.jpg").exists());
        c.begin_rename();
        c.rename_edited("zz.jpg");
        let action = c.rename_blur();
        assert_eq!(finish_rename(&mut c, action), Action::Reread);
        assert!(c.dir.join("zz.jpg").exists());
        // Unchanged: Enter just closes the field.
        c.begin_rename();
        assert_eq!(c.rename_commit(), Action::Redraw);
        assert!(c.rename.is_none());
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_name_taken_after_the_check_is_reported_inline_and_nothing_is_replaced() {
        let mut c = setup("rename-race");
        select(&mut c, "a.jpg");
        c.begin_rename();
        c.rename_edited("late.jpg");
        assert_eq!(c.rename.as_ref().unwrap().error, None);
        let action = c.rename_commit();
        // Another program makes late.jpg before the worker runs.
        fs::write(c.dir.join("late.jpg"), b"theirs").unwrap();
        assert_eq!(finish_rename(&mut c, action), Action::RenameUi);
        let r = c.rename.clone().unwrap();
        assert!(!r.busy);
        assert_eq!(
            r.error.as_deref(),
            Some("A file named late.jpg already exists")
        );
        assert_eq!(fs::read(c.dir.join("late.jpg")).unwrap(), b"theirs");
        assert_eq!(fs::read(c.dir.join("a.jpg")).unwrap(), b"a");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_case_only_rename_goes_through() {
        let mut c = setup("rename-case");
        select(&mut c, "a.jpg");
        c.begin_rename();
        c.rename_edited("A.JPG");
        assert_eq!(c.rename.as_ref().unwrap().error, None);
        let action = c.rename_commit();
        assert_eq!(finish_rename(&mut c, action), Action::Reread);
        assert!(c.dir.join("A.JPG").exists());
        assert_eq!(c.names(), ["A.JPG"]);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_phone_folder_that_refuses_renames_greys_the_line_and_says_why() {
        let (mut c, at) = on_phone("phone-rename", None);
        let dcim = at.join("Internal shared storage/DCIM");
        let why = "Pixel 8 doesn't allow renaming in DCIM";
        c.devices[0].no_rename = vec![(dcim.clone(), why.into())];
        go(&mut c, dcim.clone());
        c.open_file_menu(view_index(&c, "a.jpg"), 0.0, 0.0);
        let (line, item) = menu_line(&c, crate::menus::FileAct::Rename);
        assert!(item.off);
        assert_eq!(item.tip, why);
        assert_eq!(c.file_menu_pick(line), Action::None);
        c.close_file_menu();
        // F2 has no greyed line to show: it says why in a toast.
        assert_eq!(c.key(keys::F2, false, false), Action::Refuse(why.into()));
        assert!(c.rename.is_none());
        // A folder that refuses only when asked: the reason shows under
        // the field and the photo keeps its name.
        c.devices[0].no_rename.clear();
        c.begin_rename();
        c.rename_edited("beach.jpg");
        let Action::Rename { dir, from, to } = c.rename_commit() else {
            panic!("no rename");
        };
        let refused = Err(crate::rename::Failure::Refused(
            rustix::io::Errno::OPNOTSUPP,
        ));
        assert_eq!(c.rename_landed(&dir, &from, &to, refused), Action::RenameUi);
        assert_eq!(
            c.rename.as_ref().unwrap().error.as_deref(),
            Some("Pixel 8 doesn't allow renaming here")
        );
        assert!(dcim.join("a.jpg").exists());
        // The storages themselves can't be renamed.
        go(&mut c, at.clone());
        c.listing.select_only("Internal shared storage".into());
        assert_eq!(
            c.begin_rename(),
            Action::Refuse("Pixel 8's storages can't be renamed".into())
        );
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_stranded_case_only_rename_names_the_hidden_file() {
        let mut c = setup("rename-stranded");
        c.listing.select_only("a.jpg".into());
        c.begin_rename();
        c.rename_edited("A.jpg");
        let Action::Rename { dir, from, to } = c.rename_commit() else {
            panic!("no rename");
        };
        let hidden = OsString::from(".robin-rename-1-0-a.jpg");
        let got = Err(crate::rename::Failure::Stranded {
            hidden: hidden.clone(),
        });
        assert_eq!(
            c.rename_landed(&dir, &from, &to, got),
            Action::Stranded(hidden.clone())
        );
        assert_eq!(
            stranded_text(&hidden),
            "Couldn't finish renaming. It's now this hidden file: .robin-rename-1-0-a.jpg"
        );
        assert!(c.rename.is_none(), "the edit's row is gone");
        // The toast names it and stays until dismissed.
        let t = stranded_toast(&hidden);
        assert_eq!(t.tone, "danger");
        assert_eq!(t.text, STRANDED_HEAD);
        assert_eq!(t.details, [".robin-rename-1-0-a.jpg"]);
        assert_eq!(t.action, TOAST_DISMISS);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_read_only_drive_greys_every_change() {
        let mut c = setup("menu-ro");
        let mount = c.dir.clone();
        let fake = crate::devices::FakeDevices::new();
        let mut d = crate::devices::FakeDrive::stick("sdb1", "SANDISK", 1_000, &mount);
        d.read_only = true;
        fake.plug(d);
        crate::devices::DeviceBackend::mount(fake.as_ref(), "sdb1").unwrap();
        c.devices = crate::devices::DeviceBackend::drives(fake.as_ref()).unwrap();
        c.devices[0].mount_points = vec![mount];
        c.open_file_menu(view_index(&c, "a.jpg"), 0.0, 0.0);
        use crate::menus::FileAct::*;
        for act in [Cut, Paste, Rename, Remove] {
            let (_, item) = menu_line(&c, act);
            assert!(item.off, "{act:?}");
            assert_eq!(item.tip, "SANDISK is read-only");
        }
        assert!(!menu_line(&c, Copy).1.off);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn alt_arrows_and_the_mouse_side_buttons_walk_the_history() {
        let mut c = setup("side-buttons");
        let pics = c.dir.clone();
        assert_eq!(
            c.key_mods(keys::LEFT, false, false, true),
            Action::None,
            "no history yet"
        );
        go(&mut c, pics.join("raw-exports"));
        assert_eq!(
            c.key_mods(keys::LEFT, false, false, true),
            Action::Travel(Step::Back)
        );
        assert_eq!(c.side_button(false), Action::Travel(Step::Back));
        assert_eq!(c.side_button(true), Action::None, "nothing forward");
        travel(&mut c, Step::Back);
        assert_eq!(c.dir, pics);
        assert_eq!(
            c.key_mods(keys::RIGHT, false, false, true),
            Action::Travel(Step::Forward)
        );
        assert_eq!(c.side_button(true), Action::Travel(Step::Forward));
        // Plain arrows still move the selection; a dialog or rename eats them.
        assert_eq!(c.key_mods(keys::RIGHT, false, false, false), Action::None);
        select(&mut c, "a.jpg");
        c.begin_rename();
        assert_eq!(c.side_button(true), Action::None);
        assert_eq!(c.key_mods(keys::RIGHT, false, false, true), Action::None);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn properties_list_kind_size_location_modified_and_permissions() {
        let mut c = setup("props");
        c.clock = Some((0, 19_800));
        select(&mut c, "a.jpg");
        let p = c.properties();
        assert_eq!(p.title, "a.jpg");
        let keys: Vec<_> = p.facts.iter().map(|f| f.key.as_str()).collect();
        assert_eq!(
            keys,
            ["Kind", "Size", "Location", "Modified", "Permissions"]
        );
        assert_eq!(p.facts[0].value, "JPEG image");
        assert_eq!(p.facts[1].value, "1 B");
        assert_eq!(p.facts[2].value, "~/Pictures");
        assert!(p.facts[4].value.starts_with("-rw"));
        assert_eq!(
            Dialog::Properties(p.clone()).tab_order(),
            vec![0],
            "a file with no tip row only has Close"
        );
        c.listing.toggle("raw-exports".into());
        c.begin_folder_size();
        c.open_dialog(Dialog::Properties(c.properties()));
        let p = c.properties();
        assert_eq!(p.title, "2 items");
        assert_eq!(p.facts[0].value, "1 file, 1 folder");
        assert_eq!(p.facts[1].value, "0 B · 0 items");
        assert_eq!(p.facts[1].suffix, "Counting…");
        assert!(
            p.facts.iter().all(|f| f.key != "Contents"),
            "Contents waits until the walk finishes"
        );
        c.run_folder_size_now();
        let p = c.properties();
        assert_eq!(p.facts[1].value, "1 B");
        assert_eq!(p.facts[1].suffix, "");
        assert_eq!(p.facts[2].key, "Contents");
        assert_eq!(p.facts[2].value, "1 file");
        assert_eq!(p.glyph, "󰈔");
        assert!(
            p.facts
                .iter()
                .all(|f| !f.value.contains("folders not counted")),
            "{}",
            p.facts[1].value
        );
        assert_eq!(p.facts[5].value, "Mixed");
        let flag = c.folder_size.as_ref().unwrap().cancel.clone();
        assert!(matches!(c.button(0), Action::Redraw));
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
        assert!(c.folder_size.is_none());
        assert!(c.dialog.is_none());
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn properties_uses_the_folder_glyph_when_every_item_is_a_folder() {
        let mut c = setup("props-glyph");
        fs::create_dir(c.dir.join("also")).unwrap();
        c.reload().unwrap();
        select(&mut c, "raw-exports");
        c.listing.toggle("also".into());
        let p = c.properties();
        assert_eq!(p.title, "2 items");
        assert_eq!(p.glyph, "󰉋");
        select(&mut c, "a.jpg");
        c.listing.toggle("raw-exports".into());
        let p = c.properties();
        assert_eq!(p.glyph, "󰈔", "mixed selections keep the file glyph");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_properties_unread_tip_opens_when_the_row_has_keyboard_focus() {
        use std::os::unix::fs::PermissionsExt;
        let mut c = setup("props-tip-focus");
        let secret = c.dir.join("raw-exports").join("secret");
        fs::create_dir(&secret).unwrap();
        let mut perm = fs::metadata(&secret).unwrap().permissions();
        perm.set_mode(0o000);
        fs::set_permissions(&secret, perm.clone()).unwrap();
        select(&mut c, "raw-exports");
        c.begin_folder_size();
        c.open_dialog(Dialog::Properties(c.properties()));
        c.run_folder_size_now();
        let order = c
            .dialog
            .as_ref()
            .expect("properties stays open")
            .tab_order();
        assert_eq!(order, vec![1, 0], "the tip row comes before Close");
        assert!(
            matches!(&c.dialog, Some(Dialog::Properties(p)) if p.facts.iter().any(|f| !f.tip.is_empty())),
            "the walk should have left an unreadable row"
        );
        assert_eq!(c.focus, 0);
        c.kbd = false;
        assert_eq!(c.key_mods(keys::TAB, false, false, false), Action::Redraw);
        assert!(c.kbd, "Tab is keyboard use, so the ring can show");
        assert_eq!(c.focus, 1);
        assert_eq!(c.key_mods(" ", false, false, false), Action::Redraw);
        assert!(
            matches!(c.dialog, Some(Dialog::Properties(_))),
            "Space on the tip row must not close Properties"
        );
        assert_eq!(c.focus, 1);
        assert_eq!(
            c.key_mods(keys::RETURN, false, false, false),
            Action::Redraw
        );
        assert!(c.dialog.is_none(), "Enter still presses Close");
        perm.set_mode(0o755);
        let _ = fs::set_permissions(&secret, perm);
        if let Some(home) = c.env.home {
            let _ = fs::remove_dir_all(home);
        }
    }

    #[test]
    fn scrolling_to_an_item_moves_as_little_as_possible() {
        // 300 tall, rows 30: row 2 is in view, row 20 is below, row 1
        // above a view scrolled to 100.
        assert_eq!(scroll_to_show(0.0, 300.0, 60.0, 30.0), 0.0);
        assert_eq!(scroll_to_show(0.0, 300.0, 600.0, 30.0), -330.0);
        assert_eq!(scroll_to_show(-100.0, 300.0, 30.0, 30.0), -30.0);
    }

    // ---- Keyboard in menus and dialogs (DESIGN §4, §7) ----

    fn at_ms(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    /// Press `text` with no modifiers, as the window delivers it.
    fn press(c: &mut Controller, text: &str) -> Action {
        c.key_at(text, false, false, false, Instant::now())
    }

    /// The label of the item menu's focused line.
    fn focused_label(c: &Controller) -> Option<String> {
        let m = c.file_menu.as_ref()?;
        let at = m.nav.at(0)?;
        Some(m.items[at].label.to_string())
    }

    #[test]
    fn the_menu_key_opens_the_item_menu_under_the_selected_row_with_its_first_line_focused() {
        let mut c = setup("menu-key");
        c.pane.set(Pane {
            x: 233.0,
            y: 120.0,
            width: 700.0,
            height: 400.0,
            scroll: 0.0,
        });
        select(&mut c, "b.jpg");
        let row = view_index(&c, "b.jpg");
        assert_eq!(press(&mut c, keys::MENU), Action::Redraw);
        let m = c.file_menu.as_ref().expect("open");
        assert_eq!(m.target, "b.jpg");
        // Under the row's name: the name column, the row's bottom edge.
        assert_eq!(m.at, (233.0 + 40.0, 120.0 + (row + 1) as f32 * 30.0));
        assert_eq!(focused_label(&c).as_deref(), Some("Open"));
        // A pointer-opened menu starts with nothing focused.
        c.close_menu();
        c.open_file_menu(row, 300.0, 200.0);
        assert_eq!(focused_label(&c), None);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn shift_f10_opens_it_too_and_nothing_selected_opens_the_background_menu() {
        let mut c = setup("menu-f10");
        assert_eq!(
            press(&mut c, keys::F10),
            Action::None,
            "F10 alone is no menu"
        );
        assert!(c.file_menu.is_none());
        assert_eq!(
            c.key_at(keys::F10, false, true, false, Instant::now()),
            Action::Redraw,
            "no selection: the background menu"
        );
        assert!(c.file_menu.as_ref().is_some_and(|m| !m.bg.is_empty()));
        c.close_menu();
        select(&mut c, "a.jpg");
        assert_eq!(
            c.key_at(keys::F10, false, true, false, Instant::now()),
            Action::Redraw
        );
        assert!(c.file_menu.is_some());
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn the_menu_key_follows_the_cursor_in_a_multi_selection() {
        let mut c = setup("menu-key-multi");
        c.listing.select_only("a.jpg".into());
        c.listing.toggle("b.jpg".into());
        press(&mut c, keys::MENU);
        assert_eq!(c.file_menu.as_ref().unwrap().target, "b.jpg", "the cursor");
        assert_eq!(c.names().len(), 2, "the selection stays");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn arrows_wrap_in_the_item_menu_and_skip_separators_and_greyed_lines() {
        let mut c = setup("menu-wrap");
        select(&mut c, "a.jpg");
        press(&mut c, keys::MENU);
        // Open · Open with… · Set as wallpaper · Annotate · Share · ─ ·
        // Cut · Copy · Paste (greyed: nothing to paste) · Rename · ─ ·
        // Move to Trash · ─ · Copy path · Properties
        let mut seen = vec![focused_label(&c).unwrap()];
        for _ in 0..12 {
            assert_eq!(press(&mut c, keys::DOWN), Action::MenuFocus);
            seen.push(focused_label(&c).unwrap());
        }
        assert_eq!(
            seen,
            [
                "Open",
                "Open with…",
                "Set as wallpaper",
                "Annotate",
                "Share",
                "Cut",
                "Copy",
                "Rename",
                "Move to Trash",
                "Copy path",
                "Properties",
                "Open",
                "Open with…"
            ]
        );
        press(&mut c, keys::UP);
        press(&mut c, keys::UP);
        assert_eq!(focused_label(&c).as_deref(), Some("Properties"), "Up wraps");
        press(&mut c, keys::HOME);
        assert_eq!(focused_label(&c).as_deref(), Some("Open"));
        press(&mut c, keys::END);
        assert_eq!(focused_label(&c).as_deref(), Some("Properties"));
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn enter_and_space_press_the_focused_line_and_tab_does_nothing() {
        let mut c = setup("menu-enter");
        select(&mut c, "a.jpg");
        press(&mut c, keys::MENU);
        assert_eq!(
            press(&mut c, keys::TAB),
            Action::MenuFocus,
            "handled, inert"
        );
        assert_eq!(press(&mut c, keys::BACKTAB), Action::MenuFocus);
        assert_eq!(focused_label(&c).as_deref(), Some("Open"));
        assert_eq!(
            press(&mut c, keys::DELETE),
            Action::None,
            "other keys wait for the menu to close"
        );
        press(&mut c, "c");
        assert_eq!(focused_label(&c).as_deref(), Some("Cut"));
        press(&mut c, "c");
        assert_eq!(focused_label(&c).as_deref(), Some("Copy"));
        // Space right after typing is part of the word; a beat later it
        // presses the line.
        let later = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            c.key_at(" ", false, false, false, later),
            Action::Redraw,
            "Space copies"
        );
        assert!(c.file_menu.is_none(), "and closes");
        assert!(c.clip.clip().is_some());
        press(&mut c, keys::MENU);
        press(&mut c, "p");
        assert_eq!(
            focused_label(&c).as_deref(),
            Some("Paste"),
            "now there is something"
        );
        press(&mut c, "r");
        assert_eq!(focused_label(&c).as_deref(), Some("Properties"), "'pr'");
        assert!(matches!(
            press(&mut c, keys::RETURN),
            Action::Open(Dialog::Properties(_))
        ));
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn esc_closes_the_menu_and_focus_goes_back_to_the_row_that_opened_it() {
        let mut c = setup("menu-esc");
        select(&mut c, "b.jpg");
        press(&mut c, keys::MENU);
        press(&mut c, keys::DOWN);
        // Whatever moved the list's focus meanwhile, Esc puts it back.
        c.listing.set_cursor(&"a.jpg".into());
        assert_eq!(press(&mut c, keys::ESCAPE), Action::Redraw);
        assert!(c.file_menu.is_none());
        assert_eq!(
            c.listing.cursor().map(|n| n.to_str().unwrap()),
            Some("b.jpg")
        );
        assert_eq!(c.names(), ["b.jpg"], "the selection is untouched");
        // The same on picking a line: Rename starts on the opener.
        press(&mut c, keys::MENU);
        c.listing.set_cursor(&"a.jpg".into());
        press(&mut c, "r");
        assert_eq!(focused_label(&c).as_deref(), Some("Rename"));
        press(&mut c, keys::RETURN);
        assert_eq!(
            c.listing.cursor().map(|n| n.to_str().unwrap()),
            Some("b.jpg")
        );
        assert!(c.rename.is_some());
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn menu_type_ahead_starts_over_after_a_pause() {
        let mut c = setup("menu-typeahead");
        select(&mut c, "a.jpg");
        let t = Instant::now();
        let key = |c: &mut Controller, text: &str, ms: u64| {
            c.key_at(text, false, false, false, at_ms(t, ms));
        };
        c.key_at(keys::MENU, false, false, false, t);
        key(&mut c, "c", 0);
        assert_eq!(focused_label(&c).as_deref(), Some("Cut"));
        key(&mut c, "o", 500);
        assert_eq!(
            focused_label(&c).as_deref(),
            Some("Copy"),
            "'co' within 700ms"
        );
        key(&mut c, "p", 1000);
        key(&mut c, "y", 1400);
        assert_eq!(focused_label(&c).as_deref(), Some("Copy"), "'copy'");
        // 701ms after the last key the word is forgotten: 'o' is Open.
        key(&mut c, "o", 1400 + 701);
        assert_eq!(focused_label(&c).as_deref(), Some("Open"));
        // Cycling: 'o' again is Open with…, and again wraps to Open.
        key(&mut c, "o", 1400 + 701 + 100);
        assert_eq!(focused_label(&c).as_deref(), Some("Open with…"));
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn hover_moves_the_same_highlight_arrows_do() {
        let mut c = setup("menu-hover");
        let a = view_index(&c, "a.jpg");
        c.open_file_menu(a, 10.0, 10.0);
        assert_eq!(focused_label(&c), None);
        let (copy, _) = menu_line(&c, crate::menus::FileAct::Copy);
        assert_eq!(c.menu_hover(0, copy, true), Action::MenuFocus);
        assert_eq!(focused_label(&c).as_deref(), Some("Copy"));
        press(&mut c, keys::DOWN);
        assert_eq!(
            focused_label(&c).as_deref(),
            Some("Rename"),
            "Paste is greyed"
        );
        // The pointer leaving takes pointer focus away, not key focus.
        c.menu_hover(0, copy, true);
        assert_eq!(c.menu_hover(0, copy, false), Action::MenuFocus);
        assert_eq!(focused_label(&c), None);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn the_devices_menu_takes_the_same_keys() {
        let mut c = setup("menu-devices");
        let items = [
            ("Open", false, false),
            ("", false, true),
            ("Eject", true, false),
        ];
        let nodes = items
            .iter()
            .map(|(label, _, sep)| {
                if *sep {
                    crate::focus::Node::sep()
                } else {
                    crate::focus::Node::line(label, true)
                }
            })
            .collect();
        c.device_menu = Some(DeviceMenu {
            row: 3,
            nodes,
            nav: crate::focus::MenuNav::opened_by_pointer(),
            opener: crate::focus::Opener::Sidebar(3),
        });
        assert!(c.menu_open());
        assert_eq!(press(&mut c, keys::DOWN), Action::MenuFocus);
        press(&mut c, keys::DOWN);
        assert_eq!(
            c.device_menu.as_ref().unwrap().nav.at(0),
            Some(2),
            "past the rule"
        );
        press(&mut c, keys::DOWN);
        assert_eq!(c.device_menu.as_ref().unwrap().nav.at(0), Some(0), "wraps");
        press(&mut c, "e");
        assert_eq!(press(&mut c, keys::RETURN), Action::DevicePick(2));
        assert!(c.device_menu.is_none());
        c.device_menu = Some(DeviceMenu {
            row: 3,
            nodes: vec![crate::focus::Node::line("Open", true)],
            nav: crate::focus::MenuNav::opened_by_pointer(),
            opener: crate::focus::Opener::Sidebar(3),
        });
        assert_eq!(press(&mut c, keys::ESCAPE), Action::Redraw);
        assert!(c.device_menu.is_none());
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_menu_with_a_submenu_opens_it_with_right_and_closes_it_with_left() {
        let mut c = setup("menu-sub");
        select(&mut c, "a.jpg");
        press(&mut c, keys::MENU);
        // Give the open menu a submenu on its first line, as the background
        // menu's New file › will have.
        let m = c.file_menu.as_mut().unwrap();
        let mk = |label: &str| crate::MenuItem {
            label: label.into(),
            ..crate::MenuItem::default()
        };
        m.subs[0] = vec![mk("Empty file"), mk("Text")];
        m.items[0].sub = true;
        m.nodes = crate::menus::nodes(&m.items, &m.subs);
        assert_eq!(press(&mut c, keys::RIGHT), Action::MenuFocus);
        let nav = &c.file_menu.as_ref().unwrap().nav;
        assert_eq!((nav.depth(), nav.at(1)), (2, Some(0)));
        press(&mut c, keys::DOWN);
        press(&mut c, "e");
        assert_eq!(c.file_menu.as_ref().unwrap().nav.at(1), Some(0));
        assert_eq!(press(&mut c, keys::ESCAPE), Action::MenuFocus, "one level");
        assert!(c.file_menu.is_some());
        assert_eq!(c.file_menu.as_ref().unwrap().nav.depth(), 1);
        assert_eq!(press(&mut c, keys::ESCAPE), Action::Redraw, "then the menu");
        assert!(c.file_menu.is_none());
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn dialog_tab_walks_the_conflict_dialog_in_reading_order_and_wraps() {
        let mut c = setup("tab-conflict");
        conflict(&mut c);
        assert_eq!(c.focus, 1, "Skip is the default");
        let mut order = Vec::new();
        for _ in 0..5 {
            press(&mut c, keys::TAB);
            order.push(c.focus);
        }
        // Apply-to-all → [Cancel] → [Skip] → [Keep both] → [Replace]
        assert_eq!(order, [2, 3, 4, 0, 1]);
        for want in [0, 4, 3] {
            c.key_at(keys::TAB, false, true, false, Instant::now());
            assert_eq!(c.focus, want, "Shift+Tab reverses and wraps");
        }
        // A folder pair that can't merge into itself has no [Merge].
        let mut p = prompt();
        p.kind = ConflictKind::FolderFolder;
        p.same_item = true;
        c.dialog = None;
        c.open_dialog(Dialog::Conflict {
            ask: ConflictAsk {
                prompt: p,
                dest: "SANDISK".into(),
            },
            apply_all: false,
        });
        press(&mut c, keys::TAB);
        press(&mut c, keys::TAB);
        assert_eq!(c.focus, 4, "Skip, Keep both, then back to the checkbox");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn dialog_arrows_walk_the_button_row_and_never_reach_the_checkbox() {
        let mut c = setup("arrows-conflict");
        conflict(&mut c);
        assert_eq!(c.focus, 1, "Skip is the default");
        let mut seen = Vec::new();
        for _ in 0..4 {
            press(&mut c, keys::RIGHT);
            seen.push(c.focus);
        }
        // [Keep both] → [Replace] → wraps past the checkbox to [Cancel].
        assert_eq!(seen, [2, 3, 0, 1]);
        for want in [0, 3, 2] {
            press(&mut c, keys::LEFT);
            assert_eq!(c.focus, want, "← wraps over the checkbox too");
        }
        // On the checkbox the arrows do nothing at all.
        c.focus = 4;
        assert_eq!(press(&mut c, keys::RIGHT), Action::None);
        assert_eq!(press(&mut c, keys::LEFT), Action::None);
        assert_eq!(c.focus, 4);
        // Tab still leaves it.
        press(&mut c, keys::TAB);
        assert_eq!(c.focus, 0);
        // The trash dialog's "don't ask" box is skipped the same way.
        c.dialog = None;
        c.open_dialog(Dialog::Trash(vec!["a".into()]));
        let mut seen = Vec::new();
        for _ in 0..3 {
            press(&mut c, keys::RIGHT);
            seen.push(c.focus);
        }
        assert!(!seen.contains(&2), "{seen:?}");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn unlock_arrows_move_between_buttons_only() {
        let mut u = Unlocking::default();
        for focus in [UNLOCK_FIELD, UNLOCK_EYE] {
            u.focus = focus;
            u.arrow(true);
            u.arrow(false);
            assert_eq!(u.focus, focus, "the field keeps its cursor keys");
        }
        u.focus = UNLOCK_CANCEL;
        u.arrow(true);
        assert_eq!(u.focus, UNLOCK_SUBMIT);
        u.arrow(true);
        assert_eq!(u.focus, UNLOCK_CANCEL);
        u.arrow(false);
        assert_eq!(u.focus, UNLOCK_SUBMIT);
        u.busy = true;
        u.arrow(false);
        assert_eq!(u.focus, UNLOCK_SUBMIT, "nothing while unlocking");
    }

    #[test]
    fn enter_on_a_checkbox_presses_the_default_button() {
        let mut c = setup("tab-checkbox");
        conflict(&mut c);
        c.key_at(keys::TAB, false, true, false, Instant::now());
        c.key_at(keys::TAB, false, true, false, Instant::now());
        assert_eq!(c.focus, 4);
        // Space toggles the box and the dialog stays.
        assert_eq!(press(&mut c, " "), Action::Redraw);
        assert!(matches!(
            c.dialog,
            Some(Dialog::Conflict {
                apply_all: true,
                ..
            })
        ));
        // Enter anywhere else is the default: Skip, for all.
        assert_eq!(
            press(&mut c, keys::RETURN),
            Action::Answer(Some(ConflictChoice {
                action: Conflict::Skip,
                apply_all: true
            }))
        );
        // The trash confirm: box, [Cancel], [Move to Trash].
        c.open_dialog(Dialog::Trash(vec!["a.jpg".into()]));
        assert_eq!(c.focus, 1, "Move to Trash is the default");
        press(&mut c, keys::TAB);
        assert_eq!(c.focus, 2, "the box comes first");
        assert!(
            matches!(press(&mut c, keys::RETURN), Action::Run(_)),
            "Enter on the box moves to trash"
        );
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn a_dialog_draws_its_focus_ring_only_after_keyboard_use() {
        let mut c = setup("tab-ring");
        assert!(!c.kbd);
        c.open_dialog(Dialog::TrashNo(vec!["a.jpg".into()]));
        assert!(!c.kbd, "opened without a key: no ring");
        press(&mut c, keys::TAB);
        assert!(c.kbd, "a key brings the ring");
        c.pointer_used();
        assert!(!c.kbd, "a click takes it away");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn the_unlock_dialog_tabs_field_eye_cancel_unlock_and_skips_buttons_while_busy() {
        let mut u = Unlocking::default();
        assert_eq!(
            u.stops(),
            [UNLOCK_FIELD, UNLOCK_EYE, UNLOCK_CANCEL, UNLOCK_SUBMIT]
        );
        let mut seen = vec![u.focus];
        for _ in 0..4 {
            u.focus = crate::focus::tab_step(&u.stops(), u.focus, true);
            seen.push(u.focus);
        }
        assert_eq!(seen, [0, 1, 2, 3, 0]);
        u.focus = crate::focus::tab_step(&u.stops(), u.focus, false);
        assert_eq!(u.focus, 3, "Shift+Tab from the field wraps to [Unlock]");
        u.busy = true;
        u.focus = UNLOCK_EYE;
        assert_eq!(
            crate::focus::tab_step(&u.stops(), u.focus, true),
            UNLOCK_FIELD
        );
    }

    /// The path of the background menu line labelled `label` (top level).
    fn bg_line(c: &Controller, label: &str) -> Vec<usize> {
        let menu = c.file_menu.as_ref().expect("the background menu is open");
        vec![menu
            .bg
            .iter()
            .position(|n| n.item.label == label)
            .unwrap_or_else(|| panic!("no {label} line"))]
    }

    #[test]
    fn right_clicking_empty_space_clears_the_selection_and_opens_the_background_menu() {
        let mut c = setup("bg-open");
        select(&mut c, "a.jpg");
        assert_eq!(c.open_background_menu(300.0, 300.0), Action::Redraw);
        assert!(c.listing.selection().is_empty());
        let m = c.file_menu.as_ref().unwrap();
        assert!(!m.bg.is_empty());
        assert_eq!(m.nav.at(0), None, "a pointer-opened menu focuses nothing");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn paste_in_the_background_menu_is_greyed_with_nothing_to_paste_and_pastes_here() {
        let mut c = setup("bg-paste");
        c.open_background_menu(300.0, 300.0);
        let paste = bg_line(&c, "Paste");
        let node = crate::menus::bg_find(&c.file_menu.as_ref().unwrap().bg, &paste).unwrap();
        assert!(node.item.off, "nothing copied yet");
        assert_eq!(
            node.item.tip,
            "Nothing to paste: cut or copy something first"
        );
        assert_eq!(c.file_menu_pick(paste[0]), Action::MenuFocus);
        assert!(c.file_menu.is_some(), "a greyed line leaves the menu open");

        c.file_menu = None;
        select(&mut c, "a.jpg");
        c.key("c", true, false);
        let into = c.dir.join("raw-exports");
        go(&mut c, into.clone());
        c.open_background_menu(300.0, 300.0);
        let paste = bg_line(&c, "Paste");
        let node = crate::menus::bg_find(&c.file_menu.as_ref().unwrap().bg, &paste).unwrap();
        assert!(!node.item.off);
        let Action::Run(job) = c.file_menu_pick(paste[0]) else {
            panic!("Paste should start a job");
        };
        assert_eq!(job.dest, into, "it pastes into the open folder");
        assert!(c.file_menu.is_none());
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn the_menu_key_with_nothing_selected_opens_the_background_menu_inside_the_list() {
        let mut c = setup("bg-key");
        c.pane.set(Pane {
            x: 200.0,
            y: 60.0,
            width: 600.0,
            height: 400.0,
            scroll: 0.0,
        });
        c.key_at(keys::F10, false, true, false, Instant::now());
        let m = c.file_menu.as_ref().expect("Shift+F10 opens the menu");
        assert_eq!(m.at, (208.0, 68.0));
        assert!(!m.bg.is_empty());
        assert!(m.nav.at(0).is_some(), "a key-opened menu focuses a line");
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn the_background_menus_properties_count_the_open_folder() {
        let mut c = setup("bg-props");
        c.open_background_menu(300.0, 300.0);
        let line = bg_line(&c, "Properties");
        let Action::Open(d) = c.file_menu_pick(line[0]) else {
            panic!("Properties opens a dialog");
        };
        c.open_dialog(d);
        let p = c.properties();
        assert_eq!(p.title, "Pictures");
        assert_eq!(p.facts[1].key, "Size");
        assert_eq!(p.facts[1].suffix, "Counting…");
        c.run_folder_size_now();
        let p = c.properties();
        assert_eq!(p.facts[1].value, "2 B");
        assert_eq!(p.facts[2].key, "Contents");
        assert_eq!(p.facts[2].value, "2 files, 1 folder");
        let flag = c.folder_size.as_ref().unwrap().cancel.clone();
        c.button(0);
        assert!(flag.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!c.props_dir);
        let _ = fs::remove_dir_all(c.env.home.unwrap());
    }

    #[test]
    fn make_file_retries_when_create_loses_the_name() {
        let root =
            std::env::temp_dir().join(format!("robin-make-file-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("New file"), b"taken").unwrap();
        fs::write(root.join("New file.md"), b"taken").unwrap();
        assert_eq!(
            make_file(&root, &NewFile::Empty, None).unwrap(),
            "New file 2"
        );
        assert_eq!(fs::read(root.join("New file")).unwrap(), b"taken");
        assert_eq!(
            make_file(&root, &NewFile::Markdown, None).unwrap(),
            "New file 2.md"
        );
        assert_eq!(fs::read(root.join("New file.md")).unwrap(), b"taken");
        assert_eq!(
            make_file(&root, &NewFile::Empty, None).unwrap(),
            "New file 3"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_argument_opens_its_parent_and_remembers_the_name() {
        let dir = std::env::temp_dir().join(format!("robin-start-at-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.txt");
        fs::write(&file, b"n").unwrap();
        let (got, pending) = start_at(Some(&file), true);
        assert_eq!(got, dir);
        assert_eq!(pending, Some(Pending::Select("notes.txt".into())));
        let (_, pending) = start_at(Some(&file), false);
        assert_eq!(pending, Some(Pending::Open("notes.txt".into())));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn return_on_a_pdf_hands_it_to_zathura() {
        let mut c = setup("open-pdf");
        fs::write(c.dir.join("manual.pdf"), b"%").unwrap();
        c.reload().unwrap();
        select(&mut c, "manual.pdf");
        assert_eq!(
            c.key(keys::RETURN, false, false),
            Action::Launch(vec!["zathura".into(), c.dir.join("manual.pdf").into()])
        );
    }
}
