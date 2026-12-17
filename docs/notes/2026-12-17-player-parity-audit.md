# Starsync Rune port — player parity audit (read-only, static)

Date: 2026-12-17. No builds, no launches, no code changes. Every claim cites
file:line on both sides. Status vocabulary: **OK** (same observable behavior),
**different**, **missing**, **unverifiable** (static reading cannot decide).

Abbreviations:
- `DART/` = `/mnt/torrents/G_drive_backup/.Projects/SoyDev/Flutter/sync_relay_project/apps/desktop/lib/src/`
- `DARTCORE/` = `/mnt/torrents/G_drive_backup/.Projects/SoyDev/Flutter/sync_relay_project/packages/core/lib/`
- `RUST/` = `/home/foxyz/Projects/Apps/starsync/`
- `PIN/` = `~/.cargo/git/checkouts/rune-c9b805e9ed8a3730/f1e6c9a/` (rev `f1e6c9abc…`, `RUST/Cargo.toml:12`)
- `RB/` = `/home/foxyz/Projects/Apps/runebooru/`

GUIDE citations are to `.../sync_relay_project/docs/GUIDE.md` ("The player"
lines 532–575, "Keyboard shortcuts" 637–680).

---

## 0. Executive summary

1. **No radial menu in ours.** Dart's right-button-hold radial (BRB / skip /
   Out) is entirely absent; a right press in ours opens the ⋯ menu instead
   (`RUST/src/view/session.rs:3405-3411`) — behavior Dart explicitly does
   not have (a plain right-click shows nothing).
2. **Standard skin does not exist in ours** (Minimal only, and forced as
   default where Dart defaults to Standard). Every Standard-only surface
   below is "missing" by that one decision.
3. **Seek-bar drag semantics differ**: Dart seeks live (local player +
   debounced group) on every drag move; ours previews and commits on
   release (Minimal and live bands). The mini player matches Dart (live).
4. **Tooltips: none in ours**, although the pin has a full tooltip API
   (`El::help`, PIN `crates/rune/src/el/help.rs:289`). One of our own
   comments even asserts the opposite (`RUST/src/view/party.rs:943`).
5. **Hover: essentially none in ours** (cursor shapes only), vs Dart hover
   fills everywhere. Person cards are click-only vs Dart's 450 ms hover card.
6. **FPS-feel (§6): the pin does not cap presented frames at 30 Hz.** The
   quantizers are (a) our 16 ms `wake_after` poll cadence with the pin's
   60 Hz timer floor where runebooru uses `wake_after(ZERO)`, and (b) above
   all the debug-vs-release confound: runebooru's documented desktop run is
   `--release`, ours is debug `cargo run`, and our playing poll commits the
   full view on nearly every wake. Engine-driven surfaces (transitions,
   scroll glides, one-shot handler commits such as chat insert) bypass both
   quantizers, which is exactly the reported smooth-vs-capped split.

---

## 1. Gesture inventory (from Dart code)

### 1.1 Single-click on the picture: none in Dart app code — confirmed

- The only picture-level pointer handler is `DoubleClickListener`, a raw
  `Listener(onPointerDown:)` that records downs and never acts on a single
  click (`DART/controls/frame.dart:206-207,228-248,251-252`).
- The `Video` widget's controls builder is only the session controls
  (`DART/shell/session_player.dart:506,547-552`); `SessionControls` builds
  `ControlsFrame` around the skin (`DART/controls/session_controls.dart:60-85`).
  No `onTap` exists on the video in app code (grep of `controls/**` +
  `shell/session_player.dart` finds taps only on buttons/bars/pills:
  `controls/minimal/style.dart:111`, `controls/volume.dart:203`,
  `shell/player_status.dart:128`, `screens/session/player_controls.dart:53`).
- **Ours: OK.** Primary press only feeds the double-click detector
  (`RUST/src/view/session.rs:3413`; `RUST/src/state/mod.rs:4645-4667`).
  Single clicks do nothing.
- *Unverifiable:* media_kit's internal `Video` widget may have its own
  gestures; it is overridden by the custom controls builder in app code,
  and neither side's app code adds any.

### 1.2 Double-click → fullscreen (zones and exclusions)

| Aspect | Dart | Ours | Status |
|---|---|---|---|
| Detector | `DoubleClickListener._down`: primary button only (`controls/frame.dart:229`), <400 ms and <24 px apart (`:238-244`), second down fires and resets (`:242-243`) | `video_primary_press`: same 0.4 s / 24.0 thresholds (`RUST/src/state/mod.rs:4660-4663`) | OK |
| Exclusion bands | `skipTop`/`skipBottom` only while controls visible (`frame.dart:194-195,232-235`, resets latch); values from skin+size: `controlsTopHeight`/`controlsBottomHeight(skin,size)` (`session_controls.dart:67-68`) | Hard-coded 72/90 when visible, 0 when hidden (`state/mod.rs:4649-4656`) | **different** at ControlsSize=Large (Dart bottom grows to ~112 px at 1.25×: `session_controls.dart:20-23`; ours stays 90) |
| Action | `onToggleFullscreen` (`session_player.dart:658`) | `toggle_fullscreen()` (`state/mod.rs:4662`) | OK |
| Mini player | `DoubleClickListener(skipTop:40, skipBottom:60)` → expand (`shell/app_shell.dart:1114-1117`) | drag `clicks>=2` on Up expands, no exclusion zones (`RUST/src/view/mini_player.rs:180-185`) | different mechanism, same outcome most of the time |

### 1.3 Wheel: volume (never seek)

- Dart: `VolumeWheel` wraps video **and** controls, enabled only in full
  mode (`shell/session_player.dart:508-518`). `WheelSteps`: vertical only
  (`controls/volume.dart:31-32`), a ≥50 px notch is one ±5 % step, smaller
  deltas accumulate same-sign (`:35-47`), registered with the pointer-signal
  resolver so a scrollable under the mouse claims it first (`:51-57`).
  The bar's own volume control claims its wheel the same way (`:318-319`,
  comment `:279-280`). Seek bars have **no** wheel handler — wheel over a
  seek bar reaches `VolumeWheel` and steps volume. Floating elements above
  the video (player panel, pills, quick-chat box) block it because they sit
  above `VolumeWheel` in the stack (`session_player.dart:510-513`), but
  wheel over the video *while the panel is open* still steps.
- Ours: `.on_wheel` on the video-area stack (`RUST/src/view/session.rs:3417`)
  → `video_wheel` with the same 50 pt notch/accumulation and vertical-only
  rule (`RUST/src/state/mod.rs:4675-4709`). **Different gating:** ours
  refuses the step whenever *any* overlay is open, the quick chat is open,
  or a shot is up (`state/mod.rs:4676-4682`) — wheel over the bare video
  with the player panel open steps in Dart, not in ours.
- *Unverifiable:* whether Rune bubbles wheel events from the timeline/
  volume-bar children up to the stack's `on_wheel` (the volume bar itself
  has no wheel handler, `RUST/src/view/session.rs:296-324`). If it does
  not bubble, wheel over the seek bar/volume does nothing in ours where
  Dart steps volume.

### 1.4 Right-click / hold: radial vs ⋯ menu

