// Vendored from the MIT-licensed rustysync Starsync port (poland4000); see NOTICE.md.
// Upstream: crates/starsync-core/src/relay.rs
//! Port of `packages/core/lib/src/relay.dart`.
//!
//! The relay channel: a member's machine (the source) serves the current
//! media's bytes to the server, which buffers them for every viewer
//! (`/r/...`). The source dials out (works behind NAT/CGNAT) on its own
//! WebSocket, so video bytes never queue behind `/sync` messages. A media
//! is one track (a file) or several (a page's separate video and audio); a
//! track is a byte stream or pieces (a segmented playlist, see
//! [`crate::relay_pieces`]).
//!
//! ```text
//!   source -> server  {"t":"info","size":N}               first frame, one track
//!                     {"t":"info","tracks":[{"kind":"video","size":N},...]}
//!                     {"t":"info","tracks":[{"kind":"video","as":"pieces",
//!                                            "pieces":[{"init":true},{"d":6.0,"map":0},...]}]}
//!                     binary [u32 BE pull id][bytes]      in order per pull
//!                     {"t":"end","id":1}                  pull complete
//!                     {"t":"fail","id":1,"reason":"..."}  cannot read
//!   server -> source  {"t":"pull","id":1,"track":0,"start":0,"end":N}
//!                                                         bytes start..end
//!                     {"t":"pull","id":2,"track":0,"piece":17}  one piece, whole
//!                     {"t":"ack","id":1,"n":65536}         n bytes arrived
//!                     {"t":"cancel","id":1}               stop this pull
//! ```
//!
//! Pull ids are unique across tracks. Flow control is on the source: one
//! adaptive in-flight budget per connection (see [`RelayWindow`]), shared by
//! the tracks; a cancelled pull's unacked bytes are written off.
//!
//! # Interface notes (integration seams)
//!
//! - [`RelayTrackSpec`] comes from [`crate::protocol`] as
//!   `RelayTrackSpec { kind: String, pieces: bool }` (the shape assumed by
//!   `tests/relay_pieces_parity.rs`).
//! - Logging uses [`crate::logging`]: `create_logger("relay")` with
//!   `info`/`warning`, `log_url(impl Display) -> String`, and
//!   `LogThrottle::new(burst, window)` with
//!   `allow(&mut self, key) -> Option<String>`.
//! - [`RelayError`] is the boxed error shape used by `link_probe.rs` and
//!   `relay_pieces.rs` (`Box<dyn Error + Send + Sync>`); an
//!   `UpstreamHttpException` can be downcast out of it.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures_util::future::try_join_all;
use futures_util::stream::{self, BoxStream};
use futures_util::{SinkExt, StreamExt};
use indexmap::IndexMap;
use parking_lot::{Mutex as ParkingMutex, RwLock};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::StatusCode;
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HeaderMap, HeaderName,
    HeaderValue, RANGE,
};
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message, Utf8Bytes};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use url::Url;

use crate::constants::RelayConstants;
use crate::logging::{LogThrottle, create_logger, log_url};
use crate::protocol::RelayTrackSpec;
use crate::relay_pieces::RelayPieceList;

/// The error type of the relay streams and operations: Dart's untyped
/// exceptions. [`UpstreamHttpException`] can be downcast to inspect a
/// non-2xx upstream answer.
pub type RelayError = Box<dyn std::error::Error + Send + Sync>;

/// A stream of relayed bytes (`Result` items; dropping it stops the read).
pub type RelayByteStream = BoxStream<'static, Result<Bytes, RelayError>>;

/// Close code the server uses for "you are not (or no longer) the source of
/// the current media": the source stops instead of reconnecting.
pub const RELAY_CLOSE_NOT_SOURCE: u16 = 4001;

/// Relay channel: its `info` differs from the media's first one (another
/// file); the relay ends and the source stops (`CloseCodes.relayOtherMedia`).
pub const RELAY_CLOSE_OTHER_MEDIA: u16 = 4002;

/// Relay channel: a newer channel for the same relay replaced it; the
/// source stops (`CloseCodes.relayReplaced`).
pub const RELAY_CLOSE_REPLACED: u16 = 4003;

/// Close codes after which a source stops for good: not the source (4001),
/// another media than the relay's (4002), replaced by a newer channel
/// (4003).
pub const RELAY_STOP_CODES: [u16; 3] = [
    RELAY_CLOSE_NOT_SOURCE,
    RELAY_CLOSE_OTHER_MEDIA,
    RELAY_CLOSE_REPLACED,
];

/// A relay channel cannot tell a source from a closing connection forever
/// in the past; this is the Dart `WebSocket.close` behaviour mirrored: a
/// normal local close.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(20);
const FILE_READ_CHUNK_BYTES: usize = 64 * 1024;

fn box_err<E: std::error::Error + Send + Sync + 'static>(err: E) -> RelayError {
    Box::new(err)
}

fn msg_error(message: impl Into<String>) -> RelayError {
    Box::from(message.into())
}

fn log_info(message: &str) {
    create_logger("relay").info(message);
}

fn log_warning(message: &str) {
    create_logger("relay").warning(message);
}

static UPSTREAM_THROTTLE: OnceLock<ParkingMutex<LogThrottle>> = OnceLock::new();
static READ_THROTTLE: OnceLock<ParkingMutex<LogThrottle>> = OnceLock::new();

fn upstream_throttle() -> &'static ParkingMutex<LogThrottle> {
    UPSTREAM_THROTTLE
        .get_or_init(|| ParkingMutex::new(LogThrottle::new(3, Duration::from_secs(30))))
}

fn read_throttle() -> &'static ParkingMutex<LogThrottle> {
    READ_THROTTLE.get_or_init(|| ParkingMutex::new(LogThrottle::new(3, Duration::from_secs(30))))
}

// ------------------------------------------------------------ URL / EDL helpers

/// Characters Dart's `Uri.encodeComponent` leaves unescaped:
/// `A-Z a-z 0-9 - _ . ! ~ * ' ( )`.
const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// The `<name>` segment of a `/r/` URL: the media name URL-encoded, its
/// slashes made `_` first (a page title can hold a URL, and an encoded
/// slash still splits the path). The server ignores the segment.
pub fn relay_url_name(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| if c == '/' || c == '\\' { '_' } else { c })
        .collect();
    utf8_percent_encode(&replaced, URI_COMPONENT).to_string()
}

/// An mpv `edl://` URL playing `urls` as the streams of one file (a video
/// track and its audio track), each `%<byte length>%`-framed so `;` and
/// `,` inside a URL are safe.
pub fn mpv_edl<S: AsRef<str>>(urls: &[S]) -> String {
    let parts: Vec<String> = urls
        .iter()
        .map(|u| {
            let u = u.as_ref();
            format!("!no_clip;%{}%{}", u.len(), u)
        })
        .collect();
    format!("edl://{}", parts.join(";!new_stream;"))
}

/// What a viewer opens for relayed media at `base`
/// (`http://<host>/r/<sid>/<token>/<mediaId>`): `<base>/<name>` for one
/// file; with `tracks`, each track's URL (`<base>/<i>/<name>`, a pieces
/// track's playlist `<base>/<i>/<name>.m3u8`), several played together as
/// an mpv EDL (see [`mpv_edl`]).
pub fn relay_viewer_url(base: &str, name: &str, tracks: &[RelayTrackSpec]) -> String {
    let n = relay_url_name(name);
    if tracks.is_empty() {
        return format!("{base}/{n}");
    }
    let urls: Vec<String> = tracks
        .iter()
        .enumerate()
        .map(|(i, t)| format!("{base}/{i}/{n}{}", if t.pieces { ".m3u8" } else { "" }))
        .collect();
    if urls.len() == 1 {
        urls.into_iter().next().expect("one URL")
    } else {
        mpv_edl(&urls)
    }
}

// ------------------------------------------------------------- binary framing

/// Binary relay frame: 4-byte big-endian pull id, then payload.
pub fn encode_relay_frame(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Splits a binary relay frame into `(pull id, payload view)`. A frame
/// shorter than the 4-byte id is a `FormatException` ("short relay frame").
pub fn decode_relay_frame(frame: &[u8]) -> Result<(u32, &[u8]), RelayError> {
    if frame.len() < 4 {
        return Err(msg_error("short relay frame"));
    }
    let id = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]);
    Ok((id, &frame[4..]))
}

// ------------------------------------------------------------------- errors

/// A non-2xx answer from an [`HttpRelayBytes`] upstream
/// (`UpstreamHttpException` in Dart). Shown as `upstream HTTP <status>`
/// (see `relay_pieces.rs`, which downcasts it from stream errors).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamHttpException {
    /// The HTTP status the upstream answered.
    pub status: u16,
    /// The upstream URL that was asked.
    pub url: Url,
}

impl UpstreamHttpException {
    pub fn new(status: u16, url: Url) -> Self {
        Self { status, url }
    }

    /// The message without the type prefix (`upstream HTTP <status>`).
    pub fn message(&self) -> String {
        format!("upstream HTTP {}", self.status)
    }
}

impl fmt::Display for UpstreamHttpException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "upstream HTTP {}", self.status)
    }
}

impl std::error::Error for UpstreamHttpException {}

/// The other HTTP failures of the relay readers (Dart's `HttpException`:
/// not a video file, size unknown, Range ignored, ended early).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayHttpException {
    /// The message (`not a video file (text/html)`, `upstream size unknown`,
    /// `upstream ignores Range`, `upstream ended early`).
    pub message: String,
    /// The upstream URL.
    pub url: Url,
}

impl RelayHttpException {
    pub fn new(message: impl Into<String>, url: Url) -> Self {
        Self {
            message: message.into(),
            url,
        }
    }
}

impl fmt::Display for RelayHttpException {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RelayHttpException {}

fn http_error(message: impl Into<String>, url: &Url) -> RelayError {
    box_err(RelayHttpException::new(message, url.clone()))
}

fn upstream_error(status: u16, url: &Url) -> RelayError {
    box_err(UpstreamHttpException::new(status, url.clone()))
}

/// Whether an upstream failure is worth another try after a pause: a cut
/// connection, a timeout, a 5xx, and the refusals a CDN gives a client it
/// thinks is too busy (412, 429). 403/410 (an expired URL) is the page's
/// job; anything else is final.
pub fn retryable_upstream(err: &RelayError) -> bool {
    if let Some(e) = err.downcast_ref::<UpstreamHttpException>() {
        return e.status == 412 || e.status == 429 || e.status >= 500;
    }
    if err.downcast_ref::<RelayHttpException>().is_some() {
        return true;
    }
    if err.downcast_ref::<std::io::Error>().is_some() {
        return true;
    }
    if let Some(e) = err.downcast_ref::<reqwest::Error>() {
        return !e.is_builder();
    }
    false
}

/// The wait before the next pull after `failures` failed ones in a row:
/// 250 ms doubling to [`RelayConstants::RELAY_RETRY_MAX_MS`] (a source whose
/// upstream keeps failing must not be asked again and again at once).
pub fn relay_retry_delay(failures: i64) -> Duration {
    if failures <= 0 {
        return Duration::ZERO;
    }
    let shift = (failures - 1).min(10) as u32;
    let ms = (250u64 << shift).min(RelayConstants::RELAY_RETRY_MAX_MS);
    Duration::from_millis(ms)
}

/// A source's channel reconnect backoff (`RelaySource` default): 500 ms
/// doubling to 8 s, capped at [`RelayConstants::RELAY_RETRY_MAX_MS`].
pub fn default_relay_backoff(attempt: u32) -> Duration {
    let ms = 500u64
        .saturating_mul(1u64 << attempt.min(4))
        .min(RelayConstants::RELAY_RETRY_MAX_MS);
    Duration::from_millis(ms)
}

/// Budget split for a media's tracks: the whole `(ahead, back)` for one
/// track (or none), else each track's share by size, never under
/// [`RelayConstants::RELAY_TRACK_FLOOR_BYTES`]. Mirrors `relayBudgets` in
/// `packages/server/lib/src/relay_routes.dart`; also used by the warm and
/// shared readers with their smaller budgets.
pub fn relay_budgets_with(sizes: &[u64], ahead: u64, back: u64) -> Vec<(u64, u64)> {
    if sizes.len() <= 1 {
        return sizes.iter().map(|_| (ahead, back)).collect();
    }
    let total: u128 = sizes.iter().map(|&n| n as u128).sum();
    let floor = RelayConstants::RELAY_TRACK_FLOOR_BYTES as u64;
    let share = |all: u64, n: u64| -> u64 {
        if total == 0 {
            return floor;
        }
        // Dart: max(floor, (all * (n / total)).round()) — both sides are
        // doubles there too, so this matches its rounding.
        let v = (all as f64) * (n as f64 / total as f64);
        floor.max(v.round() as u64)
    };
    sizes
        .iter()
        .map(|&n| (share(ahead, n), share(back, n)))
        .collect()
}

/// [`relay_budgets_with`] with the default ahead/back budgets
/// ([`RelayConstants::RELAY_AHEAD_BYTES`] / [`RelayConstants::RELAY_BACK_BYTES`]).
pub fn relay_budgets(sizes: &[u64]) -> Vec<(u64, u64)> {
    relay_budgets_with(
        sizes,
        RelayConstants::RELAY_AHEAD_BYTES as u64,
        RelayConstants::RELAY_BACK_BYTES as u64,
    )
}

// ---------------------------------------------------------------- RelayBytes

/// Where a source reads the media from.
#[async_trait]
pub trait RelayBytes: Send + Sync {
    /// Total length in bytes.
    async fn size(&self) -> Result<u64, RelayError>;

    /// Bytes `start..=end` (inclusive), in order. Dropping the stream stops
    /// reading.
    fn read(&self, start: u64, end: u64) -> RelayByteStream;

    async fn close(&self) -> Result<(), RelayError>;
}

#[async_trait]
impl<T: RelayBytes + ?Sized> RelayBytes for Arc<T> {
    async fn size(&self) -> Result<u64, RelayError> {
        (**self).size().await
    }

    fn read(&self, start: u64, end: u64) -> RelayByteStream {
        (**self).read(start, end)
    }

    async fn close(&self) -> Result<(), RelayError> {
        (**self).close().await
    }
}

/// Local file bytes (`FileRelayBytes` in Dart): `size` from the file length,
/// `read` a ranged file stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRelayBytes {
    /// The file read from.
    pub file: PathBuf,
}

impl FileRelayBytes {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }

    pub fn path(&self) -> &Path {
        &self.file
    }
}

impl From<PathBuf> for FileRelayBytes {
    fn from(file: PathBuf) -> Self {
        Self { file }
    }
}

impl From<&Path> for FileRelayBytes {
    fn from(file: &Path) -> Self {
        Self {
            file: file.to_path_buf(),
        }
    }
}

