# Flutter UI reference (owner screenshots, 2026-12-16)

Three screenshots from the released Flutter app, supplied as design
reference. Deltas vs the current Rune UI (session-UI slice) and where
they land in the queue (`docs/ROADMAP.md`):

## Library home (screenshot 1)

- App opens to **Library**, not a connect form. Top bar: tabs
  Library / Schedule / Settings; right side: **Join a friend**,
  **Invite**, window controls.
- Source segmented control: **Jellyfin | Link | Files**; filters
  (Home Videos and Photos / Movies / Shows); server selector with
  connection dot; search field; refresh.
- Rows: Continue (with progress), Latest per library, Show all.
- **Details panel** (right): banner art, title/meta, Play button
  (with episode label), watched-state actions, synopsis, episode
  list with watched ticks + click-to-play row.

Implication: the Rune shell restructures to library-first when the
Jellyfin/library slices land (queue 4–5). Current connect screen is
interim. Schedule tab is a deferred extra (still absent).

## Join a friend popover (screenshot 2)

- Card anchored from top bar: **Recent** list first — per server:
  lock icon, name, `host:port`, live health line
  (`online · N watching` / `checking…`), remove (×) and connect
  actions.
- **Address and Port are separate fields** (our home form has one
  address field — fidelity fix with the library-shell slice).
- Password (optional, masked), big Join button, footer: paste an
  invite link (address field accepts links) or address+password;
  "Your own server stays as it is."

Implication: recents need per-entry background `/health` status
(our recents store the triple without probing). Join-as-popover
over library replaces the standalone home screen.

## Session player — Minimal design (screenshot 3)

- Top bar persists over video: tabs left; server chip + watching
  count + chat + **Leave** right. Now-playing title/episode
  top-left (small); **NEXT chip** top-right (next episode + skip
  button), overflow menu, fullscreen corner button.
- Idle/paused overlay: poster bottom-left + large title/episode;
  center pill `Paused by you` (status announcements as pills).
- Bottom-left glass pill: play/pause, prev/next episode, chapter
  prev/next, volume slider. Bottom-right pill: subtitles, audio,
  settings gear, chat, fullscreen (badges = available track counts).
- Timeline is a **thin strip along the very bottom edge**: striped
  unbuffered region, chapter dots, elapsed left / remaining right
  (`-24:56`).

Implication: Minimal is the owner's daily player design in these
screenshots. Proposal (owner to confirm): make Minimal the primary
player chrome in the queue/Up Next + controls work, defer Standard
design. NEXT chip + announcements pill belong with the queue slice.
Chapters need a `mpv-session` chapter API (deferred in UI slice).
