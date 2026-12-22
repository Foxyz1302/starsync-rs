// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/media_endpoint.rs
//! Hosted file streaming: port of `packages/server/lib/src/media_endpoint.dart`
//! (SRV-12), the `/m/...` routes of the server.
//!
//! The pure Range table (`MediaGate`, `MediaResolution`, `resolveMediaRequest`,
//! `MediaLog`, `RangeRequest`, `first_range_header`, `contentTypeForFile`)
//! lives in [`starsync_core::range`] (CORE-31); this module mounts it as axum
//! routes:
//!
//! - [`session_media_router`]: `GET /m/{sid}/{token}/{name}` — the session's
//!   host file, gated by the viewer's token (410 unknown session, 401 bad
//!   token, 503 no file + `Retry-After: 2`), served through the Range table
//!   with bytes counted as they are actually streamed
//!   (`Session.addBytes`). Parity sources: the live-route group of
//!   `packages/server/test/media_endpoint_test.dart`, the Range table in
//!   `docs/ARCHITECTURE.md` ("Host local file") and the endpoint section of
//!   `docs/PROTOCOL.md`.
//! - [`media_file_router`]: a fixed file under a fixed route
//!   (`mountMediaRoute`, default `/m/file`), the byte-exact test route.
//! - [`close_when_asked`]: says `connection: close` on a response to a
//!   request that asked for it (ffmpeg always does). dart:io closes such a
//!   connection after the response but, behind relic, without saying so;
//!   ffmpeg (8.x) then sends its next seek on that dead connection after
//!   reading a range to its end (an mp4's tail) and the seek fails for good
//!   ("size -38"). Applied server-wide in Dart (`_app.use('/',
//!   closeWhenAsked)`), so the sync server layers it over the whole router
//!   with [`apply_close_when_asked`].
//! - [`MediaRequestLog`]: the throttled per-member request log
//!   (`MediaRequestLog` in the Dart endpoint: burst 4 per 30 s window per
//!   member, route and outcome).
//!
//! Scope notes, matching the Dart reference:
//! - The routes are mounted GET-only. The log records the method verbatim
//!   (lowercased, like Relic's `req.method.name`); there is no HEAD branch
//!   and `If-Range` is ignored.
//! - The endpoint takes the first range of the typed Range header and keeps
//!   the unit ([`starsync_core::range::first_range_header`]): a multi-range
//!   request serves its first range, a non-`bytes` unit gets 416, a raw
//!   header that cannot be typed at all resolves like a request without a
//!   Range (200 full).
//! - Session state reaches the routes through the [`MediaSessions`] trait
//!   (`SessionMap`/`Session` in `packages/server/lib/src/session.dart`); the
//!   hub (`hub.rs`) implements it against the live sessions.

use std::io::SeekFrom;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::header;
use axum::http::{HeaderMap, HeaderValue, Method};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use axum::{BoxError, Router};
use bytes::{Bytes, BytesMut};
use chrono::{DateTime, Local};
use futures_util::Stream;
use parking_lot::Mutex;
use starsync_core::logging::{LogThrottle, create_logger};
use starsync_core::range::{
    MediaGate, MediaLog, MediaResolution, first_range_header, resolve_media_request,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// Bytes read from the file per streamed chunk. dart:io's `openRead` emits
/// chunks as they come off the disk (64 KiB at a time in practice).
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// The mounted session media route (`/m/:sid/:token/:name` in Dart).
pub const SESSION_MEDIA_PATTERN: &str = "/m/{sid}/{token}/{name}";

/// The session's hosted file, as far as the route needs to know it
/// (`SessionMedia` in `session.dart`: the fields behind `media.file`).
#[derive(Debug, Clone)]
pub struct HostedMedia {
    /// Display name (`media.name`): decides the `Content-Type`.
    pub name: String,
    /// Byte count the Range table resolves against (`media.size`).
    pub size: i64,
    /// The file on the host's disk (`media.file`).
    pub file: PathBuf,
}

/// What the `/m/...` routes need from the server's session map
/// (`SessionMap` + `Session` in `packages/server/lib/src/session.dart`).
pub trait MediaSessions: Send + Sync + 'static {
    /// `sessions.get(sid)` then `session.gate(token)`: `Gone` for an unknown
    /// session, `Unauthorized` for a bad or unknown viewer token.
    fn gate(&self, sid: &str, token: &str) -> MediaGate;

    /// The session's hosted file (`session.media.file`); `None` answers 503
    /// + `Retry-After: 2` (`MediaGate.offline`).
    fn media(&self, sid: &str) -> Option<HostedMedia>;

    /// `session.addBytes(token, n)`: bytes actually handed to the socket.
    /// mpv often asks for `bytes=N-` and drops the connection early, so the
    /// requested range overcounts.
    fn add_bytes(&self, sid: &str, token: &str, n: i64);

    fn byte_sink(self: Arc<Self>, sid: String, token: String) -> crate::session::ByteSink {
        Box::new(move |n| self.add_bytes(&sid, &token, i64::try_from(n).unwrap_or(i64::MAX)))
    }
}

