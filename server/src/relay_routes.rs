// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-server/src/relay_routes.rs
//! Relay routes and the server-side relay lifecycle.
//!
//! Port of `packages/server/lib/src/relay_routes.dart` (SRV-14/SRV-15):
//!
//! - `GET /r/<sid>/<token>/<key>/<name>`: the relayed file (one file), Range
//!   as for `/m`;
//! - `GET /r/<sid>/<token>/<key>/<i>/<name>`: track `i` of a media with
//!   tracks; for a pieces track its VOD media playlist;
//! - `GET /r/<sid>/<token>/<key>/<i>/p/<j>`: piece `j` of pieces track `i`,
//!   whole with Range inside a piece;
//! - `GET /r/<sid>/<token>/source`: the source member's relay channel
//!   (`?q=<queueId>` for a warm relay of Up next).
//!
//! [`ActiveRelay`] is the relay of one media: one buffer per track
//! ([`RelayBuffer`] for bytes, [`PieceBuffer`] for pieces), the source
//! channel or server fetch feeding them, and the live/rate/need state the
//! hub reads. Wire behavior, close codes, messages, log lines and status
//! responses follow the Dart reference.
//!
//! Integration API: [`RelayRoutes`]/`relay_router`/`add_relay_routes` mount
//! the routes on an axum [`Router`]. [`RelaySessions`] is the session lookup
//! the routes need (`gate` must return [`MediaGate::Gone`] for an unknown
//! session id and [`MediaGate::Unauthorized`] for a bad token; `add_bytes`
//! credits served bytes). [`ActiveRelay`] constructors and methods mirror the
//! Dart factories and fields so `hub.rs`/`sync_server.rs` can drive them.
//!
//! Notes on the Rust mapping:
//! - `ActiveRelay` uses interior mutability (`parking_lot::Mutex`) because
//!   the fetch task and the source channel share it through an `Arc`.
//! - [`RelayTrackBuffer`] is an enum over the concrete [`RelayBuffer`] and
//!   [`PieceBuffer`] handles (both are cheap clones); it delegates to their
//!   actual APIs.
//! - The Dart `ActiveRelay` callback `onLiveChanged: void Function()` receives
//!   `&ActiveRelay` here, so the hub can react without a circular `Arc`.
//! - The byte viewer answer returns an axum streaming response whose headers
//!   are delayed until the first body bytes or the 4 s header wait (then
//!   `connection: close`, `content-length` and the Range headers). The raw
//!   HTTP/1.1 writer used by the Dart reference (and by the loopback shared
//!   source) is exported as [`write_relay_range`].

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, RawQuery};
use axum::http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, RANGE, RETRY_AFTER,
};
use axum::http::{HeaderMap, HeaderName, Method, StatusCode};
use axum::response::Response;
use axum::routing::get;
use bytes::Bytes;
use chrono::Utc;
use futures_util::SinkExt;
use futures_util::stream::{self, Stream, StreamExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use url::Url;

use starsync_core::constants::RelayConstants;
use starsync_core::link_probe::{LinkRelayMedia, YtDlpResolver};
use starsync_core::logging::{LogThrottle, create_logger, log_url};
use starsync_core::relay::{RelayMedia, RelayTrack, decode_relay_frame, relay_track_specs};
use starsync_core::relay_pieces::RelayPieceList;

use crate::piece_buffer::PieceBuffer;
use crate::relay_buffer::{
    ChannelRelayFeed, RelayBuffer, RelayBufferOptions, RelayFeed, RelayRead, RelayReadError,
};
use crate::relay_stats::{FeedClock, SourceRate, round_rate};

// Re-exported helpers callers need alongside the routes.
pub use starsync_core::protocol::{CloseCodes, MediaRelay, RelayTrackSpec};
pub use starsync_core::range::{
    MediaGate, MediaLog, MediaResolution, RangeRequest, content_type_for_file, first_range_header,
    resolve_media_request,
};
pub use starsync_core::relay::{
    relay_budgets, relay_budgets_with, relay_url_name, relay_viewer_url,
};

/// The playlist content type viewers get from a pieces track.
pub const PLAYLIST_CONTENT_TYPE: &str = "application/vnd.apple.mpegurl";
/// The content type of a whole relayed piece.
pub const OCTET_STREAM_CONTENT_TYPE: &str = "application/octet-stream";

/// Logs a message on the relay logger (`createLogger('relay')`).
fn log_info(message: &str) {
    create_logger("relay").info(message);
}

fn log_warning(message: &str) {
    create_logger("relay").warning(message);
}

fn log_fine(message: &str) {
    create_logger("relay").fine(message);
}

// ------------------------------------------------------------------ helpers

/// Bytes per second a pieces track is assumed to need before its first
/// pieces arrive: 4 Mbit/s for video, 160 kbit/s for audio.
fn pieces_rate(kind: &str) -> f64 {
    if kind == "audio" { 20_000.0 } else { 500_000.0 }
}

/// The first `Range` value of a raw header, formatted the way the typed
/// header the Dart route receives would be: the unit and the first range
/// only. `None` when the raw header cannot be typed (then the request is
/// served as a full 200, like the Dart endpoint).
pub fn media_range_header(raw: Option<&str>) -> Option<String> {
    raw.and_then(first_range_header)
}

/// The `q` query parameter of the source channel (`?q=<queueId>`), last
/// value winning like Dart's `Uri.queryParameters`.
pub fn query_queue_id(raw_query: Option<&str>) -> Option<String> {
    let raw_query = raw_query?;
    url::form_urlencoded::parse(raw_query.as_bytes())
        .filter(|(key, _)| key == "q")
        .last()
        .map(|(_, value)| value.into_owned())
}

/// Dart `int.tryParse` for the decimal shapes a route parameter can carry.
fn parse_dart_int(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    let (negative, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => match trimmed.strip_prefix('+') {
            Some(rest) => (false, rest),
            None => (false, trimmed),
        },
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value: i64 = digits.parse().ok()?;
    if negative {
        value.checked_neg()
    } else {
        Some(value)
    }
}

/// The track number of a `/<track>/<name>` or `/<track>/p/<piece>` path:
/// `int.tryParse(seg) ?? -1`.
pub fn parse_track_param(seg: &str) -> i64 {
    parse_dart_int(seg).unwrap_or(-1)
}

/// The piece index of a `p/<piece>` path (before the range check against the
/// track's piece count): `int.tryParse(piece)`.
pub fn parse_piece_index(piece: &str) -> Option<i64> {
    parse_dart_int(piece)
}

/// The log path of a viewer request (the token is never logged):
/// `/r/<sid>/<key>/`, `/r/<sid>/<key>/<track>/`, or
/// `/r/<sid>/<key>/<track>/p/<piece>`.
pub fn viewer_log_path(sid: &str, key: &str, track: Option<i64>, piece: Option<&str>) -> String {
    match (track, piece) {
        (None, None) => format!("/r/{sid}/{key}/"),
        (Some(track), None) => format!("/r/{sid}/{key}/{track}/"),
        (Some(track), Some(piece)) => format!("/r/{sid}/{key}/{track}/p/{piece}"),
        (None, Some(piece)) => format!("/r/{sid}/{key}/p/{piece}"),
    }
}

/// The HTTP reason phrase the raw relay answer uses (`_reason`).
pub fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        _ => "Status",
    }
}

/// The current time in HTTP-date (RFC 1123) form (`HttpDate.format`).
pub fn http_date_now() -> String {
    Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// The raw HTTP/1.1 head [`write_relay_range`] sends: status line, date,
/// the resolution's headers (without `content-length`/`connection`), then
/// `content-length` and `connection: close`.
pub fn range_head(
    status: u16,
    headers: &IndexMap<String, String>,
    length: u64,
    date: &str,
) -> String {
    let mut head = String::new();
    head.push_str(&format!("HTTP/1.1 {status} {}\r\n", reason_phrase(status)));
    head.push_str(&format!("date: {date}\r\n"));
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-length") || name.eq_ignore_ascii_case("connection") {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!(
        "content-length: {length}\r\nconnection: close\r\n\r\n"
    ));
    head
}

/// The response headers of a relayed byte range: the resolution's headers
/// without `content-length`/`connection`, plus this range's
/// `content-length` and `connection: close`.
pub fn range_response_headers(headers: &IndexMap<String, String>, length: u64) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if lower == "content-length" || lower == "connection" {
            continue;
        }
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(lower.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            out.insert(header_name, header_value);
        }
    }
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        out.insert(CONTENT_LENGTH, value);
    }
    out.insert(CONNECTION, HeaderValue::from_static("close"));
    out
}

fn status_code(status: u16) -> StatusCode {
    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn response_with_headers(status: u16, headers: &IndexMap<String, String>, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status_code(status);
    let map = response.headers_mut();
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(lower.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            map.insert(header_name, header_value);
        }
    }
    response
}

fn plain_response(status: u16) -> Response {
    let mut response = Response::new(Body::from(format!("status {status}")));
    *response.status_mut() = status_code(status);
    response
}

fn not_connected_response() -> Response {
    let mut response = Response::new(Body::from("relay source not connected"));
    *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
    response
        .headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from_static("2"));
    response
}

fn playlist_response(playlist: String) -> Response {
    let length = playlist.len();
    let mut response = Response::new(Body::from(playlist));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static(PLAYLIST_CONTENT_TYPE),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        headers.insert(CONTENT_LENGTH, value);
    }
    response
}

static READ_FAIL_THROTTLE: OnceLock<Mutex<LogThrottle>> = OnceLock::new();

/// A viewer's read of a relay broke (the source never sent the bytes).
fn read_fails(token: &str, what: &str) {
    let pass = {
        let mut throttle = READ_FAIL_THROTTLE
            .get_or_init(|| Mutex::new(LogThrottle::new(3, Duration::from_secs(30))))
            .lock();
        throttle.allow(token)
    };
    if let Some(pass) = pass {
        log_warning(&format!("{pass}relay read for a viewer broke: {what}"));
    }
}

// ------------------------------------------------------------- track info

/// One track as the source (or the fetcher) described it: its kind, a byte
/// size or a piece list.
#[derive(Clone, Debug)]
struct TrackInfo {
    kind: String,
    size: Option<u64>,
    pieces: Option<Arc<RelayPieceList>>,
}

/// A source's `info` as a whole: its tracks, and the optional `name` and
/// `duration` it gives.
#[derive(Clone, Debug)]
struct SourceInfo {
    tracks: Vec<TrackInfo>,
    name: String,
    duration: f64,
}

fn same_info(a: &SourceInfo, b: &SourceInfo) -> bool {
    if a.tracks.len() != b.tracks.len() {
        return false;
    }
    for (x, y) in a.tracks.iter().zip(&b.tracks) {
        if x.kind != y.kind || x.size != y.size || (x.pieces.is_none() != y.pieces.is_none()) {
            return false;
        }
        if let (Some(px), Some(py)) = (&x.pieces, &y.pieces) {
            if !px.as_ref().same_shape(py.as_ref()) {
                return false;
            }
        }
    }
    if !a.name.is_empty() && !b.name.is_empty() && a.name != b.name {
        return false;
    }
    if a.duration > 0.0 && b.duration > 0.0 && (a.duration - b.duration).abs() > 0.5 {
        return false;
    }
    true
}

fn source_info(json: &Map<String, Value>, tracks: Vec<TrackInfo>) -> SourceInfo {
    let name = json
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let duration = json
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(0.0);
    SourceInfo {
        tracks,
        name,
        duration,
    }
}

/// The tracks of a channel's `info` frame (`size`, or `tracks[]` each with a
/// `size` or, `"as":"pieces"`, a piece list), or `None` when malformed.
fn info_tracks(json: &Map<String, Value>) -> Option<Vec<TrackInfo>> {
    if let Some(Value::Number(number)) = json.get("size") {
        if let Some(size) = number.as_i64() {
            if size > 0 {
                return Some(vec![TrackInfo {
                    kind: String::new(),
                    size: Some(size as u64),
                    pieces: None,
                }]);
            }
            return None;
        }
    }
    let Value::Array(list) = json.get("tracks")? else {
        return None;
    };
    if list.is_empty() || list.len() > MediaRelay::MAX_TRACKS {
        return None;
    }
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let track = item.as_object()?;
        let kind = track.get("kind").and_then(Value::as_str)?;
        if !MediaRelay::TRACK_KINDS.contains(&kind) {
            return None;
        }
        let kind = kind.to_string();
        if track.get("as").and_then(Value::as_str) == Some("pieces") {
            let pieces = RelayPieceList::from_json(item)?;
            out.push(TrackInfo {
                kind,
                size: None,
                pieces: Some(Arc::new(pieces)),
            });
        } else {
            let size = track.get("size").and_then(Value::as_i64)?;
            if size <= 0 {
                return None;
            }
            out.push(TrackInfo {
                kind,
                size: Some(size as u64),
                pieces: None,
            });
        }
    }
    Some(out)
}

