// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/jellyfin_relay.rs
//! The Jellyfin relay: `GET /j/<sid>/<token>/<itemId>` streams byte ranges
//! of the current Jellyfin media (or Up next's first item, so viewers can
//! preload it) from its Jellyfin server to a viewer, with the server's
//! login there, for guests without their own access.
//!
//! Port of `packages/server/lib/src/jellyfin_relay.dart` (SRV-18; parity
//! sources: `jellyfin_relay_test.dart`, `jellyfin_relay_live_test.dart`,
//! ARCHITECTURE.md "Jellyfin relay", PROTOCOL.md "Jellyfin media").
//!
//! Behavior (all from the Dart reference):
//! - Gated by session and viewer token: unknown session 410, a token not in
//!   the session 401. Only the active ref, or Up next's first one when a
//!   login covers it, is relayed: no ref at all (or no login for either) is
//!   404, any other item id is 403. No open proxy.
//! - Each request opens `/Videos/{id}/stream?static=true&mediaSourceId=`
//!   with `Authorization: MediaBrowser` built from exactly the configured
//!   credential fields (`JellyfinClientInfo::authorization_header`), the
//!   token never in the URL. `Range` is forwarded as sent, plus
//!   `Accept-Encoding: identity`, and redirects are not followed.
//! - Jellyfin's status, `Content-Range`, `Accept-Ranges`, `Content-Type`
//!   and `Content-Length` come back as it sent them (an unparsable
//!   Content-Type falls back to `application/octet-stream`); the body
//!   streams through with no buffering. A 401/403 from Jellyfin is the
//!   *server's* credential failing, so the viewer gets 502; an unreachable
//!   or timed-out upstream is 502 too. Error responses carry the plain
//!   body `status <n>` like the Dart `Response(status, body: 'status ...')`.
//! - Bytes are counted toward the viewer's `bytesServed` as they are handed
//!   to the framework ([`RelaySession::add_bytes`]), and one
//!   [`MediaLog`] goes out per request through `on_log` (Dart `onLog`),
//!   including for the 502s and for a viewer disconnect.
//! - A viewer disconnect cancels the upstream response, which closes that
//!   connection instead of draining the rest of the file (mpv drops
//!   `bytes=N-` on every seek). Complete responses leave the upstream
//!   connection in the client's pool; aborted ones are discarded.
//!
//! Dart's `HttpClient` maps onto an injected [`reqwest::Client`]
//! (connection pooling included); the default one never follows redirects
//! (`followRedirects = false`). The 20 s Dart timeout covered obtaining the
//! upstream response (connect + request + response headers); here one
//! timeout covers the same window.
//!
//! The server authorizes each range and binds its viewer counter in one
//! room snapshot. The injected session and credential hooks remain available
//! to independent mounts and loopback tests.

use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::Response,
    routing::get,
};
use bytes::Bytes;
use futures_util::Stream;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::redirect::Policy as RedirectPolicy;
use starsync_core::config::JellyfinCredential;
use starsync_core::jellyfin::links::{normalize_item_id, normalize_server_url};
use starsync_core::protocol::JellyfinRef;
use starsync_core::queue::QueueItem;
use starsync_core::range::{MediaGate, MediaLog};
use url::Url;

/// The upstream request window (Dart `timeout:` default): no response
/// headers from Jellyfin within this and the viewer gets 502.
pub const DEFAULT_UPSTREAM_TIMEOUT: Duration = Duration::from_secs(20);

/// The mounted route (Dart `pattern`): `/j/<sid>/<token>/<itemId>`.
pub const JELLYFIN_RELAY_PATTERN: &str = "/j/{sid}/{token}/{itemId}";

/// The characters Dart's `Uri.encodeComponent` leaves unencoded:
/// `A-Z a-z 0-9 - _ . ! ~ * ' ( )` (same set as `client_info.rs`).
const ENCODE_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

fn encode_component(value: &str) -> String {
    utf8_percent_encode(value, ENCODE_COMPONENT).to_string()
}

/// Upstream request for one relayed range: the original file
/// (`/Videos/{id}/stream?static=true`) with the server's credential in the
/// `Authorization` header (never in the URL, so nothing to leak in logs).
/// The base URL is normalized (base path kept); `None` when what is left is
/// still not a usable URL (the caller reports 502, like the Dart
/// `Uri.parse` failure inside its try block).
pub fn jellyfin_static_stream_uri(
    cred: &JellyfinCredential,
    reference: &JellyfinRef,
) -> Option<Url> {
    let base = match normalize_server_url(&cred.base_url) {
        Some(base) => base,
        None => cred.base_url.clone(),
    };
    let media_source_id = reference
        .media_source_id
        .as_deref()
        .unwrap_or(&reference.item_id);
    let mut url = Url::parse(&format!(
        "{}/Videos/{}/stream",
        base,
        encode_component(&reference.item_id)
    ))
    .ok()?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("static", "true");
        query.append_pair("mediaSourceId", media_source_id);
    }
    Some(url)
}

/// `_sameItemId`: ids compare in the normalized form (32 hex digits), so a
/// dashed or upper-case variant of the same GUID still matches.
fn same_item_id(a: &str, b: &str) -> bool {
    let normalize = |id: &str| -> String {
        match normalize_item_id(id) {
            Some(id) => id,
            None => id.to_string(),
        }
    };
    normalize(a) == normalize(b)
}

/// Session hooks for independent mounts.
pub trait RelaySession: Send + Sync + 'static {
    /// `Session.gate(token)`: only [`MediaGate::Ok`] is served; any other
    /// outcome is the 401 (the Dart route's `switch` default).
    fn gate(&self, token: Option<&str>) -> MediaGate;

    /// `Session.media?.jellyfin`: the active media's Jellyfin ref, `None`
    /// when nothing plays or the media is not a Jellyfin item.
    fn current_jellyfin(&self) -> Option<JellyfinRef>;

    /// `Session.addBytes(token, n)`: the viewer's `bytesServed`.
    fn add_bytes(&self, token: &str, n: u64);

    fn byte_sink(self: Arc<Self>, token: String) -> crate::session::ByteSink {
        Box::new(move |n| self.add_bytes(&token, n))
    }
}