#[async_trait]
impl RelayBytes for FileRelayBytes {
    async fn size(&self) -> Result<u64, RelayError> {
        let meta = tokio::fs::metadata(&self.file).await?;
        Ok(meta.len())
    }

    fn read(&self, start: u64, end: u64) -> RelayByteStream {
        file_read_stream(self.file.clone(), start, end)
    }

    async fn close(&self) -> Result<(), RelayError> {
        Ok(())
    }
}

enum FileReadState {
    Init {
        path: PathBuf,
        start: u64,
        left: u64,
    },
    Open {
        file: tokio::fs::File,
        left: u64,
    },
    Done,
}

fn file_read_stream(path: PathBuf, start: u64, end: u64) -> RelayByteStream {
    if start > end {
        return stream::empty::<Result<Bytes, RelayError>>().boxed();
    }
    let left = end.saturating_sub(start).saturating_add(1);
    let initial = FileReadState::Init { path, start, left };
    stream::unfold(initial, |state| async move {
        let mut state = state;
        loop {
            match state {
                FileReadState::Done => return None,
                FileReadState::Init { path, start, left } => {
                    let mut file = match tokio::fs::File::open(&path).await {
                        Ok(f) => f,
                        Err(e) => {
                            return Some((Err(box_err(e)), FileReadState::Done));
                        }
                    };
                    if let Err(e) = file.seek(std::io::SeekFrom::Start(start)).await {
                        return Some((Err(box_err(e)), FileReadState::Done));
                    }
                    state = FileReadState::Open { file, left };
                }
                FileReadState::Open { mut file, left } => {
                    if left == 0 {
                        return None;
                    }
                    let want = left.min(FILE_READ_CHUNK_BYTES as u64) as usize;
                    let mut buf = vec![0u8; want];
                    match file.read(&mut buf).await {
                        Err(e) => return Some((Err(box_err(e)), FileReadState::Done)),
                        Ok(0) => return None,
                        Ok(n) => {
                            buf.truncate(n);
                            let remaining = left - n as u64;
                            let next = if remaining == 0 {
                                FileReadState::Done
                            } else {
                                FileReadState::Open {
                                    file,
                                    left: remaining,
                                }
                            };
                            return Some((Ok(Bytes::from(buf)), next));
                        }
                    }
                }
            }
        }
    })
    .boxed()
}

// ------------------------------------------------------------- HTTP upstream

/// Logs an upstream answer that is not the media (status, what was asked,
/// the names of the headers sent), a few per host and status at a time.
pub fn log_upstream_refusal<I>(status: u16, url: &Url, what: &str, header_names: I)
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    let host = url.host_str().unwrap_or("");
    let key = format!("{host} {status}");
    let pass = {
        let mut throttle = upstream_throttle().lock();
        throttle.allow(&key)
    };
    let Some(pass) = pass else {
        return;
    };
    let names = header_names
        .into_iter()
        .map(|s| s.as_ref().to_owned())
        .collect::<Vec<_>>()
        .join(", ");
    log_warning(&format!(
        "{pass}upstream {status} for {what} of {} (sent headers: {names})",
        log_url(url.as_str())
    ));
}

#[derive(Clone)]
struct HttpConfig {
    url: Url,
    headers: IndexMap<String, String>,
    client: reqwest::Client,
}

/// A non-2xx answer from an [`HttpRelayBytes`] upstream.
fn build_http_headers(
    headers: &IndexMap<String, String>,
    range: &str,
) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|_| format!("invalid header name {k:?}"))?;
        let value =
            HeaderValue::from_str(v).map_err(|_| format!("invalid header value for {k:?}"))?;
        map.insert(name, value);
    }
    let range_value =
        HeaderValue::from_str(range).map_err(|_| format!("invalid Range header {range:?}"))?;
    // Dart sets these after the caller's headers, replacing them.
    map.insert(RANGE, range_value);
    map.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    Ok(map)
}

async fn http_get(config: &HttpConfig, range: &str) -> Result<reqwest::Response, RelayError> {
    let headers =
        build_http_headers(&config.headers, range).map_err(|m| http_error(m, &config.url))?;
    let request = config
        .client
        .get(config.url.clone())
        .headers(headers)
        .send();
    let res = match tokio::time::timeout(UPSTREAM_TIMEOUT, request).await {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => return Err(box_err(e)),
        Err(_) => {
            return Err(box_err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "upstream request timed out after 20 s",
            )));
        }
    };
    let status = res.status();
    if status != StatusCode::OK && status != StatusCode::PARTIAL_CONTENT {
        let code = status.as_u16();
        let names: Vec<String> = config.headers.keys().cloned().collect();
        log_upstream_refusal(code, &config.url, range, &names);
        return Err(upstream_error(code, &config.url));
    }
    Ok(res)
}

