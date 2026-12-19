# Starsync (Rune port) — project facts

Tentative name/directory: temporary display/binary name is
**Starsync RS** (`starsync-rs`, owner 2026-12-17) to avoid confusion
with the released Flutter app while both are installed side by
side. The final name will be something else entirely (owner's
call); data directories stay `starsync/` and the crate/package name
stays `starsync` for continuity. Don't treat any of these names as
settled branding.

## What this is

Rune port of Starsync: watch videos together in sync, each person on
their own machine. Platform order (owner, 2026-12-16): **Linux
first, then Windows; Android only once everything is ported 1:1.**
Canonical checkout:
`/home/foxyz/Projects/Apps/starsync`. Start a session here, not in a
scratch worktree.

## Read first (source of truth for behavior)

- Flutter original:
  `/mnt/torrents/G_drive_backup/.Projects/SoyDev/Flutter/sync_relay_project`
  (`README.md` for the feature contract; `apps/desktop/` is the app,
  `packages/core` + `packages/server` hold the shared protocol/relay).
  Read before designing anything — do not invent a sync protocol.
- Sibling Rune app `/home/foxyz/Projects/Apps/runebooru`: reference
  implementation for Rune desktop+Android wiring, video, gestures and
  perf tooling. Its `AGENTS.md` and `docs/21-MPV-ANDROID-EXPERIMENT.md`,
  `docs/25-VIDEO-ZERO-COPY.md` are the deep lore. Reuse runebooru's
  machinery by extracting it into this repo's `shared/` crates (owner
  decision, 2026-12-16 — supersedes "wait for a second consumer");
  don't copy-paste app code wholesale, and don't modify the sibling.
- Friend's parallel port (poland4000): zip at
  `~/Downloads/rustysync-source.zip` (extracted scratch copy:
  `/tmp/opencode/rustysync-friend/`). His focus is 1:1 parity —
  he has a Rust server + embedded hosting, schedule, danmaku,
  updater, and Standard player. Strategy (owner, 2026-12-17):
  **best of both per subsystem**, not either/or — prefer his PRs
  for his components, re-implement in our idioms where ours is
  stronger (perf, mpv-session, pacing). His gap review of our
  port: `docs/notes/2026-12-17-friend-gap-review.md`.

## Domain contract (from the Flutter README)

- One clock for everyone: play/pause/seek/skip move the whole group; a
  late joiner starts at the same moment.
- Everyone plays their own copy in mpv at full quality (own subtitles,
  audio track, volume). Nothing is re-encoded or streamed by the relay.
- Sources: local files, Jellyfin, links via yt-dlp, live streams.
- No accounts: an invite link carries address + password.
- Together-feelings: hold Space = BRB (everyone waits), shared Up next
  with countdown, chat/danmaku, Skip OP / Next episode.

Open design questions to answer from the Flutter code first: sync-clock
algorithm (position extrapolation + drift correction), late-join
catch-up, invite-link format, and whether protocol compatibility with
the released Flutter app is required.

## Scope — full 1:1 parity (owner, 2026-12-17)

**Full 1:1 parity with the Flutter app: all features, no deferred
extras.** Earlier MVP deferrals are lifted (danmaku, Standard
player design, signed updater, embedded "your server" hosting,
remote config, automatic diagnostics sharing, SFX packs, rich
people-card popups and anything else Flutter ships). The hosted
Dart server stays wire-compatible (proto 17), but parity includes
whatever server/hosting surfaces Flutter exposes to users.
Implementation keeps Rust strengths, optimized, memory-efficient
and performant (no per-frame commits for paint-only state; zero-copy
media paths where possible; bounded reads). We also have an
alternate Rust port (poland4000, below) that is more complete in
places: pull from it via PRs or cherry-picked best-of-both work,
always checked against Dart as final arbiter. Before starting a
slice or launching agents, check the friend's open PRs
(`gh pr list -R Foxyz1302/starsync-rs --state open`) and existing
worktrees so no one duplicates work he is already shipping; a PR
watcher automation also flags new/changed PRs here.

Schedule (AnimeFlow + AniList data sources) is in scope.

