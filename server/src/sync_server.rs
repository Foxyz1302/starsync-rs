// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/sync_server.rs
//! The server's lifecycle and HTTP router (port of
//! `packages/server/lib/src/sync_server.dart`, SRV-1, SRV-2, SRV-24).
//!
//! A [`SyncServer`] owns the one [`ServerHub`] (sessions, sync engine,
//! relays), mounts the server's routes on an axum [`Router`] and runs it on
//! one or two listeners:
//!
//! - the main listener: `127.0.0.1` when `loopbackOnly` (the hosting app's
//!   own server), else `0.0.0.0`; port 0 binds a free port (`bound_port`).
//! - the share listener [`SyncServer::share`] attaches later: `0.0.0.0` on
//!   the requested port, serving the same router over the same hub/session,
//!   with the password and Jellyfin logins set for the shared server.
//!   [`SyncServer::unshare`] closes it, sends every guest away with close
//!   code 4016 and clears the password; the host, its member, the media and
//!   Up next stay untouched. Nothing restarts for either.
//!
//! Routes (all merged into one router, cloned for both listeners):
//! `GET /health` (exact JSON fields below), `GET /sync` (WebSocket upgrade
//! bridged to [`crate::handlers`]), `GET /m/...`
//! ([`crate::media_endpoint`]), `GET /r/...` ([`crate::relay_routes`]),
//! `GET /a/...` + `GET /i/...` ([`crate::assets`]), `GET`/`POST /l/...`
//! ([`crate::diagnostics`]), `GET /j/...` ([`crate::jellyfin_relay`]),
//! `connection: close` for requests that ask for it (ffmpeg), and a plain
//! `not found` 404 fallback.
//!
//! A 1 s heartbeat task calls [`ServerHub::heartbeat`] and flushes the
//! session log ([`crate::session_log::SessionLog`]). [`SyncServer::stop`]
//! closes the share listener, stops the heartbeat, drops relays, closes all
//! sockets, shuts the listeners down, logs `server "<name>" stopped` and
//! closes the session log.

use std::collections::HashMap;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message as WsMessage, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::get;
use axum::serve::ListenerExt;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use starsync_core::config::{AppConfig, JellyfinCredential};
use starsync_core::constants::{APP_VERSION, RelayConstants};
use starsync_core::jellyfin::client::JellyfinClient;
use starsync_core::link_probe::YtDlpResolver;
use starsync_core::logging::{Logger, create_logger};
use starsync_core::protocol::{HelloMedia, RelayTrackSpec};
use starsync_core::range::MediaLog;
use starsync_core::sync_engine::{Liveness, SyncClock, SyncEngine, system_clock};
use starsync_core::yt_dlp::YtDlp;

use crate::assets::picture_router;
use crate::diagnostics::{DiagHub, DiagLogSource, mount_session_log_routes};
use crate::handlers::{self, HandshakeOutcome};
use crate::hub::{
    ActiveRelay as HubActiveRelay, ChannelSocket, FailFn, RelayFactory, RelayFetchRequest,
    RelayMemberRequest, SESSION_ID, ServerHub, ServerHubOptions, SessionMap, SessionMedia,
    SocketCommand, SocketHandle, SyncRouteOptions, SyncUrlBuilders, jellyfin_credential_lookup,
    jellyfin_next_ref, jellyfin_session_lookup, picture_endpoints,
};
use crate::jellyfin_relay::{JellyfinRelay, jellyfin_relay_router};
use crate::media_endpoint::{
    MediaRequestLog, MediaSessions, apply_close_when_asked, session_media_router,
};
use crate::relay_routes::{
    ActiveRelay as RouteRelay, RelayRoutes, RelaySessions, RelaySessionsAdapter,
};
use crate::session_log::SessionLog;
use crate::state::{jellyfin_relay_url, media_url, relay_media_url};

/// The shared hub handle both listeners and every route read: the hub is
/// synchronous (its own methods take `&mut self`), so a `parking_lot` mutex
/// is held only for the brief synchronous call, never across an `.await`.
pub type SharedHub = Arc<Mutex<ServerHub>>;

/// A start or share failure (`StateError` / `SocketException` in Dart).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerError {
    /// `share` before `start` (`StateError('the server is not running')`).
    NotRunning,
    /// Binding the listener failed (the OS message).
    Io(String),
}

