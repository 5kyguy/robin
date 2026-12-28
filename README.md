# Robin

Robin is a native, offline file manager and media viewer for [R2-D2](https://github.com/5kyguy/r2-d2), sky's Hyprland desktop. It replaces both Thunar and Omaroll: file browsing, image viewing, and video playback live in one application. The backend is Rust and the interface is Slint. The application id is `dev.skyguy.robin`.

The window title follows the open folder. Theme, text size, and reduced motion follow the desktop. Right-click a file for wallpaper, share, annotate, and the other R2-D2 handoffs; PDFs open in Zathura and archives in File Roller. Right-click empty space and choose About for the version and the repository.

Robin is licensed under the GNU General Public License version 3 only (GPL-3.0-only). There is no "or later" option.

## Install (Linux x86_64)

```bash
curl -fsSL https://skyguy.dev/robin/install | bash
```

The [installer](scripts/install.sh) verifies the latest release against `SHA256SUMS` and installs `~/.local/bin/robin`. Run it again to update. It leaves your desktop and default apps alone. On R2-D2, use `r2-d2-install-robin` for desktop integration.

## Copy and move conflicts

Cancelling a copy or move removes the items that job added. It does not
restore a file that a Replace or Merge overwrote; that file keeps the
copied contents. Anything the cleanup can't remove is listed under the
job's Details.

## The list

Click a column header to sort by it, again to reverse; folders stay on
top and names sort naturally (`frame-2` before `frame-10`). Modified
shows the time for today and the date before that. The open folder
refreshes by itself when other apps change it, keeping the selection
and scroll position.

## Video and audio

Opening a video or audio file (double-click or Enter) plays it in
Robin's viewer, with the transport in place of the toolbar: play and
pause, the time, a scrub track, volume, speed, loop, subtitles and
fullscreen. Space plays and pauses, `j`/`k` seek 5 seconds, `,`/`.`
step a frame, `m` mutes, and Enter or F11 toggle fullscreen. Robin
remembers where a file was left and offers to resume it. The top bar's
open-with button still hands the file to the desktop's default player.

Playback needs **libmpv** (`libmpv.so.2`; the `mpv` package on Arch,
`libmpv2` on Debian and Ubuntu). Robin loads it at run time, so it
builds and runs without it; without libmpv the viewer says so and
offers [Open in default player] instead. Set `ROBIN_NO_MPV=1` to try
that path on a machine that has libmpv. Robin never reads mpv's config
or scripts and never writes its watch-later files; resume positions
are kept in `$XDG_CACHE_HOME/robin/resume`.

## Drag and drop with other apps

**Drag and drop with other apps doesn't work on Wayland yet, including
Hyprland.** Dropping files from another app into Robin does nothing
there, and dragging files out of Robin into another app doesn't work
on any platform.

Why, and what does work (Robin uses Slint 1.17.1 on winit 0.30):

- **Dragging out of Robin: not supported anywhere.** Slint's
  `DragArea` only works inside the window, its `DataTransfer` carries
  plain text, an image or in-app data but no `text/uri-list`, and the
  winit backend can't start a system drag.
- **Dropping into Robin on Wayland: not supported.** winit 0.30 has no
  Wayland drag and drop
  ([winit#1881](https://github.com/rust-windowing/winit/issues/1881)).
  It was added in winit 0.31
  ([winit#4571](https://github.com/rust-windowing/winit/pull/4571),
  merged July 2026, in the 0.31 betas), but Slint still builds on winit
  0.30 (`slint::winit_030`), so Robin can't use it until Slint moves to
  0.31.
- **Dropping into Robin on X11: works, with limits.** Files land in the
  open folder, and are always **copied**, never moved: winit hands Robin
  paths with symlinks already resolved, so moving could relocate a
  link's target instead of the link. winit resolves links, so a dropped
  symlink copies the file or folder it points to. Dropping items onto
  the folder they are already in copies nothing and says so. winit 0.30
  reports only the paths, with no pointer position and no modifier keys, so a drop always lands in the open folder (not
  the folder row under the pointer), Ctrl/Shift can't pick copy or
  move, and nothing highlights while dragging. Items already in the
  open folder, and folders dropped into themselves, are ignored.

### Opt-in workaround on Wayland: run Robin through XWayland

winit picks Wayland when `WAYLAND_DISPLAY` is set and falls back to X11
when it is empty and `DISPLAY` is set. Starting Robin with an empty
`WAYLAND_DISPLAY` makes it an XWayland window, where the X11 drop path
above applies:

```sh
WAYLAND_DISPLAY= robin
```

This needs XWayland running (on Hyprland, `xwayland { enabled = true }`,
the default). Whether a drop from a native Wayland app reaches an
XWayland window depends on the compositor bridging Wayland drags to
XDND; drops from other XWayland apps go through X11 directly. This has
not been tested on Hyprland. Tradeoffs:

- It may look blurry on scaled outputs, since XWayland windows are
  upscaled unless `xwayland { force_zero_scaling = true }` is set (which
  then needs app-side scaling, e.g. `SLINT_SCALE_FACTOR`).
- Robin loses native Wayland: no fractional scaling, and Wayland
  clipboard and input go through XWayland.
- The X11 drop limits above still apply.

It isn't the default and Robin doesn't add a flag for it; the variable
is all it takes.