- Dart: right button **held** on the video opens the radial
  (`shell/player_radial.dart:135-144`); it shows after 150 ms in the centre
  (`:50,140-143`) or immediately when the pointer leaves the dead radius
  (`:146-152`); release picks the hot slot, centre/blank picks nothing
  (`:154-189`); Esc closes (`shell/session_player.dart:461-462`); while
  shown it holds the controls up (`player_radial.dart:68-69`). A plain
  right-click (<150 ms, centre) shows **nothing** (`:14-21`). Slots
  (`:95-127`): ↑ BRB / "I'm back" (disabled "you're out" when out),
  → Skip OP / Next episode / Skip 1:30 by context, ↓ Out / Join,
  ← always blank darker quarter. Listener is on the video only, full mode
  only (`:195-212`; wired `session_player.dart:517`).
- Ours: **missing.** No radial code exists (grep `radial` in `RUST/src`
  is empty). A secondary press on the video opens the ⋯ more-menu
  immediately (`RUST/src/view/session.rs:3401-3411`, comment there claims
  Dart equivalence — it is not). BRB/Out/Join/skip-ahead remain reachable
  via Space/pills/keys, but the radial gesture itself is absent.

### 1.5 Seek-bar drag semantics (live seek vs preview-commit)

- Dart Standard (`controls/standard/seek_bar.dart:11-15,104-116`): down
  starts drag + hold; **every move calls `onSeek`** (`:77-81,108-111`);
  release seeks once more (`:112-115`). Dart Minimal
  (`controls/minimal/timeline.dart:93-96,360-397`): `_send` on down, every
  move (deduped, `:159-163,381-389`) and on release (`:390-396`); chapter-dot
  press jumps at once (`:368-375`); press on right-hand time toggles
  elapsed/remaining instead of seeking (`:363-366,245-255`). `onSeek` is
  `model.seek` → `playback.userSeek` (`controls/model/controls_model.dart:156`;
  `playback/playback_controller.dart:662`), i.e. the **local player seeks
  immediately** and the group seek is debounced 300 ms
  (`DARTCORE/src/constants.dart:53`; gate in `DART/sync/user_seek.dart:20-46`).
  A released seek is held as `_pending` until the position catches up
  (`timeline.dart:151-154,171-191`).
- Ours (Minimal band): `Phase::Down|Move` only set `scrub_pos`
  (preview); the seek fires on `Phase::Up` (`RUST/src/view/session.rs:1400-1422`).
  Same for live (`live_scrub`, `:1342-1367`). Chapter-dot jump on Down
  (`:1374-1388`) and right-time toggle (`:1389-1398`) match Dart. The group
  debounce gate exists in ours too (`RUST/src/sync/coordinator.rs:1581-1583`),
  but the **local** player does not follow the drag — the picture stays
  still while scrubbing where Dart's jumps along. **Different.**
- Ours (mini): every drag move seeks (`RUST/src/view/mini_player.rs:148-153`),
  matching Dart's mini bar (`shell/session_player.dart:1189-1196`). **OK.**
- Ours (Standard): no Standard skin at all (§2, §5). **Missing.**

### 1.6 Hover tips on seek bars (content rules)

- Dart Standard: hover X tracked on enter/hover, cleared on exit
  (`controls/standard/seek_bar.dart:97-101`); tip shows chapter title (only
  if non-empty) + time (`:192-203,214-245`); time is the custom `hoverText`
  (live: how-far-behind, `standard/standard_controls.dart:112`) else
  `formatClock`. Tip is centred and clamped 60 px from the edges (`:195`).
- Dart Minimal: hover clears on exit unless dragging
  (`controls/minimal/timeline.dart:353-357`); a chapter dot within
  radius×2.5 (8.75 px) snaps hover/tip to the chapter start and enlarges
  (`:201-218,278-285,564-585`); tip = chapter title row (only if non-empty)
  + time, live shows behind-live text (`:324-345,405-445`).
- Ours (Minimal): `timeline_hover` set on pointer-move, cleared on
  `on_hover_change(false)` unless scrubbing (`RUST/src/view/session.rs:1322-1336`);
  dot reach 8.75 px (`:1151-1164`); tip rows chapter+time, live behind-text
  (`:1511-1571`). **Mostly OK.** Differences: our tip suppresses during
  scrub (`:1512`) where Dart keeps updating it from `_hover` while dragging
  (`timeline.dart:384-388`); our tip width is estimated by char count
  (`session.rs:1534`) rather than measured.
- Ours (Standard): **missing** with the skin.

### 1.7 Auto-hide timing and cursor coupling (`frame.dart` hover logic)

- Dart: hide 3 s after last wake (`controls/frame.dart:46,165-168`); wake
  only on *real* movement (>0.5 px between hovers, `:141-147`) or
  enter/hover (`:180-181`); mouse **exit hides immediately** and cancels the
  timer (`:182-186`); holds (seek drag, menus, radial, floating
  pills/cards/popover) block hiding (`:34,150-174`;
  `controls/controls_probe.dart:5-9`); quick-chat suppresses drawing but
  not the shown-state/cursor (`frame.dart:36-39,79-82,179`); cursor is
  `basic` iff `_visible`, else `none` (`:179`) — coupled to the hide timer,
  not to suppression. There is **no paused exemption** in the frame
  (only holds stop `_hide`, `:170-174`; GUIDE:562 states the 3 s rule
  unconditionally).
- Ours: visible = paused ‖ scrubbing ‖ menu/panel/queue open ‖ pointer
  aged <3 s (`RUST/src/state/mod.rs:4980-4997`); wake only on >2 pt moves
  (`:4718-4730`, fed by root `on_pointer_move_local`,
  `RUST/src/view/mod.rs:235-237`); deadline wake armed so the hide lands
  with no frames (`RUST/src/main.rs:409-415`); cursor `Default`/`Hidden`
  on the stack by the same flag (`RUST/src/view/session.rs:3389-3396`).
  **Different:** (a) paused keeps chrome up forever in ours — no Dart
  counterpart found; (b) no exit-hide (leaving the window hides at the 3 s
  deadline, not at once); (c) 2 pt vs 0.5 px wake threshold; (d) holds in
  ours cover menus/panel/queue only — mouse resting on the status pill,
  skip pill, Up-next preview or a person card holds Dart's controls
  (`shell/session_player.dart:761,784,799,807,855-857,822-829`) but not
  ours; (e) quick chat does not suppress our bottom bar
  (`RUST/src/view/session.rs:3511-3532` draws both when visible) where
  Dart suppresses (`shell/session_player.dart:660`).

### 1.8 Other taps, drags, pans, long-press