impl ServerError {
    /// The message without Dart's exception class prefix.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            ServerError::NotRunning => "the server is not running",
            ServerError::Io(message) => message,
        }
    }
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // Dart's `StateError.toString()` includes this prefix.
            ServerError::NotRunning => f.write_str("Bad state: the server is not running"),
            ServerError::Io(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ServerError {}

impl From<std::io::Error> for ServerError {
    fn from(error: std::io::Error) -> Self {
        ServerError::Io(error.to_string())
    }
}

// ---------------------------------------------------------------------------
// Hub <-> relay_routes bridge
// ---------------------------------------------------------------------------
//
// `hub.rs` stores relays as `Arc<dyn hub::ActiveRelay>`; `relay_routes.rs`
// has its own concrete `ActiveRelay` with the buffers/channels and its routes
// look relays up by concrete `Arc`. The bridge below:
// - implements `hub::ActiveRelay` for `relay_routes::ActiveRelay` (one crate,
//   both local types), so the hub can hold and drive the real relays;
// - supplies the hub's `RelayFactory` creating concrete relays and registering
//   their data pointers weakly; and
// - gives the relay routes closures that resolve the hub's active/warm relays
//   back to the concrete `Arc`.

/// Weak pointer registry from a relay's allocation address to its concrete
/// `relay_routes::ActiveRelay`. `Arc<T>` coerced to `Arc<dyn Trait>` keeps
/// the data pointer, so the hub's trait object finds the concrete relay.
#[derive(Clone, Default)]
struct RelayRegistry {
    entries: Arc<Mutex<HashMap<usize, Weak<RouteRelay>>>>,
}

impl RelayRegistry {
    fn new() -> RelayRegistry {
        RelayRegistry::default()
    }

    fn key_of(relay: &RouteRelay) -> usize {
        relay as *const RouteRelay as usize
    }

    fn register(&self, relay: &Arc<RouteRelay>) {
        let key = Arc::as_ptr(relay) as usize;
        let weak = Arc::downgrade(relay);
        let mut entries = self.entries.lock();
        entries.retain(|_, weak| weak.strong_count() > 0);
        entries.insert(key, weak);
    }

    fn by_key(&self, key: usize) -> Option<Arc<RouteRelay>> {
        let weak = self.entries.lock().get(&key).cloned()?;
        weak.upgrade()
    }

    fn from_hub(&self, relay: &Arc<dyn HubActiveRelay>) -> Option<Arc<RouteRelay>> {
        let key = Arc::as_ptr(relay) as *const () as usize;
        self.by_key(key)
    }
}

impl HubActiveRelay for RouteRelay {
    fn media_id(&self) -> i64 {
        RouteRelay::media_id(self)
    }

    fn name(&self) -> String {
        self.name.clone()
    }

    fn source_token(&self) -> Option<String> {
        RouteRelay::source_token(self)
    }

    fn source_id(&self) -> String {
        RouteRelay::source_id(self)
    }

    fn fetch(&self) -> bool {
        self.fetch
    }

    fn queue_id(&self) -> Option<String> {
        self.queue_id.clone()
    }

    fn is_warm(&self) -> bool {
        self.warm()
    }

    fn live(&self) -> bool {
        RouteRelay::live(self)
    }

    fn known(&self) -> bool {
        RouteRelay::known(self)
    }

    fn failed(&self) -> bool {
        RouteRelay::failed(self)
    }

    fn tracks(&self) -> Vec<RelayTrackSpec> {
        RouteRelay::tracks(self)
    }

    fn cached_bytes(&self) -> u64 {
        RouteRelay::cached_bytes(self)
    }

    fn bytes_from_feed(&self) -> u64 {
        RouteRelay::bytes_from_feed(self)
    }

    fn rate(&self) -> i64 {
        RouteRelay::rate(self)
    }

    fn sample_rate(&self) {
        RouteRelay::sample_rate(self);
    }

    fn need(&self, duration: f64) -> i64 {
        RouteRelay::need(self, duration)
    }

    fn promote(&self, media_id: i64) {
        RouteRelay::promote(self, media_id);
    }

    fn ensure_tracks(&self, tracks: &[RelayTrackSpec]) {
        RouteRelay::ensure_tracks(self, tracks);
    }

    fn set_on_fail(&self, on_fail: Option<FailFn>) {
        if let Some(on_fail) = on_fail {
            RouteRelay::set_on_fail(self, move |reason: String| on_fail(reason));
        }
    }

    fn set_source_token(&self, token: &str) {
        let source_id = RouteRelay::source_id(self);
        RouteRelay::set_source(self, Some(token.to_string()), source_id);
    }

    fn set_source_id(&self, id: &str) {
        let token = RouteRelay::source_token(self);
        RouteRelay::set_source(self, token, id);
    }

    fn dispose(&self) {
        RouteRelay::dispose(self);
    }
}

/// The hub's [`RelayFactory`] backed by `relay_routes::ActiveRelay`
/// (`ActiveRelay.fromMember`, `warmFromMember`, `fetchLink` in Dart).
struct ServerRelayFactory {
    registry: RelayRegistry,
}

impl ServerRelayFactory {
    fn new(registry: RelayRegistry) -> ServerRelayFactory {
        ServerRelayFactory { registry }
    }
}

impl RelayFactory for ServerRelayFactory {
    fn fetch_link(&self, request: RelayFetchRequest) -> Arc<dyn HubActiveRelay> {
        let RelayFetchRequest {
            media_id,
            name,
            url,
            yt_dlp,
            queue_id,
            on_live_changed,
            on_fail,
        } = request;
        let yt_dlp = yt_dlp.map(|resolver| -> Arc<dyn YtDlpResolver> { Arc::new(resolver) });
        let relay = RouteRelay::fetch_link(
            media_id,
            name,
            url,
            yt_dlp,
            queue_id,
            move |_relay: &RouteRelay| on_live_changed(),
            on_fail,
        );
        self.registry.register(&relay);
        relay
    }

    fn member_relay(&self, request: RelayMemberRequest) -> Arc<dyn HubActiveRelay> {
        let RelayMemberRequest {
            media_id,
            name,
            source_token,
            source_id,
            tracks,
            queue_id,
            warm,
            on_live_changed,
        } = request;
        let callback = move |_relay: &RouteRelay| on_live_changed();
        let relay = if warm {
            RouteRelay::warm_from_member(
                queue_id.unwrap_or_default(),
                name,
                source_token,
                source_id,
                callback,
            )
        } else {
            RouteRelay::from_member(
                media_id,
                name,
                source_token.unwrap_or_default(),
                tracks,
                source_id,
                callback,
            )
        };
        self.registry.register(&relay);
        relay
    }
}

/// Construction options for [`SyncServer`], mirroring the Dart constructor's
/// named arguments (every field has its default; [`SyncServer::new`] takes
/// the defaults).
#[derive(Default)]
pub struct SyncServerOptions {
    /// Replaces the server's own yt-dlp instance (tests).
    pub yt_dlp: Option<YtDlp>,
    /// Listen on `127.0.0.1` only (the hosting app's own server until it
    /// shares it), not on every IPv4 interface.
    pub loopback_only: bool,
    /// Folder of the session log (`session-YYYY-MM-DD.log`); `None`: none.
    pub log_dir: Option<String>,
    /// Clock for the engine (tests step silence/grace/joiner limits); `None`
    /// is the system clock.
    pub clock: Option<SyncClock>,
    /// Liveness limits for the engine.
    pub liveness: Liveness,
}

/// Counts the live `/sync` socket tasks so `stop` can wait for their close
/// frames to be written before returning (axum's upgraded sockets are
/// detached from the HTTP listener's graceful-shutdown wait).
#[derive(Clone, Default)]
struct SyncTasks {
    active: Arc<AtomicUsize>,
}

impl SyncTasks {
    fn new() -> SyncTasks {
        SyncTasks::default()
    }

    fn track(&self) -> SyncTaskGuard {
        self.active.fetch_add(1, Ordering::SeqCst);
        SyncTaskGuard {
            active: Arc::clone(&self.active),
        }
    }

    async fn wait_idle(&self, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        while self.active.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

struct SyncTaskGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for SyncTaskGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct SharePermit(std::sync::Weak<()>);

/// One spawned axum listener and the pieces needed to shut it down.
struct ListenerTask {
    // Only the shared listener issues permits to pending handshakes.
    permit: Option<Arc<()>>,
    port: u16,
    stop: Option<oneshot::Sender<()>>,
    join: JoinHandle<()>,
}

/// The server (one per app / dedicated binary).
pub struct SyncServer {
    pub config: AppConfig,
    /// The hub both listeners and every route share.
    pub hub: SharedHub,
    /// Listen on `127.0.0.1` only, not every IPv4 interface.
    pub loopback_only: bool,
    /// The session log's folder; `None`: none.
    pub log_dir: Option<String>,
    log: Logger,
    /// The current [`SessionLog`], shared with the diagnostics routes.
    session_log: Arc<RwLock<Option<Arc<SessionLog>>>>,
    /// The main listener while running.
    server: Option<ListenerTask>,
    /// The share listener while shared.
    shared: Option<ListenerTask>,
    heartbeat: Option<JoinHandle<()>>,
    /// The mounted router while running, cloned for the share listener.
    router: Option<Router>,
    /// Weak map from the hub's relay objects to the concrete
    /// `relay_routes::ActiveRelay` instances serving them.
    relay_registry: RelayRegistry,
    /// Live `/sync` socket tasks (`stop` waits for them to finish closing).
    sync_tasks: SyncTasks,
    /// Broadcast to every `/sync` socket task on stop (`true`: close now).
    shutdown: Option<watch::Sender<bool>>,
}

impl SyncServer {
    /// A server with the default options.
    #[must_use]
    pub fn new(config: AppConfig) -> Self {
        SyncServer::with_options(config, SyncServerOptions::default())
    }

    /// A server with explicit options (Dart's named constructor arguments).
    #[must_use]
    pub fn with_options(config: AppConfig, options: SyncServerOptions) -> Self {
        let engine = SyncEngine::with_clock_and_liveness(
            options.clock.unwrap_or_else(system_clock),
            options.liveness,
        );
        let yt_dlp = options.yt_dlp.unwrap_or_else(|| {
            YtDlp::with_options(
                server_yt_dlp_dir(&config.yt_dlp_dir),
                config.yt_dlp,
                Duration::from_secs(24 * 60 * 60),
            )
        });
        let relay_registry = RelayRegistry::new();
        let relay_factory: Arc<dyn RelayFactory> =
            Arc::new(ServerRelayFactory::new(relay_registry.clone()));
        let mut hub_options = ServerHubOptions::new()
            .with_engine(engine)
            .with_host_key(config.host_key.clone())
            .with_yt_dlp(yt_dlp)
            .with_relay_factory(relay_factory);
        hub_options.anime_flow = config.anime_flow.clone();
        if let Some(jellyfin) = &config.jellyfin {
            hub_options = hub_options.with_jellyfin(jellyfin.clone());
        }
        let hub = Arc::new(Mutex::new(ServerHub::with_options(
            SessionMap::new(),
            config.secret.clone(),
            hub_options,
        )));
        SyncServer {
            config,
            hub,
            loopback_only: options.loopback_only,
            log_dir: options.log_dir,
            log: create_logger("sync_server"),
            session_log: Arc::new(RwLock::new(None)),
            server: None,
            shared: None,
            heartbeat: None,
            router: None,
            relay_registry,
            sync_tasks: SyncTasks::new(),
            shutdown: None,
        }
    }

    /// Whether the main listener is up.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.server.is_some()
    }

    /// The main listener's port; the configured port when not running (the
    /// Dart `_server?.port ?? config.port` getter).
    #[must_use]
    pub fn bound_port(&self) -> u16 {
        self.server
            .as_ref()
            .map_or(self.config.port, |listener| listener.port)
    }

    /// The port friends dial while shared; `None` when not shared.
    #[must_use]
    pub fn shared_port(&self) -> Option<u16> {
        self.shared.as_ref().map(|listener| listener.port)
    }

    /// The session log while running with a `log_dir`.
    #[must_use]
    pub fn session_log(&self) -> Option<SessionLog> {
        self.session_log.read().as_ref().map(|log| (**log).clone())
    }

    /// The hosted media in the default session (`server.session.media` for
    /// `serve`'s file control message); a snapshot.
    #[must_use]
    pub fn session_media(&self) -> Option<SessionMedia> {
        self.hub.lock().session().media.clone()
    }

    /// Makes a local file the hosted one (`setLocalFile`): `false` when
    /// `path` is not a file (Dart `File.exists()` is false for folders too).
    /// Sets the session media and the engine's `HelloMedia` with duration 0
    /// and `mediaId` 1, as in Dart; the caller puts it up with a `swap`.
    pub async fn set_local_file(&mut self, path: impl AsRef<Path>) -> bool {
        let path = path.as_ref();
        if !path.is_file() {
            return false;
        }
        let Ok(metadata) = std::fs::metadata(path) else {
            return false;
        };
        let name = path_file_name(path);
        let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
        let mut hub = self.hub.lock();
        set_hosted_file(&mut hub, &name, size, path.to_path_buf());
        true
    }

    /// Starts the main listener (idempotent while already running).
    ///
    /// Order matches Dart: media file setup, warnings, session log creation,
    /// Jellyfin `ServerId` lookup, then the bind, router and 1 s heartbeat;
    /// logs `server "<name>" listening on <port>` last.
    pub async fn start(&mut self) -> Result<(), ServerError> {
        if self.server.is_some() {
            return Ok(());
        }

        if !self.config.media_path.is_empty() {
            let path = PathBuf::from(&self.config.media_path);
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    let name = path_file_name(&path);
                    let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
                    let mut hub = self.hub.lock();
                    set_hosted_file(&mut hub, &name, size, path);
                }
                _ => self
                    .log
                    .warning(format!("media file not found: {}", self.config.media_path)),
            }
        }
        if self.config.secret.is_empty() {
            self.log
                .warning("no password set: open server, anyone who can reach it can join");
        }
        if let Some(dir) = self.log_dir.clone() {
            let already_open = self.session_log.read().is_some();
            if !already_open {
                match SessionLog::open(dir.as_str()) {
                    Ok(log) => {
                        let log = Arc::new(log);
                        log.capture_own();
                        *self.session_log.write() = Some(log);
                    }
                    Err(error) => self
                        .log
                        .warning(format!("no session log: cannot write {dir} ({error})")),
                }
            }
        }
        self.resolve_jellyfin_server_id().await;

        let address = SocketAddr::from((
            if self.loopback_only {
                Ipv4Addr::LOCALHOST
            } else {
                Ipv4Addr::UNSPECIFIED
            },
            self.config.port,
        ));
        let listener = TcpListener::bind(address)
            .await
            .map_err(ServerError::from)?;
        let port = listener.local_addr().map_err(ServerError::from)?.port();
        let started_at = Utc::now();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let router = self.build_router(port, started_at, shutdown_rx);
        self.router = Some(router.clone());
        self.shutdown = Some(shutdown_tx);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            // Avoid delaying consecutive small room frames (chat then feed).
            let listener = listener.tap_io(|tcp| {
                let _ = tcp.set_nodelay(true);
            });
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.await;
                })
                .await;
        });
        self.server = Some(ListenerTask {
            permit: None,
            port,
            stop: Some(stop_tx),
            join,
        });
        self.heartbeat = Some(tokio::spawn(run_heartbeat(
            Arc::clone(&self.hub),
            Arc::clone(&self.session_log),
        )));
        self.log.info(format!(
            "server \"{}\" listening on {port}",
            self.config.name
        ));
        Ok(())
    }

    /// A configured credential without a `serverId` gets it from
    /// `/System/Info/Public` (unauthenticated). On failure that login stays
    /// unused; logins with the same `serverId` are deduplicated (the first
    /// wins), matching `_resolveJellyfinServerId`.
    async fn resolve_jellyfin_server_id(&self) {
        let logins = { self.hub.lock().jellyfin_logins.clone() };
        let mut resolved: Vec<JellyfinCredential> = Vec::new();
        for credential in logins {
            let mut current = credential;
            if current.server_id.is_empty() {
                let client = JellyfinClient::new(current.base_url.clone(), current.client_info());
                match tokio::time::timeout(Duration::from_secs(10), client.public_info()).await {
                    Ok(Ok(info)) => {
                        current = current.with_server_id(info.id);
                    }
                    Ok(Err(error)) => {
                        self.log.warning(format!(
                            "jellyfin relay off for {}: server id lookup failed: {error}",
                            current.base_url
                        ));
                    }
                    Err(_) => {
                        self.log.warning(format!(
                            "jellyfin relay off for {}: server id lookup failed: TimeoutException after 0:00:10.000000: Future not completed",
                            current.base_url
                        ));
                    }
                }
                client.close();
            }
            if !current.server_id.is_empty()
                && !resolved
                    .iter()
                    .any(|login| login.server_id == current.server_id)
            {
                resolved.push(current.clone());
                self.log.info(format!(
                    "jellyfin relay on for server {}",
                    current.server_id
                ));
            }
        }
        self.hub.lock().jellyfin_logins = resolved;
    }

    fn apply_share_settings(&self, secret: &str, jellyfin: Option<Vec<JellyfinCredential>>) {
        let mut hub = self.hub.lock();
        hub.session_mut().secret = secret.to_string();
        if let Some(logins) = jellyfin {
            hub.jellyfin_logins = logins;
        }
    }

    /// Opens the running server to the network: a second listener on every
    /// IPv4 interface at `port` (`0`: a free one), the password `secret`
    /// (`""`: open) and the Jellyfin logins `jellyfin` (`None` keeps the
    /// current ones). Members already in on the first listener stay
    /// connected; nothing restarts. Shared already: the listener moves to
    /// `port` when it differs (the old one closes first; a bind failure
    /// leaves nothing shared and the password unchanged, as in Dart).
    /// Returns the bound port; `Err` when not running or binding fails.
    pub async fn share(
        &mut self,
        port: u16,
        secret: impl Into<String>,
        jellyfin: Option<Vec<JellyfinCredential>>,
    ) -> Result<u16, ServerError> {
        let secret = secret.into();
        if self.server.is_none() {
            return Err(ServerError::NotRunning);
        }
        if let Some(was) = self.shared.take() {
            if port == 0 || port == was.port {
                let bound = was.port;
                self.shared = Some(was);
                self.apply_share_settings(&secret, jellyfin);
                self.resolve_jellyfin_server_id().await;
                return Ok(bound);
            }
            shutdown_listener(was).await;
        }

        let address = SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
        let listener = TcpListener::bind(address)
            .await
            .map_err(ServerError::from)?;
        let bound = listener.local_addr().map_err(ServerError::from)?.port();
        let Some(router) = self.router.clone() else {
            return Err(ServerError::NotRunning);
        };
        // Publish the policy before the first request can reach the router.
        self.apply_share_settings(&secret, jellyfin);
        let permit = Arc::new(());
        let router = router.layer(axum::Extension(SharePermit(Arc::downgrade(&permit))));
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            // Avoid delaying consecutive small room frames (chat then feed).
            let listener = listener.tap_io(|tcp| {
                let _ = tcp.set_nodelay(true);
            });
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.await;
                })
                .await;
        });
        self.shared = Some(ListenerTask {
            permit: Some(permit),
            port: bound,
            stop: Some(stop_tx),
            join,
        });
        self.resolve_jellyfin_server_id().await;
        if secret.is_empty() {
            self.log.warning(format!(
                "shared without a password: anyone who can reach port {bound} can join"
            ));
        }
        self.log.info(format!(
            "server \"{}\" shared on port {bound}",
            self.config.name
        ));
        Ok(bound)
    }

    /// Closes the network listener `share` opened: everyone but the host
    /// leaves at once (feed `leave` reason `closed`, socket close code
    /// 4016), the password goes back to none; the host's member, the media
    /// and Up next stay as they are. No-op while not shared.
    pub async fn unshare(&mut self) {
        let Some(mut listener) = self.shared.take() else {
            return;
        };
        let left = {
            let mut hub = self.hub.lock();
            // Serialize revocation with hello, including sockets upgraded
            // before unshare that have not yet sent their first frame.
            listener.permit = None;
            hub.close_guests()
        };
        // Let the socket tasks write the 4016 close frames before the
        // listener goes away.
        tokio::task::yield_now().await;
        shutdown_listener(listener).await;
        self.hub.lock().session_mut().secret.clear();
        let tail = if left == 0 {
            String::new()
        } else {
            format!(" ({left} left)")
        };
        self.log.info(format!(
            "server \"{}\" no longer shared{tail}",
            self.config.name
        ));
    }

    /// Stops the server: closes the share listener, cancels the heartbeat,
    /// drops relays, closes every `/sync` socket, shuts the main listener
    /// down, logs `server "<name>" stopped` and closes the session log.
    pub async fn stop(&mut self) {
        if self.server.is_none() {
            return;
        }
        if let Some(shared) = self.shared.take() {
            shutdown_listener(shared).await;
        }
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
            let _ = heartbeat.await;
        }
        {
            let mut hub = self.hub.lock();
            hub.drop_relays();
            hub.close_all_sockets();
        }
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(true);
        }
        if let Some(server) = self.server.take() {
            shutdown_listener(server).await;
        }
        self.sync_tasks.wait_idle(Duration::from_secs(1)).await;
        self.router = None;
        self.log
            .info(format!("server \"{}\" stopped", self.config.name));
        let log = self.session_log.write().take();
        if let Some(log) = log {
            log.close();
        }
    }

    /// Builds the router with every route Dart's `_mountRoutes` mounts.
    fn build_router(
        &self,
        bound_port: u16,
        started_at: DateTime<Utc>,
        shutdown: watch::Receiver<bool>,
    ) -> Router {
        let requests = Arc::new(MediaRequestLog::new());
        let log_hub = Arc::clone(&self.hub);
        let log_request: Arc<dyn Fn(&str, &MediaLog) + Send + Sync> =
            Arc::new(move |token: &str, log: &MediaLog| {
                let who = log_hub.lock().who(token);
                requests.call(&who, log);
            });

        let health_hub = Arc::clone(&self.hub);
        let health_name = self.config.name.clone();
        let mut router = Router::new().route(
            "/health",
            get(move || {
                let hub = Arc::clone(&health_hub);
                let name = health_name.clone();
                async move {
                    let body = {
                        let hub = hub.lock();
                        health_json(&hub, &name, Some(started_at), Utc::now())
                    };
                    Json(body)
                }
            }),
        );

        let sessions: Arc<dyn MediaSessions> = self.hub.clone();
        router = router.merge(session_media_router(sessions, Some(log_request.clone())));

        // /r/...: the relay routes read relays through closures that resolve
        // the hub's active/warm trait objects to the concrete
        // relay_routes::ActiveRelay allocations (see RelayRegistry).
        let gate_hub = Arc::clone(&self.hub);
        let add_hub = Arc::clone(&self.hub);
        let relay_sessions: Arc<dyn RelaySessions> = Arc::new(RelaySessionsAdapter::new(
            move |sid: &str, token: &str| gate_hub.lock().session_gate(sid, Some(token)),
            move |sid: &str, token: &str, n: u64| {
                let mut hub = add_hub.lock();
                if let Some(session) = hub.sessions.get_mut(sid) {
                    session.add_bytes(Some(token), i64::try_from(n).unwrap_or(i64::MAX));
                }
            },
        ));
        let relay_at_registry = self.relay_registry.clone();
        let relay_at_hub = Arc::clone(&self.hub);
        let relay_at = move |key: &str| -> Option<Arc<RouteRelay>> {
            let relay = { relay_at_hub.lock().relay_at(key)? };
            relay_at_registry.from_hub(&relay)
        };
        let source_registry = self.relay_registry.clone();
        let source_hub = Arc::clone(&self.hub);
        let source_of = move |token: &str, queue_id: Option<&str>| -> Option<Arc<RouteRelay>> {
            let relay = {
                let mut hub = source_hub.lock();
                hub.source_of(token, queue_id)?
            };
            source_registry.from_hub(&relay)
        };
        let other_registry = self.relay_registry.clone();
        let other_hub = Arc::clone(&self.hub);
        let on_other_media = move |relay: &RouteRelay| {
            if let Some(concrete) = other_registry.by_key(RelayRegistry::key_of(relay)) {
                let hub_relay: Arc<dyn HubActiveRelay> = concrete;
                let mut hub = other_hub.lock();
                hub.relay_other_media(hub_relay);
            }
        };
        let relay_log = Arc::clone(&log_request);
        let on_relay_log = move |token: &str, log: MediaLog| {
            relay_log(token, &log);
        };
        let relay_routes = RelayRoutes::new(relay_sessions, relay_at, source_of)
            .with_on_other_media(on_other_media)
            .with_on_log(on_relay_log);
        router = relay_routes.add_to(router);

        router = router.merge(picture_router(picture_endpoints(&self.hub)));

        let diag_hub: Arc<dyn DiagHub> = self.hub.clone();
        let log_slot = Arc::clone(&self.session_log);
        let log_source: DiagLogSource = Arc::new(move || log_slot.read().as_ref().cloned());
        router = router.merge(mount_session_log_routes(diag_hub, log_source));

        let jellyfin = JellyfinRelay::new(
            jellyfin_session_lookup(&self.hub),
            jellyfin_credential_lookup(&self.hub),
        )
        .with_next(jellyfin_next_ref(&self.hub))
        .with_on_log(log_request.clone());
        router = router.merge(jellyfin_relay_router(Arc::new(jellyfin)));

        let urls = sync_url_builders(&self.config.advertise_host, bound_port);
        let ping_interval = self.hub.lock().engine.liveness.ping_interval;
        router = router.merge(sync_router(
            Arc::clone(&self.hub),
            urls,
            ping_interval,
            self.sync_tasks.clone(),
            shutdown,
        ));

        let router = router.fallback(|| async { (StatusCode::NOT_FOUND, "not found") });
        apply_close_when_asked(router)
    }
}

