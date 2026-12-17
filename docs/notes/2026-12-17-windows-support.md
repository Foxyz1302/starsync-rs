# Windows support (ROADMAP 10) — 2026-12-17

Pin `f1e6c9abc`. Branch `feat/windows-support` (base `main d3662ac`).
Verified on this Linux box only; every runtime claim below is
**unverified** until an owner-gated real .exe run.

## What landed

1. **Platform paths** (`src/platform/paths.rs`): one pure resolver
   (injected env) for data/cache/thumbnails/config/pictures/
   runtime/lock/port. Linux results bit-for-bit (env-matrix tests
   pin the old branches, incl. the thumbs-vs-thumbnails split).
   Windows: `%APPDATA%\Starsync` data,
   `%LOCALAPPDATA%\Starsync\cache`, `%USERPROFILE%\Pictures`.
2. **mpv-session Windows export** (`export_windows.rs`): mirror of
   the Linux dmabuf session over `NativeSurface::push_shared`.
3. **Single-instance IPC**: loopback TCP + port file (below).
4. **Scheme registration**: `reg.exe`-based, Dart semantics.
5. **Package script** `scripts/package-windows.sh` + notes.

## Pin APIs (f1e6c9abc, `crates/rune-media/src/native_surface/`)

- `NativeSurface::push_shared(texture: windows::SharedTexture,
  frame_id: u64) -> Result<(), String>` (`mod.rs`, cfg(windows)).
- `windows::SharedTexture::from_nt_handle(handle: OwnedHandle,
  width, height, format: Format) -> Result<Self, String>`
  (`windows/shared.rs:104`); docs state the handle source is
  `CreateSharedHandle`/`DuplicateHandle` and is closed on Drop.
- `SharedTexture::on_release(f: FnOnce() + Send + 'static)` —
  fires after Rune's D3D12 copy completes, or immediately on
  drop/clear/supersede. Cloning + attaching on the clone preserves
  the prototype (pin `gpu_frame_tests.rs` clone test).
- Rune's importer caches the opened D3D12 resource keyed by the
  `Arc<OwnedHandle>` identity (`windows/cache.rs` TextureKey), so
  the backend caches a prototype per pool buffer and clones it.

Handle ownership: mpv-engine's `SurfaceBuffer` owns the NT handle
(closes on drop); Rune closes what it owns. Passing the borrowed
handle would double-close. We duplicate once per pool buffer via
std `BorrowedHandle::try_clone_to_owned` (DuplicateHandle inside
std) — the crate's one unsafe construction (`borrow_raw` on
mpv-engine's raw handle, valid while the frame lives), hence
`#![deny(unsafe_code)]` + module-scoped allow.

hwdec: `auto-safe` kept; expected `hwdec-current` under WGL export
is a copy-back d3d11va/dxva2 variant. Unverified.

## IPC choice

`std::os::windows::net` has no NamedPipe types on this toolchain
(probed with rustc for the windows-gnu target). Loopback TCP:
primary binds `127.0.0.1:0`, writes the port to
`<data dir>/starsync.port` (beside the lock; lock-holder writes,
stale file refused/overwritten like the Unix socket). Same
one-line protocol, same 2 s forward retry, focus via
`Tx::focus_window("main")` (already used; compiles for windows).

Residual risk: a stale port file whose port got reused by an
unrelated local process would receive the invite line. The file
is per-user (`%APPDATA%`); accepted, noted.

## Scheme registration vs Dart

Dart (`url_scheme.dart`): runtime registration at startup,
release-only, skips when the current command already matches,
writes via direct `RegSetKeyValueW` FFI, gated additionally on an
install root and no `STARSYNC_PROFILE`. Ours: same values/order,
same already-registered check, same release gate, via `reg.exe`
subprocesses (no new dep; the `windows` crate exists in the lock
only transitively via Rune). No install-root/profile concepts in
the Rune port yet — deviation noted. Opt out:
`STARSYNC_NO_URL_SCHEME=1`. Called from the primary process only.

## Builds (this Linux box, 2026-12-17)

- `cargo check --target x86_64-pc-windows-gnu -p starsync-core` ✓
- `cargo check --target x86_64-pc-windows-gnu -p mpv-session` ✓
- `cargo check --target x86_64-pc-windows-gnu -p starsync` ✓ —
  but only with a fake `x86_64-w64-mingw32-gcc` on PATH (empty
  object files): the real blocker is `aws-lc-sys` (ureq→rustls)
  needing mingw-gcc to compile C. No mingw, no sudo here.
- `cargo build --target x86_64-pc-windows-gnu -p mpv-session` ✗:
  `error calling dlltool 'x86_64-w64-mingw32-dlltool': No such
  file or directory` (exactly the pin README's GNU warning).
  Linking a real .exe needs mingw-w64 binutils + a libmpv import
  lib; MSVC on a Windows host needs only VS build tools (pin
  README recommends MSVC there; package script defaults to it on
  Windows hosts, GNU for Linux cross).
- Package script `--stage-only` ✓ verified here with fake exe/dll
  (staging, naming, license note, PE warning all exercised).
  Full-mode build unverified (blocked above).

## Owner gate (first real .exe)

1. Build release on Windows (MSVC) or cross (MSYS2 mingw binutils
   on PATH), stage with the script, LGPL `libmpv-2.dll` beside exe.
2. Launch: window opens, no SmartScreen surprise beyond unsigned.
3. Play a file: video via push_shared (hwdec-current readback),
   audio out, seek/tracks/subtitles, fullscreen.
4. Invite link: browser click opens running app (or starts it),
   handoff line joins; bare second launch raises the window.
5. `starsync://` registered in HKCU after first release run;
   screenshots land in `%USERPROFILE%\Pictures\Starsync`;
   settings/logs in `%APPDATA%\Starsync`.
6. Quit/relaunch: stale port file handled.