| Gesture | Dart | Ours | Status |
|---|---|---|---|
| Bar buttons | Minimal `GestureDetector.onTap` (`controls/minimal/style.dart:109-111`); Standard Material `IconButton` (`controls/standard/standard_controls.dart:359-372`) | `on_press` (`RUST/src/view/session.rs:210`) | OK (no hover fill, §3) |
| Volume bar | tap-down + horizontal drag set value (`controls/volume.dart:201-205`) | `on_drag` sets on any phase (`RUST/src/view/session.rs:315-321`) | OK |
| Volume slider appearance | always shown if room, else slides out on hover (`controls/volume.dart:266-271,334-350`) | always 72 px beside speaker (`RUST/src/view/session.rs:911-913`) | **different** (no room calc, no hover slide) |
| Clock click toggles elapsed/remaining | Minimal: press on right-time text (`timeline.dart:363-366`); Standard: `_Clock` button (`standard_controls.dart:414-421`) | Minimal drag-down zone check (`RUST/src/view/session.rs:1389-1398`); Standard n/a | OK for Minimal |
| Status pill tap | whole pill tappable when line is tappable (`shell/player_status.dart:121-128`) + Cancel/Retry/Reload button (`:300-302,352-358`) | pill has no press handler and no action button (`RUST/src/view/session.rs:1957-1997`) | **missing** |
| Floating pills (Skip/Next) | tap + hover opacity (`screens/session/player_controls.dart:42-53`) | tap (`RUST/src/view/session.rs:2006-2027`) | OK minus hover |
| Up-next chip | tap toggles popover (`queue/queue_ui.dart:178-181,83-93`); hover 600 ms → preview card (`:104-112,277-282,311-391`) | tap toggles panel (`RUST/src/view/session.rs:736-741`); play button (`:772-788`) | **missing** hover preview |
| Person hover card | rest 450 ms → card, leave 220 ms grace, click pins (`shell/person_card.dart:728-752,767-784,812-814,841-852`) | click-only `select_member` (`RUST/src/view/party.rs:508-512,549,1049,1150`) | **different/missing** hover |
| Strip avatars tap | opens members card (`shell/party_strip.dart:162,278,364`; fullscreen `shell/session_player.dart:862`) | opens person card (`RUST/src/view/party.rs:549`) | **different** |
| Members ⋮ | `AppMenuButton` with member actions (`shell/party_strip.dart:705-711`) | ⋮ opens person card instead (`RUST/src/view/party.rs:1014-1017,1150` — admitted in comment) | **different** |
| Mini-player drag | pan drags, release snaps to nearest corner animated (`shell/app_shell.dart:1103-1113`); controls hover-only (`shell/session_player.dart:926-937,1025-1026`) | drag Down/Move/Up + snap (`RUST/src/view/mini_player.rs:171-188`); controls **always drawn** (admitted `:7-8`) | different (hover reveal missing) |
| Queue reorder | drag handle `ReorderableDragStartListener` (`queue/queue_ui.dart:1287-1301`) | ↑/↓ buttons (`RUST/src/view/queue_panel.rs:87-118`) | **different** |
| Queue row hover actions | ▶/× fade in on hover (`queue/queue_ui.dart:1326-1366`) | always visible (`RUST/src/view/queue_panel.rs:84-86,120-144` — flagged in code) | different |
| Window drag / double-click maximize | `WindowDragArea` pan + double-tap (`widgets/window_buttons.dart:134-145`); empty strip space drags (GUIDE:184) | `.window_drag()` on strip (`RUST/src/view/party.rs:419,489`) | OK-ish; titlebar double-click *unverifiable* from our code alone |
| Screenshot selection | drag draws rect, click = whole frame, right-click/Esc drops rect or cancels (`screenshot/shot_overlay.dart:147-178`) | same via `pointer_buttons([Secondary])` + drag (`RUST/src/view/shot_overlay.rs:78-83`; `RUST/src/state/screenshots.rs:663-680`) | OK |
| Long-press | none in player (grep: no `onLongPress` in `controls/**`, `shell/session_player.dart`); Space-hold is the keyboard BRB gesture (`shell/session_player.dart:386-481` region) | none for pointer; Space hold ticked in poll (`RUST/src/main.rs:381-389`) | OK |
| Quick chat | Enter opens (`shell/session_player.dart:386-390`); Esc/Enter keys (`shell/quick_chat.dart:145-161`); auto-close 8 s idle (`:22,65-72`); cursor hidden until pointer really moves (`:203,229-236`) | Enter opens, Esc closes, Enter submits (`RUST/src/view/session.rs:74-75,3528`; `RUST/src/main.rs:927-928`); **no idle auto-close** (no timer in `RUST/src/state/mod.rs:2872-2895`) | **missing** idle-close |

---

## 2. Menu inventory (every Dart right-click/context/overflow menu)

Dart has no `PopupMenuButton`/`showMenu`/`showModalBottomSheet` calls in
the player surfaces; everything goes through the custom `showAppMenu`
(`DART/widgets/app_menu.dart:139-169`: popup route anchored on the button,
click-outside/Esc closes, arrows+Enter pick, holds player controls via
`ControlsFrame.holdWhile` `:167-168`) or Material `MenuAnchor` (2 places).
`AppMenuButton` is the ⋮ overflow (`app_menu.dart:490-516`); `AppSelect`
is the dropdown picker (`:398-486`).

### 2.1 Player menus (both skins share `control_menus.dart`)

Trigger for all three: the buttons that call them. Each pick is applied
immediately and remembered where noted.

| Menu | Trigger (Dart) | Items → actions (Dart) | Ours |
|---|---|---|---|
| ⋯ "Video and session" | top-bar ⋯ button, Minimal (`controls/minimal/minimal_controls.dart:209-215`) and Standard (`controls/standard/standard_controls.dart:206-214`), key `controls-more`, tooltip `moreTooltip` (`controls/model/controls_layout.dart:251`) | `menuActions()` order (`controls_layout.dart:56-72,181-193`): Change video · Copy link (only with link) · Screenshot `S` · Reload video `Ctrl+R` · Skip 1:30 `Shift+Right` (only with duration, non-live) · Chapters… (only with chapters, non-live) · Subtitles…/Audio… (only if that bar button hidden) · Chat & activity `Tab` (only if hidden) · Mark a problem `Ctrl+Shift+B` · Leave server. Run via `runControlAction` (`controls/control_menus.dart:90-116`); Change video opens Library tab with mini player (`controls_model.dart:241-242`) | **Mostly present, 3 differences.** Modal card anchored top-right (`RUST/src/view/session.rs:2345-2498,3535-3550`) with same gating/order **except**: Mark a problem **omitted** (`:2481` comment); Change video opens our inline swap bar (`:2361-2371`) instead of the Library tab; our labels use "Change video…" with ellipsis. Right-click on the video also opens it (§1.4) where Dart shows nothing. |
| Track menu (audio/subtitles) | bar buttons (`minimal_controls.dart:289-302`; `standard_controls.dart:298-311`), badge = track count | Subtitles: Off first (checked when none selected), then tracks `label` checked if selected (`controls/control_menus.dart:23-44`); Audio: disabled "None" when empty (`:34-35`). Pick → `pickTrack` remembered per series (`:67-71`) | **OK.** Same rows/gating (`RUST/src/view/session.rs:2500-2558`), anchored above the bar (`:3567-3590`). Standard trigger missing with the skin. |
| Chapter menu | ⋯ → Chapters… (`control_menus.dart:74-77`) | chapters with `hint = formatClock(start)`, current checked (`:47-56`); pick seeks for everyone (`:180` in `controls_model.dart` — `pickChapter` → `coord.seekTo`) | **OK.** (`RUST/src/view/session.rs:2560-2588`); note Dart `seekTo` vs our `user_seek_to` (group gate) — observable same seek. |
| Radial (right-hold) | §1.4 | §1.4 | **Missing** (right press opens ⋯ instead) |
| Now-playing title right-click | `onSecondaryTap` on title block (`shell/now_playing_title.dart:166-167`) | Copy title always; Copy link + Open in browser if link known; Open in Jellyfin if page known (`:193-210`) | **Missing.** Our top-bar title has no press handler at all (`RUST/src/view/session.rs:603-634`). |
| Player-panel dropdowns (`AppSelect`) | panel rows: shader preset, hwdec mode, track selects, wait display, player design, controls size (`controls/player_settings.dart:103-118,205-213,311-319,354-359,376-381,497-502`) | anchored list, current checked, text-aligned to the button (`widgets/app_menu.dart:423-433`) | **Different interaction:** ours cycles to the next value on press (`RUST/src/view/session.rs:2904-2913` shader, `:2954-2965` hwdec, `:3040-3047` notify style…). Same values, worse discoverability. Track rows in panel are always-expanded lists (§5). |