/// `SessionMap.get(sid)`.
pub type SessionLookup = Arc<dyn Fn(&str) -> Option<Arc<dyn RelaySession>> + Send + Sync>;

/// `credentialFor(serverId)` (`ServerHub.loginFor`).
pub type CredentialLookup = Arc<dyn Fn(&str) -> Option<JellyfinCredential> + Send + Sync>;

/// The Up next `next:` hook: the queue's first item's Jellyfin ref
/// (`ServerHub.nextJellyfinRef`); the credential check happens in the route.
pub type NextRef = Arc<dyn Fn() -> Option<JellyfinRef> + Send + Sync>;

/// `onLog:` one [`MediaLog`] per finished or failed request, keyed by the
/// viewer token.
pub type RelayLog = Arc<dyn Fn(&str, &MediaLog) + Send + Sync>;

enum Access {
    Hub(Arc<parking_lot::Mutex<crate::hub::ServerHub>>),
    Hooks {
        sessions: SessionLookup,
        credential_for: CredentialLookup,
        next: Option<NextRef>,
    },
}

struct Admission {
    reference: JellyfinRef,
    cred: JellyfinCredential,
    credit: crate::session::ByteSink,
}

// The current item wins. A login for a different item changes 404 to 403.
fn select_item<'a, C>(
    id: &str,
    current: Option<&'a JellyfinRef>,
    next: Option<&'a JellyfinRef>,
    login: impl Fn(&str) -> Option<C>,
) -> Result<(&'a JellyfinRef, C), StatusCode> {
    let mut status = StatusCode::NOT_FOUND;
    for item in [current, next].into_iter().flatten() {
        if let Some(cred) = login(&item.server_id) {
            if same_item_id(id, &item.item_id) {
                return Ok((item, cred));
            }
            status = StatusCode::FORBIDDEN;
        }
    }
    Err(status)
}

pub struct JellyfinRelay {
    access: Access,
    on_log: Option<RelayLog>,
    timeout: Duration,
    http: reqwest::Client,
}

impl JellyfinRelay {
    /// The required dependencies; the upstream client is the default
    /// no-redirect pooled client and the timeout [`DEFAULT_UPSTREAM_TIMEOUT`].
    pub fn new(sessions: SessionLookup, credential_for: CredentialLookup) -> Self {
        Self::with_access(Access::Hooks { sessions, credential_for, next: None })
    }

    pub(crate) fn for_hub(hub: Arc<parking_lot::Mutex<crate::hub::ServerHub>>) -> Self {
        Self::with_access(Access::Hub(hub))
    }

    fn with_access(access: Access) -> Self {
        Self {
            access,
            on_log: None,
            timeout: DEFAULT_UPSTREAM_TIMEOUT,
            http: default_http_client(),
        }
    }

    /// The Up next hook (`next:` in Dart).
    pub fn with_next(mut self, next: NextRef) -> Self {
        if let Access::Hooks { next: slot, .. } = &mut self.access {
            *slot = Some(next);
        }
        self
    }

    fn admit(&self, sid: &str, token: &str, item_id: &str) -> Result<Admission, StatusCode> {
        match &self.access {
            Access::Hub(hub) => {
                // Bind authorization, media, login and accounting to the same
                // session before releasing the guard for upstream HTTP.
                let hub = hub.lock();
                let session = hub.sessions.get(sid).ok_or(StatusCode::GONE)?;
                let viewer = session.tokens.get(token).ok_or(StatusCode::UNAUTHORIZED)?;
                let current = session.media.as_ref().and_then(|m| m.jellyfin.as_ref());
                let next = hub.engine.queue.first().and_then(|q| q.media.jellyfin.as_ref());
                let (reference, cred) = select_item(item_id, current, next, |id| hub.login_for(id))?;
                Ok(Admission {
                    reference: reference.clone(),
                    cred: cred.clone(),
                    credit: viewer.byte_sink(),
                })
            }
            Access::Hooks { sessions, credential_for, next } => {
                let session = sessions(sid).ok_or(StatusCode::GONE)?;
                if session.gate(Some(token)) != MediaGate::Ok {
                    return Err(StatusCode::UNAUTHORIZED);
                }
                let current = session.current_jellyfin();
                let next = next.as_ref().and_then(|get| get());
                let (reference, cred) = select_item(item_id, current.as_ref(), next.as_ref(), |id| credential_for(id))?;
                Ok(Admission {
                    reference: reference.clone(),
                    cred,
                    credit: session.byte_sink(token.to_owned()),
                })
            }
        }
    }

    /// The media log sink (`onLog:` in Dart).
    pub fn with_on_log(mut self, on_log: RelayLog) -> Self {
        self.on_log = Some(on_log);
        self
    }

    /// Overrides the upstream window.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Overrides the upstream client; the Dart route is given a client that
    /// does not follow redirects, so this one should be built with
    /// [`RedirectPolicy::none()`] too (see [`default_http_client`]).
    pub fn with_http_client(mut self, http: reqwest::Client) -> Self {
        self.http = http;
        self
    }