/// The media type of a `Content-Type` header (`text/html; charset=utf-8`
/// -> `text/html`); empty when absent or malformed.
fn response_mime_type(headers: &HeaderMap) -> String {
    let raw = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    raw.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// `bytes 0-0/12345` -> `Some(12345)`; `bytes 0-0/*` (or anything without a
/// numeric total after the last `/`) -> `None`. The whole value is parsed
/// when there is no `/`, matching Dart's `split('/').last`.
pub fn parse_content_range_total(value: &str) -> Option<u64> {
    let total = value.rsplit('/').next()?.trim();
    total.parse::<u64>().ok()
}

fn header_names_csv(headers: &IndexMap<String, String>) -> String {
    headers.keys().cloned().collect::<Vec<_>>().join(", ")
}

enum HttpReadPhase {
    NeedRequest,
    Reading {
        limit: u64,
        is_200: bool,
        stream: BoxStream<'static, Result<Bytes, RelayError>>,
    },
    Done,
}

struct HttpReadState {
    config: Arc<HttpConfig>,
    chunk_size: u64,
    pos: u64,
    end: u64,
    phase: HttpReadPhase,
}

async fn http_read_next(
    mut state: HttpReadState,
) -> Option<(Result<Bytes, RelayError>, HttpReadState)> {
    loop {
        let phase = std::mem::replace(&mut state.phase, HttpReadPhase::Done);
        match phase {
            HttpReadPhase::Done => return None,
            HttpReadPhase::NeedRequest => {
                if state.pos > state.end {
                    state.phase = HttpReadPhase::Done;
                    return None;
                }
                let last = if state.chunk_size > 0 {
                    state
                        .end
                        .min(state.pos.saturating_add(state.chunk_size - 1))
                } else {
                    state.end
                };
                let range = format!("bytes={}-{}", state.pos, last);
                let res = match http_get(&state.config, &range).await {
                    Ok(res) => res,
                    Err(e) => {
                        state.phase = HttpReadPhase::Done;
                        return Some((Err(e), state));
                    }
                };
                if res.status() == StatusCode::OK {
                    if state.pos > 0 {
                        state.phase = HttpReadPhase::Done;
                        return Some((
                            Err(http_error("upstream ignores Range", &state.config.url)),
                            state,
                        ));
                    }
                    let stream = res
                        .bytes_stream()
                        .map(|r| r.map_err(|e| box_err(e)))
                        .boxed();
                    state.phase = HttpReadPhase::Reading {
                        limit: state.end,
                        is_200: true,
                        stream,
                    };
                } else {
                    let stream = res
                        .bytes_stream()
                        .map(|r| r.map_err(|e| box_err(e)))
                        .boxed();
                    state.phase = HttpReadPhase::Reading {
                        limit: last,
                        is_200: false,
                        stream,
                    };
                }
            }
            HttpReadPhase::Reading {
                limit,
                is_200,
                mut stream,
            } => match stream.next().await {
                Some(Err(e)) => {
                    state.phase = HttpReadPhase::Done;
                    return Some((Err(e), state));
                }
                Some(Ok(chunk)) => {
                    if chunk.is_empty() {
                        state.phase = HttpReadPhase::Reading {
                            limit,
                            is_200,
                            stream,
                        };
                        continue;
                    }
                    let need = limit.saturating_sub(state.pos).saturating_add(1);
                    let max_take = usize::try_from(need).unwrap_or(usize::MAX);
                    let take = chunk.len().min(max_take);
                    if take == 0 {
                        state.phase = if is_200 || state.pos > state.end {
                            HttpReadPhase::Done
                        } else {
                            HttpReadPhase::NeedRequest
                        };
                        continue;
                    }
                    let out = if take == chunk.len() {
                        chunk
                    } else {
                        chunk.slice(0..take)
                    };
                    state.pos += take as u64;
                    if state.pos > limit {
                        state.phase = if is_200 || state.pos > state.end {
                            HttpReadPhase::Done
                        } else {
                            HttpReadPhase::NeedRequest
                        };
                    } else {
                        state.phase = HttpReadPhase::Reading {
                            limit,
                            is_200,
                            stream,
                        };
                    }
                    return Some((Ok(out), state));
                }
                None => {
                    if state.pos <= limit {
                        state.phase = HttpReadPhase::Done;
                        return Some((
                            Err(http_error("upstream ended early", &state.config.url)),
                            state,
                        ));
                    }
                    state.phase = if is_200 || state.pos > state.end {
                        HttpReadPhase::Done
                    } else {
                        HttpReadPhase::NeedRequest
                    };
                }
            },
        }
    }
}

fn http_read_stream(config: HttpConfig, chunk_size: u64, start: u64, end: u64) -> RelayByteStream {
    if start > end {
        return stream::empty::<Result<Bytes, RelayError>>().boxed();
    }
    let initial = HttpReadState {
        config: Arc::new(config),
        chunk_size,
        pos: start,
        end,
        phase: HttpReadPhase::NeedRequest,
    };
    stream::unfold(initial, |state| async move { http_read_next(state).await }).boxed()
}

/// An HTTP(S) resource with Range support, e.g. a link or a Jellyfin
/// stream; `headers` (auth, cookies) never leave this machine. A read is
/// one GET per `chunk_size` bytes, back to back (see
/// [`RelayConstants::RELAY_UPSTREAM_CHUNK_BYTES`]).
pub struct HttpRelayBytes {
    /// The upstream URL (query string included).
    pub url: Url,
    /// Headers sent on every GET (`Authorization`, `Cookie`, `Referer`, ...).
    pub headers: IndexMap<String, String>,
    /// Bytes per GET; 0 means one GET for the whole requested range.
    pub chunk_size: u64,
    client: reqwest::Client,
    size: tokio::sync::Mutex<Option<u64>>,
}

impl HttpRelayBytes {
    /// The defaults: no extra headers, [`RelayConstants::RELAY_UPSTREAM_CHUNK_BYTES`],
    /// a fresh `reqwest::Client`.
    pub fn new(url: Url) -> Self {
        Self {
            url,
            headers: IndexMap::new(),
            chunk_size: RelayConstants::RELAY_UPSTREAM_CHUNK_BYTES as u64,
            client: reqwest::Client::new(),
            size: tokio::sync::Mutex::new(None),
        }
    }

    /// Every part of the Dart constructor at once.
    pub fn with_options(
        url: Url,
        headers: IndexMap<String, String>,
        chunk_size: u64,
        client: Option<reqwest::Client>,
    ) -> Self {
        Self {
            url,
            headers,
            chunk_size,
            client: client.unwrap_or_else(reqwest::Client::new),
            size: tokio::sync::Mutex::new(None),
        }
    }

    /// `HttpRelayBytes(url, headers: map)` (default chunk size and client).
    pub fn with_headers<I, K, V>(url: Url, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let headers: IndexMap<String, String> = headers
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        Self::with_options(
            url,
            headers,
            RelayConstants::RELAY_UPSTREAM_CHUNK_BYTES as u64,
            None,
        )
    }

    /// Alias for [`HttpRelayBytes::with_headers`].
    pub fn new_with_headers<I, K, V>(url: Url, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self::with_headers(url, headers)
    }

    pub fn chunk_size(mut self, chunk_size: u64) -> Self {
        self.chunk_size = chunk_size;
        self
    }

    /// Sets the GET chunk size from an integer (Dart's `chunkSize`; 0 or
    /// negative means one GET for the whole range).
    pub fn with_chunk_size<C: TryInto<u64>>(mut self, chunk_size: C) -> Self {
        self.chunk_size = chunk_size.try_into().unwrap_or(0);
        self
    }

    pub fn headers(mut self, headers: IndexMap<String, String>) -> Self {
        self.headers = headers;
        self
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    pub fn client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    fn config(&self) -> HttpConfig {
        HttpConfig {
            url: self.url.clone(),
            headers: self.headers.clone(),
            client: self.client.clone(),
        }
    }
}

#[async_trait]
impl RelayBytes for HttpRelayBytes {
    async fn size(&self) -> Result<u64, RelayError> {
        let mut slot = self.size.lock().await;
        if let Some(n) = *slot {
            return Ok(n);
        }
        let config = self.config();
        let res = http_get(&config, "bytes=0-0").await?;
        let status = res.status();
        let mime = response_mime_type(res.headers());
        let content_range = res
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let content_length = res
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<i64>().ok());
        // Only headers are needed. A server ignoring Range can send an
        // entire movie here or leave its body open indefinitely.
        drop(res);
        // A web page (YouTube and co.) only a player can resolve, not a file.
        if mime.starts_with("text/") {
            return Err(http_error(
                format!("not a video file ({mime})"),
                &config.url,
            ));
        }
        // `bytes 0-0/12345`; a server ignoring Range answers 200 with the length.
        let total = content_range
            .as_deref()
            .and_then(parse_content_range_total)
            .and_then(|n| i64::try_from(n).ok());
        let n = total.unwrap_or_else(|| {
            if status == StatusCode::OK {
                content_length.unwrap_or(-1)
            } else {
                -1
            }
        });
        if n <= 0 {
            return Err(http_error("upstream size unknown", &config.url));
        }
        log_info(&format!(
            "upstream {}: {} {}, {n} bytes (headers: {})",
            log_url(config.url.as_str()),
            status.as_u16(),
            mime,
            header_names_csv(&config.headers)
        ));
        *slot = Some(n as u64);
        Ok(n as u64)
    }

    fn read(&self, start: u64, end: u64) -> RelayByteStream {
        http_read_stream(self.config(), self.chunk_size, start, end)
    }

    async fn close(&self) -> Result<(), RelayError> {
        // `reqwest::Client` has no force-close; dropping the last clone (or
        // the whole `HttpRelayBytes`) closes its idle pool.
        Ok(())
    }
}

// --------------------------------------------------------------- RelayWindow

/// The time source of [`RelayWindow`]: monotonic microseconds from an
/// arbitrary origin. Injectable so flow control is deterministic in tests.
pub trait RelayClock: Send + Sync {
    fn now_us(&self) -> i64;
}

impl<T: RelayClock + ?Sized> RelayClock for Arc<T> {
    fn now_us(&self) -> i64 {
        (**self).now_us()
    }
}

/// The default clock: microseconds since this process/stopwatch started.
pub struct MonotonicClock {
    origin: Instant,
}

impl MonotonicClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    pub fn started_at(origin: Instant) -> Self {
        Self { origin }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl RelayClock for MonotonicClock {
    fn now_us(&self) -> i64 {
        self.origin.elapsed().as_micros().min(i64::MAX as u128) as i64
    }
}

/// A manually advanced clock for deterministic [`RelayWindow`] tests.
#[derive(Debug, Default)]
pub struct ManualClock {
    now_us: AtomicI64,
}

impl ManualClock {
    pub fn new(start_us: i64) -> Self {
        Self {
            now_us: AtomicI64::new(start_us),
        }
    }

    pub fn set_us(&self, us: i64) {
        self.now_us.store(us, Ordering::SeqCst);
    }

    pub fn advance_us(&self, delta: i64) {
        self.now_us.fetch_add(delta, Ordering::SeqCst);
    }

    pub fn advance(&self, delta: Duration) {
        self.advance_us(delta.as_micros().min(i64::MAX as u128) as i64);
    }

    pub fn get_us(&self) -> i64 {
        self.now_us.load(Ordering::SeqCst)
    }
}

impl RelayClock for ManualClock {
    fn now_us(&self) -> i64 {
        self.now_us.load(Ordering::SeqCst)
    }
}

struct WindowState {
    window: i64,
    inflight: i64,
    min_rtt_us: i64,
    sent: i64,
    acked: i64,
    written_off: i64,
    send_times: VecDeque<(i64, i64)>, // (cumulative sent, time us)
    acks: VecDeque<(i64, i64)>,       // (time us, cumulative acked)
    rates: VecDeque<(i64, f64)>,      // (time us, bytes/s)
}

/// The per-connection in-flight budget: 2 x (delivery rate x min RTT),
/// clamped to [`RelayConstants::RELAY_MIN_WINDOW_BYTES`] ..
/// [`RelayConstants::RELAY_MAX_WINDOW_BYTES`]. The rate is the max of the
/// last 2 s of samples, so a pause or a burst of cancels does not collapse
/// it (BBR's bandwidth max-filter); spike results in docs/ARCHITECTURE.md
/// ("Relay").
pub struct RelayWindow {
    inner: ParkingMutex<WindowState>,
    clock: Arc<dyn RelayClock>,
    wake_tx: watch::Sender<u64>,
}

impl RelayWindow {
    pub fn new() -> Self {
        Self::with_clock(MonotonicClock::new())
    }

    /// A window using `clock` (a [`ManualClock`] in tests).
    pub fn with_clock<C: RelayClock + 'static>(clock: C) -> Self {
        let (wake_tx, _wake_rx) = watch::channel(0u64);
        Self {
            inner: ParkingMutex::new(WindowState {
                window: RelayConstants::RELAY_MIN_WINDOW_BYTES as i64,
                inflight: 0,
                min_rtt_us: 1 << 40,
                sent: 0,
                acked: 0,
                written_off: 0,
                send_times: VecDeque::new(),
                acks: VecDeque::new(),
                rates: VecDeque::new(),
            }),
            clock: Arc::new(clock),
            wake_tx,
        }
    }

    /// The current in-flight budget in bytes.
    pub fn window(&self) -> i64 {
        self.inner.lock().window
    }

    /// Bytes sent but neither acked nor written off.
    pub fn inflight(&self) -> i64 {
        self.inner.lock().inflight
    }

    /// The smallest measured round trip, in microseconds (`1 << 40` before
    /// the first byte is acked).
    pub fn min_rtt_us(&self) -> i64 {
        self.inner.lock().min_rtt_us
    }

    /// True when no more bytes may be sent before acks/write-offs make room.
    pub fn full(&self) -> bool {
        let state = self.inner.lock();
        state.inflight >= state.window
    }

    fn wake(&self) {
        self.wake_tx
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// Records `n` bytes sent.
    pub fn sent(&self, n: i64) {
        let now = self.clock.now_us();
        let mut state = self.inner.lock();
        state.sent += n;
        state.inflight += n;
        let sent = state.sent;
        state.send_times.push_back((sent, now));
    }

    /// Records `n` bytes acked; updates RTT, the rate max-filter and the
    /// window.
    pub fn acked(&self, n: i64) {
        let now = self.clock.now_us();
        let mut state = self.inner.lock();
        state.inflight -= n;
        state.acked += n;
        let ack_limit = state.acked + state.written_off;
        loop {
            let Some((cumulative, sent_at)) = state.send_times.front().copied() else {
                break;
            };
            if cumulative > ack_limit {
                break;
            }
            state.send_times.pop_front();
            let rtt = now - sent_at;
            if rtt < state.min_rtt_us {
                state.min_rtt_us = rtt;
            }
        }
        let acked = state.acked;
        state.acks.push_back((now, acked));
        let ack_keep = (2 * state.min_rtt_us).max(200_000);
        while state.acks.len() > 2 {
            let first = state.acks.front().expect("non-empty").0;
            if now - first > ack_keep {
                state.acks.pop_front();
            } else {
                break;
            }
        }
        if state.acks.len() >= 2 && state.min_rtt_us < (1 << 40) {
            let (first_time, first_acked) = *state.acks.front().expect("non-empty");
            let dt = (now - first_time) as f64 / 1e6;
            if dt > 0.02 {
                let rate = (state.acked - first_acked) as f64 / dt;
                // A newer equal or higher rate outlives every lower
                // sample it replaces. Keep the rolling maximum at front.
                while state.rates.back().is_some_and(|&(_, r)| r <= rate) {
                    state.rates.pop_back();
                }
                state.rates.push_back((now, rate));
                while state
                    .rates
                    .front()
                    .is_some_and(|&(t, _)| now - t > 2_000_000)
                {
                    state.rates.pop_front();
                }
                let max_rate = state.rates[0].1;
                let min_window = RelayConstants::RELAY_MIN_WINDOW_BYTES as i64 as f64;
                let max_window = RelayConstants::RELAY_MAX_WINDOW_BYTES as i64 as f64;
                let target =
                    (2.0 * max_rate * state.min_rtt_us as f64 / 1e6).clamp(min_window, max_window);
                state.window = target as i64;
            }
        }
        drop(state);
        self.wake();
    }

    /// Bytes of a cancelled pull that will never be acked.
    pub fn write_off(&self, n: i64) {
        {
            let mut state = self.inner.lock();
            state.inflight -= n;
            state.written_off += n;
        }
        self.wake();
    }

    /// Waits until the window has room (`inflight < window`).
    pub async fn room(&self) {
        let mut rx = self.wake_tx.subscribe();
        loop {
            if !self.full() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Default for RelayWindow {
    fn default() -> Self {
        Self::new()
    }
}

// --------------------------------------------------------------- relay media

/// Where a source reads a pieces track from (see [`crate::relay_pieces`]).
#[async_trait]
pub trait RelayPieces: Send + Sync {
    /// The track's shape; a playlist is fetched on the first call. Throws
    /// `RelayPiecesException` when it cannot be relayed (DRM, live).
    async fn list(&self) -> Result<RelayPieceList, RelayError>;

    /// Piece `index`, whole, in order. Dropping the stream stops reading.
    fn read(&self, index: u64) -> RelayByteStream;

    async fn close(&self) -> Result<(), RelayError>;
}

#[async_trait]
impl<T: RelayPieces + ?Sized> RelayPieces for Arc<T> {
    async fn list(&self) -> Result<RelayPieceList, RelayError> {
        (**self).list().await
    }

    fn read(&self, index: u64) -> RelayByteStream {
        (**self).read(index)
    }

    async fn close(&self) -> Result<(), RelayError> {
        (**self).close().await
    }
}

/// One track of a relayed media: `kind` is `video` or `audio` when a
/// media has several (or is pieces), empty for a single file. Read as
/// `bytes` (a Range-readable stream) or as `pieces`.
#[derive(Clone)]
pub struct RelayTrack {
    /// `video`, `audio`, or empty for a single file.
    pub kind: String,
    /// The byte stream; `Some` unless this is a pieces track.
    pub bytes: Option<Arc<dyn RelayBytes>>,
    /// The segmented stream; `Some` only for a pieces track.
    pub pieces: Option<Arc<dyn RelayPieces>>,
}

impl fmt::Debug for RelayTrack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayTrack")
            .field("kind", &self.kind)
            .field("bytes", &self.bytes.is_some())
            .field("pieces", &self.pieces.is_some())
            .finish()
    }
}

impl RelayTrack {
    /// A byte-range track (`RelayTrack(kind, bytes)` in Dart).
    pub fn new<B: RelayBytes + 'static>(kind: impl Into<String>, bytes: B) -> Self {
        Self {
            kind: kind.into(),
            bytes: Some(Arc::new(bytes)),
            pieces: None,
        }
    }

    /// A byte-range track: alias for [`RelayTrack::new`], matching
    /// `RelayTrack::bytes(kind, bytes)` used by `link_probe.rs`.
    pub fn bytes<B: RelayBytes + 'static>(kind: impl Into<String>, bytes: B) -> Self {
        Self::new(kind, bytes)
    }

    /// Alias for [`RelayTrack::new`].
    pub fn from_bytes<B: RelayBytes + 'static>(kind: impl Into<String>, bytes: B) -> Self {
        Self::new(kind, bytes)
    }

    /// A pieces track (`RelayTrack.pieces(kind, pieces)` in Dart).
    pub fn pieces<P: RelayPieces + 'static>(kind: impl Into<String>, pieces: P) -> Self {
        Self {
            kind: kind.into(),
            bytes: None,
            pieces: Some(Arc::new(pieces)),
        }
    }

    /// Alias for [`RelayTrack::pieces`].
    pub fn from_pieces<P: RelayPieces + 'static>(kind: impl Into<String>, pieces: P) -> Self {
        Self::pieces(kind, pieces)
    }

    /// The wire track entry: `kind` normalized to `video` when empty, and
    /// `pieces` when segmented.
    pub fn spec(&self) -> RelayTrackSpec {
        RelayTrackSpec {
            kind: if self.kind.is_empty() {
                "video".to_string()
            } else {
                self.kind.clone()
            },
            pieces: self.pieces.is_some(),
        }
    }

    pub fn is_pieces(&self) -> bool {
        self.pieces.is_some()
    }
}

/// The wire's `relay.tracks` for `tracks`: empty for one file.
pub fn relay_track_specs(tracks: &[RelayTrack]) -> Vec<RelayTrackSpec> {
    if tracks.len() == 1 && tracks[0].pieces.is_none() {
        return Vec::new();
    }
    tracks.iter().map(RelayTrack::spec).collect()
}

/// A track's `info` entry: its kind and size, or its pieces.
pub async fn relay_track_info(track: &RelayTrack) -> Result<Value, RelayError> {
    if let Some(pieces) = track.pieces.as_ref() {
        let list = pieces.list().await?;
        let spec = track.spec();
        let mut map = Map::new();
        map.insert("kind".to_string(), Value::String(spec.kind));
        if spec.pieces {
            map.insert("as".to_string(), Value::String("pieces".to_string()));
        }
        let pieces_json = list.to_json();
        match pieces_json {
            Value::Object(extra) => {
                for (k, v) in extra {
                    map.insert(k, v);
                }
            }
            other => {
                return Err(msg_error(format!(
                    "relay pieces list is not a JSON object: {other}"
                )));
            }
        }
        return Ok(Value::Object(map));
    }
    let bytes = track
        .bytes
        .as_ref()
        .ok_or_else(|| msg_error("relay track has neither bytes nor pieces"))?;
    let mut map = Map::new();
    map.insert("kind".to_string(), Value::String(track.kind.clone()));
    map.insert("size".to_string(), Value::from(bytes.size().await?));
    Ok(Value::Object(map))
}

/// What a relay serves: one track, or several played together (a page's
/// separate video and audio).
#[async_trait]
pub trait RelayMedia: Send + Sync {
    /// The tracks, in order; a link is resolved on the first call. Throws
    /// with the reason when it cannot be relayed.
    async fn open(&self) -> Result<Vec<RelayTrack>, RelayError>;

    async fn close(&self) -> Result<(), RelayError>;
}

#[async_trait]
impl<T: RelayMedia + ?Sized> RelayMedia for Arc<T> {
    async fn open(&self) -> Result<Vec<RelayTrack>, RelayError> {
        (**self).open().await
    }

    async fn close(&self) -> Result<(), RelayError> {
        (**self).close().await
    }
}

/// One file (`RelayMedia.single(bytes)` in Dart).
pub struct SingleRelayMedia {
    bytes: Arc<dyn RelayBytes>,
}

impl SingleRelayMedia {
    pub fn new<B: RelayBytes + 'static>(bytes: B) -> Self {
        Self {
            bytes: Arc::new(bytes),
        }
    }
}

#[async_trait]
impl RelayMedia for SingleRelayMedia {
    async fn open(&self) -> Result<Vec<RelayTrack>, RelayError> {
        Ok(vec![RelayTrack {
            kind: String::new(),
            bytes: Some(Arc::clone(&self.bytes)),
            pieces: None,
        }])
    }

    async fn close(&self) -> Result<(), RelayError> {
        self.bytes.close().await
    }
}

/// `RelayMedia.single(bytes)`: a media of one file.
pub fn single_relay_media<B: RelayBytes + 'static>(bytes: B) -> SingleRelayMedia {
    SingleRelayMedia::new(bytes)
}

// ----------------------------------------------------------- inbound parsing

/// A validated `pull` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelayPullRequest {
    /// Bytes `start..=end` of byte track `track`.
    Range { track: usize, start: u64, end: u64 },
    /// Piece `piece` of pieces track `track`, whole.
    Piece { track: usize, piece: u64 },
}

fn parse_relay_id(obj: &Map<String, Value>) -> Option<u32> {
    let id = obj.get("id")?.as_i64()?;
    u32::try_from(id).ok()
}

