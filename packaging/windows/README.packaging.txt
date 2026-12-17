Starsync (Windows) — packaging notes
====================================

This folder carries `starsync-rs.exe` and its one runtime DLL,
`libmpv-2.dll` (the player engine; the app plays your own media
files locally, nothing is streamed by a server). Rooms use the hosted server or a friend's server.
Settings → Updates can install a signed executable in a writable
folder when a release is available. Restart after installation.
Use the full package to update supporting files.

Requirements: Windows 10/11 x64. No WebView, no .NET, no VC++
redistributable — the exe is statically linked apart from system
DLLs and libmpv. Keep `libmpv-2.dll` next to `starsync-rs.exe`
(Windows finds it in the exe's folder).

`starsync://` invite links: the first run of the release build
registers this install as the handler (per user,
HKCU\Software\Classes\starsync — no admin needed), so a friend's
link starts this app. Moving the folder re-registers on the next
run. Opt out with the environment variable
STARSYNC_NO_URL_SCHEME=1.

Data locations: settings/identity/logs in
%APPDATA%\Starsync, thumbnail cache in
%LOCALAPPDATA%\Starsync\cache, screenshots in
%USERPROFILE%\Pictures\Starsync.

Unsigned build: this exe is not code-signed, so Windows
SmartScreen may warn on first run ("Windows protected your PC").
That is expected for this build — choose "More info" → "Run
anyway" if you trust where you got it.

License: MIT OR Apache-2.0 for Starsync itself. The bundled
libmpv-2.dll is LGPL (built with `-Dgpl=false`); its license text
ships next to the DLL when the packager provides it
(libmpv-licenses.txt), otherwise from the mpv project.
