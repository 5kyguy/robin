//! Keeping the screen awake while a slideshow plays (DESIGN §5).
//!
//! The desktop is asked through `org.freedesktop.ScreenSaver`
//! (`Inhibit`/`UnInhibit`), which KDE, GNOME, Xfce, Cinnamon, MATE and
//! the Wayland idle daemons (hypridle, swayidle through wrappers) answer
//! on the session bus. When nobody owns that name, the desktop portal's
//! `org.freedesktop.portal.Inhibit` is asked instead, with the idle flag;
//! its inhibit lasts as long as the request object, so releasing closes
//! it. Either way the inhibit ends by itself if Robin exits, because both
//! are tied to the bus connection.
//!
//! All bus traffic runs on one worker thread, so a missing or slow
//! session service never stalls the UI. The UI thread only says whether
//! the screen should be kept awake, after every redraw, from the
//! slideshow's state; the worker brings what it holds in line with the
//! latest wish. A wish that changes while an inhibit call is in flight
//! is honoured when the call returns, so a cookie that arrives after the
//! show paused or stopped is released straight away. With no session bus
//! or no inhibit service (headless runs, a bare window manager) nothing
//! happens and nothing is shown.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use crate::app::Controller;

/// How long a single bus call may take before it counts as failed.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// After a failed inhibit, how long before the worker tries again while
/// the show still wants the screen awake (a service may be starting).
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// A desktop that can be asked to keep the screen awake.
pub trait Inhibitor: Send {
    /// Ask for the screen to stay awake. `None` when no service obliged.
    fn inhibit(&mut self) -> Option<Hold>;
    /// Give back an inhibit from [`Inhibitor::inhibit`].
    fn release(&mut self, hold: Hold);
}

/// An inhibit a backend granted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hold {
    /// The cookie `org.freedesktop.ScreenSaver.Inhibit` returned.
    Cookie(u32),
    /// The request object `org.freedesktop.portal.Inhibit` returned.
    Request(String),
}

/// Whether the slideshow wants the screen kept awake: a show is running
/// in the open viewer and isn't paused.
pub fn wanted(ctl: &Controller) -> bool {
    ctl.viewer
        .as_ref()
        .and_then(|v| v.show.as_ref())
        .is_some_and(|show| !show.paused)
}

/// The UI thread's end: tells the worker what the slideshow wants.
pub struct Keeper {
    make: Box<dyn FnOnce() -> Box<dyn Inhibitor> + Send>,
    worker: Option<Sender<bool>>,
    last: Option<bool>,
}

impl Default for Keeper {
    fn default() -> Self {
        Self::with_backend(|| Box::new(SessionBus::default()))
    }
}

impl Keeper {
    /// A keeper whose worker, started on the first wish to keep the
    /// screen awake, asks `make()` for inhibits.
    pub fn with_backend(make: impl FnOnce() -> Box<dyn Inhibitor> + Send + 'static) -> Self {
        Self {
            make: Box::new(make),
            worker: None,
            last: None,
        }
    }

    /// A keeper that never asks the desktop, for the render harness.
    pub fn inert() -> Self {
        Self::with_backend(|| Box::new(Noop))
    }

    /// Say whether the screen should be kept awake now. Repeats are
    /// ignored, and nothing starts until a slideshow first wants it.
    pub fn set(&mut self, want: bool) {
        if self.last == Some(want) {
            return;
        }
        if self.worker.is_none() {
            if !want {
                self.last = Some(want);
                return;
            }
            self.worker = Some(spawn(std::mem::replace(
                &mut self.make,
                Box::new(|| Box::new(Noop)),
            )));
        }
        self.last = Some(want);
        if let Some(tx) = &self.worker {
            let _ = tx.send(want);
        }
    }
}

struct Noop;

impl Inhibitor for Noop {
    fn inhibit(&mut self) -> Option<Hold> {
        None
    }
    fn release(&mut self, _: Hold) {}
}

