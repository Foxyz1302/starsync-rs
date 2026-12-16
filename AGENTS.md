# Starsync (Rune port) — project facts

Tentative name/directory: this is the Rune port of the owner's released
Flutter app Starsync; the owner may rename it. Don't treat the name as
settled branding.

## What this is

Rune port of Starsync: watch videos together in sync, each person on
their own machine. Desktop first (Linux/Windows, like the original);
Android comes later via the path below. Canonical checkout:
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
  `docs/25-VIDEO-ZERO-COPY.md` are the deep lore. Reuse by extracting
  shared crates when a second consumer proves the API — don't copy-paste
  wholesale, and don't modify the sibling.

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

## Stack and pin

- Rune is the only dependency besides future shared crates. The pin rev
  lives in `Cargo.toml`. Start pin: `f1e6c9abc` (current dev tip when
  this project was created; runebooru compiles/tests green on desktop
  at it).
- **Android is blocked at recent pins:** upstream blank-render
  regression, good at `43bdb657d`, bad at `d38c5dbf1` and `f1e6c9abc`
  (desktop unaffected). Tracked: https://github.com/anomalyco/rune/issues/8604
  Don't start Android until it's resolved or fall back to `43bdb657d`.
- Upstream first: issues/PRs get fast maintainer response. Before
  working around a Rune limitation, check upstream and prefer a bump;
  record workarounds with their removal condition. Bump the pin as its
  own commit, gated by tests.

## Commands

- Run (desktop): `cargo run`
- Test: `cargo test` (headless `Runtime` tests — no window needed)
- Headless proof (debug build): `cargo run -- --snap <png> --tree <json> --realtime`
- Upstream checkout for reference/examples: `~/sources/rune`
  (`examples/hello` is the minimal pattern this skeleton follows;
  `docs/api-index.md` indexes the API).

## Rune essentials (distilled from runebooru + upstream examples)

- Entry: `rune::run(AppSpec::new("Name", (w, h), State::default, view))`.
  `State` is a plain struct; `view(&State, &mut Cx<State>) -> El` builds
  the tree fresh each frame (`col`/`row`/`el`/`text`, `tok::theme(dark)`).
  Closures (`on_press(|s: &mut State| …)`) mutate state; returned `El`s
  are keyed (`.key("…")`) for stable identity across frames.
- Owned chrome (custom titlebar via `Titlebar::new(44.0).own_frame(true)`,
  transparent desktop corners) follows runebooru's `app.rs` if wanted.
- Testing: `Runtime::new(state, view, size, Env)` + `rt.find("key")` +
  pointer events + `rt.frame(dt)` — see the test in `src/main.rs`.
- Desktop video (when the player lands): follow runebooru — mpv via its
  `vendor/mpv-engine` (`render_sw` → `Pixels`); `DynamicTexture` is BGRA8
  and paintable only via `Window::paint_dynamic_texture` (`img()` cannot
  take it). Android later: AHB/`NativeSurface` path per runebooru docs,
  plus the blockers above.
- Performance decides, measured (desktop numbers are never phone
  evidence). Label claims verified/unverified with pin + date.
- Compiler cache: `kache` wraps rustc machine-globally (do not run
  `kache init`; `KACHE_DISABLED=1` bypasses). Check `df` before builds.

## Boundaries

- Don't modify the Flutter original, runebooru, or `~/sources/rune`.
- No accounts system — invite links only, per the domain contract.
- Experiments get labeled, timeboxed, and an explicit keep-or-revert
  decision; no placeholder UI presented as features.
- The skeleton toggle in `main.rs` proves the loop only — replace it
  with the real room/sync state as the first feature, don't grow it
  into a fake feature.

## Structure (as it grows)

- `src/main.rs` — entry + shell wiring (will split: `state/`, `view/`,
  `player/`, `sync/` as concerns appear — mirror runebooru's split:
  state owns the model, view builds trees, logic modules stay UI-free
  of `El` building).
- Shared-with-runebooru machinery (video sizing/session, HUD, toast)
  gets extracted to a crate only when both apps use it.
