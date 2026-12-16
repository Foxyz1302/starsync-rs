# UI fidelity audit (2026-12-16)

Read-only audit (no builds) comparing the current Rune UI against
the Flutter sources + owner screenshots. Full report during the
session: `/tmp/opencode/ui-audit/REPORT.md` (645 lines, 38 numbered
deltas D1–D38 with file:line citations). This note is the durable
summary; re-derive detail from the Flutter sources per slice.

## Headline structural delta

Flutter is a **persistent shell**: always-on 60px party strip, tab
bodies (Library/Schedule/Settings), player as a full/mini
(384×216 draggable) layer over the body. Rune today is an interim
two-screen app (connect form ↔ session screen). Most deltas
follow from that one difference.

## Delta groups

- **Window/titlebar:** no custom titlebar/drag/window-buttons yet;
  960×600 vs Flutter 1280×720 default; theme hard-coded dark,
  accent pinned blue idx 0.
- **Library home:** connect form vs Library-first (tabs, source
  segmented control, browse rows, 400px details panel ≥1000px).
- **Join popover:** standalone screen vs anchored 360px popover,
  separate Address + 72px Port, recents with live `/health` line
  (10s poll), forget ×, needs-update chip, busy/error states.
- **Minimal player:** transport-below-video card vs glass capsules
  + 36px timeline band flush over picture (90px bottom cluster);
  missing NowPlayingTitle/cover, NEXT chip, ⋯ menu, chapter/
  subtitle/audio/settings controls with badges, status pill, skip
  pills, idle poster-title card, player panel, quick-chat, toasts,
  mini player. Ours ships a raw debug status line as UI today.
- **Chat:** 300px vs 340px, inline rows vs avatar/name/time column,
  no Activity feed interleaving, no close/focus-restore contract.
- **Party strip:** 52px session-only text chips vs always-on 60px
  strip (avatar 48, animated tab underline, avatar stack ≤5,
  server label + watching count, chat badge, Join/Invite/Sharing
  split, window buttons). Person panel: inline block vs floating
  328px popover (actions already mirror Flutter).

## Motion

Flutter uses essentially one curve pair everywhere:
`fastEaseInToSlowEaseOut`, 320ms (fade-through 360ms with 35%
dead-time, popover scale-from-anchor 0.96, controls fade 150ms,
band collapse 120ms). Rune at pin `f1e6c9abc` proves
`Transition`+tween curves, `backdrop_blur(16)`, shadow/border,
`Tx::animated()` (via runebooru) — durations are matchable, the
exact curve and two-phase fade-through are not. Starsync uses
zero transitions today; q4/q6 slices introduce them per surface.

## Blockers / unknowns to spike early in q4/q6

1. Custom-paint primitives for timeline stripes, chapter dots,
   gradients, hold-fill — unverified at this pin; no app-proven
   canvas/gradient element API found in audit.
2. Backdrop blur over mpv `NativeSurface` — unproven.
3. Width layout-animation (chat/details slides) — unverified.
4. Flutter `ColorScheme` hexes are version-defaults and must be
   sampled from the running app, not assumed (mapping table in
   full report).

## Fix mapping

- q4 (Jellyfin + library shell): shell/strip/join/library
  (D1–D17, D33–D38).
- q6 (queue + Minimal player): Minimal + chat (D18–D32); mini
  player depends on q4's layer model; chapters need an
  `mpv-session` chapter API.
- Snap side-by-side verification per surface per slice (plan in
  full report §9).
