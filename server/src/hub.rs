// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/hub.rs
//! The server hub: session/token state, sockets, the sync engine wrapper and
//! relay lifecycle (port of `packages/server/lib/src/server_hub.dart` and
//! `session.dart`).
//!
//! The hub is deliberately runtime-agnostic: sockets are abstracted through
//! [`HubSocket`] (a cheap cloneable sink, backed by channels in
//! [`ChannelSocket`] for the axum/tokio server) and the relay byte machinery
//! is abstracted through [`ActiveRelay`] / [`RelayFactory`], which the real
//! relay routes implement. That keeps the hub logic synchronous and easy to
//! test while the async WebSocket/HTTP layers call into it.
//!
//! Relay callbacks (a fetched link becoming live/failing, the engine's
//! member-gone/member-left callbacks) never borrow the hub recursively; they
//! push [`HubEvent`]s onto an internal queue drained by [`ServerHub::heartbeat`],
//! [`ServerHub::changed`] or [`ServerHub::poll_events`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use rand::RngCore;
use rand::rngs::OsRng;
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use url::Url;

use starsync_core::config::JellyfinCredential;
use starsync_core::link_probe::{
    NOT_A_VIDEO_PAGE_TEXT, NOT_FOUND_TEXT, UNREACHABLE_TEXT, play_error_text,
};
use starsync_core::logging::{create_logger, log_url};
use starsync_core::presence::{Presence, Purpose};
use starsync_core::protocol::{
    ChatMessage, CloseCodes, ErrCode, ErrorFrame, FeedMessage, HelloMedia, JellyfinRef, MediaRelay,
    RelayTrackSpec, WelcomeMessage, clean_chat_text, valid_jellyfin_id,
};
use starsync_core::queue::{QueueHow, QueueItem};
pub use starsync_core::range::MediaGate;
use starsync_core::sync_engine::{BroadcastOptions, EngineMember, SyncEngine, WarmRelay};
use starsync_core::yt_dlp::YtDlp;

use crate::relay_stats::ReadRates;

/// The id of the single session (`SyncServer`), as in Dart.
pub const SESSION_ID: &str = "default";

/// The header text of a failed server fetch (`fetchFailText`).
const FETCH_FAIL_HEAD: &str = "The server can't fetch this link";

/// A JSON value as text (serialization of a `Value` cannot fail).
pub(crate) fn json_string(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

fn hub_log() -> starsync_core::logging::Logger {
    create_logger("server_hub")
}

// ---------------------------------------------------------------------------
// Sockets
// ---------------------------------------------------------------------------

/// One server-side WebSocket, as the hub sees it. `try_send_text` is
/// fire-and-forget (like Dart's `trySendText`); `send_text` reports whether
/// the frame was accepted (welcome delivery); `close` asks for a close frame
/// with `code`/`reason` and falls back to a plain close if needed.
pub trait HubSocket: Send + Sync {
    fn try_send_text(&self, text: &str);
    fn send_text(&self, text: &str) -> bool;
    fn close(&self, code: u16, reason: &str);
    fn try_close(&self);
    fn is_closed(&self) -> bool;
}

/// A shared handle to a [`HubSocket`].
pub type SocketHandle = Arc<dyn HubSocket>;

/// Commands a WebSocket task consumes from a [`ChannelSocket`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketCommand {
    Text(String),
    Close { code: u16, reason: String },
    TryClose,
}

/// A channel-backed [`HubSocket`] for axum/tokio tasks: the other end
/// receives [`SocketCommand`]s and writes/closes the real WebSocket. Call
/// [`ChannelSocket::mark_closed`] when the peer/task finishes so the
/// heartbeat's closed-socket sweep notices it.
#[derive(Clone)]
pub struct ChannelSocket {
    tx: UnboundedSender<SocketCommand>,
    closed: Arc<AtomicBool>,
}

impl ChannelSocket {
    /// Creates a socket handle and the command receiver its task reads.
    #[must_use]
    pub fn new() -> (ChannelSocket, UnboundedReceiver<SocketCommand>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (
            ChannelSocket {
                tx,
                closed: Arc::new(AtomicBool::new(false)),
            },
            rx,
        )
    }

    /// Wraps an existing sender. Use [`ChannelSocket::mark_closed`] on a
    /// clone when the task ends.
    #[must_use]
    pub fn from_sender(tx: UnboundedSender<SocketCommand>) -> ChannelSocket {
        ChannelSocket {
            tx,
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Marks the socket closed (the task saw the peer close or finished).
    pub fn mark_closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn send_command(&self, command: SocketCommand) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        if self.tx.send(command).is_err() {
            self.closed.store(true, Ordering::SeqCst);
            return false;
        }
        true
    }
}

impl HubSocket for ChannelSocket {
    fn try_send_text(&self, text: &str) {
        let _ = self.send_command(SocketCommand::Text(text.to_string()));
    }

    fn send_text(&self, text: &str) -> bool {
        self.send_command(SocketCommand::Text(text.to_string()))
    }

    fn close(&self, code: u16, reason: &str) {
        if !self.send_command(SocketCommand::Close {
            code,
            reason: reason.to_string(),
        }) {
            return;
        }
        // No further sends after asking for a close.
        self.closed.store(true, Ordering::SeqCst);
    }

    fn try_close(&self) {
        if self.send_command(SocketCommand::TryClose) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.tx.is_closed()
    }
}

// ---------------------------------------------------------------------------
// Sessions and tokens
// ---------------------------------------------------------------------------

/// The session model lives in [`crate::session`] (the port of
/// `packages/server/lib/src/session.dart`); re-exported here because the hub
/// owns the session map and mutates tokens.
pub use crate::session::{DEFAULT_SESSION_ID, Session, SessionMap, SessionMedia, ViewerToken};

// ---------------------------------------------------------------------------
// Relay abstraction
// ---------------------------------------------------------------------------

/// A callback invoked when a relay's liveness or tracks change.
pub type LiveChangedFn = Arc<dyn Fn() + Send + Sync>;
/// A callback invoked with the reason when a server fetch fails.
pub type FailFn = Arc<dyn Fn(String) + Send + Sync>;

/// The hub-facing view of one relayed media (`ActiveRelay` in Dart
/// `relay_routes.dart`). The concrete buffer/feed/channel implementation
/// lives in the relay routes and is supplied through [`RelayFactory`].
pub trait ActiveRelay: Send + Sync {
    /// The media it relays; -1 while it is warm.
    fn media_id(&self) -> i64;
    fn name(&self) -> String;
    /// Token of the member serving the bytes; `None` with `fetch` or for a
    /// warm Jellyfin item before a member with an account dials in.
    fn source_token(&self) -> Option<String>;
    /// That member's id (kept after it leaves); empty with `fetch`.
    fn source_id(&self) -> String;
    fn fetch(&self) -> bool;
    /// The Up next item it was started for, kept once promoted.
    fn queue_id(&self) -> Option<String>;
    fn is_warm(&self) -> bool;
    fn live(&self) -> bool;
    /// The tracks are known (a fetched link has been read, a source sent its
    /// first info).
    fn known(&self) -> bool;
    fn failed(&self) -> bool;
    /// `media.relay.tracks`: empty for one file.
    fn tracks(&self) -> Vec<RelayTrackSpec>;
    fn cached_bytes(&self) -> u64;
    /// Total `bytesFromFeed` across the tracks (`_sent`).
    fn bytes_from_feed(&self) -> u64;
    fn rate(&self) -> i64;
    fn sample_rate(&self);
    /// Bytes per second the media averages for `duration` seconds.
    fn need(&self, duration: f64) -> i64;
    fn promote(&self, media_id: i64);
    fn ensure_tracks(&self, tracks: &[RelayTrackSpec]);
    fn set_on_fail(&self, on_fail: Option<FailFn>);
    fn set_source_token(&self, token: &str);
    fn set_source_id(&self, id: &str);
    fn dispose(&self);
}

/// Request for a server-fetched link relay (`ActiveRelay.fetchLink`).
pub struct RelayFetchRequest {
    pub media_id: i64,
    pub name: String,
    pub url: Url,
    pub yt_dlp: Option<YtDlp>,
    pub queue_id: Option<String>,
    pub on_live_changed: LiveChangedFn,
    pub on_fail: Option<FailFn>,
}

/// Request for a member-fed relay (`ActiveRelay.fromMember` and
/// `ActiveRelay.warmFromMember`). A warm member relay has `media_id` -1,
/// `warm` true and `queue_id` set.
pub struct RelayMemberRequest {
    pub media_id: i64,
    pub name: String,
    pub source_token: Option<String>,
    pub source_id: String,
    pub tracks: Vec<RelayTrackSpec>,
    pub queue_id: Option<String>,
    pub warm: bool,
    pub on_live_changed: LiveChangedFn,
}

/// Builds the concrete relay implementation (`ActiveRelay` constructors in
/// Dart). The dedicated/axum server supplies one backed by
/// `relay_routes`/`relay_buffer`; tests can supply a fake. Without one the
/// hub falls back to a state-only relay.
pub trait RelayFactory: Send + Sync {
    fn fetch_link(&self, request: RelayFetchRequest) -> Arc<dyn ActiveRelay>;
    fn member_relay(&self, request: RelayMemberRequest) -> Arc<dyn ActiveRelay>;
}

/// A state-only relay used when no concrete [`RelayFactory`] is supplied:
/// it holds the hub-facing fields (source, tracks, live/known/failed,
/// on-fail callback) so hub logic and unit tests work without byte buffers.
/// It does not fetch or serve bytes; the production server must pass a
/// factory backed by the relay routes.
struct StateOnlyRelay {
    state: Mutex<StateOnlyRelayState>,
}

struct StateOnlyRelayState {
    media_id: i64,
    name: String,
    source_token: Option<String>,
    source_id: String,
    fetch: bool,
    queue_id: Option<String>,
    warm: bool,
    live: bool,
    known: bool,
    failed: bool,
    tracks: Vec<RelayTrackSpec>,
    rate: i64,
    disposed: bool,
    on_fail: Option<FailFn>,
}

impl StateOnlyRelay {
    #[allow(clippy::too_many_arguments)]
    fn new(
        media_id: i64,
        name: String,
        source_token: Option<String>,
        source_id: String,
        fetch: bool,
        queue_id: Option<String>,
        warm: bool,
        known: bool,
        tracks: Vec<RelayTrackSpec>,
        on_fail: Option<FailFn>,
    ) -> StateOnlyRelay {
        let tracks = if MediaRelay::valid_tracks(&tracks) {
            tracks
        } else {
            Vec::new()
        };
        StateOnlyRelay {
            state: Mutex::new(StateOnlyRelayState {
                media_id,
                name,
                source_token,
                source_id,
                fetch,
                queue_id,
                warm,
                live: false,
                known,
                failed: false,
                tracks,
                rate: 0,
                disposed: false,
                on_fail,
            }),
        }
    }
}

impl ActiveRelay for StateOnlyRelay {
    fn media_id(&self) -> i64 {
        self.state.lock().media_id
    }