### 2.2 Non-player menus in scope (controls/shell/library/files/chat/details/queue)

| Surface | Trigger (Dart) | Items → actions | Ours |
|---|---|---|---|
| Jellyfin card/tile/row right-click | `onSecondaryTap` (`jellyfin/cards.dart:192`; `jellyfin/browse_scope.dart:433-435`) | `jellyfinActions()`: Put it up/Play · Add to queue · Play next · Mark watched/unwatched (show/season wording) · Remove from Continue · Open the show page · Copy title · Open in Jellyfin (`jellyfin/item_actions.dart:69-111,114-131`); run at `:166-198` (whole-show mark asks first `:236-260`) | **Missing** as a menu. Details panel carries labelled buttons for Play/Add-to-queue/Mark/Remove-from-Continue (`RUST/src/view/details.rs:83-169`) but no card right-click menu and no ⋮; episode rows have no secondary action (`details.rs:680-710`). Copy-title/Open-in-Jellyfin/Open-show actions have no panel equivalent found. |
| Jellyfin details ⋮ + season/episode actions | `JellyfinMoreButton` (`jellyfin/details_panel.dart:308-316`; `item_actions.dart:262-275`) — same list as right-click | same list as above | **Missing** (no ⋮ in ours; buttons only) |
| Add-to-queue icon right-click = Play next | `onSecondaryTap` on queue icon (`jellyfin/item_actions.dart:337-345`, tooltip says so `:343`) | Play next | **Missing** (no secondary handler on our queue button, `RUST/src/view/details.rs:108-129`) |
| Files tile/row right-click | `_menuable` GestureDetector (`files/ui/files_page.dart:297-324`) | Play/Put it up [· episode] · Add to queue · Play next · extras (`:301-318`) | **Missing.** Ours: tap opens file details panel instead (`RUST/src/view/library.rs:2357,2430`; panel admits substitution `RUST/src/view/details.rs:712-718`). |
| Files show-card right-click | (`files/ui/files_page.dart:841-858`) | next-episode Play/queue items + "Open the show page" | **Missing** (tap only, `RUST/src/view/library.rs:2317`) |
| Queue row right-click | (`queue/queue_ui.dart:713-735,1370-1373`) | Play now · Remove · Copy title · Copy link/Open in browser (if link) · Open in Jellyfin (if page) | **Missing.** Ours has hover-always ▶/× buttons (`RUST/src/view/queue_panel.rs:120-144`) and no copy/open actions. |
| Chat message right-click | beside text (`shell/chat_panel.dart:187-188`) → `_messageMenu` (`:262-269`); on selected text: selection toolbar + same actions (`:168-184`) | Copy message · Copy link · Open in browser (link ones only with a link) (`:252-260`) | **Missing.** No secondary handler in `RUST/src/view/chat.rs` (grep: only `on_press` at `:277,289,325,369`). |
| Recent link / preview right-click | (`shell/library_link.dart:569-599,734-738,981-992`) | Put it up/Play · Add to queue · Play next · Copy link · Copy title (if any) · Open in browser | **Present.** `on_secondary_press` (`RUST/src/view/library.rs:1201-1202,1337-1338`) → `link_menu_card` (`:1387-1477`) with the same items **plus** an extra Remove row (`:1464-1471`, also the × button at `:1354`). Placement is a fixed card, not anchored at the click (admitted `:1363-1367`). |
| Members ⋮ | `AppMenuButton` (`shell/party_strip.dart:705-711`) | memberActions: Don't wait for/Wait for · Nudge · Join/Out (`shell/person_card.dart:49-79`) | **Different:** ⋮ opens the person card which carries the same actions as chips (`RUST/src/view/party.rs:1142-1152,1431-1502`). Same actions, extra click. |
| Home "Latest" row ⋮ | `AppMenuButton` (`jellyfin/home_page.dart:188-200`) | Hide re-releases in Latest (checked) toggle | **Present-ish:** toggle row in library header (`RUST/src/view/library.rs:508-549`) — check exact placement unverified beyond grep. |
| Library sort | Material `MenuAnchor` (`jellyfin/library_page.dart:304-320`) | LibrarySort values with check | **Different:** ours cycles on press (`RUST/src/view/library.rs:661`) |
| Jellyfin server switcher | Material `MenuAnchor` (`jellyfin/browser.dart:395-420`) | accounts with status dot + check · Manage servers… | **Different:** ours cycles account on press (`RUST/src/view/library.rs:282`) |
| Schedule card right-click | (`schedule/ui/schedule_card.dart:288,298,360`; page menu `schedule/ui/schedule_page.dart:354-378`) | Put it up/Play · Add to queue · Play next (only on available cards) | **Missing** — no schedule view found in `RUST/src/view/` (Schedule is in-scope per project AGENTS.md as of 2026-12-17, so this is a parity gap, not a declared deferral). |
| Diagnostics copy choice | `showAppMenu` in About (`screens/home/about_page.dart:181-195`) | This app's log · This app's and the server's session log | Outside player scope; not audited in ours. |
| Confirm dialogs (not menus) | whole-show mark confirm (`jellyfin/item_actions.dart:236-260`) | — | *Unverifiable* from the greps done; flag only. |

No `showModalBottomSheet` exists anywhere in the Dart app (grep, §2 method).

---

## 3. Tooltip + hover audit

### 3.1 Dart tooltips (player/shell surfaces)

Tooltip content is a pure function (`controlTooltip`,
`controls/model/controls_layout.dart:227-247`, plus `volumeTooltip`
`controls/volume.dart:274` = `"Volume N %  (M mutes, scroll, ↑ / ↓)"` —
note ours uses the *generic* variant as the speaker's a11y label,
`RUST/src/view/session.rs:903`, losing the percentage):

| Widget | Dart tooltip | Wait / placement |
|---|---|---|
| Minimal buttons (all bar buttons, ⋯, mini) | `controlTooltip(c,s)` with key hints, e.g. Pause "Pause for everyone (Space)", waiting "Waiting for the others; pause for everyone (Space)", previous/next include labels (`controls_layout.dart:228-246`); ⋯ = "Video and session" (`:251`); collapse = "Exit fullscreen (Esc)"/"Back to the library (keeps playing)" (`minimal_controls.dart:223`) | `MinimalTooltip`: 300 ms, above, offset 28, dark glass (`controls/minimal/style.dart:39-52`) |
| Standard icon buttons | same `controlTooltip` strings via Material `IconButton.tooltip` (`standard_controls.dart:359-360`) | no override in app code (Material default) |
| Standard clock / Go live | `controlTooltip(time/goLive)` (`standard_controls.dart:283,290,297`) | explicit `Tooltip(waitDuration: 500ms)` (`:411-413,457-459`) |
| Volume speaker | `volumeTooltip(v)` with live % (`controls/volume.dart:274,328`) | skin tooltip as above |
| Floating pills | Skip: "Skip to {t} for everyone" / "Skip 1:30 for everyone (Shift+Right)" (`screens/session/player_controls.dart:94-96`); Next-episode pill similar | `Tooltip` no override (`:46-47`) |
| Mini player | "Expand", "Out (stay in the server)", play/pause `controlTooltip` (`shell/session_player.dart:962,967,997`) | Minimal skin tooltip |
| Player panel close | "Close (Esc)" (`controls/player_panel.dart:80`) | Material default |
| Shell-adjacent (for completeness) | strip tabs/settings version (party_strip.dart:138), chat button `Chat & activity (Tab)` (`:176`), delivery line 400 ms (`shell/delivery_line.dart:45-47,156-158`), member standing detail 400 ms (`party_strip.dart:667-669`), version-differs "You run {v}" (`:738`), person picture (`person_card.dart:353-355`), mark-problem "Ctrl+Shift+B" (`shell/mark_problem.dart:107-108`), window buttons Minimize/Maximize/Close (`widgets/window_buttons.dart:73-84`) | as cited |