/// `onLog` of `mountSessionMediaRoute`: the viewer token plus one request.
pub type OnSessionMediaLog = Arc<dyn Fn(&str, &MediaLog) + Send + Sync>;

/// `onLog` of `mountMediaRoute` (the fixed-file route).
pub type OnMediaLog = Arc<dyn Fn(&MediaLog) + Send + Sync>;

/// Each member's media requests for the log: a few per member, route and
/// outcome every 30 s (mpv reads in many ranges), every failure kind at
/// least once per window. Port of `MediaRequestLog` in the Dart endpoint.
pub struct MediaRequestLog {
    throttle: Mutex<LogThrottle>,
}

impl MediaRequestLog {
    /// `MediaRequestLog()`: burst 4, window 30 s.
    pub fn new() -> Self {
        Self {
            throttle: Mutex::new(LogThrottle::new(4, Duration::from_secs(30))),
        }
    }

    /// `LogThrottle(..., now: ...)` for tests and clocks other than the
    /// local one.
    pub fn with_now(mut self, now: Arc<dyn Fn() -> DateTime<Local> + Send + Sync>) -> Self {
        self.throttle = Mutex::new(LogThrottle::new(4, Duration::from_secs(30)).with_now(now));
        self
    }

    /// `requests(who, log)`: throttles, then logs (`media` logger; warnings
    /// for failures, info otherwise). Dropped lines log nothing.
    pub fn call(&self, who: &str, log: &MediaLog) {
        self.allow(who, log);
    }

    /// The pass decision plus the line it produced: `None` when throttled,
    /// else `""` or `"(n more like this dropped) "`. The key is the member,
    /// the route (the path's first segment) and the outcome (`ok` or the
    /// status), so a failing route keeps its own window.
    pub fn allow(&self, who: &str, log: &MediaLog) -> Option<String> {
        let bad = log.status >= 400;
        let route = log
            .path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .next()
            .unwrap_or_default();
        let outcome = if bad {
            log.status.to_string()
        } else {
            "ok".to_owned()
        };
        let pass = self
            .throttle
            .lock()
            .allow(&format!("{who} {route} {outcome}"))?;
        let line = format!("{pass}{who}: {log}");
        if bad {
            create_logger("media").warning(line);
        } else {
            create_logger("media").info(line);
        }
        Some(pass)
    }
}

impl Default for MediaRequestLog {
    fn default() -> Self {
        Self::new()
    }
}

/// Mounts `GET /m/{sid}/{token}/{name}` (`mountSessionMediaRoute`).
///
/// Merge the returned router into the server's router; layer
/// [`apply_close_when_asked`] over the whole router like Dart's
/// `_app.use('/', closeWhenAsked)`.
pub fn session_media_router(
    sessions: Arc<dyn MediaSessions>,
    on_log: Option<OnSessionMediaLog>,
) -> Router {
    Router::new()
        .route(SESSION_MEDIA_PATTERN, get(session_media_handler))
        .with_state(SessionMediaState { sessions, on_log })
}

