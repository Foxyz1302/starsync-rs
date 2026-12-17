Starsync (Linux) — packaging notes
==================================

This tarball carries the `starsync` binary, its desktop entry and
icons. It does NOT carry a server binary or an updater: rooms run on
the hosted server (or a friend's), per the app's design.

Runtime dependency: system libmpv (the binary links `libmpv.so.2`).
Install it from your distro before first run, e.g.
  Debian/Ubuntu:  sudo apt install libmpv2
  Arch:           sudo pacman -S mpv
  Fedora:         sudo dnf install mpv-libs

Install steps (per-user) and the `starsync://` scheme registration
are in README.md next to the packaging sources; in short: put the
binary on your PATH, copy `share/applications/starsync.desktop` and
`share/icons/hicolor/` into `~/.local/share/`, then
`xdg-mime default starsync.desktop x-scheme-handler/starsync`.

License: MIT OR Apache-2.0 (see the crate manifest). Icons are the
app's own, from the Flutter app's assets.