**Flutter is frozen (owner, 2026-12-17):** reach parity as the baseline,
then keep building on top of it with Rune/Rust strengths — deliberate
deviations/enhancements are welcome (first: runebooru-style floating
frosted top bar over the library instead of a solid header block).
The Flutter app is not the product anymore; don't stay blocked on its
layout when a better Rune-native approach is approved. Also don't port
Flutter bugs blindly: match intended behavior, flag the diverge when
the original was buggy.

Session handover notes (`docs/notes/*-handover*.md`) are read-only
consumption for fresh sessions — write or update one only when the
owner asks for a handover.

## UI fidelity (owner, 2026-12-16)

Parity rule (owner, 2026-12-16): **functionality 1:1 with the
Flutter app** — observable behavior, wire protocol, UX, and timing
semantics match; **implementation uses Rust strengths wherever
possible** instead of transliterating Dart structure (strong
types over dynamic maps, traits/ownership/channels over class
hierarchies and stream plumbing, zero-copy paths, perf). Internal
restructuring is welcome and noted in slice reports; any divergence
that changes observable behavior is a bug.

Layout must be **identical** to the Flutter app, animations
ideally identical too. The Flutter sources are the design spec
(widgets under `apps/desktop/lib/src/shell/`, `controls/`,
`screens/`), supplemented by the owner's screenshots in
`docs/notes/2026-12-16-flutter-ui-reference.md`. No improvised
layout, navigation chrome, or motion. Every UI slice briefs from
those sources, and its verification gate is a headless `--snap` of
each screen/state compared side-by-side with the Flutter reference
before merge. Deviations (Rune platform constraints, missing
backend) are flagged in the slice report with the reason — never
silently shipped. The current interim screens (connect form,
simple transport row) predate this rule's enforcement and are
replaced by the library-shell and Minimal-player slices.

Completeness rule (owner, 2026-12-17): a feature is done only when
its Dart counterpart surface is **fully present and its handlers
verified firing** (buttons open their dialogs, toggles toggle,
keys reach actions) — not when the underlying state logic exists.
Slice briefs must enumerate the Dart surface element-by-element
from source; anything deliberately not implemented is listed in
the report as an explicit deferral with reason, never discovered
later by the owner. "Implemented (tested)" must never be reported
as "complete" when handlers/rows/pages of that surface are absent.

## Stack and pin

- Workspace: the Rune app (root package) + `core/` (`starsync-core`:
  protocol/clock/presence/sync rules, serde only, no UI or socket
  types) + `shared/` crates + `vendor/mpv-engine` (runebooru's patched
  copy). The pin rev
  lives in `Cargo.toml`. Start pin: `f1e6c9abc` (current dev tip when
  this project was created; runebooru compiles/tests green on desktop
  at it).
- **Android is blocked at recent pins:** upstream blank-render
  regression, good at `43bdb657d`, bad at `d38c5dbf1` and `f1e6c9abc`
  (desktop unaffected). Tracked: https://github.com/anomalyco/rune/issues/8604
  Don't start Android until it's resolved or fall back to `43bdb657d`
  — and per the platform order above, not until desktop parity (1:1)
  is ported anyway.
- Upstream first: issues/PRs get fast maintainer response. Before
  working around a Rune limitation, check upstream and prefer a bump;
  record workarounds with their removal condition. Bump the pin as its
  own commit, gated by tests.
- **Clean over clever (owner, 2026-12-17):** always pick the best,
  cleanest implementation, even when that means rewriting existing app
  code. Do not hack around Rune limitations: report them upstream with
  a minimal reproduction (owner/runebooru examples:
  anomalyco/rune#8932 centering, #9275 Wayland HDR10, #8604 Android
  blank render) and only keep an app-side workaround when truly
  blocked, marked with its removal condition.
- Wayland HDR10 PQ is in the upstream Rune pin (#10171, `wayland-hdr10`
  feature): `shared/mpv-session` negotiates linear AB30
  (`DRM_FORMAT_ABGR2101010`) DMA-BUF export/import, sets mpv
  BT.2020/PQ targets, marks frames `Transfer::Pq`/`ColorGamut::Bt2020`
  and retires incompatible pool buffers; HLG stays tone-mapped SDR and
  `STARSYNC_HDR=0` forces SDR. The inverse-tone-mapping setting appends
  a temp `glsl-shaders` entry that `glsl_shaders()` strips from the
  readback (Anime4K list verification depends on that). Do not re-add a
  Rune fork.

