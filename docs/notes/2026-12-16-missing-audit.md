# Starsync Rune port — missing-features audit vs the Flutter original

Read-only audit, 2026-12-17. Rust side: `/home/foxyz/Projects/Apps/starsync` on
`main` (tip `8835fbf`, post packaging merge `780f22c`, post Windows slices,
post windowed-fixes 9b `fd3e28d..d3662ac`). Flutter side:
`/mnt/torrents/G_drive_backup/.Projects/SoyDev/Flutter/sync_relay_project`,
checklist = `docs/GUIDE.md` section order, shipped features only (Flutter
`docs/ROADMAP.md` backlog items are excluded — see §9). In-flight branch
`feat/windowed-fixes-2` at `/tmp/opencode/starsync-fix10` is the same tip plus
an **uncommitted diff in 4 files** (`src/main.rs`, `src/state/mod.rs`,
`src/view/mod.rs`, `src/view/session.rs`); findings it addresses are
`docs/notes/2026-12-16-windowed-findings-1.md` addendum #2 (lines 144–218).
Items in that scope are classified **in fix slice**, not missing, and are not
double-counted. No builds, no launches, no code changes were made.

MVP scope is per the owner's `AGENTS.md:47-63`: everything in the domain
contract except danmaku, Schedule/AniList/AnimeFlow, SFX packs, rich
people-card popups, the signed updater, automatic diagnostics sharing, remote
config, the Standard player design, and embedded "your server" hosting
("a later decision, not MVP scope"). Those are listed in §8 as
deferred-by-design and excluded from the denominator.

## Headline estimate

**MVP-weighted code completion on `main`: ≈ 71%.** Linux code ≈ 73%;
Windows code ≈ 65% written / compile-checked with caveats, 0% runtime-verified;
"verified working windowed" (owner-confirmed on a real display) is far lower —
roughly a third of the surface, itemised in §7(e).

Arithmetic (weights sum to 100; deferred-by-design excluded from denominator):

| GUIDE section | Weight | Score | Earned |
|---|---:|---:|---:|
| Install / update / data folder (updater deferred) | 4 | 0.55 | 2.20 |
| Your server / Invite / Join (embedded hosting deferred) | 9 | 0.70 | 6.30 |
| The window | 12 | 0.62 | 7.44 |
| Watching together | 12 | 0.88 | 10.56 |
| What to watch — Jellyfin | 9 | 0.55 | 4.95 |
| What to watch — Links / yt-dlp | 7 | 0.60 | 4.20 |
| What to watch — Live streams | 4 | 0.80 | 3.20 |
| What to watch — Files | 7 | 0.72 | 5.04 |
| What to watch — Up next | 6 | 0.78 | 4.68 |
| What to watch — Where the video comes from | 2 | 0.25 | 0.50 |
| The player | 9 | 0.78 | 7.02 |
| Screenshots | 3 | 0.85 | 2.55 |
| Picture quality / shaders | 4 | 0.75 | 3.00 |
| Settings (six pages) | 6 | 0.80 | 4.80 |
| Keyboard shortcuts | 3 | 0.70 | 2.10 |
| Diagnostics | 3 | 0.85 | 2.55 |
| Dedicated server | 0 | — (Dart server kept) | 0 |
| **Total** | **100** | | **71.09 → ≈71%** |

If the in-flight fix-2 diff (keys-win-in-preview, double-click fullscreen,
wheel volume) lands and the rest of findings #5 is completed (Jellyfin
browse/activity/mini-chat/strip icon/auto-hide/fps), the same table rises to
≈76–77%. Platform split: Linux-specific work (paths, packaging scripts,
single-instance, scheme, clipboard offers) is done except runtime launcher
self-install and legacy data migration; Windows code exists for all of it and
type-checks for `x86_64-pc-windows-gnu` only with a stub mingw gcc on PATH
(`docs/notes/2026-12-17-windows-support.md:76-82`), with every runtime claim
explicitly unverified (`:4-5`, gate list `:93-105`).

Cross-cutting audits (details in §6): settings keys **24 applied / 14
stored-only of 38**; protocol **14 of 15 ClientMsg variants sent** (`art`
defined, never sent), **7 of 7 ServerMsg variants handled**; media-plan
branches all handled in the coordinator match, but two are unreachable from
this client (`Unresolvable`, server-fetch producer).

---

## 1. Install and update — GUIDE.md:21-90

| Feature | Flutter cite | Rust status | Rust cite | Severity |
|---|---|---|---|---|
| Linux tarball, run `starsync` | GUIDE.md:28-31 | implemented | `scripts/package-linux.sh`; `docs/ROADMAP.md:37-39` | — |
| Windows zip with bundled libmpv | GUIDE.md:32-33 | partial (script + stage-only verified; full .exe build blocked on this box) | `scripts/package-windows.sh`; notes 2026-12-17:82-91 | visible-gap |
| App adds itself + icon to launcher at start (Wayland icon) | GUIDE.md:30-31; `platform/desktop_entry.dart:20-32` | absent (static desktop entry ships in the tarball instead) | no runtime installer found in `src/platform/` (grep `desktop_entry/.desktop` = none) | visible-gap |
| Data folder paths (Linux/Windows) | GUIDE.md:80-84 | implemented | `src/platform/paths.rs` (consolidated `fc0f747`) | — |
| Migration from pre-1.2 `watch_together` data | GUIDE.md:86-90; `platform/data_migration.dart:44-68` | absent | grep `migrat/watch_together` in `src/` = none | visible-gap (upgraders only) |
| Signed updater, band, What's new, channels | GUIDE.md:38-73 | deferred-by-design | Updates page honestly toasts "Updates aren't available in this build" (`src/view/settings.rs:734-747`) | deferred |
| `SYNC_RELAY_HWDEC` override mentioned here | GUIDE.md:620-622 (Settings) | implemented | `src/state/settings.rs:672` | — |

## 2. Your server, Invite and Join — GUIDE.md:92-159

The embedded always-on own server (`session/your_server.dart:45-51,87-111`)
is **deferred-by-design** (AGENTS.md:62-63). Everything below that depends on
it is therefore classified deferred, but the *observable* GUIDE behaviours
differ and are listed so the deviation is explicit.