    /// Handles one request (the Dart route handler body). `uri` is the raw
    /// request target: path parameters are taken verbatim, like Relic's
    /// `pathParameters.raw` (only a token that appears in the session
    /// verbatim passes the gate).
    pub async fn serve(&self, uri: Uri, method: Method, headers: HeaderMap) -> Response {
        let started = Instant::now();
        let Some((sid, token, item_id)) = raw_path_params(&uri) else {
            // Not the mounted shape (the router would have rejected it).
            return plain_response(StatusCode::NOT_FOUND);
        };
        // Dart `req.method.name`: lowercase.
        let http_method = method.as_str().to_ascii_lowercase();
        let meta = RequestMeta {
            method: http_method,
            path: format!("/j/{sid}/{item_id}"),
            token: token.clone(),
            range: joined_range_header(&headers),
            started,
            on_log: self.on_log.clone(),
        };

        let Admission { reference, cred, credit } = match self.admit(&sid, &token, &item_id) {
            Ok(admission) => admission,
            Err(status) => return plain_response(status),
        };

        let upstream_uri = match jellyfin_static_stream_uri(&cred, &reference) {
            Some(uri) => uri,
            None => {
                tracing::warn!("upstream {}: unusable base URL", reference.item_id);
                meta.log(502, 0);
                return plain_response(StatusCode::BAD_GATEWAY);
            }
        };

        let mut request = self
            .http
            .get(upstream_uri)
            .header(
                header::AUTHORIZATION,
                cred.client_info().authorization_header(Some(&cred.token)),
            )
            .header(header::ACCEPT_ENCODING, "identity");
        if let Some(range) = meta.range.as_deref().filter(|r| !r.is_empty()) {
            request = request.header(header::RANGE, range);
        }
        let upstream = match tokio::time::timeout(self.timeout, request.send()).await {
            Ok(Ok(upstream)) => upstream,
            Ok(Err(err)) => {
                tracing::warn!("upstream {}: {err}", reference.item_id);
                meta.log(502, 0);
                return plain_response(StatusCode::BAD_GATEWAY);
            }
            Err(_) => {
                tracing::warn!("upstream {}: timed out", reference.item_id);
                meta.log(502, 0);
                return plain_response(StatusCode::BAD_GATEWAY);
            }
        };

        let status = upstream.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            tracing::warn!(
                "upstream {}: {} (server credential rejected)",
                reference.item_id,
                status.as_u16()
            );
            // Dropping the response here is Dart's `upRes.listen(null).cancel()`:
            // it stops the upstream transfer instead of draining the body.
            drop(upstream);
            meta.log(502, 0);
            return plain_response(StatusCode::BAD_GATEWAY);
        }

        // Status, Content-Range, Accept-Ranges, Content-Type and
        // Content-Length come back as Jellyfin sent them.
        let mut out_headers = HeaderMap::new();
        for name in [header::CONTENT_RANGE, header::ACCEPT_RANGES] {
            let mut values = upstream.headers().get_all(&name).iter();
            if values.next().is_none() {
                continue;
            }
            // Dart `headers.value(name)`: occurrences joined with ", ".
            let joined = upstream
                .headers()
                .get_all(&name)
                .iter()
                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
                .collect::<Vec<_>>()
                .join(", ");
            if let Ok(value) = HeaderValue::from_str(&joined) {
                out_headers.insert(name, value);
            }
        }
        // `MimeType.parse` failing (including an empty header) falls back to
        // `MimeType.octetStream`.
        let content_type = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| is_mime_type(value))
            .unwrap_or("application/octet-stream")
            .to_string();
        // Dart: `contentLength >= 0 ? contentLength : null`.
        let content_length = upstream.content_length();

        let body = RelayBody {
            inner: Box::pin(upstream.bytes_stream()),
            state: Some(BodyState {
                credit,
                status: status.as_u16(),
                sent: 0,
                meta,
            }),
        };

        let mut builder = Response::builder().status(status);
        {
            let headers = builder
                .headers_mut()
                .expect("response builder accepts headers");
            headers.extend(out_headers);
            let content_type = HeaderValue::from_str(&content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
            headers.insert(header::CONTENT_TYPE, content_type);
            if let Some(len) = content_length {
                if let Ok(value) = HeaderValue::from_str(&len.to_string()) {
                    headers.insert(header::CONTENT_LENGTH, value);
                }
            }
        }
        builder
            .body(Body::from_stream(body))
            .unwrap_or_else(|_| plain_response(status))
    }
}

/// `client()`'s default: a pooled client that returns redirect responses as
/// they are (`followRedirects = false`), so Jellyfin can never bounce the
/// relay's credential request somewhere else.
pub fn default_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(RedirectPolicy::none())
        .build()
        .expect("reqwest client builds")
}

/// `mountJellyfinRelayRoute`: adds `GET` [`JELLYFIN_RELAY_PATTERN`] to
/// `router`.
pub fn mount_jellyfin_relay_route(router: Router, relay: Arc<JellyfinRelay>) -> Router {
    router.route(JELLYFIN_RELAY_PATTERN, get(relay_handler).with_state(relay))
}

/// The route on its own [`Router`], to merge into the server's.
pub fn jellyfin_relay_router(relay: Arc<JellyfinRelay>) -> Router {
    mount_jellyfin_relay_route(Router::new(), relay)
}

async fn relay_handler(
    State(relay): State<Arc<JellyfinRelay>>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    relay.serve(uri, method, headers).await
}

/// The raw path parameters of `/j/<sid>/<token>/<itemId>`, percent-encoding
/// left intact (`pathParameters.raw` in Dart).
fn raw_path_params(uri: &Uri) -> Option<(String, String, String)> {
    let mut parts = uri.path().strip_prefix('/')?.split('/');
    if parts.next()? != "j" {
        return None;
    }
    let sid = parts.next()?;
    let token = parts.next()?;
    let item_id = parts.next()?;
    if parts.next().is_some() || sid.is_empty() || token.is_empty() || item_id.is_empty() {
        return None;
    }
    Some((sid.to_string(), token.to_string(), item_id.to_string()))
}

/// Dart `req.headers['range']?.join(',')`: all `Range` header values joined.
fn joined_range_header(headers: &HeaderMap) -> Option<String> {
    let all = headers.get_all(header::RANGE);
    if all.iter().next().is_none() {
        return None;
    }
    Some(
        all.iter()
            .map(|value| value.to_str().map(str::to_string).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(","),
    )
}

/// A `type/subtype` value (parameters allowed after `;`), no controls: what
/// Dart's `MimeType.parse` accepts for the values a server sends.
fn is_mime_type(value: &str) -> bool {
    let Some((type_, _)) = value.split_once('/') else {
        return false;
    };
    if type_.is_empty() || !type_.bytes().all(is_mime_token_byte) {
        return false;
    }
    value.bytes().all(|b| b.is_ascii() && !b.is_ascii_control())
}

fn is_mime_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'^' | b'_' | b'.' | b'\''
        )
}

/// The log for one request, built once and finished exactly once: on
/// upstream failure (502), or when the body stream ends, breaks, or is
/// dropped by a viewer disconnect — whichever comes first.
#[derive(Clone)]
struct RequestMeta {
    method: String,
    path: String,
    token: String,
    range: Option<String>,
    started: Instant,
    on_log: Option<RelayLog>,
}