## Commands

- Build/test via the guard script (encodes the OOM rules: `-j2`,
  shared on-disk target dir, RAM floor check): `scripts/cargo.sh test`,
  `scripts/cargo.sh test -p starsync-core`. Direct `cargo` must keep
  the same env: `CARGO_BUILD_JOBS=2 CARGO_TARGET_DIR=/home/foxyz/Projects/Apps/starsync/target`
  (repo `target/`, gitignored, shared across worktrees).
  **Never point `CARGO_TARGET_DIR` at `/tmp`** — it is a 16G tmpfs
  (RAM-backed, non-evictable); living there caused OOMs (moved to
  disk 2026-12-16).
  Check `free -h` before builds; sequential builds only (this machine:
  31G RAM, no swap, heavy desktop baseline — parallel builds OOMed
  twice, killing the opencode daemon).
- Session start / crash recovery: `git worktree list`,
  `git log --all --oneline -15`, `git status` per worktree,
  `free -h`. State lives in git, not agent memory.
- Orchestrator loop: on subagent/shell completion — review diff, run
  scoped tests, merge if green, prune worktree, launch next slice
  from `docs/ROADMAP.md`. Stop only for owner decisions/verification,
  repeated infra failure, or queue exhaustion. Commit early/often
  (OOM safety); agents commit on their slice branch, never push.
  (Model selection is the owner's call per task — don't assume.)
- Run (desktop): `cargo run`
- Image Lab (debug picture comparison screen, windowed or
  `--scene image-lab` with `--snap`): `cargo run --release -- --scene
  image-lab`; installed builds use the binary directly (with the main
  app running, add `STARSYNC_NO_SINGLE_INSTANCE=1
  STARSYNC_NO_OWN_SERVER=1`).
- Windows type-check (Linux host): `scripts/cargo.sh check --target
  x86_64-pc-windows-gnu -p starsync -p mpv-session -p starsync-core`
  — needs mingw-w64 binutils on PATH for full builds (`dlltool`),
  and `aws-lc-sys` (ureq→rustls) needs a mingw gcc even to check.
  Package: `scripts/package-windows.sh` (MSVC default on Windows
  hosts per pin README; `--stage-only` assembles from a prebuilt
  exe + LGPL `libmpv-2.dll` via `MPV_DLL_PATH`).
- Test: `cargo test` (headless `Runtime` tests — no window needed)
- Server tests: `scripts/cargo.sh test -p starsync-server` (library unit
  tests, binary parse/config tests, all integration suites incl. the
  real-binary `cli_smoke` and loopback WebSocket `e2e_sync`).
- Headless proof (debug build): `cargo run -- --snap <png> --tree <json> --realtime`
- Upstream checkout for reference/examples: `~/sources/rune`
  (`examples/hello` is the minimal pattern this skeleton follows;
  `docs/api-index.md` indexes the API). **That checkout goes stale**
  (it sat 10 days / hundreds of commits behind the pin on
  2026-12-16 and caused a wrong dmabuf claim). Source of truth for
  "how to Rune" at our pin is the **pin checkout itself**:
  `~/.cargo/git/checkouts/rune-c9b805e9ed8a3730/c8e713a/` (match the
  `rev` in `[workspace.dependencies]`), its `docs/` + `examples/`,
  then runebooru's dated, pin-labeled findings. Before trusting any
  API claim, verify `git -C ~/sources/rune rev-parse HEAD` against
  the pin or grep the pin checkout directly.

## Rune essentials (distilled from runebooru + upstream examples)

Source-of-truth order (owner, 2026-12-16): **official Rune repo at
the pin (docs + examples + crate sources) first**, then runebooru
findings (dated/pin-labeled; treat as stale after pin bumps until
re-verified). When a slice depends on a Rune capability that is
unclear, send an audit agent to the pin checkout before designing
around workarounds.

- Entry: `rune::run(AppSpec::new("Name", (w, h), State::default, view))`.
  `State` is a plain struct; `view(&State, &mut Cx<State>) -> El` builds
  the tree fresh each frame (`col`/`row`/`el`/`text`, `tok::theme(dark)`).
  Closures (`on_press(|s: &mut State| …)`) mutate state; returned `El`s
  are keyed (`.key("…")`) for stable identity across frames.