impl Drop for SyncServer {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(true);
        }
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
        }
        if let Some(shared) = self.shared.take() {
            abort_listener(shared);
        }
        if let Some(server) = self.server.take() {
            abort_listener(server);
        }
        {
            let mut hub = self.hub.lock();
            hub.drop_relays();
            hub.close_all_sockets();
        }
        let log = self.session_log.write().take();
        if let Some(log) = log {
            log.close();
        }
    }
}

/// Shuts a listener down gracefully (signal + wait, then abort as a last
/// resort so a wedged connection can never keep the port or `stop` alive).
async fn shutdown_listener(task: ListenerTask) {
    let ListenerTask { stop, mut join, .. } = task;
    if let Some(stop) = stop {
        let _ = stop.send(());
    }
    if tokio::time::timeout(Duration::from_secs(2), &mut join)
        .await
        .is_err()
    {
        join.abort();
        let _ = join.await;
    }
}

fn abort_listener(task: ListenerTask) {
    let ListenerTask { stop, join, .. } = task;
    if let Some(stop) = stop {
        let _ = stop.send(());
    }
    join.abort();
}

/// The 1 s heartbeat (`Timer.periodic`): hub sweep/broadcast, then the
/// session log flush.
async fn run_heartbeat(hub: SharedHub, session_log: Arc<RwLock<Option<Arc<SessionLog>>>>) {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker.tick().await;
    let mut flushing: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        ticker.tick().await;
        {
            let mut hub = hub.lock();
            hub.heartbeat();
        }
        let log = session_log.read().as_ref().cloned();
        // Keep sweeping the room during slow disk writes. One pending
        // flush is enough because the next drain includes all due records.
        if let Some(log) = log
            && flushing.as_ref().is_none_or(|task| task.is_finished())
        {
            flushing = Some(tokio::task::spawn_blocking(move || log.flush()));
        }
    }
}