impl RequestMeta {
    fn log(&self, status: u16, bytes_written: u64) {
        let Some(on_log) = &self.on_log else {
            return;
        };
        on_log(
            &self.token,
            &MediaLog {
                method: self.method.clone(),
                path: self.path.clone(),
                range_header: self.range.clone(),
                status,
                bytes_written: bytes_written as i64,
                duration_ms: self.started.elapsed().as_millis() as i64,
            },
        );
    }
}

struct BodyState {
    credit: crate::session::ByteSink,
    status: u16,
    sent: u64,
    meta: RequestMeta,
}

/// The relayed body: upstream chunks pass straight through, each counted as
/// sent before it is handed to the viewer. The one terminal log happens
/// where the stream ends, breaks, or is dropped (viewer disconnect), so
/// `Drop` only fires when none of those did.
struct RelayBody {
    inner: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
    state: Option<BodyState>,
}

impl Stream for RelayBody {
    type Item = Result<Bytes, reqwest::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        match ready!(this.inner.as_mut().poll_next(cx)) {
            Some(Ok(chunk)) => {
                if let Some(state) = &mut this.state {
                    (state.credit)(chunk.len() as u64);
                    state.sent = state.sent.saturating_add(chunk.len() as u64);
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Some(Err(err)) => {
                // The upstream broke mid-transfer: report what was sent,
                // then abort the viewer's response (Dart `body.addError(e)`).
                if let Some(state) = this.state.take() {
                    tracing::warn!("upstream broke: {err}");
                    state.meta.log(state.status, state.sent);
                }
                Poll::Ready(Some(Err(err)))
            }
            None => {
                if let Some(state) = this.state.take() {
                    state.meta.log(state.status, state.sent);
                }
                Poll::Ready(None)
            }
        }
    }
}

impl Drop for RelayBody {
    fn drop(&mut self) {
        // The viewer went away before the upstream finished (mpv drops
        // `bytes=N-` on every seek): dropping the upstream stream cancels
        // the response, which closes that connection instead of draining
        // the rest of the file.
        if let Some(state) = self.state.take() {
            state.meta.log(state.status, state.sent);
        }
    }
}

/// `Response(status, body: Body.fromString('status $status'))`.
fn plain_response(status: StatusCode) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(format!("status {}", status.as_u16())))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

// ---- hub helpers (the ServerHub relay bits the integration pass wires) ----

/// `ServerHub.loginFor(serverId)`: the login whose non-empty `serverId`
/// matches; `None` when no login covers the server.
pub fn login_for<'a>(
    logins: &'a [JellyfinCredential],
    server_id: &str,
) -> Option<&'a JellyfinCredential> {
    logins
        .iter()
        .find(|c| !c.server_id.is_empty() && c.server_id == server_id)
}

/// `ServerHub._onLogin`: a ref only relays when a login covers its server.
pub fn ref_on_login<'a>(
    logins: &'a [JellyfinCredential],
    reference: Option<&'a JellyfinRef>,
) -> Option<&'a JellyfinRef> {
    let reference = reference?;
    login_for(logins, &reference.server_id)?;
    Some(reference)
}

/// `ServerHub.nextJellyfinRef`: Up next's first item's Jellyfin ref.
pub fn next_jellyfin_ref(items: &[QueueItem]) -> Option<JellyfinRef> {
    items
        .first()
        .and_then(|item| item.media.jellyfin.as_ref().cloned())
}

/// `ServerHub.relayAvailable` (`state.relay`): the current media is a ref
/// on a server one of the logins is for.
pub fn relay_available(logins: &[JellyfinCredential], current: Option<&JellyfinRef>) -> bool {
    ref_on_login(logins, current).is_some()
}

