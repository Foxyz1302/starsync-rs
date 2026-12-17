# Starsync RS compared with your Rust port

Compared [upstream main at 09366b4](https://github.com/Foxyz1302/starsync-rs/tree/09366b44d1b2f8442b3009c273166eb40ab4eb4f) with the local sync_replay_project snapshot. The local directory has no Git metadata. [Flutter 2.0.0](https://github.com/Foxyz1302/starsync/tree/aa4c07b7ce1ee0db82d61bf626f8d4665136339d) resolves behavior differences. This is a source and test inventory. Only the upstream core suite was executed. Desktop behavior, cross-platform builds and mixed-client playback still need runtime checks.

Upstream paths start at [upstream-rs](upstream-rs/). Local paths below start in [starsync-desktop/src](sync_replay_project/crates/starsync-desktop/src/) unless a crate is named. The [local checklist](sync_replay_project/PORT_STATUS.md) distinguishes live behavior from test scaffolding. Upstream’s [scope](upstream-rs/AGENTS.md) favors protocol 17 with a hosted Dart server and Minimal controls.

## Submitted independently against main

| Change | Local evidence | Regression and verification |
|---|---|---|
| [#1 Media link classification](https://github.com/Foxyz1302/starsync-rs/pull/1) | starsync-core/src/link_probe.rs uses decoded path segments | A pathless page with a video in its query skipped yt-dlp. Encoded extensions took the opposite path. Tests cover query, fragment, mixed case, trailing slash, single decoding and generic MIME. Kept Flutter and upstream WAV support, absent in the local extension list. |
| [#2 Jellyfin bases](https://github.com/Foxyz1302/starsync-rs/pull/2) | starsync-core/src/jellyfin/links.rs tests explicit defaults | A server typed with HTTP port 80 or HTTPS port 443 produced a different base from the equivalent address without a port. Checks cover web/API links, proxy paths, non-default ports and IPv6. |

Both regressions failed on the original code. The locked core suite passed 239 tests on main, 240 on each PR and 241 on local/verify-both. The combined branch is local only.

## Follow-up work in recommended order

| Area | Local evidence | Upstream gap and acceptance check |
|---|---|---|
| Page subtitles | session/media_pipeline.rs sends sub-add. Flutter session/media_pipeline.dart does the same. | core/src/yt_dlp.rs collects subtitles, but src/sync/session_sink.rs opens the resolved URL and headers without attaching them. Carry tracks through file load, skip stale results on swaps and test a selectable named subtitle without overriding the current choice. |
| Jellyfin external subtitles | playback/jellyfin.rs, jellyfin/browser.rs and jellyfin/session_media.rs associate mpv track IDs with stream indices. | src/jellyfin/track_prefs.rs handles preferences, but no equivalent external track attachment found. Test direct text subtitles, language selection, off preference, per-episode restoration and correct progress indices. Keep guest relay work separate. |
| Queue preloading | queue/controller.rs sync_preload, live.rs driver.preload and live/jellyfin_playback.rs | src/state/queue.rs and src/sync/coordinator.rs implement ordering, performer and promotion. No paused second-player preload found. Verify cancellation on reorder, leave and Out, and only switch on the server's media change. Measure memory and transition latency. |
| Relay pieces | starsync-core/src/relay_pieces.rs parses HLS and DASH. starsync-server/src/piece_buffer.rs buffers pieces. Local session/relay_feeder.rs also excludes pieces from its local byte reader. | core/src/relay.rs can build viewer URLs but rejects piece source metadata. src/media/relay_source.rs ignores piece pulls. Stage metadata validation, mixed byte/piece tests and source pull handling against the existing Dart server. Do not assume the local reader is a complete source implementation. |
| DASH relative paths | starsync-core/src/yt_dlp.rs uses URL join and Flutter uses Uri.resolve. | core/src/yt_dlp.rs resolve_reference appends relative text to a directory. Cover parent paths, queries containing slashes and query-only references before enabling segmented source playback. |
| Existing profiles | existing.rs, hive.rs, platform/data_migration.rs and tests/existing_configs_compat.rs | src/state/settings.rs migrates its own text settings. src/files/store.rs and src/jellyfin/track_prefs.rs use separate stores. Decide on opt-in import given side-by-side installations. Test copies of schema 5 data, remembered volume and repeat imports without modifying Flutter files. |
| Jellyfin guest tracks | live/jellyfin_playback.rs and local PORT_STATUS describe temporary Matroska muxing and fallback. | Upstream serves byte ranges. Agree on FFmpeg packaging and disk limits first. Verify delayed joins, seeking, cleanup and original-video fallback. |
| Cookie import | starsync-core/src/cookies.rs parses JSON and Netscape exports and groups by site. Local settings UI is partial. | src/state/settings.rs and src/media/ytdlp.rs already support file and browser choices. Check demand for site selection and JSON conversion separately with synthetic fixtures. |

## Other areas checked

| Area | Comparison and remaining checks |
|---|---|
| Protocol, clock, reconnect, presence | Both target protocol 17. Upstream core/src has clock_sync, state_diff, sync_rules, user_seek, space_gesture and afk_watch. Local starsync-core also owns the server engine. Replay disconnect, grace, BRB and AFK transitions against both clients before proposing wire changes. |
| Invite, join, hosting | Both have invite parsing and join flows. Local live/sharing.rs and session/your_server.rs open a listener and stop sharing. Upstream src/state/mod.rs offers join when alone. Embedded hosting and the local starsync-server binary, media endpoints, logging and diagnostics are outside current upstream MVP. |
| Party, chat and waiting | Upstream src/view/party.rs has members and delivery details. src/view/session.rs has the Out card and wait variants. src/main.rs has handler tests. Compare chat copy, unread counts, notification focus and hover behavior interactively. |
| Browsing and local files | Both have grouping, next-episode logic, library browsing and Jellyfin actions. Upstream has Show all and Quick Connect tests. Local library/show_matcher.rs and live/schedule support richer provider matching. Check duplicate releases, re-uploads and watched-state refresh. |
| Links and queue actions | Upstream src/main.rs tests link modes, queue paste and server-fetch restrictions. src/media/ytdlp_download.rs covers downloader management. src/state/queue.rs still builds a bare Jellyfin reference for some links. Compare title and artwork enrichment before porting. |
| Live playback | Upstream core/src/live_follow.rs and live_window.rs have player integration and shared/mpv-session has HLS smoke coverage. Local live clock also runs server-side. Compare common-window rewind, pause, reconnect and return to live with a rolling stream. |
| Player, shaders and shortcuts | Upstream uses Minimal controls with chapter, skip, track and shader logic. Local ui/controls_standard.rs also provides Standard, explicitly deferred upstream. Check focus handling and live shader switching. |
| Screenshots and mini player | Upstream src/main.rs exercises drag selection, save/copy, subtitle toggle and mini-player movement. Local PORT_STATUS lists screenshot and corner snapping gaps. Use upstream as a reference here. |
| Settings, sound, diagnostics | Both have settings and notification logic. Upstream src/state/sfx.rs implements synthesis and src/state/diag.rs handles diagnostics. Local settings handlers are incomplete. Check real sound devices and notification activation separately. |
| Schedule, danmaku and updates | Local schedule, live/schedule, danmaku, update and starsync-core updater provide varying levels of implementation. Upstream defers Schedule, AniList, AnimeFlow integration, danmaku, signed updater and remote config. Local release verification is also incomplete. |
| Platform and packaging | Upstream includes Linux and Windows packaging, GPU export and software fallback. Local starsync-mpv targets Linux. Different Rune pins and player backends make direct UI transplants risky. Windows runtime and Android need independent verification. |

The [older upstream audit](upstream-rs/docs/notes/2026-12-16-missing-audit.md) predates several handlers. Its completion estimate should not be applied to this revision. No percentage here implies feature parity.