/// Parses and validates a server `pull` frame against `tracks`: the pull id
/// and what to read. `None` when the frame is malformed, names an unknown
/// track, or asks a byte track for a piece (or a pieces track for a range),
/// mirroring `RelaySource._onText`.
pub fn parse_pull_request(value: &Value, tracks: &[RelayTrack]) -> Option<(u32, RelayPullRequest)> {
    let obj = value.as_object()?;
    if obj.get("t").and_then(Value::as_str) != Some("pull") {
        return None;
    }
    let id = parse_relay_id(obj)?;
    let track_i = match obj.get("track") {
        None | Some(Value::Null) => 0i64,
        Some(v) => v.as_i64()?,
    };
    if track_i < 0 {
        return None;
    }
    let track_idx = usize::try_from(track_i).ok()?;
    let track = tracks.get(track_idx)?;
    // Dart: `piece is int` picks the pieces branch; anything else (a float,
    // string, bool, null) falls through to the range branch.
    if let Some(piece_val) = obj.get("piece") {
        if let Some(piece_i) = piece_val.as_i64() {
            if track.pieces.is_none() || piece_i < 0 {
                return None;
            }
            let piece = u64::try_from(piece_i).ok()?;
            return Some((
                id,
                RelayPullRequest::Piece {
                    track: track_idx,
                    piece,
                },
            ));
        }
    }
    let start_i = obj.get("start")?.as_i64()?;
    let end_i = obj.get("end")?.as_i64()?;
    if start_i < 0 || end_i < start_i || track.bytes.is_none() {
        return None;
    }
    Some((
        id,
        RelayPullRequest::Range {
            track: track_idx,
            start: start_i as u64,
            end: end_i as u64,
        },
    ))
}

/// Parses a server `ack` frame: `(id, n)`. `None` when malformed.
pub fn parse_ack_message(value: &Value) -> Option<(u32, i64)> {
    let obj = value.as_object()?;
    if obj.get("t").and_then(Value::as_str) != Some("ack") {
        return None;
    }
    let id = parse_relay_id(obj)?;
    let n = obj.get("n")?.as_i64()?;
    Some((id, n))
}

/// Parses a server `cancel` frame: the pull id. `None` when malformed.
pub fn parse_cancel_message(value: &Value) -> Option<u32> {
    let obj = value.as_object()?;
    if obj.get("t").and_then(Value::as_str) != Some("cancel") {
        return None;
    }
    parse_relay_id(obj)
}

// ---------------------------------------------------------------- RelaySource

struct PullEntry {
    sent: i64,
    acked: i64,
    cancelled: bool,
    finished: bool,
    cancel_tx: watch::Sender<bool>,
}

impl PullEntry {
    fn settled(&self) -> bool {
        self.cancelled || (self.finished && self.acked >= self.sent)
    }
}

#[derive(Default)]
struct SourceState {
    pulls: HashMap<u32, PullEntry>,
    bytes_sent: u64,
}

type RelayWs = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Default)]
struct ConnectionEnd {
    close_code: Option<u16>,
    close_reason: String,
    transport_err: Option<RelayError>,
}

enum ConnEvent {
    ClosedChanged(bool),
    Outbound(Option<Message>),
    Incoming(Option<Result<Message, WsError>>),
    Ping,
}

struct SourceInner {
    url: Url,
    media: Arc<dyn RelayMedia>,
    name: String,
    duration: f64,
    backoff: Arc<dyn Fn(u32) -> Duration + Send + Sync>,
    window: Arc<RelayWindow>,
    tracks: RwLock<Vec<RelayTrack>>,
    state: ParkingMutex<SourceState>,
    closed_tx: watch::Sender<bool>,
    closed_rx: watch::Receiver<bool>,
    done_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
}

/// Serves `media` on the relay channel at `url`
/// (`ws://host/r/<sid>/<token>/source`) until closed. Reconnects with
/// backoff when the channel drops (the server keeps the relay through the
/// source's grace and pulls what it still lacks); stops for good on
/// [`RELAY_STOP_CODES`]. `name` and `duration` (seconds, 0 unknown) go in
/// its `info`, so a re-dial is recognised as the same media.
pub struct RelaySource {
    inner: Arc<SourceInner>,
}

impl Clone for RelaySource {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl RelaySource {
    pub fn new<M: RelayMedia + 'static>(url: Url, media: M) -> Self {
        let (closed_tx, closed_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        Self {
            inner: Arc::new(SourceInner {
                url,
                media: Arc::new(media),
                name: String::new(),
                duration: 0.0,
                backoff: Arc::new(default_relay_backoff),
                window: Arc::new(RelayWindow::new()),
                tracks: RwLock::new(Vec::new()),
                state: ParkingMutex::new(SourceState::default()),
                closed_tx,
                closed_rx,
                done_tx,
                done_rx,
            }),
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("RelaySource not shared yet")
            .name = name.into();
        self
    }

    /// `duration` in seconds; 0 means unknown and is omitted from `info`.
    pub fn with_duration(mut self, duration: f64) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("RelaySource not shared yet")
            .duration = duration;
        self
    }

    /// The reconnect delay after `attempt` failed dials (0-based).
    pub fn with_backoff<F>(mut self, backoff: F) -> Self
    where
        F: Fn(u32) -> Duration + Send + Sync + 'static,
    {
        Arc::get_mut(&mut self.inner)
            .expect("RelaySource not shared yet")
            .backoff = Arc::new(backoff);
        self
    }

    /// A custom flow-control window (a [`ManualClock`] one in tests).
    pub fn with_window(mut self, window: RelayWindow) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("RelaySource not shared yet")
            .window = Arc::new(window);
        self
    }

    pub fn url(&self) -> &Url {
        &self.inner.url
    }

    pub fn name(&self) -> &str {
        &self.inner.name
    }

    pub fn duration(&self) -> f64 {
        self.inner.duration
    }

    /// The connection's flow-control window.
    pub fn window(&self) -> Arc<RelayWindow> {
        Arc::clone(&self.inner.window)
    }

    /// The media's tracks once [`RelaySource::start`] has opened it (empty
    /// before).
    pub fn tracks(&self) -> Vec<RelayTrack> {
        self.inner.tracks.read().clone()
    }

    /// Bytes sent to the server, for stats.
    pub fn bytes_sent(&self) -> u64 {
        self.inner.state.lock().bytes_sent
    }

    /// True once stopped for good (closed locally or refused by the server).
    pub fn is_closed(&self) -> bool {
        *self.inner.closed_rx.borrow()
    }

    /// Opens the media (a page is resolved) and starts serving; returns an
    /// error when it cannot be read. The channel loop runs in a background
    /// task (requires a Tokio runtime).
    pub async fn start(&self) -> Result<(), RelayError> {
        let inner = Arc::clone(&self.inner);
        let sw = Instant::now();
        let opened: Result<(Vec<RelayTrack>, Vec<Value>), RelayError> = async {
            let tracks = inner.media.open().await?;
            // The tracks' first upstream reads at once: viewers wait on them.
            let infos = try_join_all(tracks.iter().map(relay_track_info)).await?;
            Ok((tracks, infos))
        }
        .await;
        let (tracks, infos) = match opened {
            Ok(v) => v,
            Err(e) => {
                log_warning(&format!(
                    "relay source {}: cannot open the media after {} ms: {e}",
                    log_url(inner.url.as_str()),
                    sw.elapsed().as_millis()
                ));
                return Err(e);
            }
        };
        if tracks.is_empty() || infos.len() != tracks.len() {
            return Err(msg_error("relay media has no tracks"));
        }
        let specs = relay_track_specs(&tracks);
        let description = describe_infos(&infos);
        log_info(&format!(
            "relay source {}: media opened in {} ms ({description})",
            log_url(inner.url.as_str()),
            sw.elapsed().as_millis()
        ));
        *inner.tracks.write() = tracks;

        let mut info = String::from("{\"t\":\"info\"");
        if specs.is_empty() {
            let size = infos
                .first()
                .and_then(|i| i.get("size"))
                .cloned()
                .ok_or_else(|| msg_error("relay media size unknown"))?;
            info.push_str(&format!(",\"size\":{size}"));
        } else {
            info.push_str(",\"tracks\":");
            info.push_str(&Value::Array(infos).to_string());
        }
        if !inner.name.is_empty() {
            info.push_str(",\"name\":");
            info.push_str(&Value::String(inner.name.clone()).to_string());
        }
        if inner.duration > 0.0 && inner.duration.is_finite() {
            info.push_str(",\"duration\":");
            info.push_str(&Value::from(inner.duration).to_string());
        }
        info.push('}');

        tokio::spawn(SourceInner::run_loop(inner, info));
        Ok(())
    }

