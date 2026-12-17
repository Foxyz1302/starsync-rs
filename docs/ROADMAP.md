# Roadmap — slice queue (living document)

How to use: orchestrator works this queue top-down. On any subagent or
shell completion: review diff → run scoped tests → merge if green →
prune worktree → launch next slice. Stop only for owner decisions,
owner-only verification (windowed runs), repeated infra failure, or
queue exhaustion. Agents state this loop is already in effect; this
file is the durable copy so a fresh/crashed session resumes without
being re-told.

## Done

- Skeleton + workspace (`core/`, `vendor/mpv-engine`, pin in root
  `Cargo.toml` `[workspace.dependencies]`).
- `starsync-core`: proto-17 wire protocol, clock sync, presence,
  invite links, time parser, StateDiff, sync rules, user-seek gate,
  watch-session, whats-next, space gesture. (98→104 tests)
- Wire fixtures captured from the real Dart server (`fixtures/wire/`).
- Player: `shared/mpv-session` — GPU-exported DMA-BUF primary
  (`hwdec: nvdec` on this box), software fallback, silent mode
  (`ao=null` + `config=no` in tests/headless).
- Connection/coordinator: tungstenite transport, Connection state
  machine, identity store, /health gate, coordinator ↔ player-sink,
  auto-join via env/invite argv. Live join vs Dart server verified.
- Session UI + library-first shell: persistent party strip/tabs,
  Join popover with live recents, Library/Link/Files tabs, details
  panel, chat, Space gesture, seek/volume bars.
- Media: yt-dlp resolution (core port + subprocess), relay viewer
  (`/r` `/j` `/m`), relay source (file/link serving, ureq HTTPS),
  Jellyfin client+accounts+progress, local library (scan/thumbs/
  grouping/next-episode, local-only play).
- Queue/Up Next full + Minimal player (canvas timeline, NEXT chip,
  queue panel, Skip OP/ED, chapters/tracks APIs), live streams
  (LiveFollow/LiveWindow ports, Go live), settings six pages +
  profile/accounts/Quick Connect, 8b polish (screenshots, AFK,
  toasts/notifier, diagnostics upload, person popover, mini-player).
- Linux packaging: single-instance lock+socket forwarding, clipboard
  invite offers, desktop entry/hicolor icons, tarball script
  (`scripts/package-linux.sh`).
- Windowed-findings fixes (9b): fold clip, per-surface scrolling
  from Dart sources, card elision + image virtualization,
  test-audio gate, main-thread IO offload, centering fixes,
  sharp-video render sizing, dmabuf churn/logging hygiene,
  faithful synth port.
- Windows support: platform paths, mpv-session shared-texture
  export backend, loopback-TCP single-instance IPC, HKCU scheme
  registration, package script (stage-only verified; full .exe
  build/run is an owner gate). Windows target type-check clean.

## In flight

- **Handover state: `docs/notes/2026-12-17-handover.md`** — read it
  first in a fresh session. Summary: library-parity2 + friend PRs
  #8–#15 merged and pushed; perf slice (paint-only hover/drag/
  pointer-move) landed; owner release-FPS A/B + windowed gates
  pending; Android gated.

## Queue (in order)

Items 1–10 complete and merged. Item 11 (Android) remains gated —
see its text. Everything else below is historical record.

1. **Media sources — links:** yt-dlp subprocess resolution (port
   `link_probe`/`yt_dlp` behavior: stream URLs, EDL video+audio,
   headers/cookies), page-link swaps end-to-end.
2. **Media sources — relay viewer:** open `/r/` relayed media
   (single-file first; tracks/pieces after), `/j/` Jellyfin-relay and
   `/m/` hosted-file URLs as plain opens.
3. **Media sources — relay source:** this client serving its file/
   link/Jellyfin item through the server buffer (source channel,
   pull protocol, read-once local opener).
4. **Jellyfin client + library-first shell:** accounts (sign-in,
   token storage 0600), browse/search minimal, own-account direct
   play, watched-progress reporting, Jellyfin-link → ref conversion.
   Restructure shell to the Flutter reference
   (`docs/notes/2026-12-16-flutter-ui-reference.md`): Library as
   home, Join-a-friend popover (recents with live `/health` status,
   separate address/port fields), details panel. Interim connect
   screen retires. Delta list:
   `docs/notes/2026-12-16-ui-fidelity-audit.md` (D1–D17, D33–D38).
