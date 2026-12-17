# Windowed findings #1 (owner, 2026-12-16)

First owner windowed run of the Rune build. Screenshots in session
history (Updates fold spill; Library page). Fix slice queued
immediately after packaging (`feat/packaging-linux`) merges.

## 1. Settings fold ("More") not clipped

Expanding a fold (Updates screenshot) spills content outside the
card: rows/fields overlap the card's bottom edge instead of being
clipped to the card during/after expansion. Fix: clip fold region
to card bounds (`clip_rounded` on card/content), height-animate
per Dart fold motion, snap-verify collapsed/expanding/expanded.

## 2. Scrolling broken (Settings + Library)

- Settings page content taller than the window is unreachable
  (no vertical scroll).
- Library page same: rows below the fold unreachable.
- Expected (Flutter desktop): mouse wheel scrolls the page
  vertically; horizontal rows drag-scroll with mouse on their
  axis with physics/momentum; wheel over a row also scrolls page.

Fix: vertical scroll containers for tab bodies (Settings, Library)
with wheel support per pin scroll APIs; horizontal row drag with
physics (Rune ScrollSpec/drag semantics at pin — audit first,
`docs/api-index.md` in pin checkout). Per-surface axis/physics
behavior derived from Dart scroll widgets in source (see
addendum), not from paraphrase. Runtime tests simulating
wheel/drag events if harness allows; snap at small window height.

## 3. Library card text overflow + image loading

- Card titles/subtitles overflow their width and overlap
  neighbors (long English + CJK titles in screenshot). Need
  width-constrained single-line text with ellipsis/clip matching
  Flutter `TextOverflow` behavior (check pin text elision API).
- Images load slowly, pop in ugly, and load past the visible
  area (rows not virtualized): fetch queue unbounded, all rows'
  posters fetched regardless of visibility.
  Fix: virtualize rows (render/fetch visible range + overscan),
  priority fetch queue (visible first), decode scaled to card
  size (`ImageCache::load_scaled`), fade-in if pin supports cheaply.
  Bounded cache sizes (memory) — posters currently risk holding
  full-res decodes for every row.

## 4. Tests play sounds (diagnosed, fix ready)

Root cause: `State::audio_flag` defaults true; only `setup()`
clears it for headless snap flags. Runtime tests construct
`State::default()` directly, so notify/preview paths in tests
open the real audio device (`AudioClipPlayer::open` in
`src/state/sfx.rs` `play_sfx`/`preview_sfx`).
Fix: `#[cfg(test)]` hard-disable device open (record intent only)
+ default `audio_flag=false` set true only in windowed `setup()`.
Verify: full test run produces no device opens (code-inspection +
cfg gate), windowed previews still play.

## 5. Sound quality far from Flutter's

Current synth is a simplified sine blip (8a decision, flagged).
Owner: ugly/obnoxious vs Flutter. Fix: port Dart synth faithfully
(`sfx/synth.dart` oscillator/filter/envelope + `synth_sfx.dart`
per-kind note sequences per preset, `sound_bank.dart` sample
sets if synthesized-vs-sampled per kind) into `src/state/sfx.rs`,
conservative gains, A/B by ear is owner-windowed-gate.

## Owner note

"Could just be uncovered areas yet" — expect more findings in
under-exercised surfaces (player panel, queue panel interactions,
details panel scrolling, chat scroll). Fix slice includes a
scroll/overflow sweep of every tab body and panel.

## Addendum (owner windowed run #2, same day)

- **Real-server join failed**: health probe OK (`online · 2
  watching`) but WS join refused `connect failed: handshake
  interrupted`. Root cause: 100 ms read timeout set before the
  tungstenite handshake + `Interrupted` treated as terminal.
  Server RTT measured 119 ms; upgrade itself verified healthy
  (101) from this machine. Fixed on main (10 s handshake
  timeout, retry `Interrupted` to a 10 s deadline, then 100 ms
  poll timeout); build/test verification rides the fix slice.
- **Scroll axes are per-surface in Flutter** (owner report: the
  surfaces feel axis-dominant in opposite ways). Do not implement
  from this paraphrase: the fix slice derives axis/physics/wheel
  behavior per surface from the Dart scroll widgets and
  `ScrollBehavior`/physics in source, cited by file/line.
- Jellyfin connection itself verified working by owner.

## Addendum #3 (owner windowed run, post-packaging)

- **NowPlaying cover thumbnail not working**: Minimal chip shows
  a generic film-icon placeholder; Flutter shows the actual
  media art/frame (side-by-side screenshot). Implement Dart's
  art priority chain (Jellyfin poster / `/i/` media art / local
  thumb cache / yt-dlp thumbnail / frame grab) into the chip +
  idle card via the shared image pipeline. Folded into the 9b
  fix slice.
- **Cursor behavior differs**: cursor over video/window doesn't
  match Flutter (hide-on-auto-hide coupling, per-region shapes).
  Audit Dart cursor handling in source vs pin cursor APIs;
  implement differences in the fix slice.

## Addendum #4 (player parity audit, 2026-12-17)