/// `serverDataDir(name)` in Dart, with the environment and executable
/// location passed in for tests: `$STATE_DIRECTORY/<name>` (systemd, first
/// entry of the colon list), else next to the binary when writable (probed
/// with `.writable`), else `~/.cache/watch-together/<name>`.
fn server_data_dir_from(
    name: &str,
    state_dir: Option<&str>,
    exe_dir: Option<&Path>,
    home: Option<&str>,
) -> String {
    let state = state_dir.unwrap_or("").split(':').next().unwrap_or("");
    if !state.is_empty() {
        return Path::new(state).join(name).to_string_lossy().into_owned();
    }
    if let Some(dir) = exe_dir.map(|dir| dir.join(name)) {
        if std::fs::create_dir_all(&dir).is_ok() {
            let probe = dir.join(".writable");
            if std::fs::write(&probe, "").is_ok() && std::fs::remove_file(&probe).is_ok() {
                return dir.to_string_lossy().into_owned();
            }
        }
    }
    Path::new(home.unwrap_or("."))
        .join(".cache")
        .join("watch-together")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// A writable folder `name` for the server's own files: `$STATE_DIRECTORY`
/// (systemd), else next to the binary when writable, else
/// `~/.cache/watch-together/<name>` (`serverDataDir` in Dart).
#[must_use]
pub fn server_data_dir(name: &str) -> String {
    let state_dir = std::env::var("STATE_DIRECTORY").ok();
    let home = std::env::var("HOME")
        .ok()
        .or_else(|| std::env::var("USERPROFILE").ok());
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    // Dart skips the binary-folder probe while running under `dart run`
    // (the SDK VM); the Rust port has no such launcher to detect.
    server_data_dir_from(
        name,
        state_dir.as_deref(),
        exe_dir.as_deref(),
        home.as_deref(),
    )
}

/// The server's yt-dlp folder: `configured` when non-empty, else
/// [`server_data_dir`]"yt-dlp" (`serverYtDlpDir` in Dart).
#[must_use]
pub fn server_yt_dlp_dir(configured: &str) -> String {
    if configured.is_empty() {
        server_data_dir("yt-dlp")
    } else {
        configured.to_string()
    }
}

fn path_file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Sets `session.media` + `engine.media` for a hosted file, exactly as
/// Dart's `start` media setup and `setLocalFile` do (duration 0, media id 1).
fn set_hosted_file(hub: &mut ServerHub, name: &str, size: i64, path: PathBuf) {
    hub.session_mut().media = Some(SessionMedia {
        name: name.to_string(),
        size,
        duration: 0.0,
        url: None,
        file: Some(path),
        jellyfin: None,
        media_id: 1,
    });
    hub.engine.media = Some(HelloMedia::new(name, size, 0.0));
}

/// The exact `/health` JSON body (PROTOCOL.md "Transport"): `ok`, `name`,
/// `proto` (= `protoMax`), `protoMin`, `protoMax`, `version`, `tls`
/// (always false), `viewers`, `bytesServed`, `uptimeSecs`. No media name or
/// member names. Exposed for tests; the route uses it under the hub lock.
#[must_use]
pub fn health_json(
    hub: &ServerHub,
    name: &str,
    started_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Value {
    let session = hub.sessions.get(SESSION_ID);
    let viewers = session.map_or(0, |session| session.tokens.len() as i64);
    let bytes_served = session.map_or(0, |session| session.total_bytes_served());
    let uptime = started_at.map_or(0, |start| now.signed_duration_since(start).num_seconds());
    json!({
        "ok": true,
        "name": name,
        "proto": RelayConstants::PROTO_MAX,
        "protoMin": RelayConstants::PROTO_MIN,
        "protoMax": RelayConstants::PROTO_MAX,
        "version": APP_VERSION,
        "tls": false,
        "viewers": viewers,
        "bytesServed": bytes_served,
        "uptimeSecs": uptime,
    })
}

/// `authority(dialledHost)` from Dart: the configured `advertiseHost` wins
/// (with the bound port appended); otherwise echo the host the client
/// dialled.
#[must_use]
pub fn sync_authority(advertise_host: &str, bound_port: u16, dialled_host: &str) -> String {
    if advertise_host.is_empty() {
        dialled_host.to_string()
    } else {
        format!("{advertise_host}:{bound_port}")
    }
}

/// The three `welcome` URL builders passed to the `/sync` route: `/m`, `/j`
/// and `/r`, with `http://<authority>` origins (the exact shapes of
/// `sync_server.dart`'s `urlBuilder`, `relayUrlBuilder` and
/// `relayMediaUrlBuilder`).
#[must_use]
pub fn sync_url_builders(advertise_host: &str, bound_port: u16) -> SyncUrlBuilders {
    let advertise_host = advertise_host.to_string();
    let authority: Arc<dyn Fn(&str) -> String + Send + Sync> =
        Arc::new(move |dialled: &str| sync_authority(&advertise_host, bound_port, dialled));
    SyncUrlBuilders::new()
        .with_media_url({
            let authority = Arc::clone(&authority);
            move |sid: &str, token: &str, media: &SessionMedia, dialled_host: &str| {
                let origin = format!("http://{}", authority(dialled_host));
                media_url(&origin, sid, token, &media.name)
            }
        })
        .with_relay_url({
            let authority = Arc::clone(&authority);
            move |sid: &str, token: &str, item_id: &str, dialled_host: &str| {
                let origin = format!("http://{}", authority(dialled_host));
                jellyfin_relay_url(&origin, sid, token, item_id)
            }
        })
        .with_relay_media_url({
            let authority = Arc::clone(&authority);
            move |sid: &str,
                  token: &str,
                  key: &str,
                  name: &str,
                  tracks: &[RelayTrackSpec],
                  dialled_host: &str| {
                let origin = format!("http://{}", authority(dialled_host));
                relay_media_url(&origin, sid, token, key, name, tracks)
            }
        })
}

/// The host the client dialled, from the `Host` header (or an absolute-form
/// request URI): what Dart's `req.url` reconstructs as `host[:port]`, with
/// IPv6 literals bracketed. The sync route passes it to the URL builders.
#[must_use]
pub fn dialled_host(headers: &HeaderMap, uri: &Uri) -> String {
    let raw = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            uri.authority()
                .map(|authority| authority.as_str().to_string())
        })
        .unwrap_or_default();
    normalize_dialled_host(&raw)
}