    fn name(&self) -> String {
        self.state.lock().name.clone()
    }

    fn source_token(&self) -> Option<String> {
        self.state.lock().source_token.clone()
    }

    fn source_id(&self) -> String {
        self.state.lock().source_id.clone()
    }

    fn fetch(&self) -> bool {
        self.state.lock().fetch
    }

    fn queue_id(&self) -> Option<String> {
        self.state.lock().queue_id.clone()
    }

    fn is_warm(&self) -> bool {
        self.state.lock().warm
    }

    fn live(&self) -> bool {
        let st = self.state.lock();
        !st.disposed && st.live
    }

    fn known(&self) -> bool {
        let st = self.state.lock();
        !st.disposed && st.known
    }

    fn failed(&self) -> bool {
        self.state.lock().failed
    }

    fn tracks(&self) -> Vec<RelayTrackSpec> {
        self.state.lock().tracks.clone()
    }

    fn cached_bytes(&self) -> u64 {
        0
    }

    fn bytes_from_feed(&self) -> u64 {
        0
    }

    fn rate(&self) -> i64 {
        self.state.lock().rate
    }

    fn sample_rate(&self) {}

    fn need(&self, _duration: f64) -> i64 {
        0
    }

    fn promote(&self, media_id: i64) {
        let mut st = self.state.lock();
        st.media_id = media_id;
        st.warm = false;
    }

    fn ensure_tracks(&self, tracks: &[RelayTrackSpec]) {
        let mut st = self.state.lock();
        if st.fetch || st.known || st.disposed {
            return;
        }
        st.tracks = if MediaRelay::valid_tracks(tracks) {
            tracks.to_vec()
        } else {
            Vec::new()
        };
        st.known = true;
    }

    fn set_on_fail(&self, on_fail: Option<FailFn>) {
        self.state.lock().on_fail = on_fail;
    }

    fn set_source_token(&self, token: &str) {
        self.state.lock().source_token = Some(token.to_string());
    }

    fn set_source_id(&self, id: &str) {
        self.state.lock().source_id = id.to_string();
    }

    fn dispose(&self) {
        let mut st = self.state.lock();
        st.disposed = true;
        st.on_fail = None;
    }
}

struct StateOnlyRelayFactory;

impl RelayFactory for StateOnlyRelayFactory {
    fn fetch_link(&self, request: RelayFetchRequest) -> Arc<dyn ActiveRelay> {
        Arc::new(StateOnlyRelay::new(
            request.media_id,
            request.name,
            None,
            String::new(),
            true,
            request.queue_id.clone(),
            request.queue_id.is_some(),
            false,
            Vec::new(),
            request.on_fail,
        ))
    }

    fn member_relay(&self, request: RelayMemberRequest) -> Arc<dyn ActiveRelay> {
        let known = !request.warm;
        Arc::new(StateOnlyRelay::new(
            request.media_id,
            request.name,
            request.source_token.clone(),
            request.source_id.clone(),
            false,
            request.queue_id.clone(),
            request.warm,
            known,
            request.tracks.clone(),
            None,
        ))
    }
}

/// A live-changed callback plus the relay it belongs to. Construction of a
/// relay happens before the hub holds its `Arc`; [`RelayLiveNotifier::attach`]
/// links it, and a callback that fires early is replayed once attached.
#[derive(Clone)]
pub(crate) struct RelayLiveNotifier {
    slot: Arc<Mutex<LiveSlot>>,
    events: Arc<HubEvents>,
}

struct LiveSlot {
    relay: Option<Weak<dyn ActiveRelay>>,
    pending: bool,
}

impl RelayLiveNotifier {
    pub(crate) fn new(events: Arc<HubEvents>) -> RelayLiveNotifier {
        RelayLiveNotifier {
            slot: Arc::new(Mutex::new(LiveSlot {
                relay: None,
                pending: false,
            })),
            events,
        }
    }

    pub(crate) fn callback(&self) -> LiveChangedFn {
        let notifier = self.clone();
        Arc::new(move || notifier.fire())
    }

    pub(crate) fn attach(&self, relay: &Arc<dyn ActiveRelay>) {
        let fire_now = {
            let mut slot = self.slot.lock();
            slot.relay = Some(Arc::downgrade(relay));
            std::mem::take(&mut slot.pending)
        };
        if fire_now {
            self.fire();
        }
    }

    fn fire(&self) {
        let relay = {
            let mut slot = self.slot.lock();
            match slot.relay.as_ref().and_then(|weak| weak.upgrade()) {
                Some(relay) => Some(relay),
                None => {
                    slot.pending = true;
                    None
                }
            }
        };
        if let Some(relay) = relay {
            self.events.push(HubEvent::RelayLiveChanged(relay));
        }
    }
}

/// Side effects queued by engine/relay callbacks and processed by the hub.
#[allow(clippy::large_enum_variant)]
pub(crate) enum HubEvent {
    EngineGone(Box<EngineMember>),
    EngineLeft(Box<EngineMember>),
    RelayLiveChanged(Arc<dyn ActiveRelay>),
    FetchFailed {
        name: String,
        reason: String,
        ws: SocketHandle,
    },
}

/// The hub's callback inbox (interior mutable so callbacks need no hub
/// reference and cannot deadlock the engine).
#[derive(Default)]
pub(crate) struct HubEvents {
    queue: Mutex<std::collections::VecDeque<HubEvent>>,
}

impl HubEvents {
    pub(crate) fn push(&self, event: HubEvent) {
        self.queue.lock().push_back(event);
    }

    fn pop(&self) -> Option<HubEvent> {
        self.queue.lock().pop_front()
    }

    fn is_empty(&self) -> bool {
        self.queue.lock().is_empty()
    }
}

/// Presence snapshot read by the engine's `item_source_gone` callback: the
/// engine calls it from inside its own mutation, so it cannot borrow the hub.
#[derive(Default)]
struct ItemSourceGoneState {
    warm_queue_id: Option<String>,
    warm_fetch: bool,
    warm_source_token: Option<String>,
    members: HashMap<String, Presence>,
}

// ---------------------------------------------------------------------------
// Route URL builders and welcome parameters
// ---------------------------------------------------------------------------

/// Builds a member's hosted-file URL (`/m/<sid>/<token>/<name>`).
pub type MediaUrlBuilder = Arc<dyn Fn(&str, &str, &SessionMedia, &str) -> String + Send + Sync>;
/// Builds a member's Jellyfin relay URL (`/j/<sid>/<token>/<itemId>`).
pub type RelayUrlBuilder = Arc<dyn Fn(&str, &str, &str, &str) -> String + Send + Sync>;
/// Builds a member's relay URL (`/r/<sid>/<token>/<key>/<name>` or an EDL of
/// its tracks).
#[allow(clippy::type_complexity)]
pub type RelayMediaUrlBuilder =
    Arc<dyn Fn(&str, &str, &str, &str, &[RelayTrackSpec], &str) -> String + Send + Sync>;

/// URL builders supplied by the sync route to [`ServerHub::build_welcome`].
#[derive(Clone, Default)]
pub struct SyncUrlBuilders {
    pub media_url: Option<MediaUrlBuilder>,
    pub relay_url: Option<RelayUrlBuilder>,
    pub relay_media_url: Option<RelayMediaUrlBuilder>,
}

impl SyncUrlBuilders {
    #[must_use]
    pub fn new() -> SyncUrlBuilders {
        SyncUrlBuilders::default()
    }