Full report: `docs/notes/2026-12-17-player-parity-audit.md`.
Queued for the post-pin fix slice:

- **Gestures**: wheel volume must only block over floating
  elements (ours blocks over any overlay); seek drags seek live
  per move in Dart (ours preview+commit in full player; mini
  already matches); auto-hide: Dart holds chrome for its full
  hold set (pills/cards/previews), ours exempts paused and has
  no exit-hide; wake threshold 2pt vs Dart 0.5px.
- **Menus missing**: now-playing-title right-click, Jellyfin card
  + details ⋮, Files tile/show-card, queue-row, chat message,
  Schedule menus. Dropdowns cycle-on-press where Dart lists.
  Right-hold radial menu absent (ours: ⋯ on right-press).
- **Tooltips/hover**: zero in ours; pin `El::help` exists
  (party.rs comment claiming otherwise is wrong). Dart has
  ~41 tooltips + 80 tooltip params; hover via pin
  `hover_fill`/`hover_scale` (doc example uses Dart's 1.015).
- **Cursor shapes missing**: Grab (queue rows), zoomIn (person
  picture), precise (shot overlay).
- **Player panel**: track rows are expanded lists vs Dart
  dropdowns; shader/hwdec cycle-press; software-GL shader
  warning missing; troubleshooting has extra rows; design row
  inert; Mark-a-problem has no dialog; no entrance transition;
  our modal may close panel on outside-click (Dart's doesn't).
- **FPS feel, ranked hypotheses** (pin has no 30Hz cap):
  H1 debug-build frame cost missing alternate vsyncs (runebooru
  desktop runs are `--release`; ours `cargo run` is debug);
  H2 our 16ms poll floor vs runebooru `wake_after(ZERO)`
  continuous wakes; H3 poll-driven surfaces (seek bar, folds,
  space pill at sampler cadence) vs engine-driven transitions
  (chat open/close is smooth partly because it has NO transition
  — a pop, not an animation). Fix direction: ZERO-wake while
  playing/animating with timestamp-gated sampling like
  runebooru, and judge fps on the release binary.

## Addendum #4 (owner windowed run, post-9b)

- **Join autoplays while group is paused**: on join/open, video
  starts playing despite held/paused state. Suspect race: mpv
  autoplays on load, paused transport applies after (or first-state
  diff vs `None` skips transport). Fix: open paused always in sync
  contexts, apply transport after seek lands (Dart pipeline order);
  test with fake sink + real silent mpv (position must not advance
  while held).
- **Missing hover effects + tooltips**: Material hover state layers
  and tooltips (icon buttons everywhere) absent. Implement per
  Dart/Material defaults (hover bg transitions, tooltip texts +
  delays from Dart sources).
- **FPS feel persists** (slightly better after 9b pacing fix, not
  smooth): runebooru on older pin is perfectly smooth — could be
  pin regression or debug-build overhead. Next slice measures:
  debug vs release frame times (packaged release binary), scroll/
  transition cadence in Runtime probes, then fixes pacing if real.
- **Cursor leaving video doesn't instantly hide UI**: moving onto
  the top bar/other chrome should hide player controls immediately
  (Dart hover-region exit), ours only times out 3s after last move
  anywhere. Stamp hide clock only from moves inside the video
  area; leaving the area hides per Dart `frame.dart` rules.

## Addendum (owner windowed run #3, same evening)

After the handshake fix the owner joined the real server (3 members)
and hit:

- **Duplicate instance on relaunch**: relaunching while the first
  instance still ran spawned a second full window (no
  single-instance yet — packaging slice in flight adds lock+IPC).
  Both instances share the identity file/seq, so they take over
  each other's member slot; the loser's relay token dies →
  `Can't play this: loading failed (-13)` in one window while the
  other plays. Windows appear/disappear with focus stacking.
  → packaging slice (single-instance) is the fix; verify no
  second window after it lands.
- **Video very blurry**: portrait relayed video upscaled soft;
  terminal log showed an exported buffer of 480×248. Suspect
  render-target sizing stuck small (fit from stale/zero area or
  source-size learned late) vs genuinely low-res source.
  Fix slice: log render size vs display size at open/layout,
  ensure `set_target` tracks actual surface rect × scale.
- **Duplicate-instance takeover loop**: relaunching while the
  first instance runs spawns a rival window sharing the identity
  file; each dial takes over the member from the other, the loser
  shows `loading failed (-13)` (its relay token died with the
  takeover) and windows appear to reopen as focus flips. Packaging
  slice's single-instance lock+forwarding is the fix (in flight).
  Owner also saw self stuck at `Reconnecting (5 min)` on the
  person card after trying to disconnect — consistent with the
  takeover fight (replaced-handling code itself looks terminal-
  correct: err `replaced`/4013 → `ConnState::Replaced`, no retry;
  verify in fix slice with two-instance test once single-instance
  lands: second launch must forward+exit, never dial).
- **Suspected agent window launches**: during packaging
  verification the owner saw windows repeatedly open/close after
  killing the app. Standing rule reinforced: agents never launch
  windowed instances on the owner's desktop; verification is
  offscreen (`--snap`, Runtime tests, in-process fakes) only.
- **Centering** (tabs underline, volume slider): owner reports
  agents consistently miss centering first try; runebooru had the
  same class of fixes. Research agent dispatched to find the
  runebooru fix commits + assess pin APIs; report destined for
  upstream Rune issue draft. See fix slice for the app-side
  centering corrections themselves.
  Measured defects (report:
  `docs/notes/2026-12-16-centering-report.md`): tab underline is
  horizontally exact but the stack sits 17.75pt high in the 60pt
  strip (col centres cross-axis only, main-axis flex-start);
  volume track sits 11pt above capsule centre (wrapper stretches
  full height and top-pins the slider) and has **no thumb**
  (knobless grow-fill copied from runebooru; Flutter has an r5
  thumb). Both fixes queued in 9b.

## Addendum #2 (owner windowed run, post-9b)

- **Keys eaten by focused UI**: Space sometimes activates the
  clicked/focused control instead of playback; Tab/arrows
  similarly unreliable. Flutter hit the same class; playback keys
  must win over focused controls everywhere except text fields.
- **Missing video gestures**: double-click toggles fullscreen in
  Flutter; audit all Dart video-area gestures (click, double-click,
  wheel, right-click) against ours and implement any missing.
- **Seek hover stuck**: hover tip remains after cursor leaves the
  seek bar (and still shows the long relay URL text).
- **Perceived low FPS**: everything except chat open/close feels
  capped/steppy (fades, smooth scroll). Hypotheses to verify:
  redraw-on-demand + 250ms poll wake quantizing UI animation,
  vs debug-build overhead. Must be measured (frame times), not
  assumed. Goal is perfectly smooth like the rewrite brief.
- **Centering victim #3**: Minimal time label ("1:01 / 1:01")
  vertically off-centre vs the play button in the capsule.
- **Chat/mini-player layout**: chat panel (closed) still
  displaces the mini-player in Library; Flutter positions the
  mini-player freely when chat is closed and only avoids it
  when chat is actually open.
- **Jellyfin library not full-featured** (side-by-side vs Flutter
  screenshot): missing library filter chips (views), Show-all
  browse pages, full Continue merge, details-panel completeness
  (episode thumbs/genres/rating/season handling), and the
  Chat/**Activity** panel (structured activity feed with icons +
  timestamps beside chat).
- **Strip chat button is text, not icon**: Flutter strip uses an
  icon-only chat button; ours renders the word "Chat". Lucide
  subset exists (shell slice) — check glyph coverage and match
  Flutter strip buttons icon-for-icon.
- **Hover controls never disappear**: Minimal auto-hide (3s) not
  firing windowed (pointer-move stamps from poll/root handler
  suspect — possibly continuous synthetic moves or stale clock).
  Fix slice: reproduce logic in Runtime tests (move → advance
  clock → hidden) + windowed owner recheck.
- **Unbounded URL text overlay**: the full relay URL
  (`http://…/r/default/<token>/…/%E5…`) renders as bottom-edge
  text overflowing the window width. Find the element (seek
  hover/status) and bound/ellipsize it per Flutter.
- Owner note: "could just be uncovered areas yet" — more findings
  expected in under-exercised surfaces; fix slice includes a
  scroll/overflow sweep (see #1).

## Addendum #2 (owner run logs, same evening)

Real-use log lines decoded against code:

- `poll blocked 304 ms` — diagnostics upload runs synchronously
  in `poll` (`main.rs` `poll_diag_upload` with ureq POST,
  ≤2 s timeouts; 8b accepted deviation, now reversed): move to
  a diag worker thread.
- `on_press join-recents blocked 13 ms`, `on_press leave blocked
  61 ms` — synchronous IO on the main thread in those handlers
  (health/dial probe path on recents tap; bye + diag flush on
  leave). Audit every handler/poll path for IO; move off main
  thread (workers/`Latest`) per Rune's own warning text.
- `hwdec-current=nvdec` + `import_target=Some(renderD128)` —
  GPU-export path healthy on the real server media.
- **dmabuf buffer churn**: repeated `new dmabuf buffer` log lines
  with fresh fds (105/106/108/138…) at 480×248 — cache keyed by
  (fd,dev,ino) misses as mpv-engine allocates new pool buffers;
  `buffers.clear()` on every resize drops the cache wholesale.
  Investigate presented() cadence/pool size; silence per-buffer
  logging by default (env-gated).
- **Blurry video, likely render-size policy**: exported frames at
  source size (480×248) stretched by texture scaling. Our fit
  never upscales the source even in sharp-video mode, where Dart
  renders at screen size in mpv (better scaler + subs at display
  res). Fix: sharp mode renders at destination size; capped mode
  keeps source bound. Also verify `video_size` (on_layout) actually
  tracks the Minimal surface (default 880×480 fallback suspect).
- `.wrap()` ignored warning at `party.rs:687` — misuse on a flex
  container; remove or switch to intended flex behavior.