5. **Local library:** folder scan, thumbnails, episode grouping/next
   (port `local_library`/`release_name` basics), file swap via relay
   source from slice 3.
6. **Queue/Up Next full + Minimal player:** queue UI, countdown
   display, performer wiring (core rules done), Skip OP/ED (chapters
   + Jellyfin segments when present), auto-next toggle. Player
   chrome becomes the Minimal design from the Flutter reference
   (bottom timeline strip, glass pills, NEXT chip, announcement
   pills, idle poster/title overlay) — requires a chapter-list API
   in `mpv-session`. Standard design deferred unless owner says
   otherwise. Deltas D18–D32 in
   `docs/notes/2026-12-16-ui-fidelity-audit.md`; pin audit
   (`docs/notes/2026-12-16-rune-pin-audit.md`) found canvas custom
   paint ready — timeline stripes/dots are canvas work, not a
   blocker. Blur over `Pixels` unverified at pin.
7. **Live streams:** LiveFollow port (`live_follow.dart`), LIVE/behind
   UI, Go-live, rewind-within-common-window seeks.
8. **Settings + profile + polish:** settings pages, avatar/color
   profile, leaf-ui toasts extraction, screenshots (S / Shift+S),
   AFK/minimized presence automation, diagnostics copy/share,
   shortcut completeness vs GUIDE.
9. **Packaging (Linux):** desktop entry + icon, `starsync://` scheme
   handler, single-instance forwarding (std file lock + local
   socket), clipboard invite offers.
9b. **Windowed-findings fix slice:** fold clipping, settings/library
   scrolling (wheel + drag physics), card text elision, virtualized
   poster fetching/scaled decode, test-audio hard gate, faithful
   Dart synth port. From
   `docs/notes/2026-12-16-windowed-findings-1.md`. Runs immediately
   after packaging merges.
10. **Windows:** mpv-session shared-texture export backend, Windows
    paths/packaging (libmpv bundled). After Linux MVP parity.
    Done 2026-12-17 (`feat/windows-support`, notes
    `2026-12-17-windows-support.md`): paths resolver, push_shared
    export backend, loopback-TCP single-instance IPC, reg.exe
    scheme registration, package script. Compile-verified for
    windows-gnu; runtime is an owner gate (first real .exe).
11. **Android:** only after 1:1 desktop parity, and only once the
    upstream blank-render blocker (#8604) is resolved or pin falls
    back per AGENTS.md.

## Owner-only gates

- Windowed smoke test: real playback with sound, fullscreen,
  sustained movie-length session, subtitle/audio track switching.
- Perf measurement: CPU/GPU/RAM/VRAM at 1080p and 4K fullscreen;
  decide render-size cap policy (currently runebooru's 1080p cap).
- Non-NVIDIA GPU check: Intel/AMD exported-modifier behavior
  (SCANOUT preference is NVIDIA/Pascal evidence only; generalization
  path in `docs/notes/gpu-export-vendor-patches.md`).
- Windowed verification: corners double-rounding check — upstream
  PR #7948 (single-surface Wayland 4-corner CSD, 10pt + 1pt border)
  is already in the pin; check on GNOME-Wayland whether the
  app-side `window_corners` 12pt clip double-applies, then decide
  keep-vs-retire as its own commit.
- Decisions flagged during slices (e.g. embedded "your server"
  hosting post-MVP, updater story).

## Research follow-ups (adopt at consuming slice)

From `docs/notes/2026-12-16-rust-libs-net.md` and
`docs/notes/2026-12-16-rust-libs-media.md` (both 2026-12-16):
ureq for HTTP/Jellyfin, fastrand for IDs/jitter, `dirs` when settings
paths land, `tracing`+appender when logging lands, std
`File::try_lock` for single-instance, `url` crate if parsing
outgrows invite links, `which` for the yt-dlp binary, `notify` for
library watching, upstream `rune-notify` (same rev as the pin) for
desktop notifications, `fast_image_resize` for downscales.
Hand-roll: Jellyfin client, yt-dlp subprocess management.
Stay: vendored mpv-engine/rsmpv, Rune NativeSurface importer,
mpv `ao`, hand-rolled ISO parser. Chrono is deprecated — do not
adopt. GPL crates rejected.
