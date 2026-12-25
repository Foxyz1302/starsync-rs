//! The session coordinator's pure core: a port of the logic in Dart
//! `session/session_coordinator.dart` that needs no Flutter, media
//! pipeline or Jellyfin — welcome handling (`_onWelcome`, :2100-2139,
//! presence part), `_applyState` (:794-883) reduced to the diff + gate
//! stripping + media open/stop, the 1 s report tick (`_sendReport`/
//! `_tick`, :1091-1164), user seeks (`_userSeek`/`_flushUserSeek`,
//! :1266-1293), transport/BRB/chat intents (:1298-1366, :1498-1505) and
//! the seek-landed retry (:1238-1261, via core `SeekRetry`).
//!
//! Page-link resolution (yt-dlp) lives in the sink's media opener
//! (`media/`), not here: the coordinator only hands the sink the
//! media URL and resyncs when a late resolution opens (see `tick`).
//!
//! What this member opens for incoming media is core's viewer plan
//! (`media_plan::plan_viewer_media`, Dart `planMedia`'s viewer
//! branches): a Jellyfin ref through the server's `/j/…` login or the
//! member relaying it, a relayed media through its `/r/…` URL (waiting
//! until the relay is live), a direct link, or the hosted file
//! (`/m/…`). The endpoint (dialled host:port) is set from the
//! connection each drain; the member token arrives with `welcome` and
//! rotates with it, so URLs are built at open time from both.
//!
//! The source side: this member's file/link swaps go up relayed
//! (the swap names no URL/path), the state claiming this member as
//! the relay's source activates its origin (own playback reads the
//! file/link itself), and serve/stop actions are drained for the
//! app's source channel (`media::relay_source`).
//! Jellyfin feeds start on demand for guests without a working account.
//!
//! VOD viewers use buffered relay recovery (media_pipeline.dart recover).
//! Remainders (documented, next slices): server-restart
//! media restore (`_beginRestore`), out-member unload
//! (`_holdForOut`), AFK watching. Live-stream follow (`_applyLive`,
//! `_tickLive`, `seekLive`) is ported below. Own-account Jellyfin resolve,
//! `report.jf` and the progress heartbeat are wired here; the
//! resolve/open/report work itself is the app sink's
//! (`session_sink::JellyfinPlayback`).
//!
//! Restart offers and queue restoration live in `restart`. Server-only
//! fetch URLs cannot be reconstructed from a broadcast.
//! All clocks are injected local epoch ms; server-clock math goes
//! through core `ClockSync`/`server_position_at`.

mod restart;
mod resume;

use starsync_core::constants::MAX_MEMBER_ERROR_LENGTH;
use starsync_core::media_plan::{
    MediaOrigin, ServerEndpoint, ViewerPlanInput, ViewerSource, alone_in, file_swap_decision,
    plan_viewer_media,
};
use starsync_core::state_diff::{local_play_allowed, server_position_at};
use starsync_core::user_seek::flush_position;
use starsync_core::{
    ChatMessage, ChatNotice, ClockSync, ContinueIntent, FeedMessage, PlayerAction, Presence,
    PresenceIntent, PresenceReason, ReportMessage, SeekIntent, SeekRetry, ServerMsg, SpaceAction,
    StateBroadcast, StateDiff, UserSeekGate,
};

use super::link::LinkEvent;

/// What this member must do about serving its media through the
/// server's relay buffer (Dart `RelayFeeder.serve/stop` in
/// `switchTo`, media_pipeline.dart:429-450): started when a state
/// claims this member's own file/link origin for a new media id,
/// stopped when the media changes, goes away, or this member swaps
/// something else. The app drains these after each coordinator
/// drain and drives the source channel (`media::relay_source`)
/// from them — the coordinator itself holds no sockets.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceAction {
    Start {
        origin: MediaOrigin,
        name: String,
        duration: f64,
    },
    Stop,
}

/// The player, as the coordinator needs it (Dart `playback`).
/// `is_playing` mirrors Dart's `playback.playing` (used by the
/// flush-position rule); the app adapter reads the session, tests a fake.
pub trait PlayerSink {
    fn select_link(&mut self, _id: i64, _queue: &str, _origin: Option<&MediaOrigin>) {}
    fn position(&self) -> f64;
    /// Previously downloaded Up next artwork for a restart add.
    fn queue_thumb(&self, _hash: &str) -> String { String::new() }
    fn duration(&self) -> f64;
    fn buffered_secs(&self) -> f64;
    fn is_playing(&self) -> bool;
    fn play(&mut self);
    fn pause(&mut self);
    fn seek(&mut self, secs: f64);
    fn set_rate(&mut self, rate: f64);
    /// Open `url` from scratch (replacing whatever plays). A page
    /// URL may only start resolving here; the open lands via
    /// `poll_pending` (see `take_just_opened`).
    fn open(&mut self, url: &str);
    /// Manual reload must resolve the page again even if it is also queued.
    fn open_fresh(&mut self, url: &str) {
        self.open(url);
    }
    /// Drop the current media.
    fn stop(&mut self);
    fn take_error(&mut self) -> Option<String>;
    /// Apply finished resolutions and install a completed player, if any.
    fn poll_pending(&mut self) {}
    /// A player opened asynchronously since the last tick: the tick
    /// resyncs this player to the group's moment at once.
    fn take_just_opened(&mut self) -> bool {
        false
    }
    /// Open a Jellyfin ref (Dart `openJellyfin`): this install's own
    /// account first (the app sink resolves it asynchronously),
    /// then [server_login], then [member_relay], else blocked.
    /// [origin_link] is the pasted link this member put the item up
    /// by; Dart plays it itself when there is no own account
    /// (`JellyfinOrigin.link`). Default: no-op.
    fn open_jellyfin(
        &mut self,
        _ref: &starsync_core::JellyfinRef,
        _server_login: Option<&str>,
        _member_relay: Option<&str>,
        _origin_link: Option<&str>,
    ) {
    }
    fn set_member_relay_live(&mut self, _live: bool) {}
    /// How the current Jellyfin media plays here, for `report.jf`:
    /// `Some(true)` own account, `Some(false)` relayed, `None` no
    /// plan yet or blocked (Dart `jfAccess`).
    fn jellyfin_access(&self) -> Option<bool> {
        None
    }
    /// True only when an account resolve fell back to a member's relay.
    fn jellyfin_member_relay(&self) -> bool {
        false
    }
    /// The blocked message for the current Jellyfin media once the
    /// sink settled it blocked (Dart `BlockedPlay.message`).
    fn jellyfin_blocked_message(&self) -> Option<String> {
        None
    }
    /// One heartbeat for the progress reporter/watch (the tick's
    /// ~1 s Jellyfin step): [playing_here] is the group playing
    /// and this viewer allowed; [present] is this viewer `in`.
    fn jellyfin_tick(&mut self, _now_ms: i64, _playing_here: bool, _present: bool) {}
    /// The group transport finished this media: the reporter sends
    /// its Stopped (Dart `_jellyfinTransport`).
    fn jellyfin_finished(&mut self, _position: f64) {}
    /// Transport left `finished` (seeked back from the end): the
    /// reporter restarts its Playing.
    fn jellyfin_resumed(&mut self) {}
    // -- live streams (Dart playback.liveWindow/streamStart/…) -------
    /// The stream time of the player's 0 (`demuxer-start-time`),
    /// once read; `None` until the media is in.
    fn stream_start(&self) -> Option<f64> {
        None
    }
    /// Whether the player stopped at the end of what it had (a live
    /// stream: the stream ended, or the player lost it).
    fn completed(&self) -> bool {
        false
    }
    /// What mpv's cache holds, in player time (live follow + bar).
    fn cached_ranges(&self) -> starsync_core::CachedRanges {
        starsync_core::CachedRanges::default()
    }
    /// Reload the current video (Dart `reloadVideo`).
    fn reload_video(&mut self) {}
    /// Open the live stream again in the same player, [segments]
    /// behind its edge (Dart `reopenLive`); false when there is
    /// nothing to open again.
    fn reopen_live(&mut self, _segments: i64) -> bool {
        false
    }
    /// The load mpv currently has open (URL + headers), for reading
    /// a live playlist's window; `None` when nothing is open.
    fn live_load(&self) -> Option<(String, Vec<(String, String)>)> {
        None
    }
    /// Start a playlist read without blocking playback. Dropping the
    /// sender counts as a failed read.
    fn start_live_window_read(
        &mut self,
        _url: String,
        _headers: Vec<(String, String)>,
        _reply: std::sync::mpsc::Sender<Option<starsync_core::HlsWindow>>,
    ) {
    }
    /// The media about to open is (or is not) a live stream: the
    /// backend opens it live (Dart pins the live-start option on the
    /// player and never cache-pauses a live open).
    fn set_live_hint(&mut self, _live: bool) {}
}

mod recovery;

/// Chat lines kept for the (next slice's) chat panel.
pub const CHAT_CAP: usize = 200;
/// Feed notice lines kept.
pub const NOTICE_CAP: usize = 200;
/// Activity-log lines kept: the last 100 (Dart `Notifier.feedLog`,
/// notifier.dart:512-531 — the merged chat+activity feed).
pub const FEED_CAP: usize = 100;

/// The pending-media note for media with no openable source at all
/// (no URL, ref or relay, and no hosted file to name): the residual
/// case now that viewer plans open Jellyfin/relay/hosted media.
pub const PENDING_MEDIA_NOTE: &str = "media via jellyfin/relay — not supported yet";
/// A member relay nobody feeds yet: the status waits for its source
/// (Dart opens the `/r/…` URL only once `relay.live`,
/// media_pipeline.dart:451-462; the words here are this port's).
pub const WAITING_SOURCE_NOTE: &str = "waiting for the source";
/// The server's own fetch has not read the link yet (same wait).
pub const WAITING_SERVER_NOTE: &str = "waiting for the server";
/// No Jellyfin route here: no own account (that slice is later), the
/// server's login is not relaying (`state.relay` false) and no member
/// passes it on. Dart `BlockedPlay.message` with no known server name
/// (session_media.dart `BlockedPlay`).
pub const JELLYFIN_BLOCKED_NOTE: &str =
    "No Jellyfin account here for that Jellyfin server, and nobody is passing it on";
/// The opened relay's source is gone mid-play: mpv keeps playing what
/// the server buffered (Dart's recovery plays the buffer too,
/// media_pipeline.dart:724-757); the note only says so. These words
/// are this port's — Dart's status names the wait through
/// `state.hold.source` instead.
pub const SOURCE_GONE_NOTE: &str = "the source is gone — playing what the server has";

#[derive(Debug)]
pub struct Coordinator {
    clock: ClockSync,
    diff: StateDiff,
    pending_resume: Option<resume::PendingResume>,
    seek_gate: UserSeekGate,
    seek_retry: SeekRetry,
    last_state: Option<std::sync::Arc<StateBroadcast>>,
    own_member_id: String,
    own_token: String,
    /// The dialled server's host:port, as the connection holds it; the
    /// token half of the endpoint is `own_token` (set at welcome).
    server_host: String,
    server_port: u16,
    /// This app resolves page links (its yt-dlp opener is always
    /// present; a missing binary fails at resolve time, in plain
    /// words, as before).
    can_resolve_pages: bool,
    /// Media this coordinator actually opened in the sink.
    opened_media_id: Option<i64>,
    reload_requested: Option<i64>,
    /// The opened route stays fixed even if the next plan says to wait.
    opened_member_relay: bool,
    recovery: Option<recovery::Recovery>,
    /// Media id a pending note was set for.
    pending_media_id: Option<i64>,
    own_presence: Presence,
    // Server-confirmed standing, independent of optimistic Join/Out.
    playback_unloaded: bool,
    was_play_allowed: bool,
    last_event_id: i64,
    chat_lines: Vec<ChatNotice>,
    notices: Vec<String>,
    fun_requests: Vec<String>,
    /// The merged activity log (Dart `feedLog`): feed lines plus
    /// chat lines synthesized from chat frames, oldest first, last
    /// [`FEED_CAP`] kept.
    feed_log: Vec<FeedMessage>,
    feed_base: u64,
    /// The server boot instance of the last welcome (Dart's
    /// `sameServer` check for replaying `welcome.feed`).
    server_instance: String,
    restart: Option<restart::Hold>,
    restart_online: bool,
    /// Structured notice events queued by feed/chat/nudge/err
    /// frames, drained by the app each poll into the notifier
    /// policy (`State::handle_notice`): the toast/sound/attention
    /// decision lives there (Dart `Notifier.notify`), sounds
    /// included — the coordinator no longer picks sounds itself.
    notice_events: Vec<crate::state::notify::NoticeEvent>,
    pending_media_note: Option<String>,
    feed_after: i64,
    last_ping_at: Option<i64>,
    last_report_at: Option<i64>,
    /// This member's swap origin, set at its relayed swap, claimed
    /// by the state that names it as the relay's source (Dart
    /// `_pendingOrigin`/`_activeOrigin`, media_pipeline.dart:385-418).
    pending_origin: Option<MediaOrigin>,
    active_origin: Option<(i64, MediaOrigin)>,
    /// Media id this member is serving (a Start was emitted for it
    /// and no Stop since).
    serving_media_id: Option<i64>,
    source_actions: Vec<SourceAction>,
    /// Server ids this install plays with its own account (linked,
    /// not expired), refreshed by the app each drain: feeds the
    /// viewer plan's `ownJellyfin` predicate and `report.jf`'s
    /// linked set.
    jf_servers: Vec<String>,
    jf_revision: Option<std::sync::Arc<()>>,
    /// (server id, media id) of the Jellyfin media last planned
    /// here, for `report.jf`'s current-item override.
    jf_current: Option<(String, i64)>,
    /// (media id, server id, linked set) a blocked Jellyfin
    /// resolve settled under: retry only when the account picture
    /// changes (Dart retries on account change).
    jf_blocked_sig: Option<(i64, String, Vec<String>)>,
    last_jf_tick_at: Option<i64>,
    // -- Up next (queue_controller.dart) ------------------------------
    /// What adder-only items stand for, by key (never on the wire):
    /// origin + when registered (Dart `_local`).
    queue_local: std::collections::HashMap<String, (MediaOrigin, i64)>,
    /// Items being put up, by id -> when (Dart `_performing`).
    queue_performing: std::collections::HashMap<String, i64>,
    /// Media id whose continuation this member added (or is adding).
    continued_for: i64,
    /// Media id whose continuation was cleared (`cancel`).
    hidden_for: i64,
    /// The auto-advance setting (app-refreshable; Dart default on,
    /// settings.dart:159).
    auto_advance: bool,
    /// The media id `on_state` last decided this member may add the
    /// continuation for (the app resolves it; see
    /// `continuation_request`).
    continuation_pending: Option<i64>,
    /// Who paused last (feed `pause` actor; Dart `pausedBy`).
    paused_by: Option<String>,
    // -- Live streams (session_coordinator _applyLive/_tickLive) -----
    /// Keeps this player on the group's live point (Dart `_liveFollow`).
    live_follow: starsync_core::LiveFollow,
    /// Media id the follower is for (Dart `_liveFor`).
    live_for: i64,
    /// Last broadcast event the follower saw (Dart `_liveEventSeen`).
    live_event_seen: i64,
    /// When the last fresh-open reload was asked (Dart `_liveReloadAt`).
    live_reload_at: Option<i64>,
    /// Media/event/time of the last live reopen (Dart `_liveReopen`).
    live_reopen: Option<(i64, i64, i64)>,
    /// This player opens the live stream again at a seek's moment
    /// (Dart `liveLoading`, the status pill).
    live_loading: bool,
    live_loading_since: Option<i64>,
    /// "Back at live" note expiry (Dart `liveBackAtLive` + 5 s timer).
    live_back_at_live_until: Option<i64>,
    /// This member's live seek until its player is there (Dart
    /// `_liveSeekTarget`): stream-time [at] when made, running on
    /// while the group plays, for the broadcast it answers.
    live_seek_target: Option<LiveSeekTarget>,
    /// The live seek not yet sent while seeks keep coming (Dart
    /// `_liveSeekNext`), flushed by the tick once they stop.
    live_seek_next: Option<LiveSeekNext>,
    live_seek_sent_at: Option<i64>,
    /// The stream time of this player's 0, read once per open (Dart
    /// `PlaybackController.streamStart`, cached there; here per media).
    live_start: Option<f64>,
    /// How far back this player can rewind the live stream (Dart
    /// `playback.liveWindow`).
    live_window: starsync_core::LiveWindow,
    live_read: Option<std::sync::mpsc::Receiver<Option<starsync_core::HlsWindow>>>,
    /// The open media's length keeps growing like a live stream's
    /// (Dart `PlaybackController.growing`); sampled here per tick.
    growing: bool,
    lengths: Vec<f64>,
    lengths_for: i64,
}

/// This member's live seek in flight (Dart `_liveSeekTarget`,
/// session_coordinator.dart:264).
#[derive(Debug, Clone, Copy)]
struct LiveSeekTarget {
    at: f64,
    since_ms: i64,
    running: bool,
    event_id: i64,
}

/// A live seek queued behind the debounce gap (Dart `_liveSeekNext`,
/// :268; the queueing instant doubles as the stop timer's start).
#[derive(Debug, Clone, Copy)]
struct LiveSeekNext {
    at: f64,
    since_ms: i64,
    running: bool,
}

/// Whether [state] plays a live stream (`media.live`; Dart
/// `SessionCoordinator._isLive`, session_coordinator.dart:324).
fn is_live_state(state: &StateBroadcast) -> bool {
    state.media.as_ref().is_some_and(|m| m.live)
}

impl Default for Coordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl Coordinator {
    pub fn new() -> Self {
        Self {
            clock: ClockSync::new(),
            diff: StateDiff::new(),
            pending_resume: None,
            seek_gate: UserSeekGate::new(),
            seek_retry: SeekRetry::new(),
            last_state: None,
            own_member_id: String::new(),
            own_token: String::new(),
            server_host: String::new(),
            server_port: 0,
            can_resolve_pages: true,
            opened_media_id: None,
            reload_requested: None,
            opened_member_relay: false,
            recovery: None,
            pending_media_id: None,
            own_presence: Presence::In,
            playback_unloaded: false,
            was_play_allowed: false,
            last_event_id: -1,
            chat_lines: Vec::new(),
            fun_requests: Vec::new(),
            notice_events: Vec::new(),
            notices: Vec::new(),
            feed_log: Vec::new(),
            feed_base: 0,
            server_instance: String::new(),
            restart: None,
            restart_online: false,
            pending_media_note: None,
            feed_after: 0,
            last_ping_at: None,
            last_report_at: None,
            pending_origin: None,
            active_origin: None,
            serving_media_id: None,
            source_actions: Vec::new(),
            jf_servers: Vec::new(),
            jf_revision: None,
            jf_current: None,
            jf_blocked_sig: None,
            last_jf_tick_at: None,
            queue_local: std::collections::HashMap::new(),
            queue_performing: std::collections::HashMap::new(),
            continued_for: -1,
            hidden_for: -1,
            auto_advance: true,
            continuation_pending: None,
            paused_by: None,
            live_follow: starsync_core::LiveFollow::new(),
            live_for: -1,
            live_event_seen: -1,
            live_reload_at: None,
            live_reopen: None,
            live_loading: false,
            live_loading_since: None,
            live_back_at_live_until: None,
            live_seek_target: None,
            live_seek_next: None,
            live_seek_sent_at: None,
            live_start: None,
            live_window: starsync_core::LiveWindow::new(),
            live_read: None,
            growing: false,
            lengths: Vec::new(),
            lengths_for: -1,
        }
    }

    /// The Jellyfin servers this install plays with its own account
    /// (the app refreshes from its account store each drain).
    pub fn set_jellyfin_servers(&mut self, servers: Vec<String>) {
        self.jf_servers = servers;
        self.jf_revision = None;
    }

    pub(crate) fn refresh_jellyfin_servers(
        &mut self,
        revision: &std::sync::Arc<()>,
        linked: impl FnOnce() -> Vec<String>,
    ) -> bool {
        if !self.jf_revision.as_ref().is_some_and(|r| std::sync::Arc::ptr_eq(r, revision)) {
            self.set_jellyfin_servers(linked());
            self.jf_revision = Some(revision.clone());
        }
        !self.jf_servers.is_empty()
    }

    /// `report.jf` for [state] (Dart `_jfAccessFor`,
    /// session_coordinator.dart:1886-1895): every linked account
    /// that works, then how the current Jellyfin item plays here;
    /// sanitised to ≤8 entries, omitted when empty.
    fn jf_access_for(
        &self,
        state: &StateBroadcast,
        access: Option<bool>,
    ) -> Option<std::collections::BTreeMap<String, bool>> {
        let mut entries: Vec<(String, bool)> =
            self.jf_servers.iter().map(|id| (id.clone(), true)).collect();
        if let Some((server_id, media_id)) = &self.jf_current {
            if *media_id == state.media_id {
                // Silence leaves the previous report (or a capable peer's
                // pending hello) in place. Reserve a slot for this item.
                let allowed = self.jf_servers.contains(server_id) && access.unwrap_or(true);
                entries.retain(|(id, _)| id != server_id);
                entries.insert(0, (server_id.clone(), allowed));
            }
        }
        starsync_core::sanitize_jf_access(&entries)
    }

    pub fn clock(&self) -> &ClockSync {
        &self.clock
    }

    /// Now on the server's clock (Dart `Connection.serverNow`).
    pub fn server_now_ms(&self, now_ms: i64) -> i64 {
        self.clock.server_now(now_ms)
    }

    pub fn last_state(&self) -> Option<&StateBroadcast> {
        self.last_state.as_deref()
    }

    /// Keep a stable view across callbacks without copying media and queue data.
    pub(crate) fn room_snapshot(&self) -> Option<std::sync::Arc<StateBroadcast>> {
        self.last_state.clone()
    }

    /// An empty room only needs the next heartbeat. Keep the shorter
    /// polling interval for active playback, queue timers and reconnects.
    pub fn idle_wake_ms(&self, now_ms: i64) -> Option<u64> {
        if self.own_token.is_empty() || self.restart.is_some()
            || self.last_state.as_ref().is_some_and(|s| s.media.is_some() || !s.queue.is_empty())
        {
            return None;
        }
        let mut last = self.last_ping_at?;
        if self.last_state.is_some() {
            last = last.min(self.last_report_at?);
        }
        Some(last.saturating_add(1000).saturating_sub(now_ms).clamp(1, 1000) as u64)
    }

    pub fn own_member_id(&self) -> &str {
        &self.own_member_id
    }

    pub fn own_token(&self) -> &str {
        &self.own_token
    }

    /// The server this session dialled (the app feeds it from the
    /// connection's params each drain): `/m/`, `/j/` and `/r/` URLs
    /// are built against it with `own_token`.
    pub fn set_server_endpoint(&mut self, host: &str, port: u16) {
        if self.server_host != host { host.clone_into(&mut self.server_host); }
        self.server_port = port;
    }

    /// Whether this install's yt-dlp resolves page links (feeds
    /// the viewer plan's Unresolvable branch; Dart `_canResolve`).
    pub fn set_can_resolve_pages(&mut self, on: bool) {
        self.can_resolve_pages = on;
    }

    pub fn own_presence(&self) -> Presence {
        self.own_presence
    }

    pub fn chat_lines(&self) -> &[ChatNotice] {
        &self.chat_lines
    }

    pub fn notices(&self) -> &[String] {
        &self.notices
    }

    pub(crate) fn playback_unloaded(&self) -> bool {
        self.playback_unloaded
    }

    /// The sink is available on the next drain. Bind the request to the
    /// current item so a swap in that drain cannot reload its replacement.
    pub(crate) fn request_reload(&mut self) {
        if !self.playback_unloaded && self.restart.is_none() {
            self.reload_requested = self.last_state.as_ref()
                .filter(|s| s.media.is_some()).map(|s| s.media_id);
        }
    }

    /// Release the viewer only. The relay source and the room connection
    /// have independent lifetimes. A fresh diff on re-entry follows the
    /// latest broadcast even when media and event numbers never changed.
    fn unload_viewer(&mut self, sink: &mut dyn PlayerSink) {
        if self.opened_media_id.take().is_some() {
            // Cancels late page/Jellyfin opens and finalizes progress
            // before the real backend drops its mpv session.
            sink.stop();
        }
        self.diff.reset();
        self.was_play_allowed = false;
        self.seek_gate.reset();
        self.seek_retry.clear();
        self.pending_resume = None;
        self.pending_media_id = None;
        self.pending_media_note = None;
        self.jf_current = None;
        self.jf_blocked_sig = None;
        self.last_jf_tick_at = None;
        self.reset_live_tracking();
    }

    fn reset_live_tracking(&mut self) {
        self.live_follow.reset();
        self.live_for = -1;
        self.live_event_seen = -1;
        self.live_reload_at = None;
        self.live_reopen = None;
        self.live_loading = false;
        self.live_loading_since = None;
        self.live_back_at_live_until = None;
        self.live_seek_target = None;
        self.live_seek_next = None;
        self.live_seek_sent_at = None;
        self.live_start = None;
        self.live_window = starsync_core::LiveWindow::new();
        self.live_read = None;
        self.growing = false;
        self.lengths.clear();
        self.lengths_for = -1;
    }

    /// The merged activity log (chat + feed, oldest first) the chat
    /// panel renders behind its Activity toggle.
    pub fn feed_log(&self) -> &[FeedMessage] {
        &self.feed_log
    }

    /// Arrival ordinal of the first retained line. Chat and activity
    /// messages do not share a unique wire sequence.
    pub(crate) fn feed_base(&self) -> u64 {
        self.feed_base
    }

    /// Append one line to the activity log, keeping the last
    /// [`FEED_CAP`] (Dart `Notifier.notify`'s log append).
    fn push_feed_line(&mut self, line: FeedMessage) {
        self.feed_log.push(line);
        if self.feed_log.len() > FEED_CAP {
            let excess = self.feed_log.len() - FEED_CAP;
            self.feed_log.drain(..excess);
            self.feed_base += excess as u64;
        }
    }

    /// Append a server feed line. The textless `chat` dup is dropped
    /// (sync_client.dart `_addFeed`): the chat frame's synthesized
    /// line carries the text, one send one row.
    fn push_server_feed(&mut self, feed: &FeedMessage) {
        if feed.action != "chat" {
            self.push_feed_line(feed.clone());
        }
    }

    pub fn pending_media_note(&self) -> Option<&str> {
        self.pending_media_note.as_deref()
    }

    /// Drain queued notice events (see `notice_events`).
    pub fn take_notice_events(&mut self) -> Vec<crate::state::notify::NoticeEvent> {
        std::mem::take(&mut self.notice_events)
    }

    pub fn take_fun_requests(&mut self) -> Vec<String> {
        std::mem::take(&mut self.fun_requests)
    }

    pub fn feed_after(&self) -> i64 {
        self.feed_after
    }

    pub fn member_count(&self) -> usize {
        self.last_state.as_ref().map_or(0, |s| s.members.len())
    }

    /// Everyone in the room, as last broadcast (empty before any state).
    pub fn members(&self) -> &[starsync_core::Member] {
        self.last_state
            .as_ref()
            .map(|s| s.members.as_slice())
            .unwrap_or_default()
    }

    /// Whether the group currently waits for `member_id` (their BRB, or
    /// their video still loading — Dart `AvatarInfo.brb/activity`).
    pub fn is_waited_for(&self, member_id: &str) -> bool {
        let Some(hold) = self.last_state.as_ref().and_then(|s| s.hold.as_ref()) else {
            return false;
        };
        hold.brb.iter().chain(hold.video.iter()).any(|id| id == member_id)
    }

    /// The group transport word (`playing`/`held`/`finished`), if known.
    pub fn transport(&self) -> Option<&str> {
        self.last_state.as_ref().map(|s| s.transport.as_str())
    }

    /// Media duration from the last state (the seek bar's fallback
    /// before the player samples one).
    pub fn media_duration(&self) -> f64 {
        self.last_state
            .as_ref()
            .and_then(|s| s.media.as_ref())
            .map_or(0.0, |m| m.duration)
    }

    pub fn media_name(&self) -> Option<&str> {
        self.last_state
            .as_ref()
            .and_then(|s| s.media.as_ref())
            .map(|m| m.name.as_str())
            .filter(|name| !name.is_empty())
    }

