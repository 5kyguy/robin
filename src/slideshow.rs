//! The viewer's slideshow (DESIGN §5): which still is next, when the show
//! pauses, stops or ends, and what the control pill shows. Plain data, so
//! every rule is tested here; timers, preloading and pixels live in
//! `app.rs`. With loop off the show stops on the last still and says
//! "End of slideshow" with [Restart] (an info toast over the viewer).
//!
//! The show walks the folder's stills in the browser's sort order and
//! skips videos, audio and files that have gone. `exists` is asked before
//! landing on a file, so one deleted mid-show is stepped over.

use std::ffi::OsString;
use std::path::Path;

use crate::viewer::{showable, Step, Viewer, Zoom};

/// What the interval chip's popover offers, in seconds.
pub const INTERVALS: [u32; 6] = [2, 3, 5, 10, 15, 30];
pub const DEFAULT_INTERVAL: u32 = 5;
/// The control pill hides after this long without the pointer moving.
pub const CONTROLS_IDLE_MS: u64 = 2500;
/// "Paused" shows in the zoom chip's place for this long.
pub const CHIP_MS: u64 = 800;
/// The crossfade between slides.
pub const FADE_MS: u64 = 400;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Show {
    pub paused: bool,
    /// Seconds per slide, one of [`INTERVALS`].
    pub interval: u32,
    /// Off by default: the show stops on the last still.
    pub looping: bool,
    /// The control pill is up (the pointer moved lately).
    pub controls: bool,
    /// The interval popover is open.
    pub picker: bool,
    /// "Paused" shows in the zoom chip's place.
    pub chip: bool,
    /// Bumped whenever the slide's clock restarts (a step, a resume, a new
    /// interval), so the app re-arms its timer once the slide is painted.
    pub epoch: u64,
    /// The info panel and filmstrip as they were before the show. Put
    /// back when it stops, unless they were toggled during it.
    saved_info: Option<bool>,
    saved_strip: Option<bool>,
}

/// What the slide timer running out did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    /// Paused, or no show: nothing.
    Idle,
    /// On to the next still.
    Next,
    /// The last still, loop off: the show stopped (toast "End of slideshow").
    Ended,
}