#[derive(Clone)]
struct SessionMediaState {
    sessions: Arc<dyn MediaSessions>,
    on_log: Option<OnSessionMediaLog>,
}

async fn session_media_handler(
    State(state): State<SessionMediaState>,
    method: Method,
    Path((sid, token, _name)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let started = Instant::now();
    let gate = state.sessions.gate(&sid, &token);
    if gate != MediaGate::Ok {
        return gated_response(&resolve_media_request(None, 1, "x", gate));
    }
    let Some(media) = state.sessions.media(&sid) else {
        return gated_response(&resolve_media_request(None, 1, "x", MediaGate::Offline));
    };
    let range_header = typed_range_header(&headers);
    let resolution = resolve_media_request(
        range_header.as_deref(),
        media.size,
        &media.name,
        MediaGate::Ok,
    );
    // The token never reaches the log path.
    let path = format!("/m/{sid}/{}", media.name);
    let emit = |bytes_written: i64| {
        if let Some(on_log) = state.on_log.as_ref() {
            on_log(
                &token,
                &MediaLog {
                    method: method.as_str().to_ascii_lowercase(),
                    path: path.clone(),
                    range_header: range_header.clone(),
                    status: resolution.status,
                    bytes_written,
                    duration_ms: started.elapsed().as_millis() as i64,
                },
            );
        }
    };
    if resolution.status != 200 && resolution.status != 206 {
        emit(0);
        return gated_response(&resolution);
    }
    let end = resolution.end.unwrap_or(media.size - 1);
    let byte_count = end - resolution.start + 1;
    emit(byte_count);
    let stream = media_read_stream(
        media.file,
        resolution.start as u64,
        byte_count as u64,
        Some((state.sessions, sid, token)),
    );
    headers_response(&resolution, Body::from_stream(stream))
}

/// Mounts a fixed file under a fixed GET route (`mountMediaRoute`; Dart
/// defaults to `/m/file`, the media endpoint tests byte-exact route).
pub fn media_file_router(
    route: &str,
    file: impl Into<PathBuf>,
    on_log: Option<OnMediaLog>,
) -> Router {
    let state = MediaFileState {
        route: route.to_owned(),
        file: file.into(),
        on_log,
    };
    Router::new()
        .route(route, get(media_file_handler))
        .with_state(state)
}

#[derive(Clone)]
struct MediaFileState {
    route: String,
    file: PathBuf,
    on_log: Option<OnMediaLog>,
}

async fn media_file_handler(
    State(state): State<MediaFileState>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let started = Instant::now();
    let Ok(meta) = tokio::fs::metadata(&state.file).await else {
        // dart:io `file.length()` throws and Relic answers a plain error.
        return plain_status_response(500);
    };
    let size = meta.len() as i64;
    let name = state
        .file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let range_header = typed_range_header(&headers);
    let resolution = resolve_media_request(range_header.as_deref(), size, &name, MediaGate::Ok);
    let emit = |bytes_written: i64| {
        if let Some(on_log) = state.on_log.as_ref() {
            on_log(&MediaLog {
                method: method.as_str().to_ascii_lowercase(),
                path: state.route.clone(),
                range_header: range_header.clone(),
                status: resolution.status,
                bytes_written,
                duration_ms: started.elapsed().as_millis() as i64,
            });
        }
    };
    if resolution.status != 200 && resolution.status != 206 {
        emit(0);
        return gated_response(&resolution);
    }
    let end = resolution.end.unwrap_or(size - 1);
    let byte_count = end - resolution.start + 1;
    emit(byte_count);
    let stream = media_read_stream(state.file, resolution.start as u64, byte_count as u64, None);
    headers_response(&resolution, Body::from_stream(stream))
}

/// The endpoint's typed-header reduction: the framework hands the `Range`
/// header over typed or not at all; a header that cannot be typed reduces to
/// `None`, which the route serves like a request without a Range (200 full).
fn typed_range_header(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::RANGE)?.to_str().ok()?;
    first_range_header(raw)
}

