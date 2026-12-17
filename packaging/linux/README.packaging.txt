Starsync RS (Linux) — packaging notes
=====================================

This tarball carries:
  starsync-rs              desktop app (the window, player, library)
  starsync-server          dedicated server for an always-on box or VPS
  update.sh / update.py    signed release update checker/installer
  starsync.service         systemd unit for starsync-server
  THIRD_PARTY_LICENSES.txt third-party crate list + bundled notices
  share/applications/      starsync-rs.desktop (starsync:// scheme handler)
  share/icons/             hicolor icons
  share/doc/starsync/      this file

Both binaries embed the release version. Runtime dependency for the app:
system libmpv (starsync-rs links libmpv.so.2). Install it from your distro
before first run, e.g.
  Debian/Ubuntu:  sudo apt install libmpv2
  Arch:           sudo pacman -S mpv
  Fedora:         sudo dnf install mpv-libs
The dedicated server needs no display, web assets or config files: it
reads flags/an optional YAML/JSON config and downloads yt-dlp into its
state folder on first web-link use.

Install the app (per-user): put starsync-rs on your PATH, copy
share/applications/starsync-rs.desktop and share/icons/hicolor/ into
~/.local/share/, then
  xdg-mime default starsync-rs.desktop x-scheme-handler/starsync

Dedicated server: unpack the tarball, rename the folder to /opt/starsync,
edit starsync.service (prefer --config with a root-only YAML file over
--secret), copy it to /etc/systemd/system/starsync.service, then
  sudo systemctl daemon-reload && sudo systemctl enable --now starsync
It prints READY port=... name=... once listening; logs and yt-dlp live
under the unit's StateDirectory (/var/lib/starsync). See README.md next to
the packaging sources for the config example and flags.

Updates: ./update.sh [--check-update] verifies the signed release manifest
and SHA-256, then swaps the bundle folder with rollback (or updates the
standalone starsync-rs when the manifest has no bundle archive). Restart
the app and, for systemd, `sudo systemctl restart starsync`.

License: Starsync is MIT-licensed; the dedicated server and vendored
server core are adapted from the MIT-licensed rustysync port (see
THIRD_PARTY_LICENSES.txt and server/NOTICE.md in the source tree). Icons
are the app's own subset of Lucide (ISC; notice in THIRD_PARTY_LICENSES.txt).