    /// Completes when the source stopped for good (closed or refused).
    pub async fn done(&self) {
        let mut rx = self.inner.done_rx.clone();
        loop {
            if *rx.borrow() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// Alias for [`RelaySource::done`].
    pub async fn wait_done(&self) {
        self.done().await;
    }

    /// Stops serving; [`RelaySource::done`] completes once the loop has
    /// wound down (a pending reconnect delay runs out first).
    pub async fn close(&self) {
        let _ = self.inner.closed_tx.send(true);
    }
}

fn describe_infos(infos: &[Value]) -> String {
    infos
        .iter()
        .map(|i| {
            let kind = i.get("kind").and_then(Value::as_str).unwrap_or("");
            if let Some(size) = i.get("size").filter(|v| !v.is_null()) {
                let label = if kind.is_empty() { "file" } else { kind };
                format!("{label} {size} bytes")
            } else {
                let count = i
                    .get("pieces")
                    .and_then(Value::as_array)
                    .map(|a| a.len().to_string())
                    .unwrap_or_else(|| "null".to_string());
                format!("{kind} {count} pieces")
            }
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

impl SourceInner {
    fn bytes_sent(&self) -> u64 {
        self.state.lock().bytes_sent
    }

    fn abandon_all(&self) {
        let entries: Vec<PullEntry> = {
            let mut state = self.state.lock();
            state.pulls.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            self.window.write_off(entry.sent - entry.acked);
            let _ = entry.cancel_tx.send(true);
        }
    }

    fn cancel_pull(&self, id: u32) {
        let entry = self.state.lock().pulls.remove(&id);
        if let Some(entry) = entry {
            if entry.cancelled {
                return;
            }
            self.window.write_off(entry.sent - entry.acked);
            let _ = entry.cancel_tx.send(true);
        }
    }

    fn ack(&self, id: u32, n: i64) {
        let mut state = self.state.lock();
        let settled = {
            let Some(entry) = state.pulls.get_mut(&id) else {
                return;
            };
            if entry.cancelled {
                return;
            }
            entry.acked += n;
            self.window.acked(n);
            entry.settled()
        };
        if settled {
            state.pulls.remove(&id);
        }
    }

    fn handle_text(inner: &Arc<Self>, text: &str, out_tx: &mpsc::UnboundedSender<Message>) {
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let Some(obj) = value.as_object() else {
            return;
        };
        match obj.get("t").and_then(Value::as_str) {
            Some("pull") => {
                let tracks = inner.tracks.read().clone();
                let Some((id, request)) = parse_pull_request(&value, &tracks) else {
                    return;
                };
                let stream = match request {
                    RelayPullRequest::Range { track, start, end } => {
                        let Some(track) = tracks.get(track) else {
                            return;
                        };
                        let Some(bytes) = track.bytes.clone() else {
                            return;
                        };
                        bytes.read(start, end)
                    }
                    RelayPullRequest::Piece { track, piece } => {
                        let Some(track) = tracks.get(track) else {
                            return;
                        };
                        let Some(pieces) = track.pieces.clone() else {
                            return;
                        };
                        pieces.read(piece)
                    }
                };
                let (cancel_tx, cancel_rx) = watch::channel(false);
                {
                    let mut state = inner.state.lock();
                    if let Some(old) = state.pulls.remove(&id) {
                        inner.window.write_off(old.sent - old.acked);
                        let _ = old.cancel_tx.send(true);
                    }
                    state.pulls.insert(
                        id,
                        PullEntry {
                            sent: 0,
                            acked: 0,
                            cancelled: false,
                            finished: false,
                            cancel_tx,
                        },
                    );
                }
                let inner_clone = Arc::clone(inner);
                let tx = out_tx.clone();
                let frame_bytes = RelayConstants::RELAY_FRAME_BYTES;
                tokio::spawn(async move {
                    SourceInner::serve(inner_clone, id, tx, cancel_rx, stream, frame_bytes).await;
                });
            }
            Some("ack") => {
                if let Some((id, n)) = parse_ack_message(&value) {
                    inner.ack(id, n);
                }
            }
            Some("cancel") => {
                if let Some(id) = parse_cancel_message(&value) {
                    inner.cancel_pull(id);
                }
            }
            _ => {}
        }
    }

    async fn run_loop(inner: Arc<Self>, info: String) {
        let where_ = log_url(inner.url.as_str());
        let mut attempt: u32 = 0;
        let mut closed_rx = inner.closed_rx.clone();
        while !*closed_rx.borrow() {
            let end: ConnectionEnd;
            let mut connected = false;
            let connect =
                tokio::time::timeout(CONNECT_TIMEOUT, connect_async(inner.url.as_str())).await;
            match connect {
                Err(_) => {
                    end = ConnectionEnd {
                        transport_err: Some(box_err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!(
                                "relay connect timed out after {} s",
                                CONNECT_TIMEOUT.as_secs()
                            ),
                        ))),
                        ..ConnectionEnd::default()
                    };
                }
                Ok(Err(e)) => {
                    end = ConnectionEnd {
                        transport_err: Some(box_err(e)),
                        ..ConnectionEnd::default()
                    };
                }
                Ok(Ok((mut ws, _response))) => {
                    if *closed_rx.borrow() {
                        let _ = ws.close(None).await;
                        break;
                    }
                    let retry_note = if attempt > 0 {
                        format!(" (after {attempt} retries)")
                    } else {
                        String::new()
                    };
                    log_info(&format!("relay channel up: {where_}{retry_note}"));
                    attempt = 0;
                    connected = true;
                    end = SourceInner::run_connection(&inner, ws, &info, &mut closed_rx).await;
                }
            }
            inner.abandon_all();
            if *closed_rx.borrow() {
                break;
            }
            if let Some(code) = end.close_code {
                if RELAY_STOP_CODES.contains(&code) {
                    let phrase = match code {
                        RELAY_CLOSE_NOT_SOURCE => "not the source any more",
                        RELAY_CLOSE_OTHER_MEDIA => "another media than the relay's",
                        _ => "replaced by a newer channel",
                    };
                    log_info(&format!(
                        "relay channel: {phrase}, stopping ({where_}, sent {} bytes)",
                        inner.bytes_sent()
                    ));
                    let _ = inner.closed_tx.send(true);
                    break;
                }
                log_warning(&format!(
                    "relay channel down: {where_}, code {code} {}; reconnecting",
                    end.close_reason
                ));
            } else if let Some(err) = end.transport_err {
                if attempt < 3 || attempt % 10 == 0 {
                    log_warning(&format!(
                        "relay channel: cannot reach {where_} (attempt {}): {err}",
                        attempt + 1
                    ));
                }
            } else if connected {
                log_warning(&format!(
                    "relay channel down: {where_}, code null ; reconnecting"
                ));
            }
            if *closed_rx.borrow() {
                break;
            }
            let delay = (inner.backoff.as_ref())(attempt);
            attempt = attempt.saturating_add(1);
            tokio::time::sleep(delay).await;
        }
        inner.abandon_all();
        let _ = inner.media.close().await;
        let _ = inner.done_tx.send(true);
    }

    async fn run_connection(
        inner: &Arc<SourceInner>,
        mut ws: RelayWs,
        info: &str,
        closed_rx: &mut watch::Receiver<bool>,
    ) -> ConnectionEnd {
        let mut end = ConnectionEnd::default();
        if let Err(e) = ws.send(Message::text(info.to_string())).await {
            end.transport_err = Some(box_err(e));
            return end;
        }
        let (mut sink, mut stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
        let _keep_tx = out_tx.clone();
        let ping_interval = Duration::from_secs(RelayConstants::PING_INTERVAL_SECS);
        let ping_sleep = tokio::time::sleep(ping_interval);
        tokio::pin!(ping_sleep);
        let mut awaiting_pong = false;

        loop {
            if *closed_rx.borrow() {
                let _ = sink.close().await;
                break;
            }
            // Do not prioritize a continuously ready outbound queue over
            // inbound credit, cancellation or keepalive processing.
            let event = tokio::select! {
                res = closed_rx.changed() => ConnEvent::ClosedChanged(res.is_ok()),
                outbound = out_rx.recv() => ConnEvent::Outbound(outbound),
                incoming = stream.next() => ConnEvent::Incoming(incoming),
                _ = &mut ping_sleep => ConnEvent::Ping,
            };
            match event {
                ConnEvent::ClosedChanged(ok) => {
                    if !ok || *closed_rx.borrow() {
                        let _ = sink.close().await;
                        break;
                    }
                }
                ConnEvent::Outbound(msg) => match msg {
                    Some(msg) => {
                        let sent = async {
                            sink.feed(msg).await?;
                            for _ in 1..4 {
                                let Ok(next) = out_rx.try_recv() else { break };
                                sink.feed(next).await?;
                            }
                            sink.flush().await
                        }.await;
                        if let Err(e) = sent {
                            end.transport_err = Some(box_err(e));
                            break;
                        }
                    }
                    None => break,
                },
                ConnEvent::Incoming(incoming) => match incoming {
                    Some(Ok(Message::Text(text))) => {
                        SourceInner::handle_text(inner, text.as_str(), &out_tx);
                    }
                    Some(Ok(Message::Binary(_))) => {}
                    // Tungstenite queues the Pong reply automatically on the
                    // next read; it MUST NOT be sent manually.
                    Some(Ok(Message::Ping(_))) => {}
                    Some(Ok(Message::Pong(_))) => {
                        awaiting_pong = false;
                    }
                    Some(Ok(Message::Close(frame))) => {
                        if let Some(frame) = frame {
                            end.close_code = Some(u16::from(frame.code));
                            end.close_reason = frame.reason.as_str().to_string();
                        }
                        let _ = sink.flush().await;
                        break;
                    }
                    Some(Ok(Message::Frame(_))) => {}
                    Some(Err(e)) => {
                        end.transport_err = Some(box_err(e));
                        break;
                    }
                    None => break,
                },
                ConnEvent::Ping => {
                    if awaiting_pong {
                        // A half-open channel (a dead link without a FIN) is
                        // noticed by its missing pong and dialled again.
                        let close = Message::Close(Some(CloseFrame {
                            code: CloseCode::Away,
                            reason: Utf8Bytes::from_static("ping timeout"),
                        }));
                        let _ = sink.send(close).await;
                        end.close_code = Some(1001);
                        end.close_reason = "ping timeout".to_string();
                        break;
                    }
                    if let Err(e) = sink.send(Message::Ping(Bytes::new())).await {
                        end.transport_err = Some(box_err(e));
                        break;
                    }
                    awaiting_pong = true;
                    ping_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + ping_interval);
                }
            }
        }
        end
    }

    async fn serve(
        inner: Arc<Self>,
        id: u32,
        tx: mpsc::UnboundedSender<Message>,
        mut cancel_rx: watch::Receiver<bool>,
        mut stream: RelayByteStream,
        frame_bytes: usize,
    ) {
        let window = Arc::clone(&inner.window);
        let mut pending = BytesMut::new();
        let mut more = true;
        let mut error: Option<RelayError> = None;
        let mut cancelled = false;

        'serve: loop {
            while more && pending.len() < frame_bytes {
                if *cancel_rx.borrow() {
                    cancelled = true;
                    break 'serve;
                }
                enum FillStep {
                    Cancel(bool),
                    Item(Option<Result<Bytes, RelayError>>),
                }
                let step = tokio::select! {
                    biased;
                    res = cancel_rx.changed() => FillStep::Cancel(res.is_ok()),
                    item = stream.next() => FillStep::Item(item),
                };
                match step {
                    FillStep::Cancel(ok) => {
                        if !ok || *cancel_rx.borrow() {
                            cancelled = true;
                            break 'serve;
                        }
                    }
                    FillStep::Item(Some(Ok(chunk))) => {
                        if !chunk.is_empty() {
                            pending.extend_from_slice(&chunk);
                        }
                    }
                    FillStep::Item(Some(Err(e))) => {
                        error = Some(e);
                        break 'serve;
                    }
                    FillStep::Item(None) => {
                        more = false;
                    }
                }
            }
            if pending.is_empty() {
                break 'serve;
            }
            // Wait for room in the shared budget, cancellable.
            loop {
                if *cancel_rx.borrow() {
                    cancelled = true;
                    break 'serve;
                }
                if !window.full() {
                    break;
                }
                enum RoomStep {
                    Cancel(bool),
                    Room,
                }
                let step = tokio::select! {
                    biased;
                    res = cancel_rx.changed() => RoomStep::Cancel(res.is_ok()),
                    _ = window.room() => RoomStep::Room,
                };
                match step {
                    RoomStep::Cancel(ok) => {
                        if !ok || *cancel_rx.borrow() {
                            cancelled = true;
                            break 'serve;
                        }
                    }
                    RoomStep::Room => break,
                }
            }
            if cancelled || *cancel_rx.borrow() {
                cancelled = true;
                break 'serve;
            }
            let n = frame_bytes.min(pending.len());
            let frame = encode_relay_frame(id, &pending[..n]);
            // Check and enqueue in one synchronous step under the pull lock:
            // a cancel that lands while we awaited room must not be followed
            // by a sent frame.
            {
                let mut state = inner.state.lock();
                let Some(entry) = state.pulls.get_mut(&id) else {
                    drop(state);
                    cancelled = true;
                    break 'serve;
                };
                if entry.cancelled || !entry.cancel_tx.subscribe().same_channel(&cancel_rx) {
                    drop(state);
                    cancelled = true;
                    break 'serve;
                }
                if tx.send(Message::Binary(Bytes::from(frame))).is_err() {
                    error = Some(msg_error("relay channel closed"));
                    drop(state);
                    break 'serve;
                }
                entry.sent += n as i64;
                state.bytes_sent += n as u64;
                window.sent(n as i64);
            }
            let _ = pending.split_to(n);
        }

        if cancelled || *cancel_rx.borrow() {
            return;
        }
        let terminal = if let Some(e) = error {
            let key = e.to_string();
            let pass = read_throttle().lock().allow(&key);
            if let Some(pass) = pass {
                log_warning(&format!("{pass}relay read {id} failed: {e}"));
            }
            format!(
                "{{\"t\":\"fail\",\"id\":{id},\"reason\":{}}}",
                Value::String(key)
            )
        } else {
            format!("{{\"t\":\"end\",\"id\":{id}}}")
        };
        // The id can already belong to a replacement. Validate its
        // cancellation channel and enqueue the terminal frame under the
        // same lock as settlement, just as for binary frames above.
        let mut state = inner.state.lock();
        let Some(entry) = state.pulls.get_mut(&id) else { return };
        if !entry.cancel_tx.subscribe().same_channel(&cancel_rx) {
            return;
        }
        let sent = tx.send(Message::text(terminal));
        entry.finished = true;
        if entry.settled() {
            state.pulls.remove(&id);
        }
        drop(state);
        if sent.is_err() {
            log_warning(&format!("relay read {id} failed: relay channel closed"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::TryStreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn track_spec(kind: &str, pieces: bool) -> RelayTrackSpec {
        RelayTrackSpec {
            kind: kind.to_string(),
            pieces,
        }
    }

    // ---------------------------------------------------------- EDL / URL

    #[test]
    fn relay_url_name_matches_dart_uri_encode_component() {
        assert_eq!(
            relay_url_name("a girl. - https://t.co/x"),
            "a%20girl.%20-%20https%3A__t.co_x"
        );
        assert_eq!(relay_url_name("a\\b/c"), "a_b_c");
        assert_eq!(relay_url_name("é/π"), "%C3%A9_%CF%80");
        // Dart's encodeComponent leaves -_.!~*'() unescaped.
        assert_eq!(relay_url_name("-_.!~*'()"), "-_.!~*'()");
        assert_eq!(relay_url_name("a+b%c=&"), "a%2Bb%25c%3D%26");
    }

    #[test]
    fn viewer_url_and_mpv_edl_follow_dart() {
        assert_eq!(
            relay_viewer_url("http://h:1/r/default/t/3", "a/b c", &[]),
            "http://h:1/r/default/t/3/a_b%20c"
        );
        let v = "http://h:1/r/default/t/3/0/x";
        let a = "http://h:1/r/default/t/3/1/x";
        assert_eq!(
            relay_viewer_url(
                "http://h:1/r/default/t/3",
                "x",
                &[track_spec("video", false), track_spec("audio", false)]
            ),
            format!(
                "edl://!no_clip;%{}%{v};!new_stream;!no_clip;%{}%{a}",
                v.len(),
                a.len()
            )
        );
        assert_eq!(
            relay_viewer_url(
                "http://h:1/r/default/t/3",
                "x",
                &[track_spec("video", true)]
            ),
            "http://h:1/r/default/t/3/0/x.m3u8"
        );
        assert_eq!(
            relay_viewer_url(
                "http://h:1/r/default/t/3",
                "x",
                &[track_spec("video", false)]
            ),
            "http://h:1/r/default/t/3/0/x"
        );
        assert_eq!(
            mpv_edl(&["http://x/a;b,c"]),
            "edl://!no_clip;%14%http://x/a;b,c"
        );
        assert_eq!(
            mpv_edl(&["http://a/1".to_string(), "http://a/2".to_string()]),
            "edl://!no_clip;%10%http://a/1;!new_stream;!no_clip;%10%http://a/2"
        );
        // The frame length is UTF-8 bytes, not characters.
        assert_eq!(mpv_edl(&["é"]), "edl://!no_clip;%2%é");
        assert_eq!(mpv_edl::<String>(&[]), "edl://");
    }

    #[test]
    fn budgets_split_by_size_with_floor() {
        assert_eq!(relay_budgets(&[]), Vec::<(u64, u64)>::new());
        assert_eq!(relay_budgets(&[42]), vec![(256 << 20, 64 << 20)]);
        // Equal tracks split evenly.
        assert_eq!(
            relay_budgets(&[1000, 1000]),
            vec![(128 << 20, 32 << 20), (128 << 20, 32 << 20)]
        );
        // A tiny track never goes under the 8 MiB floor.
        let floor = 8u64 << 20;
        let b = relay_budgets(&[1000, 1]);
        let ahead = RelayConstants::RELAY_AHEAD_BYTES as f64;
        let back = RelayConstants::RELAY_BACK_BYTES as f64;
        assert_eq!(
            b[0],
            (
                (ahead * 1000.0 / 1001.0).round() as u64,
                (back * 1000.0 / 1001.0).round() as u64
            )
        );
        assert_eq!(b[1], (floor, floor));

        // Explicit budgets and rounding.
        let sizes = [300u64, 100];
        let b = relay_budgets_with(&sizes, 40 << 20, 20 << 20);
        assert_eq!(b, vec![(30 << 20, 15 << 20), (10 << 20, floor)]);
        let thirds = relay_budgets_with(&[1, 1, 1], 25_165_824, 12_582_912);
        assert_eq!(
            thirds[0],
            (
                8_388_608.max((25_165_824.0_f64 / 3.0).round() as u64),
                8_388_608
            )
        );
        assert_eq!(thirds[0].0, 8_388_608);
        assert_eq!(thirds[1].0, 8_388_608);
        // Rounding above the floor: 25_200_000 / 3 = 8_400_000.
        let split = relay_budgets_with(&[1, 1, 1], 25_200_000, 0);
        assert_eq!(split[0].0, 8_400_000);
        // Zero sizes do not produce NaN.
        assert_eq!(
            relay_budgets_with(&[0, 0], 1 << 20, 1 << 20),
            vec![(floor, floor), (floor, floor)]
        );
    }

    // -------------------------------------------------------- frame format

    #[test]
    fn relay_frames_are_u32_be_id_then_payload() {
        let frame = encode_relay_frame(1, b"hello");
        assert_eq!(frame, vec![0, 0, 0, 1, b'h', b'e', b'l', b'l', b'o']);
        let (id, payload) = decode_relay_frame(&frame).unwrap();
        assert_eq!(id, 1);
        assert_eq!(payload, b"hello");

        let max = encode_relay_frame(u32::MAX, &[]);
        assert_eq!(max, vec![0xff, 0xff, 0xff, 0xff]);
        let (id, payload) = decode_relay_frame(&max).unwrap();
        assert_eq!(id, u32::MAX);
        assert!(payload.is_empty());

        let frame = encode_relay_frame(0x0102_0304, b"x");
        assert_eq!(&frame[..4], &[1, 2, 3, 4]);
        let (id, payload) = decode_relay_frame(&frame).unwrap();
        assert_eq!((id, payload), (0x0102_0304, &b"x"[..]));

        for len in 0..4 {
            let err = decode_relay_frame(&vec![0u8; len]).unwrap_err();
            assert_eq!(err.to_string(), "short relay frame");
        }
    }

    // -------------------------------------------------------- RelayWindow

    #[test]
    fn window_starts_at_min_and_adapts_to_rate_and_rtt() {
        let clock = Arc::new(ManualClock::new(0));
        let w = RelayWindow::with_clock(Arc::clone(&clock));
        assert_eq!(w.window(), RelayConstants::RELAY_MIN_WINDOW_BYTES as i64);
        assert_eq!(w.inflight(), 0);
        assert_eq!(w.min_rtt_us(), 1 << 40);
        assert!(!w.full());

        // Send 1 MiB, 100 ms later ack it: one ack is not enough to adapt.
        w.sent(1 << 20);
        assert_eq!(w.inflight(), 1 << 20);
        clock.advance_us(100_000);
        w.acked(1 << 20);
        assert_eq!(w.min_rtt_us(), 100_000);
        assert_eq!(w.window(), RelayConstants::RELAY_MIN_WINDOW_BYTES as i64);

        // Another 1 MiB over 100 ms: rate 10 MiB/s, RTT 100 ms -> 2 MiB.
        clock.set_us(100_000);
        w.sent(1 << 20);
        clock.advance_us(100_000);
        w.acked(1 << 20);
        assert_eq!(w.inflight(), 0);
        assert_eq!(w.window(), 2 << 20);
    }

    #[test]
    fn window_clamps_to_min_and_max() {
        // Tiny transfers: target below the floor -> min.
        let clock = Arc::new(ManualClock::new(0));
        let w = RelayWindow::with_clock(Arc::clone(&clock));
        for _ in 0..3 {
            w.sent(1000);
            clock.advance_us(500_000);
            w.acked(1000);
        }
        assert_eq!(w.window(), RelayConstants::RELAY_MIN_WINDOW_BYTES as i64);

        // Huge rate and RTT -> max.
        let clock = Arc::new(ManualClock::new(0));
        let w = RelayWindow::with_clock(Arc::clone(&clock));
        for _ in 0..2 {
            w.sent(64 << 20);
            clock.advance_us(1_000_000);
            w.acked(64 << 20);
        }
        assert_eq!(w.min_rtt_us(), 1_000_000);
        assert_eq!(w.window(), RelayConstants::RELAY_MAX_WINDOW_BYTES as i64);
    }

    #[test]
    fn window_discards_dominated_samples() {
        let clock = Arc::new(ManualClock::new(0));
        let w = RelayWindow::with_clock(Arc::clone(&clock));
        for _ in 0..10 {
            w.sent(1 << 20);
            clock.advance_us(100_000);
            w.acked(1 << 20);
        }
        assert_eq!(w.window(), 2 << 20);
        assert_eq!(w.inner.lock().rates.len(), 1);
    }

    #[test]
    fn window_rate_is_a_2s_max_filter() {
        let clock = Arc::new(ManualClock::new(0));
        let w = RelayWindow::with_clock(Arc::clone(&clock));
        // Establish 10 MiB/s at 100 ms RTT -> 2 MiB window at t=200 ms.
        for _ in 0..2 {
            w.sent(1 << 20);
            clock.advance_us(100_000);
            w.acked(1 << 20);
        }
        assert_eq!(w.window(), 2 << 20);

        // One slow sample within the 2 s window does not collapse it.
        w.sent(1000);
        clock.advance_us(100_000);
        w.acked(1000);
        assert_eq!(w.window(), 2 << 20);

        // After >2 s the old high-rate sample is filtered out.
        clock.set_us(3_000_000);
        w.sent(1000);
        clock.advance_us(100_000);
        w.acked(1000);
        assert_eq!(w.window(), RelayConstants::RELAY_MIN_WINDOW_BYTES as i64);
    }

    #[test]
    fn window_write_off_and_cancel_accounting() {
        let clock = Arc::new(ManualClock::new(0));
        let w = RelayWindow::with_clock(Arc::clone(&clock));
        w.sent(1000);
        assert_eq!(w.inflight(), 1000);
        w.acked(400);
        assert_eq!(w.inflight(), 600);
        assert_eq!(
            w.min_rtt_us(),
            1 << 40,
            "the ack did not cover the first send"
        );
        // The unacked 600 bytes of a cancelled pull are written off.
        w.write_off(600);
        assert_eq!(w.inflight(), 0);
        assert_eq!(w.window(), RelayConstants::RELAY_MIN_WINDOW_BYTES as i64);
        assert!(!w.full());
    }

    #[test]
    fn window_full_and_room_wakeups() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let clock = Arc::new(ManualClock::new(0));
            let w = Arc::new(RelayWindow::with_clock(Arc::clone(&clock)));
            let min = RelayConstants::RELAY_MIN_WINDOW_BYTES as i64;
            w.sent(min);
            assert!(w.full());
            let waiter = {
                let w = Arc::clone(&w);
                tokio::spawn(async move { w.room().await })
            };
            tokio::task::yield_now().await;
            assert!(!waiter.is_finished(), "full window parks room()");
            w.write_off(1);
            assert!(!w.full());
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .expect("room wakes on write_off")
                .unwrap();

            // Acking also wakes a waiter.
            w.sent(min);
            assert!(w.full());
            let waiter = {
                let w = Arc::clone(&w);
                tokio::spawn(async move { w.room().await })
            };
            tokio::task::yield_now().await;
            assert!(!waiter.is_finished());
            w.acked(min);
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .expect("room wakes on ack")
                .unwrap();
        });
    }

    // ------------------------------------------------------- parsing frames

    struct FakeBytes;
    #[async_trait]
    impl RelayBytes for FakeBytes {
        async fn size(&self) -> Result<u64, RelayError> {
            Ok(10)
        }
        fn read(&self, _start: u64, _end: u64) -> RelayByteStream {
            stream::empty::<Result<Bytes, RelayError>>().boxed()
        }
        async fn close(&self) -> Result<(), RelayError> {
            Ok(())
        }
    }

    struct FakePieces;
    #[async_trait]
    impl RelayPieces for FakePieces {
        async fn list(&self) -> Result<RelayPieceList, RelayError> {
            Ok(RelayPieceList::new(vec![RelayPiece::segment(
                6.0, None, None, None, false,
            )]))
        }
        fn read(&self, _index: u64) -> RelayByteStream {
            stream::empty::<Result<Bytes, RelayError>>().boxed()
        }
        async fn close(&self) -> Result<(), RelayError> {
            Ok(())
        }
    }

    use crate::relay_pieces::RelayPiece;

    fn sample_tracks() -> Vec<RelayTrack> {
        vec![
            RelayTrack::new("video", FakeBytes),
            RelayTrack::pieces("audio", FakePieces),
        ]
    }

    #[test]
    fn parse_pull_accepts_ranges_and_pieces_and_rejects_malformed() {
        let tracks = sample_tracks();
        let v = serde_json::json!({"t": "pull", "id": 7, "start": 10, "end": 109});
        assert_eq!(
            parse_pull_request(&v, &tracks),
            Some((
                7,
                RelayPullRequest::Range {
                    track: 0,
                    start: 10,
                    end: 109
                }
            ))
        );
        // Missing/null track means 0; explicit track 1 picks the pieces track.
        let v = serde_json::json!({"t": "pull", "id": 1, "track": null, "start": 0, "end": 0});
        assert_eq!(
            parse_pull_request(&v, &tracks),
            Some((
                1,
                RelayPullRequest::Range {
                    track: 0,
                    start: 0,
                    end: 0
                }
            ))
        );
        let v = serde_json::json!({"t": "pull", "id": 2, "track": 1, "piece": 17});
        assert_eq!(
            parse_pull_request(&v, &tracks),
            Some((
                2,
                RelayPullRequest::Piece {
                    track: 1,
                    piece: 17
                }
            ))
        );

        for bad in [
            serde_json::json!({"t": "pull", "start": 0, "end": 1}), // no id
            serde_json::json!({"t": "pull", "id": "1", "start": 0, "end": 1}), // string id
            serde_json::json!({"t": "pull", "id": -1, "start": 0, "end": 1}), // negative id
            serde_json::json!({"t": "pull", "id": 1, "track": 2, "start": 0, "end": 1}), // no track
            serde_json::json!({"t": "pull", "id": 1, "track": -1, "start": 0, "end": 1}),
            serde_json::json!({"t": "pull", "id": 1, "track": 1.0, "start": 0, "end": 1}),
            serde_json::json!({"t": "pull", "id": 1, "start": 5, "end": 4}), // reversed
            serde_json::json!({"t": "pull", "id": 1, "start": -1, "end": 4}),
            serde_json::json!({"t": "pull", "id": 1, "end": 4}), // no start
            serde_json::json!({"t": "pull", "id": 1, "start": 0}), // no end
            serde_json::json!({"t": "pull", "id": 1, "track": 1, "start": 0, "end": 4}), // range on pieces
            serde_json::json!({"t": "pull", "id": 1, "track": 0, "piece": 3}), // piece on bytes
            serde_json::json!({"t": "pull", "id": 1, "track": 1, "piece": -1}),
            serde_json::json!({"t": "pull", "id": 1, "track": 1, "piece": 1.5}),
            serde_json::json!({"t": "ack", "id": 1, "n": 1}),
            serde_json::json!([1, 2, 3]),
        ] {
            assert_eq!(parse_pull_request(&bad, &tracks), None, "{bad}");
        }
        // A non-int piece falls through to the range branch (Dart: `piece is
        // int` is false); with start/end present it is a range pull.
        let v = serde_json::json!({"t": "pull", "id": 3, "piece": null, "start": 1, "end": 2});
        assert_eq!(
            parse_pull_request(&v, &tracks),
            Some((
                3,
                RelayPullRequest::Range {
                    track: 0,
                    start: 1,
                    end: 2
                }
            ))
        );
        // No tracks open yet: invalid.
        assert_eq!(
            parse_pull_request(
                &serde_json::json!({"t": "pull", "id": 1, "start": 0, "end": 1}),
                &[]
            ),
            None
        );
    }

    #[test]
    fn parse_ack_and_cancel() {
        assert_eq!(
            parse_ack_message(&serde_json::json!({"t": "ack", "id": 3, "n": 65536})),
            Some((3, 65536))
        );
        assert_eq!(
            parse_ack_message(&serde_json::json!({"t": "ack", "id": 3})),
            None
        );
        assert_eq!(
            parse_ack_message(&serde_json::json!({"t": "ack", "id": 3, "n": "x"})),
            None
        );
        assert_eq!(
            parse_ack_message(&serde_json::json!({"t": "cancel", "id": 3})),
            None
        );
        assert_eq!(
            parse_cancel_message(&serde_json::json!({"t": "cancel", "id": 3})),
            Some(3)
        );
        assert_eq!(
            parse_cancel_message(&serde_json::json!({"t": "cancel"})),
            None
        );
        assert_eq!(
            parse_cancel_message(&serde_json::json!({"t": "ack", "id": 3, "n": 1})),
            None
        );
        assert_eq!(parse_cancel_message(&serde_json::json!("cancel")), None);
    }

    #[test]
    fn track_specs_and_info() {
        let bytes = RelayTrack::new("", FakeBytes);
        assert!(relay_track_specs(std::slice::from_ref(&bytes)).is_empty());
        let info = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(relay_track_info(&bytes))
            .unwrap();
        assert_eq!(info, serde_json::json!({"kind": "", "size": 10}));

        let two = vec![
            RelayTrack::new("video", FakeBytes),
            RelayTrack::new("audio", FakeBytes),
        ];
        assert_eq!(
            relay_track_specs(&two),
            vec![track_spec("video", false), track_spec("audio", false)]
        );

        let pieces = RelayTrack::pieces("", FakePieces);
        assert_eq!(
            relay_track_specs(std::slice::from_ref(&pieces)),
            vec![track_spec("video", true)]
        );
        let info = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(relay_track_info(&pieces))
            .unwrap();
        assert_eq!(info["kind"], "video");
        assert_eq!(info["as"], "pieces");
        assert_eq!(info["pieces"], serde_json::json!([{"d": 6.0}]));
    }

    // --------------------------------------------------- HTTP RelayBytes

    #[derive(Debug, Clone)]
    struct MockRequest {
        path: String,
        headers: Vec<(String, String)>,
    }

    impl MockRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
        fn range(&self) -> Option<(u64, u64)> {
            let v = self.header("range")?;
            let rest = v.strip_prefix("bytes=")?;
            let (a, b) = rest.split_once('-')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        }
    }

    #[derive(Debug, Clone)]
    struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl MockResponse {
        fn new(status: u16, body: Vec<u8>) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body,
            }
        }
        fn header(mut self, name: &str, value: impl Into<String>) -> Self {
            self.headers.push((name.to_string(), value.into()));
            self
        }
    }

