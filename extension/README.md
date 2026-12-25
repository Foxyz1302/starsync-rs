# Open in Starsync (userscript)

Sends the current Bilibili page to the **Starsync desktop app**,
where it lands on the same confirmation card as a pasted or dropped
link: *Put it up*, *Add to queue*, *Play next*, or *Open in Link*.
Nothing plays or queues without that click.

This replaces an earlier browser-extension attempt: Firefox refuses
to permanently install unsigned add-ons, and unpacked/temporary
loading is developer-only friction. A Tampermonkey userscript is a
single file with the same app-side intake and no signing or store
review.

## Install

1. Install Tampermonkey (or Violentmonkey) for your browser.
2. Open `open-in-starsync.user.js` from this directory in the browser
   (or drag it onto the Tampermonkey dashboard) and confirm Install.
3. On any `bilibili.com` / `b23.tv` page, click the Tampermonkey
   toolbar icon → **Open in Starsync**.

Requires a Starsync desktop build with `starsync://open` handling
(current `main`; Linux/Windows release builds register the scheme
handler on first run).

## How it works

The menu command navigates the tab to
`starsync://open?url=<percent-encoded page URL>`; the browser may ask
once whether to open Starsync (external-protocol prompt) — ticking
"remember" silences it. The app validates the URL (http/https only,
Bilibili hosts: `bilibili.com`, `*.bilibili.com`, `b23.tv`; no
whitespace/control characters; ≤ 8 KiB) and shows the handoff card.
Invalid or off-allowlist URLs are dropped without fetching anything.

Matched pages: video pages (`/video/BV…`, incl. `m.bilibili.com`),
bangumi episodes (`/bangumi/play/ep…`), cheese course episodes
(`/cheese/play/ep…`), and `b23.tv` short links. The menu command is
available on all matched hosts; the app-side allowlist is the gate.
Danmaku is excluded by the app's yt-dlp invocation by design; paid
or geo-locked content depends on the cookies configured in Starsync.