fn normalize_dialled_host(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = &rest[..end];
            let after = &rest[end + 1..];
            if let Some(port) = after.strip_prefix(':').filter(|port| !port.is_empty()) {
                return format!("[{host}]:{port}");
            }
            return format!("[{host}]");
        }
    }
    if trimmed.matches(':').count() > 1 {
        // Unbracketed IPv6 literal: Dart brackets a host containing `:`.
        format!("[{trimmed}]")
    } else {
        trimmed.to_string()
    }
}

/// The `/sync` WebSocket route: upgrades and bridges the socket to
/// [`handlers`] (hello/welcome and every client frame), with a
/// per-connection [`SyncRouteOptions`] carrying the dialled host and the
/// URL builders.
fn sync_router(
    hub: SharedHub,
    builders: SyncUrlBuilders,
    ping_interval: Duration,
    sync_tasks: SyncTasks,
    shutdown: watch::Receiver<bool>,
) -> Router {
    Router::new().route(
        "/sync",
        get(
            move |headers: HeaderMap,
                  uri: Uri,
                  permit: Option<axum::Extension<SharePermit>>,
                  ws: WebSocketUpgrade| {
                let hub = Arc::clone(&hub);
                let builders = builders.clone();
                let sync_tasks = sync_tasks.clone();
                let shutdown = shutdown.clone();
                async move {
                    let options =
                        SyncRouteOptions::new(dialled_host(&headers, &uri)).with_urls(builders);
                    // A hello can include a base64-encoded 4 MiB avatar.
                    ws.max_frame_size(MAX_SYNC_BYTES)
                        .max_message_size(MAX_SYNC_BYTES)
                        .on_upgrade(move |socket| {
                            run_sync_socket(
                                socket,
                                hub,
                                options,
                                ping_interval,
                                sync_tasks,
                                shutdown,
                                permit.map(|p| p.0),
                            )
                        })
                }
            },
        ),
    )
}