    #[must_use]
    pub fn with_media_url<F>(mut self, builder: F) -> SyncUrlBuilders
    where
        F: Fn(&str, &str, &SessionMedia, &str) -> String + Send + Sync + 'static,
    {
        self.media_url = Some(Arc::new(builder));
        self
    }

    #[must_use]
    pub fn with_relay_url<F>(mut self, builder: F) -> SyncUrlBuilders
    where
        F: Fn(&str, &str, &str, &str) -> String + Send + Sync + 'static,
    {
        self.relay_url = Some(Arc::new(builder));
        self
    }

    #[must_use]
    pub fn with_relay_media_url<F>(mut self, builder: F) -> SyncUrlBuilders
    where
        F: Fn(&str, &str, &str, &str, &[RelayTrackSpec], &str) -> String + Send + Sync + 'static,
    {
        self.relay_media_url = Some(Arc::new(builder));
        self
    }
}

/// Per-connection options of the `/sync` route: the host the client dialled
/// (for welcome URLs) and the URL builders.
#[derive(Clone)]
pub struct SyncRouteOptions {
    pub dialled_host: String,
    pub urls: SyncUrlBuilders,
}

impl SyncRouteOptions {
    #[must_use]
    pub fn new(dialled_host: impl Into<String>) -> SyncRouteOptions {
        SyncRouteOptions {
            dialled_host: dialled_host.into(),
            urls: SyncUrlBuilders::new(),
        }
    }

    #[must_use]
    pub fn with_urls(mut self, urls: SyncUrlBuilders) -> SyncRouteOptions {
        self.urls = urls;
        self
    }
}

/// The connection-specific inputs of [`ServerHub::build_welcome`].
#[derive(Debug, Clone, Copy)]
pub struct WelcomeParams<'a> {
    pub token: &'a str,
    pub member_id: &'a str,
    pub proto: i64,
    pub resumed: bool,
    pub feed_after: Option<i64>,
}

// ---------------------------------------------------------------------------
// Server hub
// ---------------------------------------------------------------------------

/// Construction options for [`ServerHub`]. Mirrors the Dart constructor's
/// named arguments plus the relay factory hook for the Rust server.
#[derive(Default)]
pub struct ServerHubOptions {
    pub anime_flow: String,
    pub engine: Option<SyncEngine>,
    pub host_key: String,
    pub jellyfin: Option<JellyfinCredential>,
    pub yt_dlp: Option<YtDlp>,
    pub relay_factory: Option<Arc<dyn RelayFactory>>,
}

impl ServerHubOptions {
    #[must_use]
    pub fn new() -> ServerHubOptions {
        ServerHubOptions::default()
    }

    #[must_use]
    pub fn with_engine(mut self, engine: SyncEngine) -> ServerHubOptions {
        self.engine = Some(engine);
        self
    }

    #[must_use]
    pub fn with_host_key(mut self, host_key: impl Into<String>) -> ServerHubOptions {
        self.host_key = host_key.into();
        self
    }

    #[must_use]
    pub fn with_jellyfin(mut self, jellyfin: JellyfinCredential) -> ServerHubOptions {
        self.jellyfin = Some(jellyfin);
        self
    }

    #[must_use]
    pub fn with_yt_dlp(mut self, yt_dlp: YtDlp) -> ServerHubOptions {
        self.yt_dlp = Some(yt_dlp);
        self
    }

    #[must_use]
    pub fn with_relay_factory(mut self, factory: Arc<dyn RelayFactory>) -> ServerHubOptions {
        self.relay_factory = Some(factory);
        self
    }
}

/// The server's shared state (`ServerHub` in Dart `server_hub.dart`):
/// sessions, tokens, sockets, the sync engine, Jellyfin logins, yt-dlp and the
/// current/warm relays.
pub struct ServerHub {
    pub anime_flow: String,
    pub sessions: SessionMap,
    pub expected_secret: String,
    /// See `AppConfig.hostKey`; empty means nobody is the host.
    pub host_key: String,
    pub engine: SyncEngine,
    /// The `/sync` socket of each member that has one, by token; a `gone`
    /// member has none.
    pub sockets: HashMap<String, SocketHandle>,
    pub(crate) captions: Option<starsync_core::captions::Captions>,
    /// The server's Jellyfin logins for the `/j/...` relay, at most one per
    /// Jellyfin server (`server_id`); empty = no relay.
    pub jellyfin_logins: Vec<JellyfinCredential>,
    /// Reads web pages for "the server fetches it"; `None` = files only.
    pub yt_dlp: Option<YtDlp>,
    /// Random per server boot (`welcome.instance`).
    pub instance: String,
    /// The relay of the current media (`/r/...`), if it is relayed.
    pub relay: Option<Arc<dyn ActiveRelay>>,
    /// The warm relay: Up next's first item relayed before it goes up.
    pub warm: Option<Arc<dyn ActiveRelay>>,
    pub(crate) relay_factory: Arc<dyn RelayFactory>,
    read_rates: ReadRates,
    stat_ticks: u64,
    events: Arc<HubEvents>,
    source_state: Arc<Mutex<ItemSourceGoneState>>,
    draining: bool,
}

impl ServerHub {
    /// Creates a hub with default options (system-clock engine, no host key,
    /// no Jellyfin login/yt-dlp, state-only relay factory).
    #[must_use]
    pub fn new(sessions: SessionMap, expected_secret: impl Into<String>) -> ServerHub {
        ServerHub::with_options(sessions, expected_secret, ServerHubOptions::default())
    }

    /// Creates a hub from explicit options; `sessions` gets the `default`
    /// session created with `expected_secret` when it does not exist yet.
    #[must_use]
    pub fn with_options(
        sessions: SessionMap,
        expected_secret: impl Into<String>,
        options: ServerHubOptions,
    ) -> ServerHub {
        let expected_secret = expected_secret.into();
        let mut sessions = sessions;
        let _ = sessions.get_or_create(SESSION_ID, &expected_secret);
        let mut engine = options.engine.unwrap_or_default();
        let events = Arc::new(HubEvents::default());
        let source_state = Arc::new(Mutex::new(ItemSourceGoneState::default()));
        {
            let mut st = source_state.lock();
            for member in engine.members.values() {
                st.members.insert(member.token.clone(), member.presence);
            }
        }
        {
            let events_gone = Arc::clone(&events);
            let state_gone = Arc::clone(&source_state);
            engine.on_gone = Some(Box::new(move |member: &EngineMember| {
                state_gone
                    .lock()
                    .members
                    .insert(member.token.clone(), Presence::Gone);
                events_gone.push(HubEvent::EngineGone(Box::new(member.clone())));
            }));
            let events_left = Arc::clone(&events);
            let state_left = Arc::clone(&source_state);
            engine.on_left = Some(Box::new(move |member: &EngineMember| {
                state_left.lock().members.remove(&member.token);
                events_left.push(HubEvent::EngineLeft(Box::new(member.clone())));
            }));
            let state_source_gone = Arc::clone(&source_state);
            engine.item_source_gone = Some(Box::new(move |queue_id: &str| {
                let st = state_source_gone.lock();
                if st.warm_queue_id.as_deref() != Some(queue_id) || st.warm_fetch {
                    return false;
                }
                let Some(token) = st.warm_source_token.as_deref() else {
                    return false;
                };
                match st.members.get(token) {
                    None => true,
                    Some(Presence::Gone) => true,
                    Some(_) => false,
                }
            }));
        }
        let relay_factory: Arc<dyn RelayFactory> = options
            .relay_factory
            .unwrap_or_else(|| Arc::new(StateOnlyRelayFactory));
        ServerHub {
            sessions,
            expected_secret,
            anime_flow: options.anime_flow,
            host_key: options.host_key,
            engine,
            sockets: HashMap::new(),
            captions: None,
            jellyfin_logins: options.jellyfin.into_iter().collect(),
            yt_dlp: options.yt_dlp,
            instance: random_id(),
            relay: None,
            warm: None,
            relay_factory,
            read_rates: ReadRates::new(),
            stat_ticks: 0,
            events,
            source_state,
            draining: false,
        }
    }

    /// The session (the default one, created by the constructor).
    #[must_use]
    pub fn session(&self) -> &Session {
        self.session_ref()
            .expect("default session is created by ServerHub::with_options")
    }

    /// The default session, created with `expected_secret` if missing.
    pub fn session_mut(&mut self) -> &mut Session {
        self.sessions
            .get_or_create(SESSION_ID, &self.expected_secret)
    }

    fn session_ref(&self) -> Option<&Session> {
        self.sessions.get(SESSION_ID)
    }