impl Viewer {
    /// The stills the show walks, as indices into `items`.
    fn stills(&self) -> impl Iterator<Item = usize> + '_ {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, n)| showable(Path::new(n)))
            .map(|(i, _)| i)
    }

    /// The next still from `from` going `dir` (+1 or −1), wrapping round
    /// when `wrap`; files `exists` refuses are skipped.
    fn still_after(
        &self,
        from: usize,
        dir: i32,
        wrap: bool,
        exists: &dyn Fn(&OsString) -> bool,
    ) -> Option<usize> {
        let len = self.items.len() as i64;
        let mut i = from as i64;
        for _ in 0..len {
            i += i64::from(dir);
            if i < 0 || i >= len {
                if !wrap {
                    return None;
                }
                i = i.rem_euclid(len);
            }
            let n = &self.items[i as usize];
            if showable(Path::new(n)) && exists(n) {
                return Some(i as usize);
            }
        }
        None
    }

    fn still_at_or_after(&self, from: usize, exists: &dyn Fn(&OsString) -> bool) -> Option<usize> {
        let here = &self.items[from];
        if showable(Path::new(here)) && exists(here) {
            return Some(from);
        }
        self.still_after(from, 1, false, exists)
            .or_else(|| self.still_after(from, -1, false, exists))
    }

    /// `S` or the top bar's play button: start from the current still (or
    /// the nearest one after it). Ignored when the folder has none.
    pub fn start_show(&mut self, exists: &dyn Fn(&OsString) -> bool) -> Step {
        if self.show.is_some() {
            return Step::Ignored;
        }
        let Some(start) = self.still_at_or_after(self.index, exists) else {
            return Step::Ignored;
        };
        let step = self.go(start);
        self.zoom = Zoom::Fit;
        self.pan = (0.0, 0.0);
        self.chrome_hidden = false;
        let (interval, looping) = self.show_setup;
        self.show_ended = false;
        self.show_played = false;
        self.show_failed.clear();
        self.show = Some(Show {
            paused: false,
            interval,
            looping,
            controls: false,
            picker: false,
            chip: false,
            epoch: 0,
            saved_info: Some(self.info),
            saved_strip: Some(self.strip),
        });
        self.info = false;
        self.strip = false;
        match step {
            Step::Moved => Step::Moved,
            _ => Step::Changed,
        }
    }

    /// Esc (first press), `S` again, or the pill's stop: back to the plain
    /// viewer on the current still, chrome showing.
    /// A slide's decode came back, ok or failed. Returns true when the
    /// show should stop because no still in the folder could be played:
    /// every still failed and none was shown. The show is stopped then,
    /// back on the plain viewer with its chrome, on the error view.
    pub fn show_decoded(&mut self, ok: bool) -> bool {
        if self.show.is_none() {
            return false;
        }
        if ok {
            self.show_played = true;
            return false;
        }
        self.show_failed.insert(self.index);
        let all_failed = !self.show_played && self.stills().all(|i| self.show_failed.contains(&i));
        if all_failed {
            self.stop_show();
        }
        all_failed
    }

    pub fn stop_show(&mut self) {
        self.show_played = false;
        self.show_failed.clear();
        if let Some(show) = self.show.take() {
            self.show_setup = (show.interval, show.looping);
            if let Some(info) = show.saved_info {
                self.info = info;
            }
            if let Some(strip) = show.saved_strip {
                self.strip = strip;
            }
            self.chrome_hidden = false;
        }
    }

    /// [Restart] on the end toast: from the folder's first still.
    pub fn restart_show(&mut self, exists: &dyn Fn(&OsString) -> bool) -> Step {
        self.stop_show();
        let Some(first) = self.stills().find(|&i| exists(&self.items[i])) else {
            return Step::Ignored;
        };
        let moved = self.go(first);
        match (moved, self.start_show(exists)) {
            (_, Step::Ignored) => Step::Ignored,
            (Step::Moved, _) | (_, Step::Moved) => Step::Moved,
            _ => Step::Changed,
        }
    }

    /// The still the timer moves to next, ignoring whether it still exists
    /// (for decoding it ahead).
    pub fn show_next(&self) -> Option<usize> {
        let wrap = self.show.as_ref()?.looping;
        self.still_after(self.index, 1, wrap, &|_| true)
    }

    /// "3 / 12": the counter counts stills while a show runs.
    pub fn show_counter(&self) -> String {
        let at = self.stills().take_while(|&i| i < self.index).count();
        format!("{} / {}", at + 1, self.stills().count())
    }

    fn restart_clock(&mut self) {
        if let Some(s) = self.show.as_mut() {
            s.epoch += 1;
        }
    }

    /// Pause (zooming, `I`, `F` and turns do this too), showing the chip.
    fn pause(&mut self) {
        if let Some(s) = self.show.as_mut() {
            if !s.paused {
                s.paused = true;
                s.chip = true;
            }
            s.picker = false;
        }
    }

    pub fn toggle_pause(&mut self) {
        let Some(s) = self.show.as_mut() else { return };
        if s.paused {
            s.paused = false;
            s.chip = false;
            s.epoch += 1;
        } else {
            s.paused = true;
            s.chip = true;
        }
        s.picker = false;
    }

    /// Prev/next by hand: the clock restarts on the new still. With loop
    /// on the ends wrap round.
    pub fn show_step(&mut self, dir: i32, exists: &dyn Fn(&OsString) -> bool) -> Step {
        let Some(wrap) = self.show.as_ref().map(|s| s.looping) else {
            return Step::Ignored;
        };
        let step = match self.still_after(self.index, dir, wrap, exists) {
            Some(i) => self.go(i),
            None => Step::Changed,
        };
        self.restart_clock();
        step
    }

    fn show_jump(&mut self, last: bool, exists: &dyn Fn(&OsString) -> bool) -> Step {
        let mut stills: Vec<usize> = self.stills().filter(|&i| exists(&self.items[i])).collect();
        if last {
            stills.reverse();
        }
        let step = match stills.first() {
            Some(&i) => self.go(i),
            None => Step::Changed,
        };
        self.restart_clock();
        step
    }

    /// The slide's time is up.
    pub fn tick(&mut self, exists: &dyn Fn(&OsString) -> bool) -> Tick {
        let Some(show) = self.show.as_ref() else {
            return Tick::Idle;
        };
        if show.paused {
            return Tick::Idle;
        }
        match self.still_after(self.index, 1, show.looping, exists) {
            Some(i) => {
                self.go(i);
                self.restart_clock();
                Tick::Next
            }
            None => {
                self.stop_show();
                self.show_ended = true;
                Tick::Ended
            }
        }
    }

    pub fn set_interval(&mut self, secs: u32) -> bool {
        let Some(s) = self.show.as_mut() else {
            return false;
        };
        if !INTERVALS.contains(&secs) {
            return false;
        }
        s.interval = secs;
        s.picker = false;
        s.epoch += 1;
        true
    }

    /// A key while the show runs. `None` passes it on to the usual viewer
    /// keys (zoom, turn, `I`, `F`), which pause the show first.
    pub fn show_key(&mut self, text: &str, exists: &dyn Fn(&OsString) -> bool) -> Option<Step> {
        use crate::app::keys;
        self.show.as_ref()?;
        let step = match text {
            " " => {
                self.toggle_pause();
                Step::Changed
            }
            keys::LEFT | "h" => self.show_step(-1, exists),
            keys::RIGHT | "l" => self.show_step(1, exists),
            keys::HOME => self.show_jump(false, exists),
            keys::END => self.show_jump(true, exists),
            keys::ESCAPE | "q" | "s" | "S" => {
                self.stop_show();
                Step::Changed
            }
            "+" | "=" | "-" | "0" | "1" | "r" | "R" => {
                self.pause();
                return None;
            }
            "i" | "f" => {
                self.pause();
                if let Some(s) = self.show.as_mut() {
                    if text == "i" {
                        s.saved_info = None;
                    } else {
                        s.saved_strip = None;
                    }
                }
                return None;
            }
            _ => Step::Ignored,
        };
        Some(step)
    }

    /// A button on the control pill (or the popover, or the end toast).
    pub fn show_command(&mut self, cmd: &str, exists: &dyn Fn(&OsString) -> bool) -> Step {
        match cmd {
            "restart" => return self.restart_show(exists),
            "end-close" if self.show_ended => {
                self.show_ended = false;
                return Step::Changed;
            }
            _ => {}
        }
        if self.show.is_none() {
            return Step::Ignored;
        }
        match cmd {
            "prev" => self.show_step(-1, exists),
            "next" => self.show_step(1, exists),
            "toggle" => {
                self.toggle_pause();
                Step::Changed
            }
            "loop" => {
                if let Some(s) = self.show.as_mut() {
                    s.looping = !s.looping;
                }
                Step::Changed
            }
            "stop" => {
                self.stop_show();
                Step::Changed
            }
            "picker" => {
                if let Some(s) = self.show.as_mut() {
                    s.picker = !s.picker;
                    s.controls = true;
                }
                Step::Changed
            }
            secs => match secs.parse() {
                Ok(n) if self.set_interval(n) => Step::Changed,
                _ => Step::Ignored,
            },
        }
    }

    /// The pointer moved: bring the pill up. True when that changed it.
    pub fn show_controls(&mut self) -> bool {
        match self.show.as_mut() {
            Some(s) if !s.controls => {
                s.controls = true;
                true
            }
            _ => false,
        }
    }

    /// The pill's idle time ran out; it stays while the popover is open.
    pub fn hide_controls(&mut self) -> bool {
        match self.show.as_mut() {
            Some(s) if s.controls && !s.picker => {
                s.controls = false;
                true
            }
            _ => false,
        }
    }

    pub fn hide_chip(&mut self) -> bool {
        match self.show.as_mut() {
            Some(s) if s.chip => {
                s.chip = false;
                true
            }
            _ => false,
        }
    }
}

