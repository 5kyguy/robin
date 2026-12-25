//! Live theme follow, end to end: a real window, the real watch on the
//! state directory, and a real document swap. winit allows one event
//! loop per process, so this is its own test binary, like `real_render`
//! spawns one process per scene.

use std::time::{Duration, Instant};

use slint::ComponentHandle;

/// The red and green `skyguy-visual` documents, as
/// `r2-d2-theme-state activate` writes them.
const RED: &str = r##"{"colors":{"dark":{"accent":"#FF2A4A","bg":"#16080C","surface":"#261018","text":"#FFE8EC","muted":"#E09AA6","line":"#8A3040","on_accent":"#2A0008","danger":"#FF2A4A","on_danger":"#2A0008","warning":"#FFB000","on_warning":"#2A2100","deep":"#C01030","spark":"#00E5FF","on_spark":"#042028"},"light":{}},"contract":"skyguy-visual","version":3,"source":"#FF2A4A"}"##;
const GREEN: &str = r##"{"colors":{"dark":{"accent":"#00F59A","bg":"#06140E","surface":"#0E2218","text":"#E6FFF4","muted":"#7DCFB0","line":"#147A52","on_accent":"#042014","danger":"#FF2A4A","on_danger":"#2A0008","warning":"#FFB000","on_warning":"#2A2100","deep":"#00945C","spark":"#D6FF3F","on_spark":"#1A2200"},"light":{}},"contract":"skyguy-visual","version":3,"source":"#00F59A"}"##;

#[test]
fn a_theme_document_swap_recolors_the_open_window() {
    if !robin::cli::have_display() {
        eprintln!("no display; skipping");
        return;
    }
    let root = std::env::temp_dir().join(format!("robin-theme-follow-{}", std::process::id()));
    let state = root.join("state/r2-d2");
    let dir = root.join("Pictures");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(state.join("theme.json"), RED).unwrap();

    // This binary owns XDG_STATE_HOME for its whole run: the theme poll
    // resolves the document path again on every reload.
    let had = std::env::var_os("XDG_STATE_HOME");
    std::env::set_var("XDG_STATE_HOME", root.join("state"));
    let ui = robin::app::build(robin::app::Launch::system(dir)).unwrap();
    ui.show().unwrap();
    let red = robin::theme::Rgba::rgb(0x16, 0x08, 0x0c).to_slint();
    assert_eq!(ui.get_bg(), red, "the window opened in the red theme");

    // Half a second in, R2-D2 selects a different accent.
    let swap = slint::Timer::default();
    let doc = state.join("theme.json");
    swap.start(
        slint::TimerMode::SingleShot,
        Duration::from_millis(500),
        move || {
            std::fs::write(&doc, GREEN).unwrap();
        },
    );
    // Poll until the watch fires, the poll runs, and the 120ms crossfade
    // finishes (bounded so loaded CI runners don't flake on a fixed 2s shot).
    let green = robin::theme::Rgba::rgb(0x06, 0x14, 0x0e).to_slint();
    let check = slint::Timer::default();
    let got = std::rc::Rc::new(std::cell::Cell::new(None));
    let seen = got.clone();
    let weak = ui.as_weak();
    let start = Instant::now();
    check.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(100),
        move || {
            let color = weak.upgrade().map(|ui| ui.get_bg());
            seen.set(color);
            if color == Some(green) || start.elapsed() >= Duration::from_secs(6) {
                let _ = slint::quit_event_loop();
            }
        },
    );
    slint::run_event_loop().unwrap();
    assert_eq!(
        got.get(),
        Some(green),
        "the open window followed the green document"
    );
    match had {
        Some(value) => std::env::set_var("XDG_STATE_HOME", value),
        None => std::env::remove_var("XDG_STATE_HOME"),
    }
    drop((swap, check));
    let _ = std::fs::remove_dir_all(&root);
}