    /// `MediaGate` for a `/m` etc route: unknown session is `Gone`, bad or
    /// unknown token is `Unauthorized`, else `Ok`.
    #[must_use]
    pub fn session_gate(&self, sid: &str, token: Option<&str>) -> MediaGate {
        let Some(session) = self.sessions.get(sid) else {
            return MediaGate::Gone;
        };
        match token {
            Some(token) if session.tokens.contains_key(token) => MediaGate::Ok,
            _ => MediaGate::Unauthorized,
        }
    }

    /// The first login (the dedicated server's only one); `None` = none.
    #[must_use]
    pub fn jellyfin(&self) -> Option<&JellyfinCredential> {
        self.jellyfin_logins.first()
    }

    /// The login on Jellyfin server `server_id`; `None` when there is none.
    #[must_use]
    pub fn login_for(&self, server_id: &str) -> Option<&JellyfinCredential> {
        self.jellyfin_logins
            .iter()
            .find(|login| !login.server_id.is_empty() && login.server_id == server_id)
    }

    /// Whether `key` is this server's host key (and one is configured).
    #[must_use]
    pub fn is_host_key(&self, key: &str) -> bool {
        !self.host_key.is_empty() && key == self.host_key
    }

    /// A member for the log: `name (id)`, never its token or client id.
    #[must_use]
    pub fn who(&self, token: &str) -> String {
        if let Some(member) = self.engine.members.get(token) {
            return format!("{} ({})", member.name, member.id);
        }
        if let Some(viewer) = self
            .sessions
            .get(SESSION_ID)
            .and_then(|session| session.tokens.get(token))
        {
            return format!("{} (no member)", viewer.name);
        }
        "unknown member".to_string()
    }

    /// Whether `ws` still holds `token`'s member (not taken over).
    #[must_use]
    pub fn is_current_socket(&self, token: &str, ws: &SocketHandle) -> bool {
        self.sockets
            .get(token)
            .is_some_and(|current| Arc::ptr_eq(current, ws))
    }

    /// (Re)builds the presence snapshot used by the engine's source-gone
    /// callback; call after member presence/membership changes.
    pub(crate) fn refresh_member_state(&self) {
        let mut st = self.source_state.lock();
        st.members.clear();
        for member in self.engine.members.values() {
            st.members.insert(member.token.clone(), member.presence);
        }
    }

    fn update_warm_source_state(&self) {
        let mut st = self.source_state.lock();
        match &self.warm {
            Some(warm) => {
                st.warm_queue_id = warm.queue_id();
                st.warm_fetch = warm.fetch();
                st.warm_source_token = warm.source_token();
            }
            None => {
                st.warm_queue_id = None;
                st.warm_fetch = false;
                st.warm_source_token = None;
            }
        }
    }

    pub(crate) fn events_handle(&self) -> Arc<HubEvents> {
        Arc::clone(&self.events)
    }

    /// Whether callback events are waiting to be drained.
    #[must_use]
    pub fn has_pending_events(&self) -> bool {
        !self.events.is_empty()
    }

    /// Processes callback events queued by the engine or relay callbacks.
    /// [`ServerHub::heartbeat`] and [`ServerHub::changed`] call this; the
    /// async server may call it after relay notifications for lower latency.
    pub fn poll_events(&mut self) {
        self.drain_events();
    }

    fn drain_events(&mut self) {
        if self.draining {
            return;
        }
        self.draining = true;
        loop {
            let Some(event) = self.events.pop() else {
                break;
            };
            match event {
                HubEvent::EngineGone(member) => self.on_engine_gone(*member),
                HubEvent::EngineLeft(member) => self.on_engine_left(*member),
                HubEvent::RelayLiveChanged(relay) => self.relay_live_changed(relay),
                HubEvent::FetchFailed { name, reason, ws } => {
                    let message = self.fetch_fail_text(&reason);
                    ws_err(&ws, ErrCode::Rejected, &message, Some("swap"));
                    self.fetch_failed(&name);
                }
            }
        }
        self.draining = false;
    }

    fn on_engine_gone(&mut self, member: EngineMember) {
        hub_log().info(format!("gone {} ({})", member.name, member.id));
        let ws = self.sockets.remove(&member.token);
        if let Some(ws) = ws {
            close_with(&ws, CloseCodes::SILENT, "silent");
        }
        self.refresh_relay_source();
    }

    fn on_engine_left(&mut self, member: EngineMember) {
        hub_log().info(format!("leave {} ({})", member.name, member.id));
        let ws = self.sockets.remove(&member.token);
        if let Some(ws) = ws {
            close_with(&ws, CloseCodes::LEFT, "left");
        }
        self.session_mut().forget(&member.token);
        let since = member.gone_since().or_else(|| Some(self.engine.now()));
        if let Some(relay) = self.relay.clone()
            && !relay.fetch()
            && relay.source_token().as_deref() == Some(member.token.as_str())
        {
            self.end_relay(&relay, "its source left", true, since);
        }
    }

    // ------------------------------------------------------------- lifecycle