/// "5s": the interval chip's label.
pub fn interval_label(secs: u32) -> String {
    format!("{secs}s")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::keys;

    fn names(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    const ALL: &[&str] = &[
        "a.jpg",
        "clip.mp4",
        "b.png",
        "song.flac",
        "c.webp",
        "d.heic",
        "e.jpg",
    ];

    fn viewer(start: &str) -> Viewer {
        Viewer::open(&names(ALL), &OsString::from(start)).unwrap()
    }

    fn all_exist(_: &OsString) -> bool {
        true
    }

    #[test]
    fn the_show_walks_stills_only_and_counts_them() {
        let mut v = viewer("a.jpg");
        assert_eq!(v.start_show(&all_exist), Step::Changed);
        assert_eq!(v.show_counter(), "1 / 5", "the HEIC is counted");
        let mut seen = vec![v.current().clone()];
        while v.tick(&all_exist) == Tick::Next {
            seen.push(v.current().clone());
        }
        assert_eq!(
            seen,
            names(&["a.jpg", "b.png", "c.webp", "d.heic", "e.jpg"])
        );
        assert!(v.show.is_none(), "loop off: stopped on the last still");
        assert!(v.show_ended);
        assert_eq!(v.show_command("end-close", &all_exist), Step::Changed);
        assert!(!v.show_ended);
        assert_eq!(v.current(), "e.jpg");
    }

    #[test]
    fn starting_on_a_video_begins_at_the_next_still() {
        let mut v = viewer("clip.mp4");
        assert_eq!(v.start_show(&all_exist), Step::Moved);
        assert_eq!(v.current(), "b.png");
        assert_eq!(v.show_counter(), "2 / 5");
        let none = Viewer::open(&names(&["x.mp4", "y.flac"]), &"x.mp4".into());
        let mut none = none.unwrap();
        assert_eq!(none.start_show(&all_exist), Step::Ignored);
        assert!(none.show.is_none());
    }

    #[test]
    fn space_pauses_and_resumes_with_a_fresh_clock_and_the_chip() {
        let mut v = viewer("a.jpg");
        v.start_show(&all_exist);
        let e0 = v.show.as_ref().unwrap().epoch;
        assert_eq!(v.show_key(" ", &all_exist), Some(Step::Changed));
        let s = v.show.clone().unwrap();
        assert!(s.paused && s.chip);
        assert_eq!(
            v.tick(&all_exist),
            Tick::Idle,
            "paused: the timer does nothing"
        );
        assert_eq!(v.current(), "a.jpg");
        assert!(v.hide_chip());
        v.show_key(" ", &all_exist);
        let s = v.show.clone().unwrap();
        assert!(!s.paused && !s.chip && s.epoch > e0);
    }

    #[test]
    fn arrows_step_and_restart_the_clock_wrapping_only_with_loop() {
        let mut v = viewer("b.png");
        v.start_show(&all_exist);
        let e0 = v.show.as_ref().unwrap().epoch;
        assert_eq!(v.show_key(keys::RIGHT, &all_exist), Some(Step::Moved));
        assert_eq!(v.current(), "c.webp", "skips the audio file");
        assert!(v.show.as_ref().unwrap().epoch > e0);
        v.show_key(keys::LEFT, &all_exist);
        v.show_key(keys::LEFT, &all_exist);
        assert_eq!(v.current(), "a.jpg");
        assert_eq!(
            v.show_key("h", &all_exist),
            Some(Step::Changed),
            "first, no wrap"
        );
        assert_eq!(v.show_command("loop", &all_exist), Step::Changed);
        v.show_key("h", &all_exist);
        assert_eq!(v.current(), "e.jpg", "loop on wraps backwards");
        assert_eq!(v.tick(&all_exist), Tick::Next);
        assert_eq!(v.current(), "a.jpg", "and the timer wraps forwards");
        v.show_key(keys::END, &all_exist);
        assert_eq!(v.current(), "e.jpg");
        v.show_key(keys::HOME, &all_exist);
        assert_eq!(v.current(), "a.jpg");
    }

    #[test]
    fn esc_first_stops_the_show_then_closes_the_viewer() {
        let mut v = viewer("a.jpg");
        v.info = true;
        v.start_show(&all_exist);
        assert!(!v.info && !v.strip, "panels hide while it plays");
        v.tick(&all_exist);
        assert_eq!(v.show_key(keys::ESCAPE, &all_exist), Some(Step::Changed));
        assert!(v.show.is_none());
        assert_eq!(v.current(), "b.png", "stays on the current still");
        assert!(v.info && v.strip, "panels come back as they were");
        assert_eq!(
            v.show_key(keys::ESCAPE, &all_exist),
            None,
            "no show: not ours"
        );
        assert_eq!(
            v.key(keys::ESCAPE, (1.0, 1.0), (1.0, 1.0)),
            Step::Close,
            "the second Esc goes back to the browser"
        );
    }

    #[test]
    fn zoom_turn_info_and_filmstrip_pause_and_pass_the_key_on() {
        let mut v = viewer("a.jpg");
        v.start_show(&all_exist);
        assert_eq!(v.show_key("+", &all_exist), None);
        assert!(v.show.as_ref().unwrap().paused);
        v.key("+", (4000.0, 2000.0), (1000.0, 1000.0));
        assert!(matches!(v.zoom, Zoom::Scale(_)));
        v.show_key(" ", &all_exist);
        assert_eq!(v.show_key("i", &all_exist), None);
        v.key("i", (1.0, 1.0), (1.0, 1.0));
        assert!(v.info && v.show.as_ref().unwrap().paused);
        v.stop_show();
        assert!(v.info, "opened during the show: it stays open");
        assert!(v.strip, "untouched: put back");
    }

    #[test]
    fn files_gone_mid_show_are_skipped() {
        let mut v = viewer("a.jpg");
        v.start_show(&all_exist);
        let gone = |n: &OsString| n != "b.png" && n != "c.webp";
        assert_eq!(v.tick(&gone), Tick::Next);
        assert_eq!(v.current(), "d.heic");
        // A reread drops a file: the show keeps going on what is left.
        assert!(v.retain(|n| n != "a.jpg"));
        assert!(v.show.is_some());
        // Every still gone: the show stops, the viewer stays.
        assert!(v.retain(|n| n == "clip.mp4"));
        assert!(v.show.is_none());
    }

    #[test]
    fn the_pill_sets_the_interval_and_restart_begins_at_the_first_still() {
        let mut v = viewer("c.webp");
        v.start_show(&all_exist);
        assert_eq!(v.show.as_ref().unwrap().interval, DEFAULT_INTERVAL);
        v.show_command("picker", &all_exist);
        assert!(v.show.as_ref().unwrap().picker);
        assert!(
            !v.hide_controls(),
            "the pill stays while the popover is open"
        );
        assert_eq!(v.show_command("10", &all_exist), Step::Changed);
        let s = v.show.clone().unwrap();
        assert_eq!((s.interval, s.picker), (10, false));
        assert_eq!(
            v.show_command("7", &all_exist),
            Step::Ignored,
            "not offered"
        );
        assert!(v.hide_controls());
        assert!(v.show_controls());
        assert!(!v.show_controls(), "already up");
        v.tick(&all_exist);
        assert_eq!(v.current(), "d.heic");
        v.tick(&all_exist);
        assert_eq!(v.tick(&all_exist), Tick::Ended);
        assert!(v.show_ended, "the end toast shows");
        assert_eq!(v.show_command("restart", &all_exist), Step::Moved);
        assert!(!v.show_ended, "and goes with the restart");
        assert_eq!(v.current(), "a.jpg");
        assert_eq!(v.show.as_ref().unwrap().interval, 10, "keeps its interval");
        assert_eq!(interval_label(10), "10s");
        v.show_command("stop", &all_exist);
        assert!(v.show.is_none());
    }

    #[test]
    fn raw_photos_join_the_show_and_an_all_raw_failure_stops_it() {
        let all = names(&["a.jpg", "clip.mp4", "b.dng", "c.CR2", "d.nef"]);
        let mut v = Viewer::open(&all, &OsString::from("b.dng")).unwrap();
        assert_eq!(v.start_show(&all_exist), Step::Changed);
        assert_eq!(v.show_counter(), "2 / 4", "RAW stills are counted");
        let mut seen = vec![v.current().clone()];
        while v.tick(&all_exist) == Tick::Next {
            seen.push(v.current().clone());
        }
        assert_eq!(
            seen,
            names(&["b.dng", "c.CR2", "d.nef"]),
            "on to the end, loop off"
        );

        // A folder of RAW files that all fail to decode: the show stops
        // on the error view with the chrome back.
        let raws = names(&["a.arw", "b.raf", "c.rw2", "d.orf"]);
        let mut v = Viewer::open(&raws, &OsString::from("a.arw")).unwrap();
        v.start_show(&all_exist);
        for name in ["a.arw", "b.raf", "c.rw2"] {
            assert_eq!(v.current(), name);
            assert!(!v.show_decoded(false), "{name}: stills left to try");
            let next = v.show_next().unwrap();
            v.go(next);
        }
        assert_eq!(v.current(), "d.orf");
        assert!(v.show_decoded(false), "every RAW failed");
        assert!(v.show.is_none(), "the show stopped");
        assert!(!v.chrome_hidden, "chrome is back");
    }

    #[test]
    fn a_show_where_every_still_fails_stops_on_the_error_view() {
        let mut v = viewer("a.jpg");
        assert!(!v.show_decoded(false), "no show: nothing to stop");
        v.start_show(&all_exist);
        // a.jpg, b.png, c.webp fail; d.heic and e.jpg still to try.
        for name in ["a.jpg", "b.png", "c.webp"] {
            assert_eq!(v.current(), name);
            assert!(!v.show_decoded(false), "{name}: stills left to try");
            let next = v.show_next().unwrap();
            v.go(next);
        }
        assert_eq!(v.current(), "d.heic");
        assert!(!v.show_decoded(false));
        let next = v.show_next().unwrap();
        v.go(next);
        assert_eq!(v.current(), "e.jpg");
        assert!(v.show_decoded(false), "every still failed");
        assert!(v.show.is_none(), "the show stopped");
        assert!(!v.show_ended, "not the end-of-slideshow toast");
        assert!(!v.chrome_hidden, "chrome is back");
        assert_eq!(v.current(), "e.jpg", "stays on the error view");
        assert!(v.show_failed.is_empty());

        // One slide played: a later run of failures doesn't claim none did.
        v.start_show(&all_exist);
        assert_eq!(v.current(), "e.jpg");
        v.go(0);
        assert!(!v.show_decoded(true));
        for _ in 0..5 {
            assert!(!v.show_decoded(false));
            if let Some(next) = v.show_next() {
                v.go(next);
            }
        }
        assert!(v.show.is_some(), "the show keeps going");
    }
}
