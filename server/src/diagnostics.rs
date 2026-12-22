// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/diagnostics.rs
//! `POST /l/<sid>/<token>`: a member's diagnostics batch ([`DiagBatch`],
//! gzip) into the session log; `GET /l/<sid>/<token>?hours=N`: the session
//! log of the last N hours (gzip text), for any member. Without a session
//! log (a server with no log folder, the solo session) batches are taken
//! and dropped, and the GET is 404.
//!
//! Port of `mountSessionLogRoutes` in
//! `packages/server/lib/src/session_log.dart` (PROTOCOL "Diagnostics",
//! ARCHITECTURE "Logging") from relic to axum. The hub pieces the routes
//! need are the [`DiagHub`] callbacks, so the real hub implementation can
//! be wired in the integration pass without this module knowing it.

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::header;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{DateTime, Local, TimeDelta};
use flate2::Compression;
use flate2::write::GzEncoder;
use http_body_util::BodyExt;
use parking_lot::Mutex;
use starsync_core::constants::{
    DIAG_BATCH_BYTES, DIAG_BYTES_PER_MIN, DIAG_DECODED_BYTES, DIAG_POSTS_PER_MIN,
};
use starsync_core::diag_share::{DiagBatch, NowFn};

use crate::session_log::SessionLog;

/// The route both methods mount (axum 0.8 path syntax; Dart `/l/:sid/:token`).
pub const SESSION_LOG_ROUTE: &str = "/l/{sid}/{token}";

/// The hour window of `GET /l/...` without `hours` (Dart's default).
pub const DEFAULT_HOURS: i64 = 6;

/// The `hours` range of the GET (Dart `clamp(1, 24 * 7)`).
pub const MAX_HOURS: i64 = 24 * 7;

/// Dart's per-member rate cap table size: pruned against the session's
/// tokens once it passes this many entries.
const RATE_TABLE_MAX: usize = 500;

/// A member for the log (Dart `ViewerToken` as the routes see it): the
/// token itself and its cleaned name.
pub struct DiagMember {
    pub token: String,
    pub name: String,
}

/// The hub pieces the diagnostics routes need (Dart's `ServerHub`).
/// Implemented by the real hub in the integration pass.
pub trait DiagHub: Send + Sync + 'static {
    /// Dart `member(req)`: the session for `sid` exists and `gate(token)`
    /// is `MediaGate.ok` there; `None` is a 401.
    fn member(&self, sid: &str, token: &str) -> Option<DiagMember>;

    /// Dart `hub.who(token)`: `name (id)` for the log, never the token.
    fn who(&self, token: &str) -> String;

    /// Dart `hub.session.tokens.containsKey(token)` (the default session),
    /// used to prune stale rate entries.
    fn session_has_token(&self, token: &str) -> bool;
}

/// Dart's `SessionLog? Function()` parameter: where the routes find the
/// current session log, `None` on a server that keeps none.
pub type DiagLogSource = Arc<dyn Fn() -> Option<Arc<SessionLog>> + Send + Sync>;

/// Dart `_Rate`: this member's posts and unpacked line bytes in the
/// current minute.
struct DiagRate {
    start: DateTime<Local>,
    posts: u32,
    bytes: usize,
}

struct DiagState {
    hub: Arc<dyn DiagHub>,
    session_log: DiagLogSource,
    rates: Mutex<HashMap<String, DiagRate>>,
    exports: Arc<tokio::sync::Semaphore>,
    uploads: Arc<tokio::sync::Semaphore>,
    now: NowFn,
}

/// Dart `mountSessionLogRoutes(app, hub, sessionLog)`: the two routes on a
/// fresh router (merge it into the server's).
pub fn mount_session_log_routes(hub: Arc<dyn DiagHub>, session_log: DiagLogSource) -> Router {
    mount_session_log_routes_with_now(hub, session_log, Arc::new(Local::now))
}

/// `mount_session_log_routes` with an injectable clock for tests (Dart used
/// `DateTime.now()` directly in the routes).
pub fn mount_session_log_routes_with_now(
    hub: Arc<dyn DiagHub>,
    session_log: DiagLogSource,
    now: NowFn,
) -> Router {
    let state = Arc::new(DiagState {
        hub,
        session_log,
        rates: Mutex::new(HashMap::new()),
        // A scan can read the whole retained log. Bound concurrent work even
        // when clients disconnect while a blocking task is still running.
        exports: Arc::new(tokio::sync::Semaphore::new(1)),
        uploads: Arc::new(tokio::sync::Semaphore::new(4)),
        now,
    });
    Router::new()
        .route(
            SESSION_LOG_ROUTE,
            get(get_session_log).post(post_diag_batch),
        )
        .with_state(state)
}