    /// The current relay ends (its source left, or sent another media): the
    /// buffer goes, `/r` answers 404, `media.relay` stays with `live` false.
    fn end_relay(
        &mut self,
        relay: &Arc<dyn ActiveRelay>,
        why: &str,
        source_gone: bool,
        since: Option<DateTime<Utc>>,
    ) {
        if !self
            .relay
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, relay))
        {
            return;
        }
        hub_log().info(format!("relay of \"{}\" ended: {why}", relay.name()));
        self.set_relay(None);
        if let Some(media) = self.engine.media.clone()
            && let Some(was) = media.relay.clone()
        {
            let updated = was.copy_with(Some(false), None, Some(0), None, Some(source_gone), since);
            self.engine.media = Some(media.copy_with(None, None, Some(updated)));
        }
    }

    /// The source of `relay` sent an `info` unlike its first (another media):
    /// the relay ends (warm: dropped, made again from the next `info`).
    pub fn relay_other_media(&mut self, relay: Arc<dyn ActiveRelay>) {
        if self
            .warm
            .as_ref()
            .is_some_and(|warm| Arc::ptr_eq(warm, &relay))
        {
            self.set_warm(None);
        } else {
            self.end_relay(&relay, "its source sent another media", false, None);
        }
        self.changed();
    }

    /// `media.relay.sourceGone` / `sourceGoneSince` follow the current
    /// relay's source member (`gone` or back).
    pub fn refresh_relay_source(&mut self) {
        let Some(relay) = self.relay.clone() else {
            return;
        };
        if relay.fetch() {
            return;
        }
        let Some(source_token) = relay.source_token() else {
            return;
        };
        let Some(media) = self.engine.media.clone() else {
            return;
        };
        let Some(was) = media.relay.clone() else {
            return;
        };
        let (gone, since) = match self.engine.members.get(&source_token) {
            None => (true, Some(self.engine.now())),
            Some(source) => {
                let gone = source.presence == Presence::Gone;
                (gone, if gone { source.gone_since() } else { None })
            }
        };
        if gone == was.source_gone {
            return;
        }
        hub_log().info(format!(
            "relay of \"{}\": source {}",
            relay.name(),
            if gone {
                "gone, viewers play what is buffered"
            } else {
                "back"
            }
        ));
        let updated = was.copy_with(
            None,
            None,
            None,
            None,
            Some(gone),
            if gone { since } else { None },
        );
        self.engine.media = Some(media.copy_with(None, None, Some(updated)));
    }

    fn source_gone(&self) -> bool {
        self.engine
            .media
            .as_ref()
            .and_then(|media| media.relay.as_ref())
            .is_some_and(|relay| relay.source_gone)
    }

    /// The current media is a Jellyfin ref on a server one of
    /// [`ServerHub::jellyfin_logins`] logs in to.
    #[must_use]
    pub fn relay_available(&self) -> bool {
        let Some(reference) = self
            .session_ref()
            .and_then(|session| session.media.as_ref())
            .and_then(|media| media.jellyfin.as_ref())
        else {
            return false;
        };
        self.login_for(&reference.server_id).is_some()
    }

    /// Up next's first item is a Jellyfin ref on such a server: `/j` serves
    /// it too, so viewers without access get it ready.
    #[must_use]
    pub fn relay_next_available(&self) -> bool {
        let next = self.next_jellyfin_ref();
        self.on_login(next.as_ref())
    }

    /// Up next's first item's Jellyfin ref (`None`: none, or not a ref).
    #[must_use]
    pub fn next_jellyfin_ref(&self) -> Option<JellyfinRef> {
        self.engine
            .queue
            .items()
            .first()
            .and_then(|item| item.media.jellyfin.clone())
    }

    fn on_login(&self, reference: Option<&JellyfinRef>) -> bool {
        reference.is_some_and(|reference| self.login_for(&reference.server_id).is_some())
    }

    /// What the swapper reads when the server cannot fetch a link (`why`
    /// from the relay). A yt-dlp failure on a server without cookies says so,
    /// unless cookies would not help (unknown site, gone, unreachable).
    #[must_use]
    pub fn fetch_fail_text(&self, why: &str) -> String {
        let plain = play_error_text(why);
        let cookies_might_help = self.yt_dlp.as_ref().is_some_and(|yt_dlp| {
            yt_dlp.enabled
                && why.contains("yt-dlp")
                && plain != NOT_FOUND_TEXT
                && plain != UNREACHABLE_TEXT
                && plain != NOT_A_VIDEO_PAGE_TEXT
                && yt_dlp.cookies().read_with_count(false).is_none()
        });
        if cookies_might_help {
            format!(
                "{FETCH_FAIL_HEAD}: it has no cookies (set them in Settings \u{2192} Player \u{2192} yt-dlp on the hosting app, or --yt-dlp-cookies)"
            )
        } else {
            format!("{FETCH_FAIL_HEAD}: {why}")
        }
    }

    /// The `state` broadcast for everyone.
    #[must_use]
    pub fn state_broadcast(&self) -> starsync_core::protocol::StateBroadcast {
        let options = BroadcastOptions {
            relay: self.relay_available(),
            relay_next: self.relay_next_available(),
            warm: self.warm_view(),
            source_gone: self.source_gone(),
        };
        self.engine.broadcast_with(&options)
    }

    /// Replaces the relay (`None`: the new media is not relayed). The old
    /// buffer is dropped with it.
    pub fn set_relay(&mut self, next: Option<Arc<dyn ActiveRelay>>) {
        let same = match (&self.relay, &next) {
            (Some(current), Some(next)) => Arc::ptr_eq(current, next),
            (None, None) => true,
            _ => false,
        };
        if !same && let Some(old) = self.relay.take() {
            hub_log().info(format!(
                "relay of \"{}\" dropped (sent {})",
                old.name(),
                sent_text(old.as_ref())
            ));
            old.dispose();
        }
        self.relay = next;
    }

    /// Replaces the warm relay (`None`: drop it). The old buffer is dropped
    /// with it.
    fn set_warm(&mut self, next: Option<Arc<dyn ActiveRelay>>) {
        let same = match (&self.warm, &next) {
            (Some(current), Some(next)) => Arc::ptr_eq(current, next),
            (None, None) => true,
            _ => false,
        };
        if !same {
            if let Some(old) = self.warm.take() {
                hub_log().info(format!(
                    "warm relay of Up next {} (\"{}\") dropped ({})",
                    old.queue_id().unwrap_or_default(),
                    old.name(),
                    sent_text(old.as_ref())
                ));
                old.dispose();
            }
            if let Some(created) = &next {
                let how = if created.fetch() {
                    "the server fetches it".to_string()
                } else {
                    let source_id = created.source_id();
                    if source_id.is_empty() {
                        "from the first member with an account".to_string()
                    } else {
                        format!("from {source_id}")
                    }
                };
                hub_log().info(format!(
                    "warm relay of Up next {} (\"{}\"): {}",
                    created.queue_id().unwrap_or_default(),
                    created.name(),
                    how
                ));
            }
        }
        self.warm = next;
        self.update_warm_source_state();
    }

    /// Drops both relays (server stop).
    pub fn drop_relays(&mut self) {
        self.set_relay(None);
        self.set_warm(None);
    }

    /// `queue[0].media.relay` while the warm relay exists.
    fn warm_view(&self) -> Option<WarmRelay> {
        let warm = self.warm.as_ref()?;
        let id = warm.queue_id()?;
        let source = warm
            .source_token()
            .and_then(|token| self.engine.members.get(&token));
        let gone = source.is_some_and(|member| member.presence == Presence::Gone);
        let source_gone_since = if gone {
            source.and_then(|member| member.gone_since())
        } else {
            None
        };
        let fetch = warm.fetch();
        let live = warm.live();
        let relay = MediaRelay {
            source: if fetch {
                String::new()
            } else {
                warm.source_id()
            },
            fetch,
            live,
            tracks: if live { warm.tracks() } else { Vec::new() },
            rate: 0,
            need: 0,
            queue_id: String::new(),
            source_gone: gone,
            source_gone_since,
        };
        Some(WarmRelay { id, relay })
    }

    /// Keeps `warm` on Up next's first item when it is relayed: a link the
    /// server fetches (its fetch starts now), a link passed on or a file
    /// (its adder's app feeds it, while someone else is here to read it; not
    /// the host's own file), a Jellyfin item that someone here cannot play
    /// and the server's login does not cover (the first member with an
    /// account feeds it). Called on every change; anything else drops it.
    pub fn sync_warm(&mut self) {
        let first = self.engine.queue.items().into_iter().next();
        let mut drop_warm = false;
        if let Some(warm) = &self.warm {
            drop_warm = match &first {
                None => true,
                Some(item) => {
                    warm.queue_id().as_deref() != Some(item.id.as_str())
                        || !self.keep_warm(warm, item)
                }
            };
        }
        if drop_warm {
            self.set_warm(None);
        }
        if self.warm.is_none()
            && let Some(item) = &first
            && let Some(created) = self.new_warm(item)
        {
            self.set_warm(Some(created));
        }
    }

    fn others_here(&self, member_id: Option<&str>) -> bool {
        self.engine.members.values().any(|member| {
            let other = match member_id {
                Some(id) => member.id != id,
                None => true,
            };
            other && member.presence != Presence::Gone
        })
    }

    /// A Jellyfin `reference` someone here cannot play while someone can,
    /// outside the server's login.
    fn jellyfin_needs_warm(&self, reference: &JellyfinRef) -> bool {
        if self.on_login(Some(reference)) {
            return false;
        }
        let server_id = &reference.server_id;
        let someone_without_access = self.engine.members.values().any(|member| {
            self.engine
                .policy
                .counts_for(member.presence, Purpose::Preload)
                && member.jf.get(server_id) != Some(&true)
        });
        let someone_with_access = self
            .engine
            .members
            .values()
            .any(|member| member.jf.get(server_id) == Some(&true));
        someone_without_access && someone_with_access
    }

    fn keep_warm(&self, warm: &Arc<dyn ActiveRelay>, first: &QueueItem) -> bool {
        match first.how {
            QueueHow::Server => warm.fetch(),
            QueueHow::Through | QueueHow::File => {
                let Some(adder) = self.engine.by_id(&first.by) else {
                    return false;
                };
                adder.token == warm.source_token().unwrap_or_default()
                    && self.others_here(Some(&adder.id))
            }
            QueueHow::Jellyfin => {
                let Some(reference) = first.media.jellyfin.as_ref() else {
                    return false;
                };
                let source_token = warm.source_token();
                self.jellyfin_needs_warm(reference)
                    && match source_token {
                        None => true,
                        Some(token) => self.engine.members.contains_key(&token),
                    }
            }
            QueueHow::Direct => false,
        }
    }

    fn new_warm(&self, first: &QueueItem) -> Option<Arc<dyn ActiveRelay>> {
        let id = first.id.clone();
        let name = sanitize_media_name(if first.media.name.is_empty() {
            &first.title
        } else {
            &first.media.name
        });
        match first.how {
            QueueHow::Server => {
                let url = self
                    .engine
                    .queue
                    .private_url_of(&id)
                    .and_then(|raw| Url::parse(raw).ok())?;
                if self
                    .session_ref()
                    .is_some_and(|session| session.secret.is_empty())
                {
                    return None;
                }
                let notifier = RelayLiveNotifier::new(Arc::clone(&self.events));
                let relay = self.relay_factory.fetch_link(RelayFetchRequest {
                    media_id: -1,
                    name,
                    url,
                    yt_dlp: self.yt_dlp.clone(),
                    queue_id: Some(id),
                    on_live_changed: notifier.callback(),
                    on_fail: None,
                });
                notifier.attach(&relay);
                Some(relay)
            }
            QueueHow::Through | QueueHow::File => {
                let adder = self.engine.by_id(&first.by)?;
                let adder_id = adder.id.clone();
                let adder_token = adder.token.clone();
                let adder_host = adder.host;
                if !self.others_here(Some(&adder_id)) || (adder_host && first.how == QueueHow::File)
                {
                    return None;
                }
                let notifier = RelayLiveNotifier::new(Arc::clone(&self.events));
                let relay = self.relay_factory.member_relay(RelayMemberRequest {
                    media_id: -1,
                    name,
                    source_token: Some(adder_token),
                    source_id: adder_id,
                    tracks: Vec::new(),
                    queue_id: Some(id),
                    warm: true,
                    on_live_changed: notifier.callback(),
                });
                notifier.attach(&relay);
                Some(relay)
            }
            QueueHow::Jellyfin => {
                let reference = first.media.jellyfin.as_ref()?;
                if !self.jellyfin_needs_warm(reference) {
                    return None;
                }
                let notifier = RelayLiveNotifier::new(Arc::clone(&self.events));
                let relay = self.relay_factory.member_relay(RelayMemberRequest {
                    media_id: -1,
                    name,
                    source_token: None,
                    source_id: String::new(),
                    tracks: Vec::new(),
                    queue_id: Some(id),
                    warm: true,
                    on_live_changed: notifier.callback(),
                });
                notifier.attach(&relay);
                Some(relay)
            }
            QueueHow::Direct => None,
        }
    }

    /// The relay `/r/.../<key>/...` reads: the current one by its media id,
    /// or by the queue id it was started for, or the warm one.
    #[must_use]
    pub fn relay_at(&self, key: &str) -> Option<Arc<dyn ActiveRelay>> {
        let current = self.relay.as_ref();
        let warm = self.warm.as_ref();
        if let Ok(media_id) = key.parse::<i64>() {
            return current
                .filter(|relay| relay.media_id() == media_id)
                .cloned();
        }
        if key.is_empty() {
            return None;
        }
        if let Some(warm) = warm
            && warm.queue_id().as_deref() == Some(key)
        {
            return Some(Arc::clone(warm));
        }
        if let Some(current) = current
            && current.queue_id().as_deref() == Some(key)
        {
            return Some(Arc::clone(current));
        }
        None
    }

    /// The relay member `token` may feed on its channel: the current one
    /// (`queue_id` `None`), or the one of Up next item `queue_id` (warm or
    /// already promoted). A warm Jellyfin item takes the first member with
    /// an account on that server that dials in.
    pub fn source_of(
        &mut self,
        token: &str,
        queue_id: Option<&str>,
    ) -> Option<Arc<dyn ActiveRelay>> {
        let Some(queue_id) = queue_id.filter(|id| !id.is_empty()) else {
            let relay = self.relay.clone()?;
            return (relay.source_token().as_deref() == Some(token)).then_some(relay);
        };
        let relay = self.relay_at(queue_id)?;
        if relay.fetch() {
            return None;
        }
        let is_warm = self
            .warm
            .as_ref()
            .is_some_and(|warm| Arc::ptr_eq(warm, &relay));
        if relay.source_token().is_none() && is_warm {
            let reference = {
                let Some(item) = self.engine.queue.item(queue_id) else {
                    return None;
                };
                let Some(reference) = item.media.jellyfin else {
                    return None;
                };
                reference
            };
            let member_id = {
                let Some(member) = self.engine.members.get(token) else {
                    return None;
                };
                if member.jf.get(&reference.server_id) != Some(&true) {
                    return None;
                }
                member.id.clone()
            };
            relay.set_source_token(token);
            relay.set_source_id(&member_id);
            self.update_warm_source_state();
            self.broadcast_state();
        }
        if relay.source_token().as_deref() == Some(token) {
            Some(relay)
        } else {
            None
        }
    }

    /// A swap of Up next item `queue_id` by `token`: its warm relay, when it
    /// can become the media's (the same kind of relay; a member's from its
    /// own source with the same tracks), else `None`. Taken either way: the
    /// item goes up now.
    pub fn take_warm(
        &mut self,
        queue_id: Option<&str>,
        token: &str,
        fetch: bool,
        tracks: &[RelayTrackSpec],
    ) -> Option<Arc<dyn ActiveRelay>> {
        let Some(queue_id) = queue_id else {
            return None;
        };
        let warm = self.warm.clone()?;
        if warm.queue_id().as_deref() != Some(queue_id) {
            return None;
        }
        self.warm = None;
        self.update_warm_source_state();
        let ok = if fetch {
            warm.fetch() && !warm.failed()
        } else {
            !warm.fetch()
                && warm.source_token().as_deref() == Some(token)
                && (!warm.known() || same_tracks(&warm.tracks(), tracks))
        };
        if ok {
            hub_log().info(format!(
                "warm relay of Up next {queue_id} promoted ({}, live {})",
                sent_text(warm.as_ref()),
                warm.live()
            ));
            warm.ensure_tracks(tracks);
            Some(warm)
        } else {
            let why = if warm.failed() {
                "its fetch failed"
            } else {
                "another kind or source"
            };
            hub_log().info(format!(
                "warm relay of Up next {queue_id} not promoted ({why})"
            ));
            warm.dispose();
            None
        }
    }

    /// `media.relay` for a relayed swap by `token`: who serves the bytes
    /// and, from a member, its tracks (the server finds a fetched link's).
    #[must_use]
    pub fn relay_for(&self, token: &str, requested: &MediaRelay) -> MediaRelay {
        if requested.fetch {
            MediaRelay {
                fetch: true,
                ..MediaRelay::default()
            }
        } else {
            MediaRelay {
                source: self
                    .engine
                    .members
                    .get(token)
                    .map(|member| member.id.clone())
                    .unwrap_or_default(),
                tracks: requested.tracks.clone(),
                ..MediaRelay::default()
            }
        }
    }

    /// `media.relay` of a promoted warm relay `warm` (Up next item
    /// `queue_id`).
    #[must_use]
    pub fn promoted_relay(&self, warm: &Arc<dyn ActiveRelay>, queue_id: &str) -> MediaRelay {
        if warm.fetch() {
            MediaRelay {
                fetch: true,
                live: warm.live(),
                tracks: if warm.live() {
                    warm.tracks()
                } else {
                    Vec::new()
                },
                queue_id: queue_id.to_string(),
                ..MediaRelay::default()
            }
        } else {
            MediaRelay {
                source: warm.source_id(),
                live: warm.live(),
                tracks: warm.tracks(),
                queue_id: queue_id.to_string(),
                ..MediaRelay::default()
            }
        }
    }

    /// The relay's channel came up or went down, or a fetched link was read:
    /// `media.relay.live` and `tracks` follow (the warm one's in `queue`).
    pub fn relay_live_changed(&mut self, relay: Arc<dyn ActiveRelay>) {
        if self
            .warm
            .as_ref()
            .is_some_and(|warm| Arc::ptr_eq(warm, &relay))
        {
            self.broadcast_state();
            return;
        }
        let Some(media) = self.engine.media.clone() else {
            return;
        };
        let Some(was) = media.relay.clone() else {
            return;
        };
        if !self
            .relay
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &relay))
        {
            return;
        }
        let live = relay.live();
        let tracks = relay.tracks();
        if was.live == live && was.tracks == tracks {
            return;
        }
        if was.live != live {
            hub_log().info(format!(
                "relay of \"{}\" {}",
                relay.name(),
                if live {
                    "live"
                } else {
                    "not live (source away)"
                }
            ));
        }
        let updated = was.copy_with(Some(live), Some(tracks), None, None, None, None);
        self.engine.media = Some(media.copy_with(None, None, Some(updated)));
        self.changed();
    }

    /// Once a second: each member's read rate (`members[].rate`) and the
    /// relay's source rate and bitrate (`media.relay.rate` / `need`). Goes
    /// out with the next state.
    pub fn sample_rates(&mut self) {
        let now = self.engine.now();
        let mut served: HashMap<String, i64> = HashMap::new();
        if let Some(session) = self.sessions.get(SESSION_ID) {
            for token in self.engine.members.keys() {
                let bytes = session
                    .tokens
                    .get(token)
                    .map(|viewer| viewer.bytes_served)
                    .unwrap_or(0);
                served.insert(token.clone(), bytes);
            }
        }
        let rates = self.read_rates.sample(now, &served);
        for member in self.engine.members.values_mut() {
            member.rate = rates.get(&member.token).copied().unwrap_or(0);
        }
        let Some(relay) = self.relay.clone() else {
            return;
        };
        let Some(media) = self.engine.media.clone() else {
            return;
        };
        let Some(was) = media.relay.clone() else {
            return;
        };
        if relay.media_id() != self.engine.media_id {
            return;
        }
        relay.sample_rate();
        let rate = relay.rate();
        let need = relay.need(media.duration);
        self.stat_ticks = self.stat_ticks.wrapping_add(1);
        if self.stat_ticks % 30 == 0 && relay.live() {
            let readers: Vec<String> = self
                .engine
                .members
                .values()
                .filter(|member| member.rate > 0)
                .map(|member| format!("{} {}", member.name, kbs(member.rate)))
                .collect();
            hub_log().info(format!(
                "relay stats \"{}\": source {}, needs {}, buffered {:.1} MiB, {}{}",
                relay.name(),
                kbs(rate),
                kbs(need),
                relay.cached_bytes() as f64 / 1_048_576.0,
                sent_text(relay.as_ref()),
                if readers.is_empty() {
                    String::new()
                } else {
                    format!("; reading: {}", readers.join(", "))
                }
            ));
        }
        if rate != was.rate || need != was.need {
            let updated = was.copy_with(None, None, Some(rate), Some(need), None, None);
            self.engine.media = Some(media.copy_with(None, None, Some(updated)));
        }
    }

    // ------------------------------------------------------------ broadcasting

    /// Broadcasts the current `state` frame to every socket.
    pub fn broadcast_state(&mut self) {
        if self.captions.as_ref().is_some_and(|c| c.media_id != self.engine.media_id) {
            self.captions = None;
        }
        let raw = json_string(&self.state_broadcast().to_json());
        for ws in self.sockets.values() {
            ws.try_send_text(&raw);
        }
    }

    /// Sends and drains the engine's pending feed lines to everyone.
    pub fn broadcast_feed(&mut self) {
        for feed in self.engine.feed.drain() {
            let raw = json_string(&feed.to_json());
            for ws in self.sockets.values() {
                ws.try_send_text(&raw);
            }
        }
    }

    /// Once a second: closed sockets, then the engine's sweep (silence,
    /// joining, gone notices, grace), relay source, warm relay, rates, and
    /// a state for everyone.
    pub fn heartbeat(&mut self) {
        self.sweep_closed_sockets();
        self.drain_events();
        self.engine.tick();
        self.drain_events();
        self.refresh_member_state();
        self.refresh_relay_source();
        self.sync_warm();
        self.sample_rates();
        self.broadcast_state();
        self.broadcast_feed();
        self.drain_events();
    }

    /// Relic's server-side `onDone` does not fire for every dead peer:
    /// sockets are polled with `isClosed` too.
    pub fn sweep_closed_sockets(&mut self) {
        let entries: Vec<(String, SocketHandle)> = self
            .sockets
            .iter()
            .map(|(token, ws)| (token.clone(), Arc::clone(ws)))
            .collect();
        for (token, ws) in entries {
            if ws.is_closed() {
                self.socket_closed(&token, &ws);
            }
        }
    }

    /// Closes every socket (server stop); the map is cleared first.
    pub fn close_all_sockets(&mut self) {
        let all: Vec<SocketHandle> = self.sockets.drain().map(|(_, ws)| ws).collect();
        for ws in all {
            ws.try_close();
        }
    }

    /// Broadcasts a chat line: a `chat` frame to every socket plus a textless
    /// `feed` line with action `chat`.
    pub fn broadcast_chat(&mut self, from: &str, text: &str, from_id: &str) {
        let clean = clean_chat_text(text);
        let message = ChatMessage {
            text: clean,
            from: Some(from.to_string()),
            from_id: Some(from_id.to_string()),
        };
        let raw = json_string(&message.to_json());
        for ws in self.sockets.values() {
            ws.try_send_text(&raw);
        }
        let at = self.engine.now();
        self.engine.feed.add(FeedMessage {
            actor: from.to_string(),
            action: "chat".to_string(),
            at,
            actor_id: from_id.to_string(),
            ..FeedMessage::default()
        });
        self.broadcast_feed();
    }

    /// The server's own fetch of `name` failed: everyone hears it (the
    /// swapper also gets the reason as an error), not just "getting it...".
    pub fn fetch_failed(&mut self, name: &str) {
        let at = self.engine.now();
        self.engine.feed.add(FeedMessage {
            actor: "server".to_string(),
            action: "fetch-fail".to_string(),
            target: Some(name.to_string()),
            at,
            actor_id: "server".to_string(),
            ..FeedMessage::default()
        });
        self.broadcast_feed();
    }

    /// Sync state changed: drains pending events, warms Up next and
    /// broadcasts state + feed.
    pub fn changed(&mut self) {
        self.drain_events();
        self.refresh_member_state();
        self.sync_warm();
        self.broadcast_state();
        self.broadcast_feed();
    }

    /// `ws`, `token`'s socket, closed: the member is `gone` (kept for the
    /// grace). A socket that is no longer the member's (taken over) changes
    /// nothing.
    pub fn socket_closed(&mut self, token: &str, ws: &SocketHandle) {
        if !self.is_current_socket(token, ws) {
            return;
        }
        self.sockets.remove(token);
        self.engine.apply_gone(token);
        self.changed();
    }

    /// The hosting app stopped sharing: every member but the host leaves
    /// now (feed `leave`, reason `closed`), its socket closed with
    /// [`CloseCodes::CLOSED`] so its app does not reconnect. Returns how many
    /// left.
    pub fn close_guests(&mut self) -> usize {
        let guests: Vec<String> = self
            .engine
            .members
            .values()
            .filter(|member| !member.host)
            .map(|member| member.token.clone())
            .collect();
        for token in &guests {
            let ws = self.sockets.remove(token);
            if let Some(ws) = ws {
                close_with(&ws, CloseCodes::CLOSED, "the server stopped sharing");
            }
            self.engine.apply_leave_with(token, "closed");
        }
        if !guests.is_empty() {
            self.changed();
        }
        guests.len()
    }

    /// `bye`: `token`'s member leaves now.
    pub fn bye(&mut self, token: &str) {
        self.engine.apply_leave_with(token, "bye");
        self.changed();
    }

    /// Passes a nudge from `from_token` to the member `target_id` only; over
    /// the sender's rate cap, to itself or to nobody it is dropped.
    pub fn nudge(&mut self, from_token: &str, target_id: &str) {
        let Some(from) = self
            .engine
            .members
            .get(from_token)
            .map(|member| (member.id.clone(), member.name.clone(), member.token.clone()))
        else {
            return;
        };
        let Some(target) = self
            .engine
            .by_id(target_id)
            .map(|member| (member.token.clone(), member.id.clone(), member.name.clone()))
        else {
            return;
        };
        if from.2 == target.0 || from.0 == target.1 {
            return;
        }
        let now = self.engine.now();
        let allowed = match self.session_mut().tokens.get_mut(from_token) {
            Some(viewer) => viewer.take_nudge(now),
            None => false,
        };
        if !allowed {
            return;
        }
        if let Some(ws) = self.sockets.get(&target.0) {
            let raw =
                json_string(&starsync_core::protocol::NudgeNotice::new(from.0, from.1).to_json());
            ws.try_send_text(&raw);
        }
    }

    /// Builds a member's `welcome` frame (`WelcomeMessage`), including its
    /// state and any feed replay after `feed_after`.
    #[must_use]
    pub fn build_welcome(
        &self,
        params: &WelcomeParams<'_>,
        options: &SyncRouteOptions,
    ) -> WelcomeMessage {
        let token = params.token;
        let media = self.session_ref().and_then(|session| session.media.clone());
        let relayed = self.relay.as_ref();
        let relay_applicable = relayed.is_some_and(|relay| {
            media.as_ref().is_some_and(|media| {
                media.jellyfin.is_none()
                    && relay.source_token().as_deref() != Some(token)
                    && relay.media_id() == media.media_id
            })
        }) && options.urls.relay_media_url.is_some();
        let media_url = if relay_applicable {
            match (
                relayed,
                media.as_ref(),
                options.urls.relay_media_url.as_ref(),
            ) {
                (Some(relay), Some(media), Some(builder)) if relay.known() => {
                    let key = relay
                        .queue_id()
                        .unwrap_or_else(|| relay.media_id().to_string());
                    let tracks = relay.tracks();
                    Some(builder(
                        SESSION_ID,
                        token,
                        &key,
                        &media.name,
                        &tracks,
                        &options.dialled_host,
                    ))
                }
                _ => None,
            }
        } else if let Some(media) = &media {
            if media.file.is_some() {
                options
                    .urls
                    .media_url
                    .as_ref()
                    .map(|builder| builder(SESSION_ID, token, media, &options.dialled_host))
            } else {
                media.url.clone()
            }
        } else {
            None
        };
        let relay_url = if self.relay_available() {
            match (
                options.urls.relay_url.as_ref(),
                media.as_ref().and_then(|media| media.jellyfin.as_ref()),
            ) {
                (Some(builder), Some(reference)) => Some(builder(
                    SESSION_ID,
                    token,
                    &reference.item_id,
                    &options.dialled_host,
                )),
                _ => None,
            }
        } else {
            None
        };
        let state = match self.state_broadcast().to_json() {
            Value::Object(map) => Some(map),
            _ => None,
        };
        let feed = match params.feed_after {
            Some(seq) => self.engine.feed.after(seq),
            None => Vec::new(),
        };
        WelcomeMessage {
            anime_flow: (!self.anime_flow.is_empty()).then(|| self.anime_flow.clone()),
            token: token.to_string(),
            member_id: params.member_id.to_string(),
            media_url,
            relay_url,
            state,
            proto: params.proto,
            resumed: params.resumed,
            instance: self.instance.clone(),
            grace: self.engine.liveness.grace.as_secs() as i64,
            feed,
        }
    }
}

