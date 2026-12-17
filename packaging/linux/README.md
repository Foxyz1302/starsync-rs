# Starsync on Linux — install notes

## Prerequisites

- **libmpv** (system library; `starsync-rs` links `libmpv.so.2`):
  - Debian/Ubuntu: `sudo apt install libmpv2`
  - Arch: `sudo pacman -S mpv`
  - Fedora: `sudo dnf install mpv-libs`
- **python3** for `update.sh` (standard library only; no OpenSSL needed
  on the client).
- A desktop environment that honours `.desktop` entries (for the
  launcher icon and `starsync://` links). Running the binary from a
  terminal works without one.

The dedicated server `starsync-server` is a standalone Rust binary. It
needs no display, web assets or config files: flags and an optional YAML/JSON
config are read from the command line/file, and it downloads `yt-dlp` into
its state folder on first web-link use. Logs and `yt-dlp` go to
`$STATE_DIRECTORY` under systemd, else next to the binary when writable,
else `~/.cache/watch-together/`.

## Contents of the tarball

`starsync-<version>-linux-x64.tar.gz` contains one top-level folder:

```
starsync-<version>-linux-x64/
  starsync-rs                 desktop app (stamped with VERSION)
  starsync-server             dedicated server (stamped with VERSION)
  update.sh                   signed whole-folder update checker/installer
  update.py                   updater implementation (run via update.sh)
  starsync.service            systemd unit for the dedicated server
  THIRD_PARTY_LICENSES.txt    linked crates + bundled notices
  share/applications/starsync-rs.desktop
  share/icons/hicolor/...
  share/doc/starsync/README.packaging.txt
```

## Install the desktop app

Per-user install:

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

Keep the unpacked folder together (for example `/opt/starsync` or
`~/.local/share/starsync`) if you want `update.sh` to update both
binaries, the icons and the scripts as one bundle.

## Dedicated server and systemd

Unpack the tarball to `/opt/starsync` (rename the versioned folder):

```sh
sudo tar xzf starsync-<version>-linux-x64.tar.gz -C /opt
sudo mv /opt/starsync-<version>-linux-x64 /opt/starsync
```

Run it directly:

```sh
/opt/starsync/starsync-server --port 8080 --secret <password>
```

It prints `READY port=… name=…` once listening and stops cleanly on Ctrl+C
or SIGTERM. A dedicated server has no host; everyone joins it with a
`starsync://` invite link or host/port/password. `--help` lists every flag
(`--name`, `--media`, `--advertise-host`, `--jellyfin`, `--[no-]yt-dlp`,
`--yt-dlp-dir`, `--yt-dlp-cookies`, `--animeflow`, `--config`, `--log-dir`).

Example `--config` YAML (keeps the password off the process list; use a
root-only file, and `jellyfin:`/`--jellyfin` for a relay login):

```yaml
port: 8080
secret: change-me
name: Movie night
mediaPath: ""
advertiseHost: ""
ytDlp: true
ytDlpDir: ""
ytDlpCookies: ""
animeFlow: ""
```

Install the service:

```sh
sudo cp /opt/starsync/starsync.service /etc/systemd/system/starsync.service
sudo systemctl daemon-reload
sudo systemctl enable --now starsync
```

Edit `ExecStart` in the unit (prefer `--config /etc/starsync.yaml` over
`--secret` on the command line). The unit uses `DynamicUser=true` and
`StateDirectory=starsync`, so logs (`server-YYYY-MM-DD.log`,
`session-YYYY-MM-DD.log`) and the downloaded `yt-dlp` live under
`/var/lib/starsync`. Only the server's one TCP port needs to be reachable.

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

## Updates

`update.sh` reads the signed release feed (Ed25519 signature and SHA-256
verified; see `docs/notes/2026-12-17-signed-updates.md` and
`docs/notes/2026-12-17-server-packaging.md`):

```sh
cd /opt/starsync
./update.sh --check-update    # only report whether a newer release exists
./update.sh                   # download, verify, swap the whole folder
sudo systemctl restart starsync
```

When the signed manifest carries the release archive (`bundles.<platform>`),
the whole folder is staged inside the install root and swapped top-level
entries with rollback; the previous files are removed only after the swap
succeeds. For older manifests without bundle archives, `update.sh` updates
only `starsync-rs` (with a backup under `.starsync-backup-*`) and says that
supporting files need the full tarball. `--dev` selects the dev channel;
`--manifest-url <https-url>` overrides the manifest address.

The app's own Settings → Updates installs the signed standalone
`starsync-rs` executable in place. The bundled server's legacy
`--upgrade`/`--check-update` flags point at the old vendored feed and are
not the supported bundle update path; use `update.sh`.

Release signing tools (on the publisher's machine, Python 3 + OpenSSL):
`scripts/package-linux.sh`, `scripts/sign-update.py` (with optional
`--linux-bundle`/`--windows-bundle`), `scripts/sign-config.py`.

## Uninstall

Remove the binaries from your PATH, `~/.local/share/applications/
starsync-rs.desktop` and `~/.local/share/icons/hicolor/*/apps/
starsync-rs.png`, then point the scheme elsewhere or drop it:

```sh
xdg-mime default <other-handler>.desktop x-scheme-handler/starsync
update-desktop-database ~/.local/share/applications 2>/dev/null || true
```

Your settings/history stay in `~/.local/share/starsync/`; delete
that folder too for a clean removal. For the server: disable/remove the
unit and delete `/opt/starsync` plus `/var/lib/starsync`.

## Notes

- Rooms can use a dedicated server or a friend's server.
- Headless/snap tooling can opt out of single-instance with
  `STARSYNC_NO_SINGLE_INSTANCE=1`.
