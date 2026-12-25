# Open in Starsync (browser extension)

Sends the current Bilibili video page to the **Starsync desktop app**
(the Rust/Rune port in this repo), where it lands on the same
confirmation card as a pasted or dropped link: *Put it up*, *Add to
queue*, *Play next*, or *Open in Link*. Nothing plays or queues
without that click.

Requires a Starsync desktop build with `starsync://` handling
(Linux or Windows release builds register the scheme handler on
first run; see the app's packaging notes).

## What it does

- Right-click a Bilibili page → **Open in Starsync** (context menu,
  shown only on `*.bilibili.com` and `b23.tv` pages), or click the
  toolbar button and then **Open in Starsync** in the popup.
- Right-click any Bilibili video card/link → **Open link in
  Starsync** (sends the link target, not the current page).
- Over the video player itself there is no entry: Bilibili replaces
  the browser context menu there with its own, so use the toolbar
  button (or the userscript's Tampermonkey menu, see below) on
  watch pages.
- The extension navigates the tab to
  `starsync://open?url=<percent-encoded page URL>`. The browser may
  ask once whether to open Starsync (external-protocol prompt);
  ticking “remember” silences it for this extension.
- The app validates the URL (http/https only, Bilibili hosts:
  `bilibili.com`, `*.bilibili.com`, `b23.tv`; no whitespace/control
  characters; ≤ 8 KiB) and shows the handoff card. Invalid or
  off-allowlist URLs are dropped without fetching anything.

Matched pages: video pages (`/video/BV…`, incl. `m.bilibili.com`),
bangumi episodes (`/bangumi/play/ep…`), cheese course episodes
(`/cheese/play/ep…`), and `b23.tv` short links.

## Install (load unpacked — development builds)

Chrome / Edge (Chromium):

1. Open `chrome://extensions` (Edge: `edge://extensions`), enable
   **Developer mode**.
2. **Load unpacked** → select the `extension/chrome/` directory.

Firefox:

1. Open `about:debugging#/runtime/this-firefox`.
2. **Load Temporary Add-on…** → select `extension/firefox/manifest.json`.

Temporary add-ons in Firefox are removed on restart; a signed,
store-distributed build is future work (see below).

## How the app side works

- `starsync://` is already registered system-wide by the desktop
  app (Linux desktop entry + `xdg-mime`; Windows `HKCU` handler),
  originally for invite links. `starsync://open?url=…` is the
  extension's form; invite grammar (`starsync://host:port/?name=&pw=`)
  is unchanged and checked separately — open links never become
  invites.
- If the app is running, the second launch hands the line to the
  running instance over the existing single-instance channel. If
  it is not running, cold start applies the same pending handoff.
- Playback then follows the normal link path: yt-dlp resolves the
  page (with whatever cookies the app is configured to use), the
  preview probe gates bad links, and the chosen relay mode applies.

## Known limits

- **Danmaku is excluded by app design** (the app never requests
  Bilibili's danmaku subtitle track; its own danmaku overlay is for
  room chat notices, not video comments).
- **Multi-part (`?p=`):** passed through verbatim; yt-dlp selects
  that part. A bare BV link opens part 1. `?t=` timestamps are
  likewise passed to yt-dlp, not applied by the extension.
- **Paid / geo-restricted content** (premium bangumi, purchased
  cheese courses, region locks) resolves exactly as a pasted link
  does — it depends on the app's yt-dlp cookies
  (Settings → Library & accounts → Web links) and may show the
  app's “needs signing in” note. The extension cannot bypass this.
- Only Bilibili hosts are accepted (MVP allowlist). Generic
  http(s) links remain paste/drop-only for now.
- Icons are the app's existing packaged PNGs
  (`packaging/linux/icons/hicolor/`).

## Roadmap / not included

- Phase 2: Native Messaging host (`starsync-rs` subcommand +
  per-browser host manifests) for silent handoff with
  acknowledgment, replacing the browser's one-time protocol prompt.
- Not included: localhost endpoints, in-page button injection,
  generic (non-Bilibili) URLs, store submission, Android/macOS.

The `chrome/` and `firefox/` directories carry identical
`background.js` / `popup.js` / `popup.html`; only the manifests
differ (service worker vs event-page scripts + Gecko add-on ID).
Keep the shared files in sync when editing.