Seek-bar hover tips are custom widgets, not `Tooltip` (§1.6).

### 3.2 Material hover/state-layer defaults (Dart)

Theme is plain `ThemeData.dark()` with only popup-menu/menu surface
overrides (`DART/app.dart:17`; `DART/widgets/app_menu.dart:40-57`). No
global `hoverColor`/`splashFactory` override → Material defaults
(state-layer hover, ripple splash) apply to `InkWell`/`IconButton`
everywhere except:

- App menu rows: hover `0x14FFFFFF`, focus `0x24FFFFFF`, `NoSplash`
  (`widgets/app_menu.dart:353-356`); `AppSelect` same (`:453-456`).
- Jellyfin cards: `hoverColor: transparent` (custom `_hover` instead)
  (`jellyfin/cards.dart:190-193`).
- Window buttons: hover white 12 % (red for close), highlight transparent
  (`widgets/window_buttons.dart:116-117`).
- Own strip avatar: hover white 6 % (`shell/party_strip.dart:277`).
- Minimal buttons: custom hover fill `0x1FFFFFFF`, accent lightens,
  120 ms animated (`controls/minimal/style.dart:99-113`).
- Queue rows / Up-next chip: custom hover bg + fading actions
  (`queue/queue_ui.dart:1282,1330-1335,188-190`).

### 3.3 Ours: hover and tooltips

- **Tooltips: none.** Zero `.help(` calls in `RUST/src/view/**` (grep).
  Button tooltip *strings* survive only as a11y `label`s
  (e.g. `RUST/src/view/session.rs:903,975,991`; `RUST/src/view/party.rs:943`
  even notes "no tooltip element at this pin in our shell" — **that is
  wrong at this pin**: `El::help` exists with delay/side/anchor controls,
  `PIN/crates/rune/src/el/help.rs:283-465`; the headless `Tooltip` state
  machine defaults are 600 ms open / 300 ms warm
  `PIN/crates/rune-headless/src/tooltip.rs:17-19`). Screen-reader labels
  are not visual tooltips; parity gap is total for visual tooltips.
- **Hover fills: none in the player.** `min_button_scaled` fill is static
  (`RUST/src/view/session.rs:169-173,202-203`); the only `on_hover_change`
  in the player is the timeline (`:1332-1336`). Queue actions are
  always-visible (`RUST/src/view/queue_panel.rs:84-86`). Cursor changes
  (§4) are the only hover feedback.
- **Scrollbars:** Dart shows an explicit `Scrollbar` only on the Jellyfin
  library grid, with no `thumbVisibility` override
  (`jellyfin/library_page.dart:266-269`); the player panel's
  `SingleChildScrollView` has none (`controls/player_panel.dart:90-91`).
  Ours sets no scrollbar parameters on any `.scroll(...)`
  (`RUST/src/view/session.rs:3181` panel, `RUST/src/view/chat.rs:254` chat);
  the pin has scroll-chrome machinery (`PIN/crates/rune/src/present/scroll_chrome.rs`)
  but whether a thumb is drawn by default is **unverifiable** statically.

---

## 4. Cursor audit

### 4.1 Dart (`MouseCursor`/`SystemMouseCursor` in player/shell)

| Where | Cursor | Cite |
|---|---|---|
| Player frame (picture + bars) | basic when controls visible, **none** when hidden | `controls/frame.dart:179` |
| Minimal button | click if enabled, basic if disabled | `controls/minimal/style.dart:106` |
| Minimal timeline | click if duration > 0 else defer (and `IgnorePointer` when collapsed) | `controls/minimal/timeline.dart:349,352` |
| Standard seek bar | click | `controls/standard/seek_bar.dart:98` |
| Mini seek bar | click | `shell/session_player.dart:1192` |
| Floating pill | click | `screens/session/player_controls.dart:43` |
| Status pill | click iff tappable else defer | `shell/player_status.dart:125` |
| Quick-chat field | text iff pointer moved, else none | `shell/quick_chat.dart:203` |
| Person hover target / card picture | click / zoomIn | `shell/person_card.dart:864,361` |
| Avatar stack (tappable) | click else defer | `shell/avatar.dart:829` |
| Queue drag handle / rows | grab / click | `queue/queue_ui.dart:1290,169,491` |
| Screenshot overlay | precise | `screenshot/shot_overlay.dart:197` |
| Color picker / picture picker (shell) | precise / move | `shell/color_picker.dart:90`; `shell/picture_picker.dart:234` |
| Toasts (clickable) | click | `shell/toasts.dart:184` |

### 4.2 Pin resolution rules (`PIN/crates/rune/src/runtime/input/pointer/cursor/resolve.rs`)

- Origin element: pressed/long-press-dragged element while a gesture holds
  the pointer, else held-hover, else element under the point (`:9-26`).
- `Tx::set_cursor` override wins inside the window; outside → Default
  (`:124-145`); autoscroll pan cursor overrides (`:141-143`).
- Text inputs auto-get Text/Pointer (`:56-67`); links get Pointer unless
  `link_cursor` set (`:69-79`); resize edges auto (`:80-84`).
- Otherwise the **nearest ancestor with an explicit `El::cursor` wins**,
  walking up (`:85-121`); disabled controls fall back per
  `disabled_cursor`/`press_cursor` defaults (`:89-116`). No explicit
  cursor anywhere → Default (arrow).

### 4.3 Ours (`Cursor::` usages)

- Pointer on essentially every pressable (grep: ~150 sites; player ones
  `RUST/src/view/session.rs:204-208,304,734,1294,1678,2017,2141,2160,2298-2302`,
  `RUST/src/view/party.rs:194,332,…`, `RUST/src/view/chat.rs:276,288,324`),
  matching Dart's click choice via the pin's nearest-ancestor rule.
- Disabled Minimal buttons: explicit `Default` (`session.rs:207,2301`) —
  matches Dart basic. OK.
- Transport hidden: stack `Hidden` (`session.rs:3396`) — matches Dart
  frame `none`; child Pointer cursors still win while hovering a button
  (nearest ancestor), same as Dart's inner MouseRegions. Collapsed
  timeline band: explicit `Hidden` (`session.rs:1291-1292`) vs Dart
  defer+IgnorePointer — same net shape, but see §1.7 (our band's drag
  handlers stay live at 3 px; *unverifiable* without running).
- **Missing shapes:** Grab (queue grip is Pointer:
  `RUST/src/view/queue_panel.rs:95,108` vs Dart grab); zoomIn (person
  picture has no cursor/press at all, `RUST/src/view/party.rs:1332-1346`);
  precise (shot overlay is Pointer: `RUST/src/view/shot_overlay.rs:35`);
  move (picture picker — profile editing is on Settings→Party in ours,
  *unverified* cursor there); text/none quick-chat coupling (§1.8).
  Pin has all of these (`Grab`, `Text`, `Move`, …:
  `PIN/crates/rune/src/input/cursor.rs` enum) so none are pin-blocked.

---

## 5. Player panel element-by-element