// ---------------------------------------------------------------------------
// Free helpers
// ---------------------------------------------------------------------------

fn random_id() -> String {
    let mut bytes = [0u8; 12];
    let mut rng = OsRng;
    rng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn kbs(bytes_per_sec: i64) -> String {
    format!("{} KiB/s", ((bytes_per_sec as f64) / 1024.0).round() as i64)
}

fn sent_text(relay: &dyn ActiveRelay) -> String {
    format!("{:.1} MiB in", relay.bytes_from_feed() as f64 / 1_048_576.0)
}

fn same_tracks(a: &[RelayTrackSpec], b: &[RelayTrackSpec]) -> bool {
    a == b
}

fn url_like(name: &str) -> bool {
    let Some(pos) = name.find("://") else {
        return false;
    };
    if pos == 0 {
        return false;
    }
    let scheme = &name[..pos];
    let mut chars = scheme.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '.' || c == '-')
}

/// Media names are shown to everyone and must never carry a URL (api_key
/// etc.). A URL-looking name is reduced to its last path segment, no
/// query/fragment.
#[must_use]
pub fn sanitize_media_name(name: &str) -> String {
    let trimmed = name.trim();
    if !url_like(trimmed) {
        return name.to_string();
    }
    let Ok(url) = Url::parse(trimmed) else {
        return "media".to_string();
    };
    let last = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .last();
    match last {
        Some(segment) => percent_encoding::percent_decode_str(segment)
            .decode_utf8_lossy()
            .into_owned(),
        None => "media".to_string(),
    }
}

