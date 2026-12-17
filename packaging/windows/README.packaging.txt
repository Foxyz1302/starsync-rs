Starsync RS (Windows) — packaging notes
=======================================

This folder carries:
  starsync-rs.exe          desktop app (the window, player, library)
  starsync-server.exe      dedicated server for an always-on box or VPS
  libmpv-2.dll             the player engine (LGPL build; keep next to the exe)
  update.bat / update.py   signed release update checker/installer (needs Python 3)
  THIRD_PARTY_LICENSES.txt third-party crate list + bundled notices
  libmpv-licenses.txt      libmpv/FFmpeg license text when shipped by the packager

The app plays your own media files locally; rooms use a dedicated server
or a friend's server. Both exes embed the release version.

Requirements: Windows 10/11 x64. No WebView, no .NET, no VC++
redistributable — the exe is statically linked apart from system
DLLs and libmpv. Keep `libmpv-2.dll` next to `starsync-rs.exe`
(Windows finds it in the exe's folder).

Dedicated server: run
  starsync-server.exe --port 8080 --secret <password>
It prints `READY port=... name=...` once listening and stops on Ctrl+C.
It needs no display, web assets or config files: flags and an optional
YAML/JSON --config file are read at start, yt-dlp downloads into the
folder next to the exe on first use (or --yt-dlp-dir), and logs go next
to the binary (or --log-dir). `--help` lists every flag.

`starsync://` invite links: the first run of the release build
registers this install as the handler (per user,
HKCU\Software\Classes\starsync — no admin needed), so a friend's
link starts this app. Moving the folder re-registers on the next
run. Opt out with the environment variable
STARSYNC_NO_URL_SCHEME=1.

Updates: run `update.bat [--check-update]` from this folder. It needs
Python 3 on PATH (`py -3` or `python`), verifies the signed Ed25519 release
manifest and SHA-256, and swaps the bundle folder (rolling back on failure)
or updates the standalone starsync-rs.exe when the manifest has no bundle
archive. Restart the app after updating; restart starsync-server.exe if it
is running. In-app Settings -> Updates installs only the signed standalone
executable. The server's legacy --upgrade/--check-update flags point at the
old vendored feed and are not the supported bundle update path.

Data locations: settings/identity/logs in
%APPDATA%\Starsync, thumbnail cache in
%LOCALAPPDATA%\Starsync\cache, screenshots in
%USERPROFILE%\Pictures\Starsync.

Unsigned build: this exe is not code-signed, so Windows
SmartScreen may warn on first run ("Windows protected your PC").
That is expected for this build — choose "More info" → "Run
anyway" if you trust where you got it.

License: MIT for Starsync itself (the dedicated server and vendored server
core are adapted from the MIT-licensed rustysync port; see
THIRD_PARTY_LICENSES.txt). The bundled libmpv-2.dll is LGPL (built with
`-Dgpl=false`); its license text ships next to the DLL when the packager
provides it (libmpv-licenses.txt), otherwise from the mpv project.