- Owned chrome follows runebooru: `Titlebar::new(60.0).own_frame(true)`
  (60 = Flutter strip height) plus the `window_corners` pattern
  (runebooru `view/mod.rs`: radius 12; maximized/fullscreen/tiled
  edges square the affected corners via `cx.is_maximized()` /
  `cx.tiled_edges()`, applied with `.corners().clip_corners()`;
  pin tests use `rt.set_maximized(...)` radius assertions).
  Upstream PR #7948 (single-surface Wayland 4-corner CSD rounding
  10pt + 1pt floating border, superseding closed #2360) **is already
  in this pin** (commit `75cc05ae8`; pin audit 2026-12-16). Keep the
  app-side pattern for now (proven in runebooru on this machine at
  this pin); open question is double-rounding on GNOME-Wayland —
  owner windowed verification decides keep-vs-retire as its own
  commit.
- Testing: `Runtime::new(state, view, size, Env)` + `rt.find("key")` +
  pointer events + `rt.frame(dt)` — see the test in `src/main.rs`.
- Desktop video: mpv via `vendor/mpv-engine` — GPU-exported
  DMA-BUF → Rune `NativeSurface` (primary, `shared/mpv-session`),
  software frames → `Pixels` (fallback). There is **no
  `DynamicTexture` at this pin** (pin audit 2026-12-16; that API is
  GPUI-era docs): paint via `El::native_surface(..)` /
  `El::pixels_fit(..)` / images via `ImageCache`. Android later:
  AHB/`NativeSurface` path per runebooru docs, plus blockers above.
- Performance decides, measured (desktop numbers are never phone
  evidence). Label claims verified/unverified with pin + date.
- Compiler cache: `kache` wraps rustc machine-globally (do not run
  `kache init`; `KACHE_DISABLED=1` bypasses). Check `df` before builds.