Dart: `controls/player_panel.dart` (226 lines) + shared row widgets in
`controls/player_settings.dart`. Ours: `player_panel` +
`panel_section`/`panel_slider`/`track_pick_rows` in
`RUST/src/view/session.rs:2590-3241`. Placement: right edge between top
and bottom bars, 312 px (`player_panel.dart:44`; `session_player.dart:571-575`),
fade+slide entrance (`session_player.dart:577-589`), holds controls up
while open (`:592-594`), closes on ⚙/×/Esc only (`controls_model.dart:145`;
`session_player.dart:463-464`), closes when leaving full mode (`:242-245`).
Ours: same dock geometry (`RUST/src/view/session.rs:3610-3622`), **no
entrance transition**, and `.modal(true)` (`:3154-3156`) whose
outside-press/Esc semantics at the pin were not verified — Dart does not
close on outside click.

| # | Dart element | Ours | Status |
|---|---|---|---|
| — | Header: ⚙ icon + "Player settings" + close (tooltip "Close (Esc)") (`player_panel.dart:69-87`) | same (`session.rs:3157-3176`) | OK |
| — | Scrolling body, dense rows (`player_panel.dart:89-155`) | `.scroll` viewport (`session.rs:3177-3182`) | OK |
| 1 | **Sound** (open): `VideoVolumeSetting` — full-width `VolumeBar` inset 6 px, % readout amber >100, help text (`player_settings.dart:43-77`) | custom row: label + 140 px `volume_bar` + % (`session.rs:2830-2836`) | different layout, same live setter |
| 2 | `AppSoundsSetting` (from `shell/notice_settings.dart`) | "App sounds" slider 0–100 % step 1 % (`session.rs:2837-2849`) | OK |
| 3 | **Subtitles & audio** (open): `TrackSetting` ×2 as dropdowns; empty states "None"/"Pick one…"; Off = −1 (`player_settings.dart:81-122`) | always-expanded track lists with_subtitle "Off" row (`session.rs:2642-2682,2855-2859`) | different presentation, same actions/live |
| 4 | `SubScaleSetting` slider 0.5–2.0, 30 divisions (`player_settings.dart:124-147`) | slider step 0.05 (`session.rs:2860-2872`) | OK |
| 5 | `LiftSubtitlesSetting` switch (`player_settings.dart:151-168`) | switch (`session.rs:2873-2881`) | OK |
| 6 | **Picture** (open): `ShaderPresetSetting` dropdown (Anime4K modes + Custom only if files/current) + HQ/Fast segmented + **two** software warnings (`player_settings.dart:182-243`) | cycle-on-press select (`session.rs:2901-2916`); segmented HQ/Fast (`:2917-2939`); warning only when no surface (software), none for software-GL (`:2897-2900,2940-2947`) | different (cycle vs list; missing software-GL warning) |
| 7 | Troubleshooting fold (closed by default: `SettingFold.initiallyOpen=false` `widgets/setting_rows.dart:221,228`): `ScreenResSetting` + `HwdecSetting` select Auto/Off/Custom + custom-value field, Enter applies live (`player_panel.dart:107-110`; `player_settings.dart:245-341`) | fold (closed by default, `RUST/src/state/mod.rs:1033`): sharp-video switch (`session.rs:2994-3002`), hwdec cycle-select + custom field submit (`:2951-2981`), **plus extra** Decoder/Render-mode readouts and a Reload button (`:3004-3021`) not in Dart's fold | different (extras; cycle vs list) |
| 8 | **Over the video** (folded by default, `player_panel.dart:37`): `NotifyStyleSetting`, `ChatPopupsSetting`, conditional "Danmaku look" fold only when style=danmaku (`:112-125`) | folded (`RUST/src/state/mod.rs:1033`); both selects as cycle-press (`session.rs:3037-3066`); danmaku fold **omitted** (`:3031-3032` comment) | different; danmaku deferral is a declared MVP extra (project AGENTS.md) |
| 9 | **Controls** (folded by default): `PlayerDesignSetting` (Standard/Minimal, **live switch** `player_settings.dart:343-363`), `WaitDisplaySetting`, `ControlsSizeSetting`, `ProgressLineSetting` (`player_panel.dart:126-131`) | folded; design row is **inert** with note "Standard is not available in this build yet." (`session.rs:3075-3081`); waiting display + size as cycle-press (`:3082-3111`); progress-line switch (`:3112-3120`); **plus** "Buttons in the bar" toggles (`:3121-3142`) which Dart keeps on the Settings page, not the panel (`player_settings.dart:387-406`) | different (design inert; extra block) |
| 10 | Footer: "All settings" → Settings page of **last-used** section (`player_panel.dart:136-148`; mapping `session_player.dart:1036-1040`; last-used tracked on any press in a section `player_panel.dart:186-189`) + `MarkProblemButton` opening the mark dialog (`shell/mark_problem.dart:98-113`) | "All settings" same mapping (`RUST/src/state/mod.rs:5028-5037`; any-press tracking `session.rs:2790-2792`) ✓; Mark a problem button marks immediately with empty text (`session.rs:3203-3216`) | All-settings OK; Mark-problem **different** (no dialog/words) |
| — | Fold defaults: overVideo+controls folded, `_lastUsed=sound` (`player_panel.dart:37-41`) | `panel_folded=["troubleshooting","over-video","controls"]`, last=`"sound"` (`RUST/src/state/mod.rs:1033-1034`) | OK (troubleshooting closed via SettingFold default on both sides) |
| — | Fold animation: `AnimatedSize` 320 ms ease, chevron rotates (`player_panel.dart:204-221`) | state-driven `FoldAnim` height glide, chevron swap (`RUST/src/state/mod.rs:5051-5075`; `session.rs:2590-2616,3224-3241`) | different mechanism (matters in §6) |
| — | Live-apply | every row here applies live in Dart (per-widget docs in `player_settings.dart`); ours likewise via `_live` setters **except** player design (inert) and notify/chat-popups (settings-only, correct — they are prefs) | mostly OK |

---

## 6. FPS-feel audit (static): why ours can feel ~30 fps-capped

Owner correction accepted: runebooru was smooth on a much older pin, so a
pin regression is not the hypothesis. This section traces (6.1) the pin's
presented-frame scheduler, (6.2) our poll/wake map, (6.3) runebooru's poll
map, (6.4) a line-by-line contrast, (6.5) ranked hypotheses, (6.6) the
chat control case, (6.7) the debug/release confound.

### 6.1 Pin scheduling: who requests frames, and what happens when poll says unchanged

**Host loop (windowed).** winit `AboutToWait` turns the loop:
`animating` hosts force `ControlFlow::Poll` (spin, present every turn);
otherwise `WaitUntil(wake_deadline)` (`PIN/crates/rune/src/window/handler/lifecycle.rs:155-157,282-283`).
A redraw turn runs the shared host sequencer: gate → acquire drawable →
`step_runtime` → render → submit/present (`PIN/crates/rune/src/frame/host_step.rs:31-33,151-170`).

**One runtime frame** (`RuntimeCore::frame_step`,
`PIN/crates/rune/src/runtime/frame/step.rs:16-22`): catch-up motion steps
*before* poll (`:90-102`), then app `poll` runs **only if a wake deadline
is due** (`begin_frame_poll`, `PIN/crates/rune/src/runtime/motion/timer_wake/deadlines.rs:285-302`;
call site `step.rs:103,158-160`). Poll returning `true` sets
`commit.dirty` → commit this frame (`PIN/crates/rune/src/runtime/panic_recovery.rs:765-772`;
`PIN/crates/rune/src/runtime/motion/timer_wake.rs:673-680`).

