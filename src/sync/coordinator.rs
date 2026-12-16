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
//! app's source channel (`media::relay_source`). Jellyfin origins
//! and server-restart restore (`resumeAs`) are later slices.
//!
//! Remainders (documented, next slices): serving a Jellyfin origin
//! to viewers without an account (the relay-feeder seam),
//! live-stream follow (`_applyLive`), relay recovery
//! (`media.recover` beyond the source-gone note), server-restart
//! media restore (`_beginRestore`), out-member unload
//! (`_holdForOut`), AFK watching. Own-account Jellyfin resolve,
//! `report.jf` and the progress heartbeat are wired here; the
//! resolve/open/report work itself is the app sink's
//! (`session_sink::JellyfinPlayback`).
//!
//! All clocks are injected local epoch ms; server-clock math goes
//! through core `ClockSync`/`server_position_at`.

use starsync_core::constants::MAX_MEMBER_ERROR_LENGTH;
use starsync_core::media_plan::{
    MediaOrigin, ServerEndpoint, ViewerPlanInput, ViewerSource, alone_in, file_swap_decision,
    link_swap_decision, plan_viewer_media,
};
use starsync_core::state_diff::{local_play_allowed, server_position_at};
use starsync_core::user_seek::flush_position;
use starsync_core::{
    ChatMessage, ChatNotice, ClockSync, ContinueIntent, PlayerAction, Presence, PresenceIntent,
    ReportMessage, SeekIntent, SeekRetry, ServerMsg, SpaceAction, StateBroadcast, StateDiff,
    UserSeekGate,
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
    fn position(&self) -> f64;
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
    /// Drop the current media.
    fn stop(&mut self);
    fn take_error(&mut self) -> Option<String>;
    /// Apply a finished page resolution, if any (the app sink opens
    /// the resolved media; fakes and direct players have none).
    fn poll_pending(&mut self) {}
    /// A page resolution opened since the last tick: the tick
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
    /// How the current Jellyfin media plays here, for `report.jf`:
    /// `Some(true)` own account, `Some(false)` relayed, `None` no
    /// plan yet or blocked (Dart `jfAccess`).
    fn jellyfin_access(&self) -> Option<bool> {
        None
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
}

/// Chat lines kept for the (next slice's) chat panel.
pub const CHAT_CAP: usize = 200;
/// Feed notice lines kept.
pub const NOTICE_CAP: usize = 200;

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
    seek_gate: UserSeekGate,
    seek_retry: SeekRetry,
    last_state: Option<StateBroadcast>,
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
    /// Media id a pending note was set for.
    pending_media_id: Option<i64>,
    own_presence: Presence,
    was_play_allowed: bool,
    last_event_id: i64,
    chat_lines: Vec<ChatNotice>,
    notices: Vec<String>,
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
            seek_gate: UserSeekGate::new(),
            seek_retry: SeekRetry::new(),
            last_state: None,
            own_member_id: String::new(),
            own_token: String::new(),
            server_host: String::new(),
            server_port: 0,
            can_resolve_pages: true,
            opened_media_id: None,
            pending_media_id: None,
            own_presence: Presence::In,
            was_play_allowed: false,
            last_event_id: -1,
            chat_lines: Vec::new(),
            notices: Vec::new(),
            pending_media_note: None,
            feed_after: 0,
            last_ping_at: None,
            last_report_at: None,
            pending_origin: None,
            active_origin: None,
            serving_media_id: None,
            source_actions: Vec::new(),
            jf_servers: Vec::new(),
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
        }
    }

    /// The Jellyfin servers this install plays with its own account
    /// (the app refreshes from its account store each drain).
    pub fn set_jellyfin_servers(&mut self, servers: Vec<String>) {
        self.jf_servers = servers;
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
                if let Some(access) = access {
                    entries.push((server_id.clone(), access));
                }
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
        self.last_state.as_ref()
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
        self.server_host = host.to_owned();
        self.server_port = port;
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

    pub fn pending_media_note(&self) -> Option<&str> {
        self.pending_media_note.as_deref()
    }

    pub fn feed_after(&self) -> i64 {
        self.feed_after
    }

    pub fn member_count(&self) -> usize {
        self.last_state.as_ref().map_or(0, |s| s.members.len())
    }

    /// Everyone in the room, as last broadcast (empty before any state).
    pub fn members(&self) -> Vec<starsync_core::Member> {
        self.last_state
            .as_ref()
            .map(|s| s.members.clone())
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
                if !welcome.resumed && self.own_presence != Presence::In {
                    out.push(ClientMsg::Presence(PresenceIntent {
                        target: None,
                        state: self.own_presence,
                        reason: None,
                        resume: false,
                        extra: Default::default(),
                    }));
                }
                for feed in &welcome.feed {
                    if feed.seq > self.feed_after {
                        self.feed_after = feed.seq;
                    }
                }
                if let Some(state) = &welcome.state {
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
            ServerMsg::Chat(chat) => {
                self.chat_lines.push(chat.clone());
                if self.chat_lines.len() > CHAT_CAP {
                    let excess = self.chat_lines.len() - CHAT_CAP;
                    self.chat_lines.drain(..excess);
                }
                Vec::new()
            }
            ServerMsg::Nudge(nudge) => {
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
                }
                Vec::new()
            }
        }
    }

    /// A link event routed here wholesale (convenience for the app loop:
    /// non-`Frame` events are ignored — the `Connection` owns them).
    pub fn on_link_event(
        &mut self,
        event: &LinkEvent,
        now_ms: i64,
        sink: &mut dyn PlayerSink,
    ) -> Vec<starsync_core::ClientMsg> {
        match event {
            LinkEvent::Frame(msg) => self.on_server_msg(msg, now_ms, sink),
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
        use starsync_core::ClientMsg;

        // Track our own standing as the server holds it (_trackSelf).
        if let Some(me) = state
            .members
            .iter()
            .find(|m| m.id == self.own_member_id && !self.own_member_id.is_empty())
        {
            self.own_presence = me.presence_parsed();
        }

        // Up next (queue_controller.dart `_onState` :397-415): prune,
        // put up what the server asks of us, decide the continuation.
        // (The countdown and warm-preload are display/app concerns.)
        self.queue_prune(state, now_ms);
        let queue_out = self.queue_on_state(state, now_ms);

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
        match &state.media {
            Some(media) => {
                // Claim a pending origin when the state names this
                // member as the relay's source (media_pipeline.dart
                // plan(), :400-405); the claimed (media id, origin)
                // pair then feeds this and later states of that media.
                if let Some(relay) = media.relay.as_ref() {
                    if !relay.source.is_empty() && relay.source == self.own_member_id {
                        if let Some(pending) = self.pending_origin.take() {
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
                let jf_servers = self.jf_servers.clone();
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
                match &plan {
                    ViewerSource::OwnFile { .. } | ViewerSource::OwnLink { .. } => {
                        if self.serving_media_id != Some(state.media_id) {
                            if let Some(origin) = claimed_origin.clone() {
                                self.source_actions.push(SourceAction::Start {
                                    origin,
                                    name: media.name.clone(),
                                    duration: media.duration,
                                });
                                self.serving_media_id = Some(state.media_id);
                            }
                        }
                    }
                    _ => {
                        if self.serving_media_id.take().is_some() {
                            self.source_actions.push(SourceAction::Stop);
                        }
                    }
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
                        sink.open(&url);
                        self.opened_media_id = Some(state.media_id);
                        self.diff.reset();
                        self.seek_gate.reset();
                        self.pending_media_note = None;
                        self.pending_media_id = None;
                        // Land at the group's moment at once; the diff's
                        // first-broadcast branch below sets transport.
                        sink.seek(server_pos);
                    }
                }
                // The opened relay's source went gone mid-play: keep
                // playing the buffered bytes, say so in the status;
                // the note clears when the source is back.
                if self.opened_media_id == Some(state.media_id) {
                    if media.relay.as_ref().is_some_and(|r| r.source_gone) {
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

        self.seek_gate.observe(state, &self.own_member_id.clone());

        // The diff, with Dart _applyState's allowance/gate stripping
        // (:850-876). Relay recovery and the out-member hold are the
        // documented remainders.
        let allowed = local_play_allowed(state, &self.own_member_id);
        let mut actions = self.diff.diff(state, sink.position(), server_now);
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
        if self.seek_gate.holds_player(now_ms) || own_echo {
            actions.retain(|a| !matches!(a, PlayerAction::Seek(_)));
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

        self.last_state = Some(state.clone());
        let _ = ClientMsg::Play; // keep the import honest for readers
        queue_out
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
        // A finished page resolution opens now, before anything
        // reads the player (report position, retry target below).
        sink.poll_pending();
        // A Jellyfin resolve that settled blocked since the state
        // that started it: say so, and free the media id so a later
        // account change retries (Dart `_onAccountsChanged`).
        if let Some((server_id, media_id)) = self.jf_current.clone() {
            let for_current = self
                .last_state
                .as_ref()
                .is_some_and(|s| s.media_id == media_id);
            if for_current {
                if let Some(message) = sink.jellyfin_blocked_message() {
                    if self.opened_media_id == Some(media_id) {
                        self.opened_media_id = None;
                    }
                    let sig = (media_id, server_id, self.jf_servers.clone());
                    if self.jf_blocked_sig.as_ref() != Some(&sig) {
                        self.jf_blocked_sig = Some(sig);
                        self.set_pending_note(media_id, &message);
                    }
                }
            }
        }
        if self.own_token.is_empty() {
            return out;
        }

        // The Jellyfin watch/progress heartbeat (~1 s, Dart
        // `_tickJellyfin`): only for the media this member holds.
        if self.last_jf_tick_at.is_none_or(|t| now_ms - t >= 1_000) {
            if let Some(state) = self.last_state.clone() {
                let is_current = self
                    .jf_current
                    .as_ref()
                    .is_some_and(|(_, mid)| *mid == state.media_id);
                if is_current {
                    self.last_jf_tick_at = Some(now_ms);
                    let playing_here = state.transport == "playing"
                        && local_play_allowed(&state, &self.own_member_id);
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

        if let Some(state) = self.last_state.clone() {
            let server_now = self.clock.server_now(now_ms);
            let holds = self.opened_media_id == Some(state.media_id);
            let target = server_position_at(&state, server_now);
            // A page resolution just opened (after the coordinator's
            // own open+seek): land at the group's moment at once;
            // the next state diff keeps transport from there.
            let just_opened = sink.take_just_opened();
            if holds && just_opened {
                sink.seek(target);
                if state.transport == "playing" && local_play_allowed(&state, &self.own_member_id) {
                    sink.play();
                }
            }
            let own = sink.position();
            let gate_holds = self.seek_gate.holds_player(now_ms);
            if let Some(retry_to) = self.seek_retry.check(
                now_ms,
                state.event_id,
                gate_holds,
                false,
                own,
                target,
            ) {
                if holds {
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
                let duration = sink.duration();
                out.push(ClientMsg::Report(ReportMessage {
                    position: if holds { sink.position() } else { 0.0 },
                    buffered: if holds {
                        sink.buffered_secs().max(0.0)
                    } else {
                        0.0
                    },
                    event_id: state.event_id,
                    duration: (holds && duration > 0.0).then_some(duration),
                    media_id: Some(if holds { state.media_id } else { 0 }),
                    jf: self.jf_access_for(&state, sink.jellyfin_access()),
                    error,
                    edge: None,
                    from: None,
                    extra: Default::default(),
                }));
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
        self.seek_gate.request(position, now_ms);
        self.seek_retry.clear();
        sink.seek(position);
        Vec::new()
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

    /// Whether links go up direct here: alone (core's link decision,
    /// `link_swap_decision`): the through-me probe path is the app's
    /// (it owns the resolver); this is the decision it reads.
    pub fn link_goes_direct(&self, is_live: bool) -> bool {
        link_swap_decision(self.is_alone(), is_live) == starsync_core::SwapDecision::Direct
    }

    fn supersede_serving(&mut self) {
        self.pending_origin = None;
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
        self.swap_file_q(path, name, size, None)
    }

    fn swap_file_q(
        &mut self,
        path: &str,
        name: &str,
        size: i64,
        queue_id: Option<&str>,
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
        let kinds: Vec<String> = tracks.iter().map(|t| t.kind.clone()).collect();
        let specs = MediaOrigin::swap_track_specs_for_kinds(&kinds);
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
    /// yt-dlp when the state comes back). The through-me path (when
    /// not alone) is `swap_link_relayed`; the app routes by
    /// [`Self::link_goes_direct`].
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
        self.swap_jellyfin_q(ref_, link, None)
    }

    fn swap_jellyfin_q(
        &mut self,
        ref_: &starsync_core::JellyfinRef,
        link: Option<&str>,
        queue_id: Option<&str>,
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
                Ok(self.swap_jellyfin_q(&ref_, None, Some(&item.id)))
            }
            QueueHow::Direct => {
                let Some(url) = item.media.url.clone().filter(|u| !u.is_empty()) else {
                    return self.queue_perform_failed(item, "no link");
                };
                Ok(self.swap_url_q(&url, Some(&item.id)))
            }
            QueueHow::Server => {
                self.supersede_serving();
                Ok(vec![ClientMsg::Swap(starsync_core::SwapIntent {
                    media: starsync_core::Media {
                        name: item.title.clone(),
                        relay: Some(starsync_core::MediaRelay {
                            fetch: true,
                            ..starsync_core::MediaRelay::default()
                        }),
                        ..starsync_core::Media::default()
                    },
                    queue_id: Some(item.id.clone()),
                    restore: None,
                    extra: Default::default(),
                })])
            }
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
                        self.swap_file_q(path, &name, item.media.size, Some(&item.id))
                    }
                    MediaOrigin::Link { url, tracks } => {
                        self.swap_link_relayed_q(url, &name, item.media.size, tracks, Some(&item.id))
                    }
                    MediaOrigin::Jellyfin { ref_, link } => {
                        self.swap_jellyfin_q(ref_, link.as_deref(), Some(&item.id))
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

/// Recording player for tests (also used by the app's runtime test).
#[cfg(test)]
#[derive(Default)]
pub struct FakePlayer {
        pub position_v: f64,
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
        /// Scripted `jellyfin_blocked_message` answer.
        pub jf_blocked: Option<String>,
        /// `(now_ms, playing_here, present)` heartbeats received.
        pub jf_ticks: Vec<(i64, bool, bool)>,
        /// Positions handed to `jellyfin_finished`.
        pub jf_finished: Vec<f64>,
        /// Count of `jellyfin_resumed` calls.
        pub jf_resumed: usize,
    }

#[cfg(test)]
impl PlayerSink for FakePlayer {
        fn position(&self) -> f64 {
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

        let early = c.tick(t0() + 999, &mut sink);
        assert!(early.is_empty(), "nothing before 1 s: {early:?}");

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

    fn report_of(out: &[ClientMsg]) -> Option<ReportMessage> {
        out.iter().find_map(|m| match m {
            ClientMsg::Report(r) => Some(r.clone()),
            _ => None,
        })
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
    fn alone_tracks_others_present_for_the_link_decision() {
        let mut c = welcomed();
        assert!(c.is_alone(), "no state yet is alone");
        assert!(c.link_goes_direct(false));
        let mut sink = FakePlayer::default();
        let mut st = state(1, "held", 0.0, 1);
        st.media = Some(url_media());
        c.on_server_msg(&ServerMsg::State(st), t0(), &mut sink);
        assert!(!c.is_alone(), "m2 present in the fixture state");
        assert!(!c.link_goes_direct(false), "others: through me");
        assert!(c.link_goes_direct(true), "live always direct");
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

        // Server-fetched: no url, relay fetch.
        let mut c = welcomed();
        let out = c.on_server_msg(
            &ServerMsg::State(queue_state(vec![qitem("q2", QueueHow::Server, "m1")], Some("q2"))),
            t0(),
            &mut sink,
        );
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["queueId"], "q2");
        assert_eq!(json["media"]["relay"]["fetch"], true);
        assert!(json["media"].get("url").is_none(), "{json}");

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
        item.media.name = "Ep 07.mkv".to_owned();
        item.media.size = 123;
        let out = c.on_server_msg(
            &ServerMsg::State(queue_state(vec![item], Some("q4"))),
            t0(),
            &mut sink,
        );
        let json = serde_json::to_value(&out[0]).unwrap();
        assert_eq!(json["queueId"], "q4");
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
}
