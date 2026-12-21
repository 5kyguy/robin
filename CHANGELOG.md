# Changelog

All notable changes to **Robin** are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Pushing a `v*` tag whose version matches `Cargo.toml` makes CI build the
release tarball and publish the GitHub Release; see the
[Releases page](https://github.com/5kyguy/robin/releases).

## [0.1.1] - 2026-12-21

### Fixed

- Robin opens in the desktop's theme now instead of always cyan: it
  reads R2-D2's `skyguy-visual` document at
  `$XDG_STATE_HOME/r2-d2/theme.json`, dark roles under `colors.dark`.
  The old loader looked at `~/.config/r2-d2/theme.json`, a path R2-D2
  never writes, and the startup path never called it.
- Theme changes reach an open Robin live now: the state directory is
  watched, and a changed document recolors the window, crossfading the
  colours over 120ms.

## [0.1.0] - 2026-11-12

Initial release.

### Added

- Native, offline file manager and media viewer for the R2-D2 desktop:
  file browsing, image viewing, and video playback in one application
  (Rust backend, Slint interface).
- The list: click a column header to sort by it, again to reverse;
  folders stay on top and names sort naturally; the open folder
  refreshes by itself when other apps change it, keeping the selection
  and scroll position.
- Copy and move with conflict handling — Replace and Merge, with
  cancelling cleaning up the items the job added.
- Video and audio playback in the viewer through run-time-loaded
  libmpv: transport controls, keyboard bindings, resume positions, and
  an [Open in default player] fallback when libmpv is absent.
