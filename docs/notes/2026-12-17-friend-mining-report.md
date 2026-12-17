# Friend-mining report — Starsync Rune port comparison

Read-only source analysis. No builds, launches, or repo changes.
Friend tree: `/tmp/opencode/rustysync-friend/rustysync/sync_replay_project` (no git metadata; snapshot).
Friend's pinned Flutter reference: `/tmp/opencode/rustysync-friend/rustysync/starsync-v2` (matches Flutter 2.0.0 claims; spot-checked vs `/mnt/torrents/G_Drive_backup/.Projects/SoyDev/Flutter/sync_relay_project` semantics).
Ours: `/home/foxyz/Projects/Apps/starsync` at main `0c0c1c0`.

Framing (owner clarification, 2026-12-17): best-of-both per subsystem, not either/or. Each verdict below is **OURS BETTER / HIS BETTER / COMBINE**. Criteria weighed: completeness/parity correctness, perf/memory (owner's stated focus for our port), architectural fit (core crate dep discipline, coordinator trait sinks, mpv-session facade), maintenance risk (his single-author port vs our hosted-Dart-server reality), verification maturity (his parity suites vs our inline tests). Where his is better and large, the recommendation is the PR route (he submits, we review/merge), not us re-implementing; where ours is better, I note what he could borrow from us.

Caveat up front: friend's `PORT_STATUS.md` dashboard says only 10 `[x]` rows (5 foundation + V2-1, V2-6, V2-13, COMP-4, VER-1). That under-reports his code: schedule, danmaku, updater, sfx, existing-profile work, relay pieces, server modules, Standard controls all have real implementations + tests but are marked `[~]`/`[?]`. I did not run his suite; everything below is source + test-inventory only.

Verdict matrix:

| # | Area | Verdict | Action / route | Effort |
|---|---|---|---|---|
| 1 | Page subtitles attach | COMBINE | his behavior (`sub-add auto` + wait/disposed), our mpv-session + drain seam | S |
| 2 | Jellyfin external subtitles | COMBINE | his URL/attach/report mapping on our client/models (beyond Flutter 2.0.0) | M |
| 3 | Queue preload | COMBINE | his policy + cache bounds, our second mpv-session slot (child-mpv process vs libmpv feasibility risk) | M–L |
| 4 | Relay pieces (source side) | COMBINE | his pure parser/tests into our core, piece fetch in our ureq/thread relay_source; skip his server piece buffer | M + M |
| 5 | DASH relative paths | HIS BETTER (correctness) | fix our naive resolver to his/Dart semantics; write stronger tests than his | S |
| 6 | Existing-profile migration | COMBINE (ours safer foundation) | read-only Hive decode + his field inventory; keep our separate stores & opt-in import, never write Flutter boxes | M basic / L full |
| 7 | Jellyfin guest track muxing | OURS BETTER (MVP/perf) | keep byte-range relay now; revisit mux only if guests need external subs; borrow his one-shot warning/fallback/cleanup then | L if ever |
| 8 | Cookie import | COMBINE | his complete pure core logic (parse/convert/site/notes) into our core; our wired UI/resolver; no site picker | M |
| 9 | Schedule / Danmaku / Updater / Standard / wire tests / UI snapshots | HIS BETTER on large features | PR route for his components; cherry-pick wire conformance tests; keep our audio/perf pieces | PR-size |
| 10 | His server / hosting | HIS BETTER (feature exists) but defer | post-MVP option via PR with dep trimming; stay hosted Dart server for MVP | reference only |

---

## 1. Page subtitle attachment

**Friend evidence**
- `crates/starsync-desktop/src/session/media_pipeline.rs:125` `SUBTITLE_WAIT` 30 s.
- `media_pipeline.rs:4364-4398` `add_subtitles(player, subtitles, poll)`: if empty return; wait loop until `player.state().duration > 0.0`, polling at `min(poll, 200ms)`; return early if `player.disposed()` or deadline; then for each subtitle `sub-add <url> auto <title-or-lang> <lang>` via `player.command(&args)`; failures logged as warning, never fatal.
- Ordering: spawned immediately after `player.open(...)` completes in `open_in_player` (`media_pipeline.rs:3201-3211`) and after promoting a preloaded player (`media_pipeline.rs:3236-3260`). `Prepared` carries subtitles (`media_pipeline.rs:436`, set at `4184`, taken in `2139-2141` / `2203`); `Target.subtitles` comes from the resolved yt-dlp `YtDlpPlay` (`media_pipeline.rs:2860-2945`).
- Stale-swap skipping: the task holds an `Arc` to the specific player; loop aborts if that player is disposed (old player dropped on swap/stop) or its duration never arrives within 30 s. No separate cancellation token; `spawn_subtitles` is fire-and-forget, so a superseded open can only linger until `disposed` is observed (≤200 ms).
- Dart parity: identical algorithm in `starsync-v2/apps/desktop/lib/src/session/media_pipeline.dart:254-268` (`sub-add url auto title lang`, 30 s wait, 200 ms poll, disposed check), called after open (`:359`) and after promote (`:904`), `prepared.subtitles` (`:833`, `:960`).
- "Not overriding user choice": flag is `auto` (not `select`), same as Dart. mpv `auto` selects only if no subtitle track is selected yet; whether it re-selects after a user deliberately set `sid=no` is mpv's rule and is **not tested** on either side. No headless unit test exercises `sub-add` in friend's tree (only code parity; his `scripts/interop_v17.sh` subtitle check per PORT_STATUS stems from a generated clip with embedded tracks).

**Our current state**
- Core already parses/carries subtitles: `core/src/yt_dlp.rs:19` `PLAY_SUB_LANGS`, `:257-264` `YtDlpSubtitle`, `:322-337` `requested_subtitles`, `:809-839` `ResolvedMedia { load, headers, subtitles, ... }`; tests `:1106-1140`.
- The sink drops them: `src/sync/session_sink.rs:756-788` `apply_pending` clones `load`/`headers`/`is_live` and calls `backend.open(&load, &headers)` with no subtitle handling; direct URL opens (`:821-850`) have none.
- `shared/mpv-session` has no generic command / subtitle-add API: only `set_subtitle_track`, `tracks`, `select_track`, `set_property_str` (`shared/mpv-session/src/lib.rs:338-440`). Both backends wrap an mpv `Engine` that can issue `engine.command("sub-add", ...)`.

**Verdict: COMBINE — his complete behavior on our substrate.**
- Completeness: his side has the missing behavior; ours already has parsing and a generation-guarded sink. Perf/memory: our libmpv-in-process `mpv-session` + UI-drain model avoids a spawned thread per subtitle set and already owns the session/waker lifecycle.
- Recommendation (S): add `Session::add_subtitle(url, flags, title, lang)` (or `sub_add`) to `shared/mpv-session` (exported + sw backends). Drive attachment from `SessionSink`'s existing drain instead of spawning a thread: store pending `(generation, Vec<YtDlpSubtitle>, deadline)` on a resolved page open; each drain once `backend.duration() > 0.0`, generation still current and not stopped, attach (all at once for pages, or one per drain for Jellyfin); clear on new open/stop/stale generation. Use `auto`, title fallback `name.is_empty() ? lang : name`, log failures as warning. Tests: fake backend records command sequence; stale superseded open never attaches; timeout path.
- Risk: verify SW-backend subtitle rendering with a synthetic external SRT; mpv `auto`/`sid=no` edge and yt-dlp URL expiry same as Dart. Verification maturity: mirror his parity rule (same commands/timing); stronger than his tree because our drain test seam catches stale-swap without real mpv.

---

## 2. Jellyfin external subtitles

**Important parity fact:** Flutter 2.0.0 (`starsync-v2`) does **not** attach Jellyfin external subtitle streams at all — `sub-add` only appears in `media_pipeline.dart:265` for yt-dlp page subtitles; no `Subtitles/` URL builder exists in Dart. Friend's `playback/jellyfin.rs` external-subtitle flow is a **Rust-side enhancement beyond the pinned Flutter reference** (needed for servers with sidecar SRT/ASS). Treat as option/value-add, not strict 2.0.0 parity.

**Friend evidence**
- `crates/starsync-desktop/src/playback/jellyfin.rs:27-77` `Subtitle::for_stream(own, stream)`: only own-account playback (`OwnPlay`), `stream.is_external && type == Subtitle && index >= 0`; codec→ext map: `sup|pgs|hdmv_pgs_subtitle|pgssub`→`sup`; `vobsub|dvdsub|dvd_subtitle`→`vobsub`; `ass|ssa`→`ass`; `webvtt|vtt`→`vtt`; `subrip|srt|mov_text|text`→`srt`; fallback `is_text_subtitle_stream`→`srt`; otherwise ignored. Rebuilds URL under configured account base path (never the supplied `DeliveryUrl` host, so the account header can't leak): `<base>/Videos/<itemId>/<sourceId>/Subtitles/<index>/Stream.<ext>`; keeps title (`display_title` else `title` else `language`), language, forced, index.
- `playback/jellyfin.rs:91-123` `JellyfinPlayback::new(own, accounts, report)`: queues all external subtitle streams; `attaching_subtitles()` `:127`; `take_warning()` `:131-137` returns "Could not load an external Jellyfin subtitle" once.
- `playback/jellyfin.rs:140-170` `tick`: waits for `snap.loaded && duration > 0`; attaches **one per tick** so a long language list doesn't starve sync; `sub-add url auto title language`; on success reads mpv `track-list` raw JSON, finds `type=="sub" && external-filename==url`, takes `id`, calls `reporter.register_subtitle(id, sub.index)`; on failure sets sticky warning.
- Track-id ↔ Jellyfin index mapping: `starsync-desktop/src/jellyfin/browser.rs:521-524` `register_subtitle(mpv_id, stream_index)`; `:527-559` `report_for` maps `sid` via external map first then `jellyfin_index_for_mpv_track`, `None`→`-1`; unit test `playback/jellyfin.rs:303-318` checks selected external index vs off `-1`; ignored GPU test `:321-464` checks sub-text and reports.
- Preferences/restoration: `starsync-desktop/src/jellyfin/session_media.rs:880-969` `TrackChoice::of`/`choose_tracks` matches preference against source streams, maps to mpv id, and for external picks falls through to matching against mpv tracks (external track gets id only after `sub-add` succeeds; waits while `attaching_subtitles()`); `playback/session_player.rs:199-215` `restore_tracks` skips while `attaching_subtitles()`; `session_media.rs:982-1005` loads prefs; core `mpv_track_id`/inverse `starsync-core/src/jellyfin/models.rs:1185-1220` excludes external streams.
- Own-playback only; relayed viewers don't attach external subs (they lack auth headers).

**Our current state**
- Core models already carry the needed fields: `core/src/jellyfin/models.rs:611-660` `MediaStream { index, codec, language, title, display_title, is_external, is_text_subtitle_stream, delivery_url, ... }`.
- Our own play opens `resolved.stream_url` with **empty headers** and never attaches subtitles: `src/sync/session_sink.rs:536-570` (`backend.open(&resolved.stream_url, &[])`), `JellyfinPlayback` fields `:315-355`. Token-in-URL divergence documented in `src/jellyfin/client.rs:685-696`.
- No subtitle URL builder in our Jellyfin client (only `stream_url`, `shareable_stream_url`, image helpers).
- Preference mapping ignores external tracks: `src/jellyfin/track_prefs.rs:160-171` `choose_tracks` uses `source.mpv_track_id`; `core/src/jellyfin/models.rs:730-750` `mpv_track_id`/`jellyfin_index_for_mpv_track` skip external streams, so a saved external subtitle preference restores `None`.
- Progress reporting maps only embedded: `src/jellyfin/progress.rs:163-187` `report_for` maps `sid` via embedded lookup else `-1`; no `register_subtitle` map.
- `mpv-session` `Track` already exposes `external: bool` (`shared/mpv-session/src/meta.rs:58-70`), but no `external-filename` field (friend matches from raw `track-list` JSON; we'd add a parsed field or match by title/lang/order).

**Verdict: COMBINE — his behavior/URL scheme/registry on our client/models/sink.**
- Completeness: his side is the only implementation; our side has prefs persistence + reporting + `MediaStream` models. Perf: same cost either way (one `sub-add` per stream, serialized in tick). Maintainability: put URL builder in our `JellyfinClient` and attach/report logic in `JellyfinPlayback` (currently all in one sink file; fine).
- Recommendation (M): decide owner priority vs Flutter 2.0.0 first (it is extra). If yes:
  1. `JellyfinClient::subtitle_url(item_id, source_id, stream_index, ext)` under configured base path + codec→ext mapping; auth consistent with our client's `authorize_url` `?api_key=` divergence (no `DeliveryUrl` host ever).
  2. Extend `JellyfinPlayback` with `pending: VecDeque<Subtitle>` + one-per-tick attach after duration>0; read attached mpv id (add `external_filename: Option<String>` to `Track` in `mpv-session/src/meta.rs` or match sequentially); one-shot warning on failure.
  3. `register_subtitle(mpv_id, index)` map in `Reporter`, consulted before embedded mapping in `report_for`.
  4. `choose_tracks`: when source match is external, fall back to matching preference against current mpv tracks after attach; gating flag like `attaching_subtitles` so per-episode/series restore + subtitles-off/+ progress indices are tested.
- Risk: Jellyfin subtitle auth variant (query vs header) across versions; (verify with fixture/stub HTTP, no live server needed). License: his code MIT; port logic with attribution.

---

## 3. Queue preloading

**Friend evidence**
- Production path is the live `SessionPlayer` preload, not the Dart-ported QueueController: `crates/starsync-desktop/src/playback/session_player/preload.rs:1-319`.
  - `Target` `:9-15`, `Prepared` `:17-35` (player, resolved URL/headers, `OwnPlay`, page reader/subs), `Warm` `:39-56` (target, tokio task, prepared, `RelayFeeder`, `GuestMedia`, failed flag). `Drop for Warm` aborts task + stops feeder; `Drop for Prepared` disposes preload player.
  - `preload(&mut self, c, p)` `:141-319`: requires state+params+accounts and current `source` matching `state.media_id`; returns ready id once `duration > 0 && buffer > 0`; target per `QueueHow`: Jellyfin (own account resolve + feed flag when server asks; else `/j/` URL; else warm member relay), Direct (`media.url`), Through/File/Server (warm relay URL); none → `warm = None`.
  - Spawns a task resolving page/Jellyfin ref, creating hidden preload player (`host.create(PlayerRole::Preload, true)` muted, `player.open(url, headers, play=false)`), storing `Prepared`; if `feed`, `GuestMedia.prepare(own)` then `RelayFeeder::feed_warm(queue_id, media)`.
- Promotion/cancellation: `promote_candidate(address, state, plan)` `preload.rs:99-139` only when `source.mid != state.media_id` (server media change), marks `promoting = Some((state.media_id, warm))` when plan/relay matches; `Warm::adopt` `:75-97` checks duration>0 and `host.promote`, swaps preloaded player without re-open; `session_player.rs:359-...` `tick` consumes `promoting` only on the new media's open path (`:436-450` moves `guest_media` from warm; `:556-590` adopts or opens fresh). Local reorder changes `Target.id` → new `Warm` (old dropped/task aborted). `signing_out`, `end_session`, `invalidate_jellyfin` (`session_player.rs:302-322`) clear warm/promoting.
- Poll cadence: `live.rs:2221` calls `driver.preload(c,p).await` in the worker's 350 ms tick loop; `LiveUpdate::Preloaded` handled `live.rs:1441`. The `queue/controller.rs` warm/preload hooks (`:217` `QueueHost`, `:1322` `warm_target_here`, `:1423` `warm`, `:1639` `sync_preload`, `:1015` `promote_prepared_on_swap`, tests `:3970+`) are a faithful Dart port but **not wired in production** (`rg QueueHost` only trait + test `FakeHost` at `:1993`). Use as spec reference, not production code.
- Paused second player: preload opens `play=false`, muted pinned before load (`player_host.rs:305-315` / `mpv_host.rs:311` create role), cache pins preload 48 MiB ahead / 8 MiB back vs session 256/64 MiB (`platform/player_host.rs:64-82`), raised on promote. One extra mpv child process with bounded cache.
- Dart parity: `starsync-v2/apps/desktop/lib/src/queue/queue_controller.dart:623-870`, `media_pipeline.dart:776-910`, `media_kit_host.dart:38-41,156-157`.

**Our current state**
- None. `src/sync/coordinator.rs:843` comment "countdown and warm-preload are display/app concerns"; no warm/preload in `src/state/queue.rs` or `src/state/mod.rs`.
- Single session slot: `src/state/mod.rs:338` `session: Option<Session>`; `RealBackend::open` (`src/sync/session_sink.rs:160-235`) drops current session and opens fresh exported/sw one; `state::poll` polls only that slot (`src/main.rs:403-495`); `RealBackend` borrows `&mut Option<Session>` per drain (`session_sink.rs:110-130`). No second player lifecycle/promote.
- `mpv-session` options open-time fixed: `SessionOptions { audio, live }` (`shared/mpv-session/src/lib.rs:128-145`), cache fixed `cache-secs 30`, `demuxer-max-bytes 64MiB` (`export_session.rs:129-130`, `sw_session.rs:170-171`), `audio=false` bakes `ao=null` before load.
- No relay feeder/warm channel at all (only own source channel started from coordinator source actions).

**Verdict: COMBINE — his complete policy/bounds, our in-process mpv-session substrate. Best-of-both caveat: his preload relies on cheap child-mpv player creation/promotion; our mpv-session is stronger perf/memory-wise but needs preload representation.**
- Why not HIS BETTER wholesale: his implementation is entangled with child-mpv `mpv_host` role/promotion and his single `SessionPlayer`; our coordinator/media-pipeline/sink architecture differs. Why not OURS BETTER: ours has nothing; the user-visible behavior (up-next ready without delay, 48/8 MiB bound, promote only on server media change) is worth having and his semantics/spec are tested.
- Recommendation (M–L):
  - Add `mpv-session` preload support: `SessionOptions` preload mode (muted-before-load, smaller cache caps e.g. 48/8 MiB, raise caps on promote) — mpv properties can be set via `engine.command`/`set_property` pre-load; verify `mute` and `demuxer-max-bytes` runtime changes work in vendor/mpv-engine; if not, open muted with `audio` enabled (not `ao=null`) so promotion doesn't reopen.
  - Add second slot (`preload: Option<Session>`) in app state + poll it; promotion = swap into `state.session` once server `media_id` changes and URL/ref matches, then pause/seek-to-group-clock/play. **Key unverified risk**: two exported libmpv sessions' GL contexts/DMA-BUF pools in-process against Rune's `NativeSurface` (friend uses separate mpv child processes, so his coexistence says nothing about ours). Prototype/measure before committing.
  - Policy: reuse his `Target`/`Warm` states and bounds; trigger after current media settled; skip while Out; cancel on reorder/leave/stop; promote only on server media change. Port `queue/controller.rs` warm logic only as reference; implement in our coordinator/sink seams. Relay warm feed waits on our missing Jellyfin member relay (item 7/coordinator remainder); stage own-account/Direct/File first.
  - Tests: fake `SessionBackend` extension for preload/preempt; deterministic state transitions (reorder cancels, leave cancels, out cancels, server media change promotes, mismatched plan doesn't).

---

## 4. Relay pieces (HLS/DASH, mixed byte+piece tracks)

**Friend evidence**
- Core pure port: `crates/starsync-core/src/relay_pieces.rs` (958 lines):
  - `RelayPiece`/`SegmentPiece` `:67-226`, `RelayPieceList` `:232-418` (`MAX_PIECES = 200000`, `from_json` validates `seq>=0`, role refs `map`/`key` point to init/key pieces, `d` finite 0..=3600, `iv` `0x[hex]{1,32}`, at least one segment), `playlist()` `:345-405` emits VOD HLS with `p/<i>` entries, discontinuity, `EXT-X-MAP`, `EXT-X-KEY AES-128/None`.
  - `PieceSource` `:419-426` (`url`, optional `offset`/`length`), `UpstreamPieces` `:427-435`, `DashFragment` `:436-441`.
  - `parse_hls_playlist(text, base)` `:571-712`: attrs regex incl quoted values, `EXT-X-BYTERANGE` length@offset folding, `EXT-X-MAP`/`EXT-X-KEY` (AES-128 only, KEYFORMAT identity, reject SAMPLE-AES/skd/DRM, shared init/key dedupe), MEDIA-SEQUENCE, reject live (no ENDLIST)/master/I-FRAMES-ONLY/no segments/>MAX_PIECES, non-http(s) URI → DRM refusal, unresolvable URI folds into refusal. `dash_pieces(fragments)` `:714-750`: first fragment without duration = init, rest segments.
  - `fetch_hls_playlist` (reqwest, 30 s bound, final URL after redirects as base) and `read_piece` `:859-958` streaming reqwest body: Range cut (skip offset on 200, exact length, "upstream ended early"), `Accept-Encoding: identity`, 200/206 accepted, non-2xx → `UpstreamHttpException`, `log_upstream_refusal`.
  - Tests: inline + `starsync-core/tests/relay_pieces_parity.rs` (818 lines/16 tests); `link_probe_parity.rs` includes DASH/pieces page relay (`:1109-1137`).
- Desktop/source side:
  - `starsync-core/src/link_probe.rs:787-1420` `PageRelayMedia`/`PageCore`: picks tracks; byte tracks `HttpRelayBytes`, pieces `PagePieces` (`:921-930`, `:1393-1414`); `load_pieces` `:983-1006` (`dash_pieces` or `fetch_hls_playlist`); `read_piece` `:1144-1216` with one expiry re-resolve; `refresh` `:1244-1355` checks `is_pieces` shape + size/format stability → "video changed".
  - `starsync-desktop/src/session/relay_feeder.rs:16-21` documents "page with pieces track is not shared (`SharedLinks::fits` rejects pieces `:355-365`); its player and relay keep their own fetches"; local/warm reader exclusion `:698-790`; tests `:1926`, `:2176+`, `:2346+`, `:2482+`.
  - Mixed tracks source support: core `relay.rs` `RelayMedia`/`RelaySource` serializes `"as":"pieces"` + playlist (`:1347`+), `RelayPieces` trait `:1230-1250`, `relay_fetch.rs` keeps `pieces: Option<RelayPieceList>`.
- Server side: `crates/starsync-server/src/piece_buffer.rs` (1090 lines): per-piece state, fill ordering (blocked viewer oldest wait → init/key used by viewers → segments ahead, slowest first, ahead/back budgets), viewers, retry backoff, `oneshot` waiters 2 s poll, size estimates from observed bytes/s else `pieces_rate` (4 Mbit/s video, 160 kbit/s audio), cached playlist; `relay_routes.rs:371-415`, `:1486-1494`; `tests/piece_buffer_parity.rs` 838 lines/12 tests.
  - Note: the hosted Dart server already implements pieces (`packages/core/lib/src/relay_pieces.dart` + `packages/server/lib/src/piece_buffer.dart` exist in Flutter 2.0.0). Our MVP client needs only the **source** half; his server piece buffer is not adoptable value for us now.

**Our current state**
- Viewer URL side already present: `core/src/relay.rs:90-140` `track_url` appends `.m3u8` for `pieces`, `relay_url` builds EDL/URLs; tests `:595`, `:681-712`.
- Core explicitly defers pieces: `core/src/relay.rs:192` comment, `:336-367` `SourceInfo::from_frame_json` rejects any `as` other than `bytes`, `:387` swap track layout requires `!t.pieces`, `parse_source_frame` parses `pull.piece` (`:444-480`) but deferred `:410`; `src/media/relay_source.rs:810-814` ignores any pull with `piece.is_some()`. No source-side playlist parsing/piece fetch, no pieces `info`, no mixed track encoding.
- No shared/read-once reader yet in our app (`src/sync/` has no relay_feeder/shared_links), so the pieces exclusion rule is future work only.
- `core/src/yt_dlp.rs:154-156` `is_pieces()`, `:454-473` pieces_url, `:630-686` `pick_pieces`, DASH fragments `:187-220`; `src/media/mod.rs:50-56` `ProbedTrack.is_pieces` exists but `src/media/source.rs` `ByteSource` is byte-only.

**Verdict: COMBINE — his parity-complete parsing/behavior/tests, split along our architecture.**
- Why not direct adopt: his `relay_pieces.rs` lives in core but pulls reqwest/tokio/futures-util/regex/url; our core is deliberately dependency-light (serde_json, percent-encoding, fancy-regex, sha2) and network-free. His source side also lives in core `link_probe.rs` with reqwest; ours is `src/media` blocking ureq 3 + threads (`src/media/source.rs`, `relay_source.rs`). His server-side piece buffer is redundant with the Dart server.
- Recommendation, two slices:
  - **4a (M):** port pure subset to `core/src/relay_pieces.rs`: types, JSON codec (`from_json`/`to_json`), `playlist()`, HLS/DASH parsing over `&str` + base-resolved absolute URLs (use the item-5 resolver or pass resolved URLs; avoid network deps). Update `core/src/relay.rs`: `SourceInfo` supports `"as":"pieces"` + piece list, mixed byte+piece tracks, source frame parsing/serialization for pieces `info`, keeping viewer URLs. Port his 16 parity tests/synthetic fixtures.
  - **4b (M):** app source side in `src/media`: probing (`ytdlp`/`source` threads) parses HLS/DASH with blocking ureq (10 MiB cap, identity, timeout, Range cut) into piece sources; `relay_source.rs` `ServeTrack` becomes Byte vs Pieces; on `pull {piece}` fetch piece, cut range, frame through existing pull window/ack/end/fail; error text mapping (DRM/live/refusal). `serve_spec` (`src/state/mod.rs:1344-1390`) must carry piece metadata/headers into the source thread (origin tracks currently bytes-only `HttpRangeSource`); mixed byte+piece tabs in one media. Defer page-refresh-on-403 to follow-up (fail plain words initially), note URL expiry risk.
- Verification maturity: his core parity suite is strong; our added value is fitting the network-free core + ureq thread model and tests against existing stub-server pattern (`src/media/source.rs` tests).

---

## 5. DASH relative-path resolution bug (ours)

**Friend evidence**
- `crates/starsync-core/src/yt_dlp.rs:256-287` `fragments_from_map`: Dart-like string coercion for base; `Url::parse(&base_str).ok()`; for `url` string parses absolute `Url`, for `path` uses `base.join(p)`; final scheme check http/https. Tests inline `:2537-2585` (basic three cases + ftp reject) and `tests/yt_dlp_parity.rs:313-325`. Friend's tests also lack parent-path/query-only/query-slash regression cases, though `Url::join` handles them.
- Flutter reference: `starsync-v2/packages/core/lib/src/yt_dlp.dart:91-109` (`_fragments`): `Uri.tryParse(fragment_base_url ?? url ?? '')`, `base.resolve(fr['path'])`, scheme check.

**Our current state**
- Bug confirmed: `core/src/yt_dlp.rs:191-219` `fragments_of` calls `resolve_reference`; `:222-249` naive string algorithm (scheme, `//`, `/`, else `base_path[..=last '/']` + `path`):
  - `../init.mp4` not normalized (`https://cdn/b/../init.mp4` stays; acceptance bug from review).
  - Base with query containing `/`: `base_path.rfind('/')` can hit slash inside `?token=a/b` → corrupts path/query (`https://x/b/index.mpd?t=/y` + `seg` → `https://x/b/index.mpd?t=/seg` instead of `https://x/b/seg`).
  - Query-only `?x=1` and fragment-only `#f` appended to directory, replacing filename.
  - `.`/`./`/`..` and duplicate slashes not collapsed.
- Existing test `core/src/yt_dlp.rs:1032-1065` only covers `https://cdn.example/b/` + `init.mp4`/`s1.m4s`/absolute `https://other...`.

**Verdict: HIS BETTER on correctness (behavior/fix), COMBINE on implementation via our core (and write stronger tests than his).**
- Dart `Uri.resolve` is RFC 3986; `Url::join` is WHATWG; they agree for normal http(s) relative refs (`../`, `./`, `?q`, `#f`, `//host`, `/abs`), differ only in exotic cases (backslashes, some percent-encoding). His `Url::join` is a valid practical fix.
- Recommendation (S): implement RFC 3986 resolution in `core/src/yt_dlp.rs` (hand-rolled ~60 lines, no new dep, matches Dart `Uri.resolve` closely) or add `url = "2"` to `starsync-core` and use `Url::parse(base).join(path)`. Keep final http/https check.
- Exact algorithm: parse base (scheme, authority, path, query, fragment); if ref has scheme → ref; if `//` → scheme+ref; if `/` → scheme+authority+ref; if ref empty path → base path + (ref query or base query) + ref fragment; if `?` → base path+ref query+fragment; if `#` → base path+query+fragment; else merge base directory (no slash in base path → `/`) + ref path, remove dot segments, append ref query/fragment.
- Tests (better than his coverage): base `https://cdn.example/a/b/index.mpd` + `../init.mp4` → `https://cdn.example/a/init.mp4`; `./seg.m4s`; `../../x`; base `https://cdn.example` + `a.mp4` → `/a.mp4`; base `https://cdn.example/a/file.mpd?t=a/b` + `seg.m4s` → `https://cdn.example/a/seg.m4s`; query-only `?x=1` keeps path; fragment-only `#f` keeps path+query; `//host/x`; `/abs`; absolute URL in `path`; empty/relative base; non-http base rejected; ref with query slash `seg.m4s?tok=a/b` intact.

---

## 6. Existing-profile migration (Flutter Hive data)

**Friend evidence**
- Full Hive CE binary codec in Rust: `crates/starsync-desktop/src/hive.rs` (853 lines): `decode_hive` `:99-150` (frame len u32 LE + payload + CRC32; typed values incl. null/int/double/bool/string/byte-list/int-list/…/maps/sets/datetime/duration/type-id; later frames override; tombstones delete; truncated/CRC-broken tail stops at last good frame); `encode_hive` `:152+`; `write_hive_path_unlocked` `:594-646` preserves original raw frame bytes for unchanged values, rejects editing integer keys, temp+rename; `read_hive_path` `:579`; `HiveFileBox` `:662-712` implements `SettingsBox` on `<dir>/<name>.hive`; in-process `FILE_LOCK` `:88`.
- Loads Flutter data into Rune state: `crates/starsync-desktop/src/existing.rs:53-63` `load_existing_state` → `load_state_from_hive_dir` `:69-...` reads `settings`, `connect_form`, `files`, `jellyfin`, `library`, `track_prefs`, `watch_history` (`BOX_NAMES` `:32-40`):
  - settings: player volume clamped (`:83`, test `:648` 162.5→150), all schema controls `:300-395`, schemaVersion/animeFlowAddress/clientId preserved.
  - connect_form: profile name/color/picture, form host/port/secret, recents, recent links/previews, link URL (`:84-283`).
  - jellyfin: accounts JSON-in-string, defaultServer, lastPick, `browse:<id>` stack (`:145-240`).
  - files: folders/recent (`:241-280`); link recents/previews `:283-349`.
  - Hive-backed live stores in `app.rs:512-520`; tests `tests/existing_configs_compat.rs` (319 lines; schema-5 keys & unknown preservation at `:37-95`; connect string-encoded recents/links/previews `:98-160`; Jellyfin accounts/lastPick `:163-204`; files/library/watch/files end-to-end `:206-263`; track prefs `:265-278`; volume/identity edit `:294-319`); `existing.rs` own tests `:545-708`.
- **Design risk (key):** his Rust app **writes the same Flutter Hive boxes directly as live stores** (`state/settings.rs:8-11`, `app.rs:512-520`; support dir Linux `$XDG_DATA_HOME/dev.foxyz.starsync` in `platform/app_dirs.rs:47-59` equals Flutter's path_provider dir, `starsync-v2/apps/desktop/lib/src/platform/desktop/desktop_app_dirs.dart:8-17`). Cross-process locking ignored (`FILE_LOCK` in-process only), whole-file atomic rename replaces the inode Flutter has open (Flutter's later appends hit old inode / last-writer-wins clobber); no `.lock` awareness. His `platform/data_migration.rs` (494 lines) / `platform/app_dirs.rs:216+` is the Dart app's own 1.2.x→2.0 rename migration, not Rust-vs-Flutter coexistence.

**Our current state**
- Own text/JSON stores, no Hive reading:
  - `settings.txt` beside `identity.txt` under `$XDG_DATA_HOME/starsync` (`src/state/settings.rs:1-30`, `:568-570`; `src/platform/paths.rs:64-90`), keys mirror Dart Hive names, legacy `sharp-video`/`mpvControls` migrate in place (`settings.rs:329-560`), unknown keys preserved, tests `:1806-1850`.
  - Separate stores: identity (`src/sync/mod.rs`), Jellyfin accounts `jellyfin-accounts.json` 0600 atomic (`src/jellyfin/accounts.rs:2-10, 242-246`), track prefs `jellyfin-track-prefs.json` (`src/jellyfin/track_prefs.rs:1-15`), watch history `watch_history.txt` (`src/files/store.rs:1-18`), library state in `src/state/library.rs`.
  - Flutter lives at `$XDG_DATA_HOME/dev.foxyz.starsync` (Windows `%APPDATA%/foxyz/Starsync`) — disjoint from our `starsync/`, no conflicts today.
- No `.hive` decoder, no import UX/flag.

**Verdict: COMBINE — his Hive decode knowledge/field inventory, our isolation/opt-in foundation (ours better on safety/architecture).**
- Why not HIS BETTER wholesale: his direct-share approach is a side-by-side hazard and contradicts our separate-store posture; our repo keeps Rust-native stores and opaque legacy keys. Why not OURS BETTER outright: we cannot import existing user data at all today, while his codec + mapping is an exhaustive working inventory of Flutter schema-5 data (useful for migrating users).
- Recommendation (M basic / L full):
  - Port a **read-only** Hive decoder to `src/state/legacy_hive.rs` (decode path only: frames, keys, value types present in schema-5 boxes, CRC/truncation handling) ~250-350 lines; no writer, no direct sharing of Flutter files. What he could borrow from us: write into our own stores under `starsync/` so Flutter keeps ownership and both apps can run side-by-side.
  - Scope now: settings (our key names already match Dart's; volume clamp), connect_form (profile name/color/avatar, server form, recents, recent links/previews), files (folders/recent), jellyfin (accounts/defaultServer/lastPick/browse routes; tokens sensitive — owner decision whether to import tokens or just URLs), track_prefs; library/watch later.
  - UX: discovery of `dev.foxyz.starsync/hive`; opt-in first-start/Settings "Import from Starsync (Flutter)" offer, never silent overwrite; idempotent re-import; tests: synthetic schema-5 boxes, Flutter files byte-identical after import, repeat import no dups, volume clamp, malformed box handled.
- Risk: Hive typed-value coverage for real boxes, secrets policy, schema 5 read-only mapping. License: his tree MIT; port with attribution.

---

## 7. Jellyfin guest track muxing (temporary Matroska + fallback)

**Friend evidence**
- `crates/starsync-desktop/src/playback/jellyfin/mux.rs` (236 lines):
  - `GuestMedia` state `:17-28` (`task`, `output`, `Drop` aborts task); `warning()` `:31-34` one-shot "some external subtitles could not be included"; `prepare(own)` `:36-75`: if output ready return media; if task running return None until finished; on failure falls back to original byte-range relay (`jellyfin_relay_media(own.url, own.headers)`) with `incomplete=true`; no external subs → original directly.
  - `mux(own, subs)` `:105-235`: reqwest client with own Authorization headers, `redirect::Policy::none()`, connect 8 s/read 20 s; temp dir in `dirs::cache_dir()/starsync` prefix `relay-`, 0700 unix; downloads each external subtitle via authenticated endpoint (per-sub 32 MiB cap; failure skips) to `sub-i.<ext>`, ffmpeg inputs `-protocol_whitelist file` (vtt input format webvtt else vobsub/ass/srt/sup); disk gate `limit = (available_space(dir) - 512 MiB) / 3` via `fs2`; input video: `mkv|webm|matroska` piped into ffmpeg stdin (`-f matroska -i pipe:0`, 2*limit cap), else downloaded to `original` under limit; ffmpeg maps `-map n:v? n:a? n:s? n:t?`, `-c copy`, external subs `-map i:s:0` + metadata title/language + `-disposition:s:idx forced|0` (vtt → `-c:s:idx srt`); output `guest.mkv`; removes `original`; returns `file_relay_media(output)` with `TempDir` guard (`Output { media, _storage, incomplete }`). No crash-leftover `relay-*` sweep (only TempDir drop).
- Usage: `playback/session_player.rs:57-79` `Resolution::feed_if_needed`: only when `jellyfin_relay_needed`; `guest_media.prepare(own).await`; returns early (doesn't announce relay) until ready; then `feeder.serve(...)` with muxed file (guests wait for completion before playing/seeking). `Resolution` holds `guest_media` (`:49`); promotion moves it from warm candidate (`:446-448`); `preload.rs:278-305` calls `w.media.prepare(own).await` early and feeds warm relay. Own viewers original stream; relayed never mux.
- `PORT_STATUS.md:302` describes behavior (FFmpeg missing/low disk/incompatible streams fall back; guest waits; preload can prepare early). Live integration tests are `#[ignore]` (`live/jellyfin_playback.rs:456`, `:791`, `:1122`); no non-ignored argv/disposition unit test.

**Our current state**
- Byte-range relay only; no mux/ffmpeg. Hosted Dart server `/j/` server-login relay consumed via `/j/...` URLs; our server-side Jellyfin member relay not implemented: `src/sync/coordinator.rs:29-34` "Remainders: serving a Jellyfin origin to viewers without an account (the relay-feeder seam)"; `src/state/mod.rs:1375-1390` `serve_spec` for `MediaOrigin::Jellyfin` with `link: None` yields empty tracks ("not wired into a Start yet"). No external subtitles (item 2). No embedded ffmpeg invocation.

**Verdict: OURS BETTER for MVP/perf/architecture — keep our byte-range relay; defer mux.**
- Honest comparison: muxing is the only way within the fixed hosted Dart server protocol to get external sidecar subtitles to guests without accounts, but cost is high: external `ffmpeg` required; copies the **entire video** to disk (or output disk + streamed input for mkv/webm); disk gate; guests cannot play/seek until the whole file is muxed; duplicate decrypted media in cache (0700) while playing; temp cleanup gap on crash; subtitles downloaded with account token; redirect-none failure modes. Flutter 2.0.0 has no external subtitle attach at all, so guests in the released app don't get them either — parity doesn't require this.
- Our architecture value: byte-range relay has zero extra disk/time and matches Dart server `/j/`; adding item 2 gives external subs to every own-account viewer at no media-copy cost.
- Recommendation: **defer mux** (L); first close the real gap: implement our Jellyfin member relay (own source serving `/r/` to guests) regardless. If owner later prioritizes guest external subs, adopt his `GuestMedia` pipeline shape (async task, one-shot warning, fallback) and add stale-temp cleanup + argv unit tests; alternative if we ever replace the Dart server is server-side remux/subtitle route (centralized, no per-source copy). What he could borrow from us: our in-process mpv-session and byte-range baseline; avoid always-mux.

---

## 8. Cookie import (JSON + Netscape, site grouping)

**Friend evidence**
- Core port complete: `crates/starsync-core/src/cookies.rs` (1146 lines): `NetscapeCookie` `:21-102` (Debug redacts value; `to_line` HttpOnly prefix), error enum with exact Dart messages `:105-125`, `parse_cookies` `:127-270` (Netscape + JSON detection `{cookies:[...]}`/array, `expirationDate|expires|expiry`, `session`, `hostOnly`, domain dotting, secure/httpOnly), `netscape_cookies_text` `:273-302`; `registrable_domain` `:304-323` + country-code second-level; `SITE_ALIASES` (google→youtube, youtu.be/hdslb/bilivideo/biliapi/b23.tv→youtube/bilibili, x.com→twitter.com); `cookie_site` `:325-333`; `cookies_by_site` `:335-345`; `parse_cookies_or_empty` `:347`; `browser_label` `:374-390`; `cookie_note_text` `:392-426` (File count/site hints; Browser read-error/count hints); `SUGGESTED_COOKIE_SITES = ["bilibili.com","youtube.com"]` `:428`; `COOKIE_BROWSERS = [firefox,chrome,chromium,brave,edge,opera,vivaldi]` `:431-433`; `CookieSource/CookieFile/CookieBrowser` `:437-505` (`spec()`=`browser[:profile]`); `YtDlpCookies` `:509-...`: `read` `:540`, `read_with_count` `:545` (browser file wins over cookies.txt), `args/args_for` `:579-600`, `save_file` `:602-646` (mkdir, part file 0600 before write, atomic rename, chmod mode, deletes cookies-browser, finally removes part), `import` `:647-668` (parse source, optional site filter, error "no cookies for the chosen sites", save_file), `save_browser` `:669-682` (validates browser list, trim profile, deletes cookies.txt), `remove` `:683+`.
- Tests: inline + `starsync-core/tests/cookies_flaky_parity.rs` (5 tests).
- Desktop wiring: **not wired**. `ui/settings.rs:254-259` defines `SettingsRequest::CookiesFromBrowser/FromFile/CookiesRemove`, buttons push them (`:1434-1458`); cookie block renders summary/error/has_cookies (`:1428-1485`); `live.rs:630-647` handles only 4 Jellyfin settings requests, cookies fall through `_ => return true`; no handler in app.rs/live.rs; `cookie_summary` never populated; desktop never calls `parse_cookies`. So his desktop cookie UI is a shell; only core module complete.

**Our current state**
- Raw-path approach, UI wired: `src/view/settings_party.rs:789-810+` cookie block; state fields `src/state/mod.rs:841-846`; summary `:3853-3862` / `:5465-5500`; pick handler `:3868-3871` stores **user's file path verbatim**; browser `:3873-3876`; remove `:3879-3881`; resolver wiring `:1691-1710` passes raw file/browser[:profile] (`YtDlpResolver::set_cookies`, `src/media/ytdlp.rs:129-131`) → yt-dlp `--cookies <raw path>` / `--cookies-from-browser <spec>` (`src/media/ytdlp.rs:262-283`, `:485-498`).
- Coarse parsing only: `count_cookies` `state/mod.rs:5505-5544` counts raw entries/domains (no registrable-domain folding/aliases, no JSON validation errors, no conversion); no private 0600 copy; JSON export passed as `--cookies` would fail (yt-dlp expects Netscape); browser list not validated; cookie error notes coarse (`src/media/ytdlp.rs:348-382`: "used the cookies file"/"used Firefox's cookies"/"no cookies were used", no per-site counts or browser-read errors).
- `core/src/yt_dlp.rs` has `cookie_header_of` for yt-dlp JSON cookies field; unrelated.

**Verdict: COMBINE — our wired UI/resolver + his complete pure parsing/format/note logic.**
- Completeness: his core is complete; our desktop feature actually works end-to-end for Netscape files but fails for JSON exports and lacks private copy/notes. Perf: trivial; our core stays lean (his core uses std fs + Dart port in core; we put pure parse in core without reqwest anyway — his cookies.rs has std fs only in `YtDlpCookies`, can split).
- Recommendation (M):
  - Port to `starsync-core` (fits our deps): `NetscapeCookie`, `parse_cookies`, `netscape_cookies_text`, `registrable_domain`, `cookie_site`, `cookies_by_site`, `browser_label`, `COOKIE_BROWSERS`, `cookie_note_text`, error messages; tests synthetic Netscape/JSON.
  - In app/state: on file pick parse source (JSON or Netscape), save **private copy** to `<data dir>/yt-dlp/cookies.txt` 0600 atomic (part file mode 0600 before content, rename; delete cookies-browser), store that path; summary from parsed data; error toast `Can't read that file: <msg>`; browser pick validates list, writes `cookies-browser` spec (or settings + marker), deletes cookies.txt; resolver args pick browser wins over file. On remove delete both.
  - No site-selection UI: Flutter 2.0.0 UI calls `saveFile(all)` ("Every site in the file: an export is 'my logins', not a pick list", `settings_tab.dart:539-552`); `import(sites:)`/`suggestedCookieSites` exist in Dart core API only, unused in 2.0.0 UI. Keep optional filter helper in core; do not build picker.
  - Lower priority: per-resolve site counting + detailed error notes (needs resolve url→site count) — implement if borrowed core exposes it; otherwise note as follow-up.
- Risk: secrets in file/logging; keep 0600 & no logs; backward compatibility for previously stored raw file path. License: MIT port with attribution.

---

## 9. Other things in his tree we lack / maturity scan

**Checklist reality check**
- PORT_STATUS `[x]` only: FND-1…5, V2-1, V2-6 (settings schema 5/volume/existing_configs_compat), V2-13 (rune_chat_round_trips_over_home_server), COMP-4 (preserve unknown keys + identity), VER-1 (fmt/clippy/tests claim). Everything else `[~]`/`[?]` even where substantial.
- Test inventory (read-only counts): friend core ~769 test attrs + 15 integration parity files; desktop ~1004 attrs incl. `tests/schedule_parity.rs` 3438 lines/46 tests, `tests/ui_snapshots.rs` 2559 lines/56 tests, `existing_configs_compat.rs` 319, `e2e_server.rs` 1029; server ~230 attrs + 7 test files (`e2e_sync` 1081, `hub_unit` 989, `media_endpoint_unit` 619, `piece_buffer_parity` 838, `session_log_unit` 627, `cli_smoke` 338, `relay_fetch_unit` 133). Ours ~654 test attrs total, all inline (no `core/tests` dir; `src/main.rs` 134 handler/UI tests + headless `--snap` scenes). His test organization is a model for Dart-labeled parity suites; our coverage is denser in handler/UI logic tests.
- Fake-player caveat (`PORT_STATUS:3`, `254-1007`): his headless desktop graph uses deterministic fake player (`FakePlayerHost`); real video/audio/subtitle flows need libmpv/ffmpeg and are in `#[ignore]` tests (`rg '#\[ignore'` = 17: 10 `live/jellyfin_playback.rs`, 2 `live/schedule.rs`, 2 `tests/e2e_server.rs`, 1 each `playback/jellyfin.rs`, `session/invite.rs`, `playback/session_player/bili.rs`). His "verified" live claims (DMA-BUF, subtitles, mixed-client) are manual/scripts (`scripts/interop_v17.sh`, `interop_jellyfin.sh`), not CI-run tests.

**Large components where HIS BETTER → recommend PR route (he submits, we review/merge) rather than us re-implementing**
- **Schedule (in our MVP scope per AGENTS 2026-12-17; absent in our tree; `src/main.rs:2496` asserts tab omitted):** friend `starsync-desktop/src/schedule/{anilist.rs 1461, animeflow.rs 1904, actions.rs 1533, model.rs 882}` + `ui/schedule.rs` 1696 + `live/schedule.rs` 375 + `live/schedule/{bridge.rs 504, source.rs 242}` + `tests/schedule_parity.rs` 3438/46 tests. Maturity: thorough pure clients (injected HTTP/clock/caches), AniList pagination/cache/429, AnimeFlow requests/status/AniDB, board/live bridge; live network tests ignored. Verdict **HIS BETTER (completeness + parity tests)**: PR route; we review adaptation to our core/app seams (he uses reqwest/tokio in desktop, acceptable in app, not in our core).
- **Danmaku (deferred extra in our MVP, owner said extras deferred):** `danmaku/{engine.rs 1537 (32 tests), notices.rs 513, settings.rs 306}` + `ui/danmaku.rs` 775; pure lane engine with injected clock/rng/measurer. Verdict **HIS BETTER**: PR route when/if owner lifts deferral; our port only preserves `danmakuStyle` string (`src/state/settings.rs:181-183`).
- **Updater (deferred extra):** `starsync-core/src/updater.rs` 2670 + `desktop/update/{controller.rs 804, whats_new.rs 540}` + `tests/updater_parity.rs` 13 tests + `tests/update_platform_parity.rs` 8 tests (real local tarball server; Linux/Windows staging/rollback, channels/dev manifest). Our port stores `updateChannel` only; Updates page placeholder (`src/view/settings.rs:685-756`). Verdict **HIS BETTER**: PR route if owner wants signed updates; note release signing/remote config still absent on his side too.
- **Standard player (deferred in our MVP; ours Minimal primary; `ui/settings.rs:428-429` says Standard unavailable):** HIS `ui/controls_standard.rs` 1839 + `ui/player_settings.rs 1737` etc.; `PORT_STATUS` UI-8 `[~]`. Verdict **HIS BETTER (exists)** → PR route; our Minimal/pacing/screenshot work stays as owner's UI baseline.
- **Wire frame-for-frame tests:** friend `starsync-core/tests/protocol_conformance.rs` (7 tests: hello/proto, transport/seek, swap/queue/restore, report/chat/presence, state/welcome/feed, close codes), `starsync-core/src/transport_v17.rs` tests (BRB gate, continue rules), server `tests/e2e_sync.rs` real WS loopback, `hub_unit.rs` frame handlers, desktop `e2e_server.rs`. Ours has inline `core/src/protocol.rs` 30 test attrs + coordinator/main tests, no dedicated conformance fixture suite, no server. Verdict **HIS BETTER (test parity format)**: cherry-pick/conformance-suite PR is small and valuable even without his server; port fixtures to our core protocol shapes.
- **UI snapshot suite:** friend `tests/ui_snapshots.rs` 2559 lines/56 tests via `rune-headless`; ours has `--snap` CLI + 134 main.rs tests + manual scene seeds (`src/main.rs:997+`). Verdict **HIS BETTER on regression net** → PR route/adapt to our scenes, valuable alongside our handler tests.
- **Existing-profile (item 6), pieces (item 4), preload (item 3), Jellyfin external subs (item 2), cookies core (item 8), mux (item 7):** covered above per-item verdicts.

**Areas where OURS BETTER / keep ours (what he could borrow)**
- **SFX:** both have ported synth/bank (`src/state/sfx.rs` 1129 + Rune `AudioClip` path; his `sfx/{synth 1037, bank 982, engine 761}` + `tests/sfx_parity.rs`); his real audio backend is only a trait with `NoAudioBackend` default (no audio lib compiled, `sfx/engine.rs:1-50`), ours plays through Rune's audio path in windowed runs. Verdict **OURS BETTER (integrated playback)**; he could borrow our Rune audio wiring.
- **Session/watch/notifier/delivery/live:** ours has analogous smaller modules (`state/notify.rs` 1145, `core/afk_watch.rs`, `core/delivery.rs`, `state/handoff.rs`, `state/health.rs`, core live_follow/live_window); his broader parity suites (`state_party_status_parity`, `navigation_invite_parity`, `files_logic_parity`, `jellyfin_accounts_unit`) are useful test inventory. Neither has a user-visible gap seen.
- **Screenshots/mini-player/shaders:** ours has `state/screenshots.rs` 878 + `view/shot_overlay.rs` + `view/mini_player.rs` + shader assets; friend's own PORT_STATUS admits gaps here (screenshot picker, corner snapping, artwork) and his own review says use upstream as reference for screenshots. Verdict **OURS BETTER** on these; he could borrow our screenshot/mini-player code.
- **Platform/rune/player substrate:** our `mpv-session` in-process libmpv + vendor/mpv-engine DMA-BUF + Windows shared-texture path (`shared/mpv-session/src/export_windows.rs`) vs his child-mpv-process `mpv_host` + C renderer (`starsync-mpv`); owner's perf focus favors ours. He could borrow our mpv-session/Windows export machinery.

---

## 10. His `starsync-server` crate sketch (informative for post-MVP hosting)

**Architecture (from source)**
- Stack: `axum 0.8` (ws, multipart) + `tokio` full + `tokio-tungstenite` + `tower`/`tower-http` + `hyper 1` + `reqwest 0.12` rustls (shared via `starsync-core`, which itself pulls reqwest/tokio/regex/flate2/tar/zip/chrono/url/futures-util/indexmap/walkdir), `parking_lot`, `#![forbid(unsafe_code)]` (`server/src/lib.rs`; `server/Cargo.toml`). No Rune/UI dep.
- Modules (~22.5k lines): `serve.rs` 604 (port of `serve.dart`: `ServeEvent::{Ready,Error,Log}`, `ServeControl::{stop,set_file,share,unshare}`); `sync_server.rs` 1694 (lifecycle/router `/health`, `/sync` WS upgrade, main listener 127.0.0.1 or 0.0.0.0, dynamic share listener, unshare closes guests 4016, 1 s heartbeat + session log flush); `hub.rs` 2301 (`ServerHub` ownership/sessions/grace/takeover, `ChannelSocket` trait bridge, relay state, tick); `handlers.rs` 1286 (hello/welcome, all client frames); `state.rs` 565; `queue_ops.rs` 1059; `session.rs` 459; `relay_buffer.rs` 2235 (byte tracks, slice fill/backoff/pins/budgets); `piece_buffer.rs` 1090; `relay_routes.rs` 3195 (`/r/...` viewer/source routes, pieces playlists, source WS channel, acks); `relay_fetch.rs` 1362 (server-fetch relay + URL safety); `shared_source.rs` 2095 (read-once shared source + loopback + together window); `jellyfin_relay.rs` 1413 (`/j/...` with configured login, Range forwarding, 501/502 mapping, counts/logs); `media_endpoint.rs` 452 (`/m/...` Range); `assets.rs` 241 (`/a/`,`/i/`); `session_log.rs` 595 + `diagnostics.rs` 291 (`/l/...`, 6 h window, redaction); `relay_stats.rs` 314; `bin/starsync-server.rs` 1183 (Dart package:args-compatible CLI incl. `--port`, `--secret`, `--media`, `--jellyfin`, `--yt-dlp*`, `--config`, `--log-dir`, `--upgrade`/`--check-update`, READY line, SIGINT/SIGTERM, exit codes).
- Tests: ~230 `#[test]`/`#[tokio::test]` across src+tests; integration files above (`e2e_sync` real WS loopback; `cli_smoke` spawns built binary READY/health/SIGTERM; `hub_unit` MemorySocket; `media_endpoint_unit`; `session_log_unit`; `relay_fetch_unit`; `piece_buffer_parity`). Dart `packages/server/test`: 19 files/~4952 lines/~160 `test(` declarations (lifecycle, serve_isolate, server/auth, session, presence, queue, hardening, relay, relay_stats, media_endpoint, shared_source, share, session_log, single_fetch_e2e, flaky_link, sync_wave, jellyfin_relay(+live)). Rust mirrors most named areas but **lacks a live Jellyfin replay equivalent** of `jellyfin_relay_live_test.dart`; `serve_isolate` is covered desktop-side (`state/your_server_runner.rs`).
- **Unverifiable/maturity caveats:** not built/run; some module headers still say "integration seams / stubs today" (`piece_buffer.rs:32-58`, `shared_source.rs:49-62`, `jellyfin_relay.rs:51-67`) while bodies look implemented — either stale comments or partial wiring; PORT_STATUS marks almost all SRV rows `[?]`/`[~]`; friend's own gap review says desktop behavior/cross-builds/mixed-client playback need runtime checks. Treat as significant, not independently verified.
- **Binary size from code:** no release profile tuning in his workspace `Cargo.toml` (only `[profile.dev] debug=1`, dev.package opt-level 0; no `lto`/`strip`/`codegen-units`); server links `starsync-core` (reqwest+rustls+tokio full+regex+flate2+tar+zip+chrono+url+tokio-tungstenite+indexmap+serde_yaml+walkdir) plus axum/tower-http/hyper. No measured sizes in repo/docs (unverifiable without building; likely large unstripped). Desktop additionally links Rune/image/mpv-engine.

**Verdict: HIS BETTER (feature exists — we have no Rust server) but DEFER adoption; not for our MVP.**
- Maintenance risk: 22k-line single-author server duplicating a hosted Dart server that already works; our AGENTS pin MVP to the hosted Dart server, and item 10 only "informs" the post-MVP hosting decision. Verification: strong test breadth in frames/queue/Range/session-log, but integration seams/stale docs and ignored runtime proofs; our client already speaks proto 17 to Dart.
- If post-MVP hosting becomes a goal: **PR route** (he submits `starsync-server`, we review) rather than us re-implementing 22k lines; require first a clean build/test pass, removal of duplicate core deps (trim server's core surface: split protocol/relay from reqwest/zip/tar or feature-gate), release profile tuning (`strip`, thin LTO), measured binary size, and a cross-client smoke test against our desktop. What he could borrow from us: our lean core/feature-gate discipline and perf-oriented build settings.

---

## Merged PR verification (friend's two PRs)

- `#1 Media link classification` merged `cd19c88` ("Classify media links by the decoded filename alone"), on current main. Tests exist inline in `core/src/link_probe.rs`: `classify_only_the_decoded_filename` (~line 469) covers pathless page with video in query (`?next=/clip.mp4`), fragment (`#/clip.mkv`), encoded ext (`ep%2Em%70%34`), pathless `looks_like_media_file`, WAV kept; `page_url_rule_is_http_non_media_name` and neighbors. `url_path` strips query/fragment before slash split; last segment percent-decoded once. Holds.
- `#2 Jellyfin bases` merged `f7f1a19` ("Normalize default port in Jellyfin server and item URLs"), on current main. Test `jellyfin_bases_omit_only_the_scheme_default_port` at `core/src/jellyfin/links.rs:395` covers `HTTP://EXAMPLE.COM:80`, `https://example.com:443/jf/`, non-default `:80`/`:443`, IPv6 `[::1]:8096`, `parse_jellyfin_link` with `https://example.com:443/jf/...`; implementation strips default port in `split_url` (`links.rs:124-130`). Holds.
- Both are pure string fixes with inline tests; no runtime proof needed. No regressions observed in source.

---

## Cross-cutting notes / flags

- **License:** friend workspace `license = "MIT"` (`Cargo.toml:16`); ours `MIT OR Apache-2.0`. Porting algorithms/logic is license-compatible with attribution/notice; prefer reimplementing in our idioms + borrowing tests. No GPL/license-questionable code spotted; FFmpeg (item 7) is an external binary invocation, not linked code; his `starsync-mpv` C renderer is his crate (check its files if adopting).
- **Unverified runtime claims** (nothing built/run): all test pass counts; GPU/DMA-BUF coexistence for second preload session; mpv `sub-add` behavior after `sid=no`; Jellyfin subtitle endpoint query-`api_key` acceptance; Dart `Uri.resolve` exotic edge cases; binary sizes; Hive decoder coverage of real boxes beyond fixtures; friend's server actual integration state.
- **Known divergences relevant to borrowed work:** Jellyfin stream URL uses `?api_key=` not Authorization header (`src/jellyfin/client.rs:685-696`); our data dir `starsync/` vs Flutter `dev.foxyz.starsync/`; our core is network-free/dependency-light (don't add reqwest/tokio to it); our player is in-process libmpv mpv-session (not child mpv).
- **Already covered in ours (don't re-port):** page yt-dlp subtitle parsing (only attach), Jellyfin track preference store/carry-over, SFX synth + Rune audio path, screenshots/diag/notify, settings schema/legacy migration, cookies UI shell/summary, live-follow core logic, watch store, relay viewer URL builders incl. `.m3u8`, `is_pieces`/`pick_pieces`.