**If poll returns `changed=false` and no engine motion is running:**
`frame_step` returns `animating=false`; settle marks the window idle and
stops pacing (`PIN/crates/rune/src/window/host/draw/settle.rs:423-463`).
**No new frame is presented** until a wake deadline fires: the loop sleeps
`WaitUntil(timer_deadline)`, then a *quiet timer frame* steps poll alone
(`PIN/crates/rune/src/runtime/motion/timer_wake.rs:699-700` doc) and only
draws if that poll changed something (`host_step.rs:171-178` QuietChanged/
QuietUnchanged). So an unchanged poll = no present, by design.

**Engine-driven motion (transitions, scroll glides/springs, loops, video
publishes):** `frame_step` returns `animating=true`; settle calls
`schedule_non_idle_redraw` (`settle.rs:449-450`) — on Linux, unless
cap-deferred/covered, `finish_desktop_unpaced_settle` either redraws
immediately or on the sampled refresh grid
(`PIN/crates/rune/src/window/host/draw/settle_pace.rs:538-604,615-649`),
and `AboutToWait` keeps `ControlFlow::Poll`. Motion/scroll therefore
advance **per presented frame** with no app poll involvement
(`frame.rs:344-349` doc; `step.rs:90-102`).

**App wakes.** `Tx::wake_after(d)` pushes durations
(`PIN/crates/rune/src/el/tx.rs:364-368`); they are scheduled on the logical
clock (`PIN/crates/rune/src/runtime/frame/wakes.rs:357-370`), kept as a
sorted deadline list (`deadlines.rs:175-183`), and **all deadlines due by
a frame collapse into that frame's one poll** (`el/tx.rs:352-356`).
`wake_after(ZERO)` from poll "asks for the next frame… drawing at the
display's rate" on a shown window (`el/tx.rs:358-362`).

**Timer floor + poll pacing.** A poll wake due sooner than one frame
interval after the last poll is held to `polled + TIMER_FRAME`
(16 667 µs ≈ 60 Hz): `poll_timer_deadline_core`
(`PIN/crates/rune/src/window/surface/pacing.rs:59-67`, const `:366`) —
*except* that the desktop `PollPace` snaps sub-frame asks onto the
monitor's refresh grid instead (`PIN/crates/rune/src/window/surface/poll_pace.rs:1-20`;
`pace_deadline` `:277-283`; fallback `due.max(polled+TIMER_FRAME)` `:256-265`).
`next_tick` skips a tick when the anchor lands within a 500 µs judder
guard before it (`poll_pace.rs:498-505`).

### 6.2 Our poll map (`RUST/src/main.rs:307-675`, `fn poll`)

Every `wake_after` in the app poll (grep-verified):

| Site | Cadence | Condition |
|---|---|---|
| `main.rs:314` (+ `tx.animated()` `:315`) | 16 ms | any fold animating (`state/mod.rs:5071-5075`, progress from `ui_clock`) |
| `main.rs:387` | 16 ms | Space held (`space.down()`, tick at `:385-389`) |
| `main.rs:413` | up to 3 s | auto-hide deadline while transport visible & playing |
| `main.rs:495` | 16 ms | **playing** (every poll, unconditional on change) |
| `main.rs:642` | 250 ms | sync present (armed every poll; drain itself is ungated, `:525-647`) |
| `main.rs:895` | 16 ms | (handler-side; outside poll body) |
| `state/mod.rs:1598` toasts | until expiry (clamped 2 s) | toast pending |
| `state/mod.rs:1616` instance | 250 ms | single-instance listening |
| `state/mod.rs:2391-2393` health | computed wait / 250 ms | health probes |
| `state/mod.rs:3733` Jellyfin sign-in | 3 s | QC waiting |

`changed=true` while playing is effectively **every poll**:
`session.poll()` returns true per new mpv frame
(`RUST/shared/mpv-session/src/export_session.rs:574-587` latest-wins
acquire; `sw_session.rs:547-557`), and `note_position_sample` reports any
>1 ms position move (`RUST/src/state/mod.rs:2586-2601`, called at
`main.rs:490-495`). A full view commit therefore happens on nearly every
wake during playback. The 250 ms meter gate (`main.rs:450-484`) samples
buffered/chapters/tracks/status but — dead flag — its `status_dirty` is
discarded (`main.rs:646 let _ = status_dirty`) and position/duration
changes there do **not** set `changed` (only chapter/track changes do,
`:474-482`); while paused there is no 16 ms wake at all.

Per-poll work while playing+sync is heavy and mostly ungated by cadence:
all sub-polls (`main.rs:321-394`), the full sync drain including
`link.poll_events()`, `conn.tick`, `coord.tick` (`:578-588`), notice
detectors, queue probes, link preview (`:617-641`) run on **every** poll
wake, i.e. at the 16 ms playing cadence — the 250 ms arms above do not
gate them, because deadlines collapse (§6.1) and poll runs whenever any
wake is due.

### 6.3 Runebooru's poll map (`RB/rune/app/src/app.rs`, `state/detail/video.rs`)

- Continuous animations: `wake_after(Duration::ZERO)` + `changed=true`
  every poll while pager animating (`app.rs:346-354`), zoom
  (`:355-362`), dismiss Moving (`:378-381`), band-settle pause
  (`:496-507`), spinner/buffering pump (`:521-532`), time-digit rolls
  (`video.rs:1366-1368`). ZERO rides the display grid (§6.1), not the
  60 Hz floor.
- Video: position **sampled every 0.5 s** (`video.rs:25,1262-1269`);
  between samples the *view* extrapolates from the sample
  (`video_display_position`, `video.rs:996ff`, used at
  `view/detail/chrome.rs:441-443`), refreshed by a **50 ms timestamp-gated
  display tick** that sets `changed` only when due (`video.rs:1311-1333`).
  Wakes are armed as a single `min(...)` at the end (`:1335-1371`): chrome
  deadline (3 s, capped by sample interval), 0.5 s while playing, 50 ms
  only while display-active, ZERO only for rolls.
- Poll commits that flip visibility mark `tx.animated()` so engine
  transitions play (`video.rs:1372-1381`; `app.rs:181-187,253-258,369-376`).
- `session.poll()` is called the same way (`video.rs:1242-1245`) — so the
  video-frame path is *not* the differentiator; cadence and cost are.

### 6.4 Contrast table

| Mechanism | Ours | Runebooru | Consequence |
|---|---|---|---|
| Continuous-motion wake | `wake_after(16ms)` (`main.rs:314,387,495`) | `wake_after(ZERO)` (`RB app.rs:353,361,380,506,531`) | Ours: poll cadence ≥16.7 ms by pin floor (60 Hz max) even on 120/165 Hz panels. Theirs: refresh-rate. |
| Seek-bar position | sampled from mpv **every poll**; `changed` on any >1 ms move (`state/mod.rs:2586-2601`) | sampled 0.5 s; extrapolated in view; 50 ms tick (`video.rs:1262,1323`) | Ours commits full view ~60×/s in debug while playing; theirs ~20×/s of cheap text/knob changes in release. |
| Per-poll drain | sync drain + ~15 sub-polls every wake (`main.rs:321-647`) | timestamp-gated checks; single min-wake (`video.rs:1335-1371`) | Ours poll cost is paid at wake cadence; theirs is mostly O(1) when idle. |
| Folds | poll-driven: progress from `ui_clock` set in poll (`state/mod.rs:5054-5058`), 16 ms wakes (`main.rs:312-317`) | n/a (engine transitions/springs in detail pager/zoom) | Our fold glide steps at poll cadence × frame cost; engine glides step per presented frame. |
| Space-hold pill | poll tick + 16 ms wakes (`main.rs:385-389`) | n/a | same quantization |
| Scroll / transitions / menus | engine-driven (verified by our own test `transitions_and_glides_self_drive_frames`, `main.rs:5859-5895`) | engine-driven | **Both smooth** — this is the control case (§6.6). |
| Build profile for desktop run | `cargo run` = dev profile, `debug="line-tables-only"`, opt-level 0 (`RUST/Cargo.toml:56-57`; AGENTS.md "Run (desktop): cargo run") | documented desktop run is `--release` (`RB/AGENTS.md:110`; `RB/README.md:52`) | Confound (§6.7): not an apples-to-apples feel comparison. |