| Feature | Flutter cite | Rust status | Rust cite | Severity |
|---|---|---|---|---|
| App always runs own server; alone = full plain player | GUIDE.md:94-97 | absent by design (no embedded host; alone = library only) | `src/state/mod.rs:2026-2040`; `src/view/party.rs:357-361` | deferred |
| Invite opens server on port+password, copies link, crown = host | GUIDE.md:101-112 | partial substitute: connected → copies the *joined* server's link; not connected → opens Join popover + toast | `src/state/mod.rs:2031-2066`; `invite_button` `src/view/party.rs:362-374` | visible-gap (behaviour differs; hosting deferred) |
| Internet address via ipify, else LAN; Other addresses picker; Stop sharing | GUIDE.md:114-127; `session/public_address.dart:14-15` | absent (no public-IP lookup; tied to embedded hosting) | grep `ipify/Other addresses` in `src/` = none | deferred |
| Join by clicking `starsync://` link; confirm card w/ version + watchers; Not now suppresses | GUIDE.md:135-141 | implemented | `src/view/join.rs:301` (`offer_card`); `src/state/mod.rs:1709` (`offer_invite`) | — |
| Clipboard invite looked at only on focus, never saved/logged | GUIDE.md:139-140 | implemented | clipboard offers slice `43af51b`; focus-gated check `src/main.rs:2144` test | — |
| Join a friend popover: recents ≤6 w/ live health (online/offline/needs-update), × forget, paste invite/address+password | GUIDE.md:143-146 | implemented | `src/view/join.rs:59-128`; home-name/address split `src/state/mod.rs:1934` | — |
| Version gate before connecting; message names who must update | GUIDE.md:148-150 | implemented (offer-to-update part deferred with updater) | `src/sync/connection.rs:119-123` | — |
| First join with no name: "Wait, what do we call you?" + picture + colour | GUIDE.md:151-152; `shell/profile_card.dart:84,164` | absent (name silently defaults env → stored → typed → `"Rune"`) | `src/state/mod.rs:1856-1871` (`profile_name`) | visible-gap |
| Leave returns to your server as you left it | GUIDE.md:154-156 | partial (leave → alone/library; no own server to return to) | `State::leave_session`; `docs/ROADMAP.md` d3662ac note | deferred-adjacent |
| Host streams own files to everyone; nothing stored elsewhere | GUIDE.md:158-159 | implemented member-side (relay source) | `src/media/relay_source.rs`; coordinator serving start `src/sync/coordinator.rs:838-855` | — |

## 3. The window — GUIDE.md:161-242

| Feature | Flutter cite | Rust status | Rust cite | Severity |
|---|---|---|---|---|
| Strip: own avatar card (click picture=crop editor, click name=rename, colour swatches + Custom drag/hex) | GUIDE.md:165-172 | partial: editing lives in Settings→Party You panel (picture pick, name, swatches, Custom hex field); no crop editor; no drag colour picker | `src/view/settings_party.rs:46,136-140`; `src/state/mod.rs:4576` (scale param, no crop UI found); contrast for names: raw colour in chat (`src/view/chat.rs:24-27`), avatar-initial contrast only (`src/view/party.rs:109-111`) | visible-gap |
| Tabs Library / Schedule / Settings | GUIDE.md:173; `shell/party_strip.dart:24-30` | partial (Schedule deferred) | `src/state/mod.rs:153-157` (Library, Settings only) | deferred (Schedule) |
| Party avatars w/ BRB/AFK/Out badges, loading (white) / reconnecting (amber) ring, crown, tower | GUIDE.md:174-182 | implemented | `src/view/party.rs:165` (`avatar_el`), `:440-461`, strip `:502-581` | — |
| Server name + "3 watching · 1 BRB", click → member list | GUIDE.md:180-182 | partial: label reads `ready x/y`, not "N watching · M BRB"; not clickable; **no member-list panel exists** | `src/view/party.rs:553-580`; grep `member-list` = none | MVP-blocking for this GUIDE behaviour |
| Empty strip space drags window | GUIDE.md:184 | implemented | `src/view/party.rs:471` (`.window_drag()`) | — |
| People cards on hover (and click pins), tinted, w/ version + what-they-pass-on + Wait/Don't wait/Nudge/Out | GUIDE.md:186-191; `shell/person_card.dart` | partial: click-pinned popover exists with all actions + tint + version + passing fact; hover-to-open not found (press only); rich popup = deferred extra | `src/view/party.rs:736-986`, actions `:867-938`; avatar press `:531` | visible-gap (hover) |
| Member list: server+version (amber if different), source line, per-person rows + ⋮ menu | GUIDE.md:193-196; `shell/delivery_line.dart` | absent (person popover is the only per-member surface; delivery detail explicitly not ported) | `src/view/party.rs:826-827` comment | MVP-blocking (with row above) |
| Player fills window; mini player: drag+snap corner, double-click/⤢ expand, × closes + sets Out | GUIDE.md:198-200 | implemented (snap/drag/expand; close-sets-out via coordinator `set_out_self`) | `src/view/mini_player.rs`; `src/state/mod.rs:1353-1367` | — (chat-closed mini displacement = in fix slice) |
| F / double-click fullscreen; party avatars + window buttons top-right in fullscreen; Esc leaves | GUIDE.md:201-203 | partial: F + Esc implemented; double-click missing on main; fullscreen party row absent | F/Esc `src/main.rs:680-722,823-826`; no `fullscreen-party` found | double-click = in fix slice; party row = visible-gap |
| Bottom pill: waiting/paused-by/error w/ keys, Retry/Cancel; "Paused · waiting…"; subs lift over pill | GUIDE.md:205-212 | partial: status pill w/ elided text implemented; Retry/Cancel buttons in pill not found; sub-lift implemented for pill/lift setting | `src/view/session.rs:1411-1444`; sub-pos `src/state/mod.rs:4275-4302` | visible-gap |
| Waiting display: pill / centre card / fading card (setting) | GUIDE.md:210-212 | partial: pill only; `waitDisplay` stored, never rendered differently | grep `wait_display` = settings store + settings page only (`src/state/settings.rs:721-722`) | visible-gap |
| Chat & activity panel (right, Tab), select-to-copy, right-click Copy message / Copy link / Open in browser, Activity toggle w/ structured feed | GUIDE.md:214-218 | partial: chat panel exists; notices appended as muted text lines (no Activity toggle, no icons/timestamps, no copy/open actions, no hover person card) | `src/view/chat.rs:16-116`; grep `Copy message` = none | Activity/copy = in fix slice (activity) / visible-gap (copy) |
| Quick chat: Enter opens, shares draft, auto-close after idle typing pause | GUIDE.md:220-223 | implemented except idle auto-close UNVERIFIED | `src/state/mod.rs:2589-2607`; `src/view/session.rs:2350-2373` (shared `chat_draft`) | polish |
| Pop-ups bottom-left w/ picture; none/silent when alone | GUIDE.md:225-229 | implemented (incl. alone suppression) | `src/state/notify.rs:413` (`alone && social` gate), toasts via leaf-ui | — (windowed unverified, §7e) |
| Danmaku notify style + look + preview | GUIDE.md:231-236 | deferred-by-design | `danmakuStyle` preserved opaque (`src/state/settings.rs:155-157`); no renderer | deferred |
| Out/AFK: only chat/nudge/starting-now/Up-next (joins/leaves opt-in); desktop notifications when background/minimised, click raises window/chat | GUIDE.md:238-242 | partial: in-app gating by presence implemented; **desktop notifications absent** (no sink wired) | `src/state/notify.rs:394` | visible-gap |

## 4. Watching together — GUIDE.md:244-298

Core sync is the strongest area: coordinator is a tested port
(`src/sync/coordinator.rs`, ~4300 lines incl. tests).