/// Start the worker. It ends, releasing any inhibit, when the sender is
/// dropped with the app's state.
fn spawn(make: Box<dyn FnOnce() -> Box<dyn Inhibitor> + Send>) -> Sender<bool> {
    let (tx, rx) = mpsc::channel();
    let started = std::thread::Builder::new()
        .name("robin-keep-awake".into())
        .spawn(move || worker(make(), rx, RETRY_AFTER));
    // If no thread started, the receiver is gone and sends fail quietly.
    let _ = started;
    tx
}

/// Bring `held` in line with `want`. Returns false when an inhibit was
/// wanted but not granted.
fn reconcile(backend: &mut dyn Inhibitor, held: &mut Option<Hold>, want: bool) -> bool {
    match (want, held.is_some()) {
        (true, false) => {
            *held = backend.inhibit();
            held.is_some()
        }
        (false, true) => {
            if let Some(hold) = held.take() {
                backend.release(hold);
            }
            true
        }
        _ => true,
    }
}

fn worker(mut backend: Box<dyn Inhibitor>, rx: Receiver<bool>, retry_after: Duration) {
    let mut held = None;
    // The newest wish not yet acted on.
    let mut pending: Option<bool> = None;
    loop {
        let want = match pending.take() {
            Some(want) => want,
            None => match rx.recv() {
                Ok(want) => want,
                Err(_) => break,
            },
        };
        // Only the latest wish matters.
        let want = rx.try_iter().last().unwrap_or(want);
        let granted = reconcile(backend.as_mut(), &mut held, want);
        // A wish that changed while the call was in flight.
        pending = rx.try_iter().last();
        if !granted && pending.is_none() {
            // Failed while still wanted: wait, then try again unless the
            // wish changed or the app went away.
            match rx.recv_timeout(retry_after) {
                Ok(next) => pending = Some(next),
                Err(RecvTimeoutError::Timeout) => pending = Some(true),
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    reconcile(backend.as_mut(), &mut held, false);
}

/// The session bus: `org.freedesktop.ScreenSaver`, then the portal.
#[derive(Default)]
pub struct SessionBus {
    conn: Option<zbus::blocking::Connection>,
    /// No session bus at all; don't try again.
    no_bus: bool,
    /// Nobody owns `org.freedesktop.ScreenSaver`; ask the portal directly.
    no_screensaver: bool,
}

const SCREENSAVER: &str = "org.freedesktop.ScreenSaver";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
/// Portal inhibit flag: prevent the session from being marked idle.
const PORTAL_IDLE: u32 = 8;

fn unknown_service(e: &zbus::Error) -> bool {
    matches!(e, zbus::Error::MethodError(name, _, _)
        if matches!(name.as_str(),
            "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"))
}

impl SessionBus {
    fn connect(&mut self) -> Option<zbus::blocking::Connection> {
        if self.conn.is_none() && !self.no_bus {
            match zbus::blocking::connection::Builder::session()
                .and_then(|b| b.method_timeout(CALL_TIMEOUT).build())
            {
                Ok(conn) => self.conn = Some(conn),
                Err(_) => self.no_bus = true,
            }
        }
        self.conn.clone()
    }

    fn portal(&self, conn: &zbus::blocking::Connection) -> Option<Hold> {
        let opts: std::collections::HashMap<&str, zbus::zvariant::Value<'_>> =
            [("reason", zbus::zvariant::Value::from("Slideshow"))]
                .into_iter()
                .collect();
        let reply = conn
            .call_method(
                Some(PORTAL),
                PORTAL_PATH,
                Some("org.freedesktop.portal.Inhibit"),
                "Inhibit",
                &("", PORTAL_IDLE, opts),
            )
            .ok()?;
        reply
            .body()
            .deserialize::<zbus::zvariant::OwnedObjectPath>()
            .ok()
            .map(|p| Hold::Request(p.as_str().to_owned()))
    }
}

impl Inhibitor for SessionBus {
    fn inhibit(&mut self) -> Option<Hold> {
        let conn = self.connect()?;
        if !self.no_screensaver {
            let reply = conn.call_method(
                Some(SCREENSAVER),
                "/org/freedesktop/ScreenSaver",
                Some(SCREENSAVER),
                "Inhibit",
                &("Robin", "Slideshow"),
            );
            match reply {
                Ok(reply) => {
                    if let Ok(cookie) = reply.body().deserialize::<u32>() {
                        return Some(Hold::Cookie(cookie));
                    }
                }
                Err(e) if unknown_service(&e) => self.no_screensaver = true,
                Err(_) => return None,
            }
        }
        self.portal(&conn)
    }

    fn release(&mut self, hold: Hold) {
        let Some(conn) = self.conn.clone() else {
            return;
        };
        let _ = match hold {
            Hold::Cookie(cookie) => conn.call_method(
                Some(SCREENSAVER),
                "/org/freedesktop/ScreenSaver",
                Some(SCREENSAVER),
                "UnInhibit",
                &(cookie),
            ),
            Hold::Request(path) => conn.call_method(
                Some(PORTAL),
                path.as_str(),
                Some("org.freedesktop.portal.Request"),
                "Close",
                &(),
            ),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::{Arc, Mutex};

    /// Records what was asked, and can be told to fail or to stall.
    #[derive(Clone, Default)]
    struct Fake {
        log: Arc<Mutex<Vec<String>>>,
        fail: Arc<Mutex<bool>>,
        /// While set, inhibit waits until it is cleared.
        gate: Arc<Mutex<Option<Receiver<()>>>>,
        entered: Arc<Mutex<Option<Sender<()>>>>,
    }

    impl Fake {
        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
        fn wait_for(&self, want: &[&str]) {
            let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
            let start = std::time::Instant::now();
            while self.log() != want {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "log {:?}, wanted {want:?}",
                    self.log()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        /// Let nothing more happen for a moment, then check the log.
        fn settle(&self, want: &[&str]) {
            std::thread::sleep(Duration::from_millis(150));
            let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
            assert_eq!(self.log(), want);
        }
    }

    impl Inhibitor for Fake {
        fn inhibit(&mut self) -> Option<Hold> {
            if let Some(tx) = self.entered.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let gate = self.gate.lock().unwrap().take();
            if let Some(rx) = gate {
                let _ = rx.recv();
            }
            if *self.fail.lock().unwrap() {
                self.log.lock().unwrap().push("failed".into());
                return None;
            }
            self.log.lock().unwrap().push("inhibit".into());
            Some(Hold::Cookie(1))
        }
        fn release(&mut self, _: Hold) {
            self.log.lock().unwrap().push("release".into());
        }
    }

    fn keeper(fake: &Fake) -> Keeper {
        let fake = fake.clone();
        Keeper::with_backend(move || Box::new(fake))
    }

    #[test]
    fn start_pause_resume_and_stop_hold_and_release_once_each() {
        let fake = Fake::default();
        let mut k = keeper(&fake);
        k.set(true);
        fake.wait_for(&["inhibit"]);
        k.set(true);
        fake.settle(&["inhibit"]);
        k.set(false); // pause
        fake.wait_for(&["inhibit", "release"]);
        k.set(false);
        fake.settle(&["inhibit", "release"]);
        k.set(true); // resume
        fake.wait_for(&["inhibit", "release", "inhibit"]);
        k.set(false); // stop
        fake.wait_for(&["inhibit", "release", "inhibit", "release"]);
    }

    #[test]
    fn dropping_the_keeper_releases_a_held_inhibit() {
        let fake = Fake::default();
        let mut k = keeper(&fake);
        k.set(true);
        fake.wait_for(&["inhibit"]);
        drop(k); // the viewer or the app going away
        fake.wait_for(&["inhibit", "release"]);
    }

    #[test]
    fn nothing_starts_until_a_show_wants_the_screen_awake() {
        let fake = Fake::default();
        let mut k = keeper(&fake);
        k.set(false);
        drop(k);
        fake.settle(&[]);
    }

    #[test]
    fn an_inhibit_that_lands_after_a_stop_is_released_at_once() {
        let fake = Fake::default();
        let (open, gate) = mpsc::channel();
        let (entered, started) = mpsc::channel();
        *fake.gate.lock().unwrap() = Some(gate);
        *fake.entered.lock().unwrap() = Some(entered);
        let mut k = keeper(&fake);
        k.set(true);
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        // The show stops while the inhibit call is still in flight.
        k.set(false);
        open.send(()).unwrap();
        fake.wait_for(&["inhibit", "release"]);
    }

    #[test]
    fn a_quick_stop_and_restart_during_a_call_keeps_one_inhibit() {
        let fake = Fake::default();
        let (open, gate) = mpsc::channel();
        let (entered, started) = mpsc::channel();
        *fake.gate.lock().unwrap() = Some(gate);
        *fake.entered.lock().unwrap() = Some(entered);
        let mut k = keeper(&fake);
        k.set(true);
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        k.set(false);
        k.set(true);
        open.send(()).unwrap();
        fake.wait_for(&["inhibit"]);
        fake.settle(&["inhibit"]);
        drop(k);
        fake.wait_for(&["inhibit", "release"]);
    }

    #[test]
    fn a_missing_service_is_quiet_and_leaves_nothing_to_release() {
        let fake = Fake::default();
        *fake.fail.lock().unwrap() = true;
        let mut k = keeper(&fake);
        k.set(true);
        fake.wait_for(&["failed"]);
        k.set(false);
        drop(k);
        fake.settle(&["failed"]);
    }

    #[test]
    fn no_session_bus_degrades_quietly() {
        let mut bus = SessionBus {
            no_bus: true,
            ..SessionBus::default()
        };
        assert_eq!(bus.inhibit(), None);
        bus.release(Hold::Cookie(3));
        bus.release(Hold::Request(
            "/org/freedesktop/portal/desktop/request/x/y".into(),
        ));
    }

    fn names(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    fn all_exist(_: &OsString) -> bool {
        true
    }

    #[test]
    fn the_screen_is_wanted_awake_only_while_a_show_plays() {
        let dir = std::env::temp_dir().join(format!("robin-awake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut ctl = Controller::new(dir.clone(), crate::ops::Env::from_system());
        assert!(!wanted(&ctl), "no viewer");
        let items = names(&["a.jpg", "clip.mp4", "b.png"]);
        ctl.viewer = crate::viewer::Viewer::open(&items, &items[0]);
        assert!(!wanted(&ctl), "plain viewer");
        let v = ctl.viewer.as_mut().unwrap();
        v.start_show(&all_exist);
        assert!(wanted(&ctl), "started");
        let v = ctl.viewer.as_mut().unwrap();
        assert_eq!(
            v.start_show(&all_exist),
            crate::viewer::Step::Ignored,
            "double start"
        );
        assert!(wanted(&ctl));
        ctl.viewer.as_mut().unwrap().show_key(" ", &all_exist);
        assert!(!wanted(&ctl), "paused");
        ctl.viewer.as_mut().unwrap().show_key(" ", &all_exist);
        assert!(wanted(&ctl), "resumed");
        ctl.viewer.as_mut().unwrap().show_key("+", &all_exist);
        assert!(!wanted(&ctl), "zoom pauses");
        ctl.viewer
            .as_mut()
            .unwrap()
            .show_command("toggle", &all_exist);
        assert!(wanted(&ctl));
        // Every still failed: the show stops on the error view.
        let v = ctl.viewer.as_mut().unwrap();
        assert!(!v.show_decoded(false));
        v.go(2);
        assert!(v.show_decoded(false), "all failed");
        assert!(!wanted(&ctl), "all-failed stop");
        // Restart, then end on the last still with loop off.
        ctl.viewer.as_mut().unwrap().start_show(&all_exist);
        assert!(wanted(&ctl));
        while ctl.viewer.as_mut().unwrap().tick(&all_exist) == crate::slideshow::Tick::Next {}
        assert!(!wanted(&ctl), "ended");
        ctl.viewer.as_mut().unwrap().start_show(&all_exist);
        ctl.viewer.as_mut().unwrap().show_key("s", &all_exist);
        assert!(!wanted(&ctl), "stopped");
        ctl.viewer.as_mut().unwrap().start_show(&all_exist);
        assert!(wanted(&ctl));
        ctl.close_viewer();
        assert!(!wanted(&ctl), "viewer closed");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
