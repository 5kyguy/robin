//! Deterministic frames for `robin --render`.
//!
//! The clock is fixed in the strings (2026-10-30 18:58). Animations are not
//! running; each frame is the end state, so a danger button is already past
//! its 600ms lock (enabled), with Cancel still focused.

use std::path::Path;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::error::{Error, Result};
use crate::theme::Theme;
use crate::{AppWindow, GridLine, Place, RefusalLine, Row};

/// A device toast as the live app binds it: tone, text, and up to two
/// buttons (DESIGN §2 DEVICES).
fn device_toast(ui: &AppWindow, tone: &str, text: &str, first: &str, second: &str) {
    ui.set_toast_on(true);
    ui.set_toast_tone(tone.into());
    ui.set_toast_glyph(crate::app::toast_glyph(tone).into());
    ui.set_toast_text(text.into());
    ui.set_toast_action(first.into());
    ui.set_toast_action2(second.into());
    ui.set_toast_action2_danger(second == "Force");
    crate::app::set_toast_rows(ui, &crate::app::detail_rows(&[], false, false));
}

/// The Open with… dialog on a made-up set of apps in a throwaway home,
/// so the frame never reads the machine's own.
fn open_with_mock(ui: &AppWindow, view: &str) {
    let home = std::env::temp_dir().join(format!("robin-mock-open-with-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).expect("a temp folder for the mock apps");
    let made = crate::fixture::seed_apps(&home);
    let dirs = crate::apps::AppDirs::under(&home);
    let chooser = crate::apps::Chooser::build(&dirs, &home.join("Pictures/dune-sunset-0412.jpg"));
    let _ = std::fs::remove_dir_all(&home);
    made.expect("seeding the mock apps");
    let query = match view {
        "open-with-search" => "edit",
        "open-with-empty" => "gimpp",
        _ => "",
    };
    let lines = chooser.lines(query);
    // The pick the live frames end on: GIMP, except where it is hidden.
    let picked = chooser
        .choices
        .iter()
        .position(|c| c.app.name == "GIMP")
        .filter(|_| view != "open-with-empty");
    let rows: Vec<crate::AppRow> = lines
        .iter()
        .map(|l| match *l {
            crate::apps::Line::Header(t) => crate::AppRow {
                header: true,
                name: t.into(),
                ..Default::default()
            },
            crate::apps::Line::App(i) => {
                let c = &chooser.choices[i];
                let image = match &c.icon {
                    crate::apps::Icon::Pixels { w, h, rgba } => Some(slint::Image::from_rgba8(
                        slint::SharedPixelBuffer::clone_from_slice(rgba, *w, *h),
                    )),
                    crate::apps::Icon::Svg(b) => slint::Image::load_from_svg_data(b).ok(),
                    crate::apps::Icon::None => None,
                };
                crate::AppRow {
                    header: false,
                    name: c.app.name.as_str().into(),
                    generic: c.app.generic.as_str().into(),
                    tag: if let Some(why) = &c.off {
                        why.as_str().into()
                    } else if c.is_default {
                        "Default".into()
                    } else {
                        "".into()
                    },
                    has_icon: image.is_some(),
                    icon: image.unwrap_or_default(),
                    picked: picked == Some(i),
                    off: c.off.is_some(),
                }
            }
        })
        .collect();
    ui.set_ow_title("Open \"dune-sunset-0412.jpg\" with".into());
    ui.set_ow_query(query.into());
    ui.set_ow_empty(if rows.is_empty() {
        format!("No apps match \"{query}\"").into()
    } else {
        "".into()
    });
    ui.set_ow_rows(ModelRc::new(Rc::new(VecModel::from(rows))));
    ui.set_ow_can_open(picked.is_some());
    ui.set_ow_always_label(chooser.always_label().into());
    ui.set_ow_always(view == "open-with-always");
}

pub fn known(view: &str) -> bool {
    matches!(
        view,
        "harness"
            | "browser-list"
            | "browser-list-compact"
            | "browser-grid-m"
            | "browser-grid-s"
            | "browser-grid-l"
            | "sidebar-collapsed"
            | "breadcrumb-overflow"
            | "path-edit"
            | "path-invalid"
            | "path-complete"
            | "search-results"
            | "search-no-results"
            | "empty-folder"
            | "permission-denied"
            | "device-unmounted"
            | "device-ejected"
            | "device-plugged"
            | "device-read-only"
            | "device-menu"
            | "device-busy-copy"
            | "device-busy-other"
            | "device-safe-unplug"
            | "device-partition-unplug"
            | "device-partitions-removed-elsewhere"
            | "device-unlock"
            | "device-unlock-wrong"
            | "device-locked"
            | "device-unlocking"
            | "device-unlock-error"
            | "phone-waiting"
            | "phone-row"
            | "phone-plugged"
            | "phone-still-waiting"
            | "phone-top-refused"
            | "phone-no-write"
            | "phone-no-trash"
            | "phone-busy-copy"
            | "phone-safe-unplug"
            | "camera-waiting"
            | "device-read-only-empty"
            | "device-removed-elsewhere"
            | "device-power-off"
            | "loading-large-dir"
            | "hidden-files-shown"
            | "confirm-trash"
            | "confirm-trash-no-trash"
            | "confirm-delete-permanent"
            | "conflict"
            | "conflict-all"
            | "progress-1"
            | "progress-3"
            | "progress-error"
            | "skipped"
            | "skipped-details"
            | "move-partial"
            | "merge-partial"
            | "merge-partial-expanded"
            | "move-refused"
            | "move-refused-unreadable"
            | "move-refused-unreadable-two"
            | "menu-file"
            | "menu-file-edge"
            | "menu-file-greyed"
            | "menu-file-phone"
            | "menu-keyboard"
            | "menu-typeahead"
            | "menu-submenu-keyboard"
            | "menu-background"
            | "menu-background-sort"
            | "menu-background-readonly"
            | "menu-background-new-file"
            | "menu-background-paste-reason"
            | "dialog-tab-unlock"
            | "dialog-tab-conflict"
            | "rename-inline"
            | "rename-collision"
            | "rename-invalid"
            | "rename-grid"
            | "properties"
            | "about"
            | "open-with"
            | "open-with-search"
            | "open-with-empty"
            | "open-with-always"
            | "open-with-480"
            | "props-folder-counting"
            | "props-folder-done"
            | "props-folder-partial"
            | "props-multi-folders"
            | "copy-path-done"
            | "copy-path-no-tool"
            | "rename-stranded"
            | "toast-stack"
            | "toast-stack-restored"
            | "toast-stack-two"
            | "toast-stack-more"
            | "toast-stack-expanded"
            | "toast-stack-expanded-top"
            | "toast-stack-expanded-bottom"
            | "toast-stack-short"
            | "toast-stack-wrap"
            | "shortcuts-browser"
            | "reduce-motion"
            | "theme-black-list"
            | "theme-black-grid"
            | "viewer-image"
            | "viewer-hidden"
            | "viewer-zoom-400"
            | "viewer-video"
            | "viewer-scrub"
            | "viewer-resume"
            | "viewer-info"
            | "viewer-slideshow"
            | "viewer-slideshow-controls"
            | "viewer-slideshow-paused"
            | "viewer-slideshow-interval"
            | "viewer-slideshow-end"
            | "slideshow-controls-480"
            | "viewer-info-exif"
            | "viewer-info-location-shown"
            | "viewer-info-exif-partial"
            | "viewer-info-no-exif"
            | "viewer-info-exif-480"
            | "viewer-heic"
            | "viewer-decoding"
            | "viewer-decode-error"
            | "viewer-raw"
            | "viewer-slideshow-raw"
            | "viewer-raw-error"
            | "browser-heic-raw-badges"
            | "shortcuts-viewer"
            | "theme-black-viewer"
            | "stats-overview"
            | "stats-treemap-drilled"
            | "stats-empty-trash"
            | "theme-black-stats"
            | "cut"
            | "dnd-copy"
            | "dnd-move"
            | "dnd-refused"
            | "conflict-live"
            | "merge-dialog"
            | "merge-nested-file"
            | "merge-fallback"
            | "merge-mixed"
            | "merge-self"
            | "merge-keep-both-dotted"
            | "merge-done"
            | "merge-refused"
            | "move-refused-many"
            | "progress"
            | "confirm-delete"
            | "undo"
            | "list-modified-sorted"
            | "list-name-natural"
            | "list-name-desc"
            | "watch-fallback"
            | "nav-pending"
            | "start-denied"
    )
}

pub fn paint(view: &str, theme: &Theme, size: (u32, u32), out: &Path) -> Result<()> {
    std::env::set_var("SLINT_SCALE_FACTOR", "1");
    let _ = slint::BackendSelector::new()
        .renderer_name("software".into())
        .select();
    let _ = slint::set_xdg_app_id("dev.skyguy.robin");
    let ui = AppWindow::new().map_err(|e| Error::Message(e.to_string()))?;
    crate::app::apply_theme(&ui, theme);
    ui.set_about_version(format!("v{}", env!("CARGO_PKG_VERSION")).into());
    if view == "harness" {
        ui.set_harness(true);
        ui.set_label("harness".into());
    } else {
        ui.set_harness(false);
        apply_scene(&ui, view);
        fileops_scene(&ui, view);
        // The list's columns follow its width, as the app's resize hook
        // sets them; without this a small frame keeps the 800px columns.
        ui.window()
            .set_size(slint::PhysicalSize::new(size.0, size.1));
        ui.global::<crate::Columns>().set_row_w(ui.get_content_w());
        // The pointer on the unmounted row's eject button, once the
        // window has its size.
        if view == "device-power-off" {
            crate::render::hover_at(&ui, 209.0, 336.0);
        }
        file_menu_scene(&ui, view, size);
    }
    crate::render::scroll_parked_stack(&ui, view);
    crate::render::snapshot(&ui, size, out)
}

/// Which pane state a frame shows. The loading frame must be `loading`:
/// only that state draws the placeholder rows instead of the listing.
fn scene_state(view: &str) -> &'static str {
    match view {
        "loading-large-dir" => "loading",
        "empty-folder" => "empty",
        "permission-denied" => "denied",
        "device-unmounted" => "unmounted",
        "device-ejected" => "ejected",
        "phone-waiting" | "phone-still-waiting" | "camera-waiting" => "phone-waiting",
        "device-read-only-empty" | "phone-no-write" => "read-only",
        "search-no-results" => "nosearch",
        _ => "files",
    }
}

fn apply_scene(ui: &AppWindow, view: &str) {
    let compact = view == "browser-list-compact";
    let grid = matches!(
        view,
        "browser-grid-m"
            | "browser-grid-s"
            | "browser-grid-l"
            | "theme-black-grid"
            | "browser-heic-raw-badges"
    );
    ui.set_compact(compact);
    ui.set_grid(grid);
    ui.set_collapsed(view == "sidebar-collapsed");
    let tile: f32 = match view {
        "browser-grid-s" => 112.0,
        "browser-grid-l" => 208.0,
        _ => 152.0,
    };
    ui.set_tile(tile);
    // The columns the mock grid lines hold, so the line is centred on
    // them and the last tile isn't pushed past the right edge.
    ui.set_grid_columns(match view {
        "browser-grid-s" => 6,
        "browser-grid-l" => 4,
        _ => 5,
    });
    let all_places = places(view);
    ui.set_places(ModelRc::new(Rc::new(VecModel::from(all_places.clone()))));
    ui.set_pinned_places(ModelRc::new(Rc::new(VecModel::from(
        all_places
            .iter()
            .filter(|p| p.section == 0)
            .cloned()
            .collect::<Vec<_>>(),
    ))));
    ui.set_device_places(ModelRc::new(Rc::new(VecModel::from(
        all_places
            .iter()
            .filter(|p| p.section == 1)
            .cloned()
            .collect::<Vec<_>>(),
    ))));
    ui.set_trash_places(ModelRc::new(Rc::new(VecModel::from(
        all_places
            .iter()
            .filter(|p| p.section == 2)
            .cloned()
            .collect::<Vec<_>>(),
    ))));
    let show_hidden = view == "hidden-files-shown";
    ui.set_hidden_on(show_hidden);
    ui.set_files(ModelRc::new(Rc::new(VecModel::from(files(show_hidden)))));
    ui.set_grid_rows(ModelRc::new(Rc::new(VecModel::from(grid_lines(view)))));
    ui.set_status_left(if show_hidden {
        "16 items · 1 hidden · 1 selected (6.2 MB)".into()
    } else {
        "15 items · 1 hidden · 1 selected (6.2 MB)".into()
    });
    ui.set_status_right("812 GB free of 1.8 TB".into());
    ui.set_status_free_short("812 GB free".into());
    ui.set_crumbs(if view == "breadcrumb-overflow" {
        "…  ›  Pictures  ›  tatooine-trip  ›  2026".into()
    } else {
        "~  ›  Pictures".into()
    });
    if view.starts_with("phone-") {
        ui.set_crumbs(match view {
            "phone-waiting" | "phone-still-waiting" | "phone-top-refused" => "Pixel 8".into(),
            "phone-no-write" => "Pixel 8  ›  …  ›  Android  ›  data".into(),
            _ => "Pixel 8  ›  Internal shared storage  ›  DCIM".into(),
        });
        // Inside a storage: that storage's free space, from gvfs.
        ui.set_status_right("12 GB free of 128 GB".into());
        ui.set_status_free_short("12 GB free".into());
    }
    if view == "camera-waiting" {
        ui.set_crumbs("Canon EOS R6".into());
    }
    if view == "device-read-only-empty" {
        ui.set_crumbs("SANDISK".into());
        ui.set_status_left("0 items".into());
        ui.set_status_right("42 GB free of 64 GB".into());
    }
    ui.set_path_text("/home/sky/Pictures".into());
    ui.set_search_query(if view == "search-no-results" {
        "kotlin".into()
    } else {
        "dune".into()
    });
    ui.set_search_count(if view == "search-results" {
        "2".into()
    } else {
        "0".into()
    });
    ui.set_state(scene_state(view).into());
    if view == "search-no-results" {
        ui.set_state_title("Nothing matches \"kotlin\"".into());
        ui.set_state_note("Searched 4 812 items in ~/Projects".into());
    }
    match view {
        "device-unmounted" => ui.set_state_title("SANDISK is not mounted".into()),
        "device-ejected" => ui.set_state_title("SANDISK was removed".into()),
        "device-read-only-empty" => {
            ui.set_state_title("SANDISK is read-only".into());
            ui.set_state_note("Files can be opened but not changed".into());
        }
        "phone-no-write" => {
            ui.set_state_title("Nothing can be added here".into());
            ui.set_state_note("Pixel 8 doesn't allow changes in Android/data".into());
            ui.set_state_glyph(crate::devices::Kind::Phone.glyph().into());
            ui.set_status_left("0 items".into());
        }
        "phone-waiting" | "phone-still-waiting" => {
            ui.set_state_title("Pixel 8".into());
            ui.set_state_note("Unlock your phone and allow file access".into());
            ui.set_status_left("".into());
            ui.set_status_right("".into());
            ui.set_status_free_short("".into());
        }
        "camera-waiting" => {
            ui.set_state_title("Canon EOS R6".into());
            ui.set_state_note(
                crate::app::waiting_note(crate::devices::Kind::Camera, "Canon EOS R6").into(),
            );
            ui.set_state_glyph(crate::devices::Kind::Camera.glyph().into());
            ui.set_status_left("".into());
            ui.set_status_right("".into());
            ui.set_status_free_short("".into());
        }
        _ => {}
    }
    if view == "permission-denied" {
        ui.set_state_title("No permission to open ~/secret".into());
        ui.set_state_note("Owned by root (drwx------)".into());
    }
    if view == "search-no-results" {
        ui.set_search_hidden_offer(true);
    }
    if view == "loading-large-dir" {
        // Placeholder rows stand in for the listing (no rows, no
        // selection) while the bar under the toolbar runs and the status
        // bar counts what's read.
        ui.set_reading(true);
        ui.set_nav_phase(0.45);
        ui.set_status_left("Reading… 18 240 items".into());
    }
    if view == "path-complete" {
        ui.set_completions(ModelRc::new(Rc::new(VecModel::from(
            ["Pictures", "Projects", "Public"]
                .map(slint::SharedString::from)
                .to_vec(),
        ))));
    }
    match view {
        "shortcuts-browser" | "shortcuts-viewer" => {
            ui.set_key_sections(ModelRc::new(Rc::new(VecModel::from(
                crate::menus::key_sections(view == "shortcuts-viewer", ""),
            ))));
        }
        _ => {}
    }
    if matches!(view, "conflict" | "conflict-all" | "dialog-tab-conflict") {
        ui.set_conflict_note(crate::app::cancel_note(false).into());
    }
    let kept = |path: &str, reason| crate::fsops::KeptEntry {
        path: path.into(),
        reason,
    };
    let mut blocked = vec![
        kept(
            "Projects/robin/vendor/fonts/Inter.ttf",
            crate::fsops::KeepReason::ReadOnlyFolder,
        ),
        kept(
            "Projects/robin/vendor/fonts/Mono.ttf",
            crate::fsops::KeepReason::ReadOnlyFolder,
        ),
    ];
    if view == "move-refused-unreadable" {
        blocked = vec![kept(
            "Projects/robin/.cache",
            crate::fsops::KeepReason::UnreadableFolder,
        )];
    }
    if view == "move-refused-unreadable-two" {
        blocked = vec![
            kept(
                "Projects/robin/.cache",
                crate::fsops::KeepReason::UnreadableFolder,
            ),
            kept(
                "Projects/robin/target/tmp",
                crate::fsops::KeepReason::UnreadableFolder,
            ),
        ];
    }
    let refused = crate::fsops::refusal("Projects", &blocked);
    ui.set_refusal_title(refused.title.as_str().into());
    ui.set_refusal_can_copy(refused.can_copy_instead);
    ui.set_dialog_focus(i32::from(refused.can_copy_instead));
    if view == "dialog-tab-conflict" {
        // Shift+Tab twice from the default [Skip]: the checkbox is first.
        ui.set_dialog_tab(true);
        ui.set_dialog_focus(4);
    }
    ui.set_refusal_dismiss(refused.dismiss_label.into());
    ui.set_refusal_notes(refused.note_count() as i32);
    ui.set_refusal_lines(ModelRc::new(Rc::new(VecModel::from(
        refused
            .lines
            .into_iter()
            .map(|l| RefusalLine {
                path: l.path.into(),
                note: l.note.unwrap_or_default().into(),
                head: false,
            })
            .collect::<Vec<_>>(),
    ))));
    let (tone, text, details, pinned) = toast(view);
    ui.set_toast_tone(tone.into());
    ui.set_toast_glyph(crate::app::toast_glyph(tone).into());
    ui.set_toast_text(text.into());
    crate::app::set_toast_rows(
        ui,
        &crate::app::detail_rows(&details, pinned, view == "merge-partial-expanded"),
    );
    ui.set_overlay(
        match view {
            "path-edit" => "path-edit",
            "path-invalid" => "path-invalid",
            "path-complete" => "path-complete",
            "search-results" | "search-no-results" => "search",
            "confirm-trash" => "trash",
            "confirm-delete" => "delete",
            "confirm-trash-no-trash" | "phone-no-trash" => "trash-no",
            "confirm-delete-permanent" => "delete",
            "conflict" | "dialog-tab-conflict" => "conflict",
            "conflict-all" => "conflict-all",
            "conflict-live"
            | "merge-dialog"
            | "merge-nested-file"
            | "merge-fallback"
            | "merge-mixed"
            | "merge-keep-both-dotted" => "conflict-live",
            "progress-1" => "progress-1",
            "progress-3" => "progress-3",
            "progress-error" => "progress-error",
            "skipped" => "skipped",
            "skipped-details" => "skipped-details",
            "move-partial" | "merge-partial" | "merge-partial-expanded" => "toast-details",
            "move-refused"
            | "move-refused-unreadable"
            | "move-refused-unreadable-two"
            | "move-refused-many" => "move-refused",
            "open-with" | "open-with-search" | "open-with-empty" | "open-with-always"
            | "open-with-480" => "open-with",
            "device-menu" => "menu-device",
            "device-unlock"
            | "device-unlock-wrong"
            | "device-unlocking"
            | "device-unlock-error"
            | "dialog-tab-unlock" => "unlock",
            "shortcuts-browser" | "shortcuts-viewer" => "shortcuts",
            "about" => "about",
            _ => "",
        }
        .into(),
    );
    ui.set_viewer(
        match view {
            "viewer-image" | "theme-black-viewer" | "shortcuts-viewer" => "image",
            "viewer-hidden" => "hidden",
            "viewer-zoom-400" => "zoom",
            "viewer-video" => "video",
            "viewer-scrub" => "scrub",
            "viewer-resume" => "resume",
            "viewer-info" => "info",
            "viewer-slideshow" => "slideshow",
            "viewer-slideshow-controls" | "slideshow-controls-480" => "slideshow-controls",
            "viewer-slideshow-paused" => "slideshow-paused",
            "viewer-slideshow-interval" => "slideshow-interval",
            "viewer-slideshow-end" => "slideshow-end",
            "viewer-info-exif" | "viewer-info-exif-480" => "info-exif",
            "viewer-info-location-shown" => "info-location-shown",
            "viewer-info-exif-partial" => "info-exif-partial",
            "viewer-info-no-exif" => "info-no-exif",
            "viewer-heic" => "heic",
            "viewer-decoding" => "decoding",
            "viewer-decode-error" => "decode-error",
            "viewer-raw" => "raw",
            "viewer-slideshow-raw" => "slideshow-raw",
            "viewer-raw-error" => "raw-error",
            _ => "",
        }
        .into(),
    );
    mock_info(ui, view);
    let stats_mode = match view {
        "stats-overview" | "theme-black-stats" => "overview",
        "stats-treemap-drilled" => "drilled",
        "stats-empty-trash" => "empty-trash",
        _ => "",
    };
    ui.set_stats_mode(stats_mode.into());
    if !stats_mode.is_empty() {
        crate::app::show_stats(
            ui,
            &mock_report(),
            "Scanned 16:10  ·  Rescan",
            false,
            &[std::path::PathBuf::from("/run/media/sky/SANDISK")],
        );
        if stats_mode == "drilled" {
            let weights: Vec<(String, u64)> = vec![
                ("raw-exports".into(), 180_000_000_000),
                ("tatooine-trip".into(), 140_000_000_000),
                ("speeder-run.mp4".into(), 52_000_000_000),
                ("cantina-band.heic".into(), 40_000_000_000),
            ];
            ui.set_map_cells(ModelRc::new(Rc::new(VecModel::from(
                crate::app::map_cells(&weights, 623.0, 300.0),
            ))));
            ui.set_stat_tree_title("LARGEST FOLDERS   ›   Videos".into());
        }
    }
}

/// The info panel's rows for the viewer-info mocks (DESIGN §5): FILE
/// always, CAMERA and LOCATION as the photo's EXIF has them, made by the
/// same formatting the live panel uses.
fn mock_info(ui: &AppWindow, view: &str) {
    use crate::photo::{camera_name, exposure_line, focal_line, Location};
    let facts = |rows: Vec<(String, String)>| -> ModelRc<crate::Fact> {
        ModelRc::new(Rc::new(VecModel::from(
            rows.into_iter()
                .map(|(k, v)| crate::app::fact_row(&k, &v))
                .collect::<Vec<_>>(),
        )))
    };
    let s = |k: &str, v: &str| (k.to_string(), v.to_string());
    let png = view == "viewer-info-no-exif";
    let phone = view == "viewer-info-exif-partial";
    let heic = view == "viewer-heic";
    let raw = view == "viewer-raw";
    let (name, dims, size) = if raw {
        ("tatooine-dawn.dng", "320 × 240 (preview)", "8.5 KB")
    } else if heic {
        ("cantina-band.heic", "1024 × 1024", "10.7 KB")
    } else if png {
        ("speeder-frame.png", "1920 × 1080", "1.4 MB")
    } else if phone {
        ("PXL_20261102_091244.jpg", "4080 × 3072", "3.1 MB")
    } else {
        ("dune-sunset-0412.jpg", "6000 × 4000", "6.2 MB")
    };
    ui.set_view_name(name.into());
    ui.set_view_dir("~/Pictures/tatooine-trip".into());
    ui.set_view_facts(facts(vec![
        s("Size", size),
        s(
            "Type",
            if raw {
                "RAW image (DNG)"
            } else if heic {
                "HEIC image"
            } else if png {
                "PNG"
            } else {
                "JPEG"
            },
        ),
        s("Dimensions", dims),
        s("Modified", "2026-10-30 15:41"),
    ]));
    let camera: Vec<(String, String)> = if raw {
        vec![s("Camera", "Robin TestCam")]
    } else if heic {
        vec![
            (
                "Camera".into(),
                camera_name(Some("Apple".into()), Some("iPhone 13 Pro".into())).unwrap_or_default(),
            ),
            (
                "Exposure".into(),
                exposure_line(Some(1.0 / 60.0), Some(1.5), Some(250)).unwrap_or_default(),
            ),
            (
                "Focal".into(),
                focal_line(Some(5.7), Some(26)).unwrap_or_default(),
            ),
            s("Taken", "2026-11-02 09:12"),
        ]
    } else if png {
        Vec::new()
    } else if phone {
        vec![
            (
                "Camera".into(),
                camera_name(Some("Google".into()), Some("Pixel 8".into())).unwrap_or_default(),
            ),
            (
                "Exposure".into(),
                exposure_line(Some(1.0 / 120.0), Some(1.7), Some(64)).unwrap_or_default(),
            ),
            (
                "Focal".into(),
                focal_line(Some(6.9), Some(26)).unwrap_or_default(),
            ),
            s("Taken", "2026-11-02 09:12"),
        ]
    } else {
        vec![
            s("Camera", "Canon EOS R6"),
            s("Lens", "RF24-105mm F4 L IS USM"),
            (
                "Exposure".into(),
                exposure_line(Some(1.0 / 250.0), Some(4.0), Some(400)).unwrap_or_default(),
            ),
            (
                "Focal".into(),
                focal_line(Some(50.0), Some(50)).unwrap_or_default(),
            ),
            s("Flash", "Fired"),
            s("Taken", "2026-10-30 15:41"),
        ]
    };
    ui.set_view_camera(facts(camera));
    let has_location = !png && !phone && !heic && !raw;
    let shown = view == "viewer-info-location-shown";
    ui.set_view_has_location(has_location);
    ui.set_view_location_shown(shown);
    let here = Location {
        lat: 23.0225,
        lon: 72.5714,
        alt: Some(53.0),
    };
    ui.set_view_location(facts(if has_location && shown {
        here.rows()
    } else {
        Vec::new()
    }));
}

/// The hand-filled overview the mock frames show.
fn mock_report() -> crate::stats::Report {
    const GB: u64 = 1_000_000_000;
    let disk = |name: &str, mount: &str, total: u64, free: u64| crate::stats::Disk {
        name: name.into(),
        mount: mount.into(),
        total,
        free,
    };
    let top = [
        ("Videos", 412),
        ("Projects", 188),
        ("Pictures", 141),
        ("Downloads", 96),
        ("Games", 61),
        ("Music", 58),
        ("Documents", 31),
        (".cache", 22),
        ("Mail", 9),
        ("notes", 14),
        ("misc", 10),
    ];
    crate::stats::Report {
        disks: vec![
            disk("r2-root", "/", 1_800 * GB, 812 * GB),
            disk("archive", "/mnt/archive", 4_000 * GB, 362 * GB),
            disk("SANDISK", "/run/media/sky/SANDISK", 64 * GB, 42 * GB),
        ],
        home: crate::stats::Scan {
            total_bytes: 1_042 * GB,
            top: top.iter().map(|(n, g)| (n.to_string(), g * GB)).collect(),
            kinds: [
                (1_840, 412 * GB),
                (48_210, 163 * GB),
                (312_064, 162 * GB),
                (612, 88 * GB),
                (6_120, 58 * GB),
                (9_870, 31 * GB),
                (21_400, 128 * GB),
            ],
            skipped: [
                "/home/sky/.local/share/containers",
                "/home/sky/Vault",
                "/home/sky/.gnupg",
            ]
            .map(std::path::PathBuf::from)
            .to_vec(),
            other_drives: ["/home/sky/mnt/archive", "/home/sky/Games/ssd"]
                .map(std::path::PathBuf::from)
                .to_vec(),
            ..Default::default()
        },
        trash_bytes: 4_700_000_000,
        trash_items: 2_318,
        cache_bytes: 1_400_000_000,
        cache_parts: vec![
            ("thumbnails".into(), 212_000_000),
            ("mpv".into(), 38_000_000),
        ],
    }
}

/// Tone, line, and details for the transfer toasts.
fn toast(view: &str) -> (&'static str, String, Vec<String>, bool) {
    use crate::fsops::{KeepReason, KeptEntry};
    let kept = |path: &str, reason| KeptEntry {
        path: path.into(),
        reason,
    };
    match view {
        "move-partial" => {
            let report = crate::fsops::TransferReport {
                moved: 212,
                skipped: Vec::new(),
                left_behind: vec![
                    kept("Projects/robin/vendor/fonts", KeepReason::ReadOnlyFolder),
                    kept("Projects/robin/vendor/icons", KeepReason::ReadOnlyFolder),
                ],
                ..Default::default()
            };
            ("warning", report.summary(), report.details(), false)
        }
        "merge-partial" | "merge-partial-expanded" => {
            let mut missing = vec!["raw-exports/IMG_4432.CR3".to_string()];
            missing.extend((4433..4449).map(|n| format!("raw-exports/IMG_{n}.CR3")));
            let out = crate::ops::Outcome {
                report: crate::fsops::TransferReport {
                    moved: 31,
                    merges: vec![crate::fsops::PartialMerge {
                        into: "raw-exports".into(),
                        merged: 31,
                        total: 48,
                        error: "raw-exports/IMG_4432.CR3: No space left on device (os error 28)"
                            .into(),
                        missing,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                ..Default::default()
            };
            let t = out.toast(crate::ops::JobKind::Copy);
            (t.tone, t.text, t.details, t.pinned)
        }
        _ => {
            let report = skipped_report();
            ("", report.summary(), report.details(), false)
        }
    }
}

/// The report a cross-device move of ~/Projects to SANDISK would produce.
fn skipped_report() -> crate::fsops::TransferReport {
    use crate::fsops::{SkipReason, SkippedEntry, TransferReport};
    let skip = |path: &str, reason| SkippedEntry {
        path: path.into(),
        reason,
    };
    TransferReport {
        moved: 212,
        skipped: vec![
            skip("Projects/robin/target/mnt", SkipReason::MountPoint),
            skip("Projects/robin/.cache/build.fifo", SkipReason::Fifo),
            skip("Projects/r2-d2/run/agent.sock", SkipReason::Socket),
        ],
        left_behind: Vec::new(),
        ..Default::default()
    }
}

/// The folder a view shows as open.
fn open_folder(view: &str) -> &'static str {
    match view {
        "empty-folder" => "~/Pictures/empty",
        "start-denied" => "~/secret",
        v if v.starts_with("phone-") => "Pixel 8",
        "camera-waiting" => "Canon EOS R6",
        "device-read-only-empty" => "SANDISK",
        _ => "~/Pictures",
    }
}

/// The pinned sidebar entry that is the open folder itself, if any. A
/// folder inside an entry (or outside all of them) highlights nothing.
pub fn sidebar_entry(open: &str, pinned: &[&'static str]) -> Option<&'static str> {
    pinned.iter().copied().find(|name| {
        let path = if *name == "Home" {
            "~".to_string()
        } else {
            format!("~/{name}")
        };
        path == open
    })
}

fn places(view: &str) -> Vec<Place> {
    let mut rows = vec![
        place(PlaceSpec {
            glyph: "󰋜",
            name: "Home",
            count: "",
            section: 0,
            selected: false,
            usage: -1.0,
            level: 0,
        }),
        place(PlaceSpec {
            glyph: "󰇄",
            name: "Desktop",
            count: "4",
            section: 0,
            selected: false,
            usage: -1.0,
            level: 0,
        }),
        place(PlaceSpec {
            glyph: "󰈙",
            name: "Documents",
            count: "212",
            section: 0,
            selected: false,
            usage: -1.0,
            level: 0,
        }),
        place(PlaceSpec {
            glyph: "󰇚",
            name: "Downloads",
            count: "38",
            section: 0,
            selected: false,
            usage: -1.0,
            level: 0,
        }),
        place(PlaceSpec {
            glyph: "󰉏",
            name: "Pictures",
            count: "1 204",
            section: 0,
            selected: false,
            usage: -1.0,
            level: 0,
        }),
        place(PlaceSpec {
            glyph: "󰕧",
            name: "Videos",
            count: "96",
            section: 0,
            selected: false,
            usage: -1.0,
            level: 0,
        }),
        place(PlaceSpec {
            glyph: "󰋊",
            name: "r2-root",
            count: "58%",
            section: 1,
            selected: false,
            usage: 0.58,
            level: 0,
        }),
        place(PlaceSpec {
            glyph: "󰋊",
            name: "archive",
            count: "91%",
            section: 1,
            selected: false,
            usage: 0.91,
            level: 1,
        }),
        place(PlaceSpec {
            glyph: "󰕓",
            name: "SANDISK",
            count: "34%",
            section: 1,
            selected: false,
            usage: 0.34,
            level: 0,
        }),
        place(PlaceSpec {
            glyph: "󰩺",
            name: "Trash",
            count: "2 318",
            section: 2,
            selected: false,
            usage: -1.0,
            level: 0,
        }),
    ];
    // Plugged in but not mounted (DESIGN §2): muted name, no bar.
    if matches!(
        view,
        "device-unmounted"
            | "device-plugged"
            | "dialog-tab-unlock"
            | "device-unlock"
            | "device-unlock-wrong"
            | "device-power-off"
            | "device-locked"
            | "device-unlocking"
            | "device-unlock-error"
    ) {
        if let Some(disk) = rows.iter_mut().find(|row| row.name == "SANDISK") {
            disk.count = "".into();
            disk.usage = -1.0;
            disk.dim = true;
        }
    }
    // Encrypted and locked: the lock glyph in place of the USB one.
    if matches!(
        view,
        "device-unlock"
            | "dialog-tab-unlock"
            | "device-unlock-wrong"
            | "device-locked"
            | "device-unlocking"
            | "device-unlock-error"
    ) {
        if let Some(disk) = rows.iter_mut().find(|row| row.name == "SANDISK") {
            disk.glyph = crate::devices::LOCK_GLYPH.into();
        }
    }
    if matches!(view, "device-read-only" | "device-read-only-empty") {
        if let Some(disk) = rows.iter_mut().find(|row| row.name == "SANDISK") {
            disk.pill = "Read-only".into();
            disk.selected = view == "device-read-only-empty";
        }
    }
    // Pulled out, or ejected: the row is gone.
    if matches!(
        view,
        "device-ejected"
            | "device-safe-unplug"
            | "device-removed-elsewhere"
            | "device-partition-unplug"
            | "device-partitions-removed-elsewhere"
    ) {
        rows.retain(|row| row.name != "SANDISK");
    }
    // A phone (and, in phone-row, a camera) below the drives. Muted while
    // it waits for access; gone once ejected.
    if view.starts_with("phone-") && view != "phone-safe-unplug" {
        let at = rows
            .iter()
            .position(|r| r.section == 2)
            .unwrap_or(rows.len());
        let waiting = matches!(view, "phone-waiting" | "phone-still-waiting");
        let mut add = vec![Place {
            glyph: crate::devices::Kind::Phone.glyph().into(),
            name: "Pixel 8".into(),
            count: "".into(),
            selected: view != "phone-plugged",
            usage: -1.0,
            level: 0,
            section: 1,
            dim: waiting || view == "phone-plugged",
            eject: true,
            pill: "".into(),
        }];
        if view == "phone-row" {
            add.push(Place {
                glyph: crate::devices::Kind::Camera.glyph().into(),
                name: "Canon EOS R6".into(),
                count: "".into(),
                selected: false,
                usage: -1.0,
                level: 0,
                section: 1,
                dim: true,
                eject: true,
                pill: "".into(),
            });
        }
        for (i, p) in add.into_iter().enumerate() {
            rows.insert(at + i, p);
        }
    }
    // A camera that isn't on or in PTP mode: its row, muted and open.
    if view == "camera-waiting" {
        let at = rows
            .iter()
            .position(|r| r.section == 2)
            .unwrap_or(rows.len());
        rows.insert(
            at,
            Place {
                glyph: crate::devices::Kind::Camera.glyph().into(),
                name: "Canon EOS R6".into(),
                count: "".into(),
                selected: true,
                usage: -1.0,
                level: 0,
                section: 1,
                dim: true,
                eject: true,
                pill: "".into(),
            },
        );
    }
    let pinned: Vec<&'static str> = [
        "Home",
        "Desktop",
        "Documents",
        "Downloads",
        "Pictures",
        "Videos",
    ]
    .to_vec();
    let pick = sidebar_entry(open_folder(view), &pinned);
    for r in rows.iter_mut().filter(|r| r.section == 0) {
        r.selected = pick == Some(r.name.as_str());
    }
    rows
}

struct PlaceSpec<'a> {
    glyph: &'a str,
    name: &'a str,
    count: &'a str,
    section: i32,
    selected: bool,
    usage: f32,
    level: i32,
}

fn place(spec: PlaceSpec<'_>) -> Place {
    Place {
        glyph: spec.glyph.into(),
        name: spec.name.into(),
        count: spec.count.into(),
        selected: spec.selected,
        usage: spec.usage,
        level: spec.level,
        section: spec.section,
        dim: false,
        // Removable drives (the USB glyph) can be ejected.
        eject: spec.glyph == "󰕓",
        pill: "".into(),
    }
}

fn files(show_hidden: bool) -> Vec<Row> {
    let mut rows = vec![
        row(
            "󰉋",
            "raw-exports",
            "48 items",
            "Folder",
            "2026-10-28 09:12",
            false,
            false,
            false,
            1,
            "",
        ),
        row(
            "󰉋",
            "tatooine-trip",
            "312 items",
            "Folder",
            "2026-10-12 21:40",
            false,
            false,
            false,
            1,
            "",
        ),
        row(
            "󰈟",
            "dune-sunset-0412.jpg",
            "6.2 MB",
            "JPEG image",
            "3h ago",
            true,
            false,
            false,
            0,
            "",
        ),
        row(
            "󰈟",
            "dune-sunset-0413.jpg",
            "6.0 MB",
            "JPEG image",
            "3h ago",
            false,
            true,
            false,
            0,
            "",
        ),
        row(
            "󰕧",
            "speeder-run.mp4",
            "412 MB",
            "MP4 video",
            "2026-10-29 17:05",
            false,
            false,
            false,
            1,
            "",
        ),
        row(
            "󰈟",
            "cantina-band.heic",
            "3.1 MB",
            "HEIC image",
            "2026-10-27 11:30",
            false,
            false,
            false,
            0,
            "HEIC",
        ),
        row(
            "󰈦",
            "droid-manual.pdf",
            "18.4 MB",
            "PDF",
            "2026-10-02 08:44",
            false,
            false,
            false,
            2,
            "",
        ),
        row(
            "󰗄",
            "holo-backup.tar.zst",
            "2.3 GB",
            "Archive",
            "2026-09-30 23:01",
            false,
            false,
            false,
            3,
            "",
        ),
        row(
            "\u{e6b2}",
            "palette.toml",
            "3.4 KB",
            "TOML",
            "2026-10-30 18:20",
            false,
            false,
            false,
            1,
            "",
        ),
        row(
            "\u{f0354}",
            "shot-list.md",
            "1.2 KB",
            "Markdown",
            "2026-10-21 14:02",
            false,
            false,
            false,
            0,
            "",
        ),
        row(
            "󰎆",
            "binary-sunset.flac",
            "38 MB",
            "FLAC audio",
            "2026-08-14 19:55",
            false,
            false,
            false,
            1,
            "",
        ),
        row(
            "󰈔",
            "mos-eisley.xcf",
            "88 MB",
            "Unknown",
            "2026-07-03 10:10",
            false,
            false,
            false,
            4,
            "",
        ),
        row(
            "󰈟",
            "r2-portrait-001.png",
            "9.8 MB",
            "PNG image",
            "2026-06-19 16:48",
            false,
            false,
            false,
            0,
            "",
        ),
    ];
    if show_hidden {
        rows.push(row(
            "󰉋",
            ".thumbs-old",
            "9 items",
            "Folder",
            "2026-05-02 12:00",
            false,
            false,
            true,
            1,
            "",
        ));
    }
    rows
}

#[allow(clippy::too_many_arguments)]
fn row(
    glyph: &str,
    name: &str,
    size: &str,
    kind: &str,
    modified: &str,
    selected: bool,
    hovered: bool,
    hidden: bool,
    role: i32,
    badge: &str,
) -> Row {
    Row {
        glyph: glyph.into(),
        name: name.into(),
        size: size.into(),
        kind: kind.into(),
        modified: modified.into(),
        selected,
        hovered,
        hidden,
        role,
        badge: badge.into(),
        cut: false,
        drop: false,
        drop_refused: false,
    }
}

fn grid_lines(view: &str) -> Vec<GridLine> {
    let cols: usize = match view {
        "browser-grid-s" => 6,
        "browser-grid-l" => 4,
        _ => 5,
    };
    let cells = [
        ("󰉋", "raw-exports", 1, "", false, false),
        ("󰉋", "tatooine-trip", 1, "", false, false),
        ("󰈟", "dune-sunset-0412.jpg", 0, "", true, false),
        ("󰈟", "dune-sunset-0413.jpg", 0, "", false, true),
        ("󰕧", "speeder-run.mp4", 1, "04:30", false, false),
        ("󰈟", "cantina-band.heic", 0, "HEIC", false, false),
        ("󰈦", "droid-manual.pdf", 2, "PDF", false, false),
        ("󰗄", "holo-backup.tar.zst", 3, "ZST", false, false),
        ("\u{e6b2}", "palette.toml", 1, "TOML", false, false),
        ("\u{f0354}", "shot-list.md", 0, "MD", false, false),
        ("󰎆", "binary-sunset.flac", 1, "FLAC", false, false),
        ("󰈔", "mos-eisley.xcf", 4, "XCF", false, false),
        (
            "󰈟",
            "lars homestead family portrait final.jpg",
            0,
            "",
            false,
            false,
        ),
    ];
    let raw_cells = [
        ("󰉋", "raw-exports", 1, "", false, false),
        ("󰉋", "tatooine-trip", 1, "", false, false),
        ("󰈟", "dune-sunset-0412.jpg", 0, "", false, false),
        ("󰈟", "cantina-band.heic", 0, "HEIC", false, false),
        ("󰈟", "tatooine-dawn.dng", 0, "RAW", true, false),
        ("󰈟", "tatooine-dusk.dng", 0, "RAW", false, false),
        ("󰕧", "speeder-run.mp4", 1, "04:30", false, false),
        ("󰈦", "droid-manual.pdf", 2, "PDF", false, false),
    ];
    let cells: &[_] = if view == "browser-heic-raw-badges" {
        &raw_cells
    } else {
        &cells
    };
    cells
        .chunks(cols)
        .enumerate()
        .map(|(i, chunk)| {
            let mut line = empty_line();
            line.n = chunk.len() as i32;
            line.first = (i * cols) as i32;
            for (index, cell) in chunk.iter().enumerate() {
                set_cell(
                    &mut line, index, cell.0, cell.1, cell.2, cell.3, cell.4, cell.5,
                );
            }
            line
        })
        .collect()
}

pub(crate) fn empty_line() -> GridLine {
    let blank = slint::SharedString::default();
    GridLine {
        n: 0,
        first: 0,
        g0: blank.clone(),
        n0: blank.clone(),
        r0: 0,
        b0: blank.clone(),
        s0: false,
        h0: false,
        f0: false,
        g1: blank.clone(),
        n1: blank.clone(),
        r1: 0,
        b1: blank.clone(),
        s1: false,
        h1: false,
        f1: false,
        g2: blank.clone(),
        n2: blank.clone(),
        r2: 0,
        b2: blank.clone(),
        s2: false,
        h2: false,
        f2: false,
        g3: blank.clone(),
        n3: blank.clone(),
        r3: 0,
        b3: blank.clone(),
        s3: false,
        h3: false,
        f3: false,
        g4: blank.clone(),
        n4: blank.clone(),
        r4: 0,
        b4: blank.clone(),
        s4: false,
        h4: false,
        f4: false,
        g5: blank.clone(),
        n5: blank.clone(),
        r5: 0,
        b5: blank,
        s5: false,
        h5: false,
        f5: false,
        t0: slint::Image::default(),
        t1: slint::Image::default(),
        t2: slint::Image::default(),
        t3: slint::Image::default(),
        t4: slint::Image::default(),
        t5: slint::Image::default(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn set_cell(
    line: &mut GridLine,
    index: usize,
    glyph: &str,
    name: &str,
    role: i32,
    badge: &str,
    selected: bool,
    hovered: bool,
) {
    let g = slint::SharedString::from(glyph);
    let n = slint::SharedString::from(name);
    let b = slint::SharedString::from(badge);
    match index {
        0 => {
            line.g0 = g;
            line.n0 = n;
            line.r0 = role;
            line.b0 = b;
            line.s0 = selected;
            line.h0 = hovered;
        }
        1 => {
            line.g1 = g;
            line.n1 = n;
            line.r1 = role;
            line.b1 = b;
            line.s1 = selected;
            line.h1 = hovered;
        }
        2 => {
            line.g2 = g;
            line.n2 = n;
            line.r2 = role;
            line.b2 = b;
            line.s2 = selected;
            line.h2 = hovered;
        }
        3 => {
            line.g3 = g;
            line.n3 = n;
            line.r3 = role;
            line.b3 = b;
            line.s3 = selected;
            line.h3 = hovered;
        }
        4 => {
            line.g4 = g;
            line.n4 = n;
            line.r4 = role;
            line.b4 = b;
            line.s4 = selected;
            line.h4 = hovered;
        }
        _ => {
            line.g5 = g;
            line.n5 = n;
            line.r5 = role;
            line.b5 = b;
            line.s5 = selected;
            line.h5 = hovered;
        }
    }
}

/// The file menu, inline rename and Properties frames. Runs once the
/// window has its size, so the edge frame can open the menu in the corner.
fn file_menu_scene(ui: &AppWindow, view: &str, size: (u32, u32)) {
    use crate::menus::{file_menu_for, FileCtx};
    use slint::Model;
    // The menu's one highlight, on the line with this label.
    let focus_on = |label: &str| {
        let items = ui.get_file_menu_items();
        let at = (0..items.row_count())
            .find(|&i| items.row_data(i).is_some_and(|m| m.label == label))
            .map_or(-1, |i| i as i32);
        ui.set_menu_focus(at);
    };
    let menu = |ctx: FileCtx, at: (f32, f32), tip: Option<&str>| {
        let lines = file_menu_for(&ctx, false);
        let tip_line = tip
            .and_then(|t| lines.iter().position(|l| l.0.label == t))
            .map_or(-1, |i| i as i32);
        let items: Vec<_> = lines.into_iter().map(|l| l.0).collect();
        ui.set_file_menu_items(ModelRc::new(Rc::new(VecModel::from(items))));
        ui.set_menu_at_x(at.0);
        ui.set_menu_at_y(at.1);
        ui.set_menu_tip_line(tip_line);
        ui.set_overlay("menu-file".into());
    };
    let select = |names: &[&str]| {
        let mut rows = files(false);
        for r in &mut rows {
            r.selected = names.contains(&r.name.as_str());
            r.hovered = false;
        }
        ui.set_files(ModelRc::new(Rc::new(VecModel::from(rows))));
        if names.is_empty() {
            ui.set_status_left("15 items · 1 hidden".into());
        } else if names.len() > 1 {
            ui.set_status_left(format!("15 items · 1 hidden · {} selected", names.len()).into());
        }
    };
    let index = |name: &str| {
        let rows = ui.get_files();
        (0..rows.row_count())
            .find(|&i| rows.row_data(i).is_some_and(|r| r.name == name))
            .map_or(-1, |i| i as i32)
    };
    let one = FileCtx {
        count: 1,
        can_paste: true,
        ..FileCtx::default()
    };
    let photo = "dune-sunset-0412.jpg";
    match view {
        "menu-file" => {
            select(&[photo]);
            menu(one, (280.0, 150.0), None);
        }
        // Opened in the bottom-right corner: it flips up and left.
        "menu-file-edge" => {
            select(&["r2-portrait-001.png"]);
            menu(one, (size.0 as f32 - 24.0, size.1 as f32 - 40.0), None);
        }
        // Opened with the Menu key on the photo: the first line is
        // focused, then ↓ seven times to Rename, past Set as wallpaper,
        // Annotate and Share (the greyed Paste is skipped).
        "menu-keyboard" => {
            select(&[photo]);
            let one = FileCtx { image: true, ..one };
            menu(one, (280.0, 150.0), None);
            focus_on("Rename");
        }
        // "co" typed: Copy. The word has no frame of its own; the line
        // it lands on is the whole result.
        "menu-typeahead" => {
            select(&[photo]);
            let one = FileCtx { image: true, ..one };
            menu(one, (280.0, 150.0), None);
            focus_on("Copy");
        }
        // The background menu, opened by right-clicking empty space: no
        // line focused until the first arrow key.
        "menu-background" => {
            select(&[]);
            bg_menu(
                ui,
                crate::menus::BgCtx::default(),
                (520.0, 330.0),
                &[],
                None,
            );
        }
        // Opened with the Menu key, ↓ to Sort by and → into it: the parent
        // line stays lit and Name is focused.
        "menu-background-sort" | "menu-submenu-keyboard" => {
            select(&[]);
            let ctx = crate::menus::BgCtx::default();
            let line = crate::menus::background_menu_for(&ctx, false)
                .iter()
                .position(|n| n.item.label == "Sort by")
                .unwrap_or(0);
            bg_menu(ui, ctx, (240.0, 130.0), &[line, 0], None);
        }
        // SANDISK is read-only: New and Paste are greyed, New folder's
        // reason pinned as a hover would show it.
        "menu-background-readonly" => {
            select(&[]);
            let ctx = crate::menus::BgCtx {
                write: Some("SANDISK is read-only".into()),
                ..crate::menus::BgCtx::default()
            };
            bg_menu(ui, ctx, (520.0, 330.0), &[], Some("New folder"));
        }
        // New file › From template › open to the third level, first
        // template focused.
        "menu-background-new-file" => {
            select(&[]);
            let ctx = crate::menus::BgCtx {
                templates: ["Invoice.md", "Letter.md", "Notes.txt"]
                    .into_iter()
                    .map(std::ffi::OsString::from)
                    .collect(),
                ..crate::menus::BgCtx::default()
            };
            let bg = crate::menus::background_menu_for(&ctx, false);
            let new_file = bg
                .iter()
                .position(|n| n.item.label == "New file")
                .unwrap_or(1);
            let from = bg
                .get(new_file)
                .and_then(|n| n.kids.iter().position(|k| k.item.label == "From template"))
                .unwrap_or(2);
            bg_menu(ui, ctx, (280.0, 150.0), &[new_file, from, 0], None);
        }
        // Nothing to paste: Paste is greyed, its reason pinned as a
        // hover would show it.
        "menu-background-paste-reason" => {
            select(&[]);
            let ctx = crate::menus::BgCtx {
                can_paste: false,
                ..crate::menus::BgCtx::default()
            };
            bg_menu(ui, ctx, (520.0, 330.0), &[], Some("Paste"));
        }
        "menu-file-greyed" => {
            select(&[photo, "dune-sunset-0413.jpg"]);
            let ctx = FileCtx { count: 2, ..one };
            menu(ctx, (280.0, 150.0), Some("Rename"));
        }
        "menu-file-phone" => {
            select(&[photo]);
            let ctx = FileCtx {
                no_trash: true,
                rename: Some("Pixel 8 doesn't allow renaming in DCIM".into()),
                ..one
            };
            menu(ctx, (280.0, 150.0), Some("Rename"));
        }
        "rename-inline" | "rename-collision" | "rename-invalid" | "rename-grid" => {
            select(&[photo]);
            ui.set_overlay("".into());
            if view == "rename-grid" {
                ui.set_grid(true);
            }
            let (text, error) = match view {
                "rename-collision" | "rename-grid" => (
                    "dune-sunset-0413.jpg",
                    crate::rename::Problem::Taken {
                        name: "dune-sunset-0413.jpg".into(),
                        dir: false,
                    }
                    .text(),
                ),
                "rename-invalid" => ("dune/sunset.jpg", crate::rename::Problem::Slash.text()),
                _ => (photo, String::new()),
            };
            ui.set_rename_text(text.into());
            ui.set_rename_stem(crate::rename::stem_len(text, false) as i32);
            ui.set_rename_error(error.into());
            ui.set_rename_at(index(photo));
        }
        "copy-path-done"
        | "copy-path-no-tool"
        | "rename-stranded"
        | "toast-stack"
        | "toast-stack-restored"
        | "toast-stack-two"
        | "toast-stack-more"
        | "toast-stack-expanded"
        | "toast-stack-expanded-top"
        | "toast-stack-expanded-bottom"
        | "toast-stack-short"
        | "toast-stack-wrap" => {
            use crate::clipboard::{paths_toast, Outcome};
            if view == "copy-path-done" || view == "copy-path-no-tool" {
                // Two paths copied: two rows selected, and the status bar
                // says so.
                select(&[photo, "dune-sunset-0413.jpg"]);
                ui.set_status_left("15 items · 1 hidden · 2 selected (12.2 MB)".into());
            } else {
                select(&[photo]);
            }
            let hidden = ".robin-rename-4127-0-dune-sunset-0412.jpg";
            let hidden_b = ".robin-rename-4127-0-dune-sunset-0413.jpg";
            let stranded = ("danger", crate::app::STRANDED_HEAD.to_string());
            let (tone, text) = match view {
                "copy-path-done" => paths_toast(&Outcome::Copied, 2),
                "copy-path-no-tool" => paths_toast(&Outcome::NoTool, 2),
                "toast-stack"
                | "toast-stack-two"
                | "toast-stack-more"
                | "toast-stack-expanded"
                | "toast-stack-expanded-top"
                | "toast-stack-expanded-bottom"
                | "toast-stack-short"
                | "toast-stack-wrap" => paths_toast(&Outcome::Copied, 1),
                _ => stranded.clone(),
            };
            ui.set_overlay("".into());
            ui.set_toast_on(true);
            ui.set_toast_tone(tone.into());
            ui.set_toast_glyph(crate::app::toast_glyph(tone).into());
            ui.set_toast_text(text.into());
            let sticky = matches!(view, "rename-stranded" | "toast-stack-restored");
            ui.set_toast_action(
                if sticky {
                    crate::app::TOAST_DISMISS
                } else {
                    ""
                }
                .into(),
            );
            let details = if sticky {
                vec![hidden.to_string()]
            } else {
                Vec::new()
            };
            crate::app::set_toast_rows(ui, &crate::app::detail_rows(&details, true, false));
            ui.set_toast_open(sticky);
            if view == "toast-stack"
                || view == "toast-stack-two"
                || view == "toast-stack-more"
                || view == "toast-stack-expanded"
                || view == "toast-stack-expanded-top"
                || view == "toast-stack-expanded-bottom"
                || view == "toast-stack-short"
                || view == "toast-stack-wrap"
            {
                // Parked sticky toasts stay fully visible under the newer
                // one, 8px apart, with the hidden name in `text` and
                // [Dismiss] still shown. Newest is nearest the current
                // toast; older ones past the cap sit in parked-more.
                let card = |name: &str| {
                    crate::app::parked_card(&crate::toast::sticky(
                        crate::app::STRANDED_HEAD,
                        name,
                        crate::app::TOAST_DISMISS,
                    ))
                };
                let pin = |n: u32| format!(".robin-rename-4127-0-dune-sunset-041{n}.jpg");
                // Newest first, matching bind_toasts.
                let (parked, more, footer) = match view {
                    "toast-stack-two" => (vec![card(hidden_b), card(hidden)], 0, ""),
                    "toast-stack-more" => (
                        vec![card(&pin(6)), card(&pin(5)), card(&pin(4))],
                        2,
                        "+2 more",
                    ),
                    "toast-stack-expanded"
                    | "toast-stack-expanded-top"
                    | "toast-stack-expanded-bottom" => (
                        (2..=9).rev().map(|n| card(&pin(n))).collect(),
                        0,
                        crate::toast::SHOW_FEWER,
                    ),
                    "toast-stack-short" => (vec![card(&pin(6))], 4, "+4 more"),
                    "toast-stack-wrap" => {
                        let wrap = crate::app::parked_card(&crate::toast::Toast {
                            tone: "danger".into(),
                            text: crate::toast::WRAP_SAMPLE.into(),
                            action: crate::app::TOAST_DISMISS.into(),
                            sticky: true,
                            ..crate::toast::Toast::default()
                        });
                        (vec![wrap], 0, "")
                    }
                    _ => (vec![card(hidden)], 0, ""),
                };
                ui.set_parked_toasts(ModelRc::new(Rc::new(VecModel::from(parked))));
                ui.set_parked_more(more);
                ui.set_parked_footer(footer.into());
            }
        }
        "properties" => {
            select(&[photo]);
            ui.set_props_title(photo.into());
            ui.set_props_glyph("󰈟".into());
            let facts = [
                ("Kind", "JPEG image"),
                ("Size", "6.2 MB (6 204 811 bytes)"),
                ("Location", "~/Pictures"),
                ("Modified", "2026-10-31 15:30"),
                ("Permissions", "-rw-r--r--"),
            ]
            .map(|(k, v)| crate::app::fact_row(k, v));
            ui.set_props_facts(ModelRc::new(Rc::new(VecModel::from(facts.to_vec()))));
            ui.set_overlay("properties".into());
        }
        "props-folder-counting"
        | "props-folder-done"
        | "props-folder-partial"
        | "props-multi-folders" => folder_size_scene(ui, view),
        _ => {}
    }
}

/// The background menu open at `at`. `focus` is the focused line at each
/// level, top first (a submenu opens for every level past the first), and
/// `tip` the greyed line whose reason is pinned.
fn bg_menu(
    ui: &AppWindow,
    ctx: crate::menus::BgCtx,
    at: (f32, f32),
    focus: &[usize],
    tip: Option<&str>,
) {
    let model = |items| ModelRc::new(Rc::new(VecModel::from(items)));
    let bg = crate::menus::background_menu_for(&ctx, false);
    ui.set_file_menu_items(model(crate::menus::bg_items(&bg)));
    ui.set_menu_focus(focus.first().map_or(-1, |&i| i as i32));
    ui.set_menu_sub_line(-1);
    ui.set_menu_sub_focus(-1);
    ui.set_menu_sub2_line(-1);
    ui.set_menu_sub2_focus(-1);
    if focus.len() > 1 {
        ui.set_menu_sub_items(model(crate::menus::bg_items(crate::menus::bg_level(
            &bg,
            &focus[..1],
        ))));
        ui.set_menu_sub_line(focus[0] as i32);
        ui.set_menu_sub_focus(focus[1] as i32);
    }
    if focus.len() > 2 {
        ui.set_menu_sub2_items(model(crate::menus::bg_items(crate::menus::bg_level(
            &bg,
            &focus[..2],
        ))));
        ui.set_menu_sub2_line(focus[1] as i32);
        ui.set_menu_sub2_focus(focus[2] as i32);
    }
    ui.set_menu_tip_line(
        tip.and_then(|t| bg.iter().position(|n| n.item.label == t))
            .map_or(-1, |i| i as i32),
    );
    ui.set_menu_at_x(at.0);
    ui.set_menu_at_y(at.1);
    ui.set_overlay("menu-file".into());
}

/// Properties of a folder (or several), mid-count, done, or partial.
fn folder_size_scene(ui: &AppWindow, view: &str) {
    let select = |names: &[&str]| {
        let mut rows = files(false);
        for r in &mut rows {
            r.selected = names.contains(&r.name.as_str());
            r.hovered = false;
        }
        ui.set_files(ModelRc::new(Rc::new(VecModel::from(rows))));
        if names.len() > 1 {
            ui.set_status_left(format!("15 items · 1 hidden · {} selected", names.len()).into());
        }
    };
    let fact = |key: &str, value: &str, suffix: &str, dim: bool, tip: &str| crate::Fact {
        key: key.into(),
        value: value.into(),
        suffix: suffix.into(),
        dim,
        tip: tip.into(),
    };
    let multi = view == "props-multi-folders";
    if multi {
        select(&["raw-exports", "tatooine-trip"]);
        ui.set_props_title("2 items".into());
        ui.set_props_glyph("󰉋".into());
        ui.set_props_facts(ModelRc::new(Rc::new(VecModel::from(vec![
            fact("Kind", "2 folders", "", false, ""),
            fact("Size", "4.8 GB (4 812 345 678 bytes)", "", false, ""),
            fact("Contents", "10 211 files, 2 197 folders", "", false, ""),
            fact("Location", "~/Pictures", "", false, ""),
            fact("Modified", "newest 2026-10-31 15:30", "", false, ""),
            fact("Permissions", "Mixed", "", false, ""),
        ]))));
    } else {
        select(&["tatooine-trip"]);
        ui.set_props_title("tatooine-trip".into());
        ui.set_props_glyph("󰉋".into());
        let mut rows = vec![fact("Kind", "Folder", "", false, "")];
        match view {
            "props-folder-counting" => {
                rows.push(fact("Size", "1.2 GB · 3 412 items", "Counting…", false, ""));
            }
            "props-folder-done" => {
                rows.push(fact("Size", "4.8 GB (4 812 345 678 bytes)", "", false, ""));
                rows.push(fact(
                    "Contents",
                    "10 211 files, 2 197 folders",
                    "",
                    false,
                    "",
                ));
            }
            _ => {
                rows.push(fact("Size", "At least 4.8 GB", "", false, ""));
                rows.push(fact(
                    "Contents",
                    "10 211 files, 2 197 folders",
                    "",
                    false,
                    "",
                ));
                rows.push(fact(
                    "",
                    "3 folders couldn't be read",
                    "",
                    true,
                    "~/Pictures/tatooine-trip/private
~/Pictures/tatooine-trip/cache
~/Pictures/tatooine-trip/.thumbnails",
                ));
            }
        }
        rows.extend([
            fact("Location", "~/Pictures", "", false, ""),
            fact("Modified", "2026-10-31 15:30", "", false, ""),
            fact("Permissions", "drwxr-xr-x", "", false, ""),
        ]);
        ui.set_props_facts(ModelRc::new(Rc::new(VecModel::from(rows))));
        if view == "props-folder-partial" {
            // Show the tooltip so the frame documents the path list.
            ui.set_props_tip_line(3);
        }
    }
    // apply_scene sets this from an unrelated refusal; keep the ring off
    // so these frames match the real ones (no keyboard focus yet).
    ui.set_dialog_focus(-1);
    ui.set_overlay("properties".into());
}

/// The views of the wired file operations: cut rows, a drag over a folder,
/// a running job, the keyboard-focused confirms, and the undo toast.
fn fileops_scene(ui: &AppWindow, view: &str) {
    if view.starts_with("list-")
        || view == "watch-fallback"
        || view == "nav-pending"
        || view == "start-denied"
    {
        return list_scene(ui, view);
    }
    let mut rows = files(false);
    let pick = |rows: &mut Vec<Row>, f: &dyn Fn(&mut Row)| {
        for r in rows
            .iter_mut()
            .filter(|r| r.name.starts_with("dune-sunset"))
        {
            f(r);
        }
    };
    match view {
        "cut" => {
            pick(&mut rows, &|r| {
                r.cut = true;
                r.selected = true;
                r.hovered = false;
            });
            ui.set_status_left("15 items · 2 selected · 2 items cut".into());
        }
        "dnd-copy" | "dnd-move" => {
            pick(&mut rows, &|r| {
                r.selected = true;
                r.hovered = false;
            });
            rows[0].drop = true;
            ui.set_status_left("15 items · 2 selected".into());
            let copy = view == "dnd-copy";
            ui.set_drag_label(
                if copy {
                    "Copy 2 items to raw-exports"
                } else {
                    "Move 2 items to raw-exports"
                }
                .into(),
            );
            ui.set_drag_glyph(if copy { "󰆏" } else { "󰪹" }.into());
        }
        "dnd-refused" => {
            // Dragging raw-exports back over itself: muted, no accent.
            rows[0].selected = true;
            rows[0].hovered = false;
            rows[0].drop_refused = true;
            ui.set_status_left("15 items · 1 selected".into());
            ui.set_drag_label("Can't drop into itself".into());
            ui.set_drag_glyph("󰜺".into());
        }
        "conflict-live" => {
            let ask = crate::app::ConflictAsk {
                prompt: crate::fsops::ConflictPrompt {
                    name: "raw-exports".into(),
                    kind: crate::fsops::ConflictKind::FolderFolder,
                    existing_size: 4096,
                    existing_mtime: 1_792_000_000,
                    incoming_size: 4096,
                    incoming_mtime: 1_793_400_000,
                    existing_items: Some(48),
                    incoming_items: Some(31),
                    ..Default::default()
                },
                dest: "SANDISK".into(),
            };
            crate::app::conflict_props(ui, &ask, false);
            ui.set_dialog_focus(1);
        }
        "move-refused-many" => {
            use crate::fsops::{KeepReason, KeptEntry};
            let kept = |p: &str, reason| KeptEntry {
                path: p.into(),
                reason,
            };
            let mut fonts: Vec<KeptEntry> = (1..=9)
                .map(|i| {
                    kept(
                        &format!("Projects/vendor/fonts/Face-{i}.ttf"),
                        KeepReason::ReadOnlyFolder,
                    )
                })
                .collect();
            fonts.push(kept("Projects/.cache", KeepReason::StickyFolder));
            let mut refused: Vec<(std::ffi::OsString, Vec<KeptEntry>)> = vec![
                ("Projects".into(), fonts),
                (
                    "holo-backup".into(),
                    vec![kept("holo-backup/2026", KeepReason::ReadOnlyFilesystem)],
                ),
                (
                    "shared".into(),
                    vec![kept("shared/team.md", KeepReason::StickyFolder)],
                ),
            ];
            // Enough items that the list scrolls instead of growing.
            for name in ["tatooine-trip", "raw-exports", "archive-2025", "renders"] {
                refused.push((
                    name.into(),
                    vec![kept(&format!("{name}/locked"), KeepReason::ReadOnlyFolder)],
                ));
            }
            let view = crate::app::refusal_view(&refused);
            crate::app::set_refusal(ui, &view);
            ui.set_dialog_focus(i32::from(view.can_copy));
        }
        "progress" => {
            ui.set_job_on(true);
            ui.set_job_glyph("󰆏".into());
            ui.set_job_label("Copying 3 items to SANDISK".into());
            ui.set_job_detail("2 of 3 items · speeder-run.mp4".into());
            ui.set_job_amount(0.66);
        }
        "confirm-trash" => {
            ui.set_dialog_focus(1);
            ui.set_danger_armed(true);
        }
        "confirm-delete" => {
            // Eight items: five names, then "and 3 more".
            let names: Vec<std::ffi::OsString> = [
                "dune-sunset-0412.jpg",
                "dune-sunset-0413.jpg",
                "speeder-run.mp4",
                "cantina-band.heic",
                "droid-manual.pdf",
                "holo-backup.tar.zst",
                "palette.toml",
                "shot-list.md",
            ]
            .iter()
            .map(Into::into)
            .collect();
            ui.set_confirm_noun("8 items".into());
            ui.set_confirm_names(crate::app::names_text(&names).into());
            ui.set_confirm_names_count(6);
            ui.set_dialog_focus(0);
            ui.set_danger_armed(true);
        }
        // End state: past the 600ms lock, Cancel still focused.
        "confirm-delete-permanent" | "stats-empty-trash" => {
            ui.set_dialog_focus(0);
            ui.set_danger_armed(true);
        }
        "device-plugged" => {
            device_toast(ui, "info", "SANDISK connected · 29.8 GB", "Open", "");
        }
        // gvfs gives no size for a phone, so the arrival names it alone.
        "phone-plugged" => {
            device_toast(ui, "info", "Pixel 8 connected", "Open", "");
        }
        "phone-still-waiting" => {
            device_toast(
                ui,
                "info",
                &crate::app::still_waiting_text("Pixel 8", crate::devices::Kind::Phone),
                "",
                "",
            );
        }
        "phone-top-refused" => {
            device_toast(
                ui,
                "warning",
                "Files can only go inside a storage on Pixel 8",
                "",
                "",
            );
        }
        "phone-busy-copy" => {
            ui.set_job_on(true);
            ui.set_job_glyph("󰆏".into());
            ui.set_job_label("Copying 3 items to DCIM".into());
            ui.set_job_detail("2 of 3 items · speeder-run.mp4".into());
            ui.set_job_amount(0.66);
            device_toast(
                ui,
                "warning",
                "Copying 3 items to Pixel 8",
                "Wait",
                "Cancel copy",
            );
        }
        "phone-safe-unplug" => {
            device_toast(ui, "", "Pixel 8 can be unplugged", "", "");
        }
        "confirm-trash-no-trash" => {
            ui.set_trash_no_note("Files deleted on SANDISK can't be recovered".into());
        }
        "phone-no-trash" => {
            ui.set_trash_no_title("This phone has no trash".into());
            ui.set_trash_no_note("Files deleted on Pixel 8 can't be recovered".into());
        }
        "device-busy-copy" => {
            ui.set_job_on(true);
            ui.set_job_glyph("󰆏".into());
            ui.set_job_label("Copying 3 items to SANDISK".into());
            ui.set_job_detail("2 of 3 items · speeder-run.mp4".into());
            ui.set_job_amount(0.66);
            device_toast(
                ui,
                "warning",
                "Copying 3 items to SANDISK",
                "Wait",
                "Cancel copy",
            );
        }
        "device-busy-other" => {
            device_toast(ui, "warning", "SANDISK is in use by vlc", "Retry", "Force");
        }
        "device-safe-unplug" => {
            device_toast(ui, "", "SANDISK can be unplugged", "", "");
        }
        // A stick with two partitions: ejecting either row takes both
        // rows away together, and the toast names them both.
        // Both partitions pulled while Pictures is open: one toast.
        "device-partitions-removed-elsewhere" => {
            let names = ["SANDISK".to_string(), "BACKUP".to_string()];
            device_toast(ui, "warning", &crate::app::removed_text(&names), "", "");
        }
        "device-partition-unplug" => {
            let names = ["SANDISK".to_string(), "BACKUP".to_string()];
            device_toast(ui, "", &crate::app::unplug_text(&names), "", "");
        }
        "device-menu" => {
            let item = |glyph: &str, label: &str, sep: bool| crate::MenuItem {
                glyph: glyph.into(),
                label: label.into(),
                shortcut: "".into(),
                danger: false,
                sub: false,
                sep,
                ..crate::MenuItem::default()
            };
            ui.set_device_menu_items(ModelRc::new(Rc::new(VecModel::from(vec![
                item("󰉋", "Open", false),
                item("", "", true),
                item("󰇪", "Eject", false),
            ]))));
            ui.set_menu_at_x(150.0);
            ui.set_menu_at_y(312.0);
        }
        "open-with" | "open-with-search" | "open-with-empty" | "open-with-always"
        | "open-with-480" => open_with_mock(ui, view),
        "device-unlock"
        | "device-unlock-wrong"
        | "device-unlocking"
        | "device-unlock-error"
        | "dialog-tab-unlock" => {
            // Tab once from the field: the eye has the ring.
            ui.set_unlock_focus(i32::from(view == "dialog-tab-unlock"));
            ui.set_unlock_name("SANDISK".into());
            // Masked by the field: ten bullets, as typed.
            ui.set_unlock_text("••••••••••".into());
            if view == "device-unlock-wrong" {
                ui.set_unlock_error("Wrong passphrase. Try again.".into());
            }
            if view == "device-unlock-error" {
                ui.set_unlock_error("Not enough free memory to unlock SANDISK".into());
            }
            ui.set_unlock_busy(view == "device-unlocking");
        }
        // The removed screen says it all; the toast is for a drive pulled
        // while another folder is open (DESIGN §2).
        "device-removed-elsewhere" => {
            ui.set_toast_on(true);
            ui.set_toast_tone("warning".into());
            ui.set_toast_glyph(crate::app::toast_glyph("warning").into());
            ui.set_toast_text(crate::app::removed_text(&["SANDISK".to_string()]).into());
            ui.set_toast_action("".into());
            crate::app::set_toast_rows(ui, &crate::app::detail_rows(&[], false, false));
        }
        "merge-dialog"
        | "merge-nested-file"
        | "merge-fallback"
        | "merge-mixed"
        | "merge-keep-both-dotted" => {
            use crate::fsops::{ConflictKind, ConflictPrompt, MergeCount};
            let prompt = match view {
                "merge-nested-file" => ConflictPrompt {
                    name: "IMG_0412.jpg".into(),
                    kind: ConflictKind::FileFile,
                    existing_size: 6_200_000,
                    existing_mtime: 1_792_000_000,
                    incoming_size: 4_100_000,
                    incoming_mtime: 1_793_400_000,
                    rel: Some("raw-exports/2026/IMG_0412.jpg".into()),
                    of_kind: Some(3),
                    ..Default::default()
                },
                "merge-mixed" => ConflictPrompt {
                    name: "raw-exports".into(),
                    kind: ConflictKind::FileFolder,
                    existing_size: 6_200_000,
                    existing_mtime: 1_792_000_000,
                    incoming_size: 4096,
                    incoming_mtime: 1_793_400_000,
                    incoming_items: Some(31),
                    of_kind: Some(1),
                    ..Default::default()
                },
                _ => ConflictPrompt {
                    name: if view == "merge-keep-both-dotted" {
                        "v1.2"
                    } else {
                        "raw-exports"
                    }
                    .into(),
                    kind: ConflictKind::FolderFolder,
                    existing_size: 4096,
                    existing_mtime: 1_792_000_000,
                    incoming_size: 4096,
                    incoming_mtime: 1_793_400_000,
                    existing_items: Some(48),
                    incoming_items: Some(31),
                    merge: match view {
                        "merge-fallback" => None,
                        _ => Some(MergeCount {
                            adds: 12,
                            clashes: 4,
                        }),
                    },
                    of_kind: (view != "merge-fallback").then_some(3),
                    ..Default::default()
                },
            };
            let ask = crate::app::ConflictAsk {
                prompt,
                dest: "Pictures".into(),
            };
            crate::app::conflict_props(ui, &ask, false);
            ui.set_dialog_focus(1);
        }
        "merge-done" | "merge-refused" | "merge-self" => {
            let out = if view == "merge-self" {
                crate::ops::Outcome {
                    done: 1,
                    ..Default::default()
                }
            } else if view == "merge-done" {
                crate::ops::Outcome {
                    done: 1,
                    report: crate::fsops::TransferReport {
                        merged: vec![crate::fsops::MergedFolder {
                            name: "raw-exports".into(),
                            added: 12,
                            replaced: 3,
                            skipped: 1,
                        }],
                        ..Default::default()
                    },
                    ..Default::default()
                }
            } else {
                crate::ops::Outcome {
                    self_merges: vec!["raw-exports".into()],
                    ..Default::default()
                }
            };
            let t = out.toast(crate::ops::JobKind::Copy);
            ui.set_toast_on(true);
            ui.set_toast_tone(t.tone.into());
            ui.set_toast_glyph(crate::app::toast_glyph(t.tone).into());
            ui.set_toast_text(t.text.into());
            ui.set_toast_action("".into());
            crate::app::set_toast_rows(ui, &crate::app::detail_rows(&[], false, false));
        }
        "undo" => {
            ui.set_toast_on(true);
            ui.set_toast_tone("".into());
            ui.set_toast_text("Moved 3 items to trash".into());
            ui.set_toast_action("Undo".into());
            crate::app::set_toast_rows(ui, &crate::app::detail_rows(&[], false, false));
        }
        _ => return,
    }
    if matches!(view, "cut" | "dnd-copy" | "dnd-move" | "dnd-refused") {
        ui.set_files(ModelRc::new(Rc::new(VecModel::from(rows))));
    }
}

/// The list as the real controller fills and sorts it, over made-up
/// entries, at a fixed time in +05:30.
fn list_scene(ui: &AppWindow, view: &str) {
    use crate::model::Entry;
    // 2026-10-31 16:10 in +05:30.
    let now = 1_793_443_200;
    let mut ctl =
        crate::app::Controller::new("/demo/Pictures".into(), crate::ops::Env::from_system());
    ctl.clock = Some((now, 19_800));
    let e = |name: &str, dir: bool, len: u64, ago: i64| Entry {
        name: name.into(),
        is_dir: dir,
        is_symlink: false,
        len,
        mtime: std::time::UNIX_EPOCH + std::time::Duration::from_secs((now - ago) as u64),
        mode: if dir { 0o040755 } else { 0o100644 },
    };
    ctl.listing.set_entries(vec![
        e("raw-exports", true, 0, 2 * 86_400),
        e("tatooine-trip", true, 0, 19 * 86_400),
        e("Desert-10", true, 0, 3_600),
        e("Desert-9", true, 0, 40 * 86_400),
        e("dune-sunset-0412.jpg", false, 6_500_000, 1_200),
        e("dune-sunset-0413.jpg", false, 6_300_000, 9_000),
        e("frame-2.png", false, 2_100_000, 86_400 + 600),
        e("frame-10.png", false, 2_400_000, 30_000),
        e("frame-1.png", false, 1_900_000, 400 * 86_400),
        e("speeder-run.mp4", false, 432_000_000, 3 * 86_400),
        e("palette.toml", false, 3_400, 52_000),
        e("shot-list.md", false, 1_200, 10 * 86_400),
        e("binary-sunset.flac", false, 39_000_000, 77 * 86_400),
    ]);
    for (name, n) in [
        ("raw-exports", 48),
        ("tatooine-trip", 312),
        ("Desert-10", 7),
        ("Desert-9", 0),
    ] {
        ctl.counts.insert(name.into(), n);
    }
    match view {
        "list-modified-sorted" => {
            ctl.sort_by(3);
            ctl.sort_by(3);
        }
        "list-name-desc" => {
            ctl.sort_by(0);
        }
        _ => {}
    }
    ui.set_files(ModelRc::new(Rc::new(VecModel::from(ctl.rows()))));
    let (column, desc) = ctl.sort_header();
    ui.set_sort_column(column);
    ui.set_sort_desc(desc);
    ui.set_status_left(crate::ops::count(ctl.listing.view().len()).into());
    if view == "start-denied" {
        // The app started in a folder it can't read: the denied state, which
        // replaces the error toast, as `landed` shows it.
        ctl.unreadable = Some(true);
        ctl.listing.set_entries(Vec::new());
        ui.set_files(ModelRc::new(Rc::new(VecModel::from(ctl.rows()))));
        ui.set_crumbs("~  ›  secret".into());
        ui.set_status_left(crate::ops::count(0).into());
        ui.set_state("denied".into());
        ui.set_state_title("No permission to open ~/secret".into());
        ui.set_state_note("".into());
    }
    if view == "nav-pending" {
        // A slow navigation into raw-exports: the crumb names the target,
        // the old listing stays, and the bar runs under the toolbar.
        let t0 = std::time::Instant::now();
        let gen = ctl
            .begin_navigate_at("/demo/Pictures/raw-exports".into(), t0)
            .gen();
        ctl.tick_nav(gen, t0 + crate::app::NAV_PENDING_AFTER);
        let crumbs: Vec<String> =
            crate::model::breadcrumbs(ctl.crumb_dir(), Some(Path::new("/demo")))
                .iter()
                .map(|c| c.label.clone())
                .collect();
        ui.set_crumbs(crumbs.join("  ›  ").into());
        ui.set_nav_busy(ctl.nav_pending());
        ui.set_nav_phase(0.45);
    }
    // The two neutral notices, with the same text the app shows.
    let notice = match view {
        "watch-fallback" => Some(crate::app::watch_fallback_notice(Path::new(
            "/mnt/archive/Pictures",
        ))),
        _ => None,
    };
    if let Some((text, details)) = notice {
        let tone = if view == "watch-fallback" { "info" } else { "" };
        ui.set_toast_tone(tone.into());
        ui.set_toast_glyph(crate::app::toast_glyph(tone).into());
        ui.set_toast_text(text.into());
        crate::app::set_toast_rows(ui, &crate::app::detail_rows(&details, false, false));
        ui.set_toast_on(true);
        ui.set_toast_open(true);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_loading_frame_shows_placeholders_not_the_listing() {
        assert_eq!(super::scene_state("loading-large-dir"), "loading");
        assert_eq!(super::scene_state("browser-list"), "files");
    }

    #[test]
    fn the_sidebar_highlights_only_the_open_entry() {
        let pinned = ["Home", "Pictures"];
        assert_eq!(
            super::sidebar_entry("~/Pictures", &pinned),
            Some("Pictures")
        );
        assert_eq!(super::sidebar_entry("~", &pinned), Some("Home"));
        assert_eq!(super::sidebar_entry("~/secret", &pinned), None);
        assert_eq!(super::sidebar_entry("~/Pictures/raw", &pinned), None);
        let picked = |view| super::places(view).iter().filter(|p| p.selected).count();
        assert_eq!(picked("start-denied"), 0, "nothing lit in ~/secret");
        assert_eq!(picked("browser-list"), 1);
    }

    use super::*;

    #[test]
    fn checklist_names_are_known() {
        for name in [
            "browser-list",
            "browser-list-compact",
            "browser-grid-m",
            "sidebar-collapsed",
            "empty-folder",
            "confirm-delete-permanent",
            "theme-black-list",
            "theme-black-grid",
        ] {
            assert!(known(name), "{name}");
        }
    }

    #[test]
    fn treemap_tiles_keep_a_surface_gutter() {
        let weights = crate::stats::treemap_weights(&mock_report().home.top, 9, false);
        let cells = crate::app::map_cells(&weights, 623.0, 300.0);
        let videos = cells.iter().find(|c| c.name == "Videos").unwrap();
        assert!((videos.shade - 1.0).abs() < 0.001, "{}", videos.shade);
        let full = cells.iter().filter(|c| c.shade > 0.999).count();
        assert_eq!(full, 1, "only the largest tile is full accent");
        assert!(cells.iter().all(|c| !c.outline));
        let lone = crate::app::map_cells(&[("Videos".into(), 9)], 623.0, 300.0);
        assert!(
            lone[0].outline && lone[0].shade < 0.2,
            "a lone tile is a tint"
        );
        let mut gaps = Vec::new();
        for a in &cells {
            for b in &cells {
                if a.name == b.name {
                    continue;
                }
                let ax2 = a.x + a.w;
                let ay2 = a.y + a.h;
                let bx2 = b.x + b.w;
                let by2 = b.y + b.h;
                let overlap_y = a.y < by2 - 1.0 && b.y < ay2 - 1.0;
                let overlap_x = a.x < bx2 - 1.0 && b.x < ax2 - 1.0;
                if overlap_y && b.x >= ax2 - 0.5 {
                    gaps.push(b.x - ax2);
                }
                if overlap_x && b.y >= ay2 - 0.5 {
                    gaps.push(b.y - ay2);
                }
            }
        }
        let min = gaps.iter().copied().fold(f32::MAX, f32::min);
        assert!((min - 2.0).abs() < 0.2, "gutter should be 2px, min {min}");
        assert!(cells.iter().any(|c| c.shade < videos.shade - 0.1));
    }
}
