# Starsync on Linux — install notes

## Prerequisites

- **libmpv** (system library; the binary links `libmpv.so.2`):
  - Debian/Ubuntu: `sudo apt install libmpv2`
  - Arch: `sudo pacman -S mpv`
  - Fedora: `sudo dnf install mpv-libs`
- A desktop environment that honours `.desktop` entries (for the
  launcher icon and `starsync://` links). Running the binary from a
  terminal works without one.

## Install from the tarball

The tarball (`starsync-<version>-linux-x64.tar.gz`) contains the
binary plus `share/` assets. Per-user install:

```sh
tar xzf starsync-<version>-linux-x64.tar.gz
cd starsync-<version>-linux-x64
mkdir -p ~/.local/bin
cp starsync-rs ~/.local/bin/                      # or anywhere on PATH
cp -r share/applications ~/.local/share/
cp -r share/icons ~/.local/share/
xdg-mime default starsync-rs.desktop x-scheme-handler/starsync
update-desktop-database ~/.local/share/applications 2>/dev/null || true
starsync-rs
```

For a system-wide install, use `/usr/local/bin` +
`/usr/local/share/{applications,icons}` with `sudo` instead.

## `starsync://` links

The desktop entry declares `MimeType=x-scheme-handler/starsync;`
and the `xdg-mime default` line above makes it the handler, so
clicking an invite link starts Starsync (or, when it is already
running, hands the invite to the running window — the app is
single-instance: a second start forwards its link and exits).

Check the registration any time:

```sh
xdg-mime query default x-scheme-handler/starsync   # -> starsync-rs.desktop
```

## Uninstall

Remove the binary from your PATH, `~/.local/share/applications/
starsync-rs.desktop` and `~/.local/share/icons/hicolor/*/apps/
starsync.png`, then point the scheme elsewhere or drop it:

```sh
xdg-mime default <other-handler>.desktop x-scheme-handler/starsync
update-desktop-database ~/.local/share/applications 2>/dev/null || true
```

Your settings/history stay in `~/.local/share/starsync/`; delete
that folder too for a clean removal.

## Notes

- Rooms use the hosted server. For signed executable updates see
  [the publishing guide](../../docs/notes/2026-12-17-signed-updates.md).
- Headless/snap tooling can opt out of single-instance with
  `STARSYNC_NO_SINGLE_INSTANCE=1`.
- Windows packaging is a later slice (scheme registration there is
  not part of this package).