- **Keep the Rust target free of dead units (rule).** The shared
  target is `/home/foxyz/Projects/Apps/starsync/target`; kache's store
  and daemon prune are configured in `~/.config/kache/config.toml`
  (8 GiB store, 3-day unused-unit retention, 2 superseded executables,
  recover below 25 GiB free). Never blanket-delete `target/`,
  `~/.cache/kache` or the kache index, and never prune while a cargo
  process is running. Safe reclaim: remove stale
  `target/debug/build/<crate>/<hash>` units and
  `debug/incremental.kache-auto` graphs unused for >2h (after a fresh
  current-graph build; kache's access-time policy), or
  `kache clean --units` when a target-liveness receipt exists (receipt
  capture needs `kache cargo`, and fails on workspace files over
  16 MiB such as `dist/` tarballs). Keep only the current pin and
  documented fallback revisions in `~/.cargo/git/checkouts/rune-*`.
  Do this after heavy multi-agent batches, not during them.
- **Never run cargo in two worktrees at once** (even targeted tests):
  Cargo 1.100's `target/debug/build/<pkg>/<hash>/out` artifact paths
  collide across worktrees and kache can serve the other tree's
  artifact. Symptom: main fails with missing symbols/modules from a
  branch (e.g. `starsync_core::captions` missing while an older
  worktree built core), or runs a foreign test binary. Before any
  verification run check `ps -eo pid,args | grep cargo test`; wait for
  agents' builds to finish or serialize. Recovery after a collision:
  `touch` the implicated crate roots (`core/src/lib.rs`, `src/main.rs`)
  and rebuild (or `KACHE_DISABLED=1`).

## Gotchas

- Rune layout (pin-verified by snap): `el()` lays children out in a
  **row** — card roots that stack poster-over-text need `col()`.
  `text_input` in a row context collapses without `.w_full()`
  (col children stretch for free), and long `text` needs `.wrap()`
  or it overflows its container at intrinsic width. Headless
  `--scene` seeds apply at init; `setup()` then reloads persisted
  settings/accounts over them (library fake fields survive,
  settings/recents do not).
- Rune `ImageCache::load_scaled(bytes, size_pt, scale)` fits a
  **square** (caps the longest side), unlike Flutter's
  `cacheWidth: step` (caps width); `load_resized(bytes, [w, h], scale,
  SurfaceFit)` targets the exact physical display box. Library/link/
  schedule images go through `state::library::load_image_scaled` with
  the display `ImageBox` (`load_resized(..., Fill)`) so textures decode
  to exact physical box dimensions (bounded by the source, never
  upscaled) and `pixels_fit(Fill)` draws 1:1; URL width steps still
  follow Flutter's `cacheWidth: step` (`maxWidth`). Room artwork:
  `state/art/series.rs::picture` encodes up an adaptive ladder within
  `MAX_POSTER_BYTES`/`MAX_BANNER_BYTES` (poster 960→320 edge, banner
  2560→640 edge, quality 85→60); `state/art.rs::insert_art` decodes the
  live backdrop at the `video_size` window box (capped 2560 longest
  side) and other art at the 160×240 cover box. The `--scene image-lab`
  screen compares the old/new/full-res/Linear/Nearest decode paths
  side-by-side with decoded dimensions.
- Images (posters, covers, backdrops, avatars, thumbs, queue art, image lab) use
  `leaf_ui::fade_in_image`/`fade_in_layer` with `image_fade_key`: the 180 ms one-shot
  opacity sequence replays on mounts/remounts even in unprompted poll and virtual
  commits, and keys include the decoded image id so a new decode crossfades. Video
  frames and the screenshot overlay's captured frame stay instant. `State::note_image_shown`
  + `poll_image_readiness` mark image-landing poll commits animated; `poll_image_lab`
  does the same when lab decodes become ready. Overlay/menu/card transitions use
  `view::PopTransition` (`pop_in`, `pop_in_anchored`, `scrim_fade`); poll-driven
  layers (updater band/dialogs, poll-shown toasts, clipboard offer) call `tx.animated()`.
- Avatar uploads: 4 MiB base64 cap (deliberate extension over Dart's 256 KiB,
  defined in BOTH `core/src/constants.rs` and `server-core/src/constants.rs`;
  keep them equal). `MAX_AVATAR_FETCH_BYTES` follows the same cap. The crop
  picker outputs 256 px static PNG and 256 px animated GIF/WebP
  (`state/avatar_image.rs`), adaptively shrinking only when the wire cap needs
  it; static direct encode stays 128 px like Dart. The crop editor previews
  animations through `picker_anim_preview` (`ImageCache::load_scaled_with_limits`
  + `with_stream_animations_over`), not the static first-frame RGBA. APNG
  upload still stores a still PNG. Animated playback can later be paused
  globally with `Tx::set_animated_images_paused` or per view with
  `rune::AnimationControl`; Dart servers still reject avatars over 256 KiB.
- Rune desktop shortcuts arrive as `Key::Command(c)` with `mods.cmd` and
  `mods.ctrl` set (Linux/Windows), and a modified `Key::Text` can still
  reach preview; match both forms through `shortcut_char`/`global_shortcut`
  in `main.rs` for Ctrl+V / R / F / 0–6 / comma / Shift+B and the picture
  picker, never only `Key::Text`. Keep text-field paste native by checking
  focus before app paste handling.
- Declarative drag-to-scroll: horizontal rows/chips/board opt in on
  the scroll viewport with
  `El::scroll_drag_pointer_kinds([PointerKind::Touch, PointerKind::Mouse, PointerKind::Pen])`
  (Flutter `HScroll` dragDevices: all pointer kinds) plus
  `overscroll_behavior_x(OverscrollBehavior::None)` to clamp at the
  bounds. Plain clicks still press, movement past click slop pans 1:1,
  releases coast via Rune's native momentum (deceleration, click-to-catch,
  wheel takeover, axis lock). Keep `on_drag` for sliders/timeline/mini/
  seek/color/crop and the full-player right-button radial hold only;
  unconstrained or same-axis child `on_drag` handlers win over
  declarative scroll drag, and never hand-roll drag/velocity/`Tx::fling`
  glue on a scroll surface. Queue reorder uses Rune's in-app payload
  drag (`drag_payload` / `on_payload_hover` / `on_payload_drop_as` with
  `scroll_drag_auto_scroll`), resolving queue ids against the current
  broadcast on drop; don't replace it with custom pointer-drag glue.
  Home-row mounted card ranges live in `state/row_mount.rs`; scroll
  offsets ride `on_scroll_offset` into a shared cell that does not mark
  State changed, so virtualized rows put an `on_layout_tx` observer on
  the first mounted card that skips `live_only` only when
  `visible_card_range` changed. Leaving a tab/source calls
  `State::stop_library_scrolls` (`Tx::stop_scroll` for tracked keys)
  so a coasting scroll state does not survive the unmount/remount.