| Feature | Flutter cite | Rust status | Rust cite | Severity |
|---|---|---|---|---|
| Space play/pause for everyone; new video waits for one Play; group waits for loading member | GUIDE.md:252-255 | implemented (key-eating when a control has focus = known bug on main) | Space `src/main.rs:730-734`; key race = findings #5 (`docs/notes/...:146-149`) | in fix slice (diff started: `playback_preview`, `keyboard_focus_only`) |
| Hold Space ≈0.5 s = BRB ("Keep holding: BRB" pill fill); Space back resumes prior play state | GUIDE.md:256-258 | implemented (hold fill text UNVERIFIED — grep `Keep holding` = none; pill shows hold state via `space_gesture`) | `core/src/space_gesture.rs`; `src/state/mod.rs:2530` | polish / UNVERIFIED wording |
| While someone BRB: tap = BRB too/back; hold 2 s = continue without; hold times configurable | GUIDE.md:259-262 | implemented | `brbHoldMs/continueHoldMs` applied (`core/src/space_gesture.rs` uses both); settings sliders `src/view/settings.rs:328-336` | — |
| Right-click-and-hold radial menu (↑BRB →skip ↓Out), release on pick | GUIDE.md:263-265; `shell/player_radial.dart` | absent as radial (deferred per brief); right-click opens the ⋯ menu instead (no BRB/Out rows) | secondary press `src/view/session.rs:2277-2295` (main); ⋯ contents `:1761-1869` | deferred (radial) — but note ⋯ substitution changes muscle memory |
| Wait for / Don't wait for from card | GUIDE.md:266-268 | implemented | `src/sync/coordinator.rs:1793-1821`; chips `src/view/party.rs:870-898` | — |
| Seeks/skips/chapter jumps move everyone | GUIDE.md:269 | implemented | coordinator seek/chapter paths; `src/main.rs:735-756` | — |
| Out: profile/row/radial/mini-×; stay in chat; **dimmed player + card (what others watch, where) + Join**; anyone can set anyone out; Space/Join rejoins at current moment, background load | GUIDE.md:273-279; `shell/out_card.dart:16-19,44-48` | partial: presence/set-out/join implemented; **OutScrim/OutCard absent from player** (grep = none) | `src/sync/coordinator.rs:1830-1864`; no out card in `src/view/session.rs` | MVP-blocking (visible behaviour) |
| AFK: 10 min no input while nothing plays; any input returns; minimised 10 min while playing → Out; none when alone | GUIDE.md:281-284 | partial: AFK tick + coordinator steps implemented; **minimised detection unwired** (only `on_focus` focused/unfocused is hooked; no minimise callback) | tick `src/state/mod.rs:4137-4152`; `AppSpec.on_focus` `src/main.rs:1377-1378`; `window_activity_at` exists (`mod.rs:4163`) but Minimised state unreachable windowed — UNVERIFIED at pin | visible-gap |
| Reconnect: keeps playing, "Connection unstable…/Reconnecting…", same member ≤10 min grace, kept Up-next/pass-on; "Bob is back (missed 1:42)"; Leave/close tell at once | GUIDE.md:288-294 | implemented (connection machine + resumed welcome; missed-time text = pill/presence text exists) | `src/sync/connection.rs`; `src/sync/coordinator.rs:573-589` | — (windowed drop test unverified) |
| Nudge: private poke + pop-up (+sound), taskbar attention when backgrounded | GUIDE.md:296-298 | partial: wire + pop-up + sound implemented; **taskbar attention absent** | send `src/sync/coordinator.rs:1896`; receive `:687-695`; grep `request_attention` = none | visible-gap |

## 5. What to watch — GUIDE.md:300-530

### 5a. Jellyfin — GUIDE.md:313-373