### 6.5 Ranked root-cause hypotheses for "~30 fps-capped feel"

**H1 — Debug frame cost misses alternate vsyncs (most likely primary).**
Evidence for: while playing we request a commit on nearly every poll
(§6.2) at a 16.7 ms floor; in an unoptimized dev build a full
commit+layout+paint of the session view plus the ungated sync drain can
plausibly exceed 16.7 ms, in which case the host presents every other
vsync → ~30 Hz presented cadence on a 60 Hz panel. The pin presents at
most one frame per vsync per turn, so cost > frame budget halves the
rate — it does not degrade gracefully to a stable 30 Hz cap any other
way we found. Evidence against / unverifiable: no frame-cost measurement
was taken (builds forbidden); the >16.7 ms cost is inferred, not proven.

**H2 — 16 ms wake instead of ZERO caps poll-driven motion at the 60 Hz
floor, with judder-skip ticks (contributing, structural).** Evidence:
`wake_after(16ms)` due lands before `polled+TIMER_FRAME`, so
`poll_timer_deadline_core` holds it to 16.667 ms (`pacing.rs:61`), and
where `PollPace` grids it, `pace_deadline` snaps to `next_tick(polled)`
which can skip a tick inside the 500 µs guard (`poll_pace.rs:277-283,498-505`).
On a >60 Hz panel this alone caps seek-bar/fold/space-pill motion at
60 Hz while runebooru's ZERO wakes ride the refresh grid. On a 60 Hz
panel H2 alone gives 60 Hz nominal — so H2 explains "capped", H1 explains
"halved to ~30".

**H3 — Poll-driven (state-clock) surfaces step at poll cadence while
engine-driven surfaces don't (explains the *pattern*, not the rate).**
Folds (`ui_clock`), space pill, seek position are all app-state reads in
`view()` advanced only when poll runs and returns changed (§6.2, §6.4).
Transitions/scroll/chat-insert are engine/handler-driven (§6.1). Any
poll quantization (H1/H2) is therefore visible *only* on the former —
matching the report exactly, including our own earlier finding recorded
in `main.rs:5859-5864` and `state/mod.rs:2581-2585` (the pre-fix 250 ms
sampler stepped the bar at 4 Hz; the fix raised the ask but not the
floor/cost).

**H4 — Video presentation itself is poll-gated (minor).** `session.poll()`
is only called from app poll (`main.rs:433-435`), latest-wins
(`export_session.rs:574-587`). At 24 fps source this needs only 24
presents/s, so it cannot explain a 30 Hz *cap*, but poll jitter (H1/H2)
adds judder on top of the 24 fps cadence. Runebooru has the same
structure (`video.rs:1242`) at ZERO/50 ms cadence in release.

**H5 — Deadline accumulation (low).** Every playing poll also arms a
250 ms sync deadline (`main.rs:642`) plus instance/health/toast arms;
deadlines collapse per §6.1, so this should not quantize. Listed for
completeness; no evidence it halves cadence. The discarded
`status_dirty` (`main.rs:646`) is dead code, not a cadence issue.

**Ruled out:** a pin-level 30 Hz cap. The pin's floors are
`TIMER_FRAME` 16 667 µs (60 Hz) for timer-held polls and the refresh
grid for paced ZERO polls (§6.1); engine motion presents per vsync. No
path reading gives a structural 30 Hz (33 ms) quantizer at this pin.

### 6.6 The chat control case

Dart chat is an `AnimatedSize` 320 ms glide (`shell/app_shell.dart:909-916`;
`shell/motion.dart:9`). **Ours has no chat transition at all**: the panel
is inserted when `chat_open` (`RUST/src/view/mod.rs:219-221`;
`RUST/src/view/chat.rs:257-262` — no `.transition`). So in our app
"chat open/close" is a *single handler-driven commit* (press → dirty →
present at next vsync, §6.1) plus, for the list itself, an engine-driven
stick-bottom scroll viewport (`chat.rs:254`). One-shot commits and
engine glides present at vsync regardless of poll cadence and regardless
of debug cost (one expensive frame still lands on *a* vsync; nothing
continuous exists to halve). If the owner's smoothness impression came
from the Flutter app's chat glide, that glide is engine-driven there too
(Flutter `AnimatedSize`), so the mapping is identical either way:
**engine/handler surfaces smooth, poll-driven continuous surfaces capped
by wake floor × debug frame cost.** Flagging the premise mismatch: there
is no chat animation in ours to be smooth — only a pop that cannot feel
capped.

### 6.7 Debug vs release confound (explicit)

Runebooru documents its desktop run as
`cargo run --manifest-path rune/Cargo.toml --release -p rune-leafbooru`
(`RB/AGENTS.md:110`, `RB/README.md:52`) and warns elsewhere that debug
builds mislead on performance (`RB/docs/12-HANDOFF-2026-11-27.md:9-12,46`
— GPUI-era note, but the advice is in their tree). Ours documents
`cargo run` (dev profile: `RUST/AGENTS.md` Commands; `RUST/Cargo.toml:56-57`
`[profile.dev] debug = "line-tables-only"`, default opt-level 0). So the
owner's comparison is very likely **our debug build vs their release
build**. Static expectation: a release build of ours removes the H1
component (frame cost back under budget) but keeps the H2 60 Hz poll
floor for seek bar/folds/space pill until those wakes become
`wake_after(ZERO)` (runebooru pattern) or the surfaces become
engine-driven transitions/extrapolation. **Unverifiable without running:**
actual released-frame cadence in either profile; this audit only ranks
the code paths.

---

## Appendix: method notes / unverifiables

- Greps run over `DART/controls/**`, `shell/session_player.dart`,
  `shell/player_status.dart`, `shell/radial_menu.dart`,
  `shell/player_radial.dart`, `shell/video_view.dart`, plus
  `PopupMenuButton|showMenu|showModalBottomSheet|showAppMenu|onSecondaryTap`
  over all of `DART/` (200 files), `Tooltip|tooltip:` in
  `controls+shell`, `MouseCursor|SystemMouseCursor` in
  `controls/shell/widgets/queue/files/jellyfin/schedule`, and the mirror
  greps (`wake_after`, `on_press|on_secondary_press|on_drag|on_wheel|on_hover`,
  `Cursor::`, `.help(`) over `RUST/src/**` + `RUST/shared/**`.
- PIN tooltip/cursor/scheduling claims are from the pin checkout at the
  rev in `RUST/Cargo.toml:12`, not from `~/sources/rune`.
- Flagged unverifiable: media_kit-internal video gestures; Rune wheel
  bubbling from children to the stack handler; pin `modal(true)` dismissal
  semantics for our player panel; Material `Tooltip` default wait when
  unspecified in Dart app code; pin default scroll-thumb visibility;
  all frame-cost / cadence numbers (no builds or launches performed).