- Full-player radial hold lives in `view/session/radial.rs`: secondary
  `on_drag` on `video-area` (150 ms hold or flick; plain right-click
  stays silent; centre, left quarter, Esc and cancelled drags do not
  pick), with its layer above player menus and below the screenshot
  overlay. It clears on media/mode change and holds the transport up
  only while shown.
- Windows export handles: mpv-engine owns the pool buffers' shared
  NT handles and Rune closes what it owns — never hand Rune the
  borrowed handle (double-close). Duplicate once per pool buffer
  (`BorrowedHandle::try_clone_to_owned`), cache a prototype
  `SharedTexture`, clone + `on_release(frame.presented())` per
  frame into `push_shared`. See `export_windows.rs`.
- Live stream time (mpv 0.42, verified on a local HLS stream
  2026-12-17): positions are stream time = `time-pos +
  demuxer-start-time`; the report `edge` is `duration +
  demuxer-start-time` (mpv `duration` tracks the highest demuxed
  timestamp), NOT `demuxer-cache-time + start` — `demuxer-cache-time`
  is player time and ends at the read-ahead while behind. Cache
  seekable-ranges are player time too. `demuxer-lavf-o=
  live_start_index=-6` is pinned on every player (other formats
  ignore it); live opens must not get `cache-pause`.

## Boundaries

- Don't modify the Flutter original, runebooru, or `~/sources/rune`.
- No accounts system — invite links only, per the domain contract.
- Experiments get labeled, timeboxed, and an explicit keep-or-revert
  decision; no placeholder UI presented as features.
- The skeleton toggle in `main.rs` proves the loop only — replace it
  with the real room/sync state as the first feature, don't grow it
  into a fake feature.

## Structure

Workspace (pin rev lives in the root `Cargo.toml`):

- `src/main.rs` — entry + `AppSpec` wiring only. App code splits as
  concerns appear, mirroring runebooru: `state/` owns the model,
  `view/` builds `El` trees, `sync/` owns connection + session
  coordination, `media/` owns the media pipeline (plan/resolve/open).
  Logic modules stay UI-free of `El` building; `view/` builds no
  logic. Thin app-side bindings only — anything a second media app
  could use does not live here.
- `core/` — `starsync-core`: wire protocol, clock sync, presence,
  invite links, pure sync rules. No Rune, UI, socket, or player
  types; deterministic tests with injected clocks.
- `server/` — standalone Starsync server (`starsync-server` binary +
  library), adapted from the friend's MIT-licensed rustysync port.
  Behavior spec: Flutter `docs/GUIDE.md` (dedicated server),
  `docs/PROTOCOL.md`, `packages/server`. It depends on `server-core/`,
  never on the client `core/`.
- `server-core/` — package `starsync-server-core`, the friend's core
  vendored privately because its API differs from our client core
  (`protocol`, `sync_engine`, `relay`, `config`, `logging`, `range`,
  `link_probe`, `queue`, `jellyfin`, `yt_dlp`, `updater`, …). Server
  code keeps its upstream `starsync_core::` imports via the renamed
  Cargo dependency key. Attribution headers + `NOTICE.md` in both
  server crates; `server/tests/wire_fixtures.rs` gates protocol 17
  against `fixtures/wire`.
- `shared/` — reusable crates, derived from runebooru's
  implementations (keep runebooru's crate names where they exist so a
  future common home is a path change, not a rewrite; don't modify
  the sibling repo):
  - `shared/mpv-session` — the libmpv session facade both apps'
    players need: engine config, render backends (GPU-export
    primary, software fallback), frame mailbox/sizing, transport
    queries (position/duration/buffered/hwdec). No app types
    (no `Shell`, no sync state).
  - `shared/leaf-ui`, `shared/leaf-pasteboard` — toasts/pill and
    clipboard copies, extracted from runebooru's `rune/` workspace
    crates when the app first needs them (don't vendor ahead of use).
- `vendor/mpv-engine` — runebooru's patched copy (see its
  `PATCHES.md`); patch addenda are documented there.