    /// Names the group waits for (`state.hold`: BRB, then video) — the
    /// status line's "waiting for …".
    pub fn waiting_names(&self) -> Vec<String> {
        let Some(state) = self.last_state.as_ref() else {
            return Vec::new();
        };
        let Some(hold) = state.hold.as_ref() else {
            return Vec::new();
        };
        hold.members()
            .iter()
            .map(|id| {
                state
                    .members
                    .iter()
                    .find(|m| &m.id == id)
                    .map(|m| m.name.clone())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| id.clone())
            })
            .collect()
    }

    /// Feed one server frame (Dart's state/feed/chat/pong streams merged
    /// into one entry point). Returns frames to send back.
    pub fn on_server_msg(
        &mut self,
        msg: &ServerMsg,
        now_ms: i64,
        sink: &mut dyn PlayerSink,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        match msg {
            ServerMsg::Welcome(welcome) => {
                self.pending_resume = None;
                self.restart_welcome(welcome, now_ms);
                self.reload_requested = None;
                self.restart_online = true;
                self.own_member_id = welcome.member_id.clone();
                self.own_token = welcome.token.clone();
                // The 1 s heartbeat starts at the welcome (Dart's
                // `_online` starts its ping timer; the report ticker
                // likewise fires first after ~1 s).
                self.last_ping_at = Some(now_ms);
                self.last_report_at = Some(now_ms);
                let mut out = Vec::new();
                // A new member after a drop re-reports the standing the
                // server lost (BRB/AFK/out), Dart _onWelcome:2138. On the
                // first welcome own_presence is `in`, so nothing sends.
                let reassert = !welcome.resumed && self.own_presence != Presence::In;
                if reassert {
                    out.push(ClientMsg::Presence(PresenceIntent {
                        target: None,
                        state: self.own_presence,
                        reason: None,
                        resume: false,
                        extra: Default::default(),
                    }));
                }
                // Replay (sync_client.dart:152-170): only a welcome
                // from the same server instance replays its feed into
                // the log, marked replayed (logged, not toasted).
                let same_server =
                    !self.server_instance.is_empty() && welcome.instance == self.server_instance;
                for feed in &welcome.feed {
                    if feed.seq > self.feed_after {
                        self.feed_after = feed.seq;
                    }
                    if same_server {
                        let mut line = feed.clone();
                        line.replayed = true;
                        self.push_server_feed(&line);
                    }
                }
                self.server_instance = welcome.instance.clone();
                if let Some(state) = welcome.state.as_deref() {
                    // The fresh member snapshot predates our presence intent.
                    // Apply it locally before opening media. Subsequent broadcasts
                    // (and resumed welcomes) remain authoritative.
                    let mut adjusted;
                    let state = if reassert {
                        adjusted = state.clone();
                        if let Some(me) = adjusted.members.iter_mut().find(|m| m.id == self.own_member_id) {
                            me.presence = self.own_presence.wire().into();
                        }
                        &adjusted
                    } else {
                        state
                    };
                    out.extend(self.on_state(state, now_ms, sink));
                }
                out
            }
            ServerMsg::State(state) => self.on_state(state, now_ms, sink),
            ServerMsg::Pong(pong) => {
                self.clock.add(pong.client_ms, pong.server_ms, now_ms);
                Vec::new()
            }
            ServerMsg::Feed(feed) => {
                if feed.seq > self.feed_after {
                    self.feed_after = feed.seq;
                }
                // Who paused last, for the status pill ("Paused by
                // Bob"; session_coordinator.dart:1064-1065).
                if feed.action == "pause"
                    && feed.actor_id.as_deref().is_some_and(|id| id != "server")
                {
                    self.paused_by = feed.actor_id.clone();
                } else if feed.action == "play" {
                    self.paused_by = None;
                }
                // `cancel` from anyone: no continuation for that
                // media any more (queue_controller.dart:118-121).
                if feed.action == "advance-cancel" {
                    if let Some(state) = &self.last_state {
                        self.hidden_for = state.media_id;
                    }
                }
                // The notifier event (Dart `_onFeed`): the policy
                // decides toast/sound/attention in the app. The
                // queue-add picture hash comes from the state that
                // carries the item (`_addedThumb`): newest item of
                // that title by that member.
                let queue_thumb = if feed.action == "queue-add" {
                    self.last_state
                        .as_ref()
                        .and_then(|state| {
                            state.queue.iter().rev().find(|q| {
                                q.title == feed.target.as_deref().unwrap_or("")
                                    && (feed.actor_id.as_deref().unwrap_or("").is_empty()
                                        || q.by == feed.actor_id.as_deref().unwrap_or(""))
                            })
                        })
                        .map(|q| q.thumb.clone())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                // The activity log (everything is logged; the chat
                // dup is dropped by push_server_feed).
                self.push_server_feed(feed);
                // The textless chat dup carries no text; the Chat frame
                // (or the reason-bearing form below) is the notice.
                if feed.action == "chat" && feed.reason.is_empty() {
                    return Vec::new();
                }
                self.notice_events
                    .push(crate::state::notify::NoticeEvent::Feed {
                        feed: feed.clone(),
                        queue_thumb,
                    });
                // The textless chat dup is dropped (sync_client.dart:188:
                // chat text arrives on the chat frame).
                if feed.action != "chat" {
                    let mut parts: Vec<&str> = Vec::new();
                    if !feed.actor.is_empty() {
                        parts.push(feed.actor.as_str());
                    }
                    if !feed.action.is_empty() {
                        parts.push(feed.action.as_str());
                    }
                    if let Some(target) = feed.target.as_deref().filter(|t| !t.is_empty()) {
                        parts.push(target);
                    }
                    if !feed.reason.is_empty() {
                        parts.push(feed.reason.as_str());
                    }
                    let line = parts.join(" ").trim().to_owned();
                    if !line.is_empty() {
                        self.push_notice(line);
                    }
                }
                Vec::new()
            }
            ServerMsg::Captions(_) => Vec::new(), // handled alongside the local player
            ServerMsg::Chat(chat) => {
                if let Some(message) = crate::sync::fun::run_message(&chat.text) {
                    self.fun_requests.push(message.to_owned());
                    return Vec::new();
                }
                self.notice_events
                    .push(crate::state::notify::NoticeEvent::Chat(chat.clone()));
                // Synthesize the feed line Dart synthesizes from the
                // chat frame (sync_client.dart:248-256): actor/fromId,
                // action chat, reason = text, at = now.
                self.push_feed_line(FeedMessage {
                    actor: chat.from.clone(),
                    actor_id: (!chat.from_id.is_empty()).then(|| chat.from_id.clone()),
                    action: "chat".to_owned(),
                    reason: chat.text.clone(),
                    at: starsync_core::format_iso8601_utc_ms(now_ms),
                    ..FeedMessage::default()
                });
                self.chat_lines.push(chat.clone());
                if self.chat_lines.len() > CHAT_CAP {
                    let excess = self.chat_lines.len() - CHAT_CAP;
                    self.chat_lines.drain(..excess);
                }
                Vec::new()
            }
            ServerMsg::Nudge(nudge) => {
                self.notice_events
                    .push(crate::state::notify::NoticeEvent::Nudged(nudge.name.clone()));
                let who = if nudge.name.is_empty() {
                    "Someone".to_owned()
                } else {
                    nudge.name.clone()
                };
                self.push_notice(format!("{who} nudged you"));
                Vec::new()
            }
            ServerMsg::Err(frame) => {
                if !frame.message.is_empty() {
                    self.push_notice(frame.message.clone());
                    // Dart `_onError`: ServerRefused, sentence-cased.
                    let mut text = frame.message.clone();
                    if let Some(first) = text.get_mut(0..1) {
                        first.make_ascii_uppercase();
                    }
                    self.notice_events
                        .push(crate::state::notify::NoticeEvent::ServerRefused(text));
                }
                Vec::new()
            }
        }
    }

    /// A close suspends pending restart offers until the next welcome.
    pub fn on_link_event(
        &mut self,
        event: &LinkEvent,
        now_ms: i64,
        sink: &mut dyn PlayerSink,
    ) -> Vec<starsync_core::ClientMsg> {
        match event {
            LinkEvent::Frame(msg) => self.on_server_msg(msg, now_ms, sink),
            LinkEvent::Closed { .. } => {
                self.restart_online = false;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// The status note for media `media_id` that nothing opens yet.
    /// Reworded freely across states of the same media (waiting ->
    /// source gone), so it is assigned, not set-once.
    fn set_pending_note(&mut self, media_id: i64, note: &str) {
        self.pending_media_note = Some(note.to_owned());
        self.pending_media_id = Some(media_id);
    }

    fn push_notice(&mut self, line: String) {
        self.notices.push(line);
        if self.notices.len() > NOTICE_CAP {
            let excess = self.notices.len() - NOTICE_CAP;
            self.notices.drain(..excess);
        }
    }

    fn on_state(
        &mut self,
        state: &StateBroadcast,
        now_ms: i64,
        sink: &mut dyn PlayerSink,
    ) -> Vec<starsync_core::ClientMsg> {
        // Track our own standing as the server holds it (_trackSelf).
        if let Some(me) = state
            .members
            .iter()
            .find(|m| m.id == self.own_member_id && !self.own_member_id.is_empty())
        {
            self.own_presence = me.presence_parsed();
            let away = self.own_presence.is_out();
            if away && !self.playback_unloaded {
                self.unload_viewer(sink);
            }
            self.playback_unloaded = away;
        }

        // Keep presence current while waiting. An empty restart room
        // suspends media and queue changes only.
        if self.restart.is_some() && state.media.is_none() {
            self.last_state = Some(std::sync::Arc::new(state.clone()));
            return Vec::new();
        }
        let restored = self.land_restart(state, now_ms, sink);

        // Live resume note + per-media live tracking reset (Dart
        // `_noteLiveResume(_liveBefore, r)`; a new media starts the
        // growing-length watch and the stream-start cache over).
        let before = self.last_state.clone();
        self.note_live_resume(before.as_deref(), state, now_ms);
        if state.media.is_none() || is_live_state(state)
            || self.opened_media_id != Some(state.media_id)
        {
            self.recovery = None;
        }
        if before.as_ref().is_some_and(|p| {
            p.media_id != state.media_id || (p.media.is_some() && state.media.is_none())
        }) {
            // Invalidate seeks before the new source is ready to open.
            self.seek_gate.reset();
            self.seek_retry.clear();
            self.reset_live_tracking();
        } else if self.live_seek_target.is_some_and(|t| state.event_id > t.event_id) {
            self.live_seek_target = None;
        }

        // Up next (queue_controller.dart `_onState` :397-415): prune,
        // put up what the server asks of us, decide the continuation.
        // (The countdown and warm-preload are display/app concerns.)
        self.queue_prune(state, now_ms);
        let mut queue_out = restored;
        queue_out.extend(self.queue_on_state(state, now_ms));
        queue_out.extend(self.resume_on_swap(state, now_ms));

        self.apply_viewer(state, now_ms, sink, false);
        queue_out
    }

    fn apply_viewer(
        &mut self,
        state: &StateBroadcast,
        now_ms: i64,
        sink: &mut dyn PlayerSink,
        reload: bool,
    ) {
        let server_now = self.clock.server_now(now_ms);
        let server_pos = server_position_at(state, server_now);
        let new_event = state.event_id != self.last_event_id;
        self.last_event_id = state.event_id;

        // Media handling (the pipeline's plan -> open step, viewer
        // side): core's plan decides where this app reads the media
        // from — a direct link, the server's `/j/…` or a member's
        // `/r/…` for a Jellyfin ref, a relay's `/r/…` URL (once live),
        // or the hosted file's `/m/…`. A new mediaId opens; a relay
        // that is not live yet (or a Jellyfin item with no route) only
        // sets the pending note until a later state opens it; no
        // media stops what plays.
        let mut relay_down = false;
        match &state.media {
            Some(media) => {
                // The backend opens a live media live (never
                // cache-paused at its edge).
                sink.set_live_hint(media.live);
                let relay_live = !media.relay.as_ref().is_some_and(|relay|
                    starsync_core::relay_waits_for_source(&state.members, relay));
                sink.set_member_relay_live(relay_live);
                // Claim a pending origin when the state names this
                // member as the relay's source (media_pipeline.dart
                // plan(), :400-405); the claimed (media id, origin)
                // pair then feeds this and later states of that media.
                if let Some(relay) = media.relay.as_ref() {
                    if !relay.source.is_empty() && relay.source == self.own_member_id {
                        // An in-flight state can still name us as source of
                        // the previous episode after we sent the next swap.
                        let new_media = !self.last_state.as_ref().is_some_and(|s| s.media_id == state.media_id);
                        let matches_pick = match &self.pending_origin {
                            Some(MediaOrigin::Jellyfin { ref_, .. }) => {
                                new_media && media.jellyfin.as_ref().is_some_and(|item| {
                                    item.server_id == ref_.server_id
                                        && item.item_id == ref_.item_id
                                        && item.media_source_id == ref_.media_source_id
                                })
                            }
                            _ => new_media,
                        };
                        if matches_pick && let Some(pending) = self.pending_origin.take() {
                            self.active_origin = Some((state.media_id, pending));
                        }
                    }
                }
                let endpoint = ServerEndpoint {
                    host: self.server_host.clone(),
                    port: self.server_port,
                    token: self.own_token.clone(),
                };
                let self_id = self.own_member_id.clone();
                let claimed_origin: Option<MediaOrigin> = self
                    .active_origin
                    .as_ref()
                    .filter(|(id, _)| *id == state.media_id)
                    .map(|(_, origin)| origin.clone());
                let jf_servers = &self.jf_servers;
                let plan = plan_viewer_media(&ViewerPlanInput {
                    media: Some(media),
                    media_id: state.media_id,
                    state_relay: state.relay,
                    members: &state.members,
                    self_id: &self_id,
                    server: &endpoint,
                    can_resolve_pages: self.can_resolve_pages,
                    own_jellyfin: &|id: &str| jf_servers.iter().any(|s| s == id),
                    origin: claimed_origin.as_ref(),
                });
                if let ViewerSource::Jellyfin { ref_, .. } = &plan {
                    self.jf_current = Some((ref_.server_id.clone(), state.media_id));
                }
                // Serving follows the plan (media_pipeline.dart
                // switchTo :439-450): own file/link starts this
                // member's relay source for a new media id; any other
                // plan for a media we serve stops it.
                // Flutter relay_feeder.dart: wait for an account report from
                // capable peers. A failed resolve reports an explicit false.
                let link = claimed_origin.as_ref().filter(|_| !media.live && matches!(plan, ViewerSource::OwnLink { .. }));
                sink.select_link(state.media_id, media.relay.as_ref().map_or("", |r| r.queue_id.as_str()), link);
                let guest = match (&plan, &claimed_origin) {
                    (ViewerSource::Jellyfin { ref_, origin: true, .. },
                     Some(MediaOrigin::Jellyfin { ref_: ours, .. }))
                        if ref_.server_id == ours.server_id && ref_.item_id == ours.item_id
                            && ref_.media_source_id == ours.media_source_id => {
                        !state.relay && state.members.iter().any(|m| {
                            if m.id == self_id || !starsync_core::delivery::is_present(m) {
                                return false;
                            }
                            let waiting = m.caps.as_ref().is_some_and(|caps| caps.jellyfin)
                                && m.jf.as_ref().is_none_or(|jf| jf.is_empty());
                            !waiting && m.jf.as_ref().and_then(|jf| jf.get(&ref_.server_id)) != Some(&true)
                        })
                    }
                    _ => false,
                };
                // A local refresh never changes who serves the room.
                if guest || matches!(plan, ViewerSource::OwnFile { .. } | ViewerSource::OwnLink { .. }) {
                    if !reload && self.serving_media_id != Some(state.media_id) {
                        if let Some(origin) = claimed_origin.clone() {
                            self.source_actions.push(SourceAction::Start {
                                origin,
                                name: media.name.clone(),
                                duration: media.duration,
                            });
                            self.serving_media_id = Some(state.media_id);
                        }
                    }
                } else if !reload {
                    if self.serving_media_id.take().is_some() {
                        self.source_actions.push(SourceAction::Stop);
                    }
                }
                // Keep source planning above this gate. People watching
                // our upload still need it when this viewer sits out.
                if self.playback_unloaded {
                    self.jf_current = None;
                    self.last_state = Some(std::sync::Arc::new(state.clone()));
                    return;
                }
                let is_opened = self.opened_media_id == Some(state.media_id);
                // Own-account Jellyfin goes through the sink's
                // resolve step (async PlaybackInfo in the app):
                // Dart `openJellyfin` tries this install's account
                // first, then the fallbacks below. Handled here so
                // the URL arms below only see relay/blocked plans.
                let mut jellyfin_handled = false;
                if let ViewerSource::Jellyfin {
                    ref_,
                    own_account,
                    server_login,
                    member_relay,
                    ..
                } = &plan
                {
                    if *own_account && !is_opened {
                        let sig = (
                            state.media_id,
                            ref_.server_id.clone(),
                            self.jf_servers.clone(),
                        );
                        if self.jf_blocked_sig.as_ref() != Some(&sig) {
                            let origin_link = match &claimed_origin {
                                Some(MediaOrigin::Jellyfin { link, .. }) => link.clone(),
                                _ => None,
                            };
                            self.opened_member_relay = false;
                            sink.open_jellyfin(
                                ref_,
                                server_login.as_deref(),
                                member_relay.as_deref(),
                                origin_link.as_deref(),
                            );
                            jellyfin_handled = true;
                            match sink.jellyfin_blocked_message() {
                                Some(message) => {
                                    self.jf_blocked_sig = Some(sig);
                                    self.set_pending_note(state.media_id, &message);
                                }
                                None => {
                                    self.opened_media_id = Some(state.media_id);
                                    self.diff.reset();
                                    self.seek_gate.reset();
                                    self.pending_media_note = None;
                                    self.pending_media_id = None;
                                    sink.seek(server_pos);
                                }
                            }
                        } else {
                            jellyfin_handled = true;
                        }
                    }
                }
                let open_url: Option<String> = if jellyfin_handled {
                    None
                } else {
                    match &plan {
                    // Own file/link: played direct here (the file
                    // itself; the link through the sink's resolver),
                    // served to everyone else through the relay.
                    ViewerSource::Direct { url, .. }
                    | ViewerSource::ServerFile { url }
                    | ViewerSource::OwnLink { url } => Some(url.clone()),
                    ViewerSource::OwnFile { path } => Some(path.clone()),
                    ViewerSource::Relayed { url, waiting, .. } if !waiting => Some(url.clone()),
                    ViewerSource::Relayed { fetch, .. } => {
                        if !is_opened {
                            self.set_pending_note(
                                state.media_id,
                                if *fetch {
                                    WAITING_SERVER_NOTE
                                } else {
                                    WAITING_SOURCE_NOTE
                                },
                            );
                        }
                        None
                    }
                    // An early /r/ open can fail before the sender arrives
                    // and leave this media id marked open for the whole swap.
                    ViewerSource::Jellyfin {
                        server_login: None,
                        member_relay: Some(_),
                        ..
                    } if !is_opened && !relay_live => {
                        self.set_pending_note(state.media_id, WAITING_SOURCE_NOTE);
                        None
                    }
                    ViewerSource::Jellyfin {
                        server_login: Some(url),
                        ..
                    }
                    | ViewerSource::Jellyfin {
                        member_relay: Some(url),
                        ..
                    } => Some(url.clone()),
                    ViewerSource::Jellyfin { .. } => {
                        if !is_opened {
                            self.set_pending_note(state.media_id, JELLYFIN_BLOCKED_NOTE);
                        }
                        None
                    }
                    ViewerSource::Unresolvable { reason } => {
                        if !is_opened {
                            self.set_pending_note(state.media_id, reason);
                        }
                        None
                    }
                    ViewerSource::None => {
                        if !is_opened {
                            self.set_pending_note(state.media_id, PENDING_MEDIA_NOTE);
                        }
                        None
                    }
                    }
                };
                if let Some(url) = open_url {
                    if !is_opened {
                        self.opened_member_relay = matches!(&plan,
                            ViewerSource::Relayed { fetch: false, .. }
                            | ViewerSource::Jellyfin { server_login: None, member_relay: Some(_), .. }
                        );
                        if reload {
                            sink.open_fresh(&url);
                        } else {
                            sink.open(&url);
                        }
                        self.opened_media_id = Some(state.media_id);
                        self.diff.reset();
                        self.seek_gate.reset();
                        self.pending_media_note = None;
                        self.pending_media_id = None;
                        // Land at the group's moment at once; the diff's
                        // first-broadcast branch below sets transport.
                        // Live positions are stream time, not player
                        // time: the follow step below seeks instead.
                        // A relay may already be down at open. Let the
                        // first diff put its seek through recovery once.
                        if !media.live && !self.opened_member_relay {
                            sink.seek(server_pos);
                        }
                    }
                }
                // The opened relay's source went gone mid-play: keep
                // playing the buffered bytes, say so in the status;
                // the note clears when the source is back.
                if self.opened_media_id == Some(state.media_id) {
                    let reads_relay = self.opened_member_relay || sink.jellyfin_member_relay();
                    relay_down = reads_relay && media.relay.as_ref().is_some_and(|r| {
                        !r.fetch && r.source != self.own_member_id && (r.source_gone || !r.live)
                    });
                    if relay_down {
                        self.pending_media_note = Some(SOURCE_GONE_NOTE.to_owned());
                        self.pending_media_id = Some(state.media_id);
                    } else if self.pending_media_note.as_deref() == Some(SOURCE_GONE_NOTE) {
                        self.pending_media_note = None;
                        self.pending_media_id = None;
                    }
                }
                // Jellyfin progress transport (Dart
                // `_jellyfinTransport`): finished stops the
                // reporter, anything else (re)starts it.
                if self
                    .jf_current
                    .as_ref()
                    .is_some_and(|(_, mid)| *mid == state.media_id)
                {
                    if state.transport == "finished" {
                        sink.jellyfin_finished(state.position);
                    } else {
                        sink.jellyfin_resumed();
                    }
                }
            }
            None => {
                sink.select_link(state.media_id, "", None);
                self.jf_current = None;
                if self.serving_media_id.take().is_some() {
                    self.source_actions.push(SourceAction::Stop);
                }
                if self.opened_media_id.is_some() {
                    sink.stop();
                    self.opened_media_id = None;
                }
                self.pending_media_note = None;
                self.pending_media_id = None;
            }
        }

        if self.playback_unloaded {
            self.last_state = Some(std::sync::Arc::new(state.clone()));
            return;
        }
        self.seek_gate.observe(state, &self.own_member_id.clone());

        // A live stream: no diff; the player plays or pauses with the
        // group, kept on the group's point in stream time (Dart
        // `_applyLive`, session_coordinator.dart:888-980).
        if is_live_state(state) {
            self.apply_live(state, now_ms, sink);
            self.last_state = Some(std::sync::Arc::new(state.clone()));
            return;
        }

        // The diff, with Dart _applyState's allowance/gate stripping
        // (:850-876). Recovery must respect the local scrub gate.
        let allowed = local_play_allowed(state, &self.own_member_id);
        let position = sink.position();
        let mut actions = self.diff.diff(state, position, server_now);
        if state.transport == "playing" && !allowed {
            actions.retain(|a| !matches!(a, PlayerAction::Transport { .. }));
            actions.push(PlayerAction::Transport { playing: false });
        }
        if allowed && !self.was_play_allowed && state.transport == "playing" {
            actions.retain(|a| !matches!(a, PlayerAction::Transport { .. }));
            actions.push(PlayerAction::Seek(server_pos));
            actions.push(PlayerAction::Transport { playing: true });
        }
        self.was_play_allowed = allowed;

        let own_echo = new_event && self.seek_gate.is_own_echo(state, &self.own_member_id);
        let local_seek = self.seek_gate.holds_player(now_ms) || own_echo;
        if local_seek {
            actions.retain(|a| !matches!(a, PlayerAction::Seek(_)));
        }

        if relay_down {
            let recovery = self.recovery.get_or_insert_with(Default::default);
            if local_seek {
                recovery.user_sought();
            }
            recovery.filter(&mut actions, position, sink.buffered_secs());
        } else if let Some(done) = self.recovery.take()
            && !local_seek && state.transport != "finished"
        {
            done.restore(&mut actions, position, sink.buffered_secs(), server_pos);
        }

        if actions.iter().any(|a| matches!(a, PlayerAction::Seek(_))) {
            self.seek_retry
                .note_applied_seek(state.event_id, now_ms);
        }
        for action in actions {
            match action {
                PlayerAction::Seek(pos) => sink.seek(pos),
                PlayerAction::Transport { playing } => {
                    if playing {
                        sink.play();
                    } else {
                        sink.pause();
                    }
                }
                PlayerAction::Rate(rate) => sink.set_rate(rate),
            }
        }

        self.last_state = Some(std::sync::Arc::new(state.clone()));
    }

    /// A live stream in a state (Dart `_applyLive`,
    /// session_coordinator.dart:888-980): no diff; the player plays or
    /// pauses with the group, kept on the group's point in stream
    /// time ([`LiveFollow`]); at `finished` it stops where it is.
    fn apply_live(&mut self, state: &StateBroadcast, now_ms: i64, sink: &mut dyn PlayerSink) {
        // Whatever comes after it starts from a fresh diff.
        self.diff.reset();
        self.was_play_allowed = false;
        if self.live_for != state.media_id {
            self.live_for = state.media_id;
            self.live_follow.reset();
            self.live_seek_target = None;
            self.set_live_loading(false, now_ms);
        }
        if self.opened_media_id != Some(state.media_id) {
            return;
        }
        if state.transport == "finished" {
            if sink.is_playing() {
                sink.pause();
            }
            return;
        }
        // At the stream's end the player stays there (its reports say
        // so; a play would start the now finished playlist over).
        if sink.completed() {
            return;
        }
        if self.live_start.is_none() {
            self.live_start = sink.stream_start();
        }
        // Not read yet (an open just loaded): nothing to compare.
        let Some(start) = self.live_start else {
            return;
        };
        let playing = state.transport == "playing";
        // Held at 0: no live point yet (the first report sets it), so
        // it plays to report one.
        let no_point = !playing && state.position <= 0.0;
        // This member's own seek the server has not echoed yet: the
        // player stays where it went.
        let server_now = self.clock.server_now(now_ms);
        let group = match self.live_seek_target {
            Some(target) if state.event_id <= target.event_id => {
                self.live_seek_now(now_ms)
            }
            _ if playing => Some(server_position_at(state, server_now)),
            _ if no_point => None,
            _ => Some(state.position),
        };
        // A new point that is not this member's own seek (its player
        // is there already): followed at once, whatever an earlier
        // seek still settles.
        if state.event_id != self.live_event_seen {
            self.live_event_seen = state.event_id;
            if state.seek_by.as_deref() != Some(self.own_member_id.as_str()) {
                self.live_follow.moved();
            }
        }
        self.live_window_maybe_read(sink);
        let clock = now_ms as f64 / 1000.0;
        let rewind = self.live_window.from_at(clock).is_some();
        let step = self.live_follow.step(
            group,
            sink.position() + start,
            start,
            &sink.cached_ranges(),
            now_ms,
            rewind,
            !playing && !no_point,
        );
        // Out of what mpv holds, and the stream can be rewound: opened
        // again at the group's point in this player (no new resolve),
        // once per point, then every 30 s at most.
        if step.reload && rewind && group.is_some() {
            let due = match &self.live_reopen {
                None => true,
                Some((media_id, event_id, at)) => {
                    *media_id != state.media_id
                        || *event_id != state.event_id
                        || now_ms - at > 30_000
                }
            };
            if due {
                if let Some(back) = self.live_window.segments_back(group.unwrap(), clock) {
                    self.live_reopen = Some((state.media_id, state.event_id, now_ms));
                    self.live_follow.reset();
                    self.set_live_loading(true, now_ms);
                    self.reopen_live_here(sink, back);
                }
            } else {
                // Opened again for this point already (this member's
                // own seek): the seek there once it loads need not wait.
                self.live_follow.moved();
            }
            return;
        }
        if step.reload {
            let due = self.live_reload_at.is_none_or(|at| now_ms - at > 30_000);
            if due {
                self.live_reload_at = Some(now_ms);
                self.live_start = None;
                sink.reload_video();
                return;
            }
        }
        let play = playing || no_point;
        if sink.is_playing() != play {
            if play {
                sink.play();
            } else {
                sink.pause();
            }
        }
        self.apply_live_actions(&step.actions, sink);
    }

    /// Live-follow actions to the player (Dart `playback.apply`'s
    /// seek guard, playback_controller.dart:638: a seek already
    /// landed within half a second is not sent again).
    fn apply_live_actions(&self, actions: &[PlayerAction], sink: &mut dyn PlayerSink) {
        for action in actions {
            match action {
                PlayerAction::Seek(pos) => {
                    if (sink.position() - pos).abs() >= 0.5 {
                        sink.seek(*pos);
                    }
                }
                PlayerAction::Transport { playing } => {
                    if *playing {
                        sink.play();
                    } else {
                        sink.pause();
                    }
                }
                PlayerAction::Rate(rate) => sink.set_rate(*rate),
            }
        }
    }

    /// Every second on a live stream (Dart `_tickLive`,
    /// session_coordinator.dart:990-1008): this member's seek and the
    /// loading state end once the player is there (or after a while).
    /// (The paused live point running on needs no clock here: every
    /// live read takes `now_ms` explicitly.)
    fn tick_live(&mut self, now_ms: i64, sink: &mut dyn PlayerSink) {
        if self.live_back_at_live_until.is_some_and(|until| now_ms >= until) {
            self.live_back_at_live_until = None;
        }
        let Some(state) = self.last_state.as_ref() else {
            return;
        };
        if !is_live_state(state) {
            return;
        }
        if self.live_start.is_none() && self.opened_media_id == Some(state.media_id) {
            self.live_start = sink.stream_start();
        }
        let own = match self.live_start {
            Some(start) if self.opened_media_id == Some(state.media_id) => {
                Some(sink.position() + start)
            }
            _ => None,
        };
        if let Some(target) = self.live_seek_target {
            let pending = self.live_seek_now(now_ms).unwrap_or(target.at);
            let landed = own.is_some_and(|o| (o - pending).abs() < 1.5);
            if landed || now_ms - target.since_ms > 15_000 {
                self.live_seek_target = None;
            }
        }
        if self.live_loading && self.live_seek_target.is_none() {
            let group = if state.transport == "playing" {
                server_position_at(state, self.clock.server_now(now_ms))
            } else {
                state.position
            };
            let landed = own.is_some_and(|o| (o - group).abs() < 1.5);
            let since = self.live_loading_since.unwrap_or(now_ms);
            if landed || now_ms - since > 15_000 {
                self.set_live_loading(false, now_ms);
            }
        }
    }

    /// The 1 s heartbeat (Dart's coordinator ticker + connection ping):
    /// clock ping, position report, user-seek settle, seek-landed retry.
    pub fn tick(
        &mut self,
        now_ms: i64,
        sink: &mut dyn PlayerSink,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        let mut out = Vec::new();
        // A live media opens live when its resolution lands (the
        // hint rides the drain; the sink also reads a resolved
        // page's own `is_live`).
        if let Some(state) = &self.last_state {
            sink.set_live_hint(is_live_state(state));
        }
        // Re-plan only local playback. Replaying a broadcast here would
        // also process queue, resume and restart actions a second time.
        if let Some(id) = self.reload_requested.take()
            && !self.playback_unloaded && self.restart.is_none()
            && let Some(state) = self.last_state.clone()
            && state.media_id == id && state.media.is_some()
        {
            self.unload_viewer(sink);
            self.recovery = None;
            self.apply_viewer(&state, now_ms, sink, true);
        }
        // A finished page resolution opens now, before anything
        // reads the player (report position, retry target below).
        sink.poll_pending();
        // A Jellyfin resolve that settled blocked since the state
        // that started it: say so, and free the media id so a later
        // account change retries (Dart `_onAccountsChanged`).
        if let Some((server_id, media_id)) = &self.jf_current {
            let media_id = *media_id;
            let for_current = self
                .last_state
                .as_ref()
                .is_some_and(|s| s.media_id == media_id);
            if for_current {
                if let Some(message) = sink.jellyfin_blocked_message() {
                    if self.opened_media_id == Some(media_id) {
                        self.opened_media_id = None;
                    }
                    if !self.jf_blocked_sig.as_ref().is_some_and(|(id, server, linked)| {
                        *id == media_id && server == server_id && *linked == self.jf_servers
                    }) {
                        self.jf_blocked_sig = Some((media_id, server_id.clone(), self.jf_servers.clone()));
                        self.set_pending_note(media_id, &message);
                    }
                }
            }
        }
        if self.own_token.is_empty() {
            return out;
        }

        if self.restart.is_some() {
            out.extend(self.restart_tick(now_ms, sink));
            if self.restart.is_some() {
                if self.last_ping_at.is_none_or(|t| now_ms - t >= 1_000) {
                    self.last_ping_at = Some(now_ms);
                    out.push(ClientMsg::Ping(starsync_core::PingMessage { client_ms: now_ms }));
                }
                return out;
            }
        }

        // The Jellyfin watch/progress heartbeat (~1 s, Dart
        // `_tickJellyfin`): only for the media this member holds.
        if self.last_jf_tick_at.is_none_or(|t| now_ms - t >= 1_000) {
            if let Some(state) = self.last_state.as_ref() {
                let is_current = self
                    .jf_current
                    .as_ref()
                    .is_some_and(|(_, mid)| *mid == state.media_id);
                if is_current {
                    self.last_jf_tick_at = Some(now_ms);
                    let playing_here = state.transport == "playing"
                        && local_play_allowed(state, &self.own_member_id);
                    let present = self.own_presence == Presence::In;
                    sink.jellyfin_tick(now_ms, playing_here, present);
                }
            }
        }

        if self.last_ping_at.is_none_or(|t| now_ms - t >= 1_000) {
            self.last_ping_at = Some(now_ms);
            out.push(ClientMsg::Ping(starsync_core::PingMessage {
                client_ms: now_ms,
            }));
        }

        if let Some(settled) = self.seek_gate.take_settled(now_ms) {
            let position = flush_position(settled.position, sink.position(), sink.is_playing());
            out.push(ClientMsg::Seek(SeekIntent {
                position,
                seq: settled.seq,
                extra: Default::default(),
            }));
        }

        self.tick_live(now_ms, sink);
        // A queued live seek flushes once the seeks stopped for the
        // gap (Dart's `_liveSeekTimer`): the moment run on since
        // while the group plays.
        if self
            .live_seek_next
            .is_some_and(|next| now_ms - next.since_ms >= starsync_core::constants::SEEK_DEBOUNCE_MS)
        {
            let next = self.live_seek_next.take().expect("checked above");
            let position = if next.running {
                next.at + (now_ms - next.since_ms).max(0) as f64 / 1000.0
            } else {
                next.at
            };
            self.live_seek_sent_at = Some(now_ms);
            out.push(ClientMsg::Seek(SeekIntent {
                position,
                seq: 0,
                extra: Default::default(),
            }));
        }

        if let Some(state) = self.last_state.as_ref() {
            let server_now = self.clock.server_now(now_ms);
            // Live positions use stream time. Only VOD retries player-time seeks.
            let live = is_live_state(state);
            let holds = self.opened_media_id == Some(state.media_id);
            let target = server_position_at(state, server_now);
            // A worker opened after the first state diff. Live starts
            // before its stream clock is known. A hold at zero needs
            // playback to establish the room's first live point.
            let just_opened = sink.take_just_opened();
            if holds && just_opened && live {
                let play = state.transport == "playing"
                    || (state.transport != "finished" && state.position <= 0.0);
                if play && !sink.completed() {
                    sink.play();
                } else {
                    sink.pause();
                }
            } else if holds && just_opened {
                sink.seek(target);
                // The fresh player may have opened playing; the room's
                // transport decides both ways (the first diff ran
                // before this late open existed, so a paused/held room
                // must pause it here or mpv autoplays out of turn).
                let should_play =
                    state.transport == "playing" && local_play_allowed(state, &self.own_member_id);
                if should_play {
                    sink.play();
                } else {
                    sink.pause();
                }
            }
            let gate_holds = self.seek_gate.holds_player(now_ms);
            if let Some(retry_to) = self.seek_retry.check_with_position(
                now_ms,
                state.event_id,
                gate_holds,
                self.recovery.is_some(),
                || sink.position(),
                target,
            ) {
                if holds && !live {
                    sink.seek(retry_to);
                }
            }
        }

        if self.last_report_at.is_none_or(|t| now_ms - t >= 1_000) {
            if let Some(state) = self.last_state.clone() {
                self.last_report_at = Some(now_ms);
                let holds = self.opened_media_id == Some(state.media_id);
                let error = sink.take_error().map(|e| {
                    e.chars()
                        .take(MAX_MEMBER_ERROR_LENGTH as usize)
                        .collect::<String>()
                });
                // A retry above may have moved the player. Sample afresh for
                // this report and use that same position to check recovery.
                let position = if holds { sink.position() } else { 0.0 };
                let duration = if holds { sink.duration() } else { 0.0 };
                let starved = self.recovery.as_ref().is_some_and(|r| {
                    r.starved(position, server_position_at(&state, self.clock.server_now(now_ms)))
                });
                let buffered = if holds && !starved {
                    sink.buffered_secs().max(0.0)
                } else {
                    0.0
                };
                // A length that keeps growing is live (Dart
                // `PlaybackController.growing` on the duration
                // stream; sampled here on the 1 s report tick, at
                // most 64 like Dart).
                if holds && duration > 0.0 && !self.growing {
                    if self.lengths_for != state.media_id {
                        self.lengths_for = state.media_id;
                        self.lengths.clear();
                    }
                    if self.lengths.len() < 64 {
                        self.lengths.push(duration);
                        if starsync_core::grows_like_live(&self.lengths) {
                            self.growing = true;
                        }
                    }
                }
                // A live stream (or one this player found growing):
                // positions in stream time with this player's edge; a
                // length only once the player reached the end
                // (Dart `_sendReport`, :1110-1133; PROTOCOL "Live").
                let live = is_live_state(&state);
                let mut live_reported = false;
                if holds && (live || self.growing) {
                    if self.live_start.is_none() {
                        self.live_start = sink.stream_start();
                    }
                    if let Some(start) = self.live_start {
                        let own = position + start;
                        let ended = sink.completed();
                        let edge = if !ended && duration > 0.0 && duration.is_finite() {
                            duration + start
                        } else {
                            0.0
                        };
                        self.live_window_maybe_read(sink);
                        let clock = now_ms as f64 / 1000.0;
                        self.live_window.note_edge(edge, own, clock);
                        let from = if ended {
                            None
                        } else {
                            self.live_window.from_at(clock).filter(|f| *f > 0.0)
                        };
                        out.push(ClientMsg::Report(ReportMessage {
                            position: own,
                            buffered,
                            event_id: state.event_id,
                            duration: (ended && own > 0.0).then_some(own),
                            media_id: Some(state.media_id),
                            jf: self.jf_access_for(&state, sink.jellyfin_access()),
                            error: error.clone(),
                            edge: (edge > 0.0).then_some(edge),
                            from,
                            extra: Default::default(),
                        }));
                        live_reported = true;
                    }
                    // No stream start read yet: fall through to the
                    // plain report below (its duration stays
                    // suppressed while live/growing, as in Dart).
                }
                if !live_reported {
                    out.push(ClientMsg::Report(ReportMessage {
                        position,
                        buffered,
                        event_id: state.event_id,
                        // A live stream's growing length is no end.
                        duration: (holds && duration > 0.0 && !live && !self.growing)
                            .then_some(duration),
                        media_id: Some(if holds { state.media_id } else { 0 }),
                        jf: self.jf_access_for(&state, sink.jellyfin_access()),
                        error,
                        edge: None,
                        from: None,
                        extra: Default::default(),
                    }));
                }
            }
        }
        out
    }

    // -- User intents --------------------------------------------------

    /// The play button (Dart `togglePlay`, :1310-1320): out rejoins,
    /// else toggle the group's wish.
    pub fn user_play_pause(&mut self, _now_ms: i64) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        if self.own_presence.is_out() {
            self.own_presence = Presence::In;
            return vec![ClientMsg::Presence(PresenceIntent {
                target: None,
                state: Presence::In,
                reason: None,
                resume: false,
                extra: Default::default(),
            })];
        }
        let wants_play = self
            .last_state
            .as_ref()
            .is_some_and(|s| s.wants_play());
        vec![if wants_play {
            ClientMsg::Pause
        } else {
            ClientMsg::Play
        }]
    }

    /// Every user seek (Dart `_userSeek`, :1266-1279): the player moves
    /// at once (scrub preview), the server hears one debounced `seek`
    /// from `tick` once the user stops.
    pub fn user_seek(
        &mut self,
        position: f64,
        now_ms: i64,
        sink: &mut dyn PlayerSink,
    ) -> Vec<starsync_core::ClientMsg> {
        if !position.is_finite() || position < 0.0 {
            return Vec::new();
        }
        if self.last_state.is_none() || self.opened_media_id.is_none() {
            return Vec::new();
        }
        // Live: the player time is no group time; rewinds go through
        // [`Coordinator::seek_live`] (Dart `_userSeek`, :1269-1270).
        if self.last_state.as_deref().is_some_and(is_live_state) {
            return Vec::new();
        }
        self.pending_resume = None;
        self.seek_gate.request(position, now_ms);
        self.seek_retry.clear();
        if let Some(recovery) = &mut self.recovery {
            recovery.user_sought();
        }
        sink.seek(position);
        Vec::new()
    }

    /// Seeks the live stream for everyone to [stream_time] (the
    /// stream's own time, within `state.liveFrom` and the live
    /// point; at or past the live point the group goes back to live,
    /// and plays). This player goes there at once when its cache
    /// holds that moment, else it opens the stream again there at
    /// once (a brief loading state); the server hears it at once,
    /// and while it keeps moving (a drag) the last once it stops.
    /// The wire value is [stream_time] as given (Dart `_sendLiveSeek`
    /// sends the unclamped time; the server clamps to `liveFrom`).
    /// Dart `seekLive`, session_coordinator.dart:1375-1385.
    pub fn seek_live(
        &mut self,
        stream_time: f64,
        now_ms: i64,
        sink: &mut dyn PlayerSink,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        let Some(state) = self.last_state.clone() else {
            return Vec::new();
        };
        if self.playback_unloaded || !is_live_state(&state) || state.transport == "finished" {
            return Vec::new();
        }
        let server_now = self.clock.server_now(now_ms);
        let Some(target) = starsync_core::clamp_live_seek(&state, stream_time, server_now) else {
            return Vec::new();
        };
        self.seek_live_here(&state, target, now_ms, sink);
        let running = starsync_core::seek_goes_live(&state, stream_time, server_now)
            || state.transport == "playing";
        self.send_live_seek(stream_time, running, now_ms)
    }

    /// This player to [target] (stream time) now, ahead of the
    /// server (Dart `_seekLiveHere`, :1388-1418). Structural note:
    /// Dart waits for the reopen to load, then re-applies the state
    /// so the follow step seeks in the new cache; here the next
    /// state/tick follow step does the same on its own.
    fn seek_live_here(
        &mut self,
        state: &StateBroadcast,
        target: f64,
        now_ms: i64,
        sink: &mut dyn PlayerSink,
    ) {
        if self.live_start.is_none() {
            self.live_start = sink.stream_start();
        }
        let Some(start) = self.live_start else {
            return;
        };
        if self.opened_media_id != Some(state.media_id) || sink.completed() {
            return;
        }
        let server_now = self.clock.server_now(now_ms);
        let to_live = target >= starsync_core::live_top_of(state, server_now) - 1.0;
        // Go live plays; a seek keeps the group's play or pause.
        self.live_seek_target = Some(LiveSeekTarget {
            at: target,
            since_ms: now_ms,
            running: to_live || state.transport == "playing",
            event_id: state.event_id,
        });
        let at = target - start;
        if starsync_core::LiveFollow::holds(&sink.cached_ranges(), at) {
            self.live_follow.note_seek(now_ms);
            sink.seek(at);
            return;
        }
        self.live_window_maybe_read(sink);
        let clock = now_ms as f64 / 1000.0;
        let Some(back) = self.live_window.segments_back(target, clock) else {
            return;
        };
        // The state that follows (this seek's) finds the cache holding it.
        self.live_reopen = Some((state.media_id, state.event_id + 1, now_ms));
        self.live_follow.reset();
        self.set_live_loading(true, now_ms);
        self.reopen_live_here(sink, back);
    }

    /// [stream_time] to the server: at once, or, while seeks keep
    /// coming (a drag), the last once they stop for the gap
    /// (`SEEK_DEBOUNCE_MS`); [running]: the moment runs on since
    /// (the group plays), flushed by the tick (Dart `_sendLiveSeek`,
    /// :1423-1442).
    fn send_live_seek(
        &mut self,
        stream_time: f64,
        running: bool,
        now_ms: i64,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        if self.live_seek_next.is_none()
            && self
                .live_seek_sent_at
                .is_none_or(|last| now_ms - last >= starsync_core::constants::SEEK_DEBOUNCE_MS)
        {
            self.live_seek_sent_at = Some(now_ms);
            return vec![ClientMsg::Seek(SeekIntent {
                position: stream_time,
                seq: 0,
                extra: Default::default(),
            })];
        }
        self.live_seek_next = Some(LiveSeekNext { at: stream_time, since_ms: now_ms, running });
        Vec::new()
    }

    /// Go live: the group back to the live point (and playing)
    /// (Dart `goLive`, :1444-1449 — a seek past the top, which the
    /// server reads as back-to-live).
    pub fn go_live(
        &mut self,
        now_ms: i64,
        sink: &mut dyn PlayerSink,
    ) -> Vec<starsync_core::ClientMsg> {
        let Some(state) = self.last_state.clone() else {
            return Vec::new();
        };
        if self.playback_unloaded || !is_live_state(&state) || state.transport == "finished" {
            return Vec::new();
        }
        let top = starsync_core::live_top_of(&state, self.clock.server_now(now_ms));
        self.seek_live(top + 60.0, now_ms, sink)
    }

    /// Arrow keys: relative to a seek still in flight, so repeated
    /// presses add up. Live: within the window everyone can rewind
    /// (Dart `nudge`, :1453-1469).
    pub fn nudge(
        &mut self,
        delta_secs: f64,
        now_ms: i64,
        sink: &mut dyn PlayerSink,
    ) -> Vec<starsync_core::ClientMsg> {
        let Some(state) = self.last_state.clone() else {
            return Vec::new();
        };
        if self.opened_media_id.is_none() {
            return Vec::new();
        }
        if is_live_state(&state) {
            if state.live_from > 0.0 && state.transport != "finished" {
                let base = self
                    .live_seek_now(now_ms)
                    .unwrap_or(server_position_at(&state, self.clock.server_now(now_ms)));
                let target = base + delta_secs;
                return self.seek_live(
                    if target < state.live_from { state.live_from } else { target },
                    now_ms,
                    sink,
                );
            }
            return Vec::new();
        }
        let base = self
            .seek_gate
            .target()
            .unwrap_or(server_position_at(&state, self.clock.server_now(now_ms)));
        let target = base + delta_secs;
        if target.is_nan() {
            return Vec::new();
        }
        self.user_seek(if target < 0.0 { 0.0 } else { target }, now_ms, sink)
    }

    /// Self BRB on/off (Dart `brb`/`back`, :1325-1341). `resume` rides
    /// only when the group was playing at the press (`brbKeepPlay`).
    pub fn set_brb(&mut self, on: bool, was_playing: bool) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        if on {
            self.own_presence = Presence::Brb;
            vec![ClientMsg::Presence(PresenceIntent {
                target: None,
                state: Presence::Brb,
                reason: None,
                resume: was_playing,
                extra: Default::default(),
            })]
        } else if self.own_presence.is_out() {
            // Back from AFK/out joins (Dart `back` -> `join`).
            self.own_presence = Presence::In;
            vec![ClientMsg::Presence(PresenceIntent {
                target: None,
                state: Presence::In,
                reason: None,
                resume: false,
                extra: Default::default(),
            })]
        } else if self.own_presence == Presence::Brb {
            self.own_presence = Presence::In;
            vec![ClientMsg::Presence(PresenceIntent {
                target: None,
                state: Presence::In,
                reason: None,
                resume: false,
                extra: Default::default(),
            })]
        } else {
            Vec::new()
        }
    }

    /// A mid-session profile change (Dart `ProfileIntent` via
    /// `Profile.push`, identity.dart:117-120+182-215): absent keeps
    /// the old value; `""` avatar/colour clears it. The shapes are
    /// normalized here so every caller agrees: the name is trimmed
    /// and capped at 32 chars (empty becomes "unchanged" — Dart's
    /// `setName` never pushes an empty name); the colour is cleaned
    /// with `clean_member_color`, so `""` or anything invalid clears
    /// it; the avatar goes out as given (the caller owns the base64
    /// cap, `avatarWireBase64`). Nothing to change: no frame.
    pub fn profile_intent(
        &mut self,
        name: Option<&str>,
        avatar: Option<&str>,
        color: Option<&str>,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        let name = name.and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.chars().take(32).collect::<String>())
            }
        });
        let avatar = avatar.map(str::to_owned);
        let color = color.map(|raw| starsync_core::protocol::clean_member_color(raw));
        if name.is_none() && avatar.is_none() && color.is_none() {
            return Vec::new();
        }
        vec![ClientMsg::Profile(starsync_core::ProfileIntent {
            name,
            avatar,
            color,
            extra: Default::default(),
        })]
    }

    /// Chat out (Dart `sendChat`, :1498-1505): blanks dropped, cut at
    /// 500 characters (`MAX_CHAT_LENGTH`).
    pub fn send_chat(&mut self, text: &str) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        if text.trim().is_empty() {
            return Vec::new();
        }
        let cut: String = text.chars().take(500).collect();
        vec![ClientMsg::Chat(ChatMessage {
            text: cut,
            extra: Default::default(),
        })]
    }

    /// "Wait for X" (Dart `waitFor`, :1345-1349): set their presence
    /// BRB (self widens to no target, as Dart's `''` encodes).
    pub fn wait_for(&mut self, target: &str) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        if target.is_empty() {
            return Vec::new();
        }
        let wire_target = if target == self.own_member_id {
            None
        } else {
            Some(target.to_owned())
        };
        vec![ClientMsg::Presence(PresenceIntent {
            target: wire_target,
            state: Presence::Brb,
            reason: None,
            resume: false,
            extra: Default::default(),
        })]
    }

    /// "Don't wait for X" (Dart `dontWaitFor`, :1353-1357): continue
    /// without that member.
    pub fn dont_wait_for(&mut self, target: &str) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        if target.is_empty() {
            return Vec::new();
        }
        vec![ClientMsg::Continue(ContinueIntent {
            target: Some(target.to_owned()),
            extra: Default::default(),
        })]
    }

    /// Set out (Dart `goOut`, :1516-1522): `None` is self; anyone may
    /// set anyone out. (`in` on others is forbidden by the protocol —
    /// there is deliberately no bring-back-others method.)
    pub fn set_out(&mut self, target: Option<&str>) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        let wire_target = target
            .filter(|id| !id.is_empty() && *id != self.own_member_id)
            .map(str::to_owned);
        vec![ClientMsg::Presence(PresenceIntent {
            target: wire_target,
            state: Presence::Out,
            reason: None,
            resume: false,
            extra: Default::default(),
        })]
    }

    /// Self AFK (Dart `_tickAfk`'s `afk` step,
    /// session_coordinator.dart:1215-1217): the app's AfkWatch
    /// decided; standing follows at once (the state echoes it).
    pub fn set_afk_self(&mut self) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        self.own_presence = Presence::Afk;
        vec![ClientMsg::Presence(PresenceIntent {
            target: None,
            state: Presence::Afk,
            reason: None,
            resume: false,
            extra: Default::default(),
        })]
    }

    /// Self out with a reason (Dart `goOut(null, reason)`): the
    /// minimised auto-out and the mini player's close (`closed`).
    pub fn set_out_self(&mut self, reason: Option<PresenceReason>) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        self.own_presence = Presence::Out;
        vec![ClientMsg::Presence(PresenceIntent {
            target: None,
            state: Presence::Out,
            reason,
            resume: false,
            extra: Default::default(),
        })]
    }

    /// Back from AFK/out (Dart `join`, :1526-1531): self `in`, only
    /// while we stand out.
    pub fn join_self(&mut self) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        if !self.own_presence.is_out() {
            return Vec::new();
        }
        self.own_presence = Presence::In;
        vec![ClientMsg::Presence(PresenceIntent {
            target: None,
            state: Presence::In,
            reason: None,
            resume: false,
            extra: Default::default(),
        })]
    }

    /// Poke a member (Dart `nudgeMember`, :1534-1538): never self.
    pub fn nudge_member(&mut self, target: &str) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        if target.is_empty() || target == self.own_member_id {
            return Vec::new();
        }
        vec![ClientMsg::Nudge(starsync_core::NudgeIntent {
            target: target.to_owned(),
            extra: Default::default(),
        })]
    }

    /// Drain pending serve/stop actions for the source channel
    /// (the app applies them after each coordinator drain; see
    /// [`SourceAction`]).
    pub fn take_source_actions(&mut self) -> Vec<SourceAction> {
        std::mem::take(&mut self.source_actions)
    }

    /// Whether this member is alone in the room (Dart `alone`,
    /// session_coordinator.dart:334-337): no state yet, or every
    /// other member gone.
    pub fn is_alone(&self) -> bool {
        match &self.last_state {
            Some(state) => alone_in(&state.members, &self.own_member_id),
            None => true,
        }
    }

    fn supersede_serving(&mut self) {
        // A new user pick wins over the automatic offer, even if the
        // restarted server reuses the previous media number.
        if let Some(hold) = &mut self.restart {
            hold.cancel();
        }
        self.pending_resume = None;
        self.pending_origin = None;
        self.active_origin = None;
        if self.serving_media_id.take().is_some() {
            self.source_actions.push(SourceAction::Stop);
        }
    }

    /// Put a file on this computer up, relayed (Dart `swapFile`,
    /// session_coordinator.dart:1767-1779): the swap names only
    /// `{name, size, relay:{}}` — never a URL or path — and this
    /// member serves the bytes; its own playback opens the file
    /// itself once the state claims the origin. A file decision is
    /// always Relay (core `file_swap_decision`).
    pub fn swap_file(
        &mut self,
        path: &str,
        name: &str,
        size: i64,
    ) -> Vec<starsync_core::ClientMsg> {
        self.swap_file_q(path, name, size, None, None)
    }

    /// Put a file up on this app's own server (Dart `swapFile`'s
    /// `hostFile` branch): the server's control channel already made it
    /// the hosted file (`set_local_file`); the swap names it by the
    /// server's name and size with no relay, so every viewer (this app
    /// included) reads `/m/...` from the server.
    pub fn swap_file_hosted(
        &mut self,
        name: &str,
        size: i64,
        ref_: Option<serde_json::Value>,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        self.supersede_serving();
        self.pending_origin = None;
        vec![ClientMsg::Swap(starsync_core::SwapIntent {
            media: starsync_core::Media {
                name: name.to_owned(),
                size,
                ref_,
                duration: 0.0,
                url: None,
                jellyfin: None,
                relay: None,
                ..starsync_core::Media::default()
            },
            queue_id: None,
            restore: None,
            extra: Default::default(),
        })]
    }

    pub(crate) fn swap_file_q(
        &mut self,
        path: &str,
        name: &str,
        size: i64,
        queue_id: Option<&str>,
        ref_: Option<serde_json::Value>,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        debug_assert_eq!(file_swap_decision(), starsync_core::SwapDecision::Relay);
        self.supersede_serving();
        self.pending_origin = Some(MediaOrigin::File {
            path: path.to_owned(),
        });
        vec![ClientMsg::Swap(starsync_core::SwapIntent {
            media: starsync_core::Media {
                name: name.to_owned(),
                size,
                ref_,
                duration: 0.0,
                url: None,
                relay: Some(starsync_core::MediaRelay::default()),
                ..starsync_core::Media::default()
            },
            queue_id: queue_id.map(str::to_owned),
            restore: None,
            extra: Default::default(),
        })]
    }

    /// Put a link up through this member ("through me", Dart
    /// `swapLink` relay-me branch, session_coordinator.dart:
    /// 1674-1717): the swap carries the tracks' specs and summed
    /// size, never the URL (the server drops `url` beside a relay
    /// anyway); this member serves the tracks' bytes and plays the
    /// link itself once the state claims the origin. The app probes
    /// the link first (`media::MediaOpener::start_probe`) and calls
    /// this with what the probe learned.
    pub fn swap_link_relayed(
        &mut self,
        url: &str,
        name: &str,
        size: i64,
        tracks: &[starsync_core::LinkTrackSource],
    ) -> Vec<starsync_core::ClientMsg> {
        self.swap_link_relayed_q(url, name, size, tracks, None)
    }

    fn swap_link_relayed_q(
        &mut self,
        url: &str,
        name: &str,
        size: i64,
        tracks: &[starsync_core::LinkTrackSource],
        queue_id: Option<&str>,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        self.supersede_serving();
        self.pending_origin = Some(MediaOrigin::Link {
            url: url.to_owned(),
            tracks: tracks.to_vec(),
        });
        let specs = if tracks.len() == 1 && tracks[0].pieces.is_none() {
            Vec::new()
        } else {
            tracks.iter().map(|t| starsync_core::RelayTrackSpec::new(
                if t.kind == "audio" { "audio" } else { "video" }, t.pieces.is_some()
            )).collect()
        };
        vec![ClientMsg::Swap(starsync_core::SwapIntent {
            media: starsync_core::Media {
                name: name.to_owned(),
                size,
                duration: 0.0,
                url: None,
                relay: Some(starsync_core::MediaRelay {
                    tracks: specs,
                    ..starsync_core::MediaRelay::default()
                }),
                ..starsync_core::Media::default()
            },
            queue_id: queue_id.map(str::to_owned),
            restore: None,
            extra: Default::default(),
        })]
    }

    /// Put a direct-link media up ("Change video": the URL goes up
    /// as-is; each app's sink resolves page URLs through its own
    /// yt-dlp when the state comes back). The through-me path is
    /// [`Self::swap_link_relayed`].
    pub fn swap_url(&mut self, url: &str) -> Vec<starsync_core::ClientMsg> {
        self.swap_url_q(url, None)
    }

    fn swap_url_q(&mut self, url: &str, queue_id: Option<&str>) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        let url = url.trim();
        if url.is_empty() {
            return Vec::new();
        }
        self.supersede_serving();
        let tail = url
            .split(['?', '#'])
            .next()
            .unwrap_or(url)
            .rsplit('/')
            .next()
            .unwrap_or("");
        let name = if tail.is_empty() { url } else { tail };
        vec![ClientMsg::Swap(starsync_core::SwapIntent {
            media: starsync_core::Media {
                name: name.to_owned(),
                url: Some(url.to_owned()),
                ..starsync_core::Media::default()
            },
            queue_id: queue_id.map(str::to_owned),
            restore: None,
            extra: Default::default(),
        })]
    }

    /// Put a link up for the server to fetch ("Server fetches it",
    /// Dart `swapLink` server branch, session_coordinator.dart:
    /// 1720-1733): the swap carries the URL with `relay:{fetch:true}`
    /// — the server downloads it once with its own yt-dlp; this
    /// member serves nothing. The caller checks the server-password
    /// rule first (Dart `serverHasPassword`, queue_controller.dart:
    /// 261): an open server refuses fetches.
    pub fn swap_link_server_fetch(
        &mut self,
        url: &str,
        name: &str,
        size: i64,
        queue_id: Option<&str>,
    ) -> Vec<starsync_core::ClientMsg> {
        self.server_fetch_swap(Some(url.trim().to_owned()), name, size, queue_id, None)
    }

    fn server_fetch_swap(
        &mut self,
        url: Option<String>,
        name: &str,
        size: i64,
        queue_id: Option<&str>,
        ref_: Option<serde_json::Value>,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        self.supersede_serving();
        vec![ClientMsg::Swap(starsync_core::SwapIntent {
            media: starsync_core::Media {
                name: name.to_owned(),
                size,
                duration: 0.0,
                url,
                ref_,
                relay: Some(starsync_core::MediaRelay {
                    fetch: true,
                    ..starsync_core::MediaRelay::default()
                }),
                ..starsync_core::Media::default()
            },
            queue_id: queue_id.map(str::to_owned),
            restore: None,
            extra: Default::default(),
        })]
    }

    /// Put a Jellyfin item up by ref, relayed by this member (Dart
    /// `swapJellyfin` and the `swapLink` jellyfin branch,
    /// session_coordinator.dart:1647-1652,1747-1751): the swap
    /// carries the ref, never a URL or path, plus an empty relay;
    /// this member plays it with its own account (or, for a pasted
    /// link, the [link] it stays keyed by) once the state claims
    /// the origin. The app builds the ref (`mediaForLink`).
    pub fn swap_jellyfin(
        &mut self,
        ref_: &starsync_core::JellyfinRef,
        link: Option<&str>,
    ) -> Vec<starsync_core::ClientMsg> {
        self.swap_jellyfin_q(ref_, link, None, None)
    }

    fn swap_jellyfin_q(
        &mut self,
        ref_: &starsync_core::JellyfinRef,
        link: Option<&str>,
        queue_id: Option<&str>,
        identity: Option<serde_json::Value>,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        self.supersede_serving();
        self.pending_origin = Some(MediaOrigin::Jellyfin {
            ref_: ref_.clone(),
            link: link.map(str::to_owned),
        });
        vec![ClientMsg::Swap(starsync_core::SwapIntent {
            media: starsync_core::Media {
                name: if ref_.title.is_empty() {
                    "Jellyfin item".to_owned()
                } else {
                    ref_.title.clone()
                },
                size: 0,
                duration: 0.0,
                url: None,
                jellyfin: Some(ref_.clone()),
                ref_: identity,
                relay: Some(starsync_core::MediaRelay::default()),
                ..starsync_core::Media::default()
            },
            queue_id: queue_id.map(str::to_owned),
            restore: None,
            extra: Default::default(),
        })]
    }

    /// Leave the session now (Dart `leave(bye: true)`): one `bye`
    /// frame; the connection drops the socket after it.
    pub fn leave(&mut self) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        self.supersede_serving();
        self.active_origin = None;
        vec![ClientMsg::Bye]
    }

    /// A Space-gesture action applied (Dart `space_key.dart:92-111`).
    pub fn apply_space_action(
        &mut self,
        action: SpaceAction,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        match action {
            SpaceAction::Pause => vec![ClientMsg::Pause],
            SpaceAction::Play => vec![ClientMsg::Play],
            SpaceAction::BrbKeepPlay => self.set_brb(true, true),
            SpaceAction::BrbKeepPause | SpaceAction::BrbToo => self.set_brb(true, false),
            SpaceAction::Back => self.set_brb(false, false),
            SpaceAction::ContinueWithout => vec![ClientMsg::Continue(ContinueIntent {
                target: None,
                extra: Default::default(),
            })],
        }
    }

    // -- Up next (queue_controller.dart) ------------------------------

    /// The auto-advance setting gate for the continuation (Dart
    /// `settings.autoAdvance`, default true).
    pub fn set_auto_advance(&mut self, on: bool) {
        self.auto_advance = on;
    }

    /// Who paused last (the status pill's "Paused by …"; Dart
    /// `pausedBy`).
    pub fn paused_by(&self) -> Option<&str> {
        self.paused_by.as_deref()
    }

    // -- Live streams (Dart `live`/`liveBehind`/`liveLoading`/…) -----

    /// What plays is a live stream (`media.live`).
    pub fn is_live(&self) -> bool {
        self.last_state.as_deref().is_some_and(is_live_state)
    }

    /// This player opens the live stream again at a seek's moment.
    pub fn live_loading(&self) -> bool {
        self.live_loading
    }

    /// A paused live stream nobody can rewind just went on at the
    /// live point (the pill says so for a few seconds).
    pub fn live_back_at_live(&self, now_ms: i64) -> bool {
        self.live_back_at_live_until.is_some_and(|until| now_ms < until)
    }

    /// Whether this player found the open media's length growing
    /// like a live stream's (Dart `PlaybackController.growing`).
    pub fn growing(&self) -> bool {
        self.growing
    }

    /// The stream time of this player's 0, as read once for the
    /// current live media (Dart `PlaybackController.knownStreamStart`).
    pub fn live_stream_start(&self) -> Option<f64> {
        self.live_start
    }

    /// The live point of the last state at [now_ms] (Dart
    /// `_liveTopOf`): where the group would be without a rewind or a
    /// pause. `None` when nothing plays.
    pub fn live_top(&self, now_ms: i64) -> Option<f64> {
        self.last_state
            .as_ref()
            .map(|s| starsync_core::live_top_of(s, self.clock.server_now(now_ms)))
    }

    /// Stream time of this member's live seek now, running on while
    /// the group plays (Dart `_liveSeekNow`); `None` without one.
    pub fn live_seek_now(&self, now_ms: i64) -> Option<f64> {
        self.live_seek_target.map(|t| {
            if t.running {
                t.at + (now_ms - t.since_ms).max(0) as f64 / 1000.0
            } else {
                t.at
            }
        })
    }

    /// How far the group watches the live stream behind its live
    /// point (a rewind, a pause), seconds; 0 at live or not live
    /// (Dart `liveBehind`; a seek of this member counts at once).
    pub fn live_behind(&self, now_ms: i64) -> f64 {
        let Some(state) = &self.last_state else {
            return 0.0;
        };
        if !is_live_state(state) || state.transport == "finished" {
            return 0.0;
        }
        let server_now = self.clock.server_now(now_ms);
        match self.live_seek_now(now_ms) {
            None => starsync_core::sync_rules::live_behind_at(state, server_now),
            Some(at) => (starsync_core::live_top_of(state, server_now) - at).max(0.0),
        }
    }

    fn set_live_loading(&mut self, on: bool, now_ms: i64) {
        self.live_loading = on;
        self.live_loading_since = on.then_some(now_ms);
    }

    /// Read the live playlist's window once per URL (Dart
    /// `_applyLive`'s `window.read(...)`; the fetch is the sink's).
    fn live_window_maybe_read(&mut self, sink: &mut dyn PlayerSink) {
        let Some((url, headers)) = sink.live_load() else {
            return;
        };
        let url = starsync_core::playlist_url_of(&url);
        if self.live_window.needs_read(&url) {
            // Invalidate the previous window immediately. Replacing the receiver
            // discards late answers, including after switching back to a URL.
            self.live_window.note_read(&url, None);
            let (tx, rx) = std::sync::mpsc::channel();
            self.live_read = Some(rx);
            sink.start_live_window_read(url.clone(), headers, tx);
        }
        if let Some(rx) = &self.live_read {
            match rx.try_recv() {
                Ok(window) => self.live_window.note_read(&url, window),
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
            self.live_read = None;
        }
    }

    /// Open the live stream again in this player [back] segments
    /// behind its edge (Dart `playback.reopenLive`): the new open
    /// reads its stream start afresh, the window is kept.
    fn reopen_live_here(&mut self, sink: &mut dyn PlayerSink, back: i64) {
        if sink.reopen_live(back) {
            self.live_start = None;
            self.lengths.clear();
            self.lengths_for = -1;
        }
    }

    /// A paused live stream nobody can rewind went on at the live
    /// point: the pill says so for a few seconds (Dart
    /// `_noteLiveResume`, session_coordinator.dart:1012-1020).
    fn note_live_resume(&mut self, before: Option<&StateBroadcast>, state: &StateBroadcast, now_ms: i64) {
        let Some(before) = before else { return };
        if self.playback_unloaded || !is_live_state(state) || before.media_id != state.media_id {
            return;
        }
        if before.transport != "held" || before.position <= 0.0 || state.transport != "playing" {
            return;
        }
        if state.live_from > 0.0 || state.behind > 0.0 {
            return;
        }
        let server_now = self.clock.server_now(now_ms);
        if starsync_core::sync_rules::live_behind_at(before, server_now) < 2.0 {
            return;
        }
        self.live_back_at_live_until = Some(now_ms + 5_000);
    }

    /// The origin this member serves for the current media, when
    /// claimed (the continuation's "our own file" check).
    pub fn own_origin_for_current(&self) -> Option<MediaOrigin> {
        let media_id = self.last_state.as_ref().map(|s| s.media_id)?;
        match &self.active_origin {
            Some((id, origin)) if *id == media_id => Some(origin.clone()),
            _ => match &self.pending_origin {
                Some(origin)
                    if self
                        .last_state
                        .as_ref()
                        .and_then(|s| s.media.as_ref())
                        .is_some_and(|m| {
                            m.relay
                                .as_ref()
                                .is_some_and(|r| r.source == self.own_member_id)
                        }) =>
                {
                    Some(origin.clone())
                }
                _ => None,
            },
        }
    }

    /// The link this member passes on for the current media, when
    /// it is the claimed origin (Dart `currentLink`'s own branch,
    /// session_coordinator.dart:1596-1597).
    pub fn own_passed_link(&self) -> Option<String> {
        let media_id = self.last_state.as_ref().map(|s| s.media_id)?;
        match self.active_origin.as_ref() {
            Some((id, MediaOrigin::Link { url, .. })) if *id == media_id => Some(url.clone()),
            _ => None,
        }
    }

    /// A manual relay may become a queue item on the server. Keep
    /// its private source locally until normal queue pruning runs.
    pub(crate) fn stage_queue_fallback(
        &mut self, swap: &mut starsync_core::SwapIntent, key: String, now_ms: i64,
    ) {
        let Some(origin) = self.pending_origin.clone() else { return };
        let key = match &origin {
            MediaOrigin::File { .. } => format!("f_{key}"),
            MediaOrigin::Link { .. } => format!("l_{key}"),
            _ => return,
        };
        self.register_queue_local(&key, origin, now_ms);
        swap.extra.insert("queueKey".into(), key.into());
    }

    /// Remember what an adder-only item stands for on this machine
    /// (Dart `_local`, queue_controller.dart:98-100): the app calls
    /// this when it builds a through/file add (and `queue_add` too).
    pub fn register_queue_local(&mut self, key: &str, origin: MediaOrigin, now_ms: i64) {
        if !key.is_empty() {
            self.queue_local.insert(key.to_owned(), (origin, now_ms));
        }
    }

    /// The origin this machine keeps for [key], if any.
    pub fn queue_local_origin(&self, key: &str) -> Option<&MediaOrigin> {
        self.queue_local.get(key).map(|(origin, _)| origin)
    }

    /// [item]'s link as this app may hand it out (Dart `linkOf`,
    /// queue_controller.dart:323-330): a direct link (in the state),
    /// or our own passed-on link. Null otherwise.
    pub fn queue_link_of(&self, item: &starsync_core::QueueItem) -> Option<String> {
        use starsync_core::QueueHow;
        match item.how {
            QueueHow::Direct => item.media.url.clone().filter(|u| !u.is_empty()),
            QueueHow::Through if item.by == self.own_member_id && !self.own_member_id.is_empty() => {
                match self.queue_local_origin(&item.key) {
                    Some(MediaOrigin::Link { url, .. }) => Some(url.clone()),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn queue_prune(&mut self, state: &StateBroadcast, now_ms: i64) {
        // Dart `_prune` (:420-429): performing marks after 25 s; local
        // picks no longer queued after a minute.
        self.queue_performing.retain(|_, at| now_ms - *at <= 25_000);
        let keys: std::collections::HashSet<&str> =
            state.queue.iter().map(|q| q.key.as_str()).collect();
        self.queue_local
            .retain(|key, (_, at)| keys.contains(key.as_str()) || now_ms - *at <= 60_000);
    }

    /// Per state (queue_controller.dart `_onState`): the server asks
    /// for an item (`queuePlay`) — the app that puts it up does; then
    /// the continuation decision (`_continue`'s gates, minus knowing
    /// what comes next, which the app resolves).
    fn queue_on_state(
        &mut self,
        state: &StateBroadcast,
        now_ms: i64,
    ) -> Vec<starsync_core::ClientMsg> {
        let mut out = Vec::new();
        if let Some(play_id) = &state.queue_play {
            if let Some(item) = state.queue.iter().find(|q| &q.id == play_id).cloned() {
                let performer = starsync_core::whats_next::queue_performer(
                    &item.performer_input(),
                    &state.members,
                    &state.queue_pass,
                );
                if performer.id.as_deref() == Some(self.own_member_id.as_str())
                    && !self.own_member_id.is_empty()
                {
                    out.extend(self.queue_perform(&item, now_ms));
                }
            }
        }
        // `_continue` (:512-545) gates: setting on, media up, not
        // already continued/hidden for it, no auto item queued for
        // it yet, and we may add it (who put it up, else the first
        // member present). The app then resolves the next episode
        // (jellyfin adjacent / file next) and calls
        // `queue_add_continuation`.
        self.continuation_pending = None;
        if self.auto_advance && state.media.is_some() {
            let id = state.media_id;
            if self.continued_for != id && self.hidden_for != id {
                if state.queue.iter().any(|q| q.auto && q.for_media == id) {
                    self.continued_for = id;
                } else {
                    let swap_by = state.media.as_ref().and_then(|m| m.swap_by.clone());
                    if starsync_core::whats_next::may_add_continuation(
                        &self.own_member_id.clone(),
                        swap_by.as_deref(),
                        &state.members,
                    ) {
                        self.continuation_pending = Some(id);
                    }
                }
            }
        }
        out
    }

    /// The media id this member may add the continuation for right
    /// now (see `queue_on_state`); the app resolves what comes next
    /// and answers with `queue_add_continuation` (or
    /// `note_continuation_done` when there is none).
    pub fn continuation_request(&self) -> Option<i64> {
        self.continuation_pending
    }

    pub fn continuation_hidden(&self, media_id: i64) -> bool {
        self.hidden_for == media_id
    }

    /// Mark the continuation of [media_id] settled without adding
    /// one (a file with no next episode; Dart sets `_continuedFor`
    /// before its finder runs, queue_controller.dart:533).
    pub fn note_continuation_done(&mut self, media_id: i64) {
        self.continued_for = media_id;
        if self.continuation_pending == Some(media_id) {
            self.continuation_pending = None;
        }
    }

    /// Add [item] to Up next (`add`, at the end or `next` first;
    /// Dart `QueueController.add`'s send, :167). [local] registers
    /// what an adder-only item stands for here.
    pub fn queue_add(
        &mut self,
        item: starsync_core::QueueItem,
        next: bool,
        thumb_b64: &str,
        local: Option<MediaOrigin>,
        now_ms: i64,
    ) -> Vec<starsync_core::ClientMsg> {
        if let Some(local) = local {
            self.register_queue_local(&item.key.clone(), local, now_ms);
        }
        vec![starsync_core::ClientMsg::Queue(starsync_core::QueueIntent::add(
            item,
            next,
            thumb_b64,
        ))]
    }

    /// Add the continuation of [media_id] (`auto` + `for`; Dart
    /// `_addContinuation`, :547-561): marks it so it is not added
    /// twice for this media.
    pub fn queue_add_continuation(
        &mut self,
        media_id: i64,
        mut item: starsync_core::QueueItem,
        thumb_b64: &str,
        local: Option<MediaOrigin>,
        now_ms: i64,
    ) -> Vec<starsync_core::ClientMsg> {
        item.auto = true;
        item.for_media = media_id;
        self.continued_for = media_id;
        if self.continuation_pending == Some(media_id) {
            self.continuation_pending = None;
        }
        self.queue_add(item, false, thumb_b64, local, now_ms)
    }

    /// Move [id] to index [to] (Dart `QueueController.move`, :340-343).
    pub fn queue_move(&mut self, id: &str, to: i64) -> Vec<starsync_core::ClientMsg> {
        vec![starsync_core::ClientMsg::Queue(
            starsync_core::QueueIntent::move_to(id, to),
        )]
    }

    /// Remove [id] (Dart `QueueController.remove`, :345-348);
    /// [why] set when it is skipped because it cannot play.
    pub fn queue_remove(&mut self, id: &str, why: &str) -> Vec<starsync_core::ClientMsg> {
        vec![starsync_core::ClientMsg::Queue(
            starsync_core::QueueIntent::remove(id, why),
        )]
    }

    /// Cancel the countdown and the continuation for everyone
    /// (Dart `QueueController.cancelCountdown`, :373-376).
    pub fn queue_cancel(&mut self) -> Vec<starsync_core::ClientMsg> {
        vec![starsync_core::ClientMsg::Queue(
            starsync_core::QueueIntent::cancel(),
        )]
    }

    /// "Clear" under "Continues with" (Dart `clearContinuation`,
    /// :380-384): the continuation goes for everyone and does not
    /// come back for this media.
    pub fn queue_clear_continuation(&mut self) -> Vec<starsync_core::ClientMsg> {
        if let Some(state) = &self.last_state {
            self.hidden_for = state.media_id;
        }
        self.queue_cancel()
    }

    /// Play [id] now (Dart `playNow`, :352-362): this app puts it up
    /// when it is the one that can, else it asks the server.
    pub fn queue_play_now(
        &mut self,
        id: &str,
        now_ms: i64,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        let Some(state) = self.last_state.clone() else {
            return Vec::new();
        };
        let Some(item) = state.queue.iter().find(|q| q.id == id).cloned() else {
            return Vec::new();
        };
        let performer = starsync_core::whats_next::queue_performer(
            &item.performer_input(),
            &state.members,
            &[],
        );
        if performer.id.as_deref() == Some(self.own_member_id.as_str())
            && !self.own_member_id.is_empty()
        {
            self.queue_perform(&item, now_ms)
        } else {
            vec![ClientMsg::Queue(starsync_core::QueueIntent::play(id))]
        }
    }

    /// Play what comes next now (Dart `QueueController.skip`,
    /// :366-369): Up next's first item, else the continuation.
    pub fn queue_skip(&mut self, now_ms: i64) -> Vec<starsync_core::ClientMsg> {
        let head = self
            .last_state
            .as_ref()
            .and_then(|s| s.queue.first())
            .map(|q| q.id.clone());
        match head {
            Some(id) => self.queue_play_now(&id, now_ms),
            None => Vec::new(),
        }
    }

    /// Put [item] up from here, once while in flight (Dart
    /// `_perform`/`_swapTo`, :565-609). When it cannot play after
    /// all, it is taken off with the reason.
    fn queue_perform(
        &mut self,
        item: &starsync_core::QueueItem,
        now_ms: i64,
    ) -> Vec<starsync_core::ClientMsg> {
        use starsync_core::ClientMsg;
        if self.queue_performing.contains_key(&item.id) {
            return Vec::new();
        }
        self.queue_performing.insert(item.id.clone(), now_ms);
        use starsync_core::QueueHow;
        let swapped: Result<Vec<ClientMsg>, String> = match item.how {
            QueueHow::Jellyfin => {
                let Some(ref_) = item.media.jellyfin.clone() else {
                    return self.queue_perform_failed(item, "no Jellyfin account here for it");
                };
                if !self.jf_servers.iter().any(|id| id == &ref_.server_id) {
                    return self.queue_perform_failed(item, "no Jellyfin account here for it");
                }
                Ok(self.swap_jellyfin_q(&ref_, None, Some(&item.id), item.media.ref_.clone()))
            }
            QueueHow::Direct => {
                let Some(url) = item.media.url.clone().filter(|u| !u.is_empty()) else {
                    return self.queue_perform_failed(item, "no link");
                };
                Ok(self.swap_url_q(&url, Some(&item.id)))
            }
            // The relay keeps the private URL and restores it by queue ID.
            // Older servers may still include the URL in the broadcast.
            QueueHow::Server => Ok(self.server_fetch_swap(
                item.media.url.as_deref().map(|url| url.trim().to_owned()),
                &item.media.name,
                item.media.size,
                Some(&item.id),
                item.media.ref_.clone(),
            )),
            QueueHow::Through | QueueHow::File => {
                let Some(origin) = self.queue_local_origin(&item.key).cloned() else {
                    return self
                        .queue_perform_failed(item, "it isn't on this computer any more");
                };
                let name = if !item.media.name.is_empty() {
                    item.media.name.clone()
                } else {
                    item.title.clone()
                };
                let mut out = Vec::new();
                // Only this app can pass it on, and a member who is
                // out is not watching: in first (:604-606).
                if self.own_presence.is_out() {
                    self.own_presence = Presence::In;
                    out.push(ClientMsg::Presence(PresenceIntent {
                        target: None,
                        state: Presence::In,
                        reason: None,
                        resume: false,
                        extra: Default::default(),
                    }));
                }
                out.extend(match &origin {
                    MediaOrigin::File { path } => {
                        self.swap_file_q(path, &name, item.media.size, Some(&item.id), item.media.ref_.clone())
                    }
                    MediaOrigin::Link { url, tracks } => {
                        self.swap_link_relayed_q(url, &name, item.media.size, tracks, Some(&item.id))
                    }
                    MediaOrigin::Jellyfin { ref_, link } => {
                        self.swap_jellyfin_q(ref_, link.as_deref(), Some(&item.id), item.media.ref_.clone())
                    }
                });
                Ok(out)
            }
        };
        match swapped {
            Ok(frames) => frames,
            Err(error) => self.queue_perform_failed(item, &error),
        }
    }

    fn queue_perform_failed(
        &mut self,
        item: &starsync_core::QueueItem,
        error: &str,
    ) -> Vec<starsync_core::ClientMsg> {
        vec![starsync_core::ClientMsg::Queue(starsync_core::QueueIntent::remove(
            &item.id,
            &format!("couldn't play it ({error})"),
        ))]
    }
}

/// Recording player for tests (also used by the app's runtime
/// test and the headless snap scenes, including release builds:
/// `--scene` seeds are registered in release too, and gating this
/// to debug broke the release compile — E0433 at the seed site).
#[derive(Default)]
pub struct FakePlayer {
        pub position_v: f64,
        #[cfg(test)]
        position_reads: std::cell::Cell<usize>,
        pub duration_v: f64,
        pub buffered_v: f64,
        playing: bool,
        pub seeks: Vec<f64>,
        pub rates: Vec<f64>,
        pub opened: Vec<String>,
        pub stops: usize,
        pub plays: usize,
        pub pauses: usize,
        /// Set by a test to stand in for a late page-resolution open.
        pub just_opened: bool,
        error: Option<String>,
        /// Refs handed to `open_jellyfin`, in order.
        pub jf_opens: Vec<starsync_core::JellyfinRef>,
        /// Scripted `jellyfin_access` answer.
        pub jf_access_v: Option<bool>,
        /// Last member-relay readiness hint.
        pub relay_live_v: bool,
        /// Scripted `jellyfin_blocked_message` answer.
        pub jf_blocked: Option<String>,
        /// `(now_ms, playing_here, present)` heartbeats received.
        pub jf_ticks: Vec<(i64, bool, bool)>,
        /// Positions handed to `jellyfin_finished`.
        pub jf_finished: Vec<f64>,
        /// Count of `jellyfin_resumed` calls.
        pub jf_resumed: usize,
        // -- live streams (scripted) ----------------------------------
        pub stream_start_v: Option<f64>,
        pub completed_v: bool,
        pub cached_v: starsync_core::CachedRanges,
        pub live_load_v: Option<(String, Vec<(String, String)>)>,
        /// Scripted playlist-window answer for `start_live_window_read`.
        pub window_v: Option<starsync_core::HlsWindow>,
        pub delayed_reads: Option<Vec<std::sync::mpsc::Sender<Option<starsync_core::HlsWindow>>>>,
        /// Segments handed to `reopen_live`, in order.
        pub reopened: Vec<i64>,
        pub reloads: usize,
        /// `set_live_hint` calls, in order.
        pub live_hints: Vec<bool>,
    }

impl PlayerSink for FakePlayer {
        fn position(&self) -> f64 {
            #[cfg(test)]
            self.position_reads.set(self.position_reads.get() + 1);
            self.position_v
        }
        fn duration(&self) -> f64 {
            self.duration_v
        }
        fn buffered_secs(&self) -> f64 {
            self.buffered_v
        }
        fn is_playing(&self) -> bool {
            self.playing
        }
        fn play(&mut self) {
            self.playing = true;
            self.plays += 1;
        }
        fn pause(&mut self) {
            self.playing = false;
            self.pauses += 1;
        }
        fn seek(&mut self, secs: f64) {
            self.position_v = secs;
            self.seeks.push(secs);
        }
        fn set_rate(&mut self, rate: f64) {
            self.rates.push(rate);
        }
        fn open(&mut self, url: &str) {
            self.opened.push(url.to_owned());
            self.position_v = 0.0;
        }
        fn stop(&mut self) {
            self.stops += 1;
        }
        fn take_error(&mut self) -> Option<String> {
            self.error.take()
        }
        fn take_just_opened(&mut self) -> bool {
            let just = self.just_opened;
            self.just_opened = false;
            just
        }
        fn open_jellyfin(
            &mut self,
            ref_: &starsync_core::JellyfinRef,
            _server_login: Option<&str>,
            _member_relay: Option<&str>,
            _origin_link: Option<&str>,
        ) {
            self.jf_opens.push(ref_.clone());
        }
        fn set_member_relay_live(&mut self, live: bool) {
            self.relay_live_v = live;
        }
        fn jellyfin_access(&self) -> Option<bool> {
            self.jf_access_v
        }
        fn jellyfin_blocked_message(&self) -> Option<String> {
            self.jf_blocked.clone()
        }
        fn jellyfin_tick(&mut self, now_ms: i64, playing_here: bool, present: bool) {
            self.jf_ticks.push((now_ms, playing_here, present));
        }
        fn jellyfin_finished(&mut self, position: f64) {
            self.jf_finished.push(position);
        }
        fn jellyfin_resumed(&mut self) {
            self.jf_resumed += 1;
        }
        fn stream_start(&self) -> Option<f64> {
            self.stream_start_v
        }
        fn completed(&self) -> bool {
            self.completed_v
        }
        fn cached_ranges(&self) -> starsync_core::CachedRanges {
            self.cached_v.clone()
        }
        fn reload_video(&mut self) {
            self.reloads += 1;
        }
        fn reopen_live(&mut self, segments: i64) -> bool {
            self.reopened.push(segments);
            true
        }
        fn live_load(&self) -> Option<(String, Vec<(String, String)>)> {
            self.live_load_v.clone()
        }
        fn start_live_window_read(
            &mut self,
            _url: String,
            _headers: Vec<(String, String)>,
            reply: std::sync::mpsc::Sender<Option<starsync_core::HlsWindow>>,
        ) {
            if let Some(reads) = &mut self.delayed_reads {
                reads.push(reply);
            } else {
                let _ = reply.send(self.window_v);
            }
        }
        fn set_live_hint(&mut self, live: bool) {
            self.live_hints.push(live);
        }
    }

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use starsync_core::{
        ClientMsg, Media, Member, PingMessage, PongMessage, PresenceIntent, ReportMessage,
        SeekIntent, StateBroadcast, WelcomeMessage,
    };

    const T0_TEXT: &str = "2026-01-01T12:00:00Z";

    fn t0() -> i64 {
        starsync_core::parse_iso8601_utc_ms(T0_TEXT).unwrap()
    }

    fn member(id: &str, name: &str, presence: &str) -> Member {
        Member {
            id: id.to_owned(),
            name: name.to_owned(),
            presence: presence.to_owned(),
            ..Member::default()
        }
    }

    fn state(event_id: i64, transport: &str, position: f64, media_id: i64) -> StateBroadcast {
        StateBroadcast {
            event_id,
            transport: transport.to_string(),
            position,
            server_time: T0_TEXT.to_string(),
            media_id,
            wish: if transport == "playing" {
                "play".to_owned()
            } else {
                "pause".to_owned()
            },
            members: vec![
                member("m1", "Me", "in"),
                member("m2", "Bob", "in"),
            ],
            ..StateBroadcast::default()
        }
    }

    fn welcomed() -> Coordinator {
        let mut c = Coordinator::new();
        let mut sink = FakePlayer::default();
        let welcome = ServerMsg::Welcome(WelcomeMessage {
            token: "tok1".to_owned(),
            member_id: "m1".to_owned(),
            instance: "boot1".to_owned(),
            ..WelcomeMessage::default()
        });
        c.on_server_msg(&welcome, t0(), &mut sink);
        c
    }

    fn url_media() -> Media {
        Media {
            name: "Ep 06.mkv".to_owned(),
            url: Some("https://example.org/ep06.mkv".to_owned()),
            ..Media::default()
        }
    }

    #[test]
    fn media_url_opens_and_seeks_to_extrapolated_server_position() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        let mut st = state(1, "playing", 10.0, 1);
        st.media = Some(url_media());
        let out = c.on_server_msg(&ServerMsg::State(st), t0() + 2_500, &mut sink);
        assert!(out.is_empty());
        assert_eq!(sink.opened, vec!["https://example.org/ep06.mkv"]);
        // Playing: 10 + 2.5 s of server time since the stamp.
        assert!(sink.seeks.contains(&12.5), "seeks: {:?}", sink.seeks);
        assert!(sink.is_playing());
        // Same media again: no reopen.
        let mut st2 = state(1, "playing", 10.0, 1);
        st2.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st2), t0() + 3_000, &mut sink);
        assert_eq!(sink.opened.len(), 1, "opened once");
    }

    #[test]
    fn reload_follows_room_time_once_and_does_not_follow_a_swap() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        let mut st = state(1, "playing", 10.0, 1);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st.clone()), t0(), &mut sink);
        c.request_reload();
        c.tick(t0() + 500, &mut sink);
        assert_eq!(sink.opened.len(), 2);
        assert!(sink.seeks.contains(&10.5));
        assert!(sink.is_playing());
        c.request_reload();
        st.media_id += 1;
        c.on_server_msg(&ServerMsg::State(st), t0() + 600, &mut sink);
        c.tick(t0() + 700, &mut sink);
        assert_eq!(sink.opened.len(), 3);
        c.playback_unloaded = true;
        c.request_reload();
        c.tick(t0() + 800, &mut sink);
        assert_eq!(sink.opened.len(), 3);
    }

    #[test]
    fn transport_flip_plays_and_pauses_the_sink() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        let mut st = state(1, "held", 10.0, 1);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert!(!sink.is_playing());
        let pauses = sink.pauses;
        let mut st = state(2, "playing", 10.0, 1);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0() + 500, &mut sink);
        assert!(sink.is_playing(), "flip to playing plays");
        let mut st = state(3, "held", 15.0, 1);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0() + 6_000, &mut sink);
        assert!(!sink.is_playing(), "flip to held pauses");
        assert!(sink.pauses > pauses);
    }

    #[test]
    fn idle_wakes_follow_the_ping_deadline() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        assert_eq!(c.idle_wake_ms(t0() + 700), Some(300));
        let msgs = c.tick(t0() + 1000, &mut sink);
        assert!(matches!(msgs.as_slice(), [ClientMsg::Ping(_)]));
        assert_eq!(c.idle_wake_ms(t0() + 1000), Some(1000));
        let mut active = state(7, "playing", 100.0, 2);
        active.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(active), t0() + 1100, &mut sink);
        assert_eq!(c.idle_wake_ms(t0() + 1100), None);
    }

    #[test]
    fn room_snapshots_share_members_and_survive_replacement() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        c.on_server_msg(&ServerMsg::State(state(7, "playing", 100.0, 2)), t0(), &mut sink);
        let snapshot = c.room_snapshot().unwrap();
        assert!(std::ptr::eq(c.members(), snapshot.members.as_slice()));
        c.tick(t0() + 1000, &mut sink);
        assert!(std::sync::Arc::ptr_eq(&snapshot, &c.room_snapshot().unwrap()));
        c.on_server_msg(&ServerMsg::State(state(8, "held", 0.0, 3)), t0()+1001, &mut sink);
        assert_eq!(snapshot.transport, "playing");
        assert_eq!(c.last_state().unwrap().transport, "held");
    }

    #[test]
    fn linked_servers_refresh_only_after_a_revision_change() {
        let mut c = Coordinator::new();
        let rev = std::sync::Arc::new(());
        assert!(c.refresh_jellyfin_servers(&rev, || vec!["srv".into()]));
        assert!(c.refresh_jellyfin_servers(&rev, || panic!("unchanged account list")));
        assert!(!c.refresh_jellyfin_servers(&std::sync::Arc::new(()), Vec::new));
        assert!(c.jf_servers.is_empty());
    }

    #[test]
    fn report_and_ping_tick_after_one_second_with_sink_values() {
        let mut c = welcomed();
        let mut sink = FakePlayer {
            duration_v: 1440.0,
            buffered_v: 6.0,
            ..FakePlayer::default()
        };
        let mut st = state(7, "playing", 100.0, 2);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        sink.position_v = 42.0;
        sink.error = Some("boom".to_owned());

        sink.position_reads.set(0);
        let early = c.tick(t0() + 999, &mut sink);
        assert!(early.is_empty(), "nothing before 1 s: {early:?}");
        assert_eq!(sink.position_reads.get(), 0, "no heartbeat or seek check due");

        let out = c.tick(t0() + 1_000, &mut sink);
        let ping = out.iter().find_map(|m| match m {
            ClientMsg::Ping(p) => Some(*p),
            _ => None,
        });
        assert_eq!(ping, Some(PingMessage { client_ms: t0() + 1_000 }));
        let report = out.iter().find_map(|m| match m {
            ClientMsg::Report(r) => Some(r.clone()),
            _ => None,
        });
        let report: ReportMessage = report.expect("report emitted");
        assert_eq!(sink.position_reads.get(), 1, "one sample for the report");
        assert_eq!(report.position, 42.0);
        assert_eq!(report.buffered, 6.0);
        assert_eq!(report.event_id, 7);
        assert_eq!(report.duration, Some(1440.0));
        assert_eq!(report.media_id, Some(2));
        assert_eq!(report.error.as_deref(), Some("boom"));
        assert_eq!(report.jf, None, "empty jf map omitted");
    }

    #[test]
    fn pong_updates_the_server_clock_offset() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        assert_eq!(c.clock().offset_ms(), 0.0);
        // c=1000 sent, server says 6010, arrived 1020: offset 5000.
        let pong = ServerMsg::Pong(PongMessage {
            client_ms: 1_000,
            server_ms: 6_010,
        });
        c.on_server_msg(&pong, 1_020, &mut sink);
        assert_eq!(c.clock().offset_ms(), 5_000.0);
        assert_eq!(c.server_now_ms(2_000), 7_000);
    }

    #[test]
    fn user_seek_debounces_to_one_seek_with_seq() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        let mut st = state(1, "held", 10.0, 1);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);

        for (pos, at) in [(20.0, 10_000), (30.0, 10_100), (40.0, 10_200)] {
            let out = c.user_seek(pos, at, &mut sink);
            assert!(out.is_empty(), "no immediate server seek");
        }
        assert_eq!(sink.position(), 40.0, "player moved locally at once");

        let early = c.tick(10_499, &mut sink);
        assert!(
            !early.iter().any(|m| matches!(m, ClientMsg::Seek(_))),
            "still scrubbing"
        );
        let out = c.tick(10_500, &mut sink);
        let seeks: Vec<&SeekIntent> = out
            .iter()
            .filter_map(|m| match m {
                ClientMsg::Seek(s) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(seeks.len(), 1, "one settled seek");
        assert_eq!(seeks[0].position, 40.0);
        assert_eq!(seeks[0].seq, 1);
        // And only once.
        let out = c.tick(11_500, &mut sink);
        assert!(!out.iter().any(|m| matches!(m, ClientMsg::Seek(_))));
    }

    fn presence(state: Presence, resume: bool) -> PresenceIntent {
        PresenceIntent {
            target: None,
            state,
            reason: None,
            resume,
            extra: Default::default(),
        }
    }

    #[test]
    fn brb_on_off_messages_carry_resume_only_from_play() {
        let mut c = welcomed();
        let on_play = c.set_brb(true, true);
        assert_eq!(
            on_play,
            vec![ClientMsg::Presence(presence(Presence::Brb, true))]
        );
        let json = serde_json::to_value(&on_play[0]).unwrap();
        assert_eq!(json["resume"], serde_json::json!(true));

        let off = c.set_brb(false, true);
        assert_eq!(
            off,
            vec![ClientMsg::Presence(presence(Presence::In, false))]
        );

        let on_pause = c.set_brb(true, false);
        let json = serde_json::to_value(&on_pause[0]).unwrap();
        assert!(json.get("resume").is_none(), "resume omitted when paused: {json}");
        assert_eq!(c.own_presence(), Presence::Brb);
    }

    #[test]
    fn chat_is_stored_and_outgoing_chat_is_cut_at_500() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        let chat = ServerMsg::Chat(ChatNotice {
            text: "hello room".to_owned(),
            from: "Bob".to_owned(),
            from_id: "m2".to_owned(),
            ..ChatNotice::default()
        });
        c.on_server_msg(&chat, t0(), &mut sink);
        assert_eq!(c.chat_lines().len(), 1);
        assert_eq!(c.chat_lines()[0].text, "hello room");

        let long = "x".repeat(600);
        let out = c.send_chat(&long);
        match &out[0] {
            ClientMsg::Chat(m) => assert_eq!(m.text.chars().count(), 500),
            other => panic!("expected chat, got {other:?}"),
        }
        assert!(c.send_chat("   ").is_empty(), "blank chat dropped");
    }

    #[test]
    fn feed_log_merges_feed_and_chat_in_arrival_order() {
        // Dart: one feedLog — feed lines plus chat lines synthesized
        // from chat frames (sync_client.dart:248-256), in order.
        let mut c = Coordinator::new();
        let mut sink = FakePlayer::default();
        let feed = |seq: i64, action: &str| {
            starsync_core::ServerMsg::Feed(starsync_core::FeedMessage {
                seq,
                actor: "Bob".to_owned(),
                actor_id: Some("m2".to_owned()),
                action: action.to_owned(),
                ..starsync_core::FeedMessage::default()
            })
        };
        c.on_server_msg(&feed(1, "join"), t0(), &mut sink);
        // The textless chat dup the server also sends: dropped.
        c.on_server_msg(&feed(2, "chat"), t0(), &mut sink);
        c.on_server_msg(
            &starsync_core::ServerMsg::Chat(ChatNotice {
                text: "hello room".to_owned(),
                from: "Bob".to_owned(),
                from_id: "m2".to_owned(),
                ..ChatNotice::default()
            }),
            t0(),
            &mut sink,
        );
        c.on_server_msg(&feed(3, "pause"), t0(), &mut sink);
        let actions: Vec<&str> = c.feed_log().iter().map(|f| f.action.as_str()).collect();
        assert_eq!(actions, vec!["join", "chat", "pause"], "one merged log, dup dropped");
        let chat = &c.feed_log()[1];
        assert_eq!(chat.actor, "Bob");
        assert_eq!(chat.actor_id.as_deref(), Some("m2"));
        assert_eq!(chat.reason, "hello room");
        assert_eq!(starsync_core::parse_iso8601_utc_ms(&chat.at), Some(t0()), "synth stamped at arrival");
    }

    #[test]
    fn welcome_replay_logs_only_from_the_same_instance() {
        // sync_client.dart:152-170: welcome.feed replays into the log
        // (marked replayed) only when the instance matches the
        // previous welcome's — a first join logs nothing.
        let mut c = Coordinator::new();
        let mut sink = FakePlayer::default();
        let welcome = |instance: &str, seq: i64| {
            starsync_core::ServerMsg::Welcome(starsync_core::WelcomeMessage {
                token: "tok".to_owned(),
                member_id: "m1".to_owned(),
                instance: instance.to_owned(),
                feed: vec![starsync_core::FeedMessage {
                    seq,
                    actor: "Bob".to_owned(),
                    action: "join".to_owned(),
                    ..starsync_core::FeedMessage::default()
                }],
                ..starsync_core::WelcomeMessage::default()
            })
        };
        c.on_server_msg(&welcome("boot1", 1), t0(), &mut sink);
        assert!(c.feed_log().is_empty(), "first join: no replay");
        assert_eq!(c.feed_after(), 1);
        c.on_server_msg(&welcome("boot1", 2), t0(), &mut sink);
        assert_eq!(c.feed_log().len(), 1, "same instance: replayed line logged");
        assert!(c.feed_log()[0].replayed);
        c.on_server_msg(&welcome("boot2", 3), t0(), &mut sink);
        assert_eq!(c.feed_log().len(), 1, "new instance: its replay is not ours");
        c.on_server_msg(&welcome("boot2", 4), t0(), &mut sink);
        assert_eq!(c.feed_log().len(), 2);
    }

    #[test]
    fn feed_log_keeps_the_last_100_lines() {
        let mut c = Coordinator::new();
        let mut sink = FakePlayer::default();
        for seq in 1..=105 {
            c.on_server_msg(
                &starsync_core::ServerMsg::Feed(starsync_core::FeedMessage {
                    seq,
                    actor: "Bob".to_owned(),
                    action: "seek".to_owned(),
                    ..starsync_core::FeedMessage::default()
                }),
                t0(),
                &mut sink,
            );
        }
        assert_eq!(c.feed_log().len(), FEED_CAP);
        assert_eq!(c.feed_base(), 5);
        assert_eq!(c.feed_log()[0].seq, 6, "oldest dropped");
        assert_eq!(c.feed_log()[99].seq, 105);
    }

    #[test]
    fn feed_chat_and_nudge_queue_notice_events() {
        let mut c = Coordinator::new();
        let mut sink = FakePlayer::default();
        let feed = |action: &str| {
            starsync_core::ServerMsg::Feed(starsync_core::FeedMessage {
                seq: 1,
                actor: "Bob".to_owned(),
                action: action.to_owned(),
                ..starsync_core::FeedMessage::default()
            })
        };
        for action in ["join", "brb", "back", "continue", "leave", "swap", "pause"] {
            c.on_server_msg(&feed(action), t0(), &mut sink);
        }
        c.on_server_msg(
            &starsync_core::ServerMsg::Chat(starsync_core::ChatNotice {
                text: "hi".to_owned(),
                from: "Bob".to_owned(),
                ..starsync_core::ChatNotice::default()
            }),
            t0(),
            &mut sink,
        );
        c.on_server_msg(
            &starsync_core::ServerMsg::Nudge(starsync_core::NudgeNotice {
                name: "Bob".to_owned(),
                ..starsync_core::NudgeNotice::default()
            }),
            t0(),
            &mut sink,
        );
        // Every frame queues its structured event (the notifier
        // policy decides toast/sound in the app now); pause rides
        // along as a log-only feed event.
        use crate::state::notify::NoticeEvent;
        let events = c.take_notice_events();
        let labels: Vec<String> = events
            .iter()
            .map(|e| match e {
                NoticeEvent::Feed { feed, .. } => format!("feed:{}", feed.action),
                NoticeEvent::Chat(_) => "chat".to_owned(),
                NoticeEvent::Nudged(_) => "nudge".to_owned(),
                other => format!("other:{other:?}"),
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "feed:join",
                "feed:brb",
                "feed:back",
                "feed:continue",
                "feed:leave",
                "feed:swap",
                "feed:pause",
                "chat",
                "nudge"
            ]
        );
        assert!(c.take_notice_events().is_empty(), "drained");
    }

    #[test]
    fn run_command_queues_fun_request_and_textless_chat_feed_dup_is_ignored() {
        let mut c = Coordinator::new();
        let mut sink = FakePlayer::default();
        c.on_server_msg(
            &starsync_core::ServerMsg::Feed(starsync_core::FeedMessage {
                seq: 1,
                actor: "Bob".to_owned(),
                action: "chat".to_owned(),
                ..starsync_core::FeedMessage::default()
            }),
            t0(),
            &mut sink,
        );
        assert!(
            c.take_notice_events().is_empty(),
            "textless chat feed dup must not emit a blank chat notice"
        );
        c.on_server_msg(
            &starsync_core::ServerMsg::Chat(starsync_core::ChatNotice {
                text: "!run hello".to_owned(),
                from: "Bob".to_owned(),
                ..starsync_core::ChatNotice::default()
            }),
            t0(),
            &mut sink,
        );
        assert!(c.chat_lines().is_empty(), "!run is not shown as chat");
        assert!(c.take_notice_events().is_empty());
        assert_eq!(c.take_fun_requests(), vec!["hello".to_owned()]);
    }

    #[test]
    fn profile_intent_shapes_clear_and_cap_like_dart() {
        let mut c = Coordinator::new();
        // Nothing to change: no frame.
        assert!(c.profile_intent(None, None, None).is_empty());
        assert!(c.profile_intent(Some("   "), None, None).is_empty(), "blank name is unchanged");
        // Name trimmed and capped at 32 chars.
        let out = c.profile_intent(Some(&format!("  {}  ", "x".repeat(40))), None, None);
        match &out[0] {
            ClientMsg::Profile(p) => {
                assert_eq!(p.name.as_deref().unwrap().chars().count(), 32);
                assert!(p.avatar.is_none() && p.color.is_none());
            }
            other => panic!("expected profile, got {other:?}"),
        }
        // Avatar "" clears; a base64 payload goes out as given.
        let out = c.profile_intent(None, Some(""), None);
        match &out[0] {
            ClientMsg::Profile(p) => assert_eq!(p.avatar.as_deref(), Some("")),
            other => panic!("expected profile, got {other:?}"),
        }
        let out = c.profile_intent(None, Some("aGVsbG8="), None);
        match &out[0] {
            ClientMsg::Profile(p) => assert_eq!(p.avatar.as_deref(), Some("aGVsbG8=")),
            other => panic!("expected profile, got {other:?}"),
        }
        // Colour cleaned: valid wire form, uppercase folded.
        let out = c.profile_intent(None, None, Some("#E91E63"));
        match &out[0] {
            ClientMsg::Profile(p) => assert_eq!(p.color.as_deref(), Some("#e91e63")),
            other => panic!("expected profile, got {other:?}"),
        }
        // Colour "" or invalid clears (cleanMemberColor -> "").
        for bad in ["", "pink", "#12345", "#gggggg"] {
            let out = c.profile_intent(None, None, Some(bad));
            match &out[0] {
                ClientMsg::Profile(p) => assert_eq!(p.color.as_deref(), Some(""), "{bad} clears"),
                other => panic!("expected profile, got {other:?}"),
            }
        }
        // All three at once ride one frame.
        let out = c.profile_intent(Some("Bob"), Some(""), Some("#673ab7"));
        assert_eq!(out.len(), 1);
        match &out[0] {
            ClientMsg::Profile(p) => {
                assert_eq!(p.name.as_deref(), Some("Bob"));
                assert_eq!(p.avatar.as_deref(), Some(""));
                assert_eq!(p.color.as_deref(), Some("#673ab7"));
            }
            other => panic!("expected profile, got {other:?}"),
        }
    }

    #[test]
    fn jellyfin_media_without_a_route_sets_blocked_note_and_opens_nothing() {
        // No own account yet, state.relay false (no /j/ login) and no
        // member relay: Dart's BlockedPlay words ride the status.
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let mut st = state(1, "held", 0.0, 5);
        st.media = Some(Media {
            name: "Pilot".to_owned(),
            jellyfin: Some(starsync_core::JellyfinRef {
                server_id: "srv1".to_owned(),
                item_id: "abc".to_owned(),
                title: "Pilot".to_owned(),
                ..starsync_core::JellyfinRef::default()
            }),
            ..Media::default()
        });
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert!(sink.opened.is_empty(), "nothing opened");
        assert_eq!(c.pending_media_note(), Some(JELLYFIN_BLOCKED_NOTE));
        // Media gone from the state: note clears, nothing to stop.
        let mut st = state(2, "held", 0.0, 0);
        st.media = None;
        c.on_server_msg(&ServerMsg::State(st), t0() + 1_000, &mut sink);
        assert_eq!(c.pending_media_note(), None);
        assert_eq!(sink.stops, 0, "nothing was opened, nothing stopped");
    }

    fn relay_state(
        event_id: i64,
        media_id: i64,
        relay: starsync_core::MediaRelay,
        name: &str,
    ) -> StateBroadcast {
        let mut st = state(event_id, "held", 0.0, media_id);
        st.media = Some(Media {
            name: name.to_owned(),
            relay: Some(relay),
            ..Media::default()
        });
        st
    }

    fn relay(source: &str, live: bool) -> starsync_core::MediaRelay {
        starsync_core::MediaRelay {
            source: source.to_owned(),
            live,
            ..starsync_core::MediaRelay::default()
        }
    }

    #[test]
    fn relay_single_file_opens_its_r_url() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let st = relay_state(1, 7, relay("m2", true), "f.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(
            sink.opened,
            vec!["http://127.0.0.1:18084/r/default/tok1/7/f.mkv"]
        );
        assert_eq!(c.pending_media_note(), None);
        // Same media again: no reopen.
        let st = relay_state(1, 7, relay("m2", true), "f.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0() + 1_000, &mut sink);
        assert_eq!(sink.opened.len(), 1, "opened once");
    }

    #[test]
    fn relay_not_live_waits_then_live_state_opens_same_media() {
        // Dart: a silent relay URL is never opened (mpv gives up after
        // 5 s); the viewer waits for relay.live on the same mediaId.
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let st = relay_state(1, 7, relay("m2", false), "f.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert!(sink.opened.is_empty(), "nothing opened while waiting");
        assert_eq!(c.pending_media_note(), Some(WAITING_SOURCE_NOTE));

        let st = relay_state(2, 7, relay("m2", true), "f.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0() + 1_000, &mut sink);
        assert_eq!(
            sink.opened,
            vec!["http://127.0.0.1:18084/r/default/tok1/7/f.mkv"]
        );
        assert_eq!(c.pending_media_note(), None, "note clears on open");
    }

    #[test]
    fn relay_fetch_not_read_waits_for_the_server() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let fetch = |live: bool| starsync_core::MediaRelay {
            fetch: true,
            live,
            ..starsync_core::MediaRelay::default()
        };
        let st = relay_state(1, 7, fetch(false), "p");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert!(sink.opened.is_empty());
        assert_eq!(c.pending_media_note(), Some(WAITING_SERVER_NOTE));

        let st = relay_state(2, 7, fetch(true), "p");
        c.on_server_msg(&ServerMsg::State(st), t0() + 1_000, &mut sink);
        assert_eq!(
            sink.opened,
            vec!["http://127.0.0.1:18084/r/default/tok1/7/p"]
        );
    }

    #[test]
    fn relay_tracks_open_one_edl_and_pieces_open_the_playlist() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let mut r = relay("m2", true);
        r.tracks = vec![
            starsync_core::RelayTrackSpec::new("video", false),
            starsync_core::RelayTrackSpec::new("audio", false),
        ];
        let st = relay_state(1, 7, r, "Ep");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(sink.opened.len(), 1);
        let edl = &sink.opened[0];
        let u0 = "http://127.0.0.1:18084/r/default/tok1/7/0/Ep";
        let u1 = "http://127.0.0.1:18084/r/default/tok1/7/1/Ep";
        assert_eq!(
            *edl,
            format!(
                "edl://!no_clip;%{}%{};!new_stream;!no_clip;%{}%{}",
                u0.len(),
                u0,
                u1.len(),
                u1
            ),
            "tracks open as Dart's mpvEdl of the track URLs"
        );

        // One pieces track: its .m3u8 playlist URL, opened as-is.
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let mut r = relay("m2", true);
        r.tracks = vec![starsync_core::RelayTrackSpec::new("video", true)];
        let st = relay_state(1, 7, r, "Ep");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(
            sink.opened,
            vec!["http://127.0.0.1:18084/r/default/tok1/7/0/Ep.m3u8"]
        );
    }

    #[test]
    fn relay_queue_id_promoted_warm_relay_uses_the_queue_key() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let mut r = relay("m2", true);
        r.queue_id = "q3".to_owned();
        let st = relay_state(1, 7, r, "p");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(
            sink.opened,
            vec!["http://127.0.0.1:18084/r/default/tok1/q3/p"]
        );
    }

    #[test]
    fn jellyfin_with_state_relay_opens_j_url_and_member_relay_opens_r() {
        // state.relay: the server's Jellyfin login (/j/default/tok/item).
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let mut st = state(1, "held", 0.0, 5);
        st.relay = true;
        st.media = Some(Media {
            name: "Ep".to_owned(),
            jellyfin: Some(starsync_core::JellyfinRef {
                server_id: "srv1".to_owned(),
                item_id: "abc".to_owned(),
                ..starsync_core::JellyfinRef::default()
            }),
            ..Media::default()
        });
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(
            sink.opened,
            vec!["http://127.0.0.1:18084/j/default/tok1/abc"]
        );
        assert_eq!(c.pending_media_note(), None);

        // No state.relay, but a member passes it on: the /r/ URL.
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let mut st = state(1, "held", 0.0, 5);
        st.media = Some(Media {
            name: "Ep".to_owned(),
            jellyfin: Some(starsync_core::JellyfinRef {
                server_id: "srv1".to_owned(),
                item_id: "abc".to_owned(),
                ..starsync_core::JellyfinRef::default()
            }),
            relay: Some(relay("m2", true)),
            ..Media::default()
        });
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(
            sink.opened,
            vec!["http://127.0.0.1:18084/r/default/tok1/5/Ep"]
        );
    }

    fn jellyfin_state(event_id: i64, media_id: i64, server_id: &str, item_id: &str) -> StateBroadcast {
        let mut st = state(event_id, "held", 0.0, media_id);
        st.media = Some(Media {
            name: "Ep".to_owned(),
            jellyfin: Some(starsync_core::JellyfinRef {
                server_id: server_id.to_owned(),
                item_id: item_id.to_owned(),
                title: "Ep".to_owned(),
                ..starsync_core::JellyfinRef::default()
            }),
            ..Media::default()
        });
        st
    }

    fn solo_pick() -> (
        Coordinator,
        FakePlayer,
        starsync_core::JellyfinItem,
        StateBroadcast,
    ) {
        let mut c = welcomed();
        c.set_jellyfin_servers(vec!["srv1".into()]);
        let mut sink = FakePlayer::default();
        let mut before = state(1, "held", 0.0, 1);
        before.members.truncate(1);
        c.on_server_msg(&ServerMsg::State(before), t0(), &mut sink);
        let mut item = starsync_core::JellyfinItem::default();
        item.id = "ep1".into();
        item.run_time_ticks = Some(900_000_000);
        item.user_data.playback_position_ticks = 425_000_000;
        let mut echo = jellyfin_state(2, 2, "srv1", "ep1");
        echo.members.truncate(1);
        echo.media.as_mut().unwrap().swap_by = Some("m1".into());
        (c, sink, item, echo)
    }

    #[test]
    fn solo_resume_waits_for_swap_then_follows_only_the_server_seek() {
        let (mut c, mut sink, item, mut echo) = solo_pick();
        let before = c.last_state().cloned().unwrap();
        assert!(matches!(
            c.play_library_item("srv1", &item, t0()).as_slice(),
            [ClientMsg::Swap(_)]
        ));
        assert!(
            c.on_server_msg(&ServerMsg::State(before), t0() + 1, &mut sink)
                .is_empty()
        );
        let swap = ServerMsg::State(echo.clone());
        let out = c.on_server_msg(&swap, t0() + 2, &mut sink);
        assert!(matches!(out.as_slice(), [ClientMsg::Seek(s)] if s.position == 42.5 && s.seq == 0));
        assert!(c.on_server_msg(&swap, t0() + 3, &mut sink).is_empty());
        echo.event_id += 1;
        echo.position = 42.5;
        echo.seek_by = Some("m1".into());
        echo.seek_seq = Some(0);
        c.on_server_msg(&ServerMsg::State(echo), t0() + 4, &mut sink);
        assert_eq!(sink.seeks.last(), Some(&42.5));
    }

    #[test]
    fn solo_resume_drops_stale_shared_or_superseded_picks() {
        for case in [
            "joined", "shared", "actor", "item", "server", "late", "newer", "played", "zero", "end",
            "moved", "live",
        ] {
            let (mut c, mut sink, mut item, mut echo) = solo_pick();
            let valid = echo.clone();
            match case {
                "shared" => std::sync::Arc::make_mut(c.last_state.as_mut().unwrap())
                    .members
                    .push(member("m2", "Bob", "in")),
                "played" => item.user_data.played = true,
                "zero" => item.user_data.playback_position_ticks = 0,
                "end" => item.user_data.playback_position_ticks = item.run_time_ticks.unwrap(),
                _ => {}
            }
            c.play_library_item("srv1", &item, t0());
            let media = echo.media.as_mut().unwrap();
            match case {
                "joined" => echo.members.push(member("m2", "Bob", "in")),
                "actor" => media.swap_by = Some("m2".into()),
                "item" => media.jellyfin.as_mut().unwrap().item_id = "ep2".into(),
                "server" => media.jellyfin.as_mut().unwrap().server_id = "srv2".into(),
                "newer" => {
                    c.swap_jellyfin(media.jellyfin.as_ref().unwrap(), None);
                }
                "moved" => echo.position = 9.0,
                "live" => media.live = true,
                _ => {}
            }
            let at = t0() + if case == "late" { 10_001 } else { 3 };
            for st in [echo, valid] {
                let out = c.on_server_msg(&ServerMsg::State(st), at, &mut sink);
                assert!(
                    !out.iter().any(|m| matches!(m, ClientMsg::Seek(_))),
                    "{case}"
                );
            }
        }
    }

    fn report_of(out: &[ClientMsg]) -> Option<ReportMessage> {
        out.iter().find_map(|m| match m {
            ClientMsg::Report(r) => Some(r.clone()),
            _ => None,
        })
    }

    #[test]
    fn jellyfin_guest_reports_missing_access_before_opening_ready_relay() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        sink.relay_live_v = true;
        let mut st = jellyfin_state(1, 5, "srv1", "ep1");
        st.media.as_mut().unwrap().relay = Some(relay("m2", false));
        c.on_server_msg(&ServerMsg::State(st.clone()), t0(), &mut sink);
        assert!(sink.opened.is_empty());
        assert!(!sink.relay_live_v);
        assert_eq!(c.pending_media_note(), Some(WAITING_SOURCE_NOTE));
        let report = report_of(&c.tick(t0() + 1000, &mut sink)).unwrap();
        assert_eq!(report.jf.unwrap().get("srv1"), Some(&false));

        st.media.as_mut().unwrap().relay.as_mut().unwrap().live = true;
        c.on_server_msg(&ServerMsg::State(st.clone()), t0() + 1100, &mut sink);
        assert!(sink.relay_live_v);
        c.on_server_msg(&ServerMsg::State(st), t0() + 1200, &mut sink);
        assert_eq!(sink.opened, ["http://127.0.0.1:18084/r/default/tok1/5/Ep"]);
        assert_eq!(c.pending_media_note(), None);
    }

    #[test]
    fn jellyfin_server_login_opens_while_member_relay_waits() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let mut st = jellyfin_state(1, 5, "srv1", "ep1");
        st.relay = true;
        st.media.as_mut().unwrap().relay = Some(relay("m2", false));
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(sink.opened, ["http://127.0.0.1:18084/j/default/tok1/ep1"]);
        assert_eq!(c.pending_media_note(), None);
    }

    #[test]
    fn jellyfin_origin_claim_requires_same_media_source() {
        let mut c = welcomed();
        c.set_jellyfin_servers(vec!["srv1".into()]);
        let mut sink = FakePlayer::default();
        let pick = starsync_core::JellyfinRef {
            server_id: "srv1".into(),
            item_id: "ep1".into(),
            media_source_id: Some("src2".into()),
            ..Default::default()
        };
        c.swap_jellyfin(&pick, None);
        let mut old = jellyfin_state(1, 9, "srv1", "ep1");
        old.media.as_mut().unwrap().jellyfin.as_mut().unwrap().media_source_id = Some("src1".into());
        old.media.as_mut().unwrap().relay = Some(relay("m1", false));
        c.on_server_msg(&ServerMsg::State(old), t0(), &mut sink);
        assert!(c.take_source_actions().is_empty());
        let mut next = jellyfin_state(2, 10, "srv1", "ep1");
        next.media.as_mut().unwrap().jellyfin.as_mut().unwrap().media_source_id = Some("src2".into());
        next.media.as_mut().unwrap().relay = Some(relay("m1", false));
        c.on_server_msg(&ServerMsg::State(next), t0() + 1, &mut sink);
        assert!(matches!(c.take_source_actions().last(),
            Some(SourceAction::Start { origin: MediaOrigin::Jellyfin { ref_, .. }, .. })
                if ref_.media_source_id.as_deref() == Some("src2")));
    }

    #[test]
    fn own_account_jellyfin_routes_to_sink_and_reports_jf_true() {
        // Dart: own account wins over the server's /j/ login
        // (resolveJellyfinRef), and report.jf says so.
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        c.set_jellyfin_servers(vec!["srv1".to_owned()]);
        let mut sink = FakePlayer::default();
        let mut st = jellyfin_state(1, 5, "srv1", "ep1");
        st.relay = true; // a /j/ login exists too — own still wins
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(sink.jf_opens.len(), 1, "handed to the sink's resolve step");
        assert_eq!(sink.jf_opens[0].item_id, "ep1");
        assert!(sink.opened.is_empty(), "no URL opened directly");
        assert_eq!(c.pending_media_note(), None);

        sink.jf_access_v = Some(true);
        let out = c.tick(t0() + 1_000, &mut sink);
        let report = report_of(&out).expect("report");
        assert_eq!(report.jf.unwrap().get("srv1"), Some(&true));
    }

    #[test]
    fn report_jf_linked_only_and_capped_at_eight() {
        // Dart _jfAccessFor: every linked account that works, no
        // current-item override without a Jellyfin plan; the wire
        // cap is 8 entries (jfAccessFromJson).
        let mut c = welcomed();
        c.set_jellyfin_servers((0..10).map(|i| format!("s{i}")).collect());
        let mut sink = FakePlayer::default();
        let mut st = state(1, "held", 0.0, 3);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        let out = c.tick(t0() + 1_000, &mut sink);
        let jf = report_of(&out).expect("report").jf.expect("jf present");
        assert_eq!(jf.len(), 8);
        assert!(jf.values().all(|v| *v));
    }

    #[test]
    fn reload_retries_a_blocked_jellyfin_item_without_an_account_change() {
        let mut c = welcomed();
        c.set_jellyfin_servers(vec!["srv1".into()]);
        let mut sink = FakePlayer::default();
        sink.jf_blocked = Some("unreachable".into());
        c.on_server_msg(&ServerMsg::State(jellyfin_state(1, 5, "srv1", "ep1")), t0(), &mut sink);
        assert_eq!(c.pending_media_note(), Some("unreachable"));
        sink.jf_blocked = None;
        c.request_reload();
        c.tick(t0() + 100, &mut sink);
        assert_eq!(sink.jf_opens.len(), 2);
        assert_eq!(c.pending_media_note(), None);
    }

    #[test]
    fn blocked_jellyfin_retries_only_when_account_picture_changes() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        c.set_jellyfin_servers(vec!["srv1".to_owned()]);
        let mut sink = FakePlayer::default();
        let blocked = "No Jellyfin account here for that Jellyfin server, and nobody is passing it on (could not reach it)";
        sink.jf_blocked = Some(blocked.to_owned());

        c.on_server_msg(&ServerMsg::State(jellyfin_state(1, 5, "srv1", "ep1")), t0(), &mut sink);
        assert_eq!(sink.jf_opens.len(), 1);
        assert_eq!(c.pending_media_note(), Some(blocked));

        // Same media, same accounts: no retry storm.
        c.on_server_msg(&ServerMsg::State(jellyfin_state(2, 5, "srv1", "ep1")), t0() + 1_000, &mut sink);
        assert_eq!(sink.jf_opens.len(), 1, "settled blocked media is not retried per state");

        // The account picture changed (a second server linked):
        // retry (Dart _onAccountsChanged).
        c.set_jellyfin_servers(vec!["srv1".to_owned(), "srv2".to_owned()]);
        c.on_server_msg(&ServerMsg::State(jellyfin_state(3, 5, "srv1", "ep1")), t0() + 2_000, &mut sink);
        assert_eq!(sink.jf_opens.len(), 2);
    }

    #[test]
    fn jellyfin_previous_state_cannot_claim_next_episode() {
        let mut c = welcomed();
        c.set_jellyfin_servers(vec!["srv1".into()]);
        let mut sink = FakePlayer::default();
        let mut old = jellyfin_state(1, 9, "srv1", "ep1");
        old.media.as_mut().unwrap().relay = Some(relay("m1", false));
        c.swap_jellyfin(old.media.as_ref().unwrap().jellyfin.as_ref().unwrap(), None);
        c.on_server_msg(&ServerMsg::State(old.clone()), t0(), &mut sink);
        c.take_source_actions();

        let mut next = jellyfin_state(2, 10, "srv1", "ep2");
        next.media.as_mut().unwrap().relay = Some(relay("m1", false));
        c.swap_jellyfin(next.media.as_ref().unwrap().jellyfin.as_ref().unwrap(), None);
        assert_eq!(c.take_source_actions(), [SourceAction::Stop]);
        // A periodic state already in flight still names us as source.
        c.on_server_msg(&ServerMsg::State(old), t0() + 1, &mut sink);
        assert!(c.take_source_actions().is_empty(), "stale state must not re-serve ep1");
        c.on_server_msg(&ServerMsg::State(next), t0() + 2, &mut sink);
        assert!(matches!(c.take_source_actions().last(),
            Some(SourceAction::Start { origin: MediaOrigin::Jellyfin { ref_, .. }, .. })
                if ref_.item_id == "ep2"));
    }

    #[test]
    fn file_previous_state_cannot_reclaim_next_swap() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        c.swap_file("/media/a.mkv", "a.mkv", 10);
        let old = relay_state(1, 7, relay("m1", true), "a.mkv");
        c.on_server_msg(&ServerMsg::State(old.clone()), t0(), &mut sink);
        c.take_source_actions();

        c.swap_file("/media/b.mkv", "b.mkv", 20);
        assert_eq!(c.take_source_actions(), [SourceAction::Stop]);
        c.on_server_msg(&ServerMsg::State(old), t0() + 1, &mut sink);
        assert!(c.take_source_actions().is_empty(), "stale state must not re-serve a.mkv");
        let next = relay_state(2, 8, relay("m1", true), "b.mkv");
        c.on_server_msg(&ServerMsg::State(next), t0() + 2, &mut sink);
        assert!(matches!(c.take_source_actions().as_slice(),
            [SourceAction::Start { origin: MediaOrigin::File { path }, .. }]
                if path.as_str() == "/media/b.mkv"));
        assert_eq!(sink.opened.last().map(String::as_str), Some("/media/b.mkv"));
    }

    #[test]
    fn jellyfin_guest_only_serves_claimed_media_on_demand() {
        let mut c = welcomed();
        c.set_jellyfin_servers(vec!["srv1".into()]);
        let mut sink = FakePlayer::default();
        let mut st = jellyfin_state(1, 9, "srv1", "ep1");
        let media = st.media.as_mut().unwrap();
        c.swap_jellyfin(media.jellyfin.as_ref().unwrap(), None);
        media.relay = Some(relay("m1", false));
        st.members = vec![starsync_core::Member {
            id: "guest".into(), caps: Some(starsync_core::protocol::Caps {
                jellyfin: true, ..Default::default()
            }), ..Default::default()
        }];
        let mut apply = |st: &mut StateBroadcast| {
            st.event_id += 1;
            c.on_server_msg(&ServerMsg::State(st.clone()), t0(), &mut sink);
            c.take_source_actions()
        };
        assert!(apply(&mut st).is_empty(), "waiting for account report");
        st.members[0].jf = Some([("srv1".into(), true)].into());
        assert!(apply(&mut st).is_empty());
        st.members[0].jf = Some([("srv1".into(), false)].into());
        assert!(matches!(apply(&mut st).as_slice(), [SourceAction::Start { .. }]));
        assert!(apply(&mut st).is_empty());
        st.relay = true;
        assert_eq!(apply(&mut st), [SourceAction::Stop]);
        st.relay = false;
        st.members[0].presence = "out".into();
        assert!(apply(&mut st).is_empty());
        st.members[0].presence = "in".into();
        st.media.as_mut().unwrap().relay = Some(relay("other", true));
        assert!(apply(&mut st).is_empty());
    }

    #[test]
    fn swap_jellyfin_frame_shape_and_origin_claim() {
        // Dart swapJellyfin: ref + empty relay, never a URL; the
        // claiming state (relay source = self) plays it own-account.
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        c.set_jellyfin_servers(vec!["srv1".to_owned()]);
        let ref_ = starsync_core::JellyfinRef {
            server_id: "srv1".to_owned(),
            item_id: "ep1".to_owned(),
            title: "Pilot".to_owned(),
            ..starsync_core::JellyfinRef::default()
        };
        let out = c.swap_jellyfin(&ref_, Some("https://jelly.example.com/web/#/details?id=ep1"));
        let ClientMsg::Swap(swap) = &out[0] else { panic!("swap frame") };
        assert_eq!(swap.media.jellyfin.as_ref(), Some(&ref_));
        assert_eq!(swap.media.url, None);
        assert_eq!(swap.media.name, "Pilot");
        assert_eq!(
            serde_json::to_value(swap.media.relay.as_ref().unwrap()).unwrap(),
            serde_json::json!({})
        );

        let mut sink = FakePlayer::default();
        let mut st = jellyfin_state(1, 9, "srv1", "ep1");
        st.media.as_mut().unwrap().relay = Some(starsync_core::MediaRelay {
            source: "m1".to_owned(),
            live: true,
            ..starsync_core::MediaRelay::default()
        });
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(sink.jf_opens.len(), 1, "claimed origin plays own-account");
        assert_eq!(
            (sink.jf_opens[0].server_id.as_str(), sink.jf_opens[0].item_id.as_str()),
            ("srv1", "ep1")
        );
        assert!(sink.opened.is_empty(), "not read from the relay buffer");
    }

    #[test]
    fn hosted_file_media_opens_m_url_from_the_dialled_host() {
        // A bare name (the host's --media file): /m/default/tok/name.
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let mut st = state(1, "held", 0.0, 3);
        st.media = Some(Media {
            name: "Ep 1.mkv".to_owned(),
            ..Media::default()
        });
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(
            sink.opened,
            vec!["http://127.0.0.1:18084/m/default/tok1/Ep%201.mkv"]
        );
    }

    #[test]
    fn ipv6_endpoint_host_is_bracketed_in_built_urls() {
        let mut c = welcomed();
        c.set_server_endpoint("::1", 18084);
        let mut sink = FakePlayer::default();
        let st = relay_state(1, 7, relay("m2", true), "f.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(
            sink.opened,
            vec!["http://[::1]:18084/r/default/tok1/7/f.mkv"]
        );
    }

    #[test]
    fn token_rotation_on_rewelcome_rebuilds_the_next_media_url() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let st = relay_state(1, 7, relay("m2", true), "f.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(sink.opened.len(), 1);

        // A new member after a drop (token rotates): the media already
        // open is not reopened…
        let welcome = ServerMsg::Welcome(WelcomeMessage {
            token: "tok2".to_owned(),
            member_id: "m1".to_owned(),
            instance: "boot1".to_owned(),
            ..WelcomeMessage::default()
        });
        c.on_server_msg(&welcome, t0() + 1_000, &mut sink);
        let st = relay_state(2, 7, relay("m2", true), "f.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0() + 2_000, &mut sink);
        assert_eq!(sink.opened.len(), 1, "same media keeps its player");

        // …but the next media builds its URL with the new token.
        let st = relay_state(3, 8, relay("m2", true), "g.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0() + 3_000, &mut sink);
        assert_eq!(
            sink.opened[1],
            "http://127.0.0.1:18084/r/default/tok2/8/g.mkv"
        );
    }

    #[test]
    fn relay_recovery_already_down_at_open_gets_one_attempt() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        c.on_server_msg(&interrupted(1, 70.0), t0(), &mut sink);
        sink.position_v = 0.0;
        c.on_server_msg(&interrupted(2, 70.0), t0() + 100, &mut sink);
        assert_eq!(sink.seeks, [70.0]);
    }

    fn relay_viewer() -> (Coordinator, FakePlayer) {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        c.on_server_msg(
            &ServerMsg::State(relay_state(1, 7, relay("m2", true), "f.mkv")),
            t0(),
            &mut sink,
        );
        sink.seeks.clear();
        sink.buffered_v = 8.0;
        (c, sink)
    }

    fn interrupted(event: i64, target: f64) -> ServerMsg {
        let mut source = relay("m2", true);
        source.source_gone = true;
        let mut st = relay_state(event, 7, source, "f.mkv");
        st.position = target;
        ServerMsg::State(st)
    }

    #[test]
    fn relay_recovery_limits_misses_reports_starvation_and_resyncs_once() {
        let (mut c, mut sink) = relay_viewer();
        c.on_server_msg(&interrupted(2, 4.0), t0() + 1, &mut sink);
        assert_eq!(sink.seeks, [4.0]);
        assert_eq!(
            report_of(&c.tick(t0() + 1000, &mut sink)).unwrap().buffered,
            8.0
        );
        c.on_server_msg(&interrupted(3, 99.0), t0() + 1100, &mut sink);
        assert_eq!(sink.seeks, [4.0, 99.0]);
        // mpv could not reach 99 s. Its old buffer is still available.
        sink.position_v = 4.0;
        assert_eq!(
            report_of(&c.tick(t0() + 3000, &mut sink)).unwrap().buffered,
            0.0
        );
        assert_eq!(sink.seeks, [4.0, 99.0], "heartbeat must not retry");
        for event in 4..10 {
            c.on_server_msg(
                &interrupted(event, 100.0 + event as f64),
                t0() + 3100 + event,
                &mut sink,
            );
        }
        assert_eq!(sink.seeks, [4.0, 99.0]);
        let mut back = relay_state(10, 7, relay("m2", true), "f.mkv");
        back.position = 120.0;
        for i in 0..3 {
            c.on_server_msg(&ServerMsg::State(back.clone()), t0() + 4000 + i, &mut sink);
        }
        assert_eq!(sink.seeks, [4.0, 99.0, 120.0]);
        assert_eq!(sink.opened.len(), 1);
        assert_eq!(
            report_of(&c.tick(t0() + 5000, &mut sink)).unwrap().buffered,
            8.0
        );
    }

    #[test]
    fn relay_recovery_respects_local_drag_and_drops_on_media_change() {
        let (mut c, mut sink) = relay_viewer();
        c.on_server_msg(&interrupted(1, 0.0), t0() + 10, &mut sink);
        c.user_seek(90.0, t0() + 12, &mut sink);
        c.on_server_msg(
            &ServerMsg::State(relay_state(2, 7, relay("m2", true), "f.mkv")),
            t0() + 15,
            &mut sink,
        );
        assert_eq!(sink.seeks, [90.0], "no snap back during a drag");
        assert!(c.recovery.is_none());
        c.on_server_msg(&interrupted(3, 0.0), t0() + 20, &mut sink);
        assert!(c.recovery.is_some());
        let mut other = state(4, "held", 0.0, 8);
        other.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(other), t0() + 21, &mut sink);
        assert!(c.recovery.is_none());
        assert!(c.pending_media_note().is_none());
    }

    #[test]
    fn relay_recovery_only_for_member_backed_vod() {
        for kind in [
            "server_fetch",
            "self",
            "live",
            "account",
            "server_login",
            "member",
            "offline",
        ] {
            let mut c = welcomed();
            c.set_server_endpoint("127.0.0.1", 18084);
            let mut sink = FakePlayer::default();
            let mut source = relay(if kind == "self" { "m1" } else { "m2" }, true);
            source.fetch = kind == "server_fetch";
            let mut st = relay_state(1, 7, source, "f.mkv");
            let media = st.media.as_mut().unwrap();
            media.live = kind == "live";
            if kind == "account" || kind == "server_login" {
                media.jellyfin = jellyfin_state(1, 7, "srv1", "ep1").media.unwrap().jellyfin;
                st.relay = kind == "server_login";
                if kind == "account" {
                    c.set_jellyfin_servers(vec!["srv1".into()]);
                }
            }
            c.on_server_msg(&ServerMsg::State(st.clone()), t0(), &mut sink);
            let relay = st.media.as_mut().unwrap().relay.as_mut().unwrap();
            relay.live = kind != "offline";
            relay.source_gone = kind != "offline";
            c.on_server_msg(&ServerMsg::State(st), t0() + 1, &mut sink);
            assert_eq!(
                c.recovery.is_some(),
                matches!(kind, "member" | "offline"),
                "{kind}"
            );
        }
    }

    #[test]
    fn source_gone_mid_play_keeps_playing_and_notes_it() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let st = relay_state(1, 7, relay("m2", true), "f.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(sink.opened.len(), 1);

        // Source drops (gone, in its grace): no reopen, no stop — the
        // buffered bytes keep playing; the status says so.
        let mut gone = relay("m2", true);
        gone.source_gone = true;
        gone.source_gone_since = Some("2026-01-01T12:00:00Z".to_owned());
        let st = relay_state(2, 7, gone, "f.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0() + 1_000, &mut sink);
        assert_eq!(sink.opened.len(), 1, "not reopened");
        assert_eq!(sink.stops, 0, "not stopped");
        assert_eq!(c.pending_media_note(), Some(SOURCE_GONE_NOTE));

        // Source back: the note clears, still the same player.
        let st = relay_state(3, 7, relay("m2", true), "f.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0() + 2_000, &mut sink);
        assert_eq!(c.pending_media_note(), None);
        assert_eq!(sink.opened.len(), 1);
    }

    #[test]
    fn media_removal_stops_the_player() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        let mut st = state(1, "held", 10.0, 1);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(sink.opened.len(), 1);
        let mut st = state(2, "held", 0.0, 0);
        st.media = None;
        c.on_server_msg(&ServerMsg::State(st), t0() + 1_000, &mut sink);
        assert_eq!(sink.stops, 1);
    }

    #[test]
    fn welcome_not_resumed_rereports_own_brb_standing() {
        let mut c = Coordinator::new();
        let mut sink = FakePlayer::default();
        c.set_brb(true, false);
        let welcome = ServerMsg::Welcome(WelcomeMessage {
            token: "tok2".to_owned(),
            member_id: "m9".to_owned(),
            resumed: false,
            instance: "boot1".to_owned(),
            ..WelcomeMessage::default()
        });
        let out = c.on_server_msg(&welcome, t0(), &mut sink);
        assert_eq!(
            out,
            vec![ClientMsg::Presence(presence(Presence::Brb, false))]
        );
        // A resumed welcome re-reports nothing.
        let mut c = Coordinator::new();
        c.set_brb(true, false);
        let welcome = ServerMsg::Welcome(WelcomeMessage {
            token: "tok2".to_owned(),
            member_id: "m9".to_owned(),
            resumed: true,
            ..WelcomeMessage::default()
        });
        let out = c.on_server_msg(&welcome, t0(), &mut sink);
        assert!(out.is_empty());
    }

    #[test]
    fn waiting_names_come_from_hold_and_members() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        let mut st = state(1, "held", 10.0, 1);
        st.members = vec![
            member("m1", "Me", "in"),
            member("m2", "Bob", "brb"),
            member("m3", "Ann", "in"),
        ];
        st.hold = Some(starsync_core::HoldInfo {
            brb: vec!["m2".to_owned()],
            video: vec!["m3".to_owned()],
            source: false,
            ..starsync_core::HoldInfo::default()
        });
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(c.waiting_names(), vec!["Bob", "Ann"]);
        assert_eq!(c.member_count(), 3);
    }

    #[test]
    fn play_pause_intent_follows_the_groups_wish() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        // No state yet: wish defaults to pause-side -> Play.
        assert_eq!(c.user_play_pause(t0()), vec![ClientMsg::Play]);
        let mut st = state(1, "playing", 10.0, 1);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(c.user_play_pause(t0()), vec![ClientMsg::Pause]);
    }

    mod sit_out_cases {
        use super::*;

        fn broadcast(
            c: &mut Coordinator,
            sink: &mut FakePlayer,
            st: &StateBroadcast,
            presence: &str,
            ms: i64,
        ) {
            let mut st = st.clone();
            st.members[0].presence = presence.into();
            c.on_server_msg(&ServerMsg::State(st), t0() + ms, sink);
        }
        #[test]
        fn fresh_welcome_keeps_away_presence_until_next_broadcast() {
            for presence in [Presence::Out, Presence::Afk, Presence::Brb] {
                let mut c = welcomed();
                let mut sink = FakePlayer::default();
                c.own_presence = presence;
                let mut st = state(3, "playing", 10., 7);
                st.members[0].id = "new".into();
                st.media = Some(url_media());
                let welcome = ServerMsg::Welcome(WelcomeMessage {
                    member_id: "new".into(),
                    state: Some(Box::new(st.clone())),
                    ..WelcomeMessage::default()
                });
                let out = c.on_server_msg(&welcome, t0(), &mut sink);
                assert!(matches!(&out[0], ClientMsg::Presence(p) if p.state == presence));
                assert_eq!(c.own_presence(), presence);
                assert_eq!(sink.opened.is_empty(), presence.is_out());
                broadcast(&mut c, &mut sink, &st, "in", 100);
                assert_eq!(c.own_presence(), Presence::In);
                assert_eq!(sink.opened.len(), 1);
            }
        }

        #[test]
        fn release_once_cancel_scrub_and_follow_same_event_on_return() {
            for away in ["out", "afk"] {
                let mut c = welcomed();
                let mut sink = FakePlayer::default();
                let mut st = state(3, "playing", 10., 7);
                st.media = Some(url_media());
                broadcast(&mut c, &mut sink, &st, "in", 0);
                c.user_seek(90., t0() + 5, &mut sink);
                broadcast(&mut c, &mut sink, &st, away, 10);
                broadcast(&mut c, &mut sink, &st, away, 20);
                assert_eq!(sink.stops, 1);
                assert_eq!(sink.opened.len(), 1);
                let out = c.tick(t0() + 1500, &mut sink);
                assert!(!out.iter().any(|m| matches!(m, ClientMsg::Seek(_))));
                let report = report_of(&out).unwrap();
                assert_eq!(
                    (report.media_id, report.buffered, report.position),
                    (Some(0), 0., 0.)
                );
                c.join_self();
                c.tick(t0() + 1700, &mut sink);
                assert_eq!(sink.opened.len(), 1);
                broadcast(&mut c, &mut sink, &st, "in", 2000);
                assert_eq!(sink.opened.len(), 2);
                assert_eq!(sink.position_v, 12.);
                assert!(sink.playing);
            }
        }
        #[test]
        fn brb_keeps_player_and_out_skips_intermediate_swaps() {
            let mut c = welcomed();
            c.set_jellyfin_servers(vec!["s".into()]);
            let mut sink = FakePlayer::default();
            let old = jellyfin_state(2, 1, "s", "first");
            broadcast(&mut c, &mut sink, &old, "in", 0);
            broadcast(&mut c, &mut sink, &old, "brb", 1);
            assert_eq!(sink.stops, 0);
            broadcast(&mut c, &mut sink, &old, "out", 2);
            broadcast(
                &mut c,
                &mut sink,
                &jellyfin_state(3, 2, "s", "skipped"),
                "out",
                3,
            );
            let mut current = jellyfin_state(4, 3, "s", "next");
            current.position = 105.;
            broadcast(&mut c, &mut sink, &current, "out", 4);
            c.tick(t0() + 1500, &mut sink);
            assert!(sink.jf_ticks.is_empty());
            assert_eq!(sink.jf_opens.len(), 1);
            broadcast(&mut c, &mut sink, &current, "in", 2000);
            assert_eq!(sink.jf_opens.len(), 2);
            assert_eq!(sink.jf_opens[1].item_id, "next");
            assert_eq!(sink.position_v, 105.);
            assert!(!sink.playing);
        }
        #[test]
        fn relay_keeps_feeding_while_away_until_room_switches() {
            let mut c = welcomed();
            let mut sink = FakePlayer::default();
            c.swap_file("/private/a", "a", 100);
            let st = relay_state(1, 1, relay("m1", true), "a");
            broadcast(&mut c, &mut sink, &st, "in", 0);
            assert!(matches!(
                c.take_source_actions().as_slice(),
                [SourceAction::Start { .. }]
            ));
            broadcast(&mut c, &mut sink, &st, "out", 1);
            assert_eq!(sink.stops, 1);
            assert!(c.take_source_actions().is_empty());
            broadcast(&mut c, &mut sink, &st, "in", 2);
            assert_eq!(sink.opened, ["/private/a", "/private/a"]);
            assert!(c.take_source_actions().is_empty());
            let next = relay_state(2, 2, relay("m2", true), "b");
            broadcast(&mut c, &mut sink, &next, "out", 3);
            assert_eq!(c.take_source_actions(), [SourceAction::Stop]);
            assert_eq!(sink.opened.len(), 2);
        }
        #[test]
        fn live_seek_is_cancelled_and_return_reads_a_fresh_stream_start() {
            let mut c = welcomed();
            let mut sink = live_sink();
            let mut st = live_state(1, "playing", 1010., 1000., 10.);
            broadcast(&mut c, &mut sink, &st, "in", 0);
            c.seek_live(1004., t0() + 5, &mut sink);
            c.seek_live(1003., t0() + 6, &mut sink);
            broadcast(&mut c, &mut sink, &st, "out", 7);
            assert!(c.go_live(t0() + 10, &mut sink).is_empty());
            assert!(c.seek_live(1008., t0() + 11, &mut sink).is_empty());
            assert!(
                !c.tick(t0() + 1200, &mut sink)
                    .iter()
                    .any(|m| matches!(m, ClientMsg::Seek(_)))
            );
            sink.stream_start_v = Some(2000.);
            st.position = 2010.;
            broadcast(&mut c, &mut sink, &st, "in", 2000);
            assert_eq!(sink.opened.len(), 2);
            assert_eq!(c.live_start, Some(2000.));
        }
    }

    #[test]
    fn afk_and_out_self_intents_carry_their_reasons() {
        use starsync_core::ClientMsg;
        let mut c = Coordinator::new();
        let msgs = c.set_afk_self();
        assert_eq!(c.own_presence(), Presence::Afk);
        assert!(matches!(
            &msgs[..],
            [ClientMsg::Presence(p)] if p.state == Presence::Afk && p.target.is_none()
        ));
        let msgs = c.set_out_self(Some(PresenceReason::Minimised));
        assert_eq!(c.own_presence(), Presence::Out);
        assert!(matches!(
            &msgs[..],
            [ClientMsg::Presence(p)] if p.state == Presence::Out && p.reason == Some(PresenceReason::Minimised)
        ));
        let wire = serde_json::to_string(&msgs[0]).unwrap();
        assert!(wire.contains("\"reason\":\"minimised\""), "wire: {wire}");
        let msgs = c.set_out_self(Some(PresenceReason::Closed));
        let wire = serde_json::to_string(&msgs[0]).unwrap();
        assert!(wire.contains("\"reason\":\"closed\""), "wire: {wire}");
    }

    #[test]
    fn presence_actions_for_others_and_self() {
        let mut c = welcomed();
        // Wait for Bob: BRB on his id.
        let out = c.wait_for("m2");
        assert!(matches!(
            &out[0],
            ClientMsg::Presence(p) if p.target.as_deref() == Some("m2") && p.state == Presence::Brb
        ));
        // Wait for self widens to no target (Dart '').
        let out = c.wait_for("m1");
        assert!(matches!(
            &out[0],
            ClientMsg::Presence(p) if p.target.is_none() && p.state == Presence::Brb
        ));
        // Don't wait: continue with target.
        let out = c.dont_wait_for("m2");
        assert!(matches!(
            &out[0],
            ClientMsg::Continue(i) if i.target.as_deref() == Some("m2")
        ));
        // Set out on Bob; self out has no target. No in-on-others API exists.
        let out = c.set_out(Some("m2"));
        assert!(matches!(
            &out[0],
            ClientMsg::Presence(p) if p.target.as_deref() == Some("m2") && p.state == Presence::Out
        ));
        let out = c.set_out(None);
        assert!(matches!(
            &out[0],
            ClientMsg::Presence(p) if p.target.is_none() && p.state == Presence::Out
        ));
        // Nudge never targets self; join only from out.
        assert!(c.nudge_member("m1").is_empty());
        let out = c.nudge_member("m2");
        assert!(matches!(&out[0], ClientMsg::Nudge(n) if n.target == "m2"));
        assert!(c.join_self().is_empty(), "still in: nothing to join");
        c.set_brb(false, false); // no-op while in
        c.own_presence = Presence::Out;
        let out = c.join_self();
        assert!(matches!(
            &out[0],
            ClientMsg::Presence(p) if p.target.is_none() && p.state == Presence::In
        ));
    }

    #[test]
    fn swap_url_names_the_media_from_the_url_tail() {
        let mut c = welcomed();
        let out = c.swap_url("https://example.org/a/Ep%2006.mkv?x=1");
        match &out[0] {
            ClientMsg::Swap(swap) => {
                assert_eq!(swap.media.url.as_deref(), Some("https://example.org/a/Ep%2006.mkv?x=1"));
                assert_eq!(swap.media.name, "Ep%2006.mkv");
            }
            other => panic!("expected swap, got {other:?}"),
        }
        assert!(c.swap_url("   ").is_empty());
    }

    #[test]
    fn late_page_open_resyncs_in_the_tick() {
        // A page resolution lands after the coordinator's open: the
        // tick seeks the fresh player to the extrapolated group
        // position and plays when the group plays.
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        let mut st = state(1, "playing", 10.0, 1);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        sink.position_v = 0.0;
        sink.playing = false;
        sink.just_opened = true;
        c.tick(t0() + 2_500, &mut sink);
        assert!(sink.seeks.contains(&12.5), "resynced to the group: {:?}", sink.seeks);
        assert!(sink.is_playing(), "playing group plays the late open");
        assert!(!sink.just_opened, "flag consumed");
    }

    #[test]
    fn late_open_in_a_paused_room_pauses_instead_of_autoplaying() {
        // Join into a paused/held room: a page or Jellyfin resolve lands
        // after the coordinator's open (just_opened). The fresh player
        // opens playing; the tick must pause it so mpv never autoplays
        // out of turn.
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        let mut st = state(1, "paused", 30.0, 1);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        sink.position_v = 0.0;
        sink.playing = true;
        let pauses_before = sink.pauses;
        sink.just_opened = true;
        c.tick(t0() + 2_500, &mut sink);
        assert!(sink.seeks.contains(&30.0), "landed on the room's moment: {:?}", sink.seeks);
        assert!(!sink.is_playing(), "paused room must not leave the late open playing");
        assert!(sink.pauses > pauses_before);
        assert!(!sink.just_opened, "flag consumed");
    }

    #[test]
    fn leave_is_one_bye() {
        let mut c = welcomed();
        assert_eq!(c.leave(), vec![ClientMsg::Bye]);
    }

    #[test]
    fn space_actions_map_to_coordinator_intents() {
        let mut c = welcomed();
        assert_eq!(c.apply_space_action(SpaceAction::Pause), vec![ClientMsg::Pause]);
        assert_eq!(c.apply_space_action(SpaceAction::Play), vec![ClientMsg::Play]);
        let brb = c.apply_space_action(SpaceAction::BrbKeepPlay);
        assert!(matches!(
            &brb[0],
            ClientMsg::Presence(p) if p.state == Presence::Brb && p.resume
        ));
        let back = c.apply_space_action(SpaceAction::Back);
        assert!(matches!(
            &back[0],
            ClientMsg::Presence(p) if p.state == Presence::In
        ));
        let cont = c.apply_space_action(SpaceAction::ContinueWithout);
        assert!(matches!(cont[0], ClientMsg::Continue(_)));
    }

    #[test]
    fn file_swap_emits_relay_shape_and_claim_starts_serving() {
        // Dart swapFile (session_coordinator.dart:1770-1776): the swap
        // is {name, size, relay:{}} — no url, no path — and the state
        // naming m1 as the source claims the origin: own playback
        // opens the file itself and serving starts.
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let out = c.swap_file("/media/clip.mp4", "clip.mp4", 1234);
        assert_eq!(out.len(), 1);
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["t"], json!("swap"));
        assert_eq!(json["media"]["name"], json!("clip.mp4"));
        assert_eq!(json["media"]["size"], json!(1234));
        assert_eq!(json["media"]["relay"], json!({}));
        assert!(json["media"].get("url").is_none(), "no url on a relayed swap");

        let mut sink = FakePlayer::default();
        let st = relay_state(1, 7, relay("m1", true), "clip.mp4");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(sink.opened, vec!["/media/clip.mp4"], "own file played direct");
        assert_eq!(
            c.take_source_actions(),
            vec![SourceAction::Start {
                origin: MediaOrigin::File {
                    path: "/media/clip.mp4".to_owned()
                },
                name: "clip.mp4".to_owned(),
                duration: 0.0,
            }]
        );
        // Same media again: serving continues, no second Start.
        let st = relay_state(2, 7, relay("m1", true), "clip.mp4");
        c.on_server_msg(&ServerMsg::State(st), t0() + 1_000, &mut sink);
        assert!(c.take_source_actions().is_empty());
        assert_eq!(sink.opened.len(), 1);
    }

    #[test]
    fn serving_stops_on_change_removal_and_new_swap() {
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        c.swap_file("/media/a.mkv", "a.mkv", 10);
        let st = relay_state(1, 7, relay("m1", true), "a.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(c.take_source_actions().len(), 1, "started");

        // Another media (someone else's direct link): serving stops.
        let mut st = state(2, "held", 0.0, 8);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0() + 1_000, &mut sink);
        assert_eq!(c.take_source_actions(), vec![SourceAction::Stop]);

        // Media gone while serving: stops too.
        c.swap_file("/media/b.mkv", "b.mkv", 20);
        let st = relay_state(3, 9, relay("m1", true), "b.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0() + 2_000, &mut sink);
        assert_eq!(c.take_source_actions().len(), 1, "started again");
        let mut st = state(4, "held", 0.0, 0);
        st.media = None;
        c.on_server_msg(&ServerMsg::State(st), t0() + 3_000, &mut sink);
        assert_eq!(c.take_source_actions(), vec![SourceAction::Stop]);

        // A fresh swap supersedes serving at once.
        c.swap_file("/media/c.mkv", "c.mkv", 30);
        let st = relay_state(5, 10, relay("m1", true), "c.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0() + 4_000, &mut sink);
        assert_eq!(c.take_source_actions().len(), 1);
        let _ = c.swap_url("https://example.org/d.mkv");
        assert_eq!(c.take_source_actions(), vec![SourceAction::Stop]);
        // Leave also queues the stop (when serving).
        c.swap_file("/media/e.mkv", "e.mkv", 40);
        let st = relay_state(6, 11, relay("m1", true), "e.mkv");
        c.on_server_msg(&ServerMsg::State(st), t0() + 5_000, &mut sink);
        assert_eq!(c.take_source_actions().len(), 1);
        let _ = c.leave();
        assert_eq!(c.take_source_actions(), vec![SourceAction::Stop]);
    }

    #[test]
    fn unclaimed_origin_never_serves_and_own_relay_without_one_reads_buffer() {
        // A relay naming m1 with no pending origin (a restart): the
        // viewer plan reads the server buffer, nothing is served.
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let mut sink = FakePlayer::default();
        let st = relay_state(1, 7, relay("m1", true), "clip.mp4");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(
            sink.opened,
            vec!["http://127.0.0.1:18084/r/default/tok1/7/clip.mp4"]
        );
        assert!(c.take_source_actions().is_empty());
    }

    #[test]
    fn single_playlist_swap_declares_pieces_without_the_location() {
        let mut c = welcomed();
        let base = url::Url::parse("https://cdn.example/video.m3u8").unwrap();
        let pieces = starsync_core::relay_pieces::parse_hls_playlist(
            "#EXTM3U\n#EXTINF:3,\nseg.ts\n#EXT-X-ENDLIST", &base,
        ).unwrap();
        let track = starsync_core::LinkTrackSource {
            kind: "video".into(), url: base.into(), headers: vec![],
            chunk_size: None, known_size: None, pieces: Some(std::sync::Arc::new(pieces)),
        };
        let out = c.swap_link_relayed("https://site/watch", "Page", 0, &[track]);
        let msg = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(msg["media"]["relay"]["tracks"], json!([{"kind":"video","as":"pieces"}]));
        assert!(!msg.to_string().contains("cdn.example"));
    }

    #[test]
    fn link_swap_relayed_emits_tracks_shape_and_claim_starts_serving() {
        // Dart swapLink through-me (session_coordinator.dart:1714-1716):
        // {name, size=sum, relay:{tracks:[video,audio]}} and no url;
        // the claim opens the link itself and starts serving tracks.
        let mut c = welcomed();
        c.set_server_endpoint("127.0.0.1", 18084);
        let track = |kind: &str, url: &str| starsync_core::LinkTrackSource {
            kind: kind.to_owned(),
            url: url.to_owned(),
            headers: vec![("User-Agent".to_owned(), "UA".to_owned())],
            chunk_size: None,
            known_size: Some(50),
            pieces: None,
        };
        let tracks = vec![
            track("video", "https://cdn/v.m4s"),
            track("audio", "https://cdn/a.m4s"),
        ];
        let out = c.swap_link_relayed("https://site/watch?v=1", "Page", 100, &tracks);
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["media"]["name"], json!("Page"));
        assert_eq!(json["media"]["size"], json!(100));
        assert_eq!(
            json["media"]["relay"],
            json!({"tracks":[{"kind":"video"},{"kind":"audio"}]})
        );
        assert!(json["media"].get("url").is_none(), "url dropped beside a relay");

        let mut sink = FakePlayer::default();
        let mut r = relay("m1", true);
        r.tracks = vec![
            starsync_core::RelayTrackSpec::new("video", false),
            starsync_core::RelayTrackSpec::new("audio", false),
        ];
        let st = relay_state(1, 7, r, "Page");
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(sink.opened, vec!["https://site/watch?v=1"], "own link played (sink resolves it)");
        assert_eq!(
            c.take_source_actions(),
            vec![SourceAction::Start {
                origin: MediaOrigin::Link {
                    url: "https://site/watch?v=1".to_owned(),
                    tracks: tracks.clone(),
                },
                name: "Page".to_owned(),
                duration: 0.0,
            }]
        );

        // One track: the swap relay is the single-file {} form.
        let mut c = welcomed();
        let out = c.swap_link_relayed("https://cdn/v.mp4", "v.mp4", 50, &tracks[..1]);
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["media"]["relay"], json!({}));
    }

    #[test]
    fn alone_tracks_others_present() {
        let mut c = welcomed();
        assert!(c.is_alone(), "no state yet is alone");
        let mut sink = FakePlayer::default();
        let mut st = state(1, "held", 0.0, 1);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert!(!c.is_alone(), "m2 present in the fixture state");
    }

    // -- Up next ----------------------------------------------------

    fn qitem(id: &str, how: starsync_core::QueueHow, by: &str) -> starsync_core::QueueItem {
        use starsync_core::QueueHow;
        let media = match how {
            QueueHow::Direct => Media {
                name: "Next".to_owned(),
                url: Some("https://example.org/next.mkv".to_owned()),
                ..Media::default()
            },
            QueueHow::Server => Media {
                name: "Next".to_owned(),
                url: Some("https://example.org/next.mkv".to_owned()),
                relay: Some(starsync_core::MediaRelay {
                    fetch: true,
                    ..starsync_core::MediaRelay::default()
                }),
                ..Media::default()
            },
            QueueHow::Jellyfin => Media {
                name: "Ep".to_owned(),
                jellyfin: Some(starsync_core::JellyfinRef {
                    server_id: "S1".to_owned(),
                    item_id: "I1".to_owned(),
                    title: "Ep".to_owned(),
                    ..starsync_core::JellyfinRef::default()
                }),
                ..Media::default()
            },
            _ => Media {
                name: "Next".to_owned(),
                ..Media::default()
            },
        };
        starsync_core::QueueItem {
            id: id.to_owned(),
            media,
            how,
            title: "Next".to_owned(),
            by: by.to_owned(),
            by_name: "Me".to_owned(),
            ..starsync_core::QueueItem::default()
        }
    }

    mod restart_cases {
        use super::*;
        use starsync_core::{QueueHow, QueueItem};

        fn reboot(room: StateBroadcast) -> ServerMsg {
            ServerMsg::Welcome(WelcomeMessage {
                member_id: "m9".into(),
                token: "new".into(),
                instance: "boot2".into(),
                state: Some(Box::new(room)),
                ..Default::default()
            })
        }
        fn empty() -> StateBroadcast {
            let mut r = state(0, "held", 0.0, 0);
            r.members = vec![member("m9", "Me", "in")];
            r
        }
        #[test]
        fn restart_discards_queued_live_seeks_even_before_restoration() {
            let mut c = welcomed();
            let mut sink = live_sink();
            let st = live_state(1, "playing", 1010., 1000., 0.);
            c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
            c.seek_live(1005., t0(), &mut sink);
            c.seek_live(1006., t0() + 10, &mut sink);
            assert!(c.live_seek_next.is_some());
            c.on_server_msg(&reboot(empty()), t0() + 20, &mut sink);
            assert!(c.live_seek_next.is_none());
            assert!(c.live_seek_target.is_none());
        }

        fn with_queue() -> StateBroadcast {
            let mut r = queue_state(vec![], None);
            r.media.as_mut().unwrap().swap_by = Some("m1".into());
            for (key, how, by) in [
                ("direct", QueueHow::Direct, "m2"),
                ("jf", QueueHow::Jellyfin, "m2"),
                ("local", QueueHow::File, "m1"),
                ("other", QueueHow::File, "m2"),
                ("gone", QueueHow::Through, "m1"),
                ("hidden", QueueHow::Server, "m1"),
                ("auto", QueueHow::Jellyfin, "m1"),
            ] {
                let mut item = qitem(key, how, by);
                item.key = key.into();
                item.auto = key == "auto";
                r.queue.push(item);
            }
            r
        }
        fn added(messages: &[ClientMsg]) -> Vec<&str> {
            messages
                .iter()
                .filter_map(|m| {
                    if let ClientMsg::Queue(q) = m {
                        let item = q.item.as_ref().unwrap();
                        assert!(item.by.is_empty() && item.id.is_empty());
                        Some(item.key.as_str())
                    } else {
                        None
                    }
                })
                .collect()
        }
        fn begin(c: &mut Coordinator, sink: &mut FakePlayer, old: StateBroadcast) {
            c.register_queue_local(
                "local",
                MediaOrigin::File {
                    path: "/private/movie.mkv".into(),
                },
                t0() - 100_000,
            );
            c.on_server_msg(&ServerMsg::State(old), t0(), sink);
            sink.position_v = 72.25;
            c.on_server_msg(&reboot(empty()), t0() + 10, sink);
            assert_eq!(sink.stops, 0);
        }
        #[test]
        fn finished_offer_keeps_duration_and_transport() {
            let mut c = welcomed();
            let mut sink = FakePlayer::default();
            let mut old = with_queue();
            old.media.as_mut().unwrap().duration = 125.0;
            old.transport = "finished".into();
            begin(&mut c, &mut sink, old);
            let out = c.tick(t0() + 510, &mut sink);
            assert!(matches!(out.as_slice(), [ClientMsg::Swap(s)] if s.media.duration == 125.0
                && s.restore.as_ref().unwrap().transport == "finished"));
        }

        #[test]
        fn presence_still_updates_while_waiting_for_media() {
            let mut c = welcomed();
            let mut sink = FakePlayer::default();
            begin(&mut c, &mut sink, with_queue());
            let mut waiting = empty();
            waiting.members[0].presence = "out".into();
            c.on_server_msg(&ServerMsg::State(waiting), t0() + 50, &mut sink);
            assert_eq!(c.own_presence(), Presence::Out);
            assert!(c.restart.is_some());
            assert!(c.queue_local_origin("local").is_some());
        }

        #[test]
        fn offline_waits_for_welcome_and_new_pick_preempts_offer() {
            let mut c = welcomed();
            let mut sink = FakePlayer::default();
            begin(&mut c, &mut sink, with_queue());
            c.on_link_event(&LinkEvent::Closed { detail: String::new(), code: None }, t0()+20, &mut sink);
            assert!(c.tick(t0()+600, &mut sink).is_empty());
            c.on_server_msg(&reboot(empty()), t0()+700, &mut sink);
            assert!(matches!(c.tick(t0()+701, &mut sink).as_slice(), [ClientMsg::Swap(_)]));
            let mut second = reboot(empty());
            if let ServerMsg::Welcome(ref mut welcome) = second {
                welcome.instance = "boot3".into();
            }
            c.on_server_msg(&second, t0()+800, &mut sink);
            c.swap_file("/private/new", "new", 7);
            assert!(!c.tick(t0()+2000, &mut sink).iter().any(|m| matches!(m, ClientMsg::Swap(_))));
            let mut other = relay_state(2, 1, relay("m9", true), "new");
            other.media.as_mut().unwrap().swap_by = Some("m9".into());
            let out = c.on_server_msg(&ServerMsg::State(other), t0()+2100, &mut sink);
            assert!(added(&out).is_empty());
            assert_eq!(sink.opened.last().unwrap(), "/private/new");
        }

        #[test]
        fn jellyfin_requires_linked_account_and_uses_only_ref() {
            for linked in [false, true] {
                let mut c = welcomed();
                let mut sink = FakePlayer::default();
                if linked { c.set_jellyfin_servers(vec!["s".into()]); }
                let mut old = jellyfin_state(1, 9, "s", "ep");
                old.media.as_mut().unwrap().swap_by = Some("m1".into());
                begin(&mut c, &mut sink, old);
                let out = c.tick(t0()+510, &mut sink);
                if linked {
                    assert!(matches!(out.as_slice(), [ClientMsg::Swap(s)] if s.media.url.is_none()
                        && s.media.jellyfin.as_ref().unwrap().item_id == "ep" && s.restore.is_some()));
                } else {
                    assert!(out.is_empty());
                }
            }
        }

        #[test]
        fn winner_offers_once_then_restores_queue_without_old_ids() {
            let mut c = welcomed();
            let mut sink = FakePlayer::default();
            begin(&mut c, &mut sink, with_queue());
            c.on_server_msg(&ServerMsg::State(empty()), t0() + 200, &mut sink);
            assert!(c.tick(t0() + 509, &mut sink).is_empty());
            let offer = c.tick(t0() + 510, &mut sink);
            let [ClientMsg::Swap(swap)] = offer.as_slice() else {
                panic!("{offer:?}")
            };
            let restore = swap.restore.as_ref().unwrap();
            assert_eq!(
                (restore.position, restore.transport.as_str()),
                (72.25, "playing")
            );
            assert!(c.tick(t0() + 700, &mut sink).is_empty());
            let mut room = empty();
            room.media_id = 8;
            let mut media = swap.media.clone();
            media.swap_by = Some("m9".into());
            room.media = Some(media);
            room.position = 72.25;
            let msg = ServerMsg::State(room);
            let sent = c.on_server_msg(&msg, t0() + 800, &mut sink);
            assert_eq!(added(&sent), ["direct", "jf", "local"]);
            assert!(!serde_json::to_string(&sent).unwrap().contains("/private/"));
            assert!(c.on_server_msg(&msg, t0() + 900, &mut sink).is_empty());
            assert_eq!(sink.opened.len(), 1);
            assert!(c.queue_local_origin("local").is_some());
        }
        #[test]
        fn peer_wins_only_own_local_queue_items_return() {
            let mut c = welcomed();
            let mut sink = FakePlayer::default();
            let mut old = with_queue();
            old.media.as_mut().unwrap().swap_by = Some("m2".into());
            begin(&mut c, &mut sink, old);
            assert!(
                !c.tick(t0() + 3009, &mut sink)
                    .iter()
                    .any(|m| matches!(m, ClientMsg::Swap(_)))
            );
            let mut room = queue_state(Vec::<QueueItem>::new(), None);
            room.media.as_mut().unwrap().swap_by = Some("m8".into());
            let sent = c.on_server_msg(&ServerMsg::State(room), t0() + 3010, &mut sink);
            assert_eq!(added(&sent), ["local"]);
            assert!(
                !c.tick(t0() + 5000, &mut sink)
                    .iter()
                    .any(|m| matches!(m, ClientMsg::Swap(_)))
            );
        }
        #[test]
        fn file_reclaims_source_without_sending_path() {
            let mut c = welcomed();
            let mut sink = FakePlayer::default();
            c.swap_file("/private/file.mkv", "file.mkv", 88);
            let mut old = relay_state(1, 6, relay("m1", true), "file.mkv");
            old.media.as_mut().unwrap().size = 88;
            begin(&mut c, &mut sink, old);
            c.take_source_actions();
            let offer = c.tick(t0() + 510, &mut sink);
            assert!(!serde_json::to_string(&offer).unwrap().contains("/private/"));
            assert!(
                matches!(offer.as_slice(),[ClientMsg::Swap(s)] if s.restore.is_some() && s.media.size==88)
            );
            let mut room = relay_state(1, 1, relay("m9", true), "file.mkv");
            let media = room.media.as_mut().unwrap();
            media.size = 88;
            media.swap_by = Some("m9".into());
            c.on_server_msg(&ServerMsg::State(room), t0() + 700, &mut sink);
            assert!(matches!(
                c.take_source_actions().as_slice(),
                [SourceAction::Start {
                    origin: MediaOrigin::File { .. },
                    ..
                }]
            ));
            assert_eq!(sink.opened.len(), 1);
        }
        #[test]
        fn timeout_or_unrelated_media_drops_old_queue_and_player() {
            for timeout in [true, false] {
                let mut c = welcomed();
                let mut sink = FakePlayer::default();
                begin(&mut c, &mut sink, with_queue());
                let out = if timeout {
                    c.tick(t0() + 30_010, &mut sink)
                } else {
                    let mut next = queue_state(vec![], None);
                    next.media.as_mut().unwrap().url = Some("https://example.org/different.mp4".into());
                    c.on_server_msg(&ServerMsg::State(next), t0() + 100, &mut sink)
                };
                assert_eq!(sink.stops, 1);
                assert!(c.restart.is_none());
                assert!(
                    !out.iter()
                        .any(|m| matches!(m, ClientMsg::Swap(_) | ClientMsg::Queue(_)))
                );
            }
        }
        #[test]
        fn guest_rebuilds_relay_even_when_media_number_repeats() {
            let mut c = welcomed();
            c.set_server_endpoint("127.0.0.1", 18084);
            let mut sink = FakePlayer::default();
            let old = relay_state(1, 1, relay("m2", true), "test.mkv");
            c.on_server_msg(&ServerMsg::State(old.clone()), t0(), &mut sink);
            c.on_server_msg(&reboot(old), t0() + 1, &mut sink);
            assert_eq!(sink.opened.len(), 2);
            assert!(sink.opened[1].contains("/new/1/"));
        }
    }

    fn queue_state(items: Vec<starsync_core::QueueItem>, play: Option<&str>) -> StateBroadcast {
        let mut st = state(1, "playing", 10.0, 1);
        st.media = Some(url_media());
        st.queue = items;
        st.queue_play = play.map(str::to_owned);
        st
    }

    #[test]
    fn queue_play_swaps_per_how_when_i_am_the_performer() {
        use starsync_core::QueueHow;
        // Direct, added by me: the url goes up with the queue id.
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        let out = c.on_server_msg(
            &ServerMsg::State(queue_state(vec![qitem("q1", QueueHow::Direct, "m1")], Some("q1"))),
            t0(),
            &mut sink,
        );
        assert_eq!(out.len(), 1, "{out:?}");
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["t"], "swap");
        assert_eq!(json["queueId"], "q1");
        assert_eq!(json["media"]["url"], "https://example.org/next.mkv");
        // Again at once: in flight, not put up twice (25 s mark).
        let out = c.on_server_msg(
            &ServerMsg::State(queue_state(vec![qitem("q1", QueueHow::Direct, "m1")], Some("q1"))),
            t0() + 1_000,
            &mut sink,
        );
        assert!(out.is_empty(), "still performing: {out:?}");
        // After the mark expires it is tried again.
        let out = c.on_server_msg(
            &ServerMsg::State(queue_state(vec![qitem("q1", QueueHow::Direct, "m1")], Some("q1"))),
            t0() + 26_000,
            &mut sink,
        );
        assert_eq!(out.len(), 1, "re-asked after 25 s: {out:?}");

        // Exercise both redacted and legacy queue broadcasts.
        for url in [None, Some("https://example.org/next.mkv")] {
            let mut c = welcomed();
            let mut item = qitem("q2", QueueHow::Server, "m1");
            item.media.url = url.map(str::to_owned);
            item.media.ref_ = Some(serde_json::json!({"id": "episode"}));
            let out = c.on_server_msg(
                &ServerMsg::State(queue_state(vec![item], Some("q2"))),
                t0(),
                &mut sink,
            );
            assert!(matches!(out.as_slice(), [starsync_core::ClientMsg::Swap(_)]));
            let json = serde_json::to_value(&out[0]).unwrap();
            assert_eq!(json["queueId"], "q2");
            assert_eq!(json["media"]["relay"]["fetch"], true);
            assert_eq!(json["media"]["url"].as_str(), url);
            assert_eq!(json["media"]["ref"]["id"], "episode");
        }

        // Not my item, someone else can put it up: I do nothing.
        let mut c = welcomed();
        let out = c.on_server_msg(
            &ServerMsg::State(queue_state(vec![qitem("q1", QueueHow::Direct, "m2")], Some("q1"))),
            t0(),
            &mut sink,
        );
        assert!(out.is_empty(), "Bob puts his own up: {out:?}");
    }

    #[test]
    fn queue_play_through_and_file_use_the_local_map() {
        use starsync_core::QueueHow;
        let mut sink = FakePlayer::default();
        // Through-me link registered under its key.
        let mut c = welcomed();
        c.register_queue_local(
            "keylink12345",
            MediaOrigin::Link {
                url: "https://site/watch?v=1".to_owned(),
                tracks: vec![starsync_core::LinkTrackSource {
                    kind: String::new(),
                    url: "https://cdn/v.mp4".to_owned(),
                    headers: Vec::new(),
                    chunk_size: None,
                    known_size: Some(42),
                    pieces: None,
                }],
            },
            t0(),
        );
        let mut item = qitem("q3", QueueHow::Through, "m1");
        item.key = "keylink12345".to_owned();
        let out = c.on_server_msg(
            &ServerMsg::State(queue_state(vec![item], Some("q3"))),
            t0(),
            &mut sink,
        );
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["queueId"], "q3");
        assert!(json["media"].get("url").is_none(), "the url never leaves: {json}");
        assert_eq!(json["media"]["relay"], json!({}), "one file: empty relay");

        // File registered under its key.
        let mut c = welcomed();
        c.register_queue_local(
            "keyfile12345",
            MediaOrigin::File { path: "/shows/Ep 07.mkv".to_owned() },
            t0(),
        );
        let mut item = qitem("q4", QueueHow::File, "m1");
        item.key = "keyfile12345".to_owned();
        item.media.ref_ = Some(json!({"kind":"episode","anilistId":114308,"anilistEp":2}));
        item.media.name = "Ep 07.mkv".to_owned();
        item.media.size = 123;
        let out = c.on_server_msg(
            &ServerMsg::State(queue_state(vec![item], Some("q4"))),
            t0(),
            &mut sink,
        );
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["queueId"], "q4");
        assert_eq!(json["media"]["ref"]["anilistId"], 114308);
        assert_eq!(json["media"]["ref"]["anilistEp"], 2);
        assert_eq!(json["media"]["name"], "Ep 07.mkv");
        assert_eq!(json["media"]["size"], 123);
        assert_eq!(json["media"]["relay"], json!({}));

        // File whose key this app no longer has: taken off with why.
        let mut c = welcomed();
        let mut item = qitem("q5", QueueHow::File, "m1");
        item.key = "keygone12345".to_owned();
        let out = c.on_server_msg(
            &ServerMsg::State(queue_state(vec![item], Some("q5"))),
            t0(),
            &mut sink,
        );
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["t"], "queue");
        assert_eq!(json["op"], "remove");
        assert_eq!(json["id"], "q5");
        assert_eq!(
            json["why"],
            "couldn't play it (it isn't on this computer any more)"
        );
    }

    #[test]
    fn queue_play_jellyfin_needs_my_account_picture() {
        use starsync_core::QueueHow;
        let mut sink = FakePlayer::default();
        let mut st = queue_state(vec![qitem("q6", QueueHow::Jellyfin, "m2")], Some("q6"));
        // I report jf access for S1, Bob does not: I am the performer.
        st.members[0].jf = Some(std::collections::BTreeMap::from([("S1".to_owned(), true)]));
        // But my account picture says nothing linked: cannot play.
        let mut c = welcomed();
        let out = c.on_server_msg(&ServerMsg::State(st.clone()), t0(), &mut sink);
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["op"], "remove", "{json}");
        assert_eq!(json["why"], "couldn't play it (no Jellyfin account here for it)");
        // With the account linked the ref goes up with the queue id.
        let mut c = welcomed();
        c.set_jellyfin_servers(vec!["S1".to_owned()]);
        let out = c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["t"], "swap");
        assert_eq!(json["queueId"], "q6");
        assert_eq!(json["media"]["jellyfin"]["itemId"], "I1");
        assert!(json["media"].get("url").is_none());
    }

    #[test]
    fn queue_ops_serialize_as_dart_builds_them() {
        let mut c = welcomed();
        let mut sink = FakePlayer::default();
        c.on_server_msg(
            &ServerMsg::State(queue_state(
                vec![qitem("q1", starsync_core::QueueHow::Direct, "m2")],
                None,
            )),
            t0(),
            &mut sink,
        );
        // Play now on Bob's item: I ask the server (play intent).
        let out = c.queue_play_now("q1", t0());
        assert_eq!(
            serde_json::to_value(&out[0]).unwrap(),
            json!({"t":"queue","op":"play","id":"q1"})
        );
        // Skip: the head, by the same rule.
        let out = c.queue_skip(t0());
        assert_eq!(serde_json::to_value(&out[0]).unwrap(), json!({"t":"queue","op":"play","id":"q1"}));
        let out = c.queue_move("q1", 0);
        assert_eq!(
            serde_json::to_value(&out[0]).unwrap(),
            json!({"t":"queue","op":"move","id":"q1","to":0})
        );
        let out = c.queue_remove("q1", "");
        assert_eq!(
            serde_json::to_value(&out[0]).unwrap(),
            json!({"t":"queue","op":"remove","id":"q1"})
        );
        let out = c.queue_cancel();
        assert_eq!(serde_json::to_value(&out[0]).unwrap(), json!({"t":"queue","op":"cancel"}));
        // Unknown id: nothing.
        assert!(c.queue_play_now("nope", t0()).is_empty());
    }

    #[test]
    fn continuation_gating_alone_swapper_absent_and_dedup() {
        let mut sink = FakePlayer::default();
        let with_swapper = |swap_by: Option<&str>, members: Vec<Member>| {
            let mut st = state(1, "playing", 10.0, 7);
            let mut media = url_media();
            media.swap_by = swap_by.map(str::to_owned);
            st.media = Some(media);
            st.members = members;
            st
        };
        // I put it up: I may add what continues it.
        let mut c = welcomed();
        c.on_server_msg(
            &ServerMsg::State(with_swapper(Some("m1"), vec![
                member("m1", "Me", "in"),
                member("m2", "Bob", "in"),
            ])),
            t0(),
            &mut sink,
        );
        assert_eq!(c.continuation_request(), Some(7));
        // Adding it marks the media; no second ask.
        let out = c.queue_add_continuation(
            7,
            qitem("", starsync_core::QueueHow::Direct, "m1"),
            "",
            None,
            t0(),
        );
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["item"]["auto"], true);
        assert_eq!(json["item"]["for"], 7);
        assert_eq!(c.continuation_request(), None);
        c.on_server_msg(
            &ServerMsg::State(with_swapper(Some("m1"), vec![
                member("m1", "Me", "in"),
                member("m2", "Bob", "in"),
            ])),
            t0() + 500,
            &mut sink,
        );
        assert_eq!(c.continuation_request(), None, "not twice for one media");

        // Bob put it up and is present: not mine.
        let mut c = welcomed();
        c.on_server_msg(
            &ServerMsg::State(with_swapper(Some("m2"), vec![
                member("m1", "Me", "in"),
                member("m2", "Bob", "in"),
            ])),
            t0(),
            &mut sink,
        );
        assert_eq!(c.continuation_request(), None);

        // Bob put it up but is out: first present is me.
        let mut c = welcomed();
        c.on_server_msg(
            &ServerMsg::State(with_swapper(Some("m2"), vec![
                member("m1", "Me", "in"),
                member("m2", "Bob", "out"),
            ])),
            t0(),
            &mut sink,
        );
        assert_eq!(c.continuation_request(), Some(7));

        // Setting off: never.
        let mut c = welcomed();
        c.set_auto_advance(false);
        c.on_server_msg(
            &ServerMsg::State(with_swapper(Some("m1"), vec![
                member("m1", "Me", "in"),
                member("m2", "Bob", "in"),
            ])),
            t0(),
            &mut sink,
        );
        assert_eq!(c.continuation_request(), None);

        // An auto item already queued for this media: settled.
        let mut c = welcomed();
        let mut st = with_swapper(Some("m1"), vec![
            member("m1", "Me", "in"),
            member("m2", "Bob", "in"),
        ]);
        let mut auto = qitem("q9", starsync_core::QueueHow::Direct, "m2");
        auto.auto = true;
        auto.for_media = 7;
        st.queue = vec![auto];
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(c.continuation_request(), None);

        // Clear (cancel): does not come back for this media.
        let mut c = welcomed();
        c.on_server_msg(
            &ServerMsg::State(with_swapper(Some("m1"), vec![
                member("m1", "Me", "in"),
                member("m2", "Bob", "in"),
            ])),
            t0(),
            &mut sink,
        );
        assert_eq!(c.continuation_request(), Some(7));
        let out = c.queue_clear_continuation();
        assert_eq!(serde_json::to_value(&out[0]).unwrap()["op"], "cancel");
        c.on_server_msg(
            &ServerMsg::State(with_swapper(Some("m1"), vec![
                member("m1", "Me", "in"),
                member("m2", "Bob", "in"),
            ])),
            t0() + 500,
            &mut sink,
        );
        assert_eq!(c.continuation_request(), None, "cleared stays cleared");
    }

    #[test]
    fn advance_cancel_feed_hides_the_continuation() {
        let mut sink = FakePlayer::default();
        let mut c = welcomed();
        let mut st = state(1, "playing", 10.0, 7);
        let mut media = url_media();
        media.swap_by = Some("m1".to_owned());
        st.media = Some(media);
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert_eq!(c.continuation_request(), Some(7));
        let feed = starsync_core::FeedMessage {
            action: "advance-cancel".to_owned(),
            ..starsync_core::FeedMessage::default()
        };
        c.on_server_msg(&ServerMsg::Feed(feed), t0(), &mut sink);
        let mut st = state(2, "playing", 11.0, 7);
        let mut media = url_media();
        media.swap_by = Some("m1".to_owned());
        st.media = Some(media);
        c.on_server_msg(&ServerMsg::State(st), t0() + 500, &mut sink);
        assert_eq!(c.continuation_request(), None);
    }

    #[test]
    fn paused_by_tracks_pause_and_play_feed() {
        let mut sink = FakePlayer::default();
        let mut c = welcomed();
        let pause = starsync_core::FeedMessage {
            action: "pause".to_owned(),
            actor_id: Some("m2".to_owned()),
            ..starsync_core::FeedMessage::default()
        };
        c.on_server_msg(&ServerMsg::Feed(pause), t0(), &mut sink);
        assert_eq!(c.paused_by(), Some("m2"));
        // The server's own pause line does not count.
        let pause = starsync_core::FeedMessage {
            action: "pause".to_owned(),
            actor_id: Some("server".to_owned()),
            ..starsync_core::FeedMessage::default()
        };
        c.on_server_msg(&ServerMsg::Feed(pause), t0(), &mut sink);
        assert_eq!(c.paused_by(), Some("m2"));
        let play = starsync_core::FeedMessage {
            action: "play".to_owned(),
            ..starsync_core::FeedMessage::default()
        };
        c.on_server_msg(&ServerMsg::Feed(play), t0(), &mut sink);
        assert_eq!(c.paused_by(), None);
    }

    // -- Live streams ---------------------------------------------------

    fn live_state(
        event_id: i64,
        transport: &str,
        position: f64,
        live_from: f64,
        behind: f64,
    ) -> StateBroadcast {
        let mut st = state(event_id, transport, position, 3);
        let mut media = url_media();
        media.live = true;
        media.duration = 0.0;
        media.size = 0;
        st.media = Some(media);
        st.live_from = live_from;
        st.behind = behind;
        st
    }

    /// A fake live player at stream time 1010 (position 10, its 0 is
    /// stream time 1000, duration 40), caching player time 0..40.
    fn live_sink() -> FakePlayer {
        FakePlayer {
            position_v: 10.0,
            duration_v: 40.0,
            buffered_v: 5.0,
            stream_start_v: Some(1000.0),
            cached_v: starsync_core::CachedRanges { ranges: vec![(0.0, 40.0)], to_end: false },
            ..FakePlayer::default()
        }
    }

    fn reports(msgs: &[ClientMsg]) -> Vec<&ReportMessage> {
        msgs.iter()
            .filter_map(|m| match m {
                ClientMsg::Report(r) => Some(r),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn old_scrub_does_not_flush_into_empty_or_waiting_media() {
        for next in [state(2, "held", 0.0, 1), relay_state(2, 7, relay("m2", false), "next")] {
            let mut c = welcomed();
            let mut sink = FakePlayer::default();
            let mut st = state(1, "held", 10.0, 1);
            st.media = Some(url_media());
            c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
            c.user_seek(40.0, t0() + 50, &mut sink);
            c.on_server_msg(&ServerMsg::State(next), t0() + 100, &mut sink);
            assert!(!c.tick(t0() + 500, &mut sink).iter().any(|m| matches!(m, ClientMsg::Seek(_))));
        }
    }

    #[test]
    fn live_swap_retires_old_window_and_queued_seek() {
        let mut c = welcomed();
        let mut sink = live_sink();
        let mut st = live_state(1, "playing", 1010., 1000., 0.);
        c.on_server_msg(&ServerMsg::State(st.clone()), t0(), &mut sink);
        c.live_window.note_edge(1040., 1039., 0.);
        c.seek_live(1005., t0(), &mut sink);
        c.seek_live(1006., t0() + 10, &mut sink);
        assert!(c.live_seek_next.is_some());
        assert!(c.live_window.edge_at(0.).is_some());
        st.media_id += 1;
        st.event_id += 1;
        sink.stream_start_v = Some(100.);
        st.position = 110.;
        st.live_from = 100.;
        c.on_server_msg(&ServerMsg::State(st), t0() + 20, &mut sink);
        assert_eq!(c.live_window.edge_at(0.), None);
        assert!(!c.tick(t0() + 500, &mut sink).iter().any(|m| matches!(m, ClientMsg::Seek(_))));
    }

    #[test]
    fn newer_live_event_replaces_local_target_and_unknown_duration_has_no_edge() {
        let mut c = welcomed();
        let mut sink = live_sink();
        sink.duration_v = 0.;
        let mut st = live_state(1, "playing", 1010., 1000., 0.);
        c.on_server_msg(&ServerMsg::State(st.clone()), t0(), &mut sink);
        c.seek_live(1005., t0(), &mut sink);
        assert!(c.live_seek_target.is_some());
        st.event_id += 1;
        c.on_server_msg(&ServerMsg::State(st), t0() + 50, &mut sink);
        assert!(c.live_seek_target.is_none());
        let msgs = c.tick(t0() + 1000, &mut sink);
        assert_eq!(reports(&msgs)[0].edge, None);
        assert_eq!(c.live_window.edge_at(0.), None);
    }

    #[test]
    fn live_report_carries_stream_time_edge_and_no_duration() {
        let mut c = welcomed();
        let mut sink = live_sink();
        c.on_server_msg(&ServerMsg::State(live_state(1, "playing", 1010.0, 0.0, 0.0)), t0(), &mut sink);
        assert!(c.is_live());
        assert!(sink.live_hints.contains(&true), "live media opens live: {:?}", sink.live_hints);
        // The open reset the fake's position; the follow step seeked
        // it to the group's point in player time.
        assert_eq!(sink.seeks, vec![10.0]);
        sink.position_v = 10.0;
        let msgs = c.tick(t0() + 1_000, &mut sink);
        let reps = reports(&msgs);
        assert_eq!(reps.len(), 1);
        let r = reps[0];
        assert_eq!(r.position, 1010.0, "time-pos + demuxer-start-time");
        assert_eq!(r.edge, Some(1040.0), "duration + demuxer-start-time");
        assert_eq!(r.duration, None, "a live player never sends its growing length");
        assert_eq!(r.from, None, "no window read: it cannot rewind");
        assert_eq!(r.media_id, Some(3));
    }

    #[test]
    fn live_window_polls_once_and_discards_superseded_reads() {
        let mut c = welcomed();
        let mut sink = live_sink();
        sink.delayed_reads = Some(Vec::new());
        sink.live_load_v = Some(("https://cdn/a.m3u8".to_owned(), Vec::new()));
        c.live_window.note_edge(1040., 1039., 0.);
        c.live_window_maybe_read(&mut sink);
        c.live_window_maybe_read(&mut sink);
        let reads = sink.delayed_reads.as_mut().unwrap();
        assert_eq!(reads.len(), 1);
        let window = starsync_core::HlsWindow { secs: 900., count: 450 };
        reads.pop().unwrap().send(Some(window)).unwrap();
        c.live_window_maybe_read(&mut sink);
        assert!(c.live_window.from_at(0.).is_some());

        sink.live_load_v = Some(("https://cdn/b.m3u8".to_owned(), Vec::new()));
        c.live_window_maybe_read(&mut sink);
        assert!(c.live_window.from_at(0.).is_none());
        sink.live_load_v = Some(("https://cdn/c.m3u8".to_owned(), Vec::new()));
        c.live_window_maybe_read(&mut sink);
        let reads = sink.delayed_reads.take().unwrap();
        assert_eq!(reads.len(), 2);
        assert!(reads[0].send(Some(window)).is_err());
        drop(reads);
        c.live_window_maybe_read(&mut sink);
        assert!(c.live_read.is_none());
        assert!(c.live_window.from_at(0.).is_none());
    }

    #[test]
    fn live_report_with_window_carries_from_and_the_end_sends_duration() {
        let mut c = welcomed();
        let mut sink = live_sink();
        sink.live_load_v = Some(("https://cdn/x/index.m3u8".to_owned(), Vec::new()));
        sink.window_v = Some(starsync_core::HlsWindow { secs: 900.0, count: 450 });
        c.on_server_msg(&ServerMsg::State(live_state(1, "playing", 1010.0, 0.0, 0.0)), t0(), &mut sink);
        sink.position_v = 10.0;
        let msgs = c.tick(t0() + 1_000, &mut sink);
        let r = reports(&msgs)[0].clone();
        // Edge 1040 noted at the tick; from = edge - 900 + 3 segments (6 s).
        assert_eq!(r.from, Some(146.0));
        assert_eq!(r.edge, Some(1040.0));
        // Reached the end: duration says so, without edge/from.
        sink.completed_v = true;
        let msgs = c.tick(t0() + 2_000, &mut sink);
        let r = reports(&msgs)[0].clone();
        assert_eq!(r.duration, Some(1010.0));
        assert_eq!(r.edge, None);
        assert_eq!(r.from, None);
    }

    #[test]
    fn a_length_that_keeps_growing_turns_the_reports_live() {
        let mut c = welcomed();
        let mut sink = live_sink();
        let mut st = state(1, "held", 10.0, 3);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        sink.position_v = 10.0;
        let mut last = Vec::new();
        for (i, dur) in [10.0, 12.0, 14.0, 16.0].into_iter().enumerate() {
            sink.duration_v = dur;
            last = c.tick(t0() + 1_000 * (i as i64 + 1), &mut sink);
            if i < 3 {
                assert_eq!(reports(&last)[0].duration, Some(dur), "still a file at tick {i}");
                assert!(!c.growing());
            }
        }
        assert!(c.growing());
        let r = reports(&last)[0];
        assert_eq!(r.position, 1010.0, "growing: stream time from here on");
        assert_eq!(r.edge, Some(1016.0));
        assert_eq!(r.duration, None);
    }

    #[test]
    fn live_seek_clamps_to_live_from_and_go_live_targets_the_top() {
        let mut c = welcomed();
        let mut sink = live_sink();
        let st = live_state(1, "playing", 3000.0, 2500.0, 0.0);
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        sink.position_v = 2000.0;
        sink.cached_v = starsync_core::CachedRanges { ranges: vec![(0.0, 4000.0)], to_end: false };
        sink.seeks.clear();
        // A rewind below the window: this player goes to liveFrom at
        // once (player time); the wire carries the asked time (the
        // server clamps it there too).
        let msgs = c.seek_live(2400.0, t0(), &mut sink);
        assert_eq!(sink.seeks, vec![1500.0]);
        assert_eq!(
            msgs,
            vec![ClientMsg::Seek(SeekIntent { position: 2400.0, seq: 0, extra: Default::default() })]
        );
        // Rapid repeat seeks queue behind the gap and flush run-on.
        assert!(c.seek_live(100.0, t0(), &mut sink).is_empty());
        let msgs = c.tick(t0() + 300, &mut sink);
        let seeks: Vec<f64> = msgs
            .iter()
            .filter_map(|m| match m {
                ClientMsg::Seek(s) => Some(s.position),
                _ => None,
            })
            .collect();
        assert_eq!(seeks.len(), 1);
        assert!((seeks[0] - 100.3).abs() < 1e-9, "run on while playing: {seeks:?}");
        // Go live: a seek past the top (3010 at t0+10s) at once here,
        // the top on the wire + 60, as Dart sends it.
        let msgs = c.go_live(t0() + 10_000, &mut sink);
        assert_eq!(sink.seeks.last(), Some(&2010.0));
        assert_eq!(
            msgs,
            vec![ClientMsg::Seek(SeekIntent { position: 3070.0, seq: 0, extra: Default::default() })]
        );
    }

    #[test]
    fn live_without_a_window_only_go_live_moves_anyone() {
        let mut c = welcomed();
        let mut sink = live_sink();
        // 120 s behind live, no window everyone can rewind in.
        c.on_server_msg(&ServerMsg::State(live_state(1, "playing", 3000.0, 0.0, 120.0)), t0(), &mut sink);
        sink.position_v = 2000.0;
        sink.cached_v = starsync_core::CachedRanges { ranges: vec![(0.0, 4000.0)], to_end: false };
        sink.seeks.clear();
        assert!(c.seek_live(2000.0, t0(), &mut sink).is_empty());
        assert!(sink.seeks.is_empty());
        let msgs = c.go_live(t0(), &mut sink);
        assert_eq!(sink.seeks, vec![2120.0], "the live top (3120) in player time");
        assert_eq!(
            msgs,
            vec![ClientMsg::Seek(SeekIntent { position: 3180.0, seq: 0, extra: Default::default() })]
        );
    }

    #[test]
    fn cold_live_open_obeys_current_transport_without_a_player_time_seek() {
        for (transport, position, play) in [
            ("playing", 1010., true),
            ("held", 0., true),
            ("held", 1010., false),
            ("finished", 0., false),
        ] {
            let mut c = welcomed();
            let mut sink = FakePlayer::default();
            c.on_server_msg(&ServerMsg::State(live_state(1, "playing", 1010., 0., 0.)), t0(), &mut sink);
            c.on_server_msg(&ServerMsg::State(live_state(2, transport, position, 0., 0.)), t0() + 10, &mut sink);
            sink.playing = false;
            sink.just_opened = true;
            sink.seeks.clear();
            c.tick(t0() + 20, &mut sink);
            assert_eq!(sink.is_playing(), play, "{transport} at {position}");
            assert!(sink.seeks.is_empty() && !sink.just_opened);
        }
    }

    #[test]
    fn apply_live_rates_near_the_point_plays_at_zero_and_stops_at_finished() {
        let mut c = welcomed();
        let mut sink = live_sink();
        c.on_server_msg(&ServerMsg::State(live_state(1, "playing", 1010.0, 0.0, 0.0)), t0(), &mut sink);
        // Past the settle, 0.6 s behind the (run-on) group point:
        // the rate goes up 3 %.
        sink.position_v = 11.5;
        c.on_server_msg(
            &ServerMsg::State(live_state(1, "playing", 1010.0, 0.0, 0.0)),
            t0() + 2_100,
            &mut sink,
        );
        assert!(
            sink.rates.iter().any(|r| (r - 1.03).abs() < 1e-12),
            "rates: {:?}",
            sink.rates
        );
        // Finished: a playing player pauses where it is.
        sink.playing = true;
        c.on_server_msg(
            &ServerMsg::State(live_state(2, "finished", 1010.0, 0.0, 0.0)),
            t0() + 2_000,
            &mut sink,
        );
        assert!(!sink.is_playing());

        // Held at 0 (no live point yet): it plays to report one.
        let mut c = welcomed();
        let mut sink = live_sink();
        c.on_server_msg(&ServerMsg::State(live_state(1, "held", 0.0, 0.0, 0.0)), t0(), &mut sink);
        assert!(sink.is_playing(), "held at 0 plays");
    }

    #[test]
    fn user_seek_is_inert_on_live_and_nudge_rewinds_in_the_window() {
        let mut c = welcomed();
        let mut sink = live_sink();
        c.on_server_msg(&ServerMsg::State(live_state(1, "playing", 3000.0, 2500.0, 0.0)), t0(), &mut sink);
        sink.position_v = 2000.0;
        sink.cached_v = starsync_core::CachedRanges { ranges: vec![(0.0, 4000.0)], to_end: false };
        sink.seeks.clear();
        assert!(c.user_seek(123.0, t0(), &mut sink).is_empty());
        assert!(sink.seeks.is_empty());
        let msgs = c.nudge(-60.0, t0(), &mut sink);
        assert_eq!(sink.seeks, vec![1940.0]);
        assert_eq!(
            msgs,
            vec![ClientMsg::Seek(SeekIntent { position: 2940.0, seq: 0, extra: Default::default() })]
        );
    }

    #[test]
    fn a_point_out_of_the_cache_reopens_the_stream_there() {
        let mut c = welcomed();
        let mut sink = live_sink();
        sink.live_load_v = Some(("https://cdn/x/index.m3u8".to_owned(), Vec::new()));
        sink.window_v = Some(starsync_core::HlsWindow { secs: 900.0, count: 450 });
        c.on_server_msg(&ServerMsg::State(live_state(1, "playing", 1010.0, 0.0, 0.0)), t0(), &mut sink);
        sink.position_v = 10.0;
        // The report tick notes the edge the window runs on with.
        let _ = c.tick(t0() + 1_000, &mut sink);
        // The group rewinds to before this player's cache: it opens
        // the stream again there (loading state on the pill).
        c.on_server_msg(&ServerMsg::State(live_state(2, "held", 900.0, 146.0, 0.0)), t0() + 1_500, &mut sink);
        assert_eq!(sink.reopened, vec![73], "segments back to open just before 900");
        assert!(c.live_loading());
    }
}