/// Error/gated response: the resolution's status and headers with the plain
/// `status <code>` body (`_gatedResponse` / the non-200-or-206 branch).
fn gated_response(resolution: &MediaResolution) -> Response {
    headers_response(
        resolution,
        Body::from(format!("status {}", resolution.status)),
    )
}

fn plain_status_response(status: u16) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Body::from(format!("status {status}")))
        .expect("static headers build")
}

/// The response shape of a resolution: status plus every header it carries,
/// in construction order (accept-ranges, content-type, then
/// content-range/content-length or retry-after).
fn headers_response(resolution: &MediaResolution, body: Body) -> Response {
    let mut builder = Response::builder().status(resolution.status);
    for (name, value) in &resolution.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    builder
        .body(body)
        .expect("media resolution headers are valid")
}

/// Streams `[start, start + length)` off `path` in chunks, counting each
/// chunk as it is produced when `accounting` carries the session
/// (`session.addBytes`): mpv often asks for `bytes=N-` and drops the
/// connection early, so the requested range overcounts.
///
/// The file opens lazily inside the stream: an open or seek error breaks the
/// body after the headers went out, like dart:io's `openRead` erroring.
fn media_read_stream(
    path: PathBuf,
    start: u64,
    length: u64,
    accounting: Option<(Arc<dyn MediaSessions>, String, String)>,
) -> impl Stream<Item = Result<Bytes, BoxError>> + Send {
    struct MediaReadState {
        path: PathBuf,
        file: Option<tokio::fs::File>,
        offset: u64,
        remaining: u64,
        accounting: Option<crate::session::ByteSink>,
    }

    futures_util::stream::unfold(
        MediaReadState {
            path,
            file: None,
            offset: start,
            remaining: length,
            accounting: accounting.map(|(sessions, sid, token)| sessions.byte_sink(sid, token)),
        },
        |mut state| async move {
            if state.remaining == 0 {
                return None;
            }
            if state.file.is_none() {
                let mut file = match tokio::fs::File::open(&state.path).await {
                    Ok(file) => file,
                    Err(error) => return Some((Err(error.into()), state)),
                };
                if let Err(error) = file.seek(SeekFrom::Start(state.offset)).await {
                    return Some((Err(error.into()), state));
                }
                state.file = Some(file);
            }
            let want = usize::try_from(state.remaining)
                .unwrap_or(usize::MAX)
                .min(READ_CHUNK_BYTES);
            // read_buf initializes only the bytes read. Bound the reader
            // explicitly in case the allocator provides extra capacity.
            let mut chunk = BytesMut::with_capacity(want);
            match state
                .file
                .as_mut()
                .expect("file is open")
                .take(want as u64)
                .read_buf(&mut chunk)
                .await
            {
                // The file ended before the promised length: end the body
                // (the content-length then breaks the connection, like
                // dart:io's stream ending short).
                Ok(0) => None,
                Ok(read) => {
                    let read = read as u64;
                    state.offset += read;
                    state.remaining -= read;
                    if let Some(sent) = &state.accounting {
                        sent(read);
                    }
                    Some((Ok(chunk.freeze()), state))
                }
                Err(error) => Some((Err(error.into()), state)),
            }
        },
    )
}

/// Says `connection: close` on a response to a request that asked for it
/// (ffmpeg always does); other responses pass through untouched. The tower
/// middleware of `closeWhenAsked` in the Dart endpoint.
pub async fn close_when_asked(req: Request, next: Next) -> Response {
    let asked = req
        .headers()
        .get(header::CONNECTION)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("close"))
        })
        .unwrap_or(false);
    let mut response = next.run(req).await;
    if asked {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

/// Layers [`close_when_asked`] over a whole router (Dart's
/// `_app.use('/', closeWhenAsked)`).
pub fn apply_close_when_asked(router: Router) -> Router {
    router.layer(middleware::from_fn(close_when_asked))
}