/// The swap's Jellyfin ref cleaned for broadcast (names like
/// [`sanitize_media_name`]), or `None` when its ids are unusable.
#[must_use]
pub fn sanitize_jellyfin_ref(reference: &JellyfinRef) -> Option<JellyfinRef> {
    if !valid_jellyfin_id(&reference.server_id) || !valid_jellyfin_id(&reference.item_id) {
        return None;
    }
    if let Some(source) = &reference.media_source_id
        && !valid_jellyfin_id(source)
    {
        return None;
    }
    let runtime = reference
        .runtime_secs
        .filter(|value| value.is_finite() && *value >= 0.0);
    Some(JellyfinRef {
        server_id: reference.server_id.clone(),
        item_id: reference.item_id.clone(),
        media_source_id: reference.media_source_id.clone(),
        title: sanitize_media_name(&reference.title),
        subtitle: reference.subtitle.as_deref().map(sanitize_media_name),
        runtime_secs: runtime,
    })
}

/// Sends `err` `code` with `message` (plain text for people) and, when a
/// frame failed, its type as `for`. The socket stays open.
pub fn ws_err(ws: &SocketHandle, code: ErrCode, message: &str, for_type: Option<&str>) {
    let frame = ErrorFrame {
        code: Some(code),
        message: message.to_string(),
        for_type: for_type.map(str::to_string),
        min: None,
        max: None,
        server: None,
    };
    ws.try_send_text(&json_string(&frame.to_json()));
}