const MAX_SYNC_BYTES: usize = 8 << 20;

/// One upgraded `/sync` socket dispatches text directly to the hub,
/// drains the bounded outbox into the WebSocket sink,
/// sends the server's 5 s ping; closes cleanly on either side's close or the
/// server's stop signal.
async fn run_sync_socket(
    socket: WebSocket,
    hub: SharedHub,
    options: SyncRouteOptions,
    ping_interval: Duration,
    sync_tasks: SyncTasks,
    mut shutdown: watch::Receiver<bool>,
    permit: Option<SharePermit>,
) {
    let _task = sync_tasks.track();
    let channel = ChannelSocket::default();
    let socket_handle: SocketHandle = Arc::new(channel.clone());
    let mut state = None;
    let mut reading = true;
    let hello = tokio::time::sleep(handlers::HELLO_TIMEOUT);
    tokio::pin!(hello);
    let (mut sink, mut stream) = socket.split();
    let mut ping = if ping_interval.is_zero() {
        None
    } else {
        let mut ticker = tokio::time::interval(ping_interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ticker.tick().await;
        Some(ticker)
    };

    loop {
        // Never buffer a second queue of incoming frames or hold the room
        // lock across a socket write. Refusals still drain error then close.
        let message = tokio::select! {
            _ = &mut hello, if reading && state.is_none() => WsMessage::Close(None),
            frame = stream.next(), if reading => {
                match frame {
                    Some(Ok(WsMessage::Text(text))) => {
                        if let Some(state) = &mut state {
                            let mut hub = hub.lock();
                            handlers::handle_sync_text(&mut hub, state, &socket_handle, text.as_str());
                        } else {
                            // Decode before taking the shared room lock. Recheck the
                            // listener permit under the lock before admitting anyone.
                            let parsed = handlers::parse_hello(&socket_handle, text.as_str());
                            let mut hub = hub.lock();
                            if permit.as_ref().is_some_and(|p| p.0.upgrade().is_none()) {
                                break;
                            }
                            let outcome = match parsed {
                                Ok(hello) => handlers::accept_parsed_hello(&mut hub, &socket_handle, hello, &options),
                                Err(outcome) => outcome,
                            };
                            match outcome {
                                HandshakeOutcome::Welcomed(result) => state = Some(result.state),
                                HandshakeOutcome::Refused { .. } => reading = false,
                                HandshakeOutcome::Closed => break,
                            }
                        }
                    }
                    Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
                continue;
            }
            command = channel.recv() => match command {
                SocketCommand::Text(text, _) => WsMessage::Text(text),
                SocketCommand::Close { code, reason } => WsMessage::Close(Some(CloseFrame {
                    code,
                    reason: Utf8Bytes::from(reason),
                })),
                SocketCommand::TryClose => WsMessage::Close(Some(CloseFrame {
                    code: 1000,
                    reason: Utf8Bytes::from_static(""),
                })),
            },
            _ = ping_tick(&mut ping) => WsMessage::Ping(bytes::Bytes::new()),
            _ = shutdown_requested(&mut shutdown) => WsMessage::Close(None),
        };
        let closing = matches!(message, WsMessage::Close(_));
        let sent = tokio::time::timeout(Duration::from_secs(5), sink.send(message)).await;
        if closing || !matches!(sent, Ok(Ok(()))) {
            break;
        }
    }

    channel.mark_closed();
    if let Some(state) = state {
        handlers::connection_closed(&mut hub.lock(), &state, &socket_handle);
    }
}

async fn ping_tick(ping: &mut Option<tokio::time::Interval>) {
    match ping {
        Some(ticker) => {
            let _ = ticker.tick().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn shutdown_requested(shutdown: &mut watch::Receiver<bool>) -> bool {
    match shutdown.changed().await {
        Ok(()) => *shutdown.borrow(),
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::ServerHubOptions;

    fn temp_dir() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn data_dir_prefers_state_directory_then_exe_then_cache() {
        assert_eq!(
            server_data_dir_from(
                "yt-dlp",
                Some("/var/lib/starsync:/tmp/x"),
                None,
                Some("/home/u")
            ),
            "/var/lib/starsync/yt-dlp"
        );
        // Empty / leading-colon STATE_DIRECTORY falls through.
        let dir = temp_dir();
        assert_eq!(
            server_data_dir_from("logs", Some(":"), Some(dir.path()), Some("/home/u")),
            dir.path().join("logs").to_string_lossy()
        );
        assert!(dir.path().join("logs").is_dir());
        assert!(!dir.path().join("logs").join(".writable").exists());
        // The exe folder is a file: cannot create the data folder there.
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, "").expect("write");
        assert_eq!(
            server_data_dir_from("yt-dlp", None, Some(&file), Some("/home/u")),
            "/home/u/.cache/watch-together/yt-dlp"
        );
        assert_eq!(
            server_data_dir_from("logs", None, None, None),
            "./.cache/watch-together/logs"
        );
    }

    #[test]
    fn yt_dlp_dir_prefers_configured() {
        assert_eq!(server_yt_dlp_dir("/srv/yt"), "/srv/yt");
    }

    #[test]
    fn authority_uses_advertise_host_or_dialled_host() {
        assert_eq!(
            sync_authority("203.0.113.7", 8080, "192.168.1.2:8080"),
            "203.0.113.7:8080"
        );
        assert_eq!(
            sync_authority("", 8080, "192.168.1.2:8080"),
            "192.168.1.2:8080"
        );
    }

    #[test]
    fn url_builders_match_dart_shapes() {
        let media = SessionMedia {
            name: "a b.mkv".to_string(),
            size: 10,
            duration: 0.0,
            url: None,
            file: None,
            jellyfin: None,
            media_id: 1,
        };
        let builders = sync_url_builders("", 8080);
        let media_url_builder = builders.media_url.as_ref().expect("media builder");
        assert_eq!(
            media_url_builder("default", "tok", &media, "127.0.0.1:9"),
            "http://127.0.0.1:9/m/default/tok/a%20b.mkv"
        );
        let relay_url_builder = builders.relay_url.as_ref().expect("relay builder");
        assert_eq!(
            relay_url_builder("default", "tok", "item 1", "127.0.0.1:9"),
            "http://127.0.0.1:9/j/default/tok/item%201"
        );
        let relay_media_builder = builders
            .relay_media_url
            .as_ref()
            .expect("relay media builder");
        assert_eq!(
            relay_media_builder("default", "tok", "3", "a/b c", &[], "127.0.0.1:9"),
            "http://127.0.0.1:9/r/default/tok/3/a_b%20c"
        );
        // advertiseHost replaces the dialled host and gets the bound port.
        let builders = sync_url_builders("203.0.113.7", 8080);
        let media_url_builder = builders.media_url.as_ref().expect("media builder");
        assert_eq!(
            media_url_builder("default", "tok", &media, "127.0.0.1:9"),
            "http://203.0.113.7:8080/m/default/tok/a%20b.mkv"
        );
    }

    #[test]
    fn dialled_host_normalizes_ipv4_and_ipv6() {
        assert_eq!(normalize_dialled_host("127.0.0.1:8080"), "127.0.0.1:8080");
        assert_eq!(normalize_dialled_host("example.com"), "example.com");
        assert_eq!(normalize_dialled_host("[::1]:8080"), "[::1]:8080");
        assert_eq!(normalize_dialled_host("[::1]"), "[::1]");
        assert_eq!(normalize_dialled_host("::1"), "[::1]");
    }

    #[test]
    fn health_json_has_exact_fields_and_counts() {
        let mut hub = ServerHub::with_options(
            crate::hub::SessionMap::new(),
            "shh",
            ServerHubOptions::default(),
        );
        let start = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("parse")
            .with_timezone(&Utc);
        let now = start + chrono::Duration::seconds(42);
        let body = health_json(&hub, "test", Some(start), now);
        let object = body.as_object().expect("object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "bytesServed",
                "name",
                "ok",
                "proto",
                "protoMax",
                "protoMin",
                "tls",
                "uptimeSecs",
                "version",
                "viewers"
            ]
        );
        assert_eq!(body["ok"], Value::Bool(true));
        assert_eq!(body["name"], "test");
        assert_eq!(body["proto"], RelayConstants::PROTO_MAX);
        assert_eq!(body["protoMin"], RelayConstants::PROTO_MIN);
        assert_eq!(body["protoMax"], RelayConstants::PROTO_MAX);
        assert_eq!(body["version"], APP_VERSION);
        assert_eq!(body["tls"], Value::Bool(false));
        assert_eq!(body["viewers"], 0);
        assert_eq!(body["bytesServed"], 0);
        assert_eq!(body["uptimeSecs"], 42);

        let token = hub.session_mut().issue_token("alice", "").expect("token");
        hub.session_mut().add_bytes(Some(&token), 100);
        let body = health_json(&hub, "test", None, now);
        assert_eq!(body["viewers"], 1);
        assert_eq!(body["bytesServed"], 100);
        assert_eq!(body["uptimeSecs"], 0);
    }

    #[test]
    fn hosted_file_setup_matches_dart() {
        let mut hub = ServerHub::with_options(
            crate::hub::SessionMap::new(),
            "",
            ServerHubOptions::default(),
        );
        set_hosted_file(&mut hub, "ep 2.mkv", 1000, PathBuf::from("/tmp/ep 2.mkv"));
        let media = hub.session().media.as_ref().expect("session media");
        assert_eq!(media.name, "ep 2.mkv");
        assert_eq!(media.size, 1000);
        assert_eq!(media.duration, 0.0);
        assert_eq!(media.media_id, 1);
        assert_eq!(media.file.as_deref(), Some(Path::new("/tmp/ep 2.mkv")));
        let engine_media = hub.engine.media.as_ref().expect("engine media");
        assert_eq!(engine_media.name, "ep 2.mkv");
        assert_eq!(engine_media.size, 1000);
        assert_eq!(engine_media.duration, 0.0);
    }

    #[tokio::test]
    async fn start_serves_health_404_and_stops_cleanly() {
        let dir = temp_dir();
        let config = AppConfig {
            port: 0,
            secret: "t".to_string(),
            name: "test".to_string(),
            yt_dlp_dir: dir.path().join("yt").to_string_lossy().into_owned(),
            yt_dlp: false,
            ..AppConfig::defaults()
        };
        let mut server = SyncServer::with_options(
            config,
            SyncServerOptions {
                yt_dlp: Some(YtDlp::with_options(
                    dir.path().join("yt").to_string_lossy().into_owned(),
                    false,
                    Duration::from_secs(86_400),
                )),
                ..SyncServerOptions::default()
            },
        );
        server.start().await.expect("starts");
        assert!(server.is_running());
        let port = server.bound_port();
        assert!(port > 0);

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        stream
            .write_all(
                format!(
                    "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .expect("write");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.expect("read");
        let text = String::from_utf8_lossy(&response);
        assert!(text.starts_with("HTTP/1.1 200"), "response: {text}");
        let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
        let value: Value = serde_json::from_str(body).expect("json");
        assert_eq!(value["ok"], Value::Bool(true));
        assert_eq!(value["name"], "test");

        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        stream
            .write_all(
                format!(
                    "GET /nope HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .expect("write");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.expect("read");
        let text = String::from_utf8_lossy(&response);
        assert!(text.starts_with("HTTP/1.1 404"), "response: {text}");
        assert!(text.ends_with("not found"), "response: {text}");

        server.stop().await;
        assert!(!server.is_running());
        // The port is free again.
        let rebind = TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("rebind");
        drop(rebind);
    }

    #[tokio::test]
    async fn share_requires_running_and_set_local_file_reports_missing() {
        let dir = temp_dir();
        let mut server = SyncServer::with_options(
            AppConfig {
                port: 0,
                secret: String::new(),
                name: "own".to_string(),
                yt_dlp_dir: dir.path().join("yt").to_string_lossy().into_owned(),
                yt_dlp: false,
                ..AppConfig::defaults()
            },
            SyncServerOptions {
                loopback_only: true,
                yt_dlp: Some(YtDlp::with_options(
                    dir.path().join("yt").to_string_lossy().into_owned(),
                    false,
                    Duration::from_secs(86_400),
                )),
                ..SyncServerOptions::default()
            },
        );
        let error = server.share(0, "pw", None).await.expect_err("not running");
        assert_eq!(error, ServerError::NotRunning);
        assert_eq!(error.to_string(), "Bad state: the server is not running");

        assert!(!server.set_local_file(dir.path().join("missing.mkv")).await);
        let file = dir.path().join("ep 2.mkv");
        std::fs::write(&file, vec![1u8; 1000]).expect("write");
        assert!(server.set_local_file(&file).await);
        let media = server.session_media().expect("media");
        assert_eq!(media.name, "ep 2.mkv");
        assert_eq!(media.size, 1000);
    }

    fn make_server(
        dir: &Path,
        port: u16,
        secret: &str,
        name: &str,
        loopback_only: bool,
    ) -> SyncServer {
        SyncServer::with_options(
            AppConfig {
                port,
                secret: secret.to_string(),
                name: name.to_string(),
                yt_dlp_dir: dir.join("yt").to_string_lossy().into_owned(),
                yt_dlp: false,
                ..AppConfig::defaults()
            },
            SyncServerOptions {
                loopback_only,
                yt_dlp: Some(YtDlp::with_options(
                    dir.join("yt").to_string_lossy().into_owned(),
                    false,
                    Duration::from_secs(86_400),
                )),
                ..SyncServerOptions::default()
            },
        )
    }

    #[tokio::test]
    async fn bind_failure_returns_io_error_and_leaves_server_stopped() {
        let dir = temp_dir();
        let blocker = TcpListener::bind(("127.0.0.1", 0)).await.expect("blocker");
        let port = blocker.local_addr().expect("addr").port();
        let mut server = make_server(dir.path(), port, "", "x", true);
        let error = server.start().await.expect_err("bind must fail");
        assert!(
            matches!(&error, ServerError::Io(_)),
            "unexpected: {error:?}"
        );
        assert!(!server.is_running());
        assert_eq!(server.bound_port(), port);
        drop(blocker);
    }

    #[tokio::test]
    async fn oversized_sync_message_closes_before_hello() {
        use tokio_tungstenite::{connect_async, tungstenite::Message};
        let dir = temp_dir();
        let mut server = make_server(dir.path(), 0, "", "own", true);
        server.start().await.unwrap();
        let url = format!("ws://127.0.0.1:{}/sync", server.bound_port());
        let (mut socket, _) = connect_async(url).await.unwrap();
        let _ = socket.send(Message::Text(" ".repeat(MAX_SYNC_BYTES + 1).into())).await;
        let frame = tokio::time::timeout(Duration::from_secs(5), socket.next()).await.unwrap();
        assert!(!matches!(frame, Some(Ok(Message::Text(_)))));
        server.stop().await;
    }

    #[tokio::test]
    async fn pending_shared_hello_cannot_join_after_unshare() {
        use tokio_tungstenite::{connect_async, tungstenite::Message};
        let dir = temp_dir();
        let mut server = make_server(dir.path(), 0, "", "own", true);
        server.start().await.unwrap();
        let port = server.share(0, "pw", None).await.unwrap();
        let (mut pending, _) = connect_async(format!("ws://127.0.0.1:{port}/sync"))
            .await
            .unwrap();
        server.unshare().await;
        let hello = serde_json::json!({
            "t": "hello", "proto": 17, "protoMin": 17, "secret": "",
            "user": {"name": "guest", "avatar": ""}, "media": {},
            "app": APP_VERSION, "platform": "linux", "caps": {}
        });
        pending
            .send(Message::Text(hello.to_string().into()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(Ok(frame)) = pending.next().await {
                assert!(!frame.is_text(), "retired listener processed a hello");
            }
        })
        .await
        .unwrap();
        server.stop().await;
    }

    #[tokio::test]
    async fn share_opens_a_second_listener_and_unshare_closes_it() {
        let dir = temp_dir();
        let mut server = make_server(dir.path(), 0, "", "own", true);
        server.start().await.expect("starts");
        let main_port = server.bound_port();
        let shared = server.share(0, "pw", None).await.expect("share");
        assert_eq!(server.shared_port(), Some(shared));
        let secret = server.hub.lock().session().secret.clone();
        assert_eq!(secret, "pw");
        // Already shared: the same port is kept and only the settings change.
        assert_eq!(server.share(0, "pw2", None).await.expect("reshare"), shared);
        let secret = server.hub.lock().session().secret.clone();
        assert_eq!(secret, "pw2");
        assert_eq!(server.bound_port(), main_port);

        server.unshare().await;
        assert_eq!(server.shared_port(), None);
        let secret = server.hub.lock().session().secret.clone();
        assert_eq!(secret, "");
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", shared))
                .await
                .is_err()
        );
        server.stop().await;
        assert!(!server.is_running());
    }
}