    type MockHandler = Arc<dyn Fn(&MockRequest) -> MockResponse + Send + Sync>;

    struct MockHttp {
        addr: std::net::SocketAddr,
        task: tokio::task::JoinHandle<()>,
    }

    impl MockHttp {
        async fn start<F>(handler: F) -> Self
        where
            F: Fn(&MockRequest) -> MockResponse + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handler: MockHandler = Arc::new(handler);
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let handler = Arc::clone(&handler);
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 1024];
                        let head_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                            if buf.len() > 64 * 1024 {
                                break None;
                            }
                            let n = match socket.read(&mut tmp).await {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => n,
                            };
                            buf.extend_from_slice(&tmp[..n]);
                        };
                        let Some(head_end) = head_end else {
                            return;
                        };
                        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                        let mut lines = head.split("\r\n");
                        let request_line = lines.next().unwrap_or("");
                        let path = request_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_string();
                        let mut headers = Vec::new();
                        for line in lines {
                            if line.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                headers.push((k.trim().to_string(), v.trim().to_string()));
                            }
                        }
                        let req = MockRequest { path, headers };
                        let res = handler(&req);
                        let reason = match res.status {
                            200 => "OK",
                            206 => "Partial Content",
                            403 => "Forbidden",
                            412 => "Precondition Failed",
                            500 => "Internal Server Error",
                            _ => "Status",
                        };
                        let mut out = format!("HTTP/1.1 {} {}\r\n", res.status, reason);
                        let mut has_len = false;
                        for (k, v) in &res.headers {
                            if k.eq_ignore_ascii_case("content-length") {
                                has_len = true;
                            }
                            out.push_str(&format!("{k}: {v}\r\n"));
                        }
                        if !has_len {
                            out.push_str(&format!("content-length: {}\r\n", res.body.len()));
                        }
                        out.push_str("connection: close\r\n\r\n");
                        let mut bytes = out.into_bytes();
                        bytes.extend_from_slice(&res.body);
                        let _ = socket.write_all(&bytes).await;
                        let _ = socket.shutdown().await;
                    });
                }
            });
            Self { addr, task }
        }

        fn url(&self, path: &str) -> Url {
            Url::parse(&format!("http://{}{}", self.addr, path)).unwrap()
        }
    }

    impl Drop for MockHttp {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn range_response(data: &[u8], req: &MockRequest, content_type: &str) -> MockResponse {
        let (start, end) = req
            .range()
            .unwrap_or((0, data.len().saturating_sub(1) as u64));
        let start = (start as usize).min(data.len());
        let end = (end as usize).min(data.len().saturating_sub(1));
        let body = if start <= end && start < data.len() {
            data[start..=end].to_vec()
        } else {
            Vec::new()
        };
        MockResponse::new(206, body)
            .header("content-type", content_type)
            .header(
                "content-range",
                format!("bytes {}-{}/{}", start, end, data.len()),
            )
    }

    #[test]
    fn content_range_and_mime_parsing() {
        assert_eq!(parse_content_range_total("bytes 0-0/12345"), Some(12345));
        assert_eq!(parse_content_range_total("bytes 0-0/*"), None);
        assert_eq!(parse_content_range_total("bytes */987"), Some(987));
        assert_eq!(parse_content_range_total("123"), Some(123));
        assert_eq!(parse_content_range_total(""), None);
        assert_eq!(parse_content_range_total("bytes 0-0/-5"), None);

        let mut h = HeaderMap::new();
        assert_eq!(response_mime_type(&h), "");
        h.insert(CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
        assert_eq!(response_mime_type(&h), "video/mp4");
        h.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        assert_eq!(response_mime_type(&h), "text/html");
    }

    #[tokio::test]
    async fn http_size_does_not_wait_for_an_ignored_range_body() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/video", listener.local_addr().unwrap())).unwrap();
        let bytes = HttpRelayBytes::new(url);
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12345\r\n\r\n").await.unwrap();
            socket
        };
        let (result, _held_open) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(bytes.size(), server)
        }).await.unwrap();
        assert_eq!(result.unwrap(), 12345);
    }

    #[tokio::test]
    async fn http_size_caches_and_reads_content_range_or_content_length() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = Arc::clone(&hits);
        let server = MockHttp::start(move |req| {
            hits2.fetch_add(1, AtomicOrdering::SeqCst);
            assert_eq!(req.range(), Some((0, 0)));
            MockResponse::new(206, vec![0u8])
                .header("content-type", "video/mp4")
                .header("content-range", "bytes 0-0/2500")
        })
        .await;
        let bytes = HttpRelayBytes::new(server.url("/f.mp4?sig=abc"));
        assert_eq!(bytes.size().await.unwrap(), 2500);
        assert_eq!(bytes.size().await.unwrap(), 2500);
        assert_eq!(hits.load(AtomicOrdering::SeqCst), 1, "size is cached");
        assert_eq!(bytes.url.query(), Some("sig=abc"));
        bytes.close().await.unwrap();

        // A server ignoring Range answers 200 with Content-Length.
        let server = MockHttp::start(|_| {
            MockResponse::new(200, vec![1, 2, 3, 4])
                .header("content-type", "application/octet-stream")
                .header("content-length", "1234")
        })
        .await;
        let bytes = HttpRelayBytes::new(server.url("/x"));
        assert_eq!(bytes.size().await.unwrap(), 1234);
    }

    #[tokio::test]
    async fn http_size_refusals_and_text_pages() {
        // text/* is a web page, not a video file.
        let server = MockHttp::start(|_| {
            MockResponse::new(206, vec![b'<'])
                .header("content-type", "text/html; charset=utf-8")
                .header("content-range", "bytes 0-0/100")
        })
        .await;
        let err = HttpRelayBytes::new(server.url("/page"))
            .size()
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "not a video file (text/html)");

        // Unknown size (206 without a numeric total).
        let server = MockHttp::start(|_| {
            MockResponse::new(206, vec![0])
                .header("content-type", "video/mp4")
                .header("content-range", "bytes 0-0/*")
        })
        .await;
        let err = HttpRelayBytes::new(server.url("/x"))
            .size()
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "upstream size unknown");

        // A zero-length answer is also unknown.
        let server = MockHttp::start(|_| {
            MockResponse::new(200, Vec::new()).header("content-type", "video/mp4")
        })
        .await;
        let err = HttpRelayBytes::new(server.url("/x"))
            .size()
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "upstream size unknown");

        // Non-2xx: UpstreamHttpException with status and URL.
        let server = MockHttp::start(|req| {
            assert!(req.header("authorization").is_some());
            MockResponse::new(403, b"nope".to_vec())
        })
        .await;
        let url = server.url("/denied.mp4");
        let bytes = HttpRelayBytes::new(url.clone()).header("Authorization", "Bearer secret");
        let err = bytes.size().await.unwrap_err();
        let ex = err
            .downcast_ref::<UpstreamHttpException>()
            .expect("UpstreamHttpException");
        assert_eq!(ex.status, 403);
        assert_eq!(ex.url, url);
        assert_eq!(ex.message(), "upstream HTTP 403");
        assert_eq!(err.to_string(), "upstream HTTP 403");
        assert!(!retryable_upstream(&err));
        assert!(retryable_upstream(&box_err(UpstreamHttpException::new(
            412,
            url.clone()
        ))));
        assert!(retryable_upstream(&box_err(UpstreamHttpException::new(
            429,
            url.clone()
        ))));
        assert!(retryable_upstream(&box_err(UpstreamHttpException::new(
            503,
            url.clone()
        ))));
        assert!(!retryable_upstream(&box_err(UpstreamHttpException::new(
            404, url
        ))));
    }

    #[tokio::test]
    async fn http_read_splits_into_chunks_back_to_back() {
        let data: Vec<u8> = (0..2500).map(|i| (i % 251) as u8).collect();
        let data2 = Arc::new(data.clone());
        let seen = Arc::new(ParkingMutex::new(Vec::<String>::new()));
        let seen2 = Arc::clone(&seen);
        let data3 = Arc::clone(&data2);
        let server = MockHttp::start(move |req| {
            if let Some(r) = req.range() {
                seen2.lock().push(format!("{}-{}", r.0, r.1));
            }
            range_response(&data3, req, "video/mp4")
        })
        .await;
        let bytes = HttpRelayBytes::new(server.url("/f.mp4")).chunk_size(1000);
        let chunks = bytes
            .read(100, 2400)
            .try_collect::<Vec<Bytes>>()
            .await
            .unwrap();
        let got: Vec<u8> = chunks.iter().flat_map(|c| c.iter().copied()).collect();
        assert_eq!(got, data[100..=2400]);
        assert_eq!(
            *seen.lock(),
            vec![
                "100-1099".to_string(),
                "1100-2099".to_string(),
                "2100-2400".to_string()
            ]
        );

        // chunk_size 0: one GET for the whole requested range.
        let seen = Arc::new(ParkingMutex::new(Vec::<String>::new()));
        let seen2 = Arc::clone(&seen);
        let data3 = Arc::clone(&data2);
        let server2 = MockHttp::start(move |req| {
            if let Some(r) = req.range() {
                seen2.lock().push(format!("{}-{}", r.0, r.1));
            }
            range_response(&data3, req, "video/mp4")
        })
        .await;
        let bytes = HttpRelayBytes::new(server2.url("/f.mp4")).chunk_size(0);
        let got: Vec<u8> = bytes
            .read(100, 2400)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flat_map(|c| c.unwrap().to_vec())
            .collect();
        assert_eq!(got, data[100..=2400]);
        assert_eq!(*seen.lock(), vec!["100-2400".to_string()]);
    }

    #[tokio::test]
    async fn http_read_handles_ignored_range_and_early_end() {
        let data: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
        let data2 = Arc::new(data.clone());
        // 200 ignoring Range: from pos 0 take the asked bytes and stop; from
        // pos > 0 it is an error.
        let server = MockHttp::start(move |_| {
            MockResponse::new(200, data2.to_vec()).header("content-type", "video/mp4")
        })
        .await;
        let bytes = HttpRelayBytes::new(server.url("/f.mp4")).chunk_size(400);
        let got: Vec<u8> = bytes
            .read(0, 999)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flat_map(|c| c.unwrap().to_vec())
            .collect();
        assert_eq!(got, data);
        let err = bytes
            .read(100, 199)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .next()
            .unwrap()
            .unwrap_err();
        assert_eq!(err.to_string(), "upstream ignores Range");

        // A 206 that ends early.
        let server = MockHttp::start(|_| {
            MockResponse::new(206, vec![1, 2, 3])
                .header("content-type", "video/mp4")
                .header("content-range", "bytes 0-99/1000")
        })
        .await;
        let bytes = HttpRelayBytes::new(server.url("/f.mp4"));
        let items = bytes.read(0, 99).collect::<Vec<_>>().await;
        let err = items.into_iter().find_map(Result::err).unwrap();
        assert_eq!(err.to_string(), "upstream ended early");
        assert!(retryable_upstream(&err));
    }

    #[tokio::test]
    async fn http_headers_cookies_and_identity_encoding() {
        let seen = Arc::new(ParkingMutex::new(Vec::<MockRequest>::new()));
        let seen2 = Arc::clone(&seen);
        let data: Vec<u8> = (0..100).collect();
        let data2 = Arc::new(data);
        let server = MockHttp::start(move |req| {
            seen2.lock().push(req.clone());
            range_response(&data2, req, "video/mp4")
        })
        .await;
        let mut headers = IndexMap::new();
        headers.insert("Cookie".to_string(), "a=b; c=d".to_string());
        headers.insert(
            "Referer".to_string(),
            "https://example.com/watch".to_string(),
        );
        headers.insert("Authorization".to_string(), "Bearer tok".to_string());
        // Caller headers for Range/Accept-Encoding are overridden.
        headers.insert("Range".to_string(), "bytes=9-9".to_string());
        headers.insert("Accept-Encoding".to_string(), "gzip".to_string());
        let bytes = HttpRelayBytes::with_options(server.url("/v.mp4?token=abc"), headers, 0, None);
        let _ = bytes.size().await.unwrap();
        let got: Vec<u8> = bytes
            .read(10, 59)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flat_map(|c| c.unwrap().to_vec())
            .collect();
        assert_eq!(got, (10..60).collect::<Vec<u8>>());
        let requests = seen.lock();
        assert_eq!(requests.len(), 2);
        for req in requests.iter() {
            assert_eq!(req.path, "/v.mp4?token=abc");
            assert_eq!(req.header("cookie"), Some("a=b; c=d"));
            assert_eq!(req.header("referer"), Some("https://example.com/watch"));
            assert_eq!(req.header("authorization"), Some("Bearer tok"));
            assert_eq!(req.header("accept-encoding"), Some("identity"));
            assert_eq!(
                req.headers
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case("range"))
                    .count(),
                1,
                "Range is replaced, not duplicated"
            );
        }
        assert_eq!(requests[0].range(), Some((0, 0)));
        assert_eq!(requests[1].range(), Some((10, 59)));
    }

    // --------------------------------------------------- FileRelayBytes

    #[tokio::test]
    async fn file_bytes_size_range_short_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ep.mkv");
        let data: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
        tokio::fs::write(&path, &data).await.unwrap();
        let file = FileRelayBytes::new(&path);
        assert_eq!(file.size().await.unwrap(), 1000);
        let read = |start, end| {
            let file = FileRelayBytes::new(&path);
            async move {
                let mut out = Vec::new();
                let mut s = file.read(start, end);
                while let Some(item) = s.next().await {
                    out.extend_from_slice(&item.unwrap());
                }
                out
            }
        };
        assert_eq!(read(100, 999).await, data[100..=999]);
        assert_eq!(read(0, 9).await, data[..10]);
        // Past the end: whatever exists, no error (Dart's file.openRead).
        assert_eq!(read(990, 2000).await, data[990..]);
        assert!(read(100, 99).await.is_empty());
        let missing = FileRelayBytes::from(dir.path().join("nope.mkv"))
            .size()
            .await
            .unwrap_err();
        assert!(missing.to_string().contains("No such file"));
        let mut stream = FileRelayBytes::new(dir.path().join("nope.mkv")).read(0, 9);
        let err = stream.next().await.unwrap().unwrap_err();
        assert!(err.downcast_ref::<std::io::Error>().is_some());
        FileRelayBytes::new(&path).close().await.unwrap();
    }

    // ------------------------------------------------ RelaySource channel

    #[derive(Clone)]
    struct StaticBytes {
        data: Bytes,
    }

    #[async_trait]
    impl RelayBytes for StaticBytes {
        async fn size(&self) -> Result<u64, RelayError> {
            Ok(self.data.len() as u64)
        }
        fn read(&self, start: u64, end: u64) -> RelayByteStream {
            if start > end {
                return stream::empty::<Result<Bytes, RelayError>>().boxed();
            }
            let start = (start as usize).min(self.data.len());
            let end = (end as usize).min(self.data.len().saturating_sub(1));
            let chunk = if start <= end && start < self.data.len() {
                self.data.slice(start..=end)
            } else {
                Bytes::new()
            };
            stream::once(async move { Ok::<Bytes, RelayError>(chunk) }).boxed()
        }
        async fn close(&self) -> Result<(), RelayError> {
            Ok(())
        }
    }

    struct StaticMedia {
        tracks: Vec<RelayTrack>,
        closed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl StaticMedia {
        fn single(data: Vec<u8>) -> Self {
            Self {
                tracks: vec![RelayTrack::new(
                    "",
                    StaticBytes {
                        data: Bytes::from(data),
                    },
                )],
                closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }
        }
        fn tracks(tracks: Vec<RelayTrack>) -> Self {
            Self {
                tracks,
                closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }
        }
    }

    #[async_trait]
    impl RelayMedia for StaticMedia {
        async fn open(&self) -> Result<Vec<RelayTrack>, RelayError> {
            Ok(self.tracks.clone())
        }
        async fn close(&self) -> Result<(), RelayError> {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    async fn read_ws_frame<S>(
        stream: &mut futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>,
    ) -> Option<Message>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        loop {
            match stream.next().await? {
                Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
                Ok(m) => return Some(m),
                Err(_) => return None,
            }
        }
    }

    #[tokio::test]
    async fn stale_worker_cannot_send_or_settle_reused_pull_id() {
        let source = RelaySource::new(Url::parse("ws://localhost/").unwrap(), StaticMedia::single(vec![1]));
        let (_old, rx) = watch::channel(false);
        let (replacement, _) = watch::channel(false);
        source.inner.state.lock().pulls.insert(7, PullEntry {
            sent: 0, acked: 0, cancelled: false, finished: false, cancel_tx: replacement,
        });
        let (tx, mut out) = mpsc::unbounded_channel();
        let stream = futures_util::stream::iter([Ok(Bytes::from_static(b"old"))]);
        SourceInner::serve(source.inner.clone(), 7, tx, rx, Box::pin(stream), 64).await;
        assert!(out.try_recv().is_err());
        let state = source.inner.state.lock();
        assert_eq!(state.pulls[&7].sent, 0);
        assert!(!state.pulls[&7].finished);
    }

    #[tokio::test]
    async fn relay_source_serves_pull_acks_and_stops_on_4001() {
        let data: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_for_server = data.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            // First frame: info.
            let info = match read_ws_frame(&mut stream).await.unwrap() {
                Message::Text(t) => t.as_str().to_string(),
                other => panic!("expected info text, got {other:?}"),
            };
            let info_json: Value = serde_json::from_str(&info).unwrap();
            assert_eq!(info_json["t"], "info");
            assert_eq!(info_json["size"], 1000);
            assert_eq!(info_json["name"], "ep.mkv");
            assert_eq!(info_json["duration"], 60.0);
            assert!(info_json.get("tracks").is_none());
            assert!(info.starts_with("{\"t\":\"info\""));

            sink.send(Message::text(r#"{"t":"pull","id":7,"start":10,"end":109}"#))
                .await
                .unwrap();
            let mut got = Vec::new();
            let mut got_end = false;
            while !got_end {
                match read_ws_frame(&mut stream).await.unwrap() {
                    Message::Binary(b) => {
                        let (id, payload) = decode_relay_frame(&b).unwrap();
                        assert_eq!(id, 7);
                        got.extend_from_slice(payload);
                    }
                    Message::Text(t) => {
                        let v: Value = serde_json::from_str(t.as_str()).unwrap();
                        assert_eq!(v["t"], "end");
                        assert_eq!(v["id"], 7);
                        got_end = true;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            assert_eq!(got, data_for_server[10..=109]);
            sink.send(Message::text(r#"{"t":"ack","id":7,"n":100}"#))
                .await
                .unwrap();
            // Stop for good.
            sink.send(Message::Close(Some(CloseFrame {
                code: CloseCode::from(4001),
                reason: Utf8Bytes::from_static("not the source"),
            })))
            .await
            .unwrap();
            let _ = sink.flush().await;
        });

        let url = Url::parse(&format!("ws://{addr}/r/default/tok/source")).unwrap();
        let source = RelaySource::new(url, StaticMedia::single(data.clone()))
            .with_name("ep.mkv")
            .with_duration(60.0)
            .with_backoff(|_| Duration::from_millis(5));
        source.start().await.unwrap();
        assert_eq!(source.tracks().len(), 1);
        assert_eq!(source.tracks()[0].kind, "");
        tokio::time::timeout(Duration::from_secs(5), source.done())
            .await
            .expect("source stops on 4001");
        assert_eq!(source.bytes_sent(), 100);
        assert_eq!(source.window().inflight(), 0, "ack counted 100 bytes");
        assert!(source.is_closed());
        server.await.unwrap();
    }

    struct GatedBytes {
        data: Bytes,
        first_len: usize,
    }

    #[async_trait]
    impl RelayBytes for GatedBytes {
        async fn size(&self) -> Result<u64, RelayError> {
            Ok(self.data.len() as u64)
        }
        fn read(&self, start: u64, end: u64) -> RelayByteStream {
            let start = start as usize;
            let end = (end as usize).min(self.data.len().saturating_sub(1));
            let n = self.first_len.min(end.saturating_sub(start) + 1);
            let first = self.data.slice(start..start + n);
            // One chunk, then no EOF: the pull waits for more bytes until
            // cancelled.
            stream::iter(vec![Ok::<Bytes, RelayError>(first)])
                .chain(stream::pending())
                .boxed()
        }
        async fn close(&self) -> Result<(), RelayError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn relay_source_ack_then_cancel_writes_off_unacked_bytes() {
        // Bigger than one 64 KiB relay frame so the first frame is sent
        // before the read blocks on its gated second chunk.
        let total = 200_000usize;
        let data: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let frame = RelayConstants::RELAY_FRAME_BYTES;
        let media = StaticMedia::tracks(vec![RelayTrack::new(
            "",
            GatedBytes {
                data: Bytes::from(data),
                first_len: frame,
            },
        )]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            let info = match read_ws_frame(&mut stream).await.unwrap() {
                Message::Text(t) => t.as_str().to_string(),
                other => panic!("expected info, got {other:?}"),
            };
            assert_eq!(
                serde_json::from_str::<Value>(&info).unwrap()["size"],
                total as u64
            );
            sink.send(Message::text(format!(
                r#"{{"t":"pull","id":1,"start":0,"end":{}}}"#,
                total - 1
            )))
            .await
            .unwrap();
            let binary = read_ws_frame(&mut stream).await.unwrap();
            let payload = match binary {
                Message::Binary(b) => {
                    let (id, payload) = decode_relay_frame(&b).unwrap();
                    assert_eq!(id, 1);
                    payload.len()
                }
                other => panic!("expected binary, got {other:?}"),
            };
            assert_eq!(payload, frame);
            // Ack 1000 of the frame, then cancel: the other 64536 bytes are
            // written off and no end frame is sent.
            sink.send(Message::text(r#"{"t":"ack","id":1,"n":1000}"#))
                .await
                .unwrap();
            sink.send(Message::text(r#"{"t":"cancel","id":1}"#))
                .await
                .unwrap();
            // Give the source a moment; the only frame that may arrive is
            // nothing (no end/fail).
            let extra =
                tokio::time::timeout(Duration::from_millis(300), read_ws_frame(&mut stream)).await;
            assert!(extra.is_err(), "no frame after cancel");
            sink.send(Message::Close(Some(CloseFrame {
                code: CloseCode::from(4001),
                reason: Utf8Bytes::from_static("done"),
            })))
            .await
            .unwrap();
            let _ = sink.flush().await;
        });

        let url = Url::parse(&format!("ws://{addr}/r/default/tok/source")).unwrap();
        let source = RelaySource::new(url, media).with_backoff(|_| Duration::from_millis(5));
        source.start().await.unwrap();
        // Wait for the ack+cancel to be processed: inflight must be 0.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if source.window().inflight() == 0 && source.bytes_sent() as usize == frame {
                break;
            }
            assert!(Instant::now() < deadline, "ack/cancel not processed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::timeout(Duration::from_secs(5), source.done())
            .await
            .expect("source stops on 4001");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn relay_source_fail_frame_and_malformed_frames() {
        struct FailingBytes;
        #[async_trait]
        impl RelayBytes for FailingBytes {
            async fn size(&self) -> Result<u64, RelayError> {
                Ok(100)
            }
            fn read(&self, _start: u64, _end: u64) -> RelayByteStream {
                stream::once(async { Err::<Bytes, RelayError>(msg_error("boom")) }).boxed()
            }
            async fn close(&self) -> Result<(), RelayError> {
                Ok(())
            }
        }
        let media = StaticMedia::tracks(vec![RelayTrack::new("", FailingBytes)]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            assert!(matches!(
                read_ws_frame(&mut stream).await.unwrap(),
                Message::Text(_)
            ));
            // Malformed pull (piece on a bytes track) is ignored: no reply.
            sink.send(Message::text(r#"{"t":"pull","id":9,"piece":0}"#))
                .await
                .unwrap();
            // Malformed JSON is ignored too.
            sink.send(Message::text("not json")).await.unwrap();
            sink.send(Message::text(r#"{"t":"pull","id":4,"start":0,"end":99}"#))
                .await
                .unwrap();
            let fail = match read_ws_frame(&mut stream).await.unwrap() {
                Message::Text(t) => t.as_str().to_string(),
                other => panic!("expected fail, got {other:?}"),
            };
            let v: Value = serde_json::from_str(&fail).unwrap();
            assert_eq!(v["t"], "fail");
            assert_eq!(v["id"], 4);
            assert_eq!(v["reason"], "boom");
            assert!(fail.starts_with("{\"t\":\"fail\",\"id\":4,\"reason\":"));
            sink.send(Message::Close(Some(CloseFrame {
                code: CloseCode::from(4002),
                reason: Utf8Bytes::from_static("other media"),
            })))
            .await
            .unwrap();
            let _ = sink.flush().await;
        });
        let url = Url::parse(&format!("ws://{addr}/r/default/tok/source")).unwrap();
        let source = RelaySource::new(url, media).with_backoff(|_| Duration::from_millis(5));
        source.start().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), source.done())
            .await
            .expect("source stops on 4002");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn relay_source_two_tracks_info_and_track_pull() {
        let video = RelayTrack::new(
            "video",
            StaticBytes {
                data: Bytes::from_static(b"VIDEO"),
            },
        );
        let audio = RelayTrack::new(
            "audio",
            StaticBytes {
                data: Bytes::from_static(b"AUDIO"),
            },
        );
        let media = StaticMedia::tracks(vec![video, audio]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            let info = match read_ws_frame(&mut stream).await.unwrap() {
                Message::Text(t) => t.as_str().to_string(),
                other => panic!("expected info, got {other:?}"),
            };
            let v: Value = serde_json::from_str(&info).unwrap();
            assert_eq!(v["t"], "info");
            assert_eq!(
                v["tracks"],
                serde_json::json!([
                    {"kind": "video", "size": 5},
                    {"kind": "audio", "size": 5},
                ])
            );
            assert!(v.get("size").is_none());
            sink.send(Message::text(
                r#"{"t":"pull","id":3,"track":1,"start":0,"end":4}"#,
            ))
            .await
            .unwrap();
            let mut got = Vec::new();
            let mut saw_end = false;
            while !saw_end {
                match read_ws_frame(&mut stream).await.unwrap() {
                    Message::Binary(b) => {
                        let (id, payload) = decode_relay_frame(&b).unwrap();
                        assert_eq!(id, 3);
                        got.extend_from_slice(payload);
                    }
                    Message::Text(t) => {
                        let v: Value = serde_json::from_str(t.as_str()).unwrap();
                        assert_eq!((v["t"].as_str(), v["id"].as_u64()), (Some("end"), Some(3)));
                        saw_end = true;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            assert_eq!(got, b"AUDIO");
            sink.send(Message::Close(Some(CloseFrame {
                code: CloseCode::from(4003),
                reason: Utf8Bytes::from_static("replaced"),
            })))
            .await
            .unwrap();
            let _ = sink.flush().await;
        });
        let url = Url::parse(&format!("ws://{addr}/r/default/tok/source")).unwrap();
        let source = RelaySource::new(url, media);
        source.start().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), source.done())
            .await
            .expect("source stops on 4003");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn relay_source_reconnects_on_non_stop_close_then_stops_on_4001() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        let connects = Arc::new(AtomicUsize::new(0));
        let connects2 = Arc::clone(&connects);
        let infos = Arc::new(ParkingMutex::new(Vec::<String>::new()));
        let infos2 = Arc::clone(&infos);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            let info = match read_ws_frame(&mut stream).await.unwrap() {
                Message::Text(t) => t.as_str().to_string(),
                other => panic!("expected info, got {other:?}"),
            };
            infos2.lock().push(info);
            connects2.fetch_add(1, AtomicOrdering::SeqCst);
            // A normal close: the source reconnects with the same info.
            sink.send(Message::Close(Some(CloseFrame {
                code: CloseCode::Normal,
                reason: Utf8Bytes::from_static(""),
            })))
            .await
            .unwrap();
            let _ = sink.flush().await;

            let (socket, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            let info = match read_ws_frame(&mut stream).await.unwrap() {
                Message::Text(t) => {
                    let s = t.as_str().to_string();
                    s
                }
                other => panic!("expected info, got {other:?}"),
            };
            infos2.lock().push(info);
            connects2.fetch_add(1, AtomicOrdering::SeqCst);
            sink.send(Message::Close(Some(CloseFrame {
                code: CloseCode::from(4001),
                reason: Utf8Bytes::from_static("not source"),
            })))
            .await
            .unwrap();
            let _ = sink.flush().await;
        });
        let url = Url::parse(&format!("ws://{addr}/r/default/tok/source")).unwrap();
        let source = RelaySource::new(url, StaticMedia::single(vec![1, 2, 3]))
            .with_name("same")
            .with_backoff(|_| Duration::from_millis(10));
        source.start().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), source.done())
            .await
            .expect("source stops after reconnect + 4001");
        assert_eq!(connects.load(AtomicOrdering::SeqCst), 2);
        let infos = infos.lock();
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0], infos[1]);
        assert!(infos[0].contains("\"name\":\"same\""));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn relay_source_close_stops_and_closes_media() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            let _ = read_ws_frame(&mut stream).await;
            // Wait for the source's close frame.
            let _ = sink.flush().await;
            while let Some(Ok(msg)) = stream.next().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        });
        let media = StaticMedia::single(vec![1, 2, 3]);
        let closed = Arc::clone(&media.closed);
        let url = Url::parse(&format!("ws://{addr}/r/default/tok/source")).unwrap();
        let source = RelaySource::new(url, media);
        source.start().await.unwrap();
        // Give the connection a moment to come up.
        tokio::time::sleep(Duration::from_millis(50)).await;
        source.close().await;
        tokio::time::timeout(Duration::from_secs(5), source.done())
            .await
            .expect("done after close");
        assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(source.is_closed());
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }

    // ------------------------------------------------------ retry helpers

    #[test]
    fn retry_and_backoff_helpers_match_dart() {
        assert_eq!(default_relay_backoff(0), Duration::from_millis(500));
        assert_eq!(default_relay_backoff(1), Duration::from_millis(1000));
        assert_eq!(default_relay_backoff(2), Duration::from_millis(2000));
        assert_eq!(default_relay_backoff(3), Duration::from_millis(4000));
        assert_eq!(default_relay_backoff(4), Duration::from_millis(8000));
        assert_eq!(default_relay_backoff(50), Duration::from_millis(8000));

        assert_eq!(relay_retry_delay(0), Duration::ZERO);
        assert_eq!(relay_retry_delay(-1), Duration::ZERO);
        assert_eq!(relay_retry_delay(1), Duration::from_millis(250));
        assert_eq!(relay_retry_delay(2), Duration::from_millis(500));
        assert_eq!(relay_retry_delay(3), Duration::from_secs(1));
        assert_eq!(relay_retry_delay(4), Duration::from_secs(2));
        assert_eq!(relay_retry_delay(5), Duration::from_secs(4));
        assert_eq!(relay_retry_delay(6), Duration::from_secs(8));
        assert_eq!(relay_retry_delay(50), Duration::from_secs(8));

        let url = Url::parse("https://cdn/x").unwrap();
        assert!(retryable_upstream(&box_err(UpstreamHttpException::new(
            412,
            url.clone()
        ))));
        assert!(retryable_upstream(&box_err(UpstreamHttpException::new(
            429,
            url.clone()
        ))));
        assert!(retryable_upstream(&box_err(UpstreamHttpException::new(
            500,
            url.clone()
        ))));
        assert!(!retryable_upstream(&box_err(UpstreamHttpException::new(
            403,
            url.clone()
        ))));
        assert!(!retryable_upstream(&box_err(UpstreamHttpException::new(
            410,
            url.clone()
        ))));
        assert!(retryable_upstream(&http_error(
            "upstream ended early",
            &url
        )));
        assert!(retryable_upstream(&box_err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset"
        ))));
        assert!(!retryable_upstream(&msg_error("plain")));
    }
}