/// Dart `member(req)` + the POST handler. The body is the gzip of a
/// [`DiagBatch`]; a body over [`DIAG_BATCH_BYTES`] (read cap) or one
/// unpacking past [`DIAG_DECODED_BYTES`] is 413, anything else unreadable
/// is 400; per member at most [`DIAG_POSTS_PER_MIN`] posts and
/// [`DIAG_BYTES_PER_MIN`] line bytes per minute (429, retry after 30 s);
/// success is 204, also on a server that keeps no session log (the batch
/// is dropped).
async fn post_diag_batch(
    State(st): State<Arc<DiagState>>,
    Path((sid, token)): Path<(String, String)>,
    req: Request,
) -> Response {
    let Some(viewer) = st.hub.member(&sid, &token) else {
        return status_response(StatusCode::UNAUTHORIZED, None);
    };
    // Dart `req.read(maxLength: diagBatchBytes)`: any failure is 413.
    let body = match read_body_capped(req.into_body(), DIAG_BATCH_BYTES).await {
        Ok(body) => body,
        Err(()) => return status_response(StatusCode::PAYLOAD_TOO_LARGE, None),
    };
    let permit = st.uploads.clone().acquire_owned().await.unwrap();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        process_batch(&st, viewer, &body)
    })
    .await
    .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn process_batch(st: &DiagState, viewer: DiagMember, body: &[u8]) -> Response {
    // Dart `DiagBatch.decode(body)` with its default cap: at most
    // DIAG_DECODED_BYTES unpacked (`decode` itself is `decode_with_max`).
    let batch = match DiagBatch::decode_with_max(body, DIAG_DECODED_BYTES) {
        Ok(batch) => batch,
        Err(e) => {
            let code = if e.message == "too large" {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            return status_response(code, Some("bad batch"));
        }
    };
    let now = (st.now)();
    {
        let mut rates = st.rates.lock();
        if rates.len() > RATE_TABLE_MAX {
            rates.retain(|k, _| st.hub.session_has_token(k));
        }
        let rate = rates
            .entry(viewer.token.clone())
            .or_insert_with(|| DiagRate {
                start: (st.now)(),
                posts: 0,
                bytes: 0,
            });
        if now - rate.start >= TimeDelta::try_minutes(1).unwrap_or(TimeDelta::MAX) {
            rate.start = now;
            rate.posts = 0;
            rate.bytes = 0;
        }
        let size: usize = batch.lines.iter().map(|l| l.size()).sum();
        if rate.posts >= DIAG_POSTS_PER_MIN || rate.bytes.saturating_add(size) > DIAG_BYTES_PER_MIN
        {
            return too_many();
        }
        rate.posts += 1;
        rate.bytes += size;
    }
    let Some(log) = (st.session_log)() else {
        return StatusCode::NO_CONTENT.into_response();
    };
    log.take_batch(
        &viewer.token,
        &st.hub.who(&viewer.token),
        &viewer.name,
        &batch,
    );
    StatusCode::NO_CONTENT.into_response()
}

/// Dart's GET handler: the session log of the last `hours` (1 to 168,
/// default 6) as gzip of UTF-8 text, for any member.
async fn get_session_log(
    State(st): State<Arc<DiagState>>,
    Path((sid, token)): Path<(String, String)>,
    uri: Uri,
) -> Response {
    let permit = st.exports.clone().acquire_owned().await.unwrap();
    if st.hub.member(&sid, &token).is_none() {
        return status_response(StatusCode::UNAUTHORIZED, None);
    }
    let Some(log) = (st.session_log)() else {
        return status_response(
            StatusCode::NOT_FOUND,
            Some("this server keeps no session log"),
        );
    };
    let hours = query_hours(&uri);
    let Ok(gz) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let text = log.recent(Duration::from_secs(hours as u64 * 3600));
        gzip_bytes(text.as_bytes())
    })
    .await
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/gzip"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        gz,
    )
        .into_response()
}

/// Dart `int.tryParse(query['hours']) ?? 6`, clamped to 1..=168 (a
/// duplicated `hours` behaves like Dart's query map: the last wins).
fn query_hours(uri: &Uri) -> i64 {
    let mut hours: Option<i64> = None;
    if let Some(q) = uri.query() {
        for pair in q.split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            if k == "hours" {
                if let Ok(h) = v.parse::<i64>() {
                    hours = Some(h);
                }
            }
        }
    }
    hours.unwrap_or(DEFAULT_HOURS).clamp(1, MAX_HOURS)
}

/// Dart `req.read(maxLength)`: the whole body, `Err` once it passes `max`
/// or the read fails. Reads the raw frames, so the cap here is the only one
/// (axum's extractor body limit does not apply).
async fn read_body_capped(body: Body, max: usize) -> Result<Vec<u8>, ()> {
    let mut body = body;
    let mut out: Vec<u8> = Vec::new();
    loop {
        let frame = match body.frame().await {
            Some(Ok(frame)) => frame,
            Some(Err(_)) => return Err(()),
            None => break,
        };
        match frame.into_data() {
            Ok(data) => {
                if out.len().saturating_add(data.len()) > max {
                    return Err(());
                }
                out.extend_from_slice(&data);
            }
            Err(_) => continue, // trailers
        }
    }
    Ok(out)
}

/// Dart `gzip.encode` (the GET body).
fn gzip_bytes(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(data)
        .expect("writing to a Vec buffer does not fail");
    encoder
        .finish()
        .expect("finishing a Vec buffer does not fail")
}

/// Dart `status(code, [why])`: the code with `why`, else `status <code>`,
/// as the body.
fn status_response(code: StatusCode, why: Option<&str>) -> Response {
    let body = why
        .map(str::to_owned)
        .unwrap_or_else(|| format!("status {}", code.as_u16()));
    (code, body).into_response()
}

/// Dart's 429: `too many`, try again in 30 s.
fn too_many() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, "30")],
        "too many",
    )
        .into_response()
}