/// `ServerHub.relayNextAvailable` (`state.relayNext`): likewise for Up
/// next's first item, which [`mount_jellyfin_relay_route`] also serves.
pub fn relay_next_available(logins: &[JellyfinCredential], next: Option<&JellyfinRef>) -> bool {
    ref_on_login(logins, next).is_some()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use axum::extract::Request;
    use parking_lot::Mutex;
    use starsync_core::queue::QueueHow;
    use starsync_core::range::resolve_media_request;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    const SERVER_ID: &str = "fakeserver01";
    const OTHER_SERVER_ID: &str = "otherserver";
    const ITEM: &str = "0123456789abcdef0123456789abcdef";
    const SOURCE: &str = "fedcba9876543210fedcba9876543210";
    const SLOW_ITEM: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const NEXT_ITEM: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const TOKEN: &str = "JF-SECRET-TOKEN";
    const OTHER_TOKEN: &str = "OTHER-TOKEN";
    const AUTH: &str = "MediaBrowser Client=\"Watch%20Together\", Device=\"host%20pc%20%221%22\", DeviceId=\"dev-42\", Version=\"0.9.0\", Token=\"JF-SECRET-TOKEN\"";

    fn credential(base_url: &str, server_id: &str, token: &str) -> JellyfinCredential {
        JellyfinCredential {
            base_url: base_url.to_string(),
            server_id: server_id.to_string(),
            token: token.to_string(),
            client: "Watch Together".to_string(),
            device: "host pc \"1\"".to_string(),
            device_id: "dev-42".to_string(),
            version: "0.9.0".to_string(),
        }
    }

    fn reference(server_id: &str, item_id: &str) -> JellyfinRef {
        JellyfinRef {
            server_id: server_id.to_string(),
            item_id: item_id.to_string(),
            media_source_id: Some(SOURCE.to_string()),
            title: "Pilot".to_string(),
            subtitle: Some("Show - S01E01".to_string()),
            runtime_secs: Some(1440.0),
        }
    }

    // ---- the fake Jellyfin (port of `_FakeJellyfin`) ----

    #[derive(Default)]
    struct Recorded {
        auth: Vec<String>,
        uris: Vec<String>,
        ranges: Vec<Option<String>>,
    }

    struct FakeJellyfin {
        addr: std::net::SocketAddr,
        recorded: Arc<Mutex<Recorded>>,
        aborted: Arc<AtomicBool>,
        status401: Arc<AtomicUsize>,
        _keep: tokio::task::JoinHandle<()>,
    }

    struct FakeState {
        bytes: Vec<u8>,
        recorded: Arc<Mutex<Recorded>>,
        aborted: Arc<AtomicBool>,
        status401: Arc<AtomicUsize>,
    }

    async fn start_fake_jellyfin(bytes: Vec<u8>) -> FakeJellyfin {
        let recorded = Arc::new(Mutex::new(Recorded::default()));
        let aborted = Arc::new(AtomicBool::new(false));
        let status401 = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(FakeState {
            bytes,
            recorded: recorded.clone(),
            aborted: aborted.clone(),
            status401: status401.clone(),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().fallback(handle_fake).with_state(state);
        let keep = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        FakeJellyfin {
            addr,
            recorded,
            aborted,
            status401,
            _keep: keep,
        }
    }

    async fn handle_fake(State(state): State<Arc<FakeState>>, req: Request) -> Response {
        let path = req.uri().path().to_string();
        if path == "/System/Info/Public" {
            let body = serde_json::json!({
                "Id": SERVER_ID, "ServerName": "fake", "Version": "10.11.0"
            });
            return Response::builder()
                .status(200)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
        }
        let range = req
            .headers()
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        {
            let mut recorded = state.recorded.lock();
            recorded.auth.push(
                req.headers()
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string(),
            );
            recorded.uris.push(req.uri().to_string());
            recorded.ranges.push(range.clone());
        }
        if state.status401.load(Ordering::SeqCst) > 0 {
            state.status401.fetch_sub(1, Ordering::SeqCst);
            return Response::builder().status(401).body(Body::empty()).unwrap();
        }
        let Some(item) = path
            .strip_prefix("/Videos/")
            .and_then(|rest| rest.strip_suffix("/stream"))
        else {
            return Response::builder().status(404).body(Body::empty()).unwrap();
        };
        if item == SLOW_ITEM {
            return Response::builder()
                .status(206)
                .header(header::CONTENT_TYPE, "video/x-matroska")
                .header(header::CONTENT_RANGE, "bytes 0-999999999/1000000000")
                .header(header::CONTENT_LENGTH, "1000000000")
                .body(Body::from_stream(EndlessChunks {
                    chunk: Bytes::from(vec![0u8; 16 * 1024]),
                    aborted: state.aborted.clone(),
                    delay: None,
                }))
                .unwrap();
        }
        let size = state.bytes.len() as i64;
        let resolution = resolve_media_request(range.as_deref(), size, "x.mkv", MediaGate::Ok);
        let mut builder =
            Response::builder().status(StatusCode::from_u16(resolution.status).unwrap());
        for (name, value) in &resolution.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let body = if resolution.status == 200 || resolution.status == 206 {
            let end = resolution.end.unwrap_or(size - 1) as usize;
            Body::from(state.bytes[resolution.start as usize..end + 1].to_vec())
        } else {
            Body::empty()
        };
        builder.body(body).unwrap()
    }

    /// Streams 16 KiB every 5 ms until the reader goes away (the Dart fake's
    /// raw-socket loop); the abort flag is the `slowAborted` completer.
    struct EndlessChunks {
        chunk: Bytes,
        aborted: Arc<AtomicBool>,
        delay: Option<Pin<Box<tokio::time::Sleep>>>,
    }

    impl Stream for EndlessChunks {
        type Item = Result<Bytes, std::io::Error>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = &mut *self;
            if let Some(delay) = this.delay.as_mut() {
                if delay.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
                this.delay = None;
            }
            this.delay = Some(Box::pin(tokio::time::sleep(Duration::from_millis(5))));
            Poll::Ready(Some(Ok(this.chunk.clone())))
        }
    }

    impl Drop for EndlessChunks {
        fn drop(&mut self) {
            self.aborted.store(true, Ordering::SeqCst);
        }
    }

    // ---- fake session side ----

    /// A one-token session: `gate` mirrors `Session.gate`'s
    /// `tokens.containsKey(token)` so a viewer token that is not in the
    /// session is 401 even when the session is alive.
    #[derive(Clone)]
    struct FakeSession {
        current: Option<JellyfinRef>,
        bytes: Arc<AtomicU64>,
    }

    impl RelaySession for FakeSession {
        fn gate(&self, token: Option<&str>) -> MediaGate {
            if token == Some(TOKEN) {
                MediaGate::Ok
            } else {
                MediaGate::Unauthorized
            }
        }

        fn current_jellyfin(&self) -> Option<JellyfinRef> {
            self.current.clone()
        }

        fn add_bytes(&self, _token: &str, n: u64) {
            self.bytes.fetch_add(n, Ordering::SeqCst);
        }
    }

    type Logs = Arc<Mutex<Vec<(String, MediaLog)>>>;

    struct TestRelay {
        addr: std::net::SocketAddr,
        next: Arc<Mutex<Option<JellyfinRef>>>,
        session_bytes: Arc<AtomicU64>,
        _keep: tokio::task::JoinHandle<()>,
    }

    /// Mounts the relay route the way `sync_server.rs` will, on a loopback
    /// port; the session has the current item (if any) and answers `default`.
    async fn spawn_relay(
        current: Option<JellyfinRef>,
        logins: Vec<JellyfinCredential>,
        log_sink: Option<Logs>,
    ) -> TestRelay {
        let session_bytes = Arc::new(AtomicU64::new(0));
        let session = FakeSession {
            current,
            bytes: session_bytes.clone(),
        };
        let sessions: SessionLookup = {
            let session = session.clone();
            Arc::new(move |sid: &str| {
                if sid == "default" {
                    Some(Arc::new(session.clone()) as Arc<dyn RelaySession>)
                } else {
                    None
                }
            })
        };
        let by_server: Arc<HashMap<String, JellyfinCredential>> = Arc::new(
            logins
                .into_iter()
                .map(|c| (c.server_id.clone(), c))
                .collect(),
        );
        let credential_for: CredentialLookup = {
            let by_server = by_server.clone();
            Arc::new(move |server_id: &str| by_server.get(server_id).cloned())
        };
        let next = Arc::new(Mutex::new(None::<JellyfinRef>));
        let mut relay = JellyfinRelay::new(sessions, credential_for);
        {
            let next = next.clone();
            relay = relay.with_next(Arc::new(move || next.lock().clone()));
        }
        if let Some(log_sink) = log_sink {
            relay = relay.with_on_log(Arc::new(move |token, log| {
                log_sink.lock().push((token.to_string(), log.clone()));
            }));
        }
        let relay = Arc::new(relay);
        let app = mount_jellyfin_relay_route(Router::new(), relay);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let keep = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        TestRelay {
            addr,
            next,
            session_bytes,
            _keep: keep,
        }
    }

    async fn relay_get(
        addr: std::net::SocketAddr,
        token: &str,
        item_id: &str,
        range: Option<&str>,
    ) -> reqwest::Response {
        let url = format!("http://{addr}/j/default/{token}/{item_id}");
        let mut req = reqwest::Client::new().get(url);
        if let Some(range) = range {
            req = req.header(header::RANGE, range);
        }
        req.send().await.unwrap()
    }

    fn header_str(res: &reqwest::Response, name: &'static str) -> String {
        res.headers()
            .get(name)
            .unwrap_or_else(|| panic!("no {name} header"))
            .to_str()
            .unwrap()
            .to_string()
    }

    /// The same deterministic body as the Dart test's `setUp`.
    fn fake_bytes() -> Vec<u8> {
        (0..100_000u32).map(|i| ((i * 7) % 256) as u8).collect()
    }

    // ---- URL builder ----

    #[test]
    fn static_stream_uri_builds_the_dart_url() {
        let cred = credential("http://127.0.0.1:1/", SERVER_ID, TOKEN);
        let url = jellyfin_static_stream_uri(&cred, &reference(SERVER_ID, ITEM)).unwrap();
        assert_eq!(
            url.as_str(),
            format!("http://127.0.0.1:1/Videos/{ITEM}/stream?static=true&mediaSourceId={SOURCE}")
        );
    }

    #[test]
    fn static_stream_uri_keeps_the_base_path_and_falls_back_to_item_id() {
        let cred = credential("https://example.com/jellyfin/web/#/home", SERVER_ID, TOKEN);
        let mut plain = reference(SERVER_ID, ITEM);
        plain.media_source_id = None;
        let url = jellyfin_static_stream_uri(&cred, &plain).unwrap();
        assert_eq!(
            url.as_str(),
            format!(
                "https://example.com/jellyfin/Videos/{ITEM}/stream?static=true&mediaSourceId={ITEM}"
            )
        );
    }

    #[test]
    fn static_stream_uri_encodes_the_item_id_like_uri_encode_component() {
        let cred = credential("http://127.0.0.1:1", SERVER_ID, TOKEN);
        let mut odd = reference(SERVER_ID, ITEM);
        odd.item_id = "a b/c\"d".to_string();
        let url = jellyfin_static_stream_uri(&cred, &odd).unwrap();
        assert_eq!(
            url.path(),
            "/Videos/a%20b%2Fc%22d/stream",
            "space and unsafe path characters encode, safe ones do not"
        );
    }

    #[test]
    fn static_stream_uri_is_none_for_an_unusable_base_url() {
        let cred = credential("not a url", SERVER_ID, TOKEN);
        assert_eq!(
            jellyfin_static_stream_uri(&cred, &reference(SERVER_ID, ITEM)),
            None
        );
    }

    #[test]
    fn same_item_id_normalizes_guids() {
        assert!(same_item_id("0123456789ABCDEF0123456789ABCDEF", ITEM));
        assert!(same_item_id("01234567-89ab-cdef-0123-456789abcdef", ITEM));
        assert!(!same_item_id("../../Users", ITEM));
        assert!(!same_item_id(NEXT_ITEM, ITEM));
    }

    // ---- login / relayNext helpers ----

    #[test]
    fn login_for_skips_empty_server_ids_and_matches_exact() {
        let logins = [
            credential("http://a", "", TOKEN),
            credential("http://b", OTHER_SERVER_ID, OTHER_TOKEN),
            credential("http://c", SERVER_ID, TOKEN),
        ];
        assert_eq!(login_for(&logins, SERVER_ID).unwrap().token, TOKEN);
        assert_eq!(
            login_for(&logins, OTHER_SERVER_ID).unwrap().token,
            OTHER_TOKEN
        );
        assert!(login_for(&logins, "missing").is_none());
        assert!(
            login_for(&logins, "").is_none(),
            "empty serverId never matches"
        );
        let good = reference(SERVER_ID, ITEM);
        let wrong = reference("missing", ITEM);
        assert!(ref_on_login(&logins, Some(&good)).is_some());
        assert!(ref_on_login(&logins, Some(&wrong)).is_none());
        assert!(ref_on_login(&logins, None).is_none());
        assert!(relay_available(&logins, Some(&good)));
        assert!(!relay_available(&logins, Some(&wrong)));
        assert!(!relay_available(&logins, None));
        assert!(relay_next_available(&logins, Some(&good)));
    }

    #[test]
    fn next_jellyfin_ref_is_the_queue_first_item() {
        let media = starsync_core::protocol::HelloMedia {
            jellyfin: Some(reference(SERVER_ID, NEXT_ITEM)),
            ..Default::default()
        };
        let items = [QueueItem::new(media, QueueHow::Jellyfin, "Next")];
        assert_eq!(next_jellyfin_ref(&items).unwrap().item_id, NEXT_ITEM);
        assert!(next_jellyfin_ref(&[]).is_none());
    }

    #[test]
    fn hub_admission_binds_the_credential_and_counter_before_streaming() {
        use crate::session::{DEFAULT_SESSION_ID, SessionMap, SessionMedia};

        let mut hub = crate::hub::ServerHub::new(SessionMap::new(), "");
        let token = hub.session_mut().issue_token("alice", "").unwrap();
        hub.session_mut().media = Some(SessionMedia {
            jellyfin: Some(reference(SERVER_ID, ITEM)),
            ..Default::default()
        });
        let hub = Arc::new(Mutex::new(hub));
        let relay = JellyfinRelay::for_hub(hub.clone());
        let sid = DEFAULT_SESSION_ID;
        assert!(matches!(relay.admit("gone", &token, ITEM), Err(StatusCode::GONE)));
        assert!(matches!(relay.admit(sid, "bad", ITEM), Err(StatusCode::UNAUTHORIZED)));
        assert!(matches!(relay.admit(sid, &token, ITEM), Err(StatusCode::NOT_FOUND)));
        hub.lock().jellyfin_logins.push(credential("http://localhost", SERVER_ID, "first"));
        assert!(matches!(relay.admit(sid, &token, NEXT_ITEM), Err(StatusCode::FORBIDDEN)));
        let admitted = relay.admit(sid, &token, ITEM).unwrap();
        let mut guard = hub.try_lock().expect("no room lock during streaming");
        guard.jellyfin_logins.clear();
        let viewer = guard.session_mut().tokens.shift_remove(&token).unwrap();
        assert_eq!(admitted.cred.token, "first");
        (admitted.credit)(42);
        assert_eq!(viewer.bytes_served(), 42);
        drop(guard);
        assert!(matches!(relay.admit(sid, &token, ITEM), Err(StatusCode::UNAUTHORIZED)));
    }

    // ---- the relay endpoint over a real loopback mount ----

    #[tokio::test]
    async fn sends_exactly_the_configured_authorization_fields_static_original_stream() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes.clone()).await;
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            None,
        )
        .await;
        let res = relay_get(relay.addr, TOKEN, ITEM, Some("bytes=0-9")).await;
        assert_eq!(res.status(), 206);
        drop(res);
        let recorded = jf.recorded.lock();
        assert_eq!(recorded.auth, vec![AUTH]);
        assert_eq!(
            recorded.uris,
            vec![format!(
                "/Videos/{ITEM}/stream?static=true&mediaSourceId={SOURCE}"
            )]
        );
        assert_eq!(recorded.ranges, vec![Some("bytes=0-9".to_string())]);
    }

    #[tokio::test]
    async fn no_range_is_200_full_body_with_headers_passed_through() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes.clone()).await;
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            None,
        )
        .await;
        let res = relay_get(relay.addr, TOKEN, ITEM, None).await;
        assert_eq!(res.status(), 200);
        assert_eq!(header_str(&res, "content-length"), bytes.len().to_string());
        assert_eq!(header_str(&res, "accept-ranges"), "bytes");
        assert_eq!(header_str(&res, "content-type"), "video/x-matroska");
        assert_eq!(*res.bytes().await.unwrap(), bytes);
        assert_eq!(jf.recorded.lock().ranges, vec![None]);
    }

    #[tokio::test]
    async fn closed_open_and_suffix_ranges_forward_and_come_back_byte_exact() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes.clone()).await;
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            None,
        )
        .await;

        let res = relay_get(relay.addr, TOKEN, ITEM, Some("bytes=100-199")).await;
        assert_eq!(res.status(), 206);
        assert_eq!(
            header_str(&res, "content-range"),
            format!("bytes 100-199/{}", bytes.len())
        );
        assert_eq!(header_str(&res, "content-length"), "100");
        assert_eq!(*res.bytes().await.unwrap(), bytes[100..200]);

        let res = relay_get(relay.addr, TOKEN, ITEM, Some("bytes=99000-")).await;
        assert_eq!(res.status(), 206);
        assert_eq!(
            header_str(&res, "content-range"),
            format!("bytes 99000-99999/{}", bytes.len())
        );
        assert_eq!(*res.bytes().await.unwrap(), bytes[99000..]);

        let res = relay_get(relay.addr, TOKEN, ITEM, Some("bytes=-256")).await;
        assert_eq!(res.status(), 206);
        assert_eq!(
            header_str(&res, "content-range"),
            format!("bytes 99744-99999/{}", bytes.len())
        );
        assert_eq!(*res.bytes().await.unwrap(), bytes[bytes.len() - 256..]);

        assert_eq!(
            jf.recorded.lock().ranges,
            vec![
                Some("bytes=100-199".to_string()),
                Some("bytes=99000-".to_string()),
                Some("bytes=-256".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn unsatisfiable_range_is_416_with_content_range_passed_through() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes.clone()).await;
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            None,
        )
        .await;
        let res = relay_get(relay.addr, TOKEN, ITEM, Some("bytes=500000-")).await;
        assert_eq!(res.status(), 416);
        assert_eq!(
            header_str(&res, "content-range"),
            format!("bytes */{}", bytes.len())
        );
    }

    #[tokio::test]
    async fn bytes_are_counted_as_sent() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes.clone()).await;
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            None,
        )
        .await;
        relay_get(relay.addr, TOKEN, ITEM, Some("bytes=0-999"))
            .await
            .bytes()
            .await
            .unwrap();
        relay_get(relay.addr, TOKEN, ITEM, Some("bytes=-24"))
            .await
            .bytes()
            .await
            .unwrap();
        assert_eq!(relay.session_bytes.load(Ordering::SeqCst), 1024);
    }

    #[tokio::test]
    async fn gates_bad_token_401_other_item_403_unknown_session_410() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes.clone()).await;
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            None,
        )
        .await;
        assert_eq!(
            relay_get(relay.addr, "nope", ITEM, None).await.status(),
            401
        );
        assert_eq!(
            relay_get(relay.addr, TOKEN, SLOW_ITEM, None).await.status(),
            403
        );
        let url = format!("http://{}/j/other/{TOKEN}/{ITEM}", relay.addr);
        assert_eq!(reqwest::get(&url).await.unwrap().status(), 410);
        assert!(
            jf.recorded.lock().uris.is_empty(),
            "nothing reached Jellyfin"
        );
    }

    #[tokio::test]
    async fn non_jellyfin_media_is_404() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes.clone()).await;
        let relay = spawn_relay(
            None,
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            None,
        )
        .await;
        assert_eq!(relay_get(relay.addr, TOKEN, ITEM, None).await.status(), 404);
        assert!(jf.recorded.lock().uris.is_empty());
    }

    #[tokio::test]
    async fn jellyfin_rejecting_the_credential_is_a_502_not_the_viewers_401() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes.clone()).await;
        jf.status401.store(1, Ordering::SeqCst);
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            None,
        )
        .await;
        let first = relay_get(relay.addr, TOKEN, ITEM, None).await;
        assert_eq!(first.status(), 502);
        let second = relay_get(relay.addr, TOKEN, ITEM, None).await;
        assert_eq!(second.status(), 200, "only the one 401");
    }

    #[tokio::test]
    async fn unreachable_upstream_is_502() {
        let bytes = fake_bytes();
        let _jf = start_fake_jellyfin(bytes).await;
        // Nothing listens at port 1.
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential("http://127.0.0.1:1", SERVER_ID, TOKEN)],
            None,
        )
        .await;
        assert_eq!(relay_get(relay.addr, TOKEN, ITEM, None).await.status(), 502);
    }

    #[tokio::test]
    async fn several_logins_an_item_goes_through_its_own_servers_login() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes.clone()).await;
        let logins = vec![
            credential("http://127.0.0.1:1", OTHER_SERVER_ID, OTHER_TOKEN),
            credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN),
        ];
        let relay = spawn_relay(Some(reference(SERVER_ID, ITEM)), logins, None).await;
        let res = relay_get(relay.addr, TOKEN, ITEM, Some("bytes=0-9")).await;
        assert_eq!(res.status(), 206);
        assert_eq!(*res.bytes().await.unwrap(), bytes[0..10]);
        let recorded = jf.recorded.lock();
        assert_eq!(recorded.auth.len(), 1);
        assert!(recorded.auth[0].contains("Token=\"JF-SECRET-TOKEN\""));
        assert!(!recorded.auth[0].contains(OTHER_TOKEN));
    }

    #[tokio::test]
    async fn up_next_first_item_on_the_login_is_served_too() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes.clone()).await;
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            None,
        )
        .await;
        assert_eq!(
            relay_get(relay.addr, TOKEN, NEXT_ITEM, None).await.status(),
            403,
            "not relayable before it is up next"
        );
        *relay.next.lock() = Some(reference(SERVER_ID, NEXT_ITEM));
        let res = relay_get(relay.addr, TOKEN, NEXT_ITEM, Some("bytes=0-99")).await;
        assert_eq!(res.status(), 206);
        assert_eq!(*res.bytes().await.unwrap(), bytes[0..100]);
        assert_eq!(
            relay_get(relay.addr, TOKEN, ITEM, Some("bytes=0-9"))
                .await
                .status(),
            206,
            "the current one still"
        );
        assert_eq!(
            relay_get(relay.addr, TOKEN, SLOW_ITEM, None).await.status(),
            403,
            "nothing else"
        );
    }

    #[tokio::test]
    async fn up_next_without_a_login_is_not_relayed() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes).await;
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            None,
        )
        .await;
        *relay.next.lock() = Some(reference(OTHER_SERVER_ID, NEXT_ITEM));
        assert_eq!(
            relay_get(relay.addr, TOKEN, NEXT_ITEM, None).await.status(),
            403
        );
    }

    #[tokio::test]
    async fn media_log_records_status_range_and_bytes() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes).await;
        let logs: Logs = Arc::new(Mutex::new(Vec::new()));
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            Some(logs.clone()),
        )
        .await;
        let res = relay_get(relay.addr, TOKEN, ITEM, Some("bytes=0-9")).await;
        assert_eq!(res.status(), 206);
        assert_eq!(res.bytes().await.unwrap().len(), 10);
        let logged = logs.lock();
        assert_eq!(logged.len(), 1);
        let (token, log) = &logged[0];
        assert_eq!(token, TOKEN);
        assert_eq!(log.method, "get");
        assert_eq!(log.path, format!("/j/default/{ITEM}"));
        assert_eq!(log.range_header.as_deref(), Some("bytes=0-9"));
        assert_eq!(log.status, 206);
        assert_eq!(log.bytes_written, 10);
    }

    #[tokio::test]
    async fn error_paths_log_502_and_gate_statuses_are_not_logged() {
        let bytes = fake_bytes();
        let _jf = start_fake_jellyfin(bytes).await;
        let logs: Logs = Arc::new(Mutex::new(Vec::new()));
        let relay = spawn_relay(
            Some(reference(SERVER_ID, ITEM)),
            vec![credential("http://127.0.0.1:1", SERVER_ID, TOKEN)],
            Some(logs.clone()),
        )
        .await;
        // Unknown session: 410, no log (the Dart route returns before logging).
        let url = format!("http://{}/j/other/{TOKEN}/{ITEM}", relay.addr);
        assert_eq!(reqwest::get(&url).await.unwrap().status(), 410);
        assert!(logs.lock().is_empty());
        // Upstream unreachable: 502, logged with 0 bytes.
        assert_eq!(
            relay_get(relay.addr, TOKEN, ITEM, Some("bytes=0-9"))
                .await
                .status(),
            502
        );
        let logged = logs.lock();
        assert_eq!(logged.len(), 1);
        let (_, log) = &logged[0];
        assert_eq!(log.status, 502);
        assert_eq!(log.bytes_written, 0);
        assert_eq!(log.range_header.as_deref(), Some("bytes=0-9"));
        assert_eq!(log.path, format!("/j/default/{ITEM}"));
    }

    #[tokio::test]
    async fn viewer_disconnect_aborts_the_upstream_transfer() {
        let bytes = fake_bytes();
        let jf = start_fake_jellyfin(bytes).await;
        let relay = spawn_relay(
            Some(reference(SERVER_ID, SLOW_ITEM)),
            vec![credential(&format!("http://{}", jf.addr), SERVER_ID, TOKEN)],
            None,
        )
        .await;
        let mut socket = TcpStream::connect(relay.addr).await.unwrap();
        socket
            .write_all(
                format!(
                    "GET /j/default/{TOKEN}/{SLOW_ITEM} HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut got = 0u64;
        let mut buf = vec![0u8; 16 * 1024];
        while got <= 64 * 1024 {
            let n = socket.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            got += n as u64;
        }
        assert!(got > 64 * 1024, "streamed enough before dropping");
        // The viewer goes away: the upstream transfer must stop.
        let _ = socket.shutdown().await;
        drop(socket);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !jf.aborted.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "upstream transfer was not aborted after the viewer left"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let served = relay.session_bytes.load(Ordering::SeqCst);
        assert!(served > 0);
        assert!(served < 1_000_000_000);
    }
}