/// Closes `ws` with `code`; a socket that is already gone is fine.
pub fn close_with(ws: &SocketHandle, code: u16, reason: &str) {
    ws.close(code, reason);
}

/// How a swap's media plays, for the log (a link's query cut to names).
#[must_use]
pub fn swap_kind(media: &HelloMedia) -> String {
    let relay = media.relay.as_ref();
    let url = media
        .url
        .as_deref()
        .filter(|url| !url.is_empty())
        .map(|url| format!(" {}", log_url(url)))
        .unwrap_or_default();
    if let Some(reference) = &media.jellyfin {
        return format!(
            "Jellyfin item {}{}",
            reference.item_id,
            if relay.is_none() {
                ""
            } else {
                ", relayed from the swapper"
            }
        );
    }
    match relay {
        None => {
            if url.is_empty() {
                "hosted file".to_string()
            } else {
                format!("link, everyone fetches it:{url}")
            }
        }
        Some(relay) if relay.fetch => format!("link, the server fetches it:{url}"),
        Some(relay) => {
            let tracks = if relay.tracks.is_empty() {
                "one file".to_string()
            } else {
                relay
                    .tracks
                    .iter()
                    .map(|track| {
                        if track.pieces {
                            format!("{}/pieces", track.kind)
                        } else {
                            track.kind.clone()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" + ")
            };
            format!("through the swapper ({tracks}, {} bytes)", media.size)
        }
    }
}

// ---------------------------------------------------------------------------
// Server module hooks (diagnostics, media endpoint, pictures, Jellyfin relay)
// ---------------------------------------------------------------------------

impl crate::diagnostics::DiagHub for Mutex<ServerHub> {
    fn member(&self, sid: &str, token: &str) -> Option<crate::diagnostics::DiagMember> {
        let hub = self.lock();
        let session = hub.sessions.get(sid)?;
        if session.gate(Some(token)) != crate::session::MediaGate::Ok {
            return None;
        }
        let viewer = session.tokens.get(token)?;
        Some(crate::diagnostics::DiagMember {
            token: viewer.token.clone(),
            name: viewer.name.clone(),
        })
    }

    fn who(&self, token: &str) -> String {
        self.lock().who(token)
    }

    fn session_has_token(&self, token: &str) -> bool {
        self.lock()
            .sessions
            .get(SESSION_ID)
            .is_some_and(|session| session.tokens.contains_key(token))
    }
}

impl crate::media_endpoint::MediaSessions for Mutex<ServerHub> {
    fn gate(&self, sid: &str, token: &str) -> MediaGate {
        self.lock().session_gate(sid, Some(token))
    }

    fn media(&self, sid: &str) -> Option<crate::media_endpoint::HostedMedia> {
        let hub = self.lock();
        let session = hub.sessions.get(sid)?;
        let media = session.media.as_ref()?;
        let file = media.file.clone()?;
        Some(crate::media_endpoint::HostedMedia {
            name: media.name.clone(),
            size: media.size,
            file,
        })
    }

    fn add_bytes(&self, sid: &str, token: &str, n: i64) {
        let mut hub = self.lock();
        if let Some(session) = hub.sessions.get_mut(sid) {
            session.add_bytes(Some(token), n);
        }
    }
}

/// The `/a/` and `/i/` picture endpoints wired to `hub`'s sessions and the
/// engine's stored avatar/art bytes (`mountAvatarRoute`/`mountArtRoute`).
#[must_use]
pub fn picture_endpoints(hub: &Arc<Mutex<ServerHub>>) -> crate::assets::PictureEndpoints {
    let gate_hub = Arc::clone(hub);
    let avatar_hub = Arc::clone(hub);
    let art_hub = Arc::clone(hub);
    crate::assets::PictureEndpoints {
        gate: Arc::new(move |sid: &str, token: &str| {
            gate_hub.lock().session_gate(sid, Some(token))
        }),
        avatar_for: Arc::new(move |hash: &str| {
            let guard = avatar_hub.lock();
            guard
                .engine
                .avatar_for(hash)
                .map(|bytes| -> Arc<[u8]> { Arc::from(bytes.to_vec()) })
        }),
        art_for: Arc::new(move |hash: &str| {
            let guard = art_hub.lock();
            guard
                .engine
                .art_for(hash)
                .map(|bytes| -> Arc<[u8]> { Arc::from(bytes.to_vec()) })
        }),
    }
}

/// One session of a hub as the Jellyfin relay route reads it
/// ([`crate::jellyfin_relay::RelaySession`]).
pub struct HubRelaySession {
    hub: Arc<Mutex<ServerHub>>,
    sid: String,
}

impl crate::jellyfin_relay::RelaySession for HubRelaySession {
    fn gate(&self, token: Option<&str>) -> MediaGate {
        self.hub.lock().session_gate(&self.sid, token)
    }

    fn current_jellyfin(&self) -> Option<JellyfinRef> {
        let hub = self.hub.lock();
        hub.sessions
            .get(&self.sid)
            .and_then(|session| session.media.as_ref())
            .and_then(|media| media.jellyfin.clone())
    }

    fn add_bytes(&self, token: &str, n: u64) {
        let mut hub = self.hub.lock();
        if let Some(session) = hub.sessions.get_mut(&self.sid) {
            session.add_bytes(Some(token), i64::try_from(n).unwrap_or(i64::MAX));
        }
    }
}

/// `SessionMap.get(sid)` for the Jellyfin relay route: wraps the hub's
/// session in a [`HubRelaySession`].
#[must_use]
#[allow(clippy::let_and_return)]
pub fn jellyfin_session_lookup(
    hub: &Arc<Mutex<ServerHub>>,
) -> crate::jellyfin_relay::SessionLookup {
    let hub = Arc::clone(hub);
    let lookup: crate::jellyfin_relay::SessionLookup = Arc::new(
        move |sid: &str| -> Option<Arc<dyn crate::jellyfin_relay::RelaySession>> {
            let exists = hub.lock().sessions.get(sid).is_some();
            if !exists {
                return None;
            }
            Some(Arc::new(HubRelaySession {
                hub: Arc::clone(&hub),
                sid: sid.to_string(),
            }))
        },
    );
    lookup
}

/// `ServerHub.loginFor(serverId)` for the Jellyfin relay route.
#[must_use]
pub fn jellyfin_credential_lookup(
    hub: &Arc<Mutex<ServerHub>>,
) -> crate::jellyfin_relay::CredentialLookup {
    let hub = Arc::clone(hub);
    Arc::new(move |server_id: &str| hub.lock().login_for(server_id).cloned())
}

/// `ServerHub.nextJellyfinRef` for the Jellyfin relay route.
#[must_use]
pub fn jellyfin_next_ref(hub: &Arc<Mutex<ServerHub>>) -> crate::jellyfin_relay::NextRef {
    let hub = Arc::clone(hub);
    Arc::new(move || hub.lock().next_jellyfin_ref())
}