| Feature | Flutter cite | Rust status | Rust cite | Severity |
|---|---|---|---|---|
| Add server w/ Quick Connect (code + approve) or username/password; multiple servers, status, ★ default, sign-out revokes, expired → Reconnect | GUIDE.md:315-320 | implemented | flow `src/state/mod.rs:3239-3364`; rows/star `src/view/settings_party.rs:474-541`; revoke `src/state/mod.rs:3495-3521` | — |
| Library chips beside source switch | GUIDE.md:322 | absent | `jellyfin_body` header has server/search/refresh only (`src/view/library.rs:115-195`) | in fix slice (findings #5) |
| Continue row (one card/series, most-recent-first, 2-month drop-out) | GUIDE.md:322-324 | partial (row exists; 2-month rule + full merge UNVERIFIED — flagged in findings #5) | `src/view/library.rs:260-297`; `continue_items()` | in fix slice |
| Latest-in rows, one card/series ("S1E1"/"3 new"), **Show all** (newest first), re-uploads hidden + ⋮ toggle off | GUIDE.md:325-327 | partial: rows exist (first 3 views only); Show-all page absent; `hideReReleases` setting stored but never applied to filtering; no ⋮ menu | `src/view/library.rs:299-330` (`.take(3)`); grep `hide_re_releases` = settings only | MVP-blocking (Show all); toggle = visible-gap |
| Search, library grids (sort name/date/release/rating/random; Unwatched/Favorites filters), series pages w/ seasons + progress | GUIDE.md:327-330 | partial: search results exist; grids/sort/filter/series browse pages absent (details panel covers one item) | `src/view/library.rs:343-385`; grep `Show all/sort/filter` = client query plumbing only (`src/jellyfin/client.rs:431-456`) | in fix slice (show-all) / visible-gap (grids) |
| Click card → details right (Put it up · S1E3, mark watched/unwatched, remove from Continue, episode list); double-click card/episode puts up | GUIDE.md:332-334 | partial: details panel w/ Put-it-up/Add-to-queue/mark/seasons/episodes exists; **remove-from-Continue absent**; episode double-tap puts up; card double-click UNVERIFIED (click selects) | `src/view/details.rs:23-340`; double-tap `src/state/library.rs:42,662` | visible-gap |
| Right-click card: copy title, open in Jellyfin web, Add to queue/Play next, mark whole show/season (show asks first) | GUIDE.md:335-337 | absent (buttons in details panel substitute partially) | grep `Secondary` on cards = none; comment `src/view/details.rs:337-339` | visible-gap |
| Details completeness: genres, rating, season handling, episode thumbs | GUIDE.md:332-334 | partial: rating + official rating + seasons chips + episode thumbs present; genres not rendered (grep = none in details) | `src/view/details.rs:231-262,250-257` | in fix slice (findings #5) |
| Shared as ref only (server+item, never link/sign-in); pasted JF link converts when reachable, else plain link | GUIDE.md:339-342 | implemented | `swap_jellyfin` `src/sync/coordinator.rs:2068-2076`; link→ref at swap `:2610` | — |
| Own-account play + Jellyfin progress; watched semantics (present-while-playing, peek/skip/out don't count, re-open keeps watched) | GUIDE.md:346-351 | implemented | progress reporter `src/jellyfin/progress.rs`; sink `src/sync/session_sink.rs:304,521-529` | — |
| No-account friends via putter's relay ("via server"); server-fetch on own/dedicated server w/ own login | GUIDE.md:352-357 | partial: viewer fallbacks implemented (own → origin link → `/j/` → member `/r/`, `session_sink.rs:409-422,909-921`); putter-feeds-viewers for Jellyfin origins UNVERIFIED from skimmed sources (coordinator header caveats `src/sync/coordinator.rs:28-37`; serving start only wired for OwnFile/OwnLink `:838-855`) | see §6 media-plan audit | visible-gap / UNVERIFIED |
| Blocked message "No Jellyfin account here for …" + link-account button; plays once signed in | GUIDE.md:358-360 | implemented message; auto-play on sign-in via blocked-sig retry | `src/sync/session_sink.rs:290-294,1658`; sig logic `coordinator.rs:873-906` | — |
| ⏮/⏭ + `<`/`>` + Shift+P/N episodes; Next-episode float (ending/last 90 s); auto-next w/ 10 s cancellable countdown; server-watchers can't put next up | GUIDE.md:362-369 | implemented (buttons, keys, end card w/ countdown+Cancel; eligibility in coordinator auto logic) | `src/state/player.rs:565-593`; keys `src/main.rs:779-784`; auto `coordinator.rs:2379` | — |
| Per-series track memory + closest-match pick (language→title→codec/channels), personal only | GUIDE.md:371-373 | implemented | `src/jellyfin/track_prefs.rs`; applied `session_sink.rs:37,318,540` | — |
| Sidecar (external) JF subtitles | sampled | absent for Jellyfin items (embedded only); file sidecars pair+mpv-auto | grep `sidecar` = files only (`src/files/scanner.rs:158-159`) | visible-gap (also Flutter ROADMAP epic remainder) |

Note: Flutter ROADMAP "Epic: Jellyfin" (`docs/ROADMAP.md:414-419`) says
sidecars are the *remaining* Jellyfin work in Flutter too — so this gap is
shared, not a parity loss. Recorded for completeness.

### 5b. Links and yt-dlp — GUIDE.md:375-417

| Feature | Flutter cite | Rust status | Rust cite | Severity |
|---|---|---|---|---|
| Paste http(s) page/file; preview card (title, uploader, length, thumbnail; else file name) | GUIDE.md:377-380; `shell/library_link.dart:125-143,252-256` | partial: field + note + recents exist; **no preview card, no thumbnail, no uploader/length line** | `src/view/library.rs:446-546` | visible-gap |
| Last 12 links listed | GUIDE.md:380 | implemented (cap constant; rows w/ remove) | `src/view/library.rs:504-543`; `RecentLink` `src/state/settings.rs:57-64` | — |
| Unopenable link says why; goes up only via "Put it up anyway" | GUIDE.md:382-385; `library_link.dart:400,511-513,723` | absent (no probe gate on Open; errors surface later as player errors) | `open_link_from_library` `src/state/library.rs:804` (no anyway path found) | visible-gap |
| "X can't play this: <reason>", nobody waits | GUIDE.md:383-385 | implemented | `src/state/notify.rs:368`; status text `src/state/player.rs:762,919` | — |
| Modes: Through me (default) / Everyone fetches it / Server fetches it (picker, "Other ways") | GUIDE.md:387-396; `library_link.dart:333-348,755-768` | partial: through-me vs direct decided by alone/live only; **no picker — Everyone-fetches and Server-fetches unreachable from Rust UI** (error text even tells users to "Choose 'Everyone fetches it'", `src/state/queue.rs:554` — a choice the UI never offers) | `core/src/media_plan.rs:157-168` (`link_swap_decision`); `src/state/mod.rs:2701-2708` | MVP-blocking (mode choice) |
| yt-dlp self-downloaded, checksum-verified, updated daily; version + **Update now** in Settings | GUIDE.md:402-406 | partial/stub: system `yt-dlp` from PATH only (`which`); Update-now button toasts the probe result, downloads nothing | `src/media/ytdlp.rs:224`; `src/state/mod.rs:1063`; button comment `src/state/mod.rs:724`, UI `src/view/settings_party.rs:768` | MVP-blocking on clean machines |
| Cookies From browser… / From a file… (txt + extension JSON, all sites kept), local-only, used-message in errors (D11) | GUIDE.md:408-417 | implemented (file + browser w/ profile pick; passed to resolver) | `src/state/mod.rs:1518,3541-3556,3802`; summary `:4798` | error-text detail UNVERIFIED |

### 5c. Live streams — GUIDE.md:419-442

| Feature | Flutter cite | Rust status | Rust cite | Severity |
|---|---|---|---|---|
| Always up as direct link everyone opens; LIVE where time was; no chapters/skips | GUIDE.md:425-428 | implemented | live routing direct (`media_plan.rs:162-168`); LIVE label `src/view/session.rs:1277-1287`; chapters gated `!live` `:739` | — |
| Rewindable window timeline (click/drag/arrows), behind-live readout ("−2:30"), Go live | GUIDE.md:429-432 | implemented (headless-tested) | Go-live button `src/view/session.rs:792-794`; tests `src/main.rs:3686-3729` | — (real-CDN windowed unverified) |
| Pause shared; resume behind live; >retained → oldest common; can't-rewind → back at live note | GUIDE.md:433-437 | implemented in coordinator/sink logic (ports) | `src/sync/coordinator.rs:1594-1650`; `core/src/live_follow.rs`, `live_window.rs` | — (windowed unverified) |
| BRB/wait rules only when rewindable; stream end → Up next first item; not watched-tracked | GUIDE.md:438-442 | implemented (core ports exist; end-advance via queue performer) | `core/src/live_follow.rs`; coordinator whats-next | — |

### 5d. Files — GUIDE.md:444-467

| Feature | Flutter cite | Rust status | Rust cite | Severity |
|---|---|---|---|---|
| Own folders Library view (all + per-folder) + Browse any file; add folders | GUIDE.md:446-448 | implemented (folder add, sidebar/chips, browse button) | `src/view/library.rs:631-1106`; `src/state/files.rs:410` | — |
| Name/folder grouping (show across folders, Extras, "(Season 3 - Alicization)" season+name) | GUIDE.md:450-453 | implemented (Extras section exists) | `src/view/library.rs:1552,1708-1711`; `core/src/library.rs` grouping | — |
| AniList proper name/cover/banner for shows | GUIDE.md:453-454 | absent (title = parsed display name) | `src/files/store.rs:36` ("L2/AniList is deferred") | deferred-adjacent (AniList deferred) |
| Show page seasons/episodes; next-after-last-watched button; missing-range note + skip-to prompt | GUIDE.md:454-457 | implemented (show page, gap rows w/ skip-to text) | `src/view/library.rs:1569-1593,1506-1728` | — |
| Episode put up continues with next at end | GUIDE.md:457 | implemented | `src/state/queue.rs:600-687` (continuation resolve + skipped-range note) | — |
| **Wrong show?** (search AniList, pin show/folder) + **Episode numbers…** corrections, survive rescans | GUIDE.md:459-462 | absent | `src/view/library.rs:551-554` flagged deviation ("AniList matching/corrections deferred") | visible-gap (Episode-numbers part separable from AniList) |
| Others stream from your disk via server relay; watch remembered locally like Jellyfin | GUIDE.md:464-467 | implemented | relay source `src/media/relay_source.rs`; watch store `src/files/store.rs:2-8,106-138` | — |
| Double-click/tap = play; right-click menu | GUIDE.md:332-337 (general cards) | partial: tap opens details panel instead of playing | flagged deviation `src/view/library.rs:550-554` | visible-gap |

### 5e. Up next — GUIDE.md:469-498

| Feature | Flutter cite | Rust status | Rust cite | Severity |
|---|---|---|---|---|
| Add to queue / Play next from Link page, JF card/episode right-click, Files video, recent link, Schedule episode | GUIDE.md:471-474 | partial: details panel + files + queue-panel add exist; **Link-page Add-to-queue button absent** (only Open); card right-click absent; Schedule deferred | `src/view/library.rs:446-483` (Open only); `add_link_to_queue` exists `src/state/queue.rs:342` but wired from queue panel, not Link page | visible-gap |
| Shared queue, anyone can change, items survive leaving | GUIDE.md:474-475 | implemented (server state `queue[]` w/ `by`) | protocol `core/src/protocol.rs` QueueItem; coordinator queue ops `:2431-2627` | — |
| Top-bar Up-next preview on hover (who/length/ready); ⏭ play now; click opens queue | GUIDE.md:477-479 | partial: chip + ⏭ + panel exist; hover preview absent | `src/view/session.rs:592-685` | visible-gap (smaller) |
| Queue panel: drag-reorder rows; hover ▶/×; right-click row more | GUIDE.md:481-482 | partial (self-flagged): up/down move buttons instead of drag; actions always visible; no row right-click | `src/view/queue_panel.rs:7-14` header | visible-gap |
| Add via Ctrl+V while open, + Add link, drop link/video on panel | GUIDE.md:483-484 | partial: +Add link + Open-file flows wired; **Ctrl+V/drop adding not wired** (panel copy still promises it) | `src/view/queue_panel.rs:270` text vs `:7-14` deviation note | visible-gap |
| Last-10s countdown on every screen; starts at end; Cancel/pause/seek-back stops; `>`/Shift+N instant | GUIDE.md:486-488 | implemented | countdown `src/state/player.rs:360-369`; end card `src/view/session.rs:1477-1490`; cancel `coordinator.rs:2473-2488` | — |
| "Continues with" row (greyed, plays only when Up next empty) + Clear | GUIDE.md:489-490 | implemented | `src/view/queue_panel.rs:157-200` (`continues_row`); clear `coordinator.rs:2481` | — |
| Further-episodes rows under the continuation | implied panel (Dart queue_ui) | absent (flagged) | `src/view/queue_panel.rs:10-12` ("need a seasons/episodes fetch the adjacent job doesn't do yet") | visible-gap |
| Next item preloaded (first seconds ready); owner-gone item skipped w/ note; server-restart restore | GUIDE.md:492-498 | partial: restore/advance logic in coordinator; **preload/warm-start absent** (only a comment that it's an app concern) | `src/sync/coordinator.rs:775`; grep `preload` = none in app | visible-gap |

### 5f. Where the video comes from — GUIDE.md:500-510

| Feature | Flutter cite | Rust status | Rust cite | Severity |
|---|---|---|---|---|
| Member-list top source line: who passes / server fetch / everyone-direct / everyone-JF | GUIDE.md:502-504 | absent (no member list; only coarse "Passing on X" fact in person popover) | `src/view/party.rs:826-855` | MVP-blocking (same surface as §3 member list) |
| Rate vs need display; amber slow/dropped ("Bob's connection dropped — playing what the server has (2 min)"), red gone; source told once if upload too slow | GUIDE.md:504-508 | absent (`rate/need` parsed in protocol but never rendered; no slow-tell) | grep `too slow/rate.*need` in `src/view` = none | visible-gap |
| Per-member buffer dot (green/amber/red) | GUIDE.md:508-510 | absent | grep `buffer.*dot` = none | visible-gap |

### 5g. Schedule — GUIDE.md:512-530

Deferred-by-design in full (AniList columns, JF matching, AnimeFlow
statuses/requests). Rust: no Schedule tab (`src/state/mod.rs:150-157`),
`animeFlowAddress` stored only (§6). Listed in §8, not scored.

## 6. Cross-cutting audits

### 6.1 Keyboard — GUIDE.md:637-680 vs Dart handlers

Dart sources: `widgets/app_keys.dart:86-125` (Space/Tab global, Space never
presses focused button `:10-18`, Ctrl+Shift+B `:99`), `shell/session_player.dart:354-482`
(player keys, 350 ms debounce `:392`, Ctrl+0–6 `:396-399`, Ctrl+R `:403`,
`>`/`<`/Shift+N/P `:408-421`, PgUp/PgDn `:422-424`, Shift+S `:428`, Shift+→
`:434`, arrows volume `:439-442`, M `:443`, seek `:449-458`, Esc chain
`:459-475`, F `:475`; early-key claim for taken keys `:328-349`),
`session/space_key.dart:38-107` (SpaceGesture wiring), Jellyfin
back/search `jellyfin/browser.dart:25`. Rust: `on_key` `src/main.rs:607-832`,
Space key-up `src/view/session.rs:81`, screenshot claim `main.rs:613-626`.

| Binding (GUIDE) | Rust on main | Notes |
|---|---|---|
| Space play/pause + hold BRB/continue/back | implemented* | *broken when a button/slider has focus (findings #5); fix diff adds `playback_preview` claiming keys before focus nav + Space consumed outside session |
| Hold Space while BRB (continue w/o) | implemented | `space_gesture` + coordinator `:2127-2132` |
| Right button on video = BRB/skip/Out menu | partial | opens ⋯ menu (Change/Copy/Shot/Reload/Skip1:30/Chapters/Leave) — radial deferred (§8) |
| ←/→ seek ±10 s | implemented | `main.rs:739-746` |
| ↑/↓ volume; wheel volume | ↑/↓ implemented; **wheel missing on main** | wheel = in fix diff (`video_wheel`, WheelSteps 50 pt) |
| M mute | implemented | `main.rs:815-822` (+ speaker click) |
| Shift+→ skip 1:30 | implemented | `main.rs:735-738` |
| PgUp/PgDn chapters | implemented | `main.rs:749-756` (note Dart `stepChapter(+1)` on PgUp — matches) |
| F fullscreen | implemented | double-click also toggles in Dart; Rust double-click = in fix diff |
| Enter quick chat | implemented | `main.rs:763-771` (only when box actually opens; out-of-session returns false) |
| Tab chat anywhere in server | implemented* | same focus-eating caveat on main; preview claim in fix diff |
| Ctrl+R reload | implemented | `main.rs:773-776`; also re-resolves (`player.rs:662`) |
| S area screenshot (drag/click, T subs, Esc) / Shift+S whole | implemented | `main.rs:632-645`; T/Esc in shot claim `:613-626` |
| `>` or Shift+N next; `<` or Shift+P prev episode | implemented | `main.rs:779-784` |
| Ctrl+1…6 shaders / Ctrl+0 off | implemented | `main.rs:796-814` |
| Esc chain (menu→panel→chat→fullscreen→shrink→ask to leave) | implemented | `main.rs:680-722` (+ join/person/quick-chat steps) |
| Ctrl+, Settings (last page) | implemented | `main.rs:648-653` |
| Ctrl+V open pasted link/file/invite (outside text field) | **missing** | still advertised in Rust's own shortcuts panel (`src/view/settings_party.rs:929`) |
| Ctrl+Shift+B mark problem | implemented | `main.rs:654-660` |
| `/` or Ctrl+F library search | implemented | `main.rs:661-679` |
| Esc clear search then back (library) | partial/UNVERIFIED | no library-Esc branch in `on_key` (Esc falls through when player mode = None); clear button exists (`src/view/library.rs:347-360`); no browse back-stack exists to pop |
| Backspace / Alt+← back | **missing** | grep `Key::Backspace` = none; also advertised in shortcuts panel tail (`settings_party.rs:933-936`) |

Score note: logic coverage is high; the windowed focus-eating defect
(findings #5) is what drags the effective score to 0.70 on main.

### 6.2 Settings audit — Dart `settings.dart:23-62` (38 keys) vs Rust store

Dart key constants (`apps/desktop/lib/src/state/settings.dart:23-62`): 38
keys. Rust `core/src/settings_schema.rs` owns vocabularies/defaults; app
store `src/state/settings.rs` persists all 38 (parse `:354-459`, write
`:1061-1101`) plus Rust-side extras (`hostPort/hostSecret` from Dart
connect-prefs, `profileColor/avatarPng`, `ytdlpCookies*`, `seenInvite`).

**Applied (24):** hwdecMode, hwdecCustom, shaderPreset, shaderQuality,
customShaders, avatarShape, badgeStyle, avatarRow (via `overlap_avatars()`,
consumed `src/view/party.rs:511`), brbHoldMs, continueHoldMs, autoAdvance,
timeDisplay (as `time_remaining`, click-toggle `src/state/player.rs:723-726`),
progressLine, soundVolume, soundsOff (via `sound_on()`, consumed
`src/state/sfx.rs:957`), soundPreset, soundPresetFor, chatPopups
(`src/state/notify.rs`), notifyPeople (`NotifyPrefs` path), shareDiagnostics,
screenResVideo, liftSubtitles, subScale, playerVolume (startup volume).

**Stored-only / deferred-effect (14):** mpvControls (legacy migration input
only, by design), controlsSkin (Standard deferred — value ignored, Minimal
always; `src/state/settings.rs:263`), controlsSize (`ControlsSize::scale()`
never called in `src/`), hiddenControls (no view reads it outside its own
settings row), hideReReleases (no library filtering use), waitDisplay
(pill-only rendering), notifyStyle (Danmaku deferred), danmakuStyle (opaque
preserved string), welcomeDismissed (no welcome band UI; setter
`settings.rs:857` has no view), whatsNewSeen, whatsNewNotes (no What's-new
UI — updater deferred), updateChannel + configAddress (validated/stored;
only feed the "isn't available" toast, §1), animeFlowAddress (Schedule
deferred). **24 + 14 = 38, all keys present.**

Schema versioning: Dart migrates Hive layouts v1→v5
(`state/settings_schema.dart:16-52`); Rust ignores `schemaVersion`
(`settings.rs:364`) and reads current keys directly, handling the one
legacy flag (`mpvControls`) — old dropped keys are naturally absent. No
downgrade guard equivalent; acceptable divergence, noted.

Settings pages: six exist (`src/view/settings.rs:340,680,752` player/updates;
`src/view/settings_party.rs:299,315,878,1104` party/notifications/library/
help). Player page matches GUIDE.md:611 rows; Updates page is an honest stub
(§1). The player panel ⚙ covers Sound / Subtitles & audio / Picture folds
only — Dart also has Over-the-video and Controls folds + per-section
"All settings" links (GUIDE.md:628-635; `src/view/session.rs:2059-2133`).

### 6.3 Protocol audit — Dart `packages/core/lib/src/protocol.dart` vs `core/src/protocol.rs`

Client→server `t` values in Dart: hello (`:484`), play/pause (`:794`),
presence (`:769`), continue (`:811`), seek (`:862`), swap (`:903`), report
(`:954`), ping (`:1011`), chat (`:1037`), bye (`:823`), nudge (`:832`),
profile (`:1057`), art (`:1082`), queue (`queue.dart`, ops add/move/remove/
play/skip/cancel). Rust `ClientMsg` (`core/src/protocol.rs:945-975`) mirrors
all 15 variants. Send sites in `src/sync/coordinator.rs`: Play/Pause
`:1506-1508,2127-2128`, Presence many, Continue `:1821,2132`, Seek
`:1330,1352,1637`, Swap `:1961-2094,2565`, Report `:1446,1465`, Ping `:1323`,
Chat `:1787`, Bye `:2117`, Nudge `:1896`, Profile `:1771`, Queue add
`:2431-2476`, play `:2515`, remove `:2627`, skip `:2521`, cancel
`:2475-2477` (also wired to UI: `src/state/player.rs:575`,
`src/view/session.rs:674`).

- **Unused on wire (1): `ClientMsg::Art`** — variant defined
  (`core/src/protocol.rs:973`) but never constructed in `src/`. Dart sends
  media poster/banner art at swap (`session/session_coordinator.dart:1577,1604-1629`
  via `sync/sync_client.dart:345-347`). Rust *receives* art
  (`src/state/player.rs:128-141`) so Flutter/Dart peers' art displays, but
  Rust swaps never upload art → other members see no cover for Rust-put media.
- Server→client: Dart welcome/state/pong/feed/chat/nudge/err. Rust handles
  all 7 (`src/sync/coordinator.rs:573-698`). `SyncEvent` (`t:'event'`,
  `protocol.dart:1481-1497`) has **no sender or consumer anywhere in Dart
  app/core** (grep = definition only) — internal engine type, Rust absence
  is not a wire gap (role UNVERIFIED beyond that negative evidence).
- ErrCode: 9 variants both sides (`protocol.dart` enum; `core/src/protocol.rs:982-1000`).
- Caps (`hello.caps`): Rust hardcodes `source:true, resolve:true,
  jellyfin:false` (`src/sync/connection.rs:464-468`) and coordinator
  `can_resolve_pages=true` (`coordinator.rs:369`) regardless of actual
  yt-dlp presence or linked Jellyfin accounts. Consequences: `caps.jellyfin`
  never advertised by Rust members; `Unresolvable` branch unreachable (§6.4).

Proto version: client speaks proto 17 to the hosted Dart server unchanged
(AGENTS.md:61-63); fixtures pinned from the real server (`docs/ROADMAP.md:18`).

### 6.4 Media-plan audit — Dart `session/media_plan.dart:67-230` vs `core/src/media_plan.rs`

`ViewerSource` (`core/src/media_plan.rs:173-218`) mirrors Dart `SourcePlan`
(own file, own link, direct, relayed incl. server-fetch flag, Jellyfin
own/server-login/member-relay/origin, server file, unresolvable, none).
Every variant is handled in the coordinator's open match
(`src/sync/coordinator.rs:912-961`): Direct/ServerFile/OwnLink → open URL;
OwnFile → open path; Relayed !waiting → open, waiting → pending note;
Jellyfin → sink resolve (own account) or `/j/`/`/r/` URL or blocked note
(`:864-947`); Unresolvable → note; None → pending note. Serving start/stop
follows OwnFile/OwnLink plans (`:838-855`).

Reachability from a Rust client today:

| Branch | Reachable? |
|---|---|
| Own file (relay swap) | yes — file swaps always relay (`media_plan.rs:153-155`) |
| Own link "through me" | yes when others present; alone/live → Direct (`:162-168`) |
| Direct link (alone/live) | yes |
| Member relay `/r/` (viewer) | yes |
| Jellyfin own account | yes (`session_sink.rs:881-909`) |
| Jellyfin server login `/j/` | yes as fallback (`session_sink.rs:415-422,909-921`) — requires Dart server w/ own JF login |
| Jellyfin member relay `/r/` (viewer fallback) | yes; putter-feeding-JF-bytes path UNVERIFIED (§5a) |
| Server-fetch relay (producer side) | **no** — viewer branch exists; no Rust UI choice produces `fetch` swaps (§5b) |
| Server file `/m/` | branch yes; reachable only against a Dart server hosting a file (dedicated `--media` / Dart own-server) — UNVERIFIED windowed |
| Unresolvable | **no** — `caps.resolve` hardcoded true (§6.3); page links go to the resolver and fail there instead |
| NoSource | yes (pending note) |

## 7. The player, screenshots, shaders, diagnostics (GUIDE.md:532-813 condensed)

| Feature | Flutter cite | Rust status | Rust cite | Severity |
|---|---|---|---|---|
| Bottom-left: play, prev/next episode, prev/next chapter, volume (150%, amber >100%), time click elapsed/total/remaining | GUIDE.md:537-540,549-552 | implemented (amber-over-100 UNVERIFIED in bar render) | `src/view/session.rs:690-900`; toggle `src/state/player.rs:723` | — |
| Bottom-right: Subtitles/Audio menus ("Japanese · E-AC3 2.0 · title"), ⚙ panel, chat, fullscreen | GUIDE.md:541-542 | implemented | track menu `session.rs:1871-1931`, label `:270-382` | — |
| Top bar: cover/title/episode, right-click copy title/link + open browser/Jellyfin, Up next, ⋯, back-to-library | GUIDE.md:543-547 | partial: cover/title/episode + Up-next chip + ⋯ + collapse exist; **title right-click actions absent**; collapse button inert outside fullscreen (mini deferred note) | `src/view/session.rs:498-587` | visible-gap |
| ⋯ menu: Change video, copy link, screenshot, Reload, Skip 1:30, chapters, **Mark a problem**, leave server, hidden bar buttons | GUIDE.md:545-547 | partial: all but Mark-a-problem present (explicitly omitted, comment); hidden-buttons-in-⋯ absent (setting stored-only) | `src/view/session.rs:1761-1869` (`:1852`) | visible-gap |
| Minimal timeline: tint played, stripe undownloaded, chapter dots click-to-jump; thin line when hidden | GUIDE.md:554-560 | implemented | canvas `session.rs:942-1079`; dot jump `:1214`; progressLine setting applied | — |
| Standard design | GUIDE.md:554 | deferred-by-design | §8 | deferred |
| Controls hide after 3 s | GUIDE.md:562 | implemented in logic; **observed broken windowed** (never hides) — findings #5 | poll stamps `src/state/mod.rs` pointer activity; `docs/notes/...:176-178` | in fix slice |
| Skip OP/ED (JF segments → chapter names → Skip 1:30 >20 min), announce windows | GUIDE.md:564-572 | implemented (segments fetched `src/jellyfin/client.rs:709-724,1437-1438`; ranges core-ported) | `src/state/player.rs:307-353,438-453`; pill `session.rs:1446-1475` | — |
| Change video (⋯) → Library + mini, starts on watching series | GUIDE.md:574-575 | partial: swap bar toggles from player; mini-mode-on-switch + deep-link to series UNVERIFIED | `session.rs:1783-1786` (`swap_open` toggle) | visible-gap/UNVERIFIED |
| Screenshots S area / Shift+S whole; T subs; Esc; Pictures/Starsync naming; clipboard copy; re-crop preview click | GUIDE.md:579-586 | implemented (save + PNG clipboard copy verified in code; re-crop entry point exists via overlay) | `src/state/screenshots.rs:581`; keys `main.rs:632-645` | — |
| Anime4K presets Mode A/B/C/A+A/B+B/C+A HQ/Fast, custom .glsl files, Ctrl+1…6/0, persisted | GUIDE.md:590-599 | implemented (files vendored, missing-custom → shaders off) | `core/src/settings_schema.rs:439-625`; `src/state/mod.rs:38-69,4308-4310` | — |
| "Shaders do nothing on software fallback — app says so"; missing/failing shader pop-up + off | GUIDE.md:599-601 | partial: missing-custom handled; **software-fallback notice absent** (grep = none); mpv load-failure pop-up UNVERIFIED | — | visible-gap |
| Sharp video (screen-res render) + hwdec Auto/Off/Custom + `SYNC_RELAY_HWDEC` | GUIDE.md:611,620-622 | implemented | applied `src/state/settings.rs:18` uses (§6.2); sharp sizing fixed in 9b (`f205c52`) | — |
| Copy diagnostics (redacted), session log merged server-side, share toggle, Mark a problem (all three entries) | GUIDE.md:783-798 | implemented except ⋯-menu entry (§ above); sharing actually implemented though MVP-deferred | `src/state/diag.rs:2,618-694,915`; share gate `src/state/mod.rs:3630,3685` | — |
| Crash/freeze self-note (Windows system crash record from next start) | GUIDE.md:800-801 | partial/UNVERIFIED (on-disk log exists; Windows crash-record readback not found) | `src/state/diag.rs` | visible-gap (Windows) |

## 8. Platform state

- **Linux:** packaging complete in code/scripts (single-instance lock +
  Unix-socket forwarding `6b237d5`, desktop entry + hicolor icons + tarball
  `6ba98da`, `starsync://` scheme, clipboard offers `43af51b`). Runtime
  launcher self-install (§1) and legacy data migration (§1) absent.
- **Windows:** code complete on paper — paths resolver, `push_shared`
  export backend w/ handle-duplication discipline, loopback-TCP IPC,
  `reg.exe` scheme registration, package script (`docs/ROADMAP.md:45-48`;
  notes 2026-12-17 §What landed). Compile-verified only as
  `cargo check --target x86_64-pc-windows-gnu` **with a fake mingw gcc**
  (aws-lc-sys needs a real one); real `.exe` link blocked here (dlltool
  missing) — notes `:74-91`. Runtime-unverified list (notes `:93-105`):
  launch/SmartScreen, video via push_shared + hwdec readback, audio,
  seek/tracks/subs/fullscreen, invite-click handoff both running and cold,
  HKCU registration, screenshot/settings paths, stale port file. Also
  `%APPDATA%\Starsync` vs GUIDE's `%APPDATA%\foxyz\Starsync`
  (GUIDE.md:81) — paths differ from Flutter (intentional Rust-side change,
  flagged in notes `:13-14`).
- **Android:** gated, not missing MVP work. Upstream blank-render regression
  (good `43bdb657d`, bad `d38c5dbf1`/`f1e6c9abc`, issue #8604) per
  AGENTS.md:99-104; platform order puts Android last, after 1:1 desktop
  parity (AGENTS.md:10-11). No Android code claimed.

## 9. Separated lists

### (a) Genuinely missing MVP items
1. Member-list panel + delivery/source line + per-member buffer dots (§3, §5f).
2. Out scrim + out card in player (§4).
3. Link-mode picker (Everyone fetches / Server fetches unreachable) (§5b).
4. yt-dlp self-download/update (PATH-only dependency) (§5b).
5. Ctrl+V paste-open handoff + drop-anywhere + queue paste/drop (§6.1, §5e).
6. `ClientMsg::Art` never sent — no poster/banner art from Rust swaps (§6.3).
7. First-join name prompt (§2).
8. Jellyfin grids/sort/filter/series browse pages; remove-from-Continue (§5a) — show-all subset in fix slice.
9. Minimised→Out auto-presence unwired; desktop notifications absent; nudge taskbar attention absent (§3, §4).
10. Player-panel Over-the-video + Controls folds; ⋯ Mark-a-problem row; top-bar title right-click (§6.2, §7).
11. Avatar crop editor; chat name-colour contrast lightening (§3).
12. Legacy `watch_together` data migration; Linux runtime launcher install (§1).
13. Files Episode-numbers correction (§5d; Wrong-show is AniList-bound, deferred-adjacent).

### (b) Partial / stub items
- 14 stored-only settings keys (§6.2); Updates page honest stub (§1).
- Queue: move-buttons for drag, always-visible actions, no row menu/preview,
  placeholder `/i/` thumbs, no further-episodes rows, no preload (§5e).
- Chat: muted notice lines instead of Activity feed; no copy/open actions (§3).
- Person popover: click-only (hover UNVERIFIED/absent); caps.jellyfin never
  advertised (§6.3).
- Link page: no preview card/thumbnail, no Put-it-up-anyway, no Add-to-queue (§5b).
- Jellyfin cards: no right-click menus anywhere; double-click-card UNVERIFIED (§5a).
- Wait-display pill-only; hollow shortcuts-panel promises (Ctrl+V, Backspace) (§3, §6.1).
- Server label wording "ready x/y" vs GUIDE "N watching · M BRB" (§3).

### (c) Deferred-by-design extras (not gaps)
Danmaku rendering + style UI (GUIDE.md:231-236); Schedule/AniList/AnimeFlow
in full incl. Files AniList lookup and file `animeFlowAddress` effect;
Standard player design; signed updater + What's-new band + required-update
offers (Settings→Updates stores choices only); remote config; embedded
"your server" hosting + public-IP invite addressing + Stop sharing;
dedicated Rust server binary (hosted Dart server kept for MVP); rich
people-card popup beyond the basic popover (basic exists); SFX sample packs
(synth subset implemented instead); radial hold-menu (substituted by ⋯);
Android (upstream-gated). Also excluded as **not shipped in Flutter**:
ROADMAP backlog — screenshot frame-stepping, auto-skip OP/ED, tray,
folder-as-playlist, source-takeover relay, "Bob can't open — relay it?",
AniList account/browser, P2P (ROADMAP.md:213-423). Automatic diagnostics
sharing is listed deferred in AGENTS.md but is in fact implemented
(`src/state/diag.rs`) — ahead of MVP, not a gap.

### (d) In-fix-slice items (`feat/windowed-fixes-2`)
Scoped by findings addendum #2 (`docs/notes/2026-12-16-windowed-findings-1.md:144-218`).
Already merged in 9b and therefore **not** missing: fold clipping, bounded
scrolling, card elision + poster virtualization, URL bounds (`2c18840`,
`9b6b4b8`, `c396399`), faithful synth (`c396399`), centering/volume-thumb
(`f205c52`). In the branch's uncommitted diff today: playback keys win over
focused controls (`playback_preview`, `keyboard_focus_only`), video
double-click→fullscreen, wheel→volume (`video_primary_press`,
`video_wheel`). Scoped but **not yet in the diff**: seek-hover unstick +
time-label centering, fps pacing (poll wake is 250 ms in places:
`src/main.rs:428,562` — hypotheses unverified), chat-closed mini-player
displacement, Jellyfin chips/Show-all/Continue-merge/details completeness,
Chat/Activity structured panel, strip chat icon button, auto-hide repair.
These are counted as in-flight, not missing, in §(a) only where noted.

### (e) Owner-verification-only (implemented, never/weakly windowed-verified)
Per `docs/ROADMAP.md:120-135` gates + findings: real playback with sound
over a sustained movie-length session; fullscreen windowed; subtitle/audio
track switching live; shader rendering effect (and Windows shaders —
cf. Flutter P30); AFK/minimised timing against a real window; mini-player
drag under real pointer; reconnect/drop mid-session and source-drop relay
behaviour; live-stream follow against a real CDN; screenshot paste into a
third-party app; corner double-rounding on GNOME-Wayland (pin PR #7948 vs
app-side 12 pt clip); non-NVIDIA GPU export modifiers; perf at 1080p/4K
(CPU/GPU/RAM/VRAM) and the 1080p render-size cap policy; everything Windows
(§8); key-eating/auto-hide/hover fixes after they land. Areas with positive
owner evidence so far: real-server join (3 members), Jellyfin connection,
nvdec GPU-export path (`docs/notes/...:202-203` log analysis), handshake fix.

## Method / uncertainty notes
Every status above is from source inspection (no builds/launches per brief).
Where sources conflicted or a path couldn't be traced end-to-end (JF
putter-feeding-viewers, Esc-in-library-search, hwdec-cap advertisement
impact, Change-video mini + series deep-link, copy-diagnostics redaction
depth, Bilibili/YouTube resolver behaviour against real sites), the claim is
marked UNVERIFIED rather than guessed. GUIDE.md line numbers are the Flutter
citation of first resort; Dart file:line given where GUIDE is summary-only.

...[truncated 11005 chars]