fn describe_fetched_infos(infos: &[TrackInfo]) -> String {
    infos
        .iter()
        .map(|info| match info.size {
            Some(size) => {
                let label = if info.kind.is_empty() {
                    "file"
                } else {
                    info.kind.as_str()
                };
                format!("{label} {size} bytes")
            }
            None => format!(
                "{} {} pieces",
                info.kind,
                info.pieces.as_ref().map(|p| p.len()).unwrap_or(0)
            ),
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

fn describe_channel_infos(infos: &[TrackInfo]) -> String {
    infos
        .iter()
        .map(|info| match info.size {
            Some(size) => format!("{size} bytes"),
            None => format!(
                "{} pieces",
                info.pieces.as_ref().map(|p| p.len()).unwrap_or(0)
            ),
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

fn compute_budgets(infos: &[TrackInfo], warm: bool) -> Vec<(u64, u64)> {
    let sizes: Vec<u64> = infos
        .iter()
        .map(|info| match info.size {
            Some(size) => size,
            None => {
                let duration = info
                    .pieces
                    .as_ref()
                    .map(|pieces| pieces.duration())
                    .unwrap_or(0.0);
                (pieces_rate(&info.kind) * duration).round().max(0.0) as u64
            }
        })
        .collect();
    if warm {
        relay_budgets_with(
            &sizes,
            RelayConstants::RELAY_WARM_AHEAD_BYTES as u64,
            RelayConstants::RELAY_WARM_BACK_BYTES as u64,
        )
    } else {
        relay_budgets(&sizes)
    }
}

// -------------------------------------------------------------- relay feed

/// A relay feed reading a track in this process (the "server fetches it"
/// mode), feeding a [`RelayTrackBuffer`].
struct LocalTrackFeed {
    track: Arc<RelayTrack>,
    target: RelayTrackBuffer,
    subs: Mutex<HashMap<u64, tokio::task::JoinHandle<()>>>,
}

impl LocalTrackFeed {
    fn new(track: Arc<RelayTrack>, target: RelayTrackBuffer) -> Self {
        Self {
            track,
            target,
            subs: Mutex::new(HashMap::new()),
        }
    }

    fn listen<S, D, E>(&self, id: u64, stream: S)
    where
        S: Stream<Item = Result<D, E>> + Send + 'static,
        D: Into<Bytes> + Send + 'static,
        E: fmt::Display + Send + 'static,
    {
        let target = self.target.clone();
        let handle = tokio::spawn(async move {
            let mut stream = Box::pin(stream);
            while let Some(item) = stream.next().await {
                match item {
                    Ok(chunk) => target.feed_bytes_owned(id, chunk.into()),
                    Err(error) => {
                        target.feed_fail(id, &error.to_string());
                        return;
                    }
                }
            }
            target.feed_end(id);
        });
        let mut subs = self.subs.lock();
        subs.retain(|_, handle| !handle.is_finished());
        let old = subs.insert(id, handle);
        drop(subs);
        if let Some(old) = old {
            old.abort();
        }
    }

    fn abort_all(&self) {
        let handles: Vec<_> = {
            let mut subs = self.subs.lock();
            subs.drain().map(|(_, handle)| handle).collect()
        };
        for handle in handles {
            handle.abort();
        }
    }

    async fn close(&self) {
        self.abort_all();
        if let Some(bytes) = self.track.bytes.as_ref() {
            let _ = bytes.close().await;
        }
        if let Some(pieces) = self.track.pieces.as_ref() {
            let _ = pieces.close().await;
        }
    }
}

impl RelayFeed for LocalTrackFeed {
    fn pull(&self, id: u64, start: u64, end: u64) {
        if let Some(bytes) = self.track.bytes.as_ref() {
            let stream = bytes.read(start, end);
            self.listen(id, stream);
        }
    }

    fn pull_piece(&self, id: u64, index: u64) {
        if let Some(pieces) = self.track.pieces.as_ref() {
            let stream = pieces.read(index);
            self.listen(id, stream);
        }
    }

    fn cancel(&self, id: u64) {
        let handle = self.subs.lock().remove(&id);
        if let Some(handle) = handle {
            handle.abort();
        }
    }
}

// ------------------------------------------------------------- buffers

/// One track's buffer on the server: a [`RelayBuffer`] for bytes or a
/// [`PieceBuffer`] for pieces. Both are cheap clone handles.
#[derive(Clone)]
pub enum RelayTrackBuffer {
    Bytes(RelayBuffer),
    Pieces(PieceBuffer),
}

impl RelayTrackBuffer {
    pub fn is_pieces(&self) -> bool {
        matches!(self, Self::Pieces(_))
    }

    pub fn bytes_buffer(&self) -> Option<RelayBuffer> {
        match self {
            Self::Bytes(buffer) => Some(buffer.clone()),
            Self::Pieces(_) => None,
        }
    }

    pub fn pieces_buffer(&self) -> Option<PieceBuffer> {
        match self {
            Self::Pieces(buffer) => Some(buffer.clone()),
            Self::Bytes(_) => None,
        }
    }

    pub fn live(&self) -> bool {
        match self {
            Self::Bytes(buffer) => buffer.live(),
            Self::Pieces(buffer) => buffer.live(),
        }
    }

    pub fn cached_bytes(&self) -> u64 {
        match self {
            Self::Bytes(buffer) => buffer.cached_bytes(),
            Self::Pieces(buffer) => buffer.cached_bytes(),
        }
    }

    pub fn bytes_from_feed(&self) -> u64 {
        match self {
            Self::Bytes(buffer) => buffer.bytes_from_feed(),
            Self::Pieces(buffer) => buffer.bytes_from_feed(),
        }
    }

    pub fn bytes_to_viewers(&self) -> u64 {
        match self {
            Self::Bytes(buffer) => buffer.bytes_to_viewers(),
            Self::Pieces(buffer) => buffer.bytes_to_viewers(),
        }
    }

    pub fn add_bytes_to_viewers(&self, n: u64) {
        match self {
            Self::Bytes(buffer) => buffer.add_bytes_to_viewers(n),
            Self::Pieces(buffer) => buffer.add_bytes_to_viewers(n),
        }
    }

    /// The byte count of a byte track; `None` for a pieces track.
    pub fn size(&self) -> Option<u64> {
        match self {
            Self::Bytes(buffer) => Some(buffer.size()),
            Self::Pieces(_) => None,
        }
    }

    pub async fn ready(&self) -> bool {
        match self {
            Self::Bytes(buffer) => buffer.ready().await,
            Self::Pieces(buffer) => buffer.ready().await,
        }
    }

    pub fn dispose(&self) {
        match self {
            Self::Bytes(buffer) => buffer.dispose(),
            Self::Pieces(buffer) => buffer.dispose(),
        }
    }

    pub fn set_budgets(&self, ahead: u64, back: u64) {
        match self {
            Self::Bytes(buffer) => buffer.set_budgets(ahead, back),
            Self::Pieces(buffer) => buffer.set_budget(ahead, back),
        }
    }

    pub fn set_clock(&self, clock: FeedClock) {
        match self {
            Self::Bytes(buffer) => buffer.set_clock(clock),
            Self::Pieces(buffer) => buffer.set_clock(clock),
        }
    }

    /// The VOD playlist of a pieces track (cached by the buffer).
    pub fn playlist(&self) -> Option<String> {
        match self {
            Self::Pieces(buffer) => buffer.playlist(),
            Self::Bytes(_) => None,
        }
    }

    /// The shape of a pieces track, once attached.
    pub fn list(&self) -> Option<Arc<RelayPieceList>> {
        match self {
            Self::Pieces(buffer) => buffer.list(),
            Self::Bytes(_) => None,
        }
    }

    /// `viewer` opened a pieces track's playlist.
    pub fn opened(&self, viewer: &str) {
        if let Self::Pieces(buffer) = self {
            buffer.opened(viewer);
        }
    }

    /// Piece `index` of a pieces track, whole, once it is in.
    pub async fn piece(&self, viewer: &str, index: usize) -> Option<Bytes> {
        match self {
            Self::Pieces(buffer) => buffer.piece(viewer, index).await,
            Self::Bytes(_) => None,
        }
    }

    /// Streams `start..=end` of a byte track; `None` for a pieces track.
    pub fn read(
        &self,
        viewer: &str,
        start: u64,
        end: u64,
        on_sent: Option<Box<dyn FnMut(u64) + Send>>,
    ) -> Option<RelayRead> {
        match self {
            Self::Bytes(buffer) => Some(buffer.read(viewer, start, end, on_sent)),
            Self::Pieces(_) => None,
        }
    }

    fn attach(&self, feed: Arc<dyn RelayFeed>, info: &TrackInfo) -> bool {
        match self {
            Self::Bytes(buffer) => {
                if let Some(size) = info.size {
                    buffer.attach(feed, size);
                    true
                } else {
                    false
                }
            }
            Self::Pieces(buffer) => {
                if let Some(pieces) = info.pieces.as_ref() {
                    buffer.attach(feed, pieces.as_ref().clone());
                    true
                } else {
                    false
                }
            }
        }
    }

    fn detach_feed(&self, feed: Arc<dyn RelayFeed>) {
        match self {
            Self::Bytes(buffer) => buffer.detach(feed),
            Self::Pieces(buffer) => buffer.detach(&feed),
        }
    }

    /// A chunk of pull `id` (from the source channel).
    pub fn feed_bytes(&self, id: u64, data: &[u8]) {
        match self {
            Self::Bytes(buffer) => buffer.feed_bytes(id, Bytes::copy_from_slice(data)),
            Self::Pieces(buffer) => buffer.feed_bytes(id, data),
        }
    }

    fn feed_bytes_owned(&self, id: u64, data: Bytes) {
        match self {
            Self::Bytes(buffer) => buffer.feed_bytes(id, data),
            Self::Pieces(buffer) => buffer.feed_bytes(id, &data),
        }
    }

    pub fn feed_end(&self, id: u64) {
        match self {
            Self::Bytes(buffer) => buffer.feed_end(id),
            Self::Pieces(buffer) => buffer.feed_end(id),
        }
    }

    pub fn feed_fail(&self, id: u64, reason: &str) {
        match self {
            Self::Bytes(buffer) => buffer.feed_fail(id, reason),
            Self::Pieces(buffer) => buffer.feed_fail(id, reason),
        }
    }
}

// --------------------------------------------------------- active relay

type LiveCallback = Arc<dyn Fn(&ActiveRelay) + Send + Sync>;
type FailCallback = Arc<dyn Fn(String) + Send + Sync>;

type RelayLookup = Arc<dyn Fn(&str) -> Option<Arc<ActiveRelay>> + Send + Sync>;
type SourceLookup = Arc<dyn Fn(&str, Option<&str>) -> Option<Arc<ActiveRelay>> + Send + Sync>;
type OtherMediaCallback = Arc<dyn Fn(&ActiveRelay) + Send + Sync>;
type MediaLogCallback = Arc<dyn Fn(&str, MediaLog) + Send + Sync>;

enum OutFrame {
    Ack { id: u64, n: u64 },
    Text(String),
    Close {
        code: u16,
        reason: String,
        ack: Option<oneshot::Sender<()>>,
    },
}

#[derive(Clone)]
struct ChannelHandle {
    id: u64,
    out: mpsc::UnboundedSender<OutFrame>,
    closed: watch::Sender<bool>,
}

impl ChannelHandle {
    fn close(&self, code: u16, reason: &str) -> Option<oneshot::Receiver<()>> {
        let (ack_tx, ack_rx) = oneshot::channel();
        let sent = self
            .out
            .send(OutFrame::Close {
                code,
                reason: reason.to_string(),
                ack: Some(ack_tx),
            })
            .is_ok();
        let _ = self.closed.send_replace(true);
        if sent { Some(ack_rx) } else { None }
    }
}

struct RelayState {
    media_id: i64,
    source_token: Option<String>,
    source_id: String,
    warm: bool,
    failed: bool,
    buffers: Vec<RelayTrackBuffer>,
    tracks: Vec<RelayTrackSpec>,
    infos: Option<Vec<TrackInfo>>,
    first_info: Option<SourceInfo>,
    local: Vec<Arc<LocalTrackFeed>>,
    channel: Option<ChannelHandle>,
    channel_feeds: Vec<Arc<dyn RelayFeed>>,
    disposed: bool,
    known: bool,
}

// Pull IDs are opaque to the source. Give each track its own sequence
// (1, 3, 5, ... and 2, 4, 6, ... for two tracks). Keep the counter on the
// buffer across reconnects and promotion. Each sequence stays within the
// positive u32 range carried by the binary header, even at rollover.
fn track_pull_ids(index: usize, count: usize) -> impl Fn() -> u64 + Send + Sync {
    let first = index as u64 + 1;
    let stride = count as u64;
    let period = (u64::from(u32::MAX) - first) / stride + 1;
    let sequence = AtomicU64::new(0);
    move || first + (sequence.fetch_add(1, Ordering::Relaxed) % period) * stride
}

// The selected buffer still validates the active pull, rejecting late frames.
fn pull_track(id: u64, count: usize) -> Option<usize> {
    let id = u32::try_from(id).ok()?.checked_sub(1)?;
    (id as usize).checked_rem(count)
}

/// A relayed media on the server: one buffer per track and where the bytes
/// come from. The relay of the current media (one per relayed swap;
/// [`dispose`](ActiveRelay::dispose) on the next swap or server stop), or the
/// warm relay of Up next's first item ([`warm_from_member`](ActiveRelay::warm_from_member),
/// keyed by `queue_id`), which a swap of that item
/// [`promote`](ActiveRelay::promote)s to the current one, buffer and all.
pub struct ActiveRelay {
    inner: Mutex<RelayState>,
    /// The media it relays; -1 while it is warm.
    pub name: String,
    /// The server reads the link itself.
    pub fetch: bool,
    /// The Up next item it was started for (the warm relay); kept once
    /// promoted, so the `/r/.../<queueId>/...` URLs keep working.
    pub queue_id: Option<String>,
    on_live_changed: LiveCallback,
    on_fail: Mutex<Option<FailCallback>>,
    media: Mutex<Option<Arc<dyn RelayMedia>>>,
    clock: FeedClock,
    rate: Mutex<SourceRate>,
    known_tx: watch::Sender<bool>,
}

impl ActiveRelay {
    #[allow(clippy::too_many_arguments)]
    fn base(
        media_id: i64,
        name: impl Into<String>,
        source_token: Option<String>,
        source_id: impl Into<String>,
        fetch: bool,
        queue_id: Option<String>,
        warm: bool,
        on_live_changed: impl Fn(&ActiveRelay) + Send + Sync + 'static,
        on_fail: Option<FailCallback>,
    ) -> Arc<ActiveRelay> {
        let (known_tx, _) = watch::channel(false);
        let on_live_changed: LiveCallback = Arc::new(on_live_changed);
        Arc::new(ActiveRelay {
            inner: Mutex::new(RelayState {
                media_id,
                source_token,
                source_id: source_id.into(),
                warm,
                failed: false,
                buffers: Vec::new(),
                tracks: Vec::new(),
                infos: None,
                first_info: None,
                local: Vec::new(),
                channel: None,
                channel_feeds: Vec::new(),
                disposed: false,
                known: false,
            }),
            name: name.into(),
            fetch,
            queue_id,
            on_live_changed,
            on_fail: Mutex::new(on_fail),
            media: Mutex::new(None),
            clock: FeedClock::new(),
            rate: Mutex::new(SourceRate::new()),
            known_tx,
        })
    }

    /// Bytes from member `source_token` over its relay channel, as the
    /// `tracks` its swap named (empty: one file).
    pub fn from_member(
        media_id: i64,
        name: impl Into<String>,
        source_token: impl Into<String>,
        tracks: Vec<RelayTrackSpec>,
        source_id: impl Into<String>,
        on_live_changed: impl Fn(&ActiveRelay) + Send + Sync + 'static,
    ) -> Arc<ActiveRelay> {
        let relay = Self::base(
            media_id,
            name,
            Some(source_token.into()),
            source_id,
            false,
            None,
            false,
            on_live_changed,
            None,
        );
        relay.set_tracks(tracks);
        relay
    }

    /// The warm relay of Up next's item `queue_id` fed by member
    /// `source_token` (`None`: the first qualified member to dial in); its
    /// tracks are what the source's first `info` says.
    pub fn warm_from_member(
        queue_id: impl Into<String>,
        name: impl Into<String>,
        source_token: Option<String>,
        source_id: impl Into<String>,
        on_live_changed: impl Fn(&ActiveRelay) + Send + Sync + 'static,
    ) -> Arc<ActiveRelay> {
        Self::base(
            -1,
            name,
            source_token,
            source_id,
            false,
            Some(queue_id.into()),
            true,
            on_live_changed,
            None,
        )
    }

    /// The server reads `url` itself: a media file as is, a web page through
    /// `yt_dlp` (one file, video + audio tracks, or segmented playlists).
    /// `on_fail` gets the reason when it cannot. With `queue_id` it is that
    /// Up next item's warm relay.
    pub fn fetch_link(
        media_id: i64,
        name: impl Into<String>,
        url: Url,
        yt_dlp: Option<Arc<dyn YtDlpResolver>>,
        queue_id: Option<String>,
        on_live_changed: impl Fn(&ActiveRelay) + Send + Sync + 'static,
        on_fail: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> Arc<ActiveRelay> {
        let name = name.into();
        let warm = queue_id.is_some();
        let relay = Self::base(
            media_id,
            name.clone(),
            None,
            String::new(),
            true,
            queue_id.clone(),
            warm,
            on_live_changed,
            on_fail,
        );
        let media: Arc<dyn RelayMedia> = Arc::new(LinkRelayMedia::new(url.clone(), yt_dlp));
        *relay.media.lock() = Some(Arc::clone(&media));
        let warm_note = match &queue_id {
            Some(queue_id) => format!(" (warm, Up next {queue_id})"),
            None => String::new(),
        };
        log_info(&format!(
            "relay fetch of \"{name}\"{warm_note}: {}",
            log_url(url.as_str())
        ));
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let task_relay = Arc::clone(&relay);
                let task_name = name;
                handle.spawn(async move {
                    fetch_link_task(task_relay, media, task_name).await;
                });
            }
            Err(_) => {
                let reason = "no async runtime to fetch the link".to_string();
                log_warning(&format!(
                    "relay fetch of \"{name}\": cannot read the link after 0 ms: {reason}"
                ));
                if relay.mark_failed() {
                    relay.call_on_fail(reason);
                }
            }
        }
        relay
    }

    // ---------------------------------------------------------- accessors

    pub fn media_id(&self) -> i64 {
        self.inner.lock().media_id
    }

    pub fn source_token(&self) -> Option<String> {
        self.inner.lock().source_token.clone()
    }

    pub fn source_id(&self) -> String {
        self.inner.lock().source_id.clone()
    }

    /// Sets the source token and id (a warm Jellyfin relay takes the first
    /// member with an account that dials in).
    pub fn set_source(&self, token: Option<String>, source_id: impl Into<String>) {
        let mut state = self.inner.lock();
        state.source_token = token;
        state.source_id = source_id.into();
    }

    pub fn warm(&self) -> bool {
        self.inner.lock().warm
    }

    pub fn failed(&self) -> bool {
        self.inner.lock().failed
    }

    /// The tracks as the swap named them (empty for one file), or, with
    /// `fetch`, once the server has read the link.
    pub fn tracks(&self) -> Vec<RelayTrackSpec> {
        self.inner.lock().tracks.clone()
    }

    pub fn buffers(&self) -> Vec<RelayTrackBuffer> {
        self.inner.lock().buffers.clone()
    }

    /// The buffer of `track`; `None` (the single-file URL) only for one
    /// file. `None` when there is no such track.
    pub fn buffer_at(&self, track: Option<i64>) -> Option<RelayTrackBuffer> {
        let state = self.inner.lock();
        match track {
            None => {
                if state.tracks.is_empty() && state.buffers.len() == 1 {
                    Some(state.buffers[0].clone())
                } else {
                    None
                }
            }
            Some(track) => {
                if track < 0 {
                    return None;
                }
                state.buffers.get(track as usize).cloned()
            }
        }
    }

    /// The byte buffer of `track`, when it is a byte track.
    pub fn relay_buffer_at(&self, track: Option<i64>) -> Option<RelayBuffer> {
        match self.buffer_at(track)? {
            RelayTrackBuffer::Bytes(buffer) => Some(buffer),
            RelayTrackBuffer::Pieces(_) => None,
        }
    }

    /// The pieces buffer of `track`, when it is a pieces track.
    pub fn piece_buffer_at(&self, track: Option<i64>) -> Option<PieceBuffer> {
        match self.buffer_at(track)? {
            RelayTrackBuffer::Pieces(buffer) => Some(buffer),
            RelayTrackBuffer::Bytes(_) => None,
        }
    }

    /// Bytes the buffers hold now.
    pub fn cached_bytes(&self) -> u64 {
        self.buffers()
            .iter()
            .map(RelayTrackBuffer::cached_bytes)
            .fold(0u64, |total, n| total.saturating_add(n))
    }

    /// Bytes the feeds sent so far (all tracks).
    pub fn bytes_from_feed(&self) -> u64 {
        self.buffers()
            .iter()
            .map(RelayTrackBuffer::bytes_from_feed)
            .fold(0u64, |total, n| total.saturating_add(n))
    }

    /// Bytes can flow (the source's channel is connected, or the server
    /// could read the link).
    pub fn live(&self) -> bool {
        let buffers = self.buffers();
        !buffers.is_empty() && buffers.iter().all(RelayTrackBuffer::live)
    }

    /// The tracks are known (a fetched link has been read, or the source's
    /// first `info` arrived).
    pub fn known(&self) -> bool {
        let state = self.inner.lock();
        state.known && !state.disposed && !state.buffers.is_empty()
    }

    pub fn is_disposed(&self) -> bool {
        self.inner.lock().disposed
    }

    /// Waits until the tracks are known, up to
    /// [`RelayConstants::RELAY_WAIT_SECS`].
    pub async fn when_known(&self) -> bool {
        let mut rx = self.known_tx.subscribe();
        if !*rx.borrow() {
            let _ = tokio::time::timeout(
                Duration::from_secs(RelayConstants::RELAY_WAIT_SECS),
                async {
                    while !*rx.borrow() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                },
            )
            .await;
        }
        self.known()
    }

    pub fn clock(&self) -> FeedClock {
        self.clock.clone()
    }

    /// Takes the bytes the source sent so far, for [`rate`](Self::rate); the
    /// server calls it once a second.
    pub fn sample_rate(&self) {
        let bytes = self.bytes_from_feed();
        let busy = self.clock.busy();
        self.rate.lock().sample(bytes, busy);
    }

    /// Bytes per second the source delivers while the buffer asks for bytes
    /// (`media.relay.rate`); 0 until measured.
    pub fn rate(&self) -> i64 {
        self.rate.lock().rate()
    }

    /// The media's average bytes per second for a `duration` in seconds
    /// (`media.relay.need`): byte tracks by size, pieces tracks from the
    /// pieces in so far; 0 while any track is unknown.
    pub fn need(&self, duration: f64) -> i64 {
        let buffers = self.buffers();
        if buffers.is_empty() {
            return 0;
        }
        let mut total = 0.0f64;
        for buffer in &buffers {
            match buffer {
                RelayTrackBuffer::Bytes(buffer) => {
                    let size = buffer.size();
                    if size == 0 || duration <= 0.0 {
                        return 0;
                    }
                    total += size as f64 / duration;
                }
                RelayTrackBuffer::Pieces(buffer) => {
                    let Some(rate) = buffer.bytes_per_sec() else {
                        return 0;
                    };
                    total += rate;
                }
            }
        }
        round_rate(total)
    }

    // ------------------------------------------------------------ lifecycle

    fn set_tracks(&self, tracks: Vec<RelayTrackSpec>) {
        let mut state = self.inner.lock();
        self.set_tracks_locked(&mut state, tracks);
    }

    fn set_tracks_locked(&self, state: &mut RelayState, tracks: Vec<RelayTrackSpec>) {
        if state.disposed {
            return;
        }
        let tracks: Vec<RelayTrackSpec> = if MediaRelay::valid_tracks(&tracks) {
            tracks
        } else {
            Vec::new()
        };
        let mut buffers: Vec<RelayTrackBuffer> = Vec::new();
        let count = tracks.len().max(1); // An unnamed file has one byte track.
        for index in 0..count {
            let next_id = track_pull_ids(index, count);
            if let Some(track) = tracks.get(index).filter(|track| track.pieces) {
                let buffer = PieceBuffer::builder()
                    .rate(pieces_rate(&track.kind))
                    .next_id(Arc::new(next_id))
                    .build();
                buffer.set_clock(self.clock.clone());
                buffers.push(RelayTrackBuffer::Pieces(buffer));
            } else {
                let options = RelayBufferOptions {
                    next_id: Some(Box::new(next_id)),
                    ..RelayBufferOptions::default()
                };
                let buffer = RelayBuffer::with_options(options);
                buffer.set_clock(self.clock.clone());
                buffers.push(RelayTrackBuffer::Bytes(buffer));
            }
        }
        state.tracks = tracks;
        state.buffers = buffers;
        state.known = true;
        let _ = self.known_tx.send_replace(true);
    }

    /// The tracks a warm source described in its first `info`.
    fn specs_of(infos: &[TrackInfo]) -> Vec<RelayTrackSpec> {
        if infos.len() == 1 && infos[0].pieces.is_none() {
            return Vec::new();
        }
        infos
            .iter()
            .map(|info| {
                let kind: &str = if info.kind.is_empty() {
                    "video"
                } else {
                    info.kind.as_str()
                };
                RelayTrackSpec::new(kind, info.pieces.is_some())
            })
            .collect()
    }

    /// The info of every track matches the buffers (bytes for a byte track,
    /// pieces for a pieces one).
    fn matches_locked(state: &RelayState, infos: &[TrackInfo]) -> bool {
        if infos.len() != state.buffers.len() {
            return false;
        }
        infos
            .iter()
            .zip(&state.buffers)
            .all(|(info, buffer)| info.pieces.is_some() == buffer.is_pieces())
    }

    /// Attaches every buffer to its feed.
    fn attach_all(&self, feeds: Vec<Arc<dyn RelayFeed>>, infos: &[TrackInfo]) {
        let buffers = {
            let mut state = self.inner.lock();
            if state.disposed {
                return;
            }
            state.infos = Some(infos.to_vec());
            let budgets = compute_budgets(infos, state.warm);
            for (index, buffer) in state.buffers.iter().enumerate() {
                if let Some(&(ahead, back)) = budgets.get(index) {
                    buffer.set_budgets(ahead, back);
                }
            }
            state.buffers.clone()
        };
        let count = buffers.len().min(feeds.len()).min(infos.len());
        for index in 0..count {
            let _ = buffers[index].attach(Arc::clone(&feeds[index]), &infos[index]);
        }
    }

    // Publish before attaching. Until then the feeds have no running pulls
    // and can simply be dropped if disposal won the race.
    fn try_set_local(&self, local: Vec<Arc<LocalTrackFeed>>) -> bool {
        let mut state = self.inner.lock();
        if state.disposed {
            return false;
        }
        state.local = local;
        true
    }

    /// The source's first `info` on this relay: a later channel (the source
    /// back within its grace) must send the same one, else the relay ends
    /// (4002).
    fn first_info(&self) -> Option<SourceInfo> {
        self.inner.lock().first_info.clone()
    }

    fn set_first_info_if_absent(&self, info: SourceInfo) {
        let mut state = self.inner.lock();
        if state.first_info.is_none() {
            state.first_info = Some(info);
        }
    }

    /// The source dialled in with its tracks: a warm relay learns them here;
    /// false when they are not this relay's.
    fn channel_info(&self, infos: &[TrackInfo]) -> bool {
        let mut state = self.inner.lock();
        if !state.known {
            let specs = Self::specs_of(infos);
            self.set_tracks_locked(&mut state, specs);
        }
        Self::matches_locked(&state, infos)
    }

    fn attach_channel(&self, handle: ChannelHandle, infos: Vec<TrackInfo>) {
        let (old, feeds) = {
            let mut state = self.inner.lock();
            if state.disposed {
                return;
            }
            let old = state.channel.take();
            state.channel = Some(handle.clone());
            let named = !state.tracks.is_empty();
            let count = state.buffers.len();
            let mut feeds: Vec<Arc<dyn RelayFeed>> = Vec::with_capacity(count);
            for index in 0..count {
                let out = handle.out.clone();
                let credits = out.clone();
                let feed = ChannelRelayFeed::new(
                    move |text: &str| {
                        let _ = out.send(OutFrame::Text(text.to_string()));
                    },
                    if named { Some(index) } else { None },
                ).with_ack(move |id, n| {
                    let _ = credits.send(OutFrame::Ack { id, n });
                });
                feeds.push(Arc::new(feed));
            }
            state.channel_feeds = feeds.clone();
            (old, feeds)
        };
        if let Some(old) = old {
            if old.id != handle.id {
                let _ = old.close(CloseCodes::RELAY_REPLACED, "replaced");
            }
        }
        self.attach_all(feeds, &infos);
        self.notify_live_changed();
    }

    fn detach_channel(&self, channel_id: u64) {
        let (feeds, buffers) = {
            let mut state = self.inner.lock();
            match &state.channel {
                Some(current) if current.id == channel_id => {}
                _ => return,
            }
            state.channel = None;
            let feeds = std::mem::take(&mut state.channel_feeds);
            (feeds, state.buffers.clone())
        };
        let count = feeds.len().min(buffers.len());
        for index in 0..count {
            buffers[index].detach_feed(Arc::clone(&feeds[index]));
        }
        self.notify_live_changed();
    }

    /// A member relay whose source has not described its tracks yet takes
    /// `tracks` from the swap that puts it up.
    pub fn ensure_tracks(&self, tracks: &[RelayTrackSpec]) {
        // A concurrent info must not have its buffers and ID sequences reset.
        let mut state = self.inner.lock();
        if !self.fetch && !state.known && !state.disposed {
            self.set_tracks_locked(&mut state, tracks.to_vec());
        }
    }

    /// The warm relay becomes media `media_id`'s: its buffer and feed carry
    /// on, with the full budget.
    pub fn promote(&self, media_id: i64) {
        let mut state = self.inner.lock();
        state.media_id = media_id;
        state.warm = false;
        if let Some(infos) = state.infos.clone() {
            let budgets = compute_budgets(&infos, false);
            for (index, buffer) in state.buffers.iter().enumerate() {
                if let Some(&(ahead, back)) = budgets.get(index) {
                    buffer.set_budgets(ahead, back);
                }
            }
        }
    }

    fn mark_failed(&self) -> bool {
        let mut state = self.inner.lock();
        if state.disposed {
            false
        } else {
            state.failed = true;
            true
        }
    }

    fn call_on_fail(&self, reason: String) {
        let callback = self.on_fail.lock().clone();
        if let Some(callback) = callback {
            (callback)(reason);
        }
    }

    pub fn set_on_fail(&self, callback: impl Fn(String) + Send + Sync + 'static) {
        let callback: FailCallback = Arc::new(callback);
        *self.on_fail.lock() = Some(callback);
    }

    fn notify_live_changed(&self) {
        (self.on_live_changed)(self);
    }

    pub fn dispose(&self) {
        let (buffers, local, channel) = {
            let mut state = self.inner.lock();
            if state.disposed {
                return;
            }
            state.disposed = true;
            state.known = true;
            let channel = state.channel.take();
            state.channel_feeds.clear();
            let local = std::mem::take(&mut state.local);
            (state.buffers.clone(), local, channel)
        };
        let media = self.media.lock().take();
        for buffer in &buffers {
            buffer.dispose();
        }
        let _ = self.known_tx.send_replace(true);
        if let Some(channel) = channel {
            let _ = channel.close(CloseCodes::RELAY_NOT_SOURCE, "not the source");
        }
        if !local.is_empty() || media.is_some() {
            match tokio::runtime::Handle::try_current() {
                Ok(handle) => {
                    handle.spawn(async move {
                        for feed in local {
                            feed.close().await;
                        }
                        if let Some(media) = media {
                            let _ = media.close().await;
                        }
                    });
                }
                Err(_) => {
                    for feed in &local {
                        feed.abort_all();
                    }
                }
            }
        }
    }
}

impl Drop for ActiveRelay {
    fn drop(&mut self) {
        self.dispose();
    }
}

async fn fetch_link_task(relay: Arc<ActiveRelay>, media: Arc<dyn RelayMedia>, name: String) {
    let stopwatch = Instant::now();
    let opened: Result<(Vec<RelayTrack>, Vec<TrackInfo>), String> = async {
        let tracks = media.open().await.map_err(|error| format!("{error}"))?;
        let mut infos = Vec::with_capacity(tracks.len());
        for track in &tracks {
            if let Some(pieces) = track.pieces.as_ref() {
                let list = pieces.list().await.map_err(|error| format!("{error}"))?;
                infos.push(TrackInfo {
                    kind: track.kind.clone(),
                    size: None,
                    pieces: Some(Arc::new(list)),
                });
            } else if let Some(bytes) = track.bytes.as_ref() {
                let size = bytes.size().await.map_err(|error| format!("{error}"))?;
                infos.push(TrackInfo {
                    kind: track.kind.clone(),
                    size: Some(size),
                    pieces: None,
                });
            } else {
                return Err("relay track has neither bytes nor pieces".to_string());
            }
        }
        Ok((tracks, infos))
    }
    .await;
    match opened {
        Ok((tracks, infos)) => {
            if relay.is_disposed() {
                return;
            }
            log_info(&format!(
                "relay fetch of \"{name}\" ready in {} ms: {}",
                stopwatch.elapsed().as_millis(),
                describe_fetched_infos(&infos)
            ));
            let specs = relay_track_specs(&tracks);
            relay.set_tracks(specs);
            let buffers = relay.buffers();
            let mut local: Vec<Arc<LocalTrackFeed>> = Vec::new();
            for (index, track) in tracks.into_iter().enumerate() {
                if let Some(buffer) = buffers.get(index) {
                    local.push(Arc::new(LocalTrackFeed::new(
                        Arc::new(track),
                        buffer.clone(),
                    )));
                }
            }
            if !relay.try_set_local(local.clone()) {
                return;
            }
            let feeds: Vec<Arc<dyn RelayFeed>> = local
                .into_iter()
                .map(|feed| feed as Arc<dyn RelayFeed>)
                .collect();
            relay.attach_all(feeds, &infos);
            if !relay.is_disposed() {
                relay.notify_live_changed();
            }
        }
        Err(reason) => {
            log_warning(&format!(
                "relay fetch of \"{name}\": cannot read the link after {} ms: {reason}",
                stopwatch.elapsed().as_millis()
            ));
            if relay.mark_failed() {
                relay.call_on_fail(reason);
            }
        }
    }
}

// ----------------------------------------------------------- route mounting

/// Session lookup the relay routes need. `gate` returns
/// [`MediaGate::Gone`] for an unknown session id (410),
/// [`MediaGate::Unauthorized`] for a bad token (401) and [`MediaGate::Ok`]
/// otherwise; `add_bytes` credits bytes served to a viewer's token.
pub trait RelaySessions: Send + Sync + 'static {
    fn gate(&self, sid: &str, token: &str) -> MediaGate;
    fn add_bytes(&self, sid: &str, token: &str, n: u64);

    fn byte_sink(self: Arc<Self>, sid: String, token: String) -> crate::session::ByteSink {
        Box::new(move |n| self.add_bytes(&sid, &token, n))
    }
}

/// A closure-based [`RelaySessions`] implementation, handy for wiring.
pub struct RelaySessionsAdapter {
    gate: Box<dyn Fn(&str, &str) -> MediaGate + Send + Sync>,
    add_bytes: Box<dyn Fn(&str, &str, u64) + Send + Sync>,
}

impl RelaySessionsAdapter {
    pub fn new(
        gate: impl Fn(&str, &str) -> MediaGate + Send + Sync + 'static,
        add_bytes: impl Fn(&str, &str, u64) + Send + Sync + 'static,
    ) -> Self {
        let gate: Box<dyn Fn(&str, &str) -> MediaGate + Send + Sync> = Box::new(gate);
        let add_bytes: Box<dyn Fn(&str, &str, u64) + Send + Sync> = Box::new(add_bytes);
        Self { gate, add_bytes }
    }
}

impl RelaySessions for RelaySessionsAdapter {
    fn gate(&self, sid: &str, token: &str) -> MediaGate {
        (self.gate)(sid, token)
    }

    fn add_bytes(&self, sid: &str, token: &str, n: u64) {
        (self.add_bytes)(sid, token, n);
    }
}

/// The dependencies and callbacks the relay routes use (the Dart
/// `mountRelayRoutes` parameters).
pub struct RelayRoutes {
    sessions: Arc<dyn RelaySessions>,
    relay_at: RelayLookup,
    source_of: SourceLookup,
    on_other_media: Option<OtherMediaCallback>,
    on_log: Option<MediaLogCallback>,
}

impl RelayRoutes {
    pub fn new(
        sessions: Arc<dyn RelaySessions>,
        relay_at: impl Fn(&str) -> Option<Arc<ActiveRelay>> + Send + Sync + 'static,
        source_of: impl Fn(&str, Option<&str>) -> Option<Arc<ActiveRelay>> + Send + Sync + 'static,
    ) -> Self {
        let relay_at: RelayLookup = Arc::new(relay_at);
        let source_of: SourceLookup = Arc::new(source_of);
        Self {
            sessions,
            relay_at,
            source_of,
            on_other_media: None,
            on_log: None,
        }
    }

    pub fn with_on_other_media(
        mut self,
        callback: impl Fn(&ActiveRelay) + Send + Sync + 'static,
    ) -> Self {
        let callback: OtherMediaCallback = Arc::new(callback);
        self.on_other_media = Some(callback);
        self
    }

    pub fn with_on_log(
        mut self,
        callback: impl Fn(&str, MediaLog) + Send + Sync + 'static,
    ) -> Self {
        let callback: MediaLogCallback = Arc::new(callback);
        self.on_log = Some(callback);
        self
    }

    /// A self-contained router (handlers capture an `Arc<RelayRoutes>`).
    pub fn router(self) -> Router {
        relay_router(self)
    }

    /// Adds the relay routes to an existing router, preserving its state `S`.
    pub fn add_to<S>(self, router: Router<S>) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        add_relay_routes(router, Arc::new(self))
    }
}

/// Mounts the relay routes on a new stateless [`Router`].
pub fn relay_router(routes: RelayRoutes) -> Router {
    let router: Router = Router::new();
    add_relay_routes(router, Arc::new(routes))
}

/// Mounts the relay routes on an existing router (`S` is the router's state
/// type; the relay handlers do not use it themselves).
pub fn add_relay_routes<S>(router: Router<S>, routes: Arc<RelayRoutes>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let source_routes = Arc::clone(&routes);
    let single_routes = Arc::clone(&routes);
    let track_routes = Arc::clone(&routes);
    let piece_routes = Arc::clone(&routes);
    router
        .route(
            "/r/{sid}/{token}/source",
            get(
                move |Path((sid, token)): Path<(String, String)>,
                      RawQuery(raw_query): RawQuery,
                      ws: WebSocketUpgrade| {
                    let routes = Arc::clone(&source_routes);
                    async move { handle_source_upgrade(routes, sid, token, raw_query, ws).await }
                },
            ),
        )
        .route(
            "/r/{sid}/{token}/{key}/{seg}",
            get(
                move |Path((sid, token, key, _seg)): Path<(String, String, String, String)>,
                      method: Method,
                      headers: HeaderMap| {
                    let routes = Arc::clone(&single_routes);
                    async move {
                        handle_viewer(routes, sid, token, key, None, None, method, headers).await
                    }
                },
            ),
        )
        .route(
            "/r/{sid}/{token}/{key}/{seg}/{name}",
            get(
                move |Path((sid, token, key, seg, _name)): Path<(
                    String,
                    String,
                    String,
                    String,
                    String,
                )>,
                      method: Method,
                      headers: HeaderMap| {
                    let routes = Arc::clone(&track_routes);
                    async move {
                        handle_viewer(routes, sid, token, key, Some(seg), None, method, headers)
                            .await
                    }
                },
            ),
        )
        .route(
            "/r/{sid}/{token}/{key}/{seg}/p/{piece}",
            get(
                move |Path((sid, token, key, seg, piece)): Path<(
                    String,
                    String,
                    String,
                    String,
                    String,
                )>,
                      method: Method,
                      headers: HeaderMap| {
                    let routes = Arc::clone(&piece_routes);
                    async move {
                        handle_viewer(
                            routes,
                            sid,
                            token,
                            key,
                            Some(seg),
                            Some(piece),
                            method,
                            headers,
                        )
                        .await
                    }
                },
            ),
        )
}

/// Convenience wrapper: builds a [`RelayRoutes`] and mounts it on `router`.
pub fn mount_relay_routes<S>(
    router: Router<S>,
    sessions: Arc<dyn RelaySessions>,
    relay_at: impl Fn(&str) -> Option<Arc<ActiveRelay>> + Send + Sync + 'static,
    source_of: impl Fn(&str, Option<&str>) -> Option<Arc<ActiveRelay>> + Send + Sync + 'static,
) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    RelayRoutes::new(sessions, relay_at, source_of).add_to(router)
}

// ------------------------------------------------------------------ source

async fn handle_source_upgrade(
    routes: Arc<RelayRoutes>,
    sid: String,
    token: String,
    raw_query: Option<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let queue_id = query_queue_id(raw_query.as_deref());
    let gate = routes.sessions.gate(&sid, &token);
    let found = if gate == MediaGate::Ok {
        (routes.source_of)(&token, queue_id.as_deref())
    } else {
        None
    };
    ws.on_upgrade(move |socket| source_channel(routes, socket, found, queue_id))
}

static NEXT_CHANNEL_ID: AtomicU64 = AtomicU64::new(1);

async fn close_channel(handle: &ChannelHandle, code: u16, reason: &str) {
    if let Some(rx) = handle.close(code, reason) {
        let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
    }
}

async fn channel_writer(
    mut sink: impl futures_util::Sink<Message> + Unpin,
    write_timeout: Duration,
    mut out_rx: mpsc::UnboundedReceiver<OutFrame>,
    closed_tx: watch::Sender<bool>,
    pong_count: Arc<AtomicU64>,
) {
    let ping_interval = Duration::from_secs(RelayConstants::PING_INTERVAL_SECS);
    let mut ping = tokio::time::interval(ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let _ = ping.tick().await;
    let mut awaiting_pong = false;
    let mut last_pongs = 0u64;
    let mut pending = None;
    loop {
        let (message, ack) = tokio::select! {
            frame = async {
                match pending.take() {
                    Some(frame) => Some(frame),
                    None => out_rx.recv().await,
                }
            } => match frame {
                Some(OutFrame::Ack { id, mut n }) => {
                    // Never wait for a threshold: even a final short piece
                    // must return credit. Stop at any control or other ID.
                    for _ in 1..4 {
                        match out_rx.try_recv() {
                            Ok(OutFrame::Ack { id: next, n: bytes }) if next == id => n += bytes,
                            Ok(other) => { pending = Some(other); break; }
                            Err(_) => break,
                        }
                    }
                    let text = format!(r#"{{"t":"ack","id":{id},"n":{n}}}"#);
                    (Message::Text(Utf8Bytes::from(text)), None)
                }
                Some(OutFrame::Text(text)) => (Message::Text(Utf8Bytes::from(text)), None),
                Some(OutFrame::Close { code, reason, ack }) => (
                    Message::Close(Some(CloseFrame { code, reason: Utf8Bytes::from(reason) })),
                    ack,
                ),
                None => (Message::Close(None), None),
            },
            _ = ping.tick() => {
                let pongs = pong_count.load(Ordering::Relaxed);
                if awaiting_pong && pongs == last_pongs {
                    (Message::Close(Some(CloseFrame {
                        code: 1001,
                        reason: Utf8Bytes::from_static("ping timeout"),
                    })), None)
                } else {
                    last_pongs = pongs;
                    awaiting_pong = true;
                    (Message::Ping(Bytes::new()), None)
                }
            }
        };
        // Detach the reader before a best-effort close can block on the peer.
        let closing = matches!(message, Message::Close(_));
        if closing {
            closed_tx.send_replace(true);
        }
        let sent = tokio::time::timeout(write_timeout, sink.send(message)).await;
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
        if closing {
            break;
        }
        if !matches!(sent, Ok(Ok(()))) {
            closed_tx.send_replace(true);
            break;
        }
    }
}

async fn source_channel(
    routes: Arc<RelayRoutes>,
    socket: WebSocket,
    found: Option<Arc<ActiveRelay>>,
    queue_id: Option<String>,
) {
    let Some(relay) = found else {
        let target = match queue_id.as_deref() {
            Some(queue_id) => format!("Up next item {queue_id}"),
            None => "the current media".to_string(),
        };
        log_warning(&format!(
            "relay channel refused: not the source of {target}"
        ));
        let mut socket = socket;
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code: CloseCodes::RELAY_NOT_SOURCE,
                reason: Utf8Bytes::from_static("not the source"),
            })))
            .await;
        return;
    };
    let opened = Instant::now();
    let mut closed: Option<String> = None;
    let (sink, mut stream) = socket.split();
    let (out_tx, out_rx) = mpsc::unbounded_channel::<OutFrame>();
    let (closed_tx, mut closed_rx) = watch::channel(false);
    let pong_count = Arc::new(AtomicU64::new(0));
    tokio::spawn(channel_writer(
        sink,
        Duration::from_secs(2),
        out_rx,
        closed_tx.clone(),
        Arc::clone(&pong_count),
    ));
    let channel_id = NEXT_CHANNEL_ID.fetch_add(1, Ordering::Relaxed);
    let handle = ChannelHandle {
        id: channel_id,
        out: out_tx,
        closed: closed_tx.clone(),
    };
    let mut attached: Option<Vec<RelayTrackBuffer>> = None;
    let mut other_media = false;
    loop {
        if relay.is_disposed() {
            break;
        }
        if *closed_rx.borrow() {
            break;
        }
        let next_msg = tokio::select! {
            biased;
            _ = closed_rx.changed() => None,
            message = stream.next() => message,
        };
        let Some(item) = next_msg else {
            break;
        };
        let message = match item {
            Ok(message) => message,
            Err(error) => {
                log_warning(&format!("relay channel broke ({}): {error}", relay.name));
                break;
            }
        };
        if relay.is_disposed() {
            break;
        }
        match message {
            Message::Text(text) => {
                let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                let Some(json) = value.as_object() else {
                    continue;
                };
                match json.get("t").and_then(Value::as_str) {
                    Some("info") => {
                        if attached.is_some() {
                            continue;
                        }
                        let infos = info_tracks(json);
                        let first = relay.first_info();
                        if let (Some(infos_ref), Some(first_ref)) = (infos.as_ref(), first.as_ref())
                        {
                            let current = source_info(json, infos_ref.clone());
                            if !same_info(first_ref, &current) {
                                log_warning(&format!(
                                    "relay channel: the source is back with another media ({}); the relay ends",
                                    relay.name
                                ));
                                close_channel(
                                    &handle,
                                    CloseCodes::RELAY_OTHER_MEDIA,
                                    "other media",
                                )
                                .await;
                                other_media = true;
                                break;
                            }
                        }
                        let valid = infos
                            .as_ref()
                            .is_some_and(|infos| relay.channel_info(infos));
                        if !valid {
                            log_warning(&format!(
                                "relay channel: info does not match the media ({})",
                                relay.name
                            ));
                            close_channel(&handle, CloseCodes::RELAY_NOT_SOURCE, "not the source")
                                .await;
                            break;
                        }
                        let Some(infos) = infos else {
                            break;
                        };
                        relay.set_first_info_if_absent(source_info(json, infos.clone()));
                        log_info(&format!(
                            "relay channel up ({}{}, from {}, {})",
                            relay.name,
                            if relay.warm() { ", warm" } else { "" },
                            relay.source_id(),
                            describe_channel_infos(&infos)
                        ));
                        relay.attach_channel(handle.clone(), infos);
                        // Track shape is fixed after info, including warm promotion.
                        attached = Some(relay.buffers());
                    }
                    Some(kind @ ("end" | "fail")) => {
                        let Some(buffers) = &attached else { continue };
                        let Some(id) = json.get("id").and_then(Value::as_u64) else { continue };
                        let Some(track) = pull_track(id, buffers.len()) else { continue };
                        if kind == "end" {
                            buffers[track].feed_end(id);
                        } else {
                            let reason = match json.get("reason") {
                                Some(Value::String(reason)) => reason.clone(),
                                Some(Value::Null) | None => "null".to_string(),
                                Some(other) => other.to_string(),
                            };
                            buffers[track].feed_fail(id, &reason);
                        }
                    }
                    _ => {}
                }
            }
            Message::Binary(data) => {
                let Some(buffers) = &attached else {
                    continue;
                };
                if let Ok((id, payload)) = decode_relay_frame(&data) {
                    let id = u64::from(id);
                    let Some(track) = pull_track(id, buffers.len()) else { continue };
                    let payload = data.slice(data.len() - payload.len()..);
                    buffers[track].feed_bytes_owned(id, payload);
                }
            }
            Message::Close(frame) => {
                match frame {
                    Some(frame) => {
                        let reason = frame.reason.as_str().to_string();
                        closed = Some(format!("{} {}", frame.code, reason).trim().to_string());
                        let _ = handle.out.send(OutFrame::Close {
                            code: frame.code,
                            reason,
                            ack: None,
                        });
                    }
                    None => {
                        closed = Some("-".to_string());
                    }
                }
                break;
            }
            // Tungstenite queues the Pong reply automatically on the next
            // read; it must not be sent manually.
            Message::Ping(_) => {}
            Message::Pong(_) => {
                pong_count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    if other_media {
        if let Some(callback) = &routes.on_other_media {
            (callback)(relay.as_ref());
        }
    }
    relay.detach_channel(channel_id);
    log_info(&format!(
        "relay channel down ({}, from {}) after {} s, {}{}",
        relay.name,
        relay.source_id(),
        opened.elapsed().as_secs(),
        match &closed {
            Some(closed) => format!("closed {closed}"),
            None => "no close frame".to_string(),
        },
        if relay.is_disposed() {
            ", relay dropped"
        } else {
            ""
        }
    ));
}

// ------------------------------------------------------------------ viewer

#[allow(clippy::too_many_arguments)]
async fn handle_viewer(
    routes: Arc<RelayRoutes>,
    sid: String,
    token: String,
    key: String,
    seg: Option<String>,
    piece: Option<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let started = Instant::now();
    let track: Option<i64> = seg.as_deref().map(parse_track_param);
    let piece_route = piece.is_some();
    let method_name = method.as_str().to_ascii_lowercase();
    let range_header = media_range_header(headers.get(RANGE).and_then(|value| value.to_str().ok()));
    let log_path = viewer_log_path(&sid, &key, track, piece.as_deref());
    let on_log = routes.on_log.clone();
    let log_token = token.clone();
    let log_method = method_name;
    let log_range = range_header.clone();
    let note = move |status: u16, bytes: i64| {
        if let Some(log) = &on_log {
            log(
                &log_token,
                MediaLog {
                    method: log_method.clone(),
                    path: log_path.clone(),
                    range_header: log_range.clone(),
                    status,
                    bytes_written: bytes,
                    duration_ms: started.elapsed().as_millis().min(i64::MAX as u128) as i64,
                },
            );
        }
    };
    match routes.sessions.gate(&sid, &token) {
        MediaGate::Gone => {
            note(410, 0);
            return plain_response(410);
        }
        MediaGate::Ok => {}
        _ => {
            note(401, 0);
            return plain_response(401);
        }
    }
    let Some(relay) = (routes.relay_at)(&key) else {
        note(404, 0);
        return plain_response(404);
    };
    if !relay.when_known().await {
        note(503, 0);
        return not_connected_response();
    }
    let Some(buffer) = relay.buffer_at(track) else {
        note(404, 0);
        return plain_response(404);
    };
    if piece_route && !buffer.is_pieces() {
        note(404, 0);
        return plain_response(404);
    }
    if !buffer.ready().await {
        note(503, 0);
        return not_connected_response();
    }
    if buffer.is_pieces() {
        if !piece_route {
            buffer.opened(&token);
            let playlist = buffer.playlist().unwrap_or_default();
            note(200, 0);
            return playlist_response(playlist);
        }
        let piece_raw = piece.as_deref().unwrap_or("");
        let Some(index) = parse_piece_index(piece_raw) else {
            note(404, 0);
            return plain_response(404);
        };
        let Some(list) = buffer.list() else {
            note(404, 0);
            return plain_response(404);
        };
        if index < 0 || index as u64 >= list.len() as u64 {
            note(404, 0);
            return plain_response(404);
        }
        let Some(data) = buffer.piece(&token, index as usize).await else {
            note(503, 0);
            return not_connected_response();
        };
        let size = data.len() as i64;
        let resolution =
            resolve_media_request(range_header.as_deref(), size, "piece", MediaGate::Ok);
        if resolution.status != 200 && resolution.status != 206 {
            note(resolution.status, 0);
            return response_with_headers(
                resolution.status,
                &resolution.headers,
                Body::from(format!("status {}", resolution.status)),
            );
        }
        let end = resolution.end.unwrap_or(size - 1);
        let n = end - resolution.start + 1;
        if n > 0 {
            buffer.add_bytes_to_viewers(n as u64);
            routes.sessions.add_bytes(&sid, &token, n as u64);
        }
        let body = if n > 0 {
            let start = resolution.start as usize;
            let end_exclusive = end as usize + 1;
            Body::from(data.slice(start..end_exclusive))
        } else {
            Body::empty()
        };
        note(resolution.status, n);
        return response_with_headers(resolution.status, &resolution.headers, body);
    }
    let relay_name = relay.name.clone();
    let size = buffer.size().unwrap_or(0) as i64;
    let resolution =
        resolve_media_request(range_header.as_deref(), size, &relay_name, MediaGate::Ok);
    if resolution.status != 200 && resolution.status != 206 {
        note(resolution.status, 0);
        return response_with_headers(
            resolution.status,
            &resolution.headers,
            Body::from(format!("status {}", resolution.status)),
        );
    }
    let end = resolution.end.unwrap_or(size - 1);
    let length = (end - resolution.start + 1).max(0);
    note(resolution.status, length);
    let what = format!(
        "{relay_name} track {} from {}",
        track.unwrap_or(0),
        resolution.start
    );
    let what_cb = what.clone();
    let token_cb = token.clone();
    let on_broke: Arc<dyn Fn(&RelayReadError) + Send + Sync> =
        Arc::new(move |error: &RelayReadError| {
            if error.is_ended() {
                log_fine(&format!("relay ended under a viewer's read: {what_cb}"));
            } else {
                read_fails(&token_cb, &format!("{what_cb}: {error}"));
            }
        });
    let body: Option<RelayRead> = if method == Method::HEAD || length <= 0 || end < resolution.start
    {
        None
    } else {
        let sent = routes.sessions.clone().byte_sink(sid, token.clone());
        let on_sent: Box<dyn FnMut(u64) + Send> = Box::new(move |n| sent(n));
        buffer.read(&token, resolution.start as u64, end as u64, Some(on_sent))
    };
    range_http_response(
        resolution.status,
        &resolution.headers,
        length as u64,
        body,
        on_broke,
    )
    .await
}

/// Streams a byte range to a viewer with the Dart header-wait semantics:
/// the response headers are produced only once the first body bytes are in
/// or the wait elapsed, then the body follows.
async fn range_http_response<S>(
    status: u16,
    headers: &IndexMap<String, String>,
    length: u64,
    body: Option<S>,
    on_broke: Arc<dyn Fn(&RelayReadError) + Send + Sync>,
) -> Response
where
    S: Stream<Item = Result<Bytes, RelayReadError>> + Send + Unpin + 'static,
{
    range_http_response_with_wait(
        status,
        headers,
        length,
        body,
        Duration::from_millis(RelayConstants::RELAY_HEADER_WAIT_MS),
        on_broke,
    )
    .await
}

async fn range_http_response_with_wait<S>(
    status: u16,
    headers: &IndexMap<String, String>,
    length: u64,
    mut body: Option<S>,
    header_wait: Duration,
    on_broke: Arc<dyn Fn(&RelayReadError) + Send + Sync>,
) -> Response
where
    S: Stream<Item = Result<Bytes, RelayReadError>> + Send + Unpin + 'static,
{
    let mut first: Option<Result<Bytes, RelayReadError>> = None;
    if let Some(read) = body.as_mut() {
        if let Ok(item) = tokio::time::timeout(header_wait, read.next()).await {
            first = item;
        }
    }
    let header_map = range_response_headers(headers, length);
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status_code(status);
    *response.headers_mut() = header_map;
    if let Some(read) = body {
        *response.body_mut() = Body::from_stream(relay_body_stream(first, read, on_broke));
    }
    response
}

fn relay_body_stream<S>(
    first: Option<Result<Bytes, RelayReadError>>,
    read: S,
    on_broke: Arc<dyn Fn(&RelayReadError) + Send + Sync>,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, RelayReadError>> + Send + Unpin + 'static,
{
    struct BodyState<S> {
        first: Option<Result<Bytes, RelayReadError>>,
        read: S,
        on_broke: Arc<dyn Fn(&RelayReadError) + Send + Sync>,
        done: bool,
    }
    let state = BodyState {
        first,
        read,
        on_broke,
        done: false,
    };
    stream::unfold(state, |mut state| async move {
        if state.done {
            return None;
        }
        let item = if let Some(first) = state.first.take() {
            Some(first)
        } else {
            state.read.next().await
        };
        match item {
            Some(Ok(bytes)) => Some((Ok(bytes), state)),
            Some(Err(error)) => {
                (state.on_broke)(&error);
                if error.is_ended() {
                    None
                } else {
                    Some((Err(std::io::Error::other(format!("{error}"))), state))
                }
            }
            None => None,
        }
    })
}

// ----------------------------------------------------------- raw range writer

/// Writes a relayed byte range on a raw connection (the server's `/r`
/// answers in the Dart reference, and the source's own loopback endpoint in
/// `shared_source.dart`): the status line and headers go out with the first
/// body bytes, or after `header_wait` without them. Always
/// `connection: close` and closed after the body. A relay that ends
/// ([`RelayReadError::is_ended`]) closes plainly; any other failure calls
/// `on_broke` and returns `true` (the Dart writer resets the socket; an
/// `AsyncWrite` can only be shut down). The client going away ends the
/// read. Never panics.
pub async fn write_relay_range<R, W, S>(
    input: R,
    out: &mut W,
    status: u16,
    headers: &IndexMap<String, String>,
    length: u64,
    body: Option<S>,
    on_broke: impl FnMut(&RelayReadError) + Send,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send,
    S: Stream<Item = Result<Bytes, RelayReadError>> + Send + Unpin,
{
    write_relay_range_with(
        input,
        out,
        status,
        headers,
        length,
        body,
        Duration::from_millis(RelayConstants::RELAY_HEADER_WAIT_MS),
        on_broke,
    )
    .await;
}

/// [`write_relay_range`] with an explicit header wait. Returns `true` when
/// the connection should be reset (a broken body or a client that went
/// away mid-write), `false` on a plain close.
#[allow(clippy::too_many_arguments)]
pub async fn write_relay_range_with<R, W, S>(
    input: R,
    out: &mut W,
    status: u16,
    headers: &IndexMap<String, String>,
    length: u64,
    mut body: Option<S>,
    header_wait: Duration,
    mut on_broke: impl FnMut(&RelayReadError) + Send,
) -> bool
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send,
    S: Stream<Item = Result<Bytes, RelayReadError>> + Send + Unpin,
{
    let head = range_head(status, headers, length, &http_date_now());
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let watcher = tokio::spawn(async move {
        let mut input = input;
        let mut buf = [0u8; 256];
        loop {
            match input.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let _ = cancel_tx.send_replace(true);
    });
    let mut first: Option<Result<Bytes, RelayReadError>> = None;
    if let Some(stream) = body.as_mut() {
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                watcher.abort();
                return true;
            }
            result = tokio::time::timeout(header_wait, stream.next()) => {
                if let Ok(item) = result {
                    first = item;
                }
            }
        }
    }
    let mut reset = false;
    if out.write_all(head.as_bytes()).await.is_err() {
        watcher.abort();
        return true;
    }
    if out.flush().await.is_err() {
        watcher.abort();
        return true;
    }
    loop {
        if *cancel_rx.borrow() {
            break;
        }
        let item = if let Some(item) = first.take() {
            Some(item)
        } else if let Some(stream) = body.as_mut() {
            tokio::select! {
                biased;
                _ = cancel_rx.changed() => None,
                next = stream.next() => next,
            }
        } else {
            None
        };
        match item {
            None => break,
            Some(Ok(chunk)) => {
                if out.write_all(&chunk).await.is_err() {
                    reset = true;
                    break;
                }
                if out.flush().await.is_err() {
                    reset = true;
                    break;
                }
            }
            Some(Err(error)) => {
                on_broke(&error);
                reset = !error.is_ended();
                break;
            }
        }
    }
    watcher.abort();
    let _ = out.shutdown().await;
    reset
}

// -------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use futures_util::stream;
    use serde_json::json;
    use tokio::io::AsyncWrite;

    use crate::relay_buffer::RelayEnded;

    #[tokio::test]
    async fn ready_acks_preserve_pull_boundaries_controls_and_trailing_credit() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (sent, mut received) = mpsc::unbounded_channel();
        let sink = Box::pin(futures_util::sink::unfold(sent, |tx, message: Message| async move {
            tx.send(message).unwrap();
            Ok::<_, ()>(tx)
        }));
        for (id, n) in [(1, 7), (1, 3), (2, 1)] {
            tx.send(OutFrame::Ack { id, n }).unwrap();
        }
        tx.send(OutFrame::Text("control".into())).unwrap();
        tx.send(OutFrame::Ack { id: 2, n: 5 }).unwrap();
        let writer = tokio::spawn(channel_writer(
            sink, Duration::from_secs(1), rx, watch::channel(false).0, Arc::new(AtomicU64::new(0)),
        ));
        for expected in [
            r#"{"t":"ack","id":1,"n":10}"#,
            r#"{"t":"ack","id":2,"n":1}"#,
            "control",
            r#"{"t":"ack","id":2,"n":5}"#,
        ] {
            let msg = tokio::time::timeout(Duration::from_secs(2), received.recv()).await.unwrap().unwrap();
            assert_eq!(msg.to_text().unwrap(), expected);
        }
        drop(tx);
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn stalled_source_write_releases_reader_and_close_waiter() {
        for close in [false, true] {
            let sink = Box::pin(futures_util::sink::unfold((), |(), _: Message| {
                std::future::pending::<Result<(), ()>>()
            }));
            let (tx, rx) = mpsc::unbounded_channel();
            let (closed, reader) = watch::channel(false);
            let (ack, waiter) = oneshot::channel();
            tx.send(if close {
                OutFrame::Close { code: 1001, reason: String::new(), ack: Some(ack) }
            } else {
                OutFrame::Text("pull".into())
            }).unwrap();
            let writer = channel_writer(
                sink, Duration::from_millis(10), rx, closed, Arc::new(AtomicU64::new(0)),
            );
            tokio::time::timeout(Duration::from_secs(1), writer).await.unwrap();
            assert!(*reader.borrow());
            if close {
                waiter.await.unwrap();
            }
        }
    }

    fn map_of(value: Value) -> Map<String, Value> {
        value.as_object().expect("object").clone()
    }

    fn headers(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    struct NoopFeed;

    impl RelayFeed for NoopFeed {
        fn pull(&self, _id: u64, _start: u64, _end: u64) {}
        fn pull_piece(&self, _id: u64, _index: u64) {}
        fn cancel(&self, _id: u64) {}
    }

    #[test]
    fn relay_budgets_split_by_size_with_floor_and_one_track_keeps_all() {
        assert_eq!(
            relay_budgets(&[42]),
            vec![(
                RelayConstants::RELAY_AHEAD_BYTES as u64,
                RelayConstants::RELAY_BACK_BYTES as u64,
            )]
        );
        assert_eq!(relay_budgets(&[]), Vec::<(u64, u64)>::new());

        // 3:1 split: 256 MiB ahead -> 192 MiB + 64 MiB; 64 MiB back ->
        // 48 MiB + 16 MiB (both above the floor).
        assert_eq!(
            relay_budgets(&[3, 1]),
            vec![(201_326_592, 50_331_648), (67_108_864, 16_777_216),]
        );

        // The floor wins for the small track's behind budget.
        let custom = relay_budgets_with(&[3, 1], 100_000_000, 10_000_000);
        assert_eq!(custom[0], (75_000_000, 8_388_608));
        assert_eq!(custom[1], (25_000_000, 8_388_608));

        // The warm budgets are the same split with the warm totals. The
        // 8 MiB track floor applies to the behind budget too.
        let warm = relay_budgets_with(
            &[1, 1],
            RelayConstants::RELAY_WARM_AHEAD_BYTES as u64,
            RelayConstants::RELAY_WARM_BACK_BYTES as u64,
        );
        assert_eq!(warm, vec![(16_777_216, 8_388_608), (16_777_216, 8_388_608)]);
    }

    #[test]
    fn query_queue_id_parses_last_q_and_percent_decodes() {
        assert_eq!(query_queue_id(None), None);
        assert_eq!(query_queue_id(Some("")), None);
        assert_eq!(query_queue_id(Some("q=q1")), Some("q1".to_string()));
        assert_eq!(query_queue_id(Some("a=1&q=q1")), Some("q1".to_string()));
        assert_eq!(query_queue_id(Some("q=")), Some(String::new()));
        assert_eq!(query_queue_id(Some("q=a%20b")), Some("a b".to_string()));
        assert_eq!(query_queue_id(Some("q=one&q=two")), Some("two".to_string()));
    }

    #[test]
    fn track_and_piece_params_mirror_dart_try_parse() {
        assert_eq!(parse_track_param("0"), 0);
        assert_eq!(parse_track_param("12"), 12);
        assert_eq!(parse_track_param("+2"), 2);
        assert_eq!(parse_track_param(" 3 "), 3);
        assert_eq!(parse_track_param("-1"), -1);
        assert_eq!(parse_track_param("abc"), -1);
        assert_eq!(parse_track_param(""), -1);
        assert_eq!(parse_track_param("1.0"), -1);

        assert_eq!(parse_piece_index("0"), Some(0));
        assert_eq!(parse_piece_index(" 7 "), Some(7));
        assert_eq!(parse_piece_index("-1"), Some(-1));
        assert_eq!(parse_piece_index("2.0"), None);
        assert_eq!(parse_piece_index(""), None);
        assert_eq!(parse_piece_index("abc"), None);
    }

    #[test]
    fn viewer_log_path_matches_the_dart_shapes() {
        assert_eq!(viewer_log_path("s", "42", None, None), "/r/s/42/");
        assert_eq!(viewer_log_path("s", "42", Some(0), None), "/r/s/42/0/");
        assert_eq!(
            viewer_log_path("s", "42", Some(2), Some("7")),
            "/r/s/42/2/p/7"
        );
        assert_eq!(
            viewer_log_path("s", "42", Some(-1), Some("x")),
            "/r/s/42/-1/p/x"
        );
    }

    #[test]
    fn relay_url_helpers_are_re_exported() {
        assert_eq!(relay_url_name("a/b c.mkv"), "a_b%20c.mkv");
        assert_eq!(
            relay_viewer_url("http://h/r/s/t/1", "ep 1.mkv", &[]),
            "http://h/r/s/t/1/ep%201.mkv"
        );
        assert_eq!(
            relay_viewer_url(
                "http://h/r/s/t/1",
                "ep.mkv",
                &[RelayTrackSpec::new("video", true)]
            ),
            "http://h/r/s/t/1/0/ep.mkv.m3u8"
        );
    }

    #[test]
    fn media_range_header_reduces_to_the_first_typed_range() {
        assert_eq!(media_range_header(None), None);
        assert_eq!(
            media_range_header(Some("bytes=0-99")).as_deref(),
            Some("bytes=0-99")
        );
        assert_eq!(
            media_range_header(Some("bytes=0-9,20-29")).as_deref(),
            Some("bytes=0-9")
        );
        assert_eq!(
            media_range_header(Some("bytes=-500")).as_deref(),
            Some("bytes=-500")
        );
        assert_eq!(
            media_range_header(Some("bytes=900-")).as_deref(),
            Some("bytes=900-")
        );
        assert_eq!(
            media_range_header(Some("items=0-5")).as_deref(),
            Some("items=0-5")
        );
        assert_eq!(media_range_header(Some("broken")), None);
        assert_eq!(media_range_header(Some("")), None);
    }

    #[test]
    fn range_response_headers_replace_length_and_force_close() {
        let source = headers(&[
            ("accept-ranges", "bytes"),
            ("content-type", "video/x-matroska"),
            ("content-length", "1000"),
            ("connection", "keep-alive"),
            ("content-range", "bytes 10-19/1000"),
        ]);
        let out = range_response_headers(&source, 10);
        assert_eq!(
            out.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()),
            Some("10")
        );
        assert_eq!(
            out.get(CONNECTION).and_then(|v| v.to_str().ok()),
            Some("close")
        );
        assert_eq!(
            out.get(CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            Some("video/x-matroska")
        );
        assert_eq!(
            out.get("content-range").and_then(|v| v.to_str().ok()),
            Some("bytes 10-19/1000")
        );
        assert_eq!(
            out.get("accept-ranges").and_then(|v| v.to_str().ok()),
            Some("bytes")
        );
    }

    #[test]
    fn range_head_has_status_date_filtered_headers_then_length_and_close() {
        let source = headers(&[
            ("content-type", "video/x-matroska"),
            ("content-length", "1000"),
            ("content-range", "bytes 0-9/1000"),
            ("connection", "keep-alive"),
        ]);
        let head = range_head(206, &source, 10, "Mon, 16 Dec 2026 19:00:00 GMT");
        assert_eq!(
            head,
            "HTTP/1.1 206 Partial Content\r\n\
             date: Mon, 16 Dec 2026 19:00:00 GMT\r\n\
             content-type: video/x-matroska\r\n\
             content-range: bytes 0-9/1000\r\n\
             content-length: 10\r\n\
             connection: close\r\n\
             \r\n"
        );
        assert!(range_head(200, &source, 1000, "d").starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(range_head(404, &source, 0, "d").starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(
            range_head(416, &source, 0, "d").starts_with("HTTP/1.1 416 Range Not Satisfiable\r\n")
        );
        assert!(range_head(500, &source, 0, "d").starts_with("HTTP/1.1 500 Status\r\n"));
    }

    #[test]
    fn piece_range_resolution_uses_octet_stream_and_exact_range_headers() {
        let resolution = resolve_media_request(Some("bytes=10-19"), 1003, "piece", MediaGate::Ok);
        assert_eq!(resolution.status, 206);
        assert_eq!(resolution.start, 10);
        assert_eq!(resolution.end, Some(19));
        assert_eq!(
            resolution.headers.get("content-range").map(String::as_str),
            Some("bytes 10-19/1003")
        );
        assert_eq!(
            resolution.headers.get("content-type").map(String::as_str),
            Some(OCTET_STREAM_CONTENT_TYPE)
        );
        assert_eq!(
            resolution.headers.get("content-length").map(String::as_str),
            Some("10")
        );
        let out_of_range = resolve_media_request(Some("bytes=0-"), 1003, "piece", MediaGate::Ok);
        assert_eq!(out_of_range.status, 206);
        assert_eq!(
            out_of_range
                .headers
                .get("content-range")
                .map(String::as_str),
            Some("bytes 0-1002/1003")
        );
    }

    #[test]
    fn info_tracks_parses_single_file_tracks_and_pieces() {
        let single = info_tracks(&map_of(json!({"size": 100}))).expect("single");
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].kind, "");
        assert_eq!(single[0].size, Some(100));
        assert!(single[0].pieces.is_none());
        assert!(info_tracks(&map_of(json!({"size": 0}))).is_none());
        assert!(info_tracks(&map_of(json!({"size": -5}))).is_none());
        assert!(info_tracks(&map_of(json!({"size": 100.0}))).is_none());

        let tracks = info_tracks(&map_of(json!({
            "tracks": [
                {"kind": "video", "size": 10},
                {"kind": "audio", "size": 5}
            ]
        })))
        .expect("tracks");
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].kind, "video");
        assert_eq!(tracks[0].size, Some(10));
        assert_eq!(tracks[1].kind, "audio");
        assert_eq!(tracks[1].size, Some(5));

        let bytes_as = info_tracks(&map_of(json!({
            "tracks": [{"kind": "video", "as": "bytes", "size": 10}]
        })))
        .expect("as bytes");
        assert_eq!(bytes_as[0].size, Some(10));

        assert!(
            info_tracks(&map_of(json!({
                "tracks": [{"kind": "text", "size": 10}]
            })))
            .is_none()
        );
        assert!(
            info_tracks(&map_of(json!({
                "tracks": [{"kind": "video", "size": 10}, {"kind": "audio", "size": 0}]
            })))
            .is_none()
        );
        assert!(
            info_tracks(&map_of(json!({
                "tracks": [{"kind": "video"}]
            })))
            .is_none()
        );
        assert!(
            info_tracks(&map_of(json!({
                "tracks": [
                    {"kind": "video", "size": 1},
                    {"kind": "video", "size": 1},
                    {"kind": "video", "size": 1},
                    {"kind": "video", "size": 1},
                    {"kind": "video", "size": 1}
                ]
            })))
            .is_none()
        );
        let pieces = info_tracks(&map_of(json!({
            "tracks": [{
                "kind": "video",
                "as": "pieces",
                "pieces": [{"init": true}, {"d": 6.0, "map": 0}]
            }]
        })))
        .expect("pieces");
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].kind, "video");
        assert!(pieces[0].size.is_none());
        assert_eq!(pieces[0].pieces.as_ref().map(|p| p.len()), Some(2));
        assert_eq!(
            ActiveRelay::specs_of(&pieces),
            vec![RelayTrackSpec::new("video", true)]
        );

        assert!(
            info_tracks(&map_of(json!({
                "tracks": [{
                    "kind": "video",
                    "as": "pieces",
                    "pieces": [{"d": 6.0, "map": 9}]
                }]
            })))
            .is_none()
        );
    }

    #[test]
    fn specs_of_keeps_single_file_as_no_tracks_and_defaults_empty_kind() {
        let single = info_tracks(&map_of(json!({"size": 10}))).unwrap();
        assert!(ActiveRelay::specs_of(&single).is_empty());

        let multi = vec![
            TrackInfo {
                kind: String::new(),
                size: Some(1),
                pieces: None,
            },
            TrackInfo {
                kind: "audio".to_string(),
                size: Some(2),
                pieces: None,
            },
        ];
        assert_eq!(
            ActiveRelay::specs_of(&multi),
            vec![
                RelayTrackSpec::new("video", false),
                RelayTrackSpec::new("audio", false),
            ]
        );
    }

    #[test]
    fn source_info_comparison_checks_tracks_name_and_duration() {
        let tracks = info_tracks(&map_of(json!({"size": 100}))).unwrap();
        let j1 = json!({"name": "a", "duration": 10.0});
        let first = source_info(j1.as_object().unwrap(), tracks.clone());

        let same = json!({"name": "a", "duration": 10.4});
        assert!(same_info(
            &first,
            &source_info(same.as_object().unwrap(), tracks.clone())
        ));
        let other_name = json!({"name": "b", "duration": 10.4});
        assert!(!same_info(
            &first,
            &source_info(other_name.as_object().unwrap(), tracks.clone())
        ));
        let missing = json!({"duration": 0});
        assert!(same_info(
            &first,
            &source_info(missing.as_object().unwrap(), tracks.clone())
        ));
        let other_duration = json!({"duration": 10.6});
        assert!(!same_info(
            &first,
            &source_info(other_duration.as_object().unwrap(), tracks.clone())
        ));

        let larger = info_tracks(&map_of(json!({"size": 101}))).unwrap();
        assert!(!same_info(
            &first,
            &source_info(missing.as_object().unwrap(), larger)
        ));

        let list_one = Arc::new(
            RelayPieceList::from_json(&json!({
                "pieces": [{"init": true}, {"d": 6.0, "map": 0}]
            }))
            .unwrap(),
        );
        let list_two = Arc::new(
            RelayPieceList::from_json(&json!({
                "pieces": [{"init": true}, {"d": 6.0, "map": 0}, {"d": 4.0, "map": 0}]
            }))
            .unwrap(),
        );
        let pieces_one = vec![TrackInfo {
            kind: "video".to_string(),
            size: None,
            pieces: Some(list_one),
        }];
        let pieces_two = vec![TrackInfo {
            kind: "video".to_string(),
            size: None,
            pieces: Some(list_two),
        }];
        let pieces_first = source_info(missing.as_object().unwrap(), pieces_one.clone());
        assert!(same_info(
            &pieces_first,
            &source_info(missing.as_object().unwrap(), pieces_one)
        ));
        assert!(!same_info(
            &pieces_first,
            &source_info(missing.as_object().unwrap(), pieces_two)
        ));
    }

    #[test]
    fn disposed_relay_drops_late_local_feeds() {
        let relay = ActiveRelay::from_member(1, "x", "t", Vec::new(), "m1", |_| {});
        let track = RelayTrack { kind: String::new(), bytes: None, pieces: None };
        let feed = Arc::new(LocalTrackFeed::new(Arc::new(track), relay.buffers()[0].clone()));
        let weak = Arc::downgrade(&feed);
        relay.dispose();
        assert!(!relay.try_set_local(vec![feed]));
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn pull_ids_route_to_one_track_at_every_supported_width() {
        for count in 1..=MediaRelay::MAX_TRACKS {
            let mut seen = std::collections::HashSet::new();
            for index in (0..count).rev() {
                let next_id = track_pull_ids(index, count);
                for _ in 0..64 {
                    let id = next_id();
                    assert!(seen.insert(id));
                    assert_eq!(pull_track(id, count), Some(index));
                }
            }
        }
        assert_eq!(pull_track(1, 0), None);
        assert_eq!(pull_track(0, 1), None);
        assert_eq!(pull_track(u64::from(u32::MAX) + 1, 2), None);
    }

    #[tokio::test]
    async fn mixed_pull_ids_survive_warm_promotion_and_reconnect() {
        let relay = ActiveRelay::warm_from_member("q", "x", Some("t".into()), "m", |_| {});
        let infos = info_tracks(&map_of(json!({
            "tracks": [
                {"kind": "video", "size": 1024},
                {"kind": "audio", "as": "pieces", "pieces": [{"d": 1.0}]}
            ]
        }))).unwrap();
        assert!(relay.channel_info(&infos));
        let buffers = relay.buffers();
        let mut previous = [0; 2];
        for id in 1..=2 {
            let (out, mut rx) = mpsc::unbounded_channel();
            let handle = ChannelHandle { id, out, closed: watch::channel(false).0 };
            relay.attach_channel(handle, infos.clone());
            let RelayTrackBuffer::Bytes(video) = &buffers[0] else { panic!() };
            let RelayTrackBuffer::Pieces(audio) = &buffers[1] else { panic!() };
            let mut reader = video.read("viewer", 0, 1024, None);
            let mut piece = Box::pin(audio.piece("viewer", 0));
            assert!(futures_util::poll!(reader.next()).is_pending());
            assert!(futures_util::poll!(piece.as_mut()).is_pending());
            let mut current = [0; 2];
            for _ in 0..2 {
                let frame = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                    .await.unwrap().unwrap();
                let OutFrame::Text(text) = frame else { panic!("closed") };
                let pull: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(pull["t"], "pull");
                let track = pull["track"].as_u64().unwrap() as usize;
                let pull_id = pull["id"].as_u64().unwrap();
                assert_eq!(pull_track(pull_id, buffers.len()), Some(track));
                assert_ne!(pull_id, previous[track]);
                current[track] = pull_id;
            }
            assert!(current.iter().all(|&id| id != 0));
            if id == 1 {
                relay.promote(1);
            } else {
                for (index, buffer) in buffers.iter().enumerate() {
                    buffer.feed_bytes_owned(previous[index], Bytes::from_static(b"old"));
                    buffer.feed_end(previous[index]);
                    buffer.feed_fail(previous[index], "late");
                    assert_eq!(buffer.bytes_from_feed(), 0);
                    buffer.feed_bytes_owned(current[index], Bytes::from_static(b"new"));
                    assert_eq!(buffer.bytes_from_feed(), 3);
                }
            }
            previous = current;
            relay.detach_channel(id);
        }
        relay.dispose();
    }

    #[test]
    fn active_relay_from_member_builds_one_buffer_per_track() {
        let single = ActiveRelay::from_member(1, "x", "t", Vec::new(), "m1", |_| {});
        assert_eq!(single.media_id(), 1);
        assert!(single.known());
        assert!(!single.live());
        assert!(single.buffer_at(None).is_some());
        assert!(single.buffer_at(Some(0)).is_some());
        assert!(single.buffer_at(Some(1)).is_none());
        assert!(single.buffer_at(Some(-1)).is_none());
        assert!(single.relay_buffer_at(None).is_some());
        single.dispose();
        assert!(!single.known());
        assert!(single.is_disposed());

        let tracks = vec![
            RelayTrackSpec::new("video", false),
            RelayTrackSpec::new("audio", false),
        ];
        let multi = ActiveRelay::from_member(2, "x", "t", tracks, "m2", |_| {});
        assert_eq!(multi.tracks().len(), 2);
        assert_eq!(multi.buffers().len(), 2);
        assert!(multi.buffer_at(None).is_none());
        assert!(multi.buffer_at(Some(0)).is_some());
        assert!(multi.buffer_at(Some(1)).is_some());
        assert!(multi.buffer_at(Some(2)).is_none());
        multi.dispose();

        let pieces = ActiveRelay::from_member(
            3,
            "x",
            "t",
            vec![RelayTrackSpec::new("video", true)],
            "m3",
            |_| {},
        );
        let buffer = pieces.buffer_at(Some(0)).expect("pieces buffer");
        assert!(buffer.is_pieces());
        assert_eq!(buffer.size(), None);
        assert_eq!(buffer.playlist(), None);
        assert!(buffer.list().is_none());
        pieces.dispose();
    }

    #[test]
    fn relay_need_uses_byte_track_size_over_duration() {
        let relay = ActiveRelay::from_member(1, "x", "t", Vec::new(), "", |_| {});
        assert_eq!(relay.need(100.0), 0);
        let buffer = relay.relay_buffer_at(None).expect("single buffer");
        buffer.attach(Arc::new(NoopFeed), 230_000_000);
        assert_eq!(relay.need(100.0), 2_300_000);
        assert_eq!(relay.need(0.0), 0);
        relay.dispose();
    }

    #[test]
    fn channel_info_checks_track_shapes_and_warm_learns_tracks() {
        let relay = ActiveRelay::from_member(
            1,
            "x",
            "t",
            vec![
                RelayTrackSpec::new("video", false),
                RelayTrackSpec::new("audio", false),
            ],
            "m",
            |_| {},
        );
        let good = info_tracks(&map_of(json!({
            "tracks": [
                {"kind": "video", "size": 10},
                {"kind": "audio", "size": 5}
            ]
        })))
        .unwrap();
        assert!(relay.channel_info(&good));

        let wrong_shape = info_tracks(&map_of(json!({
            "tracks": [
                {"kind": "video", "size": 10},
                {"kind": "audio", "as": "pieces", "pieces": [{"init": true}, {"d": 1.0, "map": 0}]}
            ]
        })))
        .unwrap();
        assert!(!relay.channel_info(&wrong_shape));
        assert!(!relay.channel_info(&info_tracks(&map_of(json!({"size": 10}))).unwrap()));
        relay.dispose();

        let warm = ActiveRelay::warm_from_member("q1", "x", Some("t".into()), "m", |_| {});
        assert_eq!(warm.media_id(), -1);
        assert!(warm.warm());
        assert_eq!(warm.queue_id.as_deref(), Some("q1"));
        assert!(!warm.known());
        assert!(warm.buffers().is_empty());
        let infos = info_tracks(&map_of(json!({"size": 10}))).unwrap();
        assert!(warm.channel_info(&infos));
        assert!(warm.known());
        assert_eq!(warm.tracks(), Vec::<RelayTrackSpec>::new());
        warm.dispose();
    }

    #[test]
    fn warm_relay_starts_small_and_promotes_to_full_budgets() {
        let relay = ActiveRelay::warm_from_member("q1", "x", Some("t".into()), "m", |_| {});
        let infos = info_tracks(&map_of(json!({"size": 1000}))).unwrap();
        assert!(relay.channel_info(&infos));
        let feed: Arc<dyn RelayFeed> = Arc::new(NoopFeed);
        relay.attach_all(vec![feed], &infos);
        let buffer = relay.relay_buffer_at(None).expect("buffer");
        assert_eq!(
            buffer.ahead(),
            RelayConstants::RELAY_WARM_AHEAD_BYTES as u64
        );
        assert_eq!(buffer.back(), RelayConstants::RELAY_WARM_BACK_BYTES as u64);
        assert_eq!(relay.bytes_from_feed(), 0);

        relay.promote(9);
        assert_eq!(relay.media_id(), 9);
        assert!(!relay.warm());
        assert_eq!(buffer.ahead(), RelayConstants::RELAY_AHEAD_BYTES as u64);
        assert_eq!(buffer.back(), RelayConstants::RELAY_BACK_BYTES as u64);
        relay.dispose();
    }

    #[test]
    fn ensure_tracks_only_sets_unknown_member_relays() {
        let warm = ActiveRelay::warm_from_member("q1", "x", Some("t".into()), "m", |_| {});
        warm.ensure_tracks(&[RelayTrackSpec::new("video", false)]);
        assert!(warm.known());
        assert_eq!(warm.tracks(), Vec::<RelayTrackSpec>::new());
        warm.dispose();

        let member = ActiveRelay::from_member(1, "x", "t", Vec::new(), "m", |_| {});
        member.ensure_tracks(&[RelayTrackSpec::new("video", true)]);
        assert!(member.tracks().is_empty());
        member.dispose();
    }

    struct VecSink(Vec<u8>);

    impl AsyncWrite for VecSink {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.get_mut().0.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn write_relay_range_writes_head_then_body_with_close() {
        let (_keep_input, input) = tokio::io::duplex(64);
        let source = headers(&[
            ("content-type", "video/mp4"),
            ("content-length", "100"),
            ("connection", "keep-alive"),
            ("content-range", "bytes 0-5/10"),
        ]);
        let body = stream::iter(vec![
            Ok::<Bytes, RelayReadError>(Bytes::from_static(b"abc")),
            Ok(Bytes::from_static(b"def")),
        ]);
        let mut out = VecSink(Vec::new());
        let mut broke = Vec::new();
        let reset = write_relay_range_with(
            input,
            &mut out,
            206,
            &source,
            6,
            Some(body),
            Duration::from_millis(50),
            |error: &RelayReadError| broke.push(error.to_string()),
        )
        .await;
        assert!(!reset);
        assert!(broke.is_empty(), "no break: {broke:?}");
        let text = String::from_utf8(out.0).expect("utf8");
        assert!(text.starts_with("HTTP/1.1 206 Partial Content\r\n"));
        assert!(text.contains("\r\ndate: "));
        assert!(text.contains("\r\ncontent-type: video/mp4\r\n"));
        assert!(text.contains("\r\ncontent-range: bytes 0-5/10\r\n"));
        assert!(text.contains("\r\ncontent-length: 6\r\nconnection: close\r\n\r\n"));
        assert!(!text.contains("content-length: 100"));
        assert!(!text.contains("keep-alive"));
        assert!(text.ends_with("abcdef"));
    }

    #[tokio::test]
    async fn write_relay_range_reports_ended_plainly_and_other_errors_as_reset() {
        let (_keep_input, input) = tokio::io::duplex(64);
        let source = headers(&[("content-type", "video/mp4")]);
        let mut out = VecSink(Vec::new());
        let mut broke = Vec::new();
        let body = stream::iter(vec![Err::<Bytes, RelayReadError>(RelayReadError::Ended(
            RelayEnded,
        ))]);
        let reset = write_relay_range_with(
            input,
            &mut out,
            200,
            &source,
            6,
            Some(body),
            Duration::from_millis(50),
            |error: &RelayReadError| broke.push(error.to_string()),
        )
        .await;
        assert!(!reset, "RelayEnded closes plainly");
        assert_eq!(broke, vec!["relay ended".to_string()]);
        let text = String::from_utf8(out.0).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.ends_with("\r\n\r\n"));

        let (_keep_input, input) = tokio::io::duplex(64);
        let mut out = VecSink(Vec::new());
        let mut broke = Vec::new();
        let body = stream::iter(vec![Err::<Bytes, RelayReadError>(
            RelayReadError::Missing { offset: 7 },
        )]);
        let reset = write_relay_range_with(
            input,
            &mut out,
            200,
            &source,
            6,
            Some(body),
            Duration::from_millis(50),
            |error: &RelayReadError| broke.push(error.to_string()),
        )
        .await;
        assert!(reset, "a missing read is a broken body");
        assert_eq!(broke.len(), 1);
    }

    #[tokio::test]
    async fn range_http_response_waits_for_first_bytes_then_streams_them() {
        let source = headers(&[("content-type", "video/mp4"), ("content-length", "100")]);
        let body = stream::iter(vec![
            Ok::<Bytes, RelayReadError>(Bytes::from_static(b"ab")),
            Ok(Bytes::from_static(b"cd")),
        ]);
        let response = range_http_response_with_wait(
            206,
            &source,
            4,
            Some(body),
            Duration::from_millis(50),
            Arc::new(|_: &RelayReadError| {}),
        )
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("4")
        );
        assert_eq!(
            response
                .headers()
                .get(CONNECTION)
                .and_then(|v| v.to_str().ok()),
            Some("close")
        );
        assert_eq!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("video/mp4")
        );
        let collected = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(collected.as_ref(), b"abcd".as_slice());
    }

    #[tokio::test]
    async fn range_http_response_times_out_headers_and_still_streams_later_bytes() {
        let source = headers(&[("content-type", "video/mp4")]);
        let buffer = RelayBuffer::with_options(RelayBufferOptions {
            ahead: RelayBuffer::SLICE,
            back: 0,
            pin: 0,
            wait_limit: Duration::from_secs(2),
            together: None,
            next_id: None,
        });
        let started = Instant::now();
        let body = Some(buffer.read("v", 0, 3, None));
        // No feed attached: the read would wait; the header wait must expire
        // first and the response still be produced.
        let response = range_http_response_with_wait(
            200,
            &source,
            4,
            body,
            Duration::from_millis(30),
            Arc::new(|_: &RelayReadError| {}),
        )
        .await;
        assert!(started.elapsed() >= Duration::from_millis(25));
        assert_eq!(response.status(), StatusCode::OK);
        drop(response);
        buffer.dispose();
    }
}